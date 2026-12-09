//! Hardware test of an erase that keeps the core. A VTOR marker shows a reset.

use std::{fs::File, ops::Range, path::Path, time::Duration};

use anyhow::{Context, anyhow, bail, ensure};
use linkme::distributed_slice;
use probe_rs::{
    Core, CoreStatus, CoreType, HaltReason, MemoryInterface, RegisterId, RegisterValue, Session,
    config::{MemoryRange, MemoryRegion, SectorInfo},
    flashing::{
        DownloadOptions, EraseOptions, FlashAlgorithm, FlashError, FlashProgress, ImageLoader,
        download_file_with_options, erase, erase_all, erase_all_with_options, erase_with_options,
        image_format,
    },
};

use crate::{SESSION_TESTS, TestResult, dut_definition::DutDefinition, skip_test};

const VTOR: u64 = 0xE000_ED08;
const CCR: u64 = 0xE000_ED14;
const MPU_CTRL: u64 = 0xE000_ED94;
/// MPU_CTRL ENABLE with PRIVDEFENA, default memory map usable
const MPU_ON_WITH_DEFAULT_MAP: u32 = 0b101;
/// CCR DC and IC bits
const CCR_CACHES_ON: u32 = (1 << 16) | (1 << 17);
/// VTOR bit that keeps table aligned, a value no reset sets
const VTOR_MARKER_BIT: u32 = 1 << 9;
const SEED_BYTE: u8 = 0xA5;
/// The offset of the reset handler in the vector table.
const RESET_VECTOR_OFFSET: u64 = 4;
/// The Thumb bit of a vector table entry.
const THUMB_BIT: u32 = 1;
/// The period of the programmed pattern, a prime so that it does not repeat at a power of two.
const PATTERN_PERIOD: u64 = 251;
const ERASED_BYTE: u8 = 0xFF;
/// The bytes kept on each side of the range when a range erase restores the borders.
const BORDER: u64 = 1024;
const HALT_TIMEOUT: Duration = Duration::from_millis(500);
const RUN_TIME: Duration = Duration::from_millis(200);
const CORE: usize = 0;

struct EraseSetup {
    binary: std::path::PathBuf,
    sector: SectorInfo,
    /// RAM algorithm writes, from its public fields
    ram: Vec<Range<u64>>,
    erase_sector_pc: u64,
    post_reset_vtor: u32,
    core_type: CoreType,
}

#[smoke_tester_macros::test(session)]
fn test_erase_keeps_core(dut_definition: &DutDefinition, session: &mut Session) -> TestResult {
    let Some(binary) = dut_definition.flash_test_binary.clone() else {
        skip_test!("No flash test binary specified");
    };
    let core_type = session.target().cores[CORE].core_type;
    if !core_type.is_cortex_m() {
        skip_test!("keep_core supports Cortex-M cores only");
    }

    download(session, &binary, DownloadOptions::default())?;
    let Some((sector, algo)) = free_sector(session, &binary)? else {
        skip_test!("No flash sector outside the test binary");
    };
    let post_reset_vtor = {
        let mut core = session.core(CORE)?;
        core.reset_and_halt(HALT_TIMEOUT)?;
        core.read_word_32(VTOR)?
    };
    let setup = EraseSetup {
        binary,
        sector,
        ram: algorithm_ram(&algo),
        erase_sector_pc: algo.pc_erase_sector & !1,
        post_reset_vtor,
        core_type,
    };
    println!(
        "Free sector {:#010x} ({} bytes), algorithm RAM {:#x?}",
        sector.base_address, sector.size, setup.ram
    );

    type Scenario = fn(&EraseSetup, &mut Session) -> anyhow::Result<()>;
    let scenarios: [(&str, Scenario); 10] = [
        ("halted_range", halted_range),
        ("running_range", running_range),
        ("failed_routine", failed_routine),
        ("halted_bp", halted_bp),
        ("restore_refused", restore_refused),
        ("refusal_untouched", refusal_untouched),
        ("range_erase_restores_borders", range_erase_restores_borders),
        ("program_still_resets", program_still_resets),
        ("halted_all", halted_all),
        ("cache_refused", cache_refused),
    ];

    let mut failures = Vec::new();
    for (name, scenario) in scenarios {
        match scenario(&setup, session) {
            Ok(()) => println!("scenario {name}: ok"),
            Err(error) => {
                println!("scenario {name}: FAILED: {error:?}");
                failures.push(name);
            }
        }
    }
    // Leave image running
    session.core(CORE)?.reset()?;

    if !failures.is_empty() {
        return Err(anyhow!("failed scenarios: {}", failures.join(", ")).into());
    }
    Ok(())
}

