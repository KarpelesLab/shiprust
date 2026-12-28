//! Per-project target directory outside the source tree.
//!
//! Not implemented yet.

use crate::Ctx;
use std::process::Command;

/// Points cargo at the per-project target directory, unless one was chosen
/// explicitly.
pub fn apply(_ctx: &Ctx, _cmd: &mut Command) -> Result<(), String> {
    Ok(())
}
