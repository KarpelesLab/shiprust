//! `ship owner`: who may publish a crate.
//!
//! `--add <login>` invites, `--remove <login>` removes, `--list` prints
//! the owners; in that order when several are given. Without a crate, the
//! package of the current directory. The calls are `PUT`, `DELETE` and
//! `GET <api>/api/v1/crates/<crate>/owners`, with the token of the
//! registry ([`crate::registry::auth`]).

use super::publish::connect;
use super::yank::crate_name;
use super::{Failure, Outcome, Session};
use crate::cli::OwnerArgs;
use std::process::ExitCode;

/// `ship owner`.
pub fn owner(session: &mut Session, args: &OwnerArgs) -> Outcome {
    let name = crate_name(session, args.krate.as_deref())?;
    let connection = connect(session, &args.registry, true)?;
    let failed = |doing: &str, e: String| {
        Failure::new(format!(
            "failed to {doing} crate `{name}` on registry at {}\n\nCaused by:\n  {}",
            connection.api.host(),
            e.replace('\n', "\n  ")
        ))
    };
    if !args.add.is_empty() {
        let said = connection
            .api
            .change_owners(&name, &args.add, false)
            .map_err(|e| failed("invite owners to", e))?;
        session.shell.status("Owner", said);
    }
    if !args.remove.is_empty() {
        session.shell.status(
            "Owner",
            format_args!("removing {:?} from crate {name}", args.remove),
        );
        connection
            .api
            .change_owners(&name, &args.remove, true)
            .map_err(|e| failed("remove owners from", e))?;
    }
    if args.list {
        let owners = connection
            .api
            .owners(&name)
            .map_err(|e| failed("list owners of", e))?;
        for owner in owners {
            match owner.name {
                Some(full) => println!("{} ({full})", owner.login),
                None => println!("{}", owner.login),
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}
