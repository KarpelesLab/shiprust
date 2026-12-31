//! `ship publish`: assembles a package (`ship package`) and uploads it to
//! a registry.
//!
//! What cargo does, in its order:
//!
//! 1. The packages are those the command line selects; with `--workspace`
//!    the ones that say `publish = false` are left out, and one named
//!    alone is refused. A package that lists the registries it may go to
//!    (`publish = ["name"]`) is refused for any other; when nothing names
//!    a registry on the command line and the list has one name, that is
//!    the registry.
//! 2. The registry's index is asked whether the version is there already.
//! 3. The package is assembled and verified.
//! 4. `PUT <api>/api/v1/crates/new`: the metadata of the manifest as JSON
//!    and the `.crate` file, in cargo's framing, with the token in
//!    `Authorization`.
//! 5. The index is asked every second until it has the version, for
//!    `publish.timeout` seconds at most (60 by default; 0 does not wait).
//!
//! Several packages are assembled first, then uploaded in the order of
//! their dependencies, each one waited for before the next.
//!
//! `--dry-run` stops before the upload, and needs no token.
//!
//! # Tokens
//!
//! See [`crate::registry::auth`]. The token is sent to the `api` host of
//! the registry it belongs to, and nowhere else: redirects are not
//! followed.
//!
//! # What differs from cargo
//!
//! - The `.crate` file is not byte for byte cargo's (see `ship package`):
//!   its checksum in the registry is that of `ship`'s file.
//! - Credential providers other than `cargo:token` are refused.
//! - cargo uploads the packages of a workspace that do not depend on each
//!   other together; `ship` uploads them one by one.

use super::package::{self, Assembled, manifest::Item};
use super::{Failure, Outcome, Session};
use crate::cli::{PublishArgs, RegistryArgs};
use crate::json::Value as Json;
use crate::manifest::{Package, Publish};
use crate::registry::api::{Api, write_json};
use crate::registry::auth::{self, Target};
use crate::registry::{self, Lookup, Registry};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

/// A registry a command is to talk to.
pub(super) struct Connection {
    /// Which one.
    pub target: Target,
    /// How its index is read.
    pub options: registry::Options,
    /// Its web API.
    pub api: Api,
}

impl Connection {
    /// The name the registry has in `Uploaded ... to registry` and its
    /// like.
    pub fn registry_shown(&self) -> String {
        format!("registry `{}`", self.target.display_name())
    }
}

/// The options to read the index of `target` with.
pub(super) fn index_options(
    options: &registry::Options,
    target: &Target,
) -> Result<registry::Options, Failure> {
    Ok(options.for_index(&target.sparse_url().map_err(Failure::new)?))
}

/// Finds the registry `args` names, reads its `config.json` and gives its
/// web API; with `auth`, the token for it must be found.
pub(super) fn connect(
    session: &mut Session,
    args: &RegistryArgs,
    auth: bool,
) -> Result<Connection, Failure> {
    let mut options = registry::Options::from_config(&session.ctx.cfg).map_err(Failure::new)?;
    options.offline |= session.global.is_offline();
    let target = auth::target(
        &session.ctx.cfg,
        &options,
        args.registry.as_deref(),
        args.index.as_deref(),
    )?;
    not_replaced(&options, args, &target)?;
    connect_to(session, &options, target, args.token.as_deref(), auth)
}

/// Refuses, as cargo does, to take crates.io for the registry when
/// nothing names it and the configuration replaces it with another
/// source: what is meant is not clear, and a token is at stake.
pub(super) fn not_replaced(
    options: &registry::Options,
    args: &RegistryArgs,
    target: &Target,
) -> Result<(), Failure> {
    let replaced = options.local.is_some()
        || options.replacement.is_some()
        || options.index_url.trim_end_matches('/') != registry::CRATES_IO_INDEX;
    if !(replaced && target.is_crates_io() && args.registry.is_none() && args.index.is_none()) {
        return Ok(());
    }
    // A registry with a name in `[registries]` can be given to `--registry`.
    let named = options
        .registry_name(&options.index_url)
        .filter(|_| options.local.is_none() && options.replacement.is_none());
    if let Some(name) = named {
        return Err(Failure::new(format!(
            "crates-io is replaced with remote registry {name};\n\
             include `--registry {name}` or `--registry crates-io`"
        )));
    }
    let source = if let Some(dir) = &options.replacement {
        format!("dir {}", dir.display())
    } else if let Some(dir) = &options.local {
        format!("registry `{}`", dir.display())
    } else {
        let name = options.mirror.as_ref().unwrap_or(&options.index_url);
        format!("registry `{name}`")
    };
    Err(Failure::new(format!(
        "crates-io is replaced with non-remote-registry source {source};\n\
         include `--registry crates-io` to use crates.io"
    )))
}

