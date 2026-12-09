#![cfg(feature = "builtin-targets")]
//! `DownloadOptions::preserve_prepared_target_clock` reaches the flasher through
//! `FlashLoader::commit`.

use std::sync::atomic::Ordering;
use std::time::Duration;

use probe_rs::Permissions;
use probe_rs::flashing::{DownloadOptions, FlashError};
use probe_rs::integration::FakeProbe;
use probe_rs::probe::Probe;

const CHIP: &str = "nrf51822_xxAC";

#[test]
fn preserve_on_propagates_from_download_options() {
    let probe = Probe::from_specific_probe(Box::new(FakeProbe::with_mocked_core()));
    let mut session = probe
        .attach(CHIP, Permissions::default())
        .expect("attach fake probe");

    // A running core, which the flag refuses.
    let _ = session.core(0).unwrap().run();

    let mut loader = session.target().flash_loader();
    loader
        .add_data(0x0, &[0x1, 0x2, 0x3, 0x4])
        .expect("add flash data");

    let mut options = DownloadOptions::new();
    options.preserve_prepared_target_clock = true;
    // A dry run stops before the flasher loads, so it would not see the flag.

    let err = loader
        .commit(&mut session, options)
        .expect_err("a running core must be refused with the flag on");
    assert!(
        matches!(err, FlashError::PreparedTargetNotHalted),
        "got {err:?}"
    );
}

// A target whose flash algorithm verifies, so the verify before the download loads it.
const VERIFYING_CHIP: &str = "HC32L021B8UB";

#[test]
fn preverify_keeps_the_flag() {
    let (probe, handles) = FakeProbe::with_mocked_core_observable();
    let mut session = Probe::from_specific_probe(Box::new(probe))
        .attach(VERIFYING_CHIP, Permissions::default())
        .expect("attach fake probe");
    session
        .core(0)
        .unwrap()
        .halt(Duration::from_millis(100))
        .expect("halt mocked core");

    let mut loader = session.target().flash_loader();
    loader
        .add_data(0x0, &[0x1, 0x2, 0x3, 0x4])
        .expect("add flash data");

    let mut options = DownloadOptions::new();
    options.preserve_prepared_target_clock = true;
    options.preverify = true;
    // With a chip erase the download cannot skip single sectors, so it verifies first.
    options.do_chip_erase = true;

    handles.reset_requests.store(0, Ordering::Relaxed);
    let result = loader.commit(&mut session, options);
    // The mocked core does not keep the algorithm, so the verify fails when it loads it.
    assert!(
        matches!(result, Err(FlashError::FlashAlgorithmNotLoaded)),
        "got {result:?}"
    );
    assert_eq!(
        handles.reset_requests.load(Ordering::Relaxed),
        0,
        "the download reset a halted core with the flag on"
    );
}