/// Halted core keeps registers, halt reason, RAM and VTOR
///
/// The sector is erased, and an erase without keep_core resets the core.
fn halted_range(setup: &EraseSetup, session: &mut Session) -> anyhow::Result<()> {
    program_pattern(setup, session)?;
    let before = halt_and_mark(setup, session)?;
    keep_erase(setup, session, false)?;
    check_kept(setup, session, &before, HaltReason::Request)?;
    ensure!(
        read_sector(setup, session)?
            .iter()
            .all(|&b| b == ERASED_BYTE),
        "sector not erased"
    );

    // An erase without keep_core resets the core.
    reset_erase(setup, session)?;
    let mut core = session.core(CORE)?;
    ensure!(
        core.read_word_32(VTOR)? == setup.post_reset_vtor,
        "erase without keep_core did not reset (VTOR)"
    );
    ensure!(
        pc(&mut core)? != before.pc,
        "erase without keep_core left PC unchanged"
    );
    Ok(())
}

/// Running core runs again after erase, in image code
fn running_range(setup: &EraseSetup, session: &mut Session) -> anyhow::Result<()> {
    restart(session)?;
    ensure!(
        session.core(CORE)?.status()?.is_running(),
        "image is not running"
    );
    keep_erase(setup, session, false)?;

    let mut core = session.core(CORE)?;
    let status = core.status()?;
    ensure!(
        status.is_running(),
        "core is {status:?} after the erase, not running"
    );
    let pc = core.halt(HALT_TIMEOUT)?.pc;
    drop(core);
    ensure!(
        !in_ranges(&setup.ram, pc),
        "pc {pc:#x} is in the algorithm's RAM"
    );
    let in_flash = session
        .target()
        .memory_map
        .iter()
        .filter_map(MemoryRegion::as_nvm_region)
        .any(|region| region.range.contains(&pc));
    ensure!(in_flash, "pc {pc:#x} is not in flash");
    Ok(())
}

/// Failing algorithm still leaves core as it was
fn failed_routine(setup: &EraseSetup, session: &mut Session) -> anyhow::Result<()> {
    let before = halt_and_mark(setup, session)?;
    let content = read_sector(setup, session)?;
    if let Err(error) = session.core(CORE)?.set_hw_breakpoint(setup.erase_sector_pc) {
        println!(
            "Skipping failed_routine: no breakpoint at {:#x}: {error}",
            setup.erase_sector_pc
        );
        return Ok(());
    }

    let result = keep_erase(setup, session, false);
    session
        .core(CORE)?
        .clear_hw_breakpoint(setup.erase_sector_pc)?;

    // Halt off the routine return is a failure, not a result
    match result {
        Ok(()) => bail!("trigger did not fire: the erase succeeded"),
        Err(FlashError::UnexpectedCoreStatus {
            status: CoreStatus::Halted(_),
        }) => {}
        Err(error) => bail!("unexpected error: {error:?}"),
    }
    check_kept(setup, session, &before, HaltReason::Request)?;
    ensure_sector_unchanged(setup, session, &content)?;
    Ok(())
}

/// Core halted on breakpoint stays there, run leaves it
fn halted_bp(setup: &EraseSetup, session: &mut Session) -> anyhow::Result<()> {
    let mut core = session.core(CORE)?;
    core.reset_and_halt(HALT_TIMEOUT)?;
    let reset_vector = u64::from(setup.post_reset_vtor) + RESET_VECTOR_OFFSET;
    let reset_handler = u64::from(core.read_word_32(reset_vector)? & !THUMB_BIT);
    core.set_hw_breakpoint(reset_handler)?;
    drop(core);

    // Cleared on every path, later resets would stop on it
    let result = stop_on_breakpoint(setup, session, reset_handler);
    let cleared = session
        .core(CORE)
        .and_then(|mut core| core.clear_hw_breakpoint(reset_handler));
    result?;
    cleared?;
    Ok(())
}

