//! Keeping the core state around an erase.

use std::collections::HashMap;
use std::ops::Range;
use std::time::Duration;

use super::FlashAlgorithm;
use super::FlashError;
use super::error::has_cause;
use super::flasher::Flasher;
use crate::architecture::arm::core::armv7m::MpuCtrl;
use crate::architecture::arm::core::cortex_m::{Ccr, Demcr, Dscsr, IdPfr1};
use crate::architecture::arm::core::registers::cortex_m::XPSR;
use crate::architecture::arm::core::{CortexMHaltContext, CortexMState};
use crate::{
    Core, CoreStatus, CoreType, HaltReason, MemoryInterface, MemoryMappedRegister, Session,
};
use crate::{CoreRegister, RegisterId, RegisterValue, VectorCatchCondition};

/// A core index and the RAM its algorithms write.
pub(super) type CoreRam = (usize, Vec<Range<u64>>);

/// The most RAM that is saved and written back per core.
pub(super) const MAX_KEPT_RAM_BYTES: u64 = 256 * 1024;

/// The refusal reason for a core that is not a Cortex-M.
const NOT_CORTEX_M: &str = "only Cortex-M cores are supported";

/// The core halt timeout, the same as before an algorithm load.
const HALT_TIMEOUT: Duration = Duration::from_millis(500);

/// xPSR with only the Thumb bit set, in Thread mode.
const XPSR_THUMB: u32 = 1 << 24;
/// CONTROL.nPRIV in the EXTRA register, bit 24.
const EXTRA_CONTROL_NPRIV: u32 = 1 << 24;
/// PRIMASK in the EXTRA register, bits 7 to 0.
const EXTRA_PRIMASK_MASK: u32 = 0xff;
/// PRIMASK set: interrupts are masked.
const EXTRA_PRIMASK_ON: u32 = 1;

/// The facts of a core that decide whether it can be kept.
#[derive(Debug, Clone, Default)]
pub(super) struct KeepCoreFacts {
    pub m_profile: bool,
    pub locked_up: bool,
    pub mpu_on: bool,
    pub cache_on: bool,
    /// The core with the Security Extension is halted in Non-secure state.
    pub nonsecure: bool,
    /// The RAM the algorithms write on this core, in bytes.
    pub ram_bytes: u64,
}

/// Returns why the erase options refuse keeping the core, if they do.
pub(super) fn options_refusal(restore: bool, sequence_erase: bool) -> Option<&'static str> {
    if restore {
        return Some("writing the bordering bytes back is a program, which resets the core");
    }
    if sequence_erase {
        return Some("the target erases with a debug sequence");
    }
    None
}

/// Returns why the core cannot be kept, or `None` when it can.
pub(super) fn keep_core_refusal(facts: &KeepCoreFacts) -> Option<String> {
    if !facts.m_profile {
        return Some(NOT_CORTEX_M.into());
    }
    if facts.locked_up {
        return Some("the core is locked up".into());
    }
    if facts.mpu_on {
        return Some("the MPU is enabled".into());
    }
    if facts.cache_on {
        return Some("a cache is enabled".into());
    }
    if facts.nonsecure {
        return Some("the core is in Non-secure state".into());
    }
    if facts.ram_bytes > MAX_KEPT_RAM_BYTES {
        return Some(format!(
            "the flash algorithm uses {} bytes of RAM, more than the {} bytes that are saved",
            facts.ram_bytes, MAX_KEPT_RAM_BYTES
        ));
    }
    None
}

/// Returns the RAM of the algorithm blob and its stack, merged and sorted.
///
/// The page buffers are left out, since only program, read and verify use them.
pub(super) fn routine_ram_ranges(algo: &FlashAlgorithm) -> Vec<Range<u64>> {
    let blob_end = algo.load_address + 4 * algo.instructions.len() as u64;
    merge_ranges(vec![
        algo.load_address..blob_end,
        algo.stack_top - algo.stack_size..algo.stack_top,
    ])
}

/// Sorts the ranges and merges the ones that overlap or touch.
pub(super) fn merge_ranges(mut ranges: Vec<Range<u64>>) -> Vec<Range<u64>> {
    ranges.retain(|range| !range.is_empty());
    ranges.sort_by_key(|range| range.start);

    let mut merged: Vec<Range<u64>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    merged
}

/// Returns the result of a run with the core kept, given the result of writing it back.
///
/// A failed write-back is never hidden behind the result of the run.
pub(super) fn keep_core_result<T>(
    run: Result<T, FlashError>,
    restore: Result<(), FlashError>,
) -> Result<T, FlashError> {
    match restore {
        Ok(()) => run,
        Err(error) => Err(FlashError::KeepCoreRestoreFailed {
            source: Box::new(error),
            run_error: run.err().map(Box::new),
        }),
    }
}

