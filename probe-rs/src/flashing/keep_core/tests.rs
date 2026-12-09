use super::*;
use crate::{BreakpointCause, HaltReason};

fn clear_facts() -> KeepCoreFacts {
    KeepCoreFacts {
        m_profile: true,
        ram_bytes: 4096,
        ..Default::default()
    }
}

#[test]
fn refuses_nothing_when_clear() {
    assert_eq!(keep_core_refusal(&clear_facts()), None);
}

#[test]
fn refuses_each_reason() {
    type Row = (&'static str, &'static str, fn(&mut KeepCoreFacts));
    let rows: [Row; 6] = [
        ("m_profile", "Cortex-M", |f| f.m_profile = false),
        ("locked_up", "locked up", |f| f.locked_up = true),
        ("mpu_on", "MPU", |f| f.mpu_on = true),
        ("cache_on", "cache", |f| f.cache_on = true),
        ("nonsecure", "Non-secure", |f| f.nonsecure = true),
        ("ram_bytes", "bytes of RAM", |f| {
            f.ram_bytes = MAX_KEPT_RAM_BYTES + 1
        }),
    ];
    for (name, word, set) in rows {
        let mut facts = clear_facts();
        set(&mut facts);
        let reason = keep_core_refusal(&facts);
        assert!(
            reason
                .as_deref()
                .is_some_and(|reason| reason.contains(word)),
            "{name} refused with {reason:?}"
        );
    }
}

#[test]
fn ram_at_the_limit_is_kept() {
    let mut facts = clear_facts();
    facts.ram_bytes = MAX_KEPT_RAM_BYTES;
    assert_eq!(keep_core_refusal(&facts), None);
}

#[test]
fn options_refuse_restore_and_sequence_erase() {
    assert_eq!(options_refusal(false, false), None);
    assert!(options_refusal(true, false).is_some_and(|reason| reason.contains("bordering bytes")));
    assert!(options_refusal(false, true).is_some_and(|reason| reason.contains("debug sequence")));
}

#[test]
fn ram_ranges_cover_blob_and_stack() {
    let algo = FlashAlgorithm {
        load_address: 0x2000_0000,
        instructions: vec![0; 0x100],
        stack_top: 0x2000_1800,
        stack_size: 0x800,
        page_buffers: vec![0x2000_2000, 0x2000_3000],
        ..Default::default()
    };

    assert_eq!(
        routine_ram_ranges(&algo),
        vec![0x2000_0000..0x2000_0400, 0x2000_1000..0x2000_1800]
    );
}

#[test]
fn ram_ranges_merge_overlaps() {
    let algo = FlashAlgorithm {
        load_address: 0x2000_0000,
        instructions: vec![0; 0x100],
        stack_top: 0x2000_0600,
        stack_size: 0x400,
        ..Default::default()
    };
    assert_eq!(routine_ram_ranges(&algo), vec![0x2000_0000..0x2000_0600]);

    assert_eq!(
        merge_ranges(vec![0x30..0x40, 0x0..0x10, 0x10..0x20, 0x38..0x50]),
        vec![0x0..0x20, 0x30..0x50]
    );
}

#[test]
fn restore_error_typed() {
    let result: Result<(), FlashError> =
        keep_core_result(Ok(()), Err(FlashError::FlashAlgorithmNotLoaded));
    assert!(matches!(
        result,
        Err(FlashError::KeepCoreRestoreFailed {
            ref source,
            run_error: None,
        }) if matches!(**source, FlashError::FlashAlgorithmNotLoaded)
    ));

    let result: Result<(), FlashError> = keep_core_result(
        Err(FlashError::PreparedTargetNotHalted),
        Err(FlashError::FlashAlgorithmNotLoaded),
    );
    assert!(matches!(
        result,
        Err(FlashError::KeepCoreRestoreFailed {
            ref source,
            run_error: Some(ref run_error),
        }) if matches!(**source, FlashError::FlashAlgorithmNotLoaded)
            && matches!(**run_error, FlashError::PreparedTargetNotHalted)
    ));
}

#[test]
fn erase_error_kept_when_restore_ok() {
    let result: Result<(), FlashError> =
        keep_core_result(Err(FlashError::PreparedTargetNotHalted), Ok(()));
    assert!(matches!(result, Err(FlashError::PreparedTargetNotHalted)));

    assert_eq!(keep_core_result(Ok(7), Ok(())).unwrap(), 7);
}

