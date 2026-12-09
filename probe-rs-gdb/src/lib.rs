//! The GDB target description and memory map of probe-rs cores.
//!
//! The code is built from the probe-rs GDB server's code; `EXTRACTION.md` lists where
//! it differs. The crate opens no probe and serves no protocol.

pub mod description;

pub use description::{
    DescribedRegister, RegisterSource, TargetDescription, build_target_description, gdb_memory_map,
};