/// Returns `true` if the core was reset during the erase, as a bare error or inside a
/// routine error.
pub(super) fn reset_during_erase(error: &FlashError) -> bool {
    has_cause(error, |cause| {
        matches!(
            cause.downcast_ref::<FlashError>(),
            Some(FlashError::KeepCoreResetDuringErase)
        )
    })
}

/// Returns the error of a failed erase, given the result of its cleanup uninit.
///
/// A reset that the uninit saw wins, since the saved state must not be written back.
pub(super) fn failed_erase_error(error: FlashError, uninit: Result<(), FlashError>) -> FlashError {
    match uninit {
        Err(uninit_error) if reset_during_erase(&uninit_error) => {
            tracing::warn!("Erase failed before the reset: {error}");
            uninit_error
        }
        Err(uninit_error) => {
            tracing::warn!("Uninit after a failed erase failed too: {uninit_error}");
            error
        }
        Ok(()) => error,
    }
}

/// Checks a routine halt under `keep_core` by its pc alone.
///
/// A pc at `load_address` is the return, so the routine completed. A pc at the reset handler
/// is a reset, whatever the halt reason, since the DFSR bits stick. Any other pc is a user
/// breakpoint.
pub(super) fn check_kept_core_halt(
    pc: u64,
    load_address: u64,
    reason: HaltReason,
    reset_handler: impl FnOnce() -> Result<u64, FlashError>,
) -> Result<(), FlashError> {
    if pc == load_address {
        return Ok(());
    }
    if pc == reset_handler()? {
        return Err(FlashError::KeepCoreResetDuringErase);
    }
    Err(FlashError::UnexpectedCoreStatus {
        status: CoreStatus::Halted(reason),
    })
}

/// Reads the facts of one core, halted or running.
fn read_keep_core_facts(
    session: &mut Session,
    core_index: usize,
    ram_bytes: u64,
) -> Result<KeepCoreFacts, FlashError> {
    let mut facts = KeepCoreFacts {
        ram_bytes,
        ..Default::default()
    };

    let mut core = session.core(core_index).map_err(FlashError::Core)?;
    let core_type = core.core_type();
    facts.m_profile = core_type.is_cortex_m();
    if !facts.m_profile {
        return Ok(facts);
    }

    facts.locked_up = core.status().map_err(FlashError::Core)? == CoreStatus::LockedUp;
    facts.mpu_on = MpuCtrl(read_register::<MpuCtrl>(&mut core)?).enable();

    // The CCR cache bits, ID_PFR1 and DSCSR are undefined on ARMv6-M.
    if core_type != CoreType::Armv6m {
        let ccr = Ccr(read_register::<Ccr>(&mut core)?);
        facts.cache_on = ccr.dc() || ccr.ic();
    }
    if core_type == CoreType::Armv8m {
        let id_pfr1 = IdPfr1(read_register::<IdPfr1>(&mut core)?);
        if id_pfr1.security_present() {
            facts.nonsecure = !Dscsr(read_register::<Dscsr>(&mut core)?).cds();
        }
    }

    Ok(facts)
}

/// Refuses a core whose facts forbid keeping it.
fn check_core(session: &mut Session, core_index: usize, ram_bytes: u64) -> Result<(), FlashError> {
    let facts = read_keep_core_facts(session, core_index, ram_bytes)?;
    match keep_core_refusal(&facts) {
        Some(reason) => Err(FlashError::KeepCoreRefused { reason }),
        None => Ok(()),
    }
}

fn read_register<R: MemoryMappedRegister<u32>>(core: &mut Core<'_>) -> Result<u32, FlashError> {
    core.read_word_32(R::get_mmio_address())
        .map_err(FlashError::Core)
}

/// Returns the cores of an erase run, with the RAM their algorithms write.
///
/// The facts of every core are read first, so a refusal comes before any halt.
pub(super) fn cores_to_keep<'a>(
    session: &mut Session,
    flashers: impl IntoIterator<Item = &'a Flasher>,
    restore: bool,
    sequence_erase: bool,
) -> Result<Vec<CoreRam>, FlashError> {
    let mut cores: Vec<CoreRam> = Vec::new();
    for flasher in flashers {
        let ranges = routine_ram_ranges(flasher.flash_algorithm());
        match cores
            .iter_mut()
            .find(|(index, _)| *index == flasher.core_index)
        {
            Some((_, ram)) => ram.extend(ranges),
            None => cores.push((flasher.core_index, ranges)),
        }
    }

    if cores.is_empty() {
        return Ok(cores);
    }
    if let Some(reason) = options_refusal(restore, sequence_erase) {
        return Err(FlashError::KeepCoreRefused {
            reason: reason.into(),
        });
    }

    for (core_index, ram) in &mut cores {
        *ram = merge_ranges(std::mem::take(ram));
        let ram_bytes = ram.iter().map(|range| range.end - range.start).sum();
        check_core(session, *core_index, ram_bytes)?;
    }

    Ok(cores)
}

