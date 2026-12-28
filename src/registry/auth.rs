//! Which registry a command is about, and the token it is given.
//!
//! A registry is crates.io, one the configuration names (`[registries.
//! <name>] index`, `--registry <name>`), or an index URL (`--index`). Its
//! token is looked for where cargo's built-in `cargo:token` provider
//! looks, the first that is set:
//!
//! 1. `--token`;
//! 2. the environment: `CARGO_REGISTRY_TOKEN` for crates.io,
//!    `CARGO_REGISTRIES_<NAME>_TOKEN` for a named registry;
//! 3. the configuration (`registry.token`, `registries.<name>.token`);
//! 4. `$CARGO_HOME/credentials.toml` (or the older `credentials`), the
//!    same two keys: where [`save`] (`ship login`) writes.
//!
//! A registry given by `--index` has no name, so only `--token` can be its
//! token. A token is never printed, and never part of an error message.
//!
//! The credentials file is created with mode `0600` (through [`toctou`],
//! beneath the cargo home, following no link).
//!
//! # Not supported yet
//!
//! Credential providers other than `cargo:token` (`registry.
//! global-credential-providers`, `registries.<name>.credential-provider`,
//! `[credential-alias]`) and asymmetric tokens (`secret-key`): a
//! configuration that asks for one is refused, not ignored.

use super::{CRATES_IO_INDEX, Options, sparse_index};
use crate::config::Config;
use crate::install::unpack;
use crate::lock::SourceId;
use std::io::Write;
use toml::{Table, Value};

/// A registry a command talks to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// The name the configuration gives it; `None` for crates.io and for
    /// an `--index`.
    pub name: Option<String>,
    /// Its index as the configuration writes it: `sparse+https://...`, or
    /// [`SourceId::CRATES_IO`] for crates.io.
    pub index: String,
}

impl Target {
    /// crates.io.
    pub fn crates_io() -> Target {
        Target {
            name: None,
            index: SourceId::CRATES_IO.to_string(),
        }
    }

    /// Whether this is crates.io.
    pub fn is_crates_io(&self) -> bool {
        self.index == SourceId::CRATES_IO
    }

    /// The registry as lock files name it.
    pub fn source(&self) -> SourceId {
        match self.index.strip_prefix("sparse+") {
            Some(url) => SourceId::sparse(url),
            None => SourceId::registry(self.index.clone()),
        }
    }

    /// The URL of its sparse index.
    pub fn sparse_url(&self) -> Result<String, super::Error> {
        if self.is_crates_io() {
            Ok(CRATES_IO_INDEX.to_string())
        } else {
            sparse_index(&self.index)
        }
    }

    /// The name cargo's messages give it: `crates-io`, the configured
    /// name, or the index.
    pub fn display_name(&self) -> &str {
        match &self.name {
            Some(name) => name,
            None if self.is_crates_io() => "crates-io",
            None => &self.index,
        }
    }

    /// What `Updating ... index` says: `crates.io index`, or the name
    /// between backticks.
    pub fn index_shown(&self) -> String {
        if self.is_crates_io() {
            "crates.io index".to_string()
        } else {
            format!("`{}` index", self.display_name())
        }
    }

    /// The key of its table in the configuration and in the credentials
    /// file: `registry`, or `registries.<name>`; `None` without a name.
    fn key(&self) -> Option<String> {
        match &self.name {
            Some(name) => Some(format!("registries.{name}")),
            None if self.is_crates_io() => Some("registry".to_string()),
            None => None,
        }
    }

    /// The variable that can hold its token.
    pub fn token_var(&self) -> Option<String> {
        match &self.name {
            Some(name) => Some(format!(
                "CARGO_REGISTRIES_{}_TOKEN",
                name.to_ascii_uppercase().replace('-', "_")
            )),
            None if self.is_crates_io() => Some("CARGO_REGISTRY_TOKEN".to_string()),
            None => None,
        }
    }
}

/// The registry `--registry` or `--index` names; without either, the one
/// `registry.default` names, or crates.io.
pub fn target(
    cfg: &Config,
    options: &Options,
    registry: Option<&str>,
    index: Option<&str>,
) -> Result<Target, String> {
    if let Some(index) = index {
        return Ok(Target {
            name: None,
            index: index.to_string(),
        });
    }
    let name = match registry {
        Some(name) => name.to_string(),
        None => match cfg.cargo_str("registry.default") {
            Some(name) => name,
            None => return Ok(Target::crates_io()),
        },
    };
    named(options, &name)
}

/// The registry the configuration calls `name`.
pub fn named(options: &Options, name: &str) -> Result<Target, String> {
    if name == "crates-io" {
        return Ok(Target::crates_io());
    }
    let index = options
        .registry_index(name)
        .ok_or_else(|| format!("registry index was not found in any configuration: `{name}`"))?;
    Ok(Target {
        name: Some(name.to_string()),
        index,
    })
}

/// Refuses a configuration that hands tokens to a credential provider
/// other than cargo's built-in `cargo:token`.
fn check_provider(cfg: &Config, target: &Target) -> Result<(), String> {
    let only_token = |value: &Value| match value {
        Value::String(provider) => provider == "cargo:token",
        Value::Array(providers) => providers
            .iter()
            .all(|provider| provider.as_str() == Some("cargo:token")),
        _ => false,
    };
    let mut keys = vec!["registry.global-credential-providers".to_string()];
    if let Some(key) = target.key() {
        keys.push(format!("{key}.credential-provider"));
        keys.push(format!("{key}.secret-key"));
    }
    for key in keys {
        if let Some(value) = cfg.cargo(&key)
            && !only_token(&value)
        {
            return Err(format!(
                "`{key}`: credential providers other than `cargo:token` are not supported yet"
            ));
        }
    }
    Ok(())
}

