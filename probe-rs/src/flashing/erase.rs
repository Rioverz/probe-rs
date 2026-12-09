use std::collections::HashMap;

use probe_rs_target::{MemoryRange, MemoryRegion, NvmRegion, SectorInfo};

use crate::Session;
use crate::flashing::keep_core::{cores_to_keep, with_cores_kept};
use crate::flashing::progress::ProgressOperation;
use crate::flashing::{DownloadOptions, FlashError, FlashLoader, flasher::Flasher};
use crate::flashing::{FlashLayout, FlashSector};
use crate::memory::MemoryInterface;

use super::FlashProgress;

struct FlasherWithRegions {
    flasher: Flasher,
    regions: Vec<NvmRegion>,
}

/// Options of an erase.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct EraseOptions {
    /// Write back the bytes of the erased sectors that are outside the range.
    ///
    /// Only a range erase uses it. A mass erase ignores it.
    pub restore: bool,
    /// Read the RTT output of the flash algorithm.
    pub read_flasher_rtt: bool,
    /// Keep the core as it was, without a reset.
    ///
    /// The registers, the halt reason, the RAM the algorithm uses and the run state are
    /// restored. Only Cortex-M cores are supported; any other core is refused before anything
    /// is erased.
    pub keep_core: bool,
}

/// Mass-erase all nonvolatile memory.
///
/// The optional progress will only be used to emit RTT messages.
/// No actual indication for the state of the erase all operation will be given.
pub fn erase_all(
    session: &mut Session,
    progress: &mut FlashProgress<'_>,
    read_flasher_rtt: bool,
) -> Result<(), FlashError> {
    erase_all_with_options(
        session,
        progress,
        EraseOptions {
            read_flasher_rtt,
            ..Default::default()
        },
    )
}

/// Mass-erase all nonvolatile memory, with options.
///
/// `restore` is ignored: the whole memory is erased.
pub fn erase_all_with_options(
    session: &mut Session,
    progress: &mut FlashProgress<'_>,
    options: EraseOptions,
) -> Result<(), FlashError> {
    tracing::debug!("Erasing all...");
    let read_flasher_rtt = options.read_flasher_rtt;

    // TODO: this first loop is pretty much identical to FlashLoader::prepare_plan - can we simplify?

    let mut algos = Vec::<FlasherWithRegions>::new();
    tracing::debug!("Regions:");
    for region in session
        .target()
        .memory_map
        .iter()
        .filter_map(MemoryRegion::as_nvm_region)
    {
        if region.is_alias {
            tracing::debug!("Skipping alias memory region {:#010x?}", region.range);
            continue;
        }
        tracing::debug!(
            "    region: {:#010x?} ({} bytes)",
            region.range,
            region.range.end - region.range.start
        );

        let region = region.clone();

        // Get the first core that can access the region
        let Some(core_name) = region.cores.first() else {
            return Err(FlashError::NoNvmCoreAccess(region));
        };

        let target = session.target();
        let core = target.core_index_by_name(core_name).unwrap();
        let algo = match FlashLoader::get_flash_algorithm_for_region(
            &region,
            target,
            core_name,
            &[],
        ) {
            Ok(algo) => algo,
            Err(FlashError::NoFlashLoaderAlgorithmAttached { .. }) => {
                // Regions without a linked algorithm (e.g. OTP) cannot be
                // erased by the flash loader, so leave them alone.
                tracing::warn!(
                    "Skipping flash region {:#010x?}: no flash loader algorithm is linked to it.",
                    region.range
                );
                continue;
            }
            Err(error) => return Err(error),
        };

        tracing::debug!("     -- using algorithm: {}", algo.name);
        if let Some(entry) = algos.iter_mut().find(|entry| {
            entry.flasher.flash_algorithm.name == algo.name && entry.flasher.core_index == core
        }) {
            entry.regions.push(region);
        } else {
            algos.push(FlasherWithRegions {
                flasher: {
                    let mut flasher = Flasher::new(session.target(), core, algo)?;
                    flasher.read_rtt_output(read_flasher_rtt);
                    flasher.keep_core = options.keep_core;
                    flasher
                },
                regions: vec![region],
            });
        }
    }

    // No longer needs to be mutable.
    let algos = algos;

    let mut do_chip_erase = true;

    let mut phases = vec![];

    // Walk through the algos to create a layout of the flash.
    for el in algos.iter() {
        let flash_algorithm = &el.flasher.flash_algorithm;

        // If the first flash algo doesn't support erase all, disable chip erase.
        // TODO: we could sort by support but it's unlikely to make a difference.
        if do_chip_erase && !el.flasher.is_chip_erase_supported(session) {
            do_chip_erase = false;
        }

        let mut layout = FlashLayout::default();

        for region in el.regions.iter() {
            for info in flash_algorithm.iter_sectors() {
                let range = info.address_range();

                if region.range.contains_range(&range) {
                    layout.sectors.push(FlashSector {
                        address: info.base_address,
                        size: info.size,
                    });
                }
            }
        }
        phases.push(layout);
    }

    if do_chip_erase {
        progress.add_progress_bar(ProgressOperation::Erase, None);
    } else {
        for phase in phases.iter() {
            let sector_size = phase.sectors().iter().map(|s| s.size()).sum::<u64>();

            progress.add_progress_bar(ProgressOperation::Erase, Some(sector_size));
        }
    }
    progress.initialized(phases);

    // A debug sequence erases the whole chip in one go, unlike a flash algorithm's `erase_all`
    // which only covers the memory that algorithm serves. Running it once per algorithm would
    // erase the chip repeatedly, so it is only run for the first one.
    let sequence_erases_whole_chip = session.has_sequence_erase_all();

    if options.keep_core {
        let cores = cores_to_keep(
            session,
            algos.iter().map(|el| &el.flasher),
            false,
            sequence_erases_whole_chip,
        )?;
        return with_cores_kept(session, cores, |session| {
            erase_all_flashers(session, progress, algos, sequence_erases_whole_chip)
        });
    }

    erase_all_flashers(session, progress, algos, sequence_erases_whole_chip)
}

