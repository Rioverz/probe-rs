use std::ops::Range;

use super::{Error, Rtt, RttTarget, ScanRegion};
use crate::MemoryInterface;
use crate::config::{MemoryRegion, RamRegion};
use crate::test::MockMemory;
use zerocopy::IntoBytes;

const LOW: u64 = 0x2000_0000;
const LOW_RAM: Range<u64> = LOW..LOW + 0x4000;
const HIGH: u64 = 0x2400_0000;
const HIGH_RAM: Range<u64> = HIGH..HIGH + 0x1000;
const BUFFER: u64 = LOW + 0x3000;
const BUFFER_SIZE: u32 = 0x100;
const UNREACHABLE: u64 = 0x1000_0000;
const ID_LEN: usize = Rtt::RTT_ID.len();

/// Mock memory with read holes, vanishing IDs and recorded writes
struct HoleMemory {
    inner: MockMemory,
    held: Vec<Range<u64>>,
    holes: Vec<Range<u64>>,
    vanish: Vec<u64>,
    range_read: bool,
    writes: Vec<(u64, Vec<u8>)>,
}

impl HoleMemory {
    /// Fails a read that starts in a hole or leaves the held bytes.
    ///
    /// Adjacent held ranges count as one span.
    fn check_read(&self, address: u64, len: usize) -> Result<(), crate::Error> {
        if self.holes.iter().any(|hole| hole.contains(&address)) {
            return Err(crate::Error::Other(format!("no memory at {address:#010x}")));
        }
        let end = address + len as u64;
        let mut at = address;
        while at < end {
            let Some(range) = self.held.iter().find(|range| range.contains(&at)) else {
                return Err(crate::Error::Other(format!("no memory at {at:#010x}")));
            };
            at = range.end;
        }
        Ok(())
    }

    /// Zeros a vanished ID once the range read has been served
    fn after_read(&mut self, address: u64, data: &mut [u8]) {
        if self.range_read && self.vanish.contains(&address) {
            let end = data.len().min(ID_LEN);
            data[..end].fill(0);
        }
        if data.len() > ID_LEN {
            self.range_read = true;
        }
    }
}

impl MemoryInterface for HoleMemory {
    fn supports_native_64bit_access(&mut self) -> bool {
        false
    }

    fn read(&mut self, address: u64, data: &mut [u8]) -> Result<(), crate::Error> {
        self.read_8(address, data)
    }

    fn read_64(&mut self, _address: u64, _data: &mut [u64]) -> Result<(), crate::Error> {
        unimplemented!("RTT reads no 64-bit words from a 32-bit target")
    }

    fn read_32(&mut self, address: u64, data: &mut [u32]) -> Result<(), crate::Error> {
        self.check_read(address, data.as_bytes().len())?;
        self.inner.read_32(address, data)?;
        self.after_read(address, data.as_mut_bytes());
        Ok(())
    }

    fn read_16(&mut self, _address: u64, _data: &mut [u16]) -> Result<(), crate::Error> {
        unimplemented!("RTT reads no 16-bit words")
    }

    fn read_8(&mut self, address: u64, data: &mut [u8]) -> Result<(), crate::Error> {
        self.check_read(address, data.len())?;
        self.inner.read_8(address, data)?;
        self.after_read(address, data);
        Ok(())
    }

    fn write_64(&mut self, _address: u64, _data: &[u64]) -> Result<(), crate::Error> {
        unimplemented!("only write_8 is recorded")
    }

    fn write_32(&mut self, _address: u64, _data: &[u32]) -> Result<(), crate::Error> {
        unimplemented!("only write_8 is recorded")
    }

    fn write_16(&mut self, _address: u64, _data: &[u16]) -> Result<(), crate::Error> {
        unimplemented!("only write_8 is recorded")
    }

    fn write_8(&mut self, address: u64, data: &[u8]) -> Result<(), crate::Error> {
        self.writes.push((address, data.to_vec()));
        Ok(())
    }

