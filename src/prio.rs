//! Lowers the CPU and I/O priority of the build.
//!
//! Not implemented yet.

use crate::Ctx;
use std::process::Command;

/// Lowers the priority of this process, which cargo and everything it starts
/// inherit.
pub fn apply(_ctx: &Ctx, _cmd: &mut Command) -> Result<(), String> {
    Ok(())
}