fn erase_all_flashers(
    session: &mut Session,
    progress: &mut FlashProgress<'_>,
    algos: Vec<FlasherWithRegions>,
    sequence_erases_whole_chip: bool,
) -> Result<(), FlashError> {
    let mut chip_erased = false;

    for el in algos {
        let mut flasher = el.flasher;
        tracing::debug!("Erasing with algorithm: {}", flasher.flash_algorithm.name);

        if flasher.is_chip_erase_supported(session) {
            if sequence_erases_whole_chip && chip_erased {
                tracing::debug!("     -- chip already erased by the debug sequence.");
                continue;
            }

            tracing::debug!("     -- chip erase supported, doing it.");
            flasher.run_erase_all(session, progress)?;
            chip_erased = true;
        } else {
            tracing::debug!("     -- chip erase not supported, erasing by sector.");

            // loop over all sectors erasing them individually instead.

            let sectors = flasher
                .flash_algorithm()
                .iter_sectors()
                .filter(|info| {
                    let range = info.base_address..info.base_address + info.size;
                    el.regions.iter().any(|r| r.range.contains_range(&range))
                })
                .collect::<Vec<_>>();

            erase_sectors(&mut flasher, session, progress, &sectors)?;
        }
    }

    Ok(())
}

/// Erases `sectors` one by one with the flash algorithm of `flasher`.
fn erase_sectors(
    flasher: &mut Flasher,
    session: &mut Session,
    progress: &mut FlashProgress<'_>,
    sectors: &[SectorInfo],
) -> Result<(), FlashError> {
    progress.started_erasing();
    let result = flasher.run_erase(session, progress, |active, _| {
        for info in sectors {
            tracing::debug!(
                "    sector: {:#010x}-{:#010x} ({} bytes)",
                info.base_address,
                info.base_address + info.size,
                info.size
            );

            let sector = FlashSector {
                address: info.base_address,
                size: info.size,
            };

            active.erase_sector(&sector)?;
        }
        Ok(())
    });

    match result.is_ok() {
        true => progress.finished_erasing(),
        false => progress.failed_erasing(),
    }
    result
}

/// Erases flash covering `address_start..address_end`.
///
/// Flash can only be erased in whole sectors. Every sector that intersects the
/// requested range is erased.
///
/// When `restore` is `true`, bytes that lie inside those erased sectors but
/// outside `address_start..address_end` are read first and programmed back
/// afterwards, so only the requested range is left erased. When `restore` is
/// `false`, those bordering bytes stay erased.
// TODO: currently no progress other than RTT output is reported by anything in this function.
pub fn erase(
    session: &mut Session,
    progress: &mut FlashProgress<'_>,
    address_start: u64,
    address_end: u64,
    restore: bool,
    read_flasher_rtt: bool,
) -> Result<(), FlashError> {
    erase_with_options(
        session,
        progress,
        address_start,
        address_end,
        EraseOptions {
            restore,
            read_flasher_rtt,
            ..Default::default()
        },
    )
}