    fn supports_8bit_transfers(&self) -> Result<bool, crate::Error> {
        self.inner.supports_8bit_transfers()
    }

    fn flush(&mut self) -> Result<(), crate::Error> {
        Ok(())
    }
}

/// 32-bit control block with one up channel at `buffer`
fn control_block(buffer: u64, size: u32) -> Vec<u8> {
    let mut block = Rtt::RTT_ID.to_vec();
    let buffer = u32::try_from(buffer).unwrap();
    for word in [1, 0, 0, buffer, size, 0, 0, 0] {
        block.extend_from_slice(&u32::to_le_bytes(word));
    }
    block
}

/// The same with `max_up_channels` set past 255 (`ControlBlockCorrupted`)
fn oversized_block() -> Vec<u8> {
    let mut block = control_block(BUFFER, BUFFER_SIZE);
    block[ID_LEN..ID_LEN + 4].copy_from_slice(&256u32.to_le_bytes());
    block
}

fn valid_block() -> Vec<u8> {
    control_block(BUFFER, BUFFER_SIZE)
}

/// A 24-byte header with these channel counts and no table.
fn header(up: u32, down: u32) -> Vec<u8> {
    let mut block = Rtt::RTT_ID.to_vec();
    block.extend_from_slice(&up.to_le_bytes());
    block.extend_from_slice(&down.to_le_bytes());
    block
}

fn unreachable_block() -> Vec<u8> {
    control_block(UNREACHABLE, BUFFER_SIZE)
}

/// `RttTarget` (32-bit) whose RAM regions are `ranges`, in that order
fn ram_target(ranges: &[Range<u64>]) -> RttTarget {
    RttTarget {
        is_64_bit: false,
        memory_regions: ranges
            .iter()
            .map(|range| {
                MemoryRegion::Ram(RamRegion {
                    name: None,
                    range: range.clone(),
                    cores: Vec::new(),
                    memory_ports: Vec::new(),
                    is_alias: false,
                    access: None,
                })
            })
            .collect(),
    }
}

/// The target with one core on each RAM region, so that neighbours join.
fn shared_core(mut target: RttTarget) -> RttTarget {
    for region in &mut target.memory_regions {
        if let MemoryRegion::Ram(ram) = region {
            ram.cores = vec!["main".to_owned()];
        }
    }
    target
}

/// Zeroed RAM regions with `blocks` written in
fn memory_with(ram: &[Range<u64>], blocks: &[(u64, Vec<u8>)]) -> HoleMemory {
    let mut inner = MockMemory::new();
    for range in ram {
        let mut bytes = vec![0; (range.end - range.start) as usize];
        for (address, block) in blocks {
            if range.contains(address) {
                let at = (address - range.start) as usize;
                bytes[at..at + block.len()].copy_from_slice(block);
            }
        }
        inner.add_range(range.start, bytes);
    }
    HoleMemory {
        inner,
        held: ram.to_vec(),
        holes: Vec::new(),
        vanish: Vec::new(),
        range_read: false,
        writes: Vec::new(),
    }
}

// Stale and valid matches in one range

#[test]
fn a_stale_id_before_the_live_block_is_skipped() {
    let mut memory = memory_with(
        &[LOW_RAM],
        &[(LOW, unreachable_block()), (LOW + 0x1000, valid_block())],
    );
    let rtt = Rtt::attach(&mut memory, &ram_target(&[LOW_RAM])).unwrap();
    assert_eq!(rtt.ptr(), LOW + 0x1000);
}

#[test]
fn two_stale_ids_before_the_live_block_are_skipped() {
    let mut memory = memory_with(
        &[LOW_RAM],
        &[
            (LOW, unreachable_block()),
            (LOW + 0x800, oversized_block()),
            (LOW + 0x1000, valid_block()),
        ],
    );
    let rtt = Rtt::attach(&mut memory, &ram_target(&[LOW_RAM])).unwrap();
    assert_eq!(rtt.ptr(), LOW + 0x1000);
}