/// The registers and RAM saved before an erase.
struct CoreSnapshot {
    registers: HashMap<RegisterId, RegisterValue>,
    data: Vec<(Range<u64>, Vec<u8>)>,
}

/// Saves the registers and each RAM range, and skips a register that fails to read.
///
/// `CoreDump::dump_core` is behind the `coredump` feature, so the flashing code keeps its own
/// snapshot. It also reads the instruction set and the FPU facts, which this snapshot does not
/// need and which could fail an erase.
fn snapshot_core(
    core: &mut Core<'_>,
    ranges: Vec<Range<u64>>,
) -> Result<CoreSnapshot, crate::Error> {
    core.spill_registers()?;

    let mut registers = HashMap::new();
    for register in core.registers().all_registers() {
        match core.read_core_reg(register.id()) {
            Ok(value) => {
                registers.insert(register.id(), value);
            }
            Err(error) => {
                tracing::debug!(
                    "Skipping unreadable register {} in core snapshot: {error}",
                    register.name()
                );
            }
        }
    }

    let mut data = Vec::new();
    for range in ranges {
        let mut values = vec![0; (range.end - range.start) as usize];
        core.read(range.start, &mut values)?;
        data.push((range, values));
    }

    Ok(CoreSnapshot { registers, data })
}

/// The core state saved before the algorithm runs.
pub(super) struct KeptCore {
    core_index: usize,
    dump: CoreSnapshot,
    halt_context: CortexMHaltContext,
    demcr: u32,
    /// The core was running or sleeping before the erase.
    ran: bool,
}

/// Returns the Cortex-M state of the core, and refuses any other core.
fn cortex_m_state(
    session: &mut Session,
    core_index: usize,
) -> Result<&mut CortexMState, FlashError> {
    session
        .cortex_m_state_mut(core_index)
        .ok_or_else(|| FlashError::KeepCoreRefused {
            reason: NOT_CORTEX_M.into(),
        })
}

/// Halts the core and saves its registers, RAM and DEMCR.
pub(super) fn save_core(
    session: &mut Session,
    core_index: usize,
    ram: Vec<Range<u64>>,
) -> Result<KeptCore, FlashError> {
    // A status read refreshes the cached halt reason.
    let status = session
        .core(core_index)
        .and_then(|mut core| core.status())
        .map_err(FlashError::Core)?;
    let ran = !status.is_halted();
    let halt_context = cortex_m_state(session, core_index)?.halt_context();

    // Nothing is written yet, so a failure only gives the core back.
    let saved = halt_and_save(session, core_index, ram, ran);
    let (dump, demcr) = match saved {
        Ok(saved) => saved,
        Err(error) => {
            let given_back = give_back(session, core_index, halt_context, ran);
            return keep_core_result(Err(error), given_back);
        }
    };

    Ok(KeptCore {
        core_index,
        dump,
        halt_context,
        demcr,
        ran,
    })
}

/// Halts a core that ran and checks it again, then saves it.
fn halt_and_save(
    session: &mut Session,
    core_index: usize,
    ram: Vec<Range<u64>>,
    ran: bool,
) -> Result<(CoreSnapshot, u32), FlashError> {
    if ran {
        session
            .core(core_index)
            .and_then(|mut core| core.halt(HALT_TIMEOUT))
            .map_err(FlashError::Core)?;
        // The running program may have changed its facts before the halt.
        check_core(session, core_index, 0)?;
    }

    let mut core = session.core(core_index).map_err(FlashError::Core)?;
    let dump = snapshot_core(&mut core, ram).map_err(FlashError::Core)?;

    let missing: Vec<&str> = core
        .registers()
        .all_registers()
        .filter(|register| !dump.registers.contains_key(&register.id()))
        .map(CoreRegister::name)
        .collect();
    if !missing.is_empty() {
        return Err(FlashError::KeepCoreRefused {
            reason: format!("the core cannot read the registers {}", missing.join(", ")),
        });
    }

    let demcr = read_register::<Demcr>(&mut core)?;
    Ok((dump, demcr))
}

/// Resumes a core that ran and restores its halt context after a failed save.
fn give_back(
    session: &mut Session,
    core_index: usize,
    halt_context: CortexMHaltContext,
    ran: bool,
) -> Result<(), FlashError> {
    if ran {
        session
            .core(core_index)
            .and_then(|mut core| core.run())
            .map_err(FlashError::Core)?;
    }
    cortex_m_state(session, core_index)?.restore_halt_context(halt_context);
    Ok(())
}