/// Stop on breakpoint, erase with core kept, then run
fn stop_on_breakpoint(
    setup: &EraseSetup,
    session: &mut Session,
    reset_handler: u64,
) -> anyhow::Result<()> {
    restart(session)?;
    let mut core = session.core(CORE)?;
    let status = core.status()?;
    let stopped_at = pc(&mut core)?;
    // Cortex-M gives no breakpoint cause, so compare to this status
    let CoreStatus::Halted(reason @ HaltReason::Breakpoint(_)) = status else {
        bail!("core did not stop on the breakpoint: {status:?}");
    };
    ensure!(
        stopped_at == reset_handler,
        "core stopped at {stopped_at:#x}, not on the breakpoint"
    );
    drop(core);

    keep_erase(setup, session, false)?;

    // Status cannot tell this stop from a routine breakpoint, pc can
    let mut core = session.core(CORE)?;
    ensure_halted_twice(&mut core, reason)?;
    let after = pc(&mut core)?;
    ensure!(
        after == stopped_at && !in_ranges(&setup.ram, after),
        "pc {after:#x} after the erase, {stopped_at:#x} before"
    );
    core.run()?;
    std::thread::sleep(RUN_TIME);
    let status = core.status()?;
    ensure!(
        status.is_running(),
        "core did not leave the breakpoint: {status:?}"
    );
    Ok(())
}

/// Restore with core kept refused, nothing erased
fn restore_refused(setup: &EraseSetup, session: &mut Session) -> anyhow::Result<()> {
    halt_and_mark(setup, session)?;
    let content = read_sector(setup, session)?;
    let result = keep_erase(setup, session, true);
    ensure_refused(&result)?;
    ensure_sector_unchanged(setup, session, &content)?;
    Ok(())
}

/// MPU on, erase refused and target untouched
fn refusal_untouched(setup: &EraseSetup, session: &mut Session) -> anyhow::Result<()> {
    refused_with(setup, session, MPU_CTRL, MPU_ON_WITH_DEFAULT_MAP)
}

/// Caches on, erase refused, core reset after
///
/// ARMv7-EM only
fn cache_refused(setup: &EraseSetup, session: &mut Session) -> anyhow::Result<()> {
    if setup.core_type != CoreType::Armv7em {
        println!("Skipping cache_refused: not an ARMv7-EM core");
        return Ok(());
    }
    let result = refused_with(setup, session, CCR, CCR_CACHES_ON);
    session.core(CORE)?.reset_and_halt(HALT_TIMEOUT)?;
    result
}

fn refused_with(
    setup: &EraseSetup,
    session: &mut Session,
    address: u64,
    bits: u32,
) -> anyhow::Result<()> {
    let before = halt_and_mark(setup, session)?;
    let content = read_sector(setup, session)?;
    let old = session.core(CORE)?.read_word_32(address)?;
    session.core(CORE)?.write_word_32(address, old | bits)?;

    let result = keep_erase(setup, session, false);
    let still_set = session.core(CORE)?.read_word_32(address)? & bits == bits;
    session.core(CORE)?.write_word_32(address, old)?;

    ensure_refused(&result)?;
    ensure!(still_set, "register {address:#x} changed");
    check_kept(setup, session, &before, HaltReason::Request)?;
    ensure_sector_unchanged(setup, session, &content)?;
    Ok(())
}

/// An erase without keep_core passes `restore` on, so the bordering bytes come back.
fn range_erase_restores_borders(setup: &EraseSetup, session: &mut Session) -> anyhow::Result<()> {
    let pattern = program_pattern(setup, session)?;

    let start = setup.sector.base_address + BORDER;
    let end = sector_end(setup) - BORDER;
    erase(
        session,
        &mut FlashProgress::empty(),
        start,
        end,
        true,
        false,
    )?;

    let content = read_sector(setup, session)?;
    let border = BORDER as usize;
    let middle = content.len() - border;
    ensure!(
        content[..border] == pattern[..border],
        "low border not restored"
    );
    ensure!(
        content[middle..] == pattern[middle..],
        "high border not restored"
    );
    ensure!(
        content[border..middle].iter().all(|&b| b == ERASED_BYTE),
        "middle not erased"
    );
    Ok(())
}

/// Programming still resets core
fn program_still_resets(setup: &EraseSetup, session: &mut Session) -> anyhow::Result<()> {
    halt_and_mark(setup, session)?;
    keep_erase(setup, session, false)?;
    let mut options = DownloadOptions::default();
    options.verify = true;
    download(session, &setup.binary, options)?;
    let vtor = session.core(CORE)?.read_word_32(VTOR)?;
    ensure!(
        vtor == setup.post_reset_vtor,
        "download did not reset (VTOR {vtor:#x})"
    );
    Ok(())
}

