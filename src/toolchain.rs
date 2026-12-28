//! Picks the cargo to run, including `ship +toolchain ...`.
//!
//! Not implemented yet.

use crate::Ctx;
use std::process::Command;

/// The command for the real cargo, for the toolchain this invocation asks for.
pub fn command(_ctx: &Ctx) -> Result<Command, String> {
    Ok(Command::new("cargo"))
}