/// [`connect`], for a registry that is known already.
pub(super) fn connect_to(
    session: &mut Session,
    options: &registry::Options,
    target: Target,
    token: Option<&str>,
    auth: bool,
) -> Result<Connection, Failure> {
    if options.offline {
        return Err(Failure::new(
            "attempting to make an HTTP request, but --offline was specified",
        ));
    }
    // Before anything is asked of anyone: a missing token is the user's
    // to fix first.
    let token = match auth {
        true => Some(auth::required_token(&session.ctx.cfg, &target, token)?),
        false => None,
    };
    let options = index_options(options, &target)?;
    session.shell.status("Updating", target.index_shown());
    let config = Registry::with_options(options.clone())
        .config()
        .map_err(Failure::new)?;
    let Some(host) = &config.api else {
        return Err(Failure::new(format!(
            "registry `{}` does not support API commands",
            target.display_name()
        )));
    };
    Ok(Connection {
        api: Api::new(host, token),
        target,
        options,
    })
}

/// Whether the index of the registry has `version` of the crate `name`.
fn published(options: &registry::Options, name: &str, version: &str) -> Result<bool, Failure> {
    // A registry of its own each time: one asks the server once.
    let registry = Registry::with_options(options.clone());
    let lookup = registry
        .query_many(&[name], &mut |_| {})
        .into_iter()
        .next()
        .ok_or_else(|| Failure::new("internal error: no answer from the index"))?
        .map_err(Failure::new)?;
    Ok(match lookup {
        Lookup::Found(file) => file
            .entries
            .iter()
            .any(|entry| entry.name == name && entry.vers == version),
        Lookup::NotFound => false,
    })
}

/// A requirement as the `semver` crate prints it, which is what cargo
/// sends: `^1` for `1`, `>=1, <2` for `>= 1, < 2`.
fn canonical_req(req: &str) -> String {
    let parts: Vec<String> = req
        .split(',')
        .map(|part| {
            let part = part.trim();
            let digits = part.find(|c: char| c.is_ascii_digit() || c == '*');
            let (op, version) = part.split_at(digits.unwrap_or(0));
            let op = op.trim();
            let version = version.trim();
            if op.is_empty() && !version.contains(['*', 'x', 'X']) {
                format!("^{version}")
            } else {
                format!("{op}{version}")
            }
        })
        .collect();
    parts.join(", ")
}

/// `item` as JSON.
fn json_of(item: &Item) -> Json {
    match item {
        Item::Str(text) | Item::Date(text) => Json::String(text.clone()),
        Item::Int(number) => Json::Number(*number as f64),
        Item::Float(number) => Json::Number(*number),
        Item::Bool(flag) => Json::Bool(*flag),
        Item::Array(items) => Json::Array(items.iter().map(json_of).collect()),
        Item::Table(entries) => Json::Object(
            entries
                .iter()
                .map(|(name, item)| (name.clone(), json_of(item)))
                .collect(),
        ),
    }
}

/// The metadata cargo sends with a `.crate` file, for the registry
/// `target`.
fn metadata(one: &Assembled, target: &Target) -> String {
    let normalized = &one.normalized;
    let text = |key: &str| package::optional(normalized.package(key).and_then(Item::as_str));
    let list = |key: &str| {
        package::strings(
            &normalized
                .package(key)
                .map(Item::strings)
                .unwrap_or_default(),
        )
    };
    let deps = normalized
        .deps
        .iter()
        .map(|dep| {
            let name = dep.package.as_ref().unwrap_or(&dep.key);
            let mut members = vec![
                ("optional".to_string(), Json::Bool(dep.optional)),
                (
                    "default_features".to_string(),
                    Json::Bool(dep.default_features),
                ),
                ("name".to_string(), Json::String(name.clone())),
                ("features".to_string(), package::strings(&dep.features)),
                (
                    "version_req".to_string(),
                    Json::String(canonical_req(&dep.version_req)),
                ),
                (
                    "target".to_string(),
                    package::optional(dep.target.as_deref()),
                ),
                ("kind".to_string(), Json::String(dep.kind.to_string())),
            ];
            if let Some(registry) = package::dep_registry(dep, target) {
                members.push(("registry".to_string(), Json::String(registry)));
            }
            if dep.package.is_some() {
                members.push((
                    "explicit_name_in_toml".to_string(),
                    Json::String(dep.key.clone()),
                ));
            }
            Json::Object(members)
        })
        .collect();
    let badges = normalized
        .doc
        .iter()
        .find(|(name, _)| name == "badges")
        .map_or(Json::Object(Vec::new()), |(_, item)| json_of(item));
    let (readme_file, readme) = match &one.readme {
        Some((name, text)) => (Json::String(name.clone()), Json::String(text.clone())),
        None => (Json::Null, Json::Null),
    };
    let value = Json::Object(vec![
        ("name".to_string(), Json::String(one.package.name.clone())),
        (
            "vers".to_string(),
            Json::String(one.package.version.clone()),
        ),
        ("deps".to_string(), Json::Array(deps)),
        ("features".to_string(), package::features(normalized)),
        ("authors".to_string(), list("authors")),
        ("description".to_string(), text("description")),
        ("documentation".to_string(), text("documentation")),
        ("homepage".to_string(), text("homepage")),
        ("readme".to_string(), readme),
        ("readme_file".to_string(), readme_file),
        ("keywords".to_string(), list("keywords")),
        ("categories".to_string(), list("categories")),
        ("license".to_string(), text("license")),
        ("license_file".to_string(), text("license-file")),
        ("repository".to_string(), text("repository")),
        ("badges".to_string(), badges),
        ("links".to_string(), text("links")),
        ("rust_version".to_string(), text("rust-version")),
    ]);
    let mut out = String::new();
    write_json(&mut out, &value);
    out
}

