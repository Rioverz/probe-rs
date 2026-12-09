//! Cortex-M reset and halt against a timed register model

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use test_case::test_case;

use super::armv6m::Armv6m;
use super::armv7m::{Aircr, Armv7m};
use super::armv8m::Armv8m;
use super::cortex_m::{Dcrsr, Dhcsr};
use super::{CortexMState, Dfsr};
use crate::architecture::arm::communication_interface::SwdSequence;
use crate::architecture::arm::memory::ArmMemoryInterface;
use crate::architecture::arm::sequences::DefaultArmSequence;
use crate::architecture::arm::{ArmError, FullyQualifiedApAddress};
use crate::probe::{BitSequence, DebugProbeError};
use crate::{CoreInformation, CoreInterface, Error, MemoryInterface, MemoryMappedRegister};

// The DHCSR status bits, which are read-only in the register type.
const S_SLEEP: u32 = 1 << 18;
const S_HALT: u32 = 1 << 17;
const S_REGRDY: u32 = 1 << 16;

const HALT_AT: Duration = Duration::from_millis(300);
const SHORT_TIMEOUT: Duration = Duration::from_millis(100);
const LONG_TIMEOUT: Duration = Duration::from_millis(500);
const SLEEPING_TIMEOUT: Duration = Duration::from_millis(1000);
const TINY_TIMEOUT: Duration = Duration::from_millis(10);
// 10 ms wait bound (11 polls and the Sleeping check)
const MAX_READS_10MS: usize = 12;

/// Cortex-M debug registers whose core halts at a set time after a reset
struct TimedCore {
    /// Last word written per address (DEMCR, DCRDR and the rest)
    words: HashMap<u64, u32>,
    /// When the core reads halted, counted from the reset (None for never)
    halt_after: Option<Duration>,
    /// When a C_HALT write takes effect (None for never)
    halt_request_after: Option<Duration>,
    /// DHCSR reads S_SLEEP while not halted
    sleeping: bool,
    reset_pending: bool,
    reset_at: Option<Instant>,
    halt_requested_at: Option<Instant>,
    /// DHCSR reads are counted between the reset and the first DCRSR write
    counting: bool,
    /// DHCSR reads from the reset to the first DCRSR write
    halt_wait_reads: Arc<AtomicUsize>,
}