#[test]
fn two_valid_blocks_in_one_range_are_ambiguous() {
    let mut memory = memory_with(
        &[LOW_RAM],
        &[
            (LOW, unreachable_block()),
            (LOW + 0x800, valid_block()),
            (LOW + 0x1000, valid_block()),
        ],
    );
    let result = Rtt::attach(&mut memory, &ram_target(&[LOW_RAM]));
    let Err(Error::MultipleControlBlocksFound(addresses)) = result else {
        panic!("expected two control blocks, got {result:?}");
    };
    assert_eq!(addresses, vec![LOW + 0x800, LOW + 0x1000]);
}

#[test]
fn only_stale_ids_answer_the_first_ones_error() {
    let mut memory = memory_with(
        &[LOW_RAM],
        &[(LOW, unreachable_block()), (LOW + 0x800, oversized_block())],
    );
    let result = Rtt::attach(&mut memory, &ram_target(&[LOW_RAM]));
    assert!(
        matches!(
            result,
            Err(Error::BufferNotReachable {
                channel: 0,
                address: UNREACHABLE,
                ..
            })
        ),
        "{result:?}"
    );
}

#[test]
fn no_id_is_control_block_not_found() {
    let mut memory = memory_with(&[LOW_RAM], &[]);
    let result = Rtt::attach(&mut memory, &ram_target(&[LOW_RAM]));
    assert!(
        matches!(result, Err(Error::ControlBlockNotFound)),
        "{result:?}"
    );
}

#[test]
fn an_id_gone_before_validation_is_skipped() {
    let mut memory = memory_with(
        &[LOW_RAM],
        &[(LOW + 0x800, valid_block()), (LOW + 0x1000, valid_block())],
    );
    memory.vanish.push(LOW + 0x800);
    let rtt = Rtt::attach(&mut memory, &ram_target(&[LOW_RAM])).unwrap();
    assert_eq!(rtt.ptr(), LOW + 0x1000);
}

// Matches across ranges

fn stale_low_valid_high() -> HoleMemory {
    memory_with(
        &[LOW_RAM, HIGH_RAM],
        &[(LOW, unreachable_block()), (HIGH, valid_block())],
    )
}

fn valid_low_and_high() -> HoleMemory {
    memory_with(
        &[LOW_RAM, HIGH_RAM],
        &[
            (LOW, unreachable_block()),
            (LOW + 0x1000, valid_block()),
            (HIGH, valid_block()),
        ],
    )
}

fn valid_high_only() -> HoleMemory {
    memory_with(&[LOW_RAM, HIGH_RAM], &[(HIGH, valid_block())])
}

fn stale_low_and_high() -> HoleMemory {
    memory_with(
        &[LOW_RAM, HIGH_RAM],
        &[(LOW, oversized_block()), (HIGH, unreachable_block())],
    )
}

fn assert_two_valid_blocks(result: Result<Rtt, Error>) {
    let Err(Error::MultipleControlBlocksFound(addresses)) = result else {
        panic!("expected two control blocks, got {result:?}");
    };
    assert_eq!(addresses, vec![LOW + 0x1000, HIGH]);
}

fn assert_unreachable_buffer(result: Result<Rtt, Error>) {
    assert!(
        matches!(
            result,
            Err(Error::BufferNotReachable {
                address: UNREACHABLE,
                ..
            })
        ),
        "{result:?}"
    );
}

#[test]
fn a_valid_block_in_a_later_range_is_found() {
    let region = ScanRegion::Ranges(vec![LOW_RAM, HIGH_RAM]);
    let target = ram_target(&[LOW_RAM, HIGH_RAM]);
    let rtt = Rtt::attach_region(&mut stale_low_valid_high(), &target, &region).unwrap();
    assert_eq!(rtt.ptr(), HIGH);
}