/// Erases the flash that covers an address range, with options.
///
/// The bytes erased are the same as for `erase`.
pub fn erase_with_options(
    session: &mut Session,
    progress: &mut FlashProgress<'_>,
    address_start: u64,
    address_end: u64,
    options: EraseOptions,
) -> Result<(), FlashError> {
    let EraseOptions {
        restore,
        read_flasher_rtt,
        keep_core,
    } = options;
    tracing::debug!("Erasing {address_start:08x}..{address_end:08x} (restore={restore})");

    let address_range = address_start..address_end;

    let mut algos: HashMap<(String, String), Vec<NvmRegion>> = HashMap::new();
    tracing::debug!("Regions:");
    for region in session
        .target()
        .memory_map
        .iter()
        .filter_map(MemoryRegion::as_nvm_region)
    {
        tracing::debug!(
            "    region: {:#010x?} ({} bytes)",
            region.range,
            region.range.end - region.range.start
        );

        // If we have nothing to do in this region, ignore it.
        // This avoids uselessly initializing and deinitializing its flash algorithm.
        // We do not check for alias regions here, as we'll work with them if the range explicitly
        // targets them.
        if !region.range.intersects_range(&address_range) {
            tracing::debug!("     -- doesn't overlap, ignoring!");
            continue;
        }

        // Get the first core that can access the region
        let core_name = region
            .cores
            .first()
            .ok_or_else(|| FlashError::NoNvmCoreAccess(region.clone()))?;

        let algo =
            FlashLoader::get_flash_algorithm_for_region(region, session.target(), core_name, &[])?;

        let entry = algos
            .entry((algo.name.clone(), core_name.clone()))
            .or_default();
        entry.push(region.clone());

        tracing::debug!("     -- using algorithm: {}", algo.name);
    }

    let mut flashers = Vec::new();
    for ((algo_name, core_name), regions) in algos {
        // This can't fail, algo_name comes from the target.
        let algo = session.target().flash_algorithm_by_name(&algo_name);
        let algo = algo.unwrap();

        let core_index = session.target().core_index_by_name(&core_name).unwrap();
        let mut flasher = Flasher::new(session.target(), core_index, algo)?;

        flasher.read_rtt_output(read_flasher_rtt);
        flasher.keep_core = keep_core;

        let sectors = flasher
            .flash_algorithm()
            .iter_sectors()
            .filter(|info| address_range.intersects_range(&info.address_range()))
            .filter(|info| {
                let range = info.base_address..info.base_address + info.size;
                regions.iter().any(|r| r.range.contains_range(&range))
            })
            .collect::<Vec<_>>();

        flashers.push((flasher, core_index, sectors));
    }

    if keep_core {
        let cores = cores_to_keep(session, flashers.iter().map(|(f, _, _)| f), restore, false)?;
        return with_cores_kept(session, cores, |session| {
            erase_flashers(
                session,
                progress,
                flashers,
                restore,
                read_flasher_rtt,
                address_start..address_end,
            )
        });
    }

    erase_flashers(
        session,
        progress,
        flashers,
        restore,
        read_flasher_rtt,
        address_start..address_end,
    )
}

fn erase_flashers(
    session: &mut Session,
    progress: &mut FlashProgress<'_>,
    flashers: Vec<(Flasher, usize, Vec<SectorInfo>)>,
    restore: bool,
    read_flasher_rtt: bool,
    address_range: std::ops::Range<u64>,
) -> Result<(), FlashError> {
    for (mut flasher, core_index, sectors) in flashers {
        tracing::debug!("Erasing with algorithm: {}", flasher.flash_algorithm().name);

        let restore_data = if restore {
            read_restore_data(
                &mut flasher,
                session,
                core_index,
                &sectors,
                address_range.start,
                address_range.end,
            )?
        } else {
            Vec::new()
        };

        erase_sectors(&mut flasher, session, progress, &sectors)?;

        if !restore_data.is_empty() {
            let mut loader = session.target().flash_loader();
            loader.read_rtt_output(read_flasher_rtt);
            for (address, data) in &restore_data {
                loader.add_data(*address, data)?;
            }

            loader.commit(
                session,
                DownloadOptions {
                    skip_erase: true,
                    ..Default::default()
                },
            )?;
        }
    }

    Ok(())
}

