//! `ship login` and `ship logout`: the token of a registry, kept in
//! `$CARGO_HOME/credentials.toml` where cargo keeps it.
//!
//! `ship login [--registry <name>] [token]` reads the token from the
//! argument or, better, from standard input (one line), and writes it
//! under `[registry]` for crates.io or `[registries.<name>]`. The file is
//! created with mode `0600`. `ship logout` removes it from there; the
//! registry is not told, so the token stays valid.
//!
//! The token is never printed.
//!
//! # What differs from cargo
//!
//! - Only cargo's built-in `cargo:token` provider exists: a configuration
//!   that names another credential provider is refused.
//! - The registry is not asked for anything but its `config.json`, which
//!   says where tokens are made.

use super::publish::{index_options, not_replaced};
use super::{Failure, Outcome, Session};
use crate::cli::{LoginArgs, RegistryArgs};
use crate::registry::auth::{self, Target};
use crate::registry::{self, Registry};
use std::process::ExitCode;

/// The registry `args` names.
fn target(session: &Session, args: &RegistryArgs) -> Result<(registry::Options, Target), Failure> {
    let mut options = registry::Options::from_config(&session.ctx.cfg).map_err(Failure::new)?;
    options.offline |= session.global.is_offline();
    let target = auth::target(&session.ctx.cfg, &options, args.registry.as_deref(), None)?;
    not_replaced(&options, args, &target)?;
    Ok((options, target))
}

/// `ship login`.
pub fn login(session: &mut Session, args: &LoginArgs) -> Outcome {
    let (options, target) = target(session, &args.registry)?;
    // Checks the configuration too: a credential provider is refused.
    auth::token(&session.ctx.cfg, &target, None)?;
    let token = match &args.token {
        Some(token) => {
            session.shell.warning(
                "`ship login <token>` leaves the token in the history of the shell; give it on \
                 standard input instead",
            );
            token.clone()
        }
        None => {
            // Where tokens are made, when the registry can be asked.
            let api = (!options.offline)
                .then(|| {
                    let options = index_options(&options, &target).ok()?;
                    session.shell.status("Updating", target.index_shown());
                    Registry::with_options(options).config().ok()?.api.clone()
                })
                .flatten();
            match api {
                Some(api) => println!(
                    "please paste the token found on {}/me below",
                    api.trim_end_matches('/')
                ),
                None => println!("please paste the token for {} below", target.display_name()),
            }
            let mut line = String::new();
            std::io::stdin()
                .read_line(&mut line)
                .map_err(|e| format!("failed to read the token from standard input: {e}"))?;
            line
        }
    };
    // What a web page shows to be pasted may be the whole command.
    let token = token.trim();
    let token = token.strip_prefix("cargo login ").unwrap_or(token).trim();
    if token.is_empty() {
        return Err(Failure::new("please provide a non-empty token"));
    }
    if !token.bytes().all(|b| (0x21..0x7f).contains(&b)) {
        // It goes into a header.
        return Err(Failure::new(
            "the token has characters that cannot be sent in an HTTP header: only visible \
             ASCII characters are allowed",
        ));
    }
    auth::save(&target, token)?;
    session.shell.status(
        "Login",
        format_args!("token for `{}` saved", target.display_name()),
    );
    Ok(ExitCode::SUCCESS)
}

/// `ship logout`.
pub fn logout(session: &mut Session, args: &RegistryArgs) -> Outcome {
    let (_, target) = target(session, args)?;
    let name = target.display_name();
    if !auth::forget(&target)? {
        session.shell.status(
            "Logout",
            format_args!("not currently logged in to `{name}`"),
        );
        return Ok(ExitCode::SUCCESS);
    }
    session.shell.status(
        "Logout",
        format_args!("token for `{name}` has been removed from local storage"),
    );
    let place = if target.is_crates_io() {
        "<https://crates.io/me>".to_string()
    } else {
        format!("the `{name}` website")
    };
    session.shell.note(format_args!(
        "This does not revoke the token on the registry server.\n    If you need to revoke the \
         token, visit {place} and follow the instructions there."
    ));
    Ok(ExitCode::SUCCESS)
}