#[test]
fn valid_blocks_in_two_ranges_are_ambiguous_in_address_order() {
    let region = ScanRegion::Ranges(vec![HIGH_RAM, LOW_RAM]);
    let target = ram_target(&[LOW_RAM, HIGH_RAM]);
    assert_two_valid_blocks(Rtt::attach_region(
        &mut valid_low_and_high(),
        &target,
        &region,
    ));
}

#[test]
fn two_stale_ranges_answer_the_first_listed_ranges_error() {
    let region = ScanRegion::Ranges(vec![HIGH_RAM, LOW_RAM]);
    let target = ram_target(&[LOW_RAM, HIGH_RAM]);
    assert_unreachable_buffer(Rtt::attach_region(
        &mut stale_low_and_high(),
        &target,
        &region,
    ));
}

#[test]
fn attach_scans_every_ram_region() {
    let low_first = ram_target(&[LOW_RAM, HIGH_RAM]);
    let high_first = ram_target(&[HIGH_RAM, LOW_RAM]);

    let rtt = Rtt::attach(&mut stale_low_valid_high(), &low_first).unwrap();
    assert_eq!(rtt.ptr(), HIGH);
    let rtt = Rtt::attach(&mut valid_high_only(), &low_first).unwrap();
    assert_eq!(rtt.ptr(), HIGH);
    assert_two_valid_blocks(Rtt::attach(&mut valid_low_and_high(), &high_first));
    assert_unreachable_buffer(Rtt::attach(&mut stale_low_and_high(), &high_first));
}

#[test]
fn overlapping_ranges_report_one_block_once() {
    let mut memory = memory_with(&[LOW_RAM], &[(LOW + 0x1800, valid_block())]);
    let region = ScanRegion::Ranges(vec![LOW..LOW + 0x2000, LOW + 0x1000..LOW + 0x3000]);
    let rtt = Rtt::attach_region(&mut memory, &ram_target(&[LOW_RAM]), &region).unwrap();
    assert_eq!(rtt.ptr(), LOW + 0x1800);
}

// Range read errors

fn first_range_unreadable() -> HoleMemory {
    let mut memory = valid_high_only();
    memory.holes.push(LOW..LOW + 4);
    memory
}

#[test]
fn a_range_read_error_ends_attach_region() {
    let mut memory = first_range_unreadable();
    let result = Rtt::attach(&mut memory, &ram_target(&[LOW_RAM, HIGH_RAM]));
    assert!(matches!(result, Err(Error::Probe(_))), "{result:?}");
}

#[test]
fn find_control_block_still_leaves_out_an_unreadable_range() {
    let mut memory = first_range_unreadable();
    let target = ram_target(&[LOW_RAM, HIGH_RAM]);
    let found = Rtt::find_control_block(&mut memory, &target, &ScanRegion::Ram).unwrap();
    assert_eq!(found, HIGH);
}

#[test]
fn clear_control_block_still_clears_past_an_unreadable_range() {
    let mut memory = first_range_unreadable();
    let target = ram_target(&[LOW_RAM, HIGH_RAM]);
    Rtt::clear_control_block(&mut memory, &target, &ScanRegion::Ram).unwrap();
    assert_eq!(memory.writes, vec![(HIGH, vec![0; 16])]);
}

// Exact address

#[test]
fn an_exact_address_is_not_searched_past() {
    let mut memory = memory_with(
        &[LOW_RAM],
        &[(LOW, unreachable_block()), (LOW + 0x1000, valid_block())],
    );
    let result = Rtt::attach_region(
        &mut memory,
        &ram_target(&[LOW_RAM]),
        &ScanRegion::Exact(LOW),
    );
    assert_unreachable_buffer(result);
}

// Read error inside a match

#[test]
fn a_read_error_inside_a_match_ends_the_scan() {
    let mut memory = memory_with(
        &[LOW_RAM],
        &[(LOW, valid_block()), (LOW + 0x1000, valid_block())],
    );
    memory.holes.push(LOW + 24..LOW + 28);
    let result = Rtt::attach(&mut memory, &ram_target(&[LOW_RAM]));
    assert!(matches!(result, Err(Error::Probe(_))), "{result:?}");
}

