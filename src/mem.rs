//! Sizes the build to the available memory and keeps it out of swap.
//!
//! Not implemented yet.

use crate::Ctx;
use std::process::Command;

/// Limits build parallelism to what the available memory allows and keeps the
/// build from swapping. May replace `cmd` with a wrapper around it.
pub fn apply(_ctx: &Ctx, _cmd: &mut Command) -> Result<(), String> {
    Ok(())
}