/// An erase all keeps the core, and an erase all without keep_core resets it.
///
/// Image reloaded after
fn halted_all(setup: &EraseSetup, session: &mut Session) -> anyhow::Result<()> {
    let before = halt_and_mark(setup, session)?;
    erase_all_with_options(session, &mut FlashProgress::empty(), keep(false))?;
    let kept = check_kept(setup, session, &before, HaltReason::Request);

    erase_all(session, &mut FlashProgress::empty(), false)?;
    let vtor = session.core(CORE)?.read_word_32(VTOR)?;
    download(session, &setup.binary, DownloadOptions::default())?;
    restart(session)?;
    ensure!(
        session.core(CORE)?.status()?.is_running(),
        "reloaded image is not running"
    );

    kept?;
    ensure!(
        vtor == setup.post_reset_vtor,
        "base erase_all did not reset (VTOR {vtor:#x})"
    );
    Ok(())
}

struct Before {
    registers: Vec<(RegisterId, RegisterValue)>,
    pc: u64,
    marker: u32,
}

/// Run image, halt, write VTOR marker, seed algorithm RAM
fn halt_and_mark(setup: &EraseSetup, session: &mut Session) -> anyhow::Result<Before> {
    restart(session)?;
    let mut core = session.core(CORE)?;
    core.halt(HALT_TIMEOUT)?;
    ensure!(
        core.status()? == CoreStatus::Halted(HaltReason::Request),
        "core not halted by request"
    );

    let marker = setup.post_reset_vtor ^ VTOR_MARKER_BIT;
    core.write_word_32(VTOR, marker)?;
    ensure!(
        core.read_word_32(VTOR)? == marker,
        "VTOR marker did not stick"
    );
    for range in &setup.ram {
        core.write_8(
            range.start,
            &vec![SEED_BYTE; (range.end - range.start) as usize],
        )?;
    }

    Ok(Before {
        registers: read_registers(&mut core)?,
        pc: pc(&mut core)?,
        marker,
    })
}

/// Check halt reason, registers, VTOR marker and RAM as before
fn check_kept(
    setup: &EraseSetup,
    session: &mut Session,
    before: &Before,
    reason: HaltReason,
) -> anyhow::Result<()> {
    let mut core = session.core(CORE)?;
    ensure_halted_twice(&mut core, reason)?;
    for (id, value) in read_registers(&mut core)? {
        let old = before
            .registers
            .iter()
            .find(|(old_id, _)| *old_id == id)
            .map(|(_, v)| *v);
        ensure!(
            old == Some(value),
            "register {id:?} is {value:?}, was {old:?}"
        );
    }
    ensure!(
        core.read_word_32(VTOR)? == before.marker,
        "VTOR marker lost: the core was reset"
    );
    for range in &setup.ram {
        let mut data = vec![0; (range.end - range.start) as usize];
        core.read_8(range.start, &mut data)?;
        ensure!(
            data.iter().all(|&b| b == SEED_BYTE),
            "RAM {range:#x?} not written back"
        );
    }
    Ok(())
}

/// Read status twice, second read keeps halt reason
fn ensure_halted_twice(core: &mut Core<'_>, reason: HaltReason) -> anyhow::Result<()> {
    for _ in 0..2 {
        let status = core.status()?;
        ensure!(
            status == CoreStatus::Halted(reason),
            "status {status:?}, expected Halted({reason:?})"
        );
    }
    Ok(())
}

fn ensure_refused(result: &Result<(), FlashError>) -> anyhow::Result<()> {
    ensure!(
        matches!(result, Err(FlashError::KeepCoreRefused { .. })),
        "not refused: {result:?}"
    );
    Ok(())
}

fn ensure_sector_unchanged(
    setup: &EraseSetup,
    session: &mut Session,
    content: &[u8],
) -> anyhow::Result<()> {
    ensure!(
        read_sector(setup, session)? == content,
        "sector content changed"
    );
    Ok(())
}

fn read_registers(core: &mut Core<'_>) -> anyhow::Result<Vec<(RegisterId, RegisterValue)>> {
    let mut values = Vec::new();
    for register in core.registers().all_registers() {
        let value: RegisterValue = core
            .read_core_reg(register.id())
            .with_context(|| format!("reading {}", register.name()))?;
        values.push((register.id(), value));
    }
    Ok(values)
}

fn pc(core: &mut Core<'_>) -> anyhow::Result<u64> {
    Ok(core.read_core_reg(core.program_counter())?)
}

fn restart(session: &mut Session) -> anyhow::Result<()> {
    session.core(CORE)?.reset()?;
    std::thread::sleep(RUN_TIME);
    Ok(())
}

fn keep(restore: bool) -> EraseOptions {
    let mut options = EraseOptions::default();
    options.keep_core = true;
    options.restore = restore;
    options
}