// find_control_block keeps the first match of a range

#[test]
fn two_ids_in_one_range_find_and_clear_the_first() {
    let mut memory = memory_with(
        &[LOW_RAM],
        &[(LOW + 0x800, valid_block()), (LOW + 0x1000, valid_block())],
    );
    let target = ram_target(&[LOW_RAM]);
    let found = Rtt::find_control_block(&mut memory, &target, &ScanRegion::Ram).unwrap();
    assert_eq!(found, LOW + 0x800);

    Rtt::clear_control_block(&mut memory, &target, &ScanRegion::Ram).unwrap();
    assert_eq!(memory.writes, vec![(LOW + 0x800, vec![0; 16])]);
}

#[test]
fn an_empty_range_list_has_no_control_block_location() {
    let mut memory = memory_with(&[LOW_RAM], &[(LOW, valid_block())]);
    let result = Rtt::attach_region(
        &mut memory,
        &ram_target(&[LOW_RAM]),
        &ScanRegion::Ranges(Vec::new()),
    );
    assert!(
        matches!(result, Err(Error::NoControlBlockLocation)),
        "{result:?}"
    );
}

// A match past the end of its RAM

const RAM_END: u64 = LOW_RAM.end;
/// A stale header whose 8-channel table needs 192 bytes past it.
const STALE_AT: u64 = RAM_END - 64;

fn stale_past_ram_end() -> HoleMemory {
    memory_with(
        &[LOW_RAM],
        &[(LOW, valid_block()), (STALE_AT, header(8, 0))],
    )
}

fn assert_corrupted(result: &Result<Rtt, Error>) {
    assert!(
        matches!(result, Err(Error::ControlBlockCorrupted(_))),
        "{result:?}"
    );
}

#[test]
fn a_stale_id_whose_channel_table_passes_ram_end_is_skipped() {
    let rtt = Rtt::attach(&mut stale_past_ram_end(), &ram_target(&[LOW_RAM])).unwrap();
    assert_eq!(rtt.ptr(), LOW);
}

#[test]
fn a_stale_id_past_ram_end_alone_is_corrupted() {
    let mut memory = memory_with(&[LOW_RAM], &[(STALE_AT, header(8, 0))]);
    assert_corrupted(&Rtt::attach(&mut memory, &ram_target(&[LOW_RAM])));
}

#[test]
fn a_stale_id_past_ram_end_is_skipped_in_a_caller_range() {
    let region = ScanRegion::Ranges(vec![LOW_RAM]);
    let target = ram_target(&[LOW_RAM]);
    let rtt = Rtt::attach_region(&mut stale_past_ram_end(), &target, &region).unwrap();
    assert_eq!(rtt.ptr(), LOW);
}

#[test]
fn a_64_bit_channel_table_past_ram_end_is_skipped() {
    // 4 descriptors fit at 24 bytes each but not at 32
    let mut memory = memory_with(
        &[LOW_RAM],
        &[(LOW, header(1, 0)), (RAM_END - 120, header(4, 0))],
    );
    let target = RttTarget {
        is_64_bit: true,
        ..ram_target(&[LOW_RAM])
    };
    let rtt = Rtt::attach(&mut memory, &target).unwrap();
    assert_eq!(rtt.ptr(), LOW);
}

#[test]
fn a_table_just_past_ram_end_counts_the_header() {
    // One descriptor and the header need 48 bytes, 40 are left
    let mut memory = memory_with(&[LOW_RAM], &[(RAM_END - 40, header(1, 0))]);
    assert_corrupted(&Rtt::attach(&mut memory, &ram_target(&[LOW_RAM])));
}

#[test]
fn a_stale_id_whose_header_passes_ram_end_is_skipped() {
    let mut memory = memory_with(
        &[LOW_RAM, HIGH_RAM],
        &[(RAM_END - 16, Rtt::RTT_ID.to_vec()), (HIGH, valid_block())],
    );
    let rtt = Rtt::attach(&mut memory, &ram_target(&[LOW_RAM, HIGH_RAM])).unwrap();
    assert_eq!(rtt.ptr(), HIGH);
}

