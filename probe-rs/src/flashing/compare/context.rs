//! The target state that the compare backends share.

use std::time::{Duration, Instant};

use super::Purpose;
use crate::flashing::error::has_cause;
use crate::flashing::{
    ActiveFlasher, FlashAlgorithm, FlashError, FlashProgress, Flasher, ProgressOperation, Verify,
};
use crate::probe::DebugProbeError;
use crate::probe::stlink::StlinkError;
use crate::{Core, Session};

/// Only the chain of a [`Flasher`] holds backends that use the flash algorithm.
const NO_FLASHER: &str = "a compare without a flasher has no algorithm backends";

/// Gives the compare backends access to the target.
///
/// The context calls `Init` when a backend uses the flash algorithm and it is not initialized.
/// It calls `UnInit` before it gives the session or the core to a backend, and at the end. A
/// backend that uses the algorithm and the core in turn causes one `Init` and `UnInit` each
/// time.
pub struct CompareContext<'a> {
    session: &'a mut Session,
    core_index: usize,
    flasher: Option<&'a mut Flasher>,
    progress: FlashProgress<'static>,
    read_progress: ReadProgress<'a>,
    initialized: bool,
    start_failed: bool,
    faulted: bool,
}

impl<'a> CompareContext<'a> {
    pub(crate) fn new(session: &'a mut Session, flasher: &'a mut Flasher) -> Self {
        Self::with_flasher(session, flasher.core_index, Some(flasher))
    }

    /// Creates a context for a chain that has no backends that use the flash algorithm.
    pub(crate) fn without_algorithm(session: &'a mut Session, core_index: usize) -> Self {
        Self::with_flasher(session, core_index, None)
    }

    fn with_flasher(
        session: &'a mut Session,
        core_index: usize,
        flasher: Option<&'a mut Flasher>,
    ) -> Self {
        Self {
            session,
            core_index,
            flasher,
            progress: FlashProgress::empty(),
            // Chain run sets handler and operation before any backend
            read_progress: ReadProgress::new(FlashProgress::empty(), ProgressOperation::Verify),
            initialized: false,
            start_failed: false,
            faulted: false,
        }
    }

