//! `ship vendor`: not written yet.
//!
//! The command line is parsed as cargo's (`[path]`, `--no-delete`,
//! `-s`/`--sync`, `--respect-source-config`, `--versioned-dirs`), so that
//! what is asked is refused clearly and not misread.

use super::{Failure, Outcome, Session};
use crate::cli::VendorArgs;

/// `ship vendor`.
pub fn vendor(_: &mut Session, _: &VendorArgs) -> Outcome {
    Err(Failure::new("`ship vendor` is not supported yet"))
}
