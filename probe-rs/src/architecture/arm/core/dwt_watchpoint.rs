//! DWT data watchpoints shared by the Armv6-M and Armv7-M cores.

use super::armv7m::Demcr;
use crate::{
    architecture::arm::{
        component::dwt::{Comp, Ctrl, Function, Mask},
        memory::ArmMemoryInterface,
    },
    core::{MemoryMappedRegister, WatchpointAccess},
    error::{Error, WatchpointError},
};

// The DWT data address watchpoints: ARMv6-M Architecture Reference Manual C1.8 and ARMv7-M
// Architecture Reference Manual (DDI 0403E.e) C1.8. The address-match values are the same on both.

/// The base address of the DWT. The register offsets of `Ctrl`, `Comp`, `Mask` and `Function`
/// are relative to it.
const DWT_BASE: u64 = 0xE000_1000;
/// The distance between the registers of two neighbouring comparators.
const COMPARATOR_STRIDE: u64 = 0x10;
/// MASK: the number of low address bits the comparison ignores. 2 watches one aligned word.
const MASK_WORD: u32 = 2;
/// FUNCTION values: disabled, and a watchpoint on a read, a write or either.
const FUNCTION_DISABLED: u32 = 0b0000;
const FUNCTION_READ: u32 = 0b0101;
const FUNCTION_WRITE: u32 = 0b0110;
const FUNCTION_READ_WRITE: u32 = 0b0111;

/// The COMP, MASK and FUNCTION values of a watchpoint on the word at `address`.
pub(super) fn watchpoint_registers(
    address: u32,
    access: WatchpointAccess,
) -> Result<(u32, u32, u32), Error> {
    if !address.is_multiple_of(4) {
        return Err(WatchpointError::NotWordAligned(address.into()).into());
    }
    let function = match access {
        WatchpointAccess::Read => FUNCTION_READ,
        WatchpointAccess::Write => FUNCTION_WRITE,
        WatchpointAccess::ReadWrite => FUNCTION_READ_WRITE,
    };
    Ok((address, MASK_WORD, function))
}

/// The address of register `R` of comparator `unit`.
fn comparator_register<R: MemoryMappedRegister<u32>>(unit: usize) -> u64 {
    DWT_BASE + R::ADDRESS_OFFSET + COMPARATOR_STRIDE * unit as u64
}

/// Sets DEMCR.TRCENA when it is clear. Armv6-M calls the bit DWTENA. The comparators are idle
/// without it.
///
/// It stays set until detach writes DEMCR 0, since a trace user may need it (ARMv7-M ARM C1.6.5).
pub(super) fn enable_dwt(memory: &mut dyn ArmMemoryInterface) -> Result<(), Error> {
    let mut demcr = Demcr(memory.read_word_32(Demcr::get_mmio_address())?);
    if !demcr.trcena() {
        demcr.set_trcena(true);
        memory.write_word_32(Demcr::get_mmio_address(), demcr.into())?;
    }
    Ok(())
}

/// Returns NUMCOMP, the number of comparators.
pub(super) fn units(memory: &mut dyn ArmMemoryInterface) -> Result<u32, Error> {
    let ctrl = Ctrl(memory.read_word_32(DWT_BASE + Ctrl::ADDRESS_OFFSET)?);
    Ok(ctrl.numcomp().into())
}

/// Returns the watched address of each comparator, `None` when its FUNCTION is disabled.
///
/// On Armv7-M each FUNCTION read clears MATCHED, so read MATCHED before any listing
/// (DDI 0403E.e C1.8.17).
pub(super) fn in_use(
    memory: &mut dyn ArmMemoryInterface,
    units: u32,
) -> Result<Vec<Option<u64>>, Error> {
    let units = units as usize;
    let mut watchpoints = Vec::with_capacity(units);
    for unit in 0..units {
        let function = Function(memory.read_word_32(comparator_register::<Function>(unit))?);
        if function.function() == FUNCTION_DISABLED {
            watchpoints.push(None);
        } else {
            let comp = memory.read_word_32(comparator_register::<Comp>(unit))?;
            watchpoints.push(Some(comp.into()));
        }
    }
    Ok(watchpoints)
}

/// Programs comparator `unit` with FUNCTION written last, then flushes.
pub(super) fn write(
    memory: &mut dyn ArmMemoryInterface,
    unit: usize,
    (comp, mask, function): (u32, u32, u32),
) -> Result<(), Error> {
    // Disable it first, so a half-set comparator never matches.
    memory.write_word_32(comparator_register::<Function>(unit), FUNCTION_DISABLED)?;
    memory.write_word_32(comparator_register::<Comp>(unit), comp)?;
    memory.write_word_32(comparator_register::<Mask>(unit), mask)?;
    memory.write_word_32(comparator_register::<Function>(unit), function)?;
    memory.flush()?;
    Ok(())
}

/// Disables comparator `unit`, then flushes.
pub(super) fn clear(memory: &mut dyn ArmMemoryInterface, unit: usize) -> Result<(), Error> {
    memory.write_word_32(comparator_register::<Function>(unit), FUNCTION_DISABLED)?;
    memory.flush()?;
    Ok(())
}

/// Disables each of the `units` comparators without reading them, then flushes once.
pub(super) fn clear_all(memory: &mut dyn ArmMemoryInterface, units: u32) -> Result<(), Error> {
    for unit in 0..units as usize {
        memory.write_word_32(comparator_register::<Function>(unit), FUNCTION_DISABLED)?;
    }
    memory.flush()?;
    Ok(())
}

/// Armv6-M and Armv7-M test fixtures, with the addresses as literals.
#[cfg(test)]
pub(super) mod test_support {
    use crate::architecture::arm::core::mock::MockProbe;

    // ARMv6-M ARM (DDI 0419E) and ARMv7-M ARM (DDI 0403E.e) C1.6.5 and C1.8
    pub(crate) const DEMCR: u64 = 0xE000_EDFC;
    pub(crate) const DWT_CTRL: u64 = 0xE000_1000;
    #[cfg(feature = "builtin-targets")]
    pub(crate) const TWO_COMPARATORS: u32 = 2 << 28;
    pub(crate) const ADDRESS: u32 = 0x2000_0100;
    const MASK_WORD: u32 = 2;

    pub(crate) fn comp(unit: u64) -> u64 {
        0xE000_1020 + 16 * unit
    }

    fn mask(unit: u64) -> u64 {
        comp(unit) + 4
    }

    pub(crate) fn function(unit: u64) -> u64 {
        comp(unit) + 8
    }

    // FUNCTION 0, COMP, MASK, then the access code
    pub(crate) fn expect_set(probe: &mut MockProbe, unit: u64, address: u32, function_value: u32) {
        probe.expected_write(function(unit), 0);
        probe.expected_write(comp(unit), address);
        probe.expected_write(mask(unit), MASK_WORD);
        probe.expected_write(function(unit), function_value);
    }

    #[cfg(feature = "builtin-targets")]
    pub(crate) fn builtin_target(name: &str) -> crate::Target {
        crate::config::Registry::from_builtin_families()
            .get_target_by_name(name)
            .unwrap()
    }
}