/// How long the index is waited for: `publish.timeout`, in seconds.
fn timeout(session: &Session) -> Duration {
    let seconds = match session.ctx.cfg.cargo("publish.timeout") {
        Some(toml::Value::Integer(seconds)) => seconds.max(0) as u64,
        _ => 60,
    };
    Duration::from_secs(seconds)
}

/// Which of `selected` are published, and where: the first step of the
/// module documentation.
fn plan(
    session: &mut Session,
    options: &registry::Options,
    args: &PublishArgs,
    selected: &[&Package],
) -> Result<(Target, Vec<PathBuf>), Failure> {
    let target = package::target_for(session, options, &args.package, selected)?;
    not_replaced(options, &args.package.registry, &target)?;
    let mut left_out = Vec::new();
    for package in selected {
        match &package.publish {
            Publish::Anywhere => {}
            Publish::Never if args.package.build.workspace => left_out.push(package.dir.clone()),
            Publish::Never => {
                return Err(Failure::new(format!(
                    "`{}` cannot be published.\n`package.publish` must be set to `true` or a \
                     non-empty list in Cargo.toml to publish.",
                    package.name
                )));
            }
            Publish::Registries(allowed) => {
                // An `--index` has no name to be listed under.
                let listed = args.package.registry.index.is_some()
                    || allowed.iter().any(|name| name == target.display_name());
                if !listed {
                    return Err(Failure::new(format!(
                        "`{}` cannot be published.\nThe registry `{}` is not listed in the \
                         `package.publish` value in Cargo.toml.",
                        package.name,
                        target.display_name()
                    )));
                }
            }
        }
    }
    Ok((target, left_out))
}

/// `ship publish`.
pub fn publish(session: &mut Session, args: &PublishArgs) -> Outcome {
    let mut connection = None;
    let assembled =
        package::assemble(session, &args.package, &mut |session, options, selected| {
            let (target, left_out) = plan(session, options, args, selected)?;
            let token = args.package.registry.token.as_deref();
            let found = connect_to(session, options, target.clone(), token, !args.dry_run)?;
            for package in selected {
                if !left_out.contains(&package.dir)
                    && published(&found.options, &package.name, &package.version)?
                {
                    return Err(Failure::new(format!(
                        "crate {}@{} already exists on {}",
                        package.name,
                        package.version,
                        target.index_shown()
                    )));
                }
            }
            connection = Some(found);
            Ok((target, left_out))
        })?;
    let Some(connection) = connection else {
        return Err(Failure::new("internal error: no registry to publish to"));
    };
    let wait = timeout(session);
    for one in &assembled {
        let brief = format!("{} v{}", one.package.name, one.package.version);
        session.shell.status("Uploading", one.shown());
        if args.dry_run {
            session.shell.warning("aborting upload due to dry run");
            continue;
        }
        let warnings = connection
            .api
            .publish(&metadata(one, &connection.target), &one.bytes)
            .map_err(|e| {
                Failure::new(format!(
                    "failed to publish {brief} to registry at {}\n\nCaused by:\n  {}",
                    connection.api.host(),
                    e.replace('\n', "\n  ")
                ))
            })?;
        for warning in warnings {
            session.shell.warning(warning);
        }
        let registry = connection.registry_shown();
        session
            .shell
            .status("Uploaded", format_args!("{brief} to {registry}"));
        if wait.is_zero() {
            continue;
        }
        session.shell.note(format_args!(
            "waiting for {brief} to be available at {registry}\nhelp: you may press ctrl-c to \
             skip waiting; the crate should be available shortly"
        ));
        let started = Instant::now();
        let mut available = false;
        loop {
            // An index that cannot be read now may be read later.
            if published(&connection.options, &one.package.name, &one.package.version)
                .unwrap_or(false)
            {
                available = true;
                break;
            }
            if started.elapsed() >= wait {
                break;
            }
            std::thread::sleep(Duration::from_secs(1).min(wait));
        }
        if available {
            session
                .shell
                .status("Published", format_args!("{brief} at {registry}"));
        } else {
            session.shell.warning(format_args!(
                "timed out waiting for {brief} to be available in {registry}"
            ));
            session.shell.note(
                "the registry may have a backlog that is delaying making the crate available. \
                 The crate should be available soon.",
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requirements_are_sent_as_semver_prints_them() {
        for (written, sent) in [
            ("1", "^1"),
            ("0.3.0", "^0.3.0"),
            ("^1.2", "^1.2"),
            ("~1.2", "~1.2"),
            (">= 1.0, < 2", ">=1.0, <2"),
            ("= 1.0.0", "=1.0.0"),
            ("*", "*"),
            ("1.*", "1.*"),
        ] {
            assert_eq!(canonical_req(written), sent, "{written}");
        }
    }
}
