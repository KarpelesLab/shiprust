//! `ship search`: the crates of a registry that match some words.
//!
//! `GET <api>/api/v1/crates?q=<words>&per_page=<limit>`, without a token.
//! The answer is printed as cargo prints it, ready to be pasted into a
//! manifest:
//!
//! ```text
//! serde = "1.0.0"        # A serialization framework
//! serde_json = "1.0.0"   # JSON for serde
//! ... and 1234 crates more (use --limit N to see more)
//! ```
//!
//! `--limit` is 10 by default and 100 at most.
//! When something was found, a note about `ship info` ends it, as
//! cargo's does.

use super::publish::connect;
use super::{Failure, Outcome, Session};
use crate::cli::SearchArgs;
use std::process::ExitCode;

/// `ship search`.
pub fn search(session: &mut Session, args: &SearchArgs) -> Outcome {
    let limit = args.limit.unwrap_or(10).min(100);
    let connection = connect(session, &args.registry, false)?;
    let query = args.query.join("+");
    let (found, total) = connection.api.search(&query, limit).map_err(|e| {
        Failure::new(format!(
            "failed to retrieve search results from the registry at {}\n\nCaused by:\n  {}",
            connection.api.host(),
            e.replace('\n', "\n  ")
        ))
    })?;
    let names: Vec<String> = found
        .iter()
        .map(|krate| format!("{} = \"{}\"", krate.name, krate.max_version))
        .collect();
    let width = names
        .iter()
        .map(|name| name.chars().count())
        .max()
        .unwrap_or(0);
    for (name, krate) in names.iter().zip(&found) {
        match &krate.description {
            Some(description) => {
                let description = description.trim().replace('\n', " ");
                println!("{name:<width$}    # {description}");
            }
            None => println!("{name}"),
        }
    }
    let more = total.saturating_sub(u64::from(limit));
    if more > 0 {
        println!("... and {more} crates more (use --limit N to see more)");
    }
    if total > 0 {
        session
            .shell
            .note("to learn more about a package, run `ship info <name>`");
    }
    Ok(ExitCode::SUCCESS)
}