#[test]
fn reset_found_inside_routine_errors() {
    let wrapped = [
        FlashError::KeepCoreResetDuringErase,
        FlashError::Init(Box::new(FlashError::KeepCoreResetDuringErase)),
        FlashError::Uninit(Box::new(FlashError::KeepCoreResetDuringErase)),
        FlashError::ChipEraseFailed {
            source: Box::new(FlashError::KeepCoreResetDuringErase),
        },
    ];
    for error in &wrapped {
        assert!(reset_during_erase(error), "{error:?} not seen as reset");
    }

    let other = FlashError::Init(Box::new(FlashError::Core(crate::Error::Timeout)));
    assert!(!reset_during_erase(&other));
}

#[test]
fn uninit_reset_wins_over_erase_error() {
    let erase_error = || FlashError::PreparedTargetNotHalted;
    let reset = FlashError::Uninit(Box::new(FlashError::KeepCoreResetDuringErase));
    let error = failed_erase_error(erase_error(), Err(reset));
    assert!(reset_during_erase(&error), "{error:?} hides the reset");

    let error = failed_erase_error(erase_error(), Err(FlashError::FlashAlgorithmNotLoaded));
    assert!(matches!(error, FlashError::PreparedTargetNotHalted));

    let error = failed_erase_error(erase_error(), Ok(()));
    assert!(matches!(error, FlashError::PreparedTargetNotHalted));
}

#[test]
fn kept_core_halt_checked_by_pc() {
    const LOAD: u64 = 0x2000_0000;
    const RESET_HANDLER: u64 = 0x0800_026c;
    const USER_BREAKPOINT: u64 = 0x0800_1000;
    let reasons = [
        HaltReason::Exception,
        HaltReason::Breakpoint(BreakpointCause::Unknown),
        HaltReason::Multiple,
    ];
    for reason in reasons {
        let returned = check_kept_core_halt(LOAD, LOAD, reason, || panic!("vector read on return"));
        assert!(returned.is_ok(), "{reason:?}: {returned:?}");

        let reset = check_kept_core_halt(RESET_HANDLER, LOAD, reason, || Ok(RESET_HANDLER));
        assert!(
            matches!(reset, Err(FlashError::KeepCoreResetDuringErase)),
            "{reason:?}: {reset:?}"
        );

        let user = check_kept_core_halt(USER_BREAKPOINT, LOAD, reason, || Ok(RESET_HANDLER));
        assert!(
            matches!(
                user,
                Err(FlashError::UnexpectedCoreStatus { status: CoreStatus::Halted(r) }) if r == reason
            ),
            "{reason:?}: {user:?}"
        );
    }
}

// Snapshot on mocked Cortex-M core (registers read 0)
#[cfg(feature = "builtin-targets")]
mod mocked {
    use std::collections::HashSet;
    use std::time::Duration;

    use super::super::snapshot_core;
    use crate::probe::fake_probe::FakeProbe;
    use crate::{CoreRegister, Permissions, RegisterId};

    const CHIP: &str = "nrf51822_xxAC";

    #[test]
    fn snapshot_holds_every_register_and_each_range() {
        let mut session = FakeProbe::with_mocked_core()
            .into_probe()
            .attach(CHIP, Permissions::default())
            .expect("attach fake probe");
        let mut core = session.core(0).unwrap();
        core.halt(Duration::from_millis(100)).unwrap();

        let ranges = vec![0x2000_0000..0x2000_0010, 0x2000_0100..0x2000_0140];
        let snapshot = snapshot_core(&mut core, ranges.clone()).unwrap();

        let saved: Vec<_> = snapshot
            .data
            .iter()
            .map(|(range, data)| (range.clone(), data.len()))
            .collect();
        assert_eq!(
            saved,
            vec![(ranges[0].clone(), 16), (ranges[1].clone(), 64)]
        );

        let all: HashSet<RegisterId> = core
            .registers()
            .all_registers()
            .map(CoreRegister::id)
            .collect();
        let keys: HashSet<RegisterId> = snapshot.registers.keys().copied().collect();
        assert_eq!(keys, all);
    }
}