#[test]
fn a_header_past_ram_end_alone_names_address_and_size() {
    let mut memory = memory_with(&[LOW_RAM], &[(RAM_END - 16, Rtt::RTT_ID.to_vec())]);
    let result = Rtt::attach(&mut memory, &ram_target(&[LOW_RAM]));
    let Err(Error::ControlBlockCorrupted(message)) = result else {
        panic!("expected a corrupted control block, got {result:?}");
    };
    assert!(message.contains("0x20003ff0"), "{message}");
    assert!(message.contains("needs 24 bytes"), "{message}");
}

// The bound is the RAM, at or below its end

/// A block whose header ends where the second half of `LOW_RAM` starts.
const ACROSS: u64 = LOW + 0x2000 - 24;

#[test]
fn a_block_across_two_scan_ranges_of_one_ram_validates() {
    let mut memory = memory_with(&[LOW_RAM], &[(ACROSS, valid_block())]);
    let region = ScanRegion::Ranges(vec![LOW..LOW + 0x2000, LOW + 0x2000..RAM_END]);
    let rtt = Rtt::attach_region(&mut memory, &ram_target(&[LOW_RAM]), &region).unwrap();
    assert_eq!(rtt.ptr(), ACROSS);
}

#[test]
fn a_block_ending_at_ram_end_validates() {
    let at = RAM_END - valid_block().len() as u64;
    let mut memory = memory_with(&[LOW_RAM], &[(at, valid_block())]);
    let rtt = Rtt::attach(&mut memory, &ram_target(&[LOW_RAM])).unwrap();
    assert_eq!(rtt.ptr(), at);
}

#[test]
fn a_block_across_two_joined_ram_regions_validates() {
    let mut memory = memory_with(&[LOW_RAM], &[(ACROSS, valid_block())]);
    let target = shared_core(ram_target(&[LOW..LOW + 0x2000, LOW + 0x2000..RAM_END]));
    let rtt = Rtt::attach(&mut memory, &target).unwrap();
    assert_eq!(rtt.ptr(), ACROSS);
}

#[test]
fn a_block_in_the_larger_of_two_overlapping_ram_regions_validates() {
    let mut memory = memory_with(&[LOW_RAM], &[(ACROSS, valid_block())]);
    let target = ram_target(&[LOW..LOW + 0x2000, LOW_RAM]);
    let rtt = Rtt::attach(&mut memory, &target).unwrap();
    assert_eq!(rtt.ptr(), ACROSS);
}

#[test]
fn a_block_across_two_unjoined_ram_regions_is_corrupted() {
    let mut memory = memory_with(&[LOW_RAM], &[(ACROSS, valid_block())]);
    let target = ram_target(&[LOW..LOW + 0x2000, LOW + 0x2000..RAM_END]);
    assert_corrupted(&Rtt::attach(&mut memory, &target));
}

// No region, and the narrow paths

#[test]
fn an_id_outside_every_ram_region_is_a_probe_error() {
    let outside = 0x3000_0000..0x3000_0100;
    let mut memory = memory_with(
        &[LOW_RAM, outside.clone()],
        &[(outside.end - 32, header(8, 0))],
    );
    let region = ScanRegion::Ranges(vec![outside]);
    let result = Rtt::attach_region(&mut memory, &ram_target(&[LOW_RAM]), &region);
    assert!(matches!(result, Err(Error::Probe(_))), "{result:?}");
}

#[test]
fn an_exact_address_past_ram_end_is_a_probe_error() {
    let mut memory = memory_with(&[LOW_RAM], &[(STALE_AT, header(8, 0))]);
    let region = ScanRegion::Exact(STALE_AT);
    let result = Rtt::attach_region(&mut memory, &ram_target(&[LOW_RAM]), &region);
    assert!(matches!(result, Err(Error::Probe(_))), "{result:?}");
}
