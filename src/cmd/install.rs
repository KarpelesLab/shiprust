//! `ship install` and `ship uninstall`.

use super::{Failure, Outcome, Session};
use crate::cli::{InstallArgs, UninstallArgs};

/// `ship install`.
pub fn install(_: &mut Session, _: &InstallArgs) -> Outcome {
    Err(Failure::new("`install` is not supported yet"))
}

/// `ship uninstall`.
pub fn uninstall(_: &mut Session, _: &UninstallArgs) -> Outcome {
    Err(Failure::new("`uninstall` is not supported yet"))
}