    /// Returns a context with the progress handler of the run, for the reads of a backend.
    pub(crate) fn reporting_to<'b>(
        self,
        progress: &'b mut FlashProgress<'_>,
        operation: ProgressOperation,
    ) -> CompareContext<'b>
    where
        'a: 'b,
    {
        CompareContext {
            session: self.session,
            core_index: self.core_index,
            flasher: self.flasher,
            progress: self.progress,
            read_progress: ReadProgress::new(
                FlashProgress::new(move |event| progress.emit(event)),
                operation,
            ),
            initialized: self.initialized,
            start_failed: self.start_failed,
            faulted: self.faulted,
        }
    }

    /// Returns the session.
    ///
    /// If an earlier backend initialized the flash algorithm, this calls `UnInit` first, and
    /// returns its error.
    pub fn session(&mut self) -> Result<&mut Session, FlashError> {
        self.uninit()?;
        self.invalidate_code();

        Ok(self.session)
    }

    /// Returns the core that the flash algorithm runs on.
    ///
    /// If an earlier backend initialized the flash algorithm, this calls `UnInit` first, and
    /// returns its error.
    pub fn core(&mut self) -> Result<Core<'_>, FlashError> {
        self.core_and_progress().map(|(core, _)| core)
    }

    /// Returns the core and the read reporter, after `UnInit`.
    pub(crate) fn core_and_progress(
        &mut self,
    ) -> Result<(Core<'_>, &mut ReadProgress<'a>), FlashError> {
        // Call UnInit and invalidate algorithm code
        self.session()?;

        let core = self
            .session
            .core(self.core_index)
            .map_err(FlashError::Core)?;
        Ok((core, &mut self.read_progress))
    }

    /// Returns the read reporter.
    pub(crate) fn read_progress(&mut self) -> &mut ReadProgress<'a> {
        &mut self.read_progress
    }

    /// Returns the flash algorithm of this compare, without loading it.
    pub(crate) fn flash_algorithm(&self) -> Option<&FlashAlgorithm> {
        self.flasher.as_deref().map(Flasher::flash_algorithm)
    }

    /// Returns the flash algorithm, loaded and initialized for [`Verify`].
    pub(crate) fn algorithm(&mut self) -> Result<ActiveFlasher<'_, 'static, Verify>, FlashError> {
        self.algorithm_and_progress().map(|(active, _)| active)
    }

    /// Returns the initialized algorithm and the read reporter.
    pub(crate) fn algorithm_and_progress(
        &mut self,
    ) -> Result<(ActiveFlasher<'_, 'static, Verify>, &mut ReadProgress<'a>), FlashError> {
        let flasher = self.flasher.as_deref_mut().expect(NO_FLASHER);
        let mut active = flasher
            .activate(self.session, &mut self.progress)
            .inspect_err(|_| self.start_failed = true)?;
        if !self.initialized {
            active
                .init(None)
                .inspect_err(|_| self.start_failed = true)?;
            self.initialized = true;
        }

        Ok((active, &mut self.read_progress))
    }

    /// Returns `true` if the flash algorithm cannot run after a backend error.
    pub(crate) fn faulted(&self) -> bool {
        self.faulted
    }

    /// Handles a backend error, and returns it if the compare must stop.
    ///
    /// A probe error always stops the compare, because each sector would wait for the same
    /// timeout. The context stops using the flash algorithm if the error can leave it unusable.
    pub(crate) fn absorb(&mut self, error: FlashError, purpose: Purpose) -> Result<(), FlashError> {
        if !purpose.tolerates_errors() || is_probe_error(&error) {
            return Err(error);
        }
        tracing::debug!("Ignoring a compare error: {error}");

        let unusable = if self.initialized {
            // A function that returns an error code leaves the initialized algorithm usable.
            !is_error_code(&error)
        } else {
            // A timeout in `Init` leaves the core running.
            self.start_failed
        };
        if unusable {
            self.faulted = true;
            self.stop_algorithm();
        }

        Ok(())
    }

    /// Halts the core, calls `UnInit` if the algorithm is initialized, and makes the next use
    /// write the code again.
    fn stop_algorithm(&mut self) {
        // The core can be in the fault handler of the application, or still run the algorithm.
        let halted = self
            .session
            .core(self.core_index)
            .and_then(|mut core| core.halt(Duration::from_millis(500)));
        if let Err(error) = halted {
            tracing::debug!("Halt after a compare error failed: {error}");
        }

        if let Err(error) = self.uninit() {
            tracing::debug!("Uninit after a compare error failed: {error}");
        }
        self.invalidate_code();
    }

    /// Makes the next use of the flash algorithm write its code again.
    ///
    /// A fault or a backend with session access can overwrite the code in target RAM.
    fn invalidate_code(&mut self) {
        if let Some(flasher) = self.flasher.as_deref_mut() {
            flasher.code_valid = false;
        }
    }

    /// Calls `UnInit` if the flash algorithm is initialized.
    pub(crate) fn finish(mut self, purpose: Purpose) -> Result<(), FlashError> {
        if let Err(error) = self.uninit() {
            self.absorb(error, purpose)?;
            // The state of the algorithm is not known. The next step loads it again.
            self.stop_algorithm();
        }

        Ok(())
    }

    fn uninit(&mut self) -> Result<(), FlashError> {
        if !self.initialized {
            return Ok(());
        }
        self.initialized = false;

        let flasher = self.flasher.as_deref_mut().expect(NO_FLASHER);
        let mut active = flasher.activate::<Verify>(self.session, &mut self.progress)?;
        active.uninit()
    }
}

/// The progress of the reads of a compare backend.
pub(crate) struct ReadProgress<'a> {
    progress: FlashProgress<'a>,
    operation: ProgressOperation,
    /// The bytes reported since the batch start.
    reported: u64,
    /// The time of the last event, or of the batch start.
    last: Instant,
}

impl<'a> ReadProgress<'a> {
    fn new(progress: FlashProgress<'a>, operation: ProgressOperation) -> Self {
        Self {
            progress,
            operation,
            reported: 0,
            last: Instant::now(),
        }
    }

    /// Starts the count of a new batch.
    pub(crate) fn start_batch(&mut self) {
        self.reported = 0;
        self.last = Instant::now();
    }

    /// Reports the bytes done, and nothing for 0 bytes.
    pub(crate) fn report(&mut self, size: u64) {
        if size == 0 {
            return;
        }
        let now = Instant::now();
        self.progress
            .progressed(self.operation, size, now - self.last);
        self.last = now;
        self.reported += size;
    }

    /// The bytes reported since the batch start.
    pub(crate) fn reported(&self) -> u64 {
        self.reported
    }
}