impl TimedCore {
    fn new(halt_after: Option<Duration>) -> Self {
        Self {
            words: HashMap::new(),
            halt_after,
            halt_request_after: None,
            sleeping: false,
            reset_pending: false,
            reset_at: None,
            halt_requested_at: None,
            counting: false,
            halt_wait_reads: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn sleeping(mut self, halt_request_after: Option<Duration>) -> Self {
        self.sleeping = true;
        self.halt_request_after = halt_request_after;
        self
    }

    fn passed(since: Option<Instant>, after: Option<Duration>) -> bool {
        matches!((since, after), (Some(since), Some(after)) if since.elapsed() >= after)
    }

    fn read_dhcsr(&mut self) -> u32 {
        if self.reset_pending {
            // Reset done at once, read not counted
            self.reset_pending = false;
            self.reset_at = Some(Instant::now());
            self.counting = true;
        } else if self.counting {
            self.halt_wait_reads.fetch_add(1, Ordering::SeqCst);
        }

        let caught = Self::passed(self.reset_at, self.halt_after);
        let requested = Self::passed(self.halt_requested_at, self.halt_request_after);

        let mut value = S_REGRDY;
        if caught || requested {
            value |= S_HALT;
        } else if self.sleeping {
            value |= S_SLEEP;
        }
        value
    }

    fn write(&mut self, address: u64, value: u32) {
        if address == Aircr::get_mmio_address() && Aircr(value).sysresetreq() {
            self.reset_pending = true;
        } else if address == Dhcsr::get_mmio_address() {
            if Dhcsr(value).c_halt() {
                self.halt_requested_at = Some(Instant::now());
            }
        } else if address == Dcrsr::get_mmio_address() {
            self.counting = false;
        } else {
            self.words.insert(address, value);
        }
    }

    fn read(&mut self, address: u64) -> u32 {
        if address == Dhcsr::get_mmio_address() {
            self.read_dhcsr()
        } else if address == Dfsr::get_mmio_address() {
            // No halt reason, so no semihosting check reads memory
            0
        } else {
            self.words.get(&address).copied().unwrap_or(0)
        }
    }
}

impl MemoryInterface<ArmError> for TimedCore {
    fn read_8(&mut self, _address: u64, _data: &mut [u8]) -> Result<(), ArmError> {
        unimplemented!()
    }

    fn read_16(&mut self, _address: u64, _data: &mut [u16]) -> Result<(), ArmError> {
        unimplemented!()
    }

    fn read_32(&mut self, address: u64, data: &mut [u32]) -> Result<(), ArmError> {
        for word in data {
            *word = self.read(address);
        }
        Ok(())
    }

    fn read_64(&mut self, _address: u64, _data: &mut [u64]) -> Result<(), ArmError> {
        unimplemented!()
    }

    fn write_8(&mut self, _address: u64, _data: &[u8]) -> Result<(), ArmError> {
        unimplemented!()
    }

    fn write_16(&mut self, _address: u64, _data: &[u16]) -> Result<(), ArmError> {
        unimplemented!()
    }

    fn write_32(&mut self, address: u64, data: &[u32]) -> Result<(), ArmError> {
        for word in data {
            self.write(address, *word);
        }
        Ok(())
    }

    fn write_64(&mut self, _address: u64, _data: &[u64]) -> Result<(), ArmError> {
        unimplemented!()
    }

    fn flush(&mut self) -> Result<(), ArmError> {
        Ok(())
    }

    fn supports_8bit_transfers(&self) -> Result<bool, ArmError> {
        Ok(false)
    }

    fn supports_native_64bit_access(&mut self) -> bool {
        false
    }
}

impl ArmMemoryInterface for TimedCore {
    fn fully_qualified_address(&self) -> FullyQualifiedApAddress {
        unimplemented!()
    }

    fn base_address(&mut self) -> Result<u64, ArmError> {
        unimplemented!()
    }

    fn get_arm_debug_interface(
        &mut self,
    ) -> Result<&mut dyn crate::architecture::arm::ArmDebugInterface, DebugProbeError> {
        unimplemented!()
    }

    fn generic_status(&mut self) -> Result<crate::architecture::arm::ap::CSW, ArmError> {
        unimplemented!()
    }
}

impl SwdSequence for TimedCore {
    fn swj_sequence(&mut self, _bits: &BitSequence) -> Result<(), DebugProbeError> {
        Ok(())
    }

    fn swj_pins(
        &mut self,
        _pin_out: u32,
        _pin_select: u32,
        _pin_wait: u32,
    ) -> Result<u32, DebugProbeError> {
        Ok(0)
    }
}

#[derive(Clone, Copy)]
enum CoreKind {
    V6m,
    V7m,
    V8m,
}

/// Resets and halts one core on the stub, and returns the result with the DHCSR reads of the
/// halt wait.
fn reset_and_halt(
    kind: CoreKind,
    stub: TimedCore,
    timeout: Duration,
) -> (Result<CoreInformation, Error>, usize) {
    let reads = stub.halt_wait_reads.clone();
    let mut state = CortexMState::new();
    state.initialize();
    let memory = Box::new(stub);
    let sequence = DefaultArmSequence::create();
    let result = match kind {
        CoreKind::V6m => Armv6m::new(memory, &mut state, sequence)
            .unwrap()
            .reset_and_halt(timeout),
        CoreKind::V7m => Armv7m::new(memory, &mut state, sequence)
            .unwrap()
            .reset_and_halt(timeout),
        CoreKind::V8m => Armv8m::new(memory, &mut state, sequence)
            .unwrap()
            .reset_and_halt(timeout),
    };
    (result, reads.load(Ordering::SeqCst))
}

fn timed_out(result: &Result<CoreInformation, Error>) -> bool {
    matches!(result, Err(Error::Arm(ArmError::Timeout)))
}

#[test_case(CoreKind::V6m ; "v6m")]
#[test_case(CoreKind::V7m ; "v7m")]
#[test_case(CoreKind::V8m ; "v8m")]
fn a_core_halting_300ms_after_reset_halts_within_a_500ms_timeout(kind: CoreKind) {
    let (result, _) = reset_and_halt(kind, TimedCore::new(Some(HALT_AT)), LONG_TIMEOUT);
    assert!(result.is_ok(), "{result:?}");
}

#[test_case(CoreKind::V6m ; "v6m")]
#[test_case(CoreKind::V7m ; "v7m")]
#[test_case(CoreKind::V8m ; "v8m")]
fn a_core_halting_300ms_after_reset_times_out_at_100ms(kind: CoreKind) {
    let (result, _) = reset_and_halt(kind, TimedCore::new(Some(HALT_AT)), SHORT_TIMEOUT);
    assert!(timed_out(&result), "{result:?}");
}

#[test_case(CoreKind::V6m ; "v6m")]
#[test_case(CoreKind::V7m ; "v7m")]
#[test_case(CoreKind::V8m ; "v8m")]
fn a_zero_timeout_on_a_running_core_times_out_after_at_most_two_reads(kind: CoreKind) {
    let (result, reads) = reset_and_halt(kind, TimedCore::new(None), Duration::ZERO);
    assert!(timed_out(&result), "{result:?}");
    assert!(reads <= 2, "{reads} DHCSR reads");
}

#[test_case(CoreKind::V6m ; "v6m")]
#[test_case(CoreKind::V7m ; "v7m")]
#[test_case(CoreKind::V8m ; "v8m")]
fn a_core_that_never_halts_reads_dhcsr_at_most_12_times_for_a_10ms_timeout(kind: CoreKind) {
    let (result, reads) = reset_and_halt(kind, TimedCore::new(None), TINY_TIMEOUT);
    assert!(timed_out(&result), "{result:?}");
    assert!(reads <= MAX_READS_10MS, "{reads} DHCSR reads");
}

#[test_case(CoreKind::V6m ; "v6m")]
#[test_case(CoreKind::V7m ; "v7m")]
#[test_case(CoreKind::V8m ; "v8m")]
fn a_sleeping_core_halting_300ms_after_its_halt_request_times_out_at_the_fallbacks_100ms(
    kind: CoreKind,
) {
    let stub = TimedCore::new(None).sleeping(Some(HALT_AT));
    let (result, _) = reset_and_halt(kind, stub, SLEEPING_TIMEOUT);
    assert!(timed_out(&result), "{result:?}");
}

#[test_case(CoreKind::V6m ; "v6m")]
#[test_case(CoreKind::V7m ; "v7m")]
#[test_case(CoreKind::V8m ; "v8m")]
fn a_sleeping_core_halting_at_once_in_the_fallback_returns_ok(kind: CoreKind) {
    let stub = TimedCore::new(None).sleeping(Some(Duration::ZERO));
    let (result, _) = reset_and_halt(kind, stub, TINY_TIMEOUT);
    assert!(result.is_ok(), "{result:?}");
}