/// Erase free sector with core kept
fn keep_erase(setup: &EraseSetup, session: &mut Session, restore: bool) -> Result<(), FlashError> {
    let (start, end) = (setup.sector.base_address, sector_end(setup));
    erase_with_options(
        session,
        &mut FlashProgress::empty(),
        start,
        end,
        keep(restore),
    )
}

/// Erases the free sector without keep_core, which resets the core.
fn reset_erase(setup: &EraseSetup, session: &mut Session) -> Result<(), FlashError> {
    let (start, end) = (setup.sector.base_address, sector_end(setup));
    erase(
        session,
        &mut FlashProgress::empty(),
        start,
        end,
        false,
        false,
    )
}

/// Program known pattern into free sector, core reset
fn program_pattern(setup: &EraseSetup, session: &mut Session) -> anyhow::Result<Vec<u8>> {
    session.core(CORE)?.reset_and_halt(HALT_TIMEOUT)?;
    let pattern: Vec<u8> = (0..setup.sector.size)
        .map(|i| (i % PATTERN_PERIOD) as u8)
        .collect();
    let mut loader = session.target().flash_loader();
    loader.add_data(setup.sector.base_address, &pattern)?;
    loader.commit(session, DownloadOptions::default())?;
    Ok(pattern)
}

fn sector_end(setup: &EraseSetup) -> u64 {
    setup.sector.base_address + setup.sector.size
}

fn in_ranges(ranges: &[Range<u64>], address: u64) -> bool {
    ranges.iter().any(|range| range.contains(&address))
}

fn read_sector(setup: &EraseSetup, session: &mut Session) -> anyhow::Result<Vec<u8>> {
    let mut data = vec![0; setup.sector.size as usize];
    session
        .core(CORE)?
        .read_8(setup.sector.base_address, &mut data)?;
    Ok(data)
}

fn download(session: &mut Session, binary: &Path, options: DownloadOptions) -> anyhow::Result<()> {
    let loader = image_loader(session)?;
    download_file_with_options(session, binary, loader, options)?;
    Ok(())
}

/// Loader for target default image format, as flashing test
fn image_loader(session: &Session) -> anyhow::Result<Box<dyn ImageLoader>> {
    let format = session.target().default_format.as_deref().unwrap_or("elf");
    Ok(image_format(format)
        .with_context(|| format!("no image format {format}"))?
        .create_loader(None))
}

/// Algorithm blob and stack, as flasher lays them out
fn algorithm_ram(algo: &FlashAlgorithm) -> Vec<Range<u64>> {
    let blob = algo.load_address..algo.load_address + 4 * algo.instructions.len() as u64;
    let stack = algo.stack_top - algo.stack_size..algo.stack_top;
    if blob.end >= stack.start && stack.end >= blob.start {
        let merged = blob.start.min(stack.start)..blob.end.max(stack.end);
        vec![merged]
    } else {
        vec![blob, stack]
    }
}

/// Last sector of first flash region unused by test binary
///
/// Also returns algorithm that erases it
fn free_sector(
    session: &mut Session,
    binary: &Path,
) -> anyhow::Result<Option<(SectorInfo, FlashAlgorithm)>> {
    let target = session.target();
    let region = target
        .memory_map
        .iter()
        .filter_map(MemoryRegion::as_nvm_region)
        .find(|region| !region.is_alias)
        .context("no flash region")?
        .clone();
    // The same choice as the flash loader, else the expected RAM ranges are wrong.
    let core_name = &target.cores[CORE].name;
    let candidates: Vec<_> = target
        .flash_algorithms
        .iter()
        .filter(|algo| {
            algo.flash_properties
                .address_range
                .contains_range(&region.range)
                && (algo.cores.is_empty() || algo.cores.contains(core_name))
        })
        .collect();
    let raw = match candidates.as_slice() {
        [only] => *only,
        _ => candidates
            .iter()
            .copied()
            .find(|algo| algo.default)
            .with_context(|| format!("no single flash algorithm for {:#x?}", region.range))?,
    };
    let algo = FlashAlgorithm::assemble_from_raw_with_core(raw, core_name, target)?;
    let sector = algo
        .iter_sectors()
        .filter(|info| region.range.contains(&info.base_address))
        .last()
        .context("no sector in the first flash region")?;

    let mut loader = session.target().flash_loader();
    let format = image_loader(session)?;
    loader.load_image(session, &mut File::open(binary)?, format, None)?;
    let sector_range = sector.base_address..sector.base_address + sector.size;
    let used = loader.data().any(|(address, data)| {
        address < sector_range.end && address + data.len() as u64 > sector_range.start
    });
    Ok((!used).then_some((sector, algo)))
}