/// Returns `true` if the cause of `error` is the probe.
fn is_probe_error(error: &FlashError) -> bool {
    has_cause(error, |cause| {
        cause
            .downcast_ref::<DebugProbeError>()
            .is_some_and(|error| !is_target_fault(error))
    })
}

/// Returns `true` if a working probe reports a fault of the target as its own error.
fn is_target_fault(error: &DebugProbeError) -> bool {
    let DebugProbeError::ProbeSpecific(error) = error else {
        return false;
    };

    error
        .downcast_ref::<StlinkError>()
        .is_some_and(StlinkError::is_target_fault)
}

/// Returns `true` if the cause of `error` is a flash algorithm function that returned an error
/// code.
fn is_error_code(error: &FlashError) -> bool {
    has_cause(error, |cause| {
        matches!(
            cause.downcast_ref::<FlashError>(),
            Some(FlashError::RoutineCallFailed { .. })
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Error;
    use crate::architecture::arm::ArmError;
    use crate::architecture::riscv::communication_interface::RiscvError;
    use crate::architecture::xtensa::communication_interface::XtensaError;
    use crate::flashing::ProgressEvent;
    use crate::probe::stlink::constants::Status;
    use std::cell::RefCell;

    /// Progress handler that collects its events
    fn progress_log(log: &RefCell<Vec<ProgressEvent>>) -> FlashProgress<'_> {
        FlashProgress::new(|event| log.borrow_mut().push(event))
    }

    /// Operation and size of each progress event, panic on other events
    fn progressed(log: &RefCell<Vec<ProgressEvent>>) -> Vec<(ProgressOperation, u64)> {
        log.borrow()
            .iter()
            .map(|event| match event {
                ProgressEvent::Progress {
                    operation, size, ..
                } => (*operation, *size),
                other => panic!("unexpected event {other:?}"),
            })
            .collect()
    }

    #[test]
    fn read_progress_reports_each_size_once() {
        for operation in [ProgressOperation::Verify, ProgressOperation::Compare] {
            let log = RefCell::new(Vec::new());
            let mut reads = ReadProgress::new(progress_log(&log), operation);

            reads.report(100);
            assert_eq!(progressed(&log), vec![(operation, 100)]);

            reads.report(0);
            assert_eq!(progressed(&log).len(), 1);

            reads.report(28);
            assert_eq!(reads.reported(), 128);

            reads.start_batch();
            assert_eq!(reads.reported(), 0);
            reads.report(5);
            assert_eq!(reads.reported(), 5);
            assert_eq!(
                progressed(&log),
                vec![(operation, 100), (operation, 28), (operation, 5)]
            );
        }
    }

    #[test]
    fn probe_errors_at_any_depth() {
        let probe_errors = [
            Error::Probe(DebugProbeError::TargetNotFound),
            Error::Arm(ArmError::Probe(DebugProbeError::TargetNotFound)),
            Error::Riscv(RiscvError::DebugProbe(DebugProbeError::TargetNotFound)),
            Error::Xtensa(XtensaError::DebugProbe(DebugProbeError::TargetNotFound)),
            Error::Arm(ArmError::NoTargetResponse {
                source: Box::new(ArmError::Probe(DebugProbeError::TargetNotFound)),
            }),
        ];
        for error in probe_errors {
            assert!(is_probe_error(&FlashError::Core(error)));
        }

        let wrapped = FlashError::Init(Box::new(FlashError::UnableToReadCoreStatus(Error::Probe(
            DebugProbeError::TargetNotFound,
        ))));
        assert!(is_probe_error(&wrapped));

        assert!(!is_probe_error(&FlashError::Core(Error::Timeout)));
    }

    #[test]
    fn a_target_fault_through_a_probe_is_no_probe_error() {
        let error = |status| {
            FlashError::Core(Error::Arm(ArmError::Probe(
                StlinkError::CommandFailed(status).into(),
            )))
        };

        assert!(!is_probe_error(&error(Status::SwdApFault)));
        assert!(is_probe_error(&error(Status::SwdApWait)));
    }

    #[test]
    fn error_codes_at_any_depth() {
        let code = FlashError::FlashReadFailed {
            source: Box::new(FlashError::RoutineCallFailed {
                name: "read_flash".into(),
                error_code: 1,
            }),
        };
        assert!(is_error_code(&code));

        assert!(!is_error_code(&FlashError::Core(Error::Timeout)));
    }
}