/// The credentials file of the cargo home, parsed; empty when there is
/// none.
fn credentials() -> Result<(std::path::PathBuf, Table), String> {
    let home = crate::config::cargo_home().ok_or("cannot find the cargo home directory")?;
    for name in ["credentials.toml", "credentials"] {
        let path = home.join(name);
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let table = text.parse::<Table>().map_err(|e| {
                    // The text of the file is not for anyone's eyes.
                    format!(
                        "could not parse TOML configuration in `{}`: {}",
                        path.display(),
                        e.message()
                    )
                })?;
                return Ok((home, table));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("failed to read `{}`: {e}", path.display())),
        }
    }
    Ok((home, Table::new()))
}

fn lookup<'a>(table: &'a Table, key: &str) -> Option<&'a Value> {
    let mut parts = key.split('.');
    let mut value = table.get(parts.next()?)?;
    for part in parts {
        value = value.get(part)?;
    }
    Some(value)
}

/// The token for `target`, if there is one: `given` (`--token`), the
/// environment, the configuration, then the credentials file.
pub fn token(cfg: &Config, target: &Target, given: Option<&str>) -> Result<Option<String>, String> {
    if let Some(token) = given {
        return Ok(Some(token.to_string()));
    }
    check_provider(cfg, target)?;
    let Some(key) = target.key() else {
        return Ok(None);
    };
    let key = format!("{key}.token");
    // `Config::cargo` reads the variable cargo reads for the key.
    if let Some(Value::String(token)) = cfg.cargo(&key) {
        return Ok(Some(token));
    }
    if let Some(var) = target.token_var()
        && let Ok(token) = std::env::var(var)
        && !token.is_empty()
    {
        return Ok(Some(token));
    }
    let (_, stored) = credentials()?;
    Ok(lookup(&stored, &key)
        .and_then(Value::as_str)
        .map(str::to_string))
}

/// The token for `target`, which the command cannot do without: cargo's
/// error when there is none.
pub fn required_token(
    cfg: &Config,
    target: &Target,
    given: Option<&str>,
) -> Result<String, String> {
    if let Some(token) = token(cfg, target, given)? {
        return Ok(token);
    }
    Err(match (&target.name, target.token_var()) {
        (Some(name), Some(var)) => format!(
            "no token found for `{name}`, please run `ship login --registry {name}`\n\
             or use environment variable {var}"
        ),
        (None, Some(var)) => {
            format!("no token found, please run `ship login`\nor use environment variable {var}")
        }
        _ => "command-line argument --index requires --token to be specified".to_string(),
    })
}

/// Writes the credentials file: mode `0600`, beneath the cargo home.
fn store(home: &std::path::Path, table: &Table) -> Result<(), String> {
    std::fs::create_dir_all(home)
        .map_err(|e| format!("failed to create `{}`: {e}", home.display()))?;
    let dir = unpack::open_dir(home)?;
    let name = "credentials.toml";
    let failed = |e: &dyn std::fmt::Display| format!("failed to write `{name}`: {e}");
    let handle = match dir.create_file(name, 0o600) {
        Err(e) if e.kind() == toctou::oscall::ErrorKind::AlreadyExists => {
            dir.remove_file(name).map_err(|e| failed(&e))?;
            dir.create_file(name, 0o600)
        }
        other => other,
    }
    .map_err(|e| failed(&e))?;
    let text = toml::to_string(table).map_err(|e| failed(&e))?;
    let mut file = unpack::into_file(handle);
    file.write_all(text.as_bytes()).map_err(|e| failed(&e))
}

/// Keeps `token` as the token of `target` in the credentials file
/// (`ship login`).
pub fn save(target: &Target, token: &str) -> Result<(), String> {
    let key = target
        .key()
        .ok_or("a registry given by its index has no name to keep a token under")?;
    let (home, mut stored) = credentials()?;
    let mut table = &mut stored;
    for part in key.split('.') {
        let entry = table
            .entry(part.to_string())
            .or_insert_with(|| Value::Table(Table::new()));
        table = entry
            .as_table_mut()
            .ok_or_else(|| format!("`{part}` is not a table in the credentials file"))?;
    }
    table.insert("token".to_string(), Value::String(token.to_string()));
    store(&home, &stored)
}

/// Removes the token of `target` from the credentials file (`ship
/// logout`); `false` when there was none.
pub fn forget(target: &Target) -> Result<bool, String> {
    let key = target
        .key()
        .ok_or("a registry given by its index has no name to keep a token under")?;
    let (home, mut stored) = credentials()?;
    let mut table = &mut stored;
    for part in key.split('.') {
        match table.get_mut(part).and_then(Value::as_table_mut) {
            Some(inner) => table = inner,
            None => return Ok(false),
        }
    }
    if table.remove("token").is_none() {
        return Ok(false);
    }
    store(&home, &stored)?;
    Ok(true)
}

/// The token to send with the requests for the index at `index_url` (a
/// sparse index, without `sparse+`) when its registry asks for one
/// (`auth-required`).
pub fn token_for_index(cfg: &Config, options: &Options, index_url: &str) -> Option<String> {
    let target = if index_url.trim_end_matches('/') == CRATES_IO_INDEX {
        Target::crates_io()
    } else {
        let wanted = index_url.trim_end_matches('/');
        let (name, index) = options.registries.iter().find(|(_, index)| {
            index
                .strip_prefix("sparse+")
                .map(|url| url.trim_end_matches('/'))
                == Some(wanted)
        })?;
        Target {
            name: Some(name.clone()),
            index: index.clone(),
        }
    };
    token(cfg, &target, None).ok().flatten()
}