/// Sets the core up for the algorithm as after a reset.
///
/// The core runs in Thread mode, privileged, with interrupts masked and no stack limits. It
/// halts on a reset, so a reset during the run is seen. EXTRA comes from the saved registers,
/// since the core is halted since the save.
fn prepare_core(
    core: &mut Core<'_>,
    saved: &HashMap<RegisterId, RegisterValue>,
) -> Result<(), crate::Error> {
    let registers = core.registers();

    core.write_core_reg(XPSR.id(), XPSR_THUMB)?;

    let extra = registers
        .all_registers()
        .find(|register| register.name() == "EXTRA")
        .map(CoreRegister::id)
        .and_then(|id| saved.get(&id).map(|value| (id, *value)));
    if let Some((extra, value)) = extra {
        let value: u32 = value.try_into()?;
        let value = (value & !EXTRA_CONTROL_NPRIV & !EXTRA_PRIMASK_MASK) | EXTRA_PRIMASK_ON;
        core.write_core_reg(extra, value)?;
    }

    let stack_limits: Vec<RegisterId> = registers
        .all_registers()
        .filter(|register| register.name().contains("SPLIM"))
        .map(CoreRegister::id)
        .collect();
    for limit in stack_limits {
        core.write_core_reg(limit, 0u32)?;
    }

    core.enable_vector_catch(VectorCatchCondition::CoreReset)
}

/// Writes the saved core back and resumes it if it ran.
///
/// The order is RAM, registers, DEMCR and run, with the halt context last.
pub(super) fn restore_core(session: &mut Session, kept: KeptCore) -> Result<(), FlashError> {
    let mut core = session.core(kept.core_index).map_err(FlashError::Core)?;
    if !core.core_halted().map_err(FlashError::Core)? {
        core.halt(HALT_TIMEOUT).map_err(FlashError::Core)?;
    }

    for (range, data) in &kept.dump.data {
        core.write(range.start, data).map_err(FlashError::Core)?;
    }

    // The reverse order writes CONTROL before MSP and PSP, and those before SP.
    let registers: Vec<&CoreRegister> = core.registers().all_registers().collect();
    for register in registers.into_iter().rev() {
        if let Some(value) = kept.dump.registers.get(&register.id()) {
            core.write_core_reg(register.id(), *value)
                .map_err(FlashError::Core)?;
        }
    }

    core.write_word_32(Demcr::get_mmio_address(), kept.demcr)
        .map_err(FlashError::Core)?;

    // The PC write marks the PC as written, so the run does not step first.
    if kept.ran {
        core.run().map_err(FlashError::Core)?;
    }
    drop(core);

    // Last, since the register writes and the run change the cached halt reason.
    cortex_m_state(session, kept.core_index)?.restore_halt_context(kept.halt_context);
    Ok(())
}

/// Restores DEMCR after a core reset during the run, which lost the registers and RAM.
fn restore_demcr(session: &mut Session, kept: &KeptCore) -> Result<(), FlashError> {
    session
        .core(kept.core_index)
        .and_then(|mut core| core.write_word_32(Demcr::get_mmio_address(), kept.demcr))
        .map_err(FlashError::Core)
}

/// Writes the kept cores back, the last saved first.
///
/// The first error is returned after all are tried.
fn restore_cores(
    session: &mut Session,
    kept: Vec<KeptCore>,
    reset_during_run: bool,
) -> Result<(), FlashError> {
    let mut first_error = None;
    for kept in kept.into_iter().rev() {
        let result = if reset_during_run {
            restore_demcr(session, &kept)
        } else {
            restore_core(session, kept)
        };
        if let Err(error) = result {
            tracing::error!("Writing the core back after the erase failed: {error}");
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Saves each core, runs `f`, and writes each core back whatever the result.
pub(super) fn with_cores_kept<T>(
    session: &mut Session,
    cores: Vec<CoreRam>,
    f: impl FnOnce(&mut Session) -> Result<T, FlashError>,
) -> Result<T, FlashError> {
    let mut kept = Vec::with_capacity(cores.len());
    for (core_index, ram) in cores {
        // Prepare after the push, so a failed prepare is written back too.
        let saved = save_core(session, core_index, ram).and_then(|saved| {
            kept.push(saved);
            let registers = &kept[kept.len() - 1].dump.registers;
            session
                .core(core_index)
                .and_then(|mut core| prepare_core(&mut core, registers))
                .map_err(FlashError::Core)
        });
        if let Err(error) = saved {
            let restore = restore_cores(session, kept, false);
            return keep_core_result(Err(error), restore);
        }
    }

    // A reset is answered bare, whichever routine saw it.
    let result = f(session).map_err(|error| {
        if reset_during_erase(&error) {
            FlashError::KeepCoreResetDuringErase
        } else {
            error
        }
    });
    let reset_during_run = matches!(result, Err(FlashError::KeepCoreResetDuringErase));
    let restore = restore_cores(session, kept, reset_during_run);
    keep_core_result(result, restore)
}

#[cfg(test)]
mod tests;