/// Read bytes that sit in `sectors` but outside `address_start..address_end`.
fn read_restore_data(
    flasher: &mut Flasher,
    session: &mut Session,
    core_index: usize,
    sectors: &[probe_rs_target::SectorInfo],
    address_start: u64,
    address_end: u64,
) -> Result<Vec<(u64, Vec<u8>)>, FlashError> {
    let mut ranges = Vec::new();

    for info in sectors {
        let sector_start = info.base_address;
        let sector_end = info.base_address + info.size;

        if sector_start < address_start {
            let head_end = address_start.min(sector_end);
            if head_end > sector_start {
                ranges.push((sector_start, (head_end - sector_start) as usize));
            }
        }

        if sector_end > address_end {
            let tail_start = address_end.max(sector_start);
            if sector_end > tail_start {
                ranges.push((tail_start, (sector_end - tail_start) as usize));
            }
        }
    }

    if ranges.is_empty() {
        return Ok(Vec::new());
    }

    let mut restore_data = Vec::with_capacity(ranges.len());

    if flasher.flash_algorithm().pc_read.is_some() {
        flasher.run_verify(session, &mut FlashProgress::empty(), |active, _| {
            for &(address, len) in &ranges {
                let mut buf = vec![0; len];
                active.read_flash(address, &mut buf)?;
                restore_data.push((address, buf));
            }
            Ok(())
        })?;
    } else {
        let mut core = session.core(core_index).map_err(FlashError::Core)?;
        for (address, len) in ranges {
            let mut buf = vec![0; len];
            core.read(address, &mut buf).map_err(FlashError::Core)?;
            restore_data.push((address, buf));
        }
    }

    Ok(restore_data)
}

/// Check that a memory range has been erased.
pub fn run_blank_check(
    session: &mut Session,
    progress: &mut FlashProgress<'_>,
    address_start: u64,
    address_end: u64,
    read_flasher_rtt: bool,
) -> Result<(), FlashError> {
    tracing::debug!("Blank-checking {address_start:08x}..{address_end:08x}");

    let address_range = address_start..address_end;

    let mut algos: HashMap<(String, String), Vec<NvmRegion>> = HashMap::new();
    tracing::debug!("Regions:");
    for region in session
        .target()
        .memory_map
        .iter()
        .filter_map(MemoryRegion::as_nvm_region)
    {
        tracing::debug!(
            "    region: {:#010x?} ({} bytes)",
            region.range,
            region.range.end - region.range.start
        );

        // If we have nothing to do in this region, ignore it.
        // This avoids uselessly initializing and deinitializing its flash algorithm.
        // We do not check for alias regions here, as we'll work with them if the range explicitly
        // targets them.
        if !region.range.intersects_range(&address_range) {
            tracing::debug!("     -- doesn't overlap, ignoring!");
            continue;
        }

        // Get the first core that can access the region
        let core_name = region
            .cores
            .first()
            .ok_or_else(|| FlashError::NoNvmCoreAccess(region.clone()))?;

        let algo =
            FlashLoader::get_flash_algorithm_for_region(region, session.target(), core_name, &[])?;

        let entry = algos
            .entry((algo.name.clone(), core_name.clone()))
            .or_default();
        entry.push(region.clone());

        tracing::debug!("     -- using algorithm: {}", algo.name);
    }

    for ((algo_name, core_name), regions) in algos {
        tracing::debug!("Blank-checking with algorithm: {}", algo_name);

        // This can't fail, algo_name comes from the target.
        let algo = session.target().flash_algorithm_by_name(&algo_name);
        let algo = algo.unwrap();

        let core_index = session.target().core_index_by_name(&core_name).unwrap();
        let mut flasher = Flasher::new(session.target(), core_index, algo)?;

        flasher.read_rtt_output(read_flasher_rtt);

        let sectors = flasher
            .flash_algorithm()
            .iter_sectors()
            .filter(|info| address_range.contains_range(&info.address_range()))
            .filter(|info| {
                let range = info.base_address..info.base_address + info.size;
                regions.iter().any(|r| r.range.contains_range(&range))
            })
            .collect::<Vec<_>>();

        flasher.run_verify(session, progress, |active, _| {
            for info in sectors {
                tracing::debug!(
                    "    sector: {:#010x}-{:#010x} ({} bytes)",
                    info.base_address,
                    info.base_address + info.size,
                    info.size
                );

                let sector = FlashSector {
                    address: info.base_address,
                    size: info.size,
                };

                active.blank_check(&sector)?;
            }
            Ok(())
        })?;
    }

    Ok(())
}
