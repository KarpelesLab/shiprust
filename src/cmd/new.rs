//! `ship new` and `ship init`.

use super::{Failure, Outcome, Session};
use crate::cli::NewArgs;

/// `ship new`, and `ship init` with `init`.
pub fn new(_: &mut Session, _: &NewArgs, init: bool) -> Outcome {
    let name = if init { "init" } else { "new" };
    Err(Failure::new(format!("`{name}` is not supported yet")))
}
