//! Removes old build artifacts: `ship gc`, and automatically.
//!
//! Not implemented yet.

use crate::Ctx;
use std::process::Command;

use std::process::ExitCode;

/// The `ship gc` subcommand.
pub fn main(_ctx: &Ctx) -> Result<ExitCode, String> {
    Err("gc is not implemented yet".into())
}

/// Starts a background cleanup when one is due. `cmd` is the cargo command
/// about to run (its environment tells where the target directory is).
pub fn apply(_ctx: &Ctx, _cmd: &mut Command) -> Result<(), String> {
    Ok(())
}
