//! `ship yank`: takes a version of a crate out of a registry's index, or
//! puts it back (`--undo`).
//!
//! `ship yank <crate>@<version>` or `ship yank <crate> --version
//! <version>`; without a crate, the package of the current directory.
//! `DELETE <api>/api/v1/crates/<crate>/<version>/yank`, or `PUT
//! .../unyank`, with the token of the registry
//! ([`crate::registry::auth`]).

use super::publish::connect;
use super::{Failure, Outcome, Session};
use crate::cli::YankArgs;
use crate::manifest::Workspace;
use std::process::ExitCode;

/// The crate a command is about: the one given, or the package of the
/// current directory.
pub(super) fn crate_name(session: &Session, given: Option<&str>) -> Result<String, Failure> {
    if let Some(name) = given {
        return Ok(name.to_string());
    }
    let ws = Workspace::load(&session.ctx.cwd, None).map_err(Failure::new)?;
    match ws.current {
        Some(current) => Ok(ws.members[current].name.clone()),
        None => Err(Failure::new(
            "no crate was named, and the current directory is not a package",
        )),
    }
}

/// `ship yank`.
pub fn yank(session: &mut Session, args: &YankArgs) -> Outcome {
    let (krate, version) = match args.krate.as_deref().and_then(|k| k.split_once('@')) {
        Some((name, version)) => {
            if args.version.is_some() {
                return Err(Failure::new(
                    "cannot specify both `@<VERSION>` and `--version <VERSION>`",
                ));
            }
            (Some(name), Some(version.to_string()))
        }
        None => (args.krate.as_deref(), args.version.clone()),
    };
    let name = crate_name(session, krate)?;
    let Some(version) = version else {
        return Err(Failure::new("`--version` is required"));
    };
    let connection = connect(session, &args.registry, true)?;
    let (verb, doing) = if args.undo {
        ("Unyank", "undo a yank")
    } else {
        ("Yank", "yank")
    };
    session.shell.status(verb, format_args!("{name}@{version}"));
    connection
        .api
        .yank(&name, &version, args.undo)
        .map_err(|e| {
            Failure::new(format!(
                "failed to {doing} from the registry at {}\n\nCaused by:\n  {}",
                connection.api.host(),
                e.replace('\n', "\n  ")
            ))
        })?;
    Ok(ExitCode::SUCCESS)
}
