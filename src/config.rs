//! Cargo configuration lookup.
//!
//! `ship` reads its settings from the same hierarchical `config.toml` files
//! cargo uses (`.cargo/config.toml` in the current directory and each parent,
//! then `$CARGO_HOME/config.toml`), under a `[ship]` table. Each setting can
//! also be given as an environment variable: `[ship] gc-max-age` is
//! `SHIP_GC_MAX_AGE`. The environment wins.
//!
//! Each feature module reads and documents its own keys through the accessors
//! here; there is no central list of keys.
//!
//! Cargo's own keys (`build.jobs`, `target.<triple>.linker`, ...) are read
//! with [`Config::cargo`], in cargo's order of precedence: a `--config`
//! argument of the command line ([`Config::with_cli`]), then the `CARGO_*`
//! environment variable of the key, then the files.
//!
//! # What differs from cargo
//!
//! - An array that several files set is not concatenated: the nearest file
//!   wins, as for any other value.
//! - A relative path in a file is not known to be relative to that file,
//!   except in the `[patch]` and `[source]` tables, and where a reader
//!   asks for it ([`Config::base_dir`]: the `runner` of a target).
//! - `include` and the `[env]` table are not read.

use std::path::{Path, PathBuf};
use std::time::Duration;
use toml::{Table, Value};

/// The merged cargo configuration visible from a directory.
#[derive(Debug, Default, Clone)]
pub struct Config {
    /// Everything, the command line's values included.
    root: Table,
    /// What `--config` gave alone: it wins over the environment.
    cli: Table,
    /// The files that could not be used, each with why.
    broken: Vec<String>,
    /// Each file that was read, nearest first, with the directory its
    /// relative paths start from (the one that holds its `.cargo`) and
    /// its own path.
    files: Vec<(PathBuf, Table, PathBuf)>,
    /// The directory the configuration was loaded from, which is where a
    /// relative path of the command line or the environment starts.
    cwd: PathBuf,
}

/// Where a value of the configuration is set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// A `--config` argument.
    Cli,
    /// The environment variable of this name.
    Env(String),
    /// The configuration file at this path.
    File(PathBuf),
}

impl std::fmt::Display for Origin {
    /// The origin as cargo's `config get --show-origin` writes it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Origin::Cli => f.write_str("--config cli option"),
            Origin::Env(name) => write!(f, "environment variable `{name}`"),
            Origin::File(path) => write!(f, "{}", path.display()),
        }
    }
}

impl Config {
    /// Loads and merges every cargo config file visible from `cwd`. A
    /// file that cannot be read or does not parse is left out and
    /// remembered: see [`Config::broken`].
    pub fn load(cwd: &Path) -> Config {
        let mut files = Vec::new();
        for dir in cwd.ancestors() {
            push_config_file(&mut files, &dir.join(".cargo"));
        }
        if let Some(home) = cargo_home() {
            push_config_file(&mut files, &home);
        }
        let mut root = Table::new();
        let mut broken = Vec::new();
        let mut read = Vec::new();
        // Nearest file first: a key already present wins over later files.
        for file in files {
            let table = std::fs::read_to_string(&file)
                .map_err(|e| e.to_string())
                .and_then(|text| text.parse::<Table>().map_err(|e| e.to_string()));
            match table {
                Ok(mut table) => {
                    absolute_paths(&mut table, &file);
                    let base = file.parent().and_then(Path::parent).unwrap_or(cwd);
                    read.push((base.to_path_buf(), table.clone(), file.clone()));
                    merge(&mut root, table);
                }
                Err(why) => broken.push(format!(
                    "could not load the configuration file `{}`: {}",
                    file.display(),
                    why.trim_end()
                )),
            }
        }
        Config {
            root,
            cli: Table::new(),
            broken,
            files: read,
            cwd: cwd.to_path_buf(),
        }
    }

    /// The directory a relative path held by the key `keys` (the names
    /// from the root, one per table: a name may hold dots) starts from, as
    /// cargo has it: the directory that holds the `.cargo` of the file
    /// that sets it; the current directory when the command line or the
    /// environment does.
    pub fn base_dir(&self, keys: &[&str]) -> PathBuf {
        let find = |table: &Table| -> bool {
            let mut keys = keys.iter();
            let Some(mut value) = keys.next().and_then(|key| table.get(*key)) else {
                return false;
            };
            for key in keys {
                match value.as_table().and_then(|table| table.get(*key)) {
                    Some(inner) => value = inner,
                    None => return false,
                }
            }
            true
        };
        if find(&self.cli) || std::env::var_os(env_name(&keys.join("."))).is_some() {
            return self.cwd.clone();
        }
        let file = self.files.iter().find(|(_, table, _)| find(table));
        file.map_or_else(|| self.cwd.clone(), |(base, _, _)| base.clone())
    }

    /// Everything that is set, the command line's values included and the
    /// environment left out: what [`Config::get`] looks into.
    pub fn merged(&self) -> &Table {
        &self.root
    }

    /// What each place sets, the one that wins first: the `--config`
    /// arguments when there are some, then each file from the nearest.
    pub fn layers(&self) -> Vec<(Origin, &Table)> {
        let mut layers = Vec::new();
        if !self.cli.is_empty() {
            layers.push((Origin::Cli, &self.cli));
        }
        for (_, table, file) in &self.files {
            layers.push((Origin::File(file.clone()), table));
        }
        layers
    }

    /// The configuration files that were found and could not be used, as
    /// messages. A command that depends on the configuration must not go
    /// on as if they were not there.
    pub fn broken(&self) -> &[String] {
        &self.broken
    }

    /// Adds the values of `--config` arguments, each already read into a
    /// table, in the order given: they win over the files and the
    /// environment, and a later one wins over an earlier one.
    pub fn with_cli(mut self, tables: Vec<Table>) -> Config {
        let mut cli = Table::new();
        for table in tables.into_iter().rev() {
            merge(&mut cli, table);
        }
        merge(&mut cli, std::mem::take(&mut self.cli));
        let mut root = cli.clone();
        merge(&mut root, self.root);
        Config {
            root,
            cli,
            broken: self.broken,
            files: self.files,
            cwd: self.cwd,
        }
    }

    /// A key of cargo's own configuration, such as `build.jobs`: the
    /// `--config` value, else the environment variable cargo reads for the
    /// key (`CARGO_BUILD_JOBS`, as a string), else the files.
    pub fn cargo(&self, path: &str) -> Option<Value> {
        if let Some(value) = lookup(&self.cli, path) {
            return Some(value.clone());
        }
        if let Ok(value) = std::env::var(env_name(path)) {
            return Some(Value::String(value));
        }
        self.get(path).cloned()
    }

    /// What the environment alone says of a cargo key (`CARGO_BUILD_JOBS`
    /// for `build.jobs`), unless a `--config` argument sets the key and so
    /// wins over it.
    pub fn cargo_env(&self, path: &str) -> Option<String> {
        if lookup(&self.cli, path).is_some() {
            return None;
        }
        std::env::var(env_name(path)).ok()
    }

    /// [`Config::cargo`] for a key that holds text.
    pub fn cargo_str(&self, path: &str) -> Option<String> {
        match self.cargo(path)? {
            Value::String(text) => Some(text),
            _ => None,
        }
    }

    /// Builds a configuration from TOML text (for tests).
    pub fn from_toml(text: &str) -> Result<Config, toml::de::Error> {
        Ok(Config {
            root: text.parse::<Table>()?,
            cli: Table::new(),
            broken: Vec::new(),
            files: Vec::new(),
            cwd: PathBuf::new(),
        })
    }

    /// Looks up a dotted path in the cargo configuration, such as
    /// `build.target-dir`. Environment variables are not consulted.
    pub fn get(&self, path: &str) -> Option<&Value> {
        lookup(&self.root, path)
    }

    /// A `[ship]` setting: the `SHIP_<KEY>` environment variable if set (as a
    /// string value), otherwise the `[ship]` table entry.
    pub fn ship(&self, key: &str) -> Option<Value> {
        let env = format!("SHIP_{}", key.to_uppercase().replace('-', "_"));
        if let Ok(v) = std::env::var(env) {
            return Some(Value::String(v));
        }
        self.get(&format!("ship.{key}")).cloned()
    }

    /// A `[ship]` setting as a string. Non-string values are rendered.
    pub fn ship_str(&self, key: &str) -> Option<String> {
        Some(match self.ship(key)? {
            Value::String(s) => s,
            other => other.to_string(),
        })
    }

    /// A `[ship]` setting as a boolean. Accepts TOML booleans and the strings
    /// `true`/`false`/`1`/`0`/`yes`/`no`/`on`/`off`; anything else is `None`.
    pub fn ship_bool(&self, key: &str) -> Option<bool> {
        match self.ship(key)? {
            Value::Boolean(b) => Some(b),
            Value::Integer(i) => Some(i != 0),
            Value::String(s) => match s.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" | "on" => Some(true),
                "false" | "0" | "no" | "off" => Some(false),
                _ => None,
            },
            _ => None,
        }
    }

    /// A `[ship]` setting as an integer (TOML integer or numeric string).
    pub fn ship_int(&self, key: &str) -> Option<i64> {
        match self.ship(key)? {
            Value::Integer(i) => Some(i),
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        }
    }

    /// A `[ship]` setting as a duration, see [`parse_duration`].
    pub fn ship_duration(&self, key: &str) -> Option<Duration> {
        parse_duration(&self.ship_str(key)?)
    }

    /// A `[ship]` setting as a byte size, see [`parse_size`].
    pub fn ship_size(&self, key: &str) -> Option<u64> {
        parse_size(&self.ship_str(key)?)
    }
}

/// The environment variable cargo reads for the key `path`: `CARGO_`, then
/// the key in upper case with `.` and `-` as `_`.
pub fn env_name(path: &str) -> String {
    let name: String = path
        .chars()
        .map(|c| match c {
            '.' | '-' => '_',
            other => other.to_ascii_uppercase(),
        })
        .collect();
    format!("CARGO_{name}")
}

fn lookup<'a>(table: &'a Table, path: &str) -> Option<&'a Value> {
    let mut parts = path.split('.');
    let mut value = table.get(parts.next()?)?;
    for part in parts {
        value = value.as_table()?.get(part)?;
    }
    Some(value)
}

/// `$CARGO_HOME`, or `~/.cargo`.
pub fn cargo_home() -> Option<PathBuf> {
    match std::env::var_os("CARGO_HOME") {
        Some(home) if !home.is_empty() => Some(PathBuf::from(home)),
        _ => Some(std::env::home_dir()?.join(".cargo")),
    }
}

/// Makes the paths of the `[patch]` and `[source]` tables of the
/// configuration file `file` absolute: they are relative to the directory
/// that holds the file's `.cargo` directory (for `$CARGO_HOME/config.toml`,
/// the one that holds the cargo home), as in cargo.
fn absolute_paths(table: &mut Table, file: &Path) {
    let Some(base) = file.parent().and_then(Path::parent) else {
        return;
    };
    let fix = |entry: &mut Value, keys: &[&str]| {
        let Value::Table(entry) = entry else { return };
        for key in keys {
            if let Some(Value::String(path)) = entry.get_mut(*key)
                && Path::new(path.as_str()).is_relative()
            {
                *path = base.join(path.as_str()).to_string_lossy().into_owned();
            }
        }
    };
    if let Some(Value::Table(patch)) = table.get_mut("patch") {
        for (_, source) in patch.iter_mut() {
            if let Value::Table(deps) = source {
                for (_, dep) in deps.iter_mut() {
                    fix(dep, &["path"]);
                }
            }
        }
    }
    if let Some(Value::Table(sources)) = table.get_mut("source") {
        for (_, source) in sources.iter_mut() {
            fix(source, &["directory", "local-registry"]);
        }
    }
}

fn push_config_file(files: &mut Vec<PathBuf>, dir: &Path) {
    for name in ["config.toml", "config"] {
        let file = dir.join(name);
        if file.is_file() {
            files.push(file);
            return;
        }
    }
}

/// Adds the entries of `from` that `into` does not already have, descending
/// into tables present on both sides.
fn merge(into: &mut Table, from: Table) {
    for (key, value) in from {
        match (into.get_mut(&key), value) {
            (Some(Value::Table(a)), Value::Table(b)) => merge(a, b),
            (Some(_), _) => {}
            (None, value) => {
                into.insert(key, value);
            }
        }
    }
}

/// Parses a duration: a number followed by `s`, `m`, `h`, `d` or `w`. A bare
/// number is a count of days.
pub fn parse_duration(text: &str) -> Option<Duration> {
    let text = text.trim();
    let split = text
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(text.len());
    let number: f64 = text[..split].parse().ok()?;
    let unit = match text[split..].trim().to_ascii_lowercase().as_str() {
        "s" => 1.0,
        "m" => 60.0,
        "h" => 3600.0,
        "" | "d" => 86400.0,
        "w" => 604800.0,
        _ => return None,
    };
    Duration::try_from_secs_f64(number * unit).ok()
}

/// Parses a byte size: a number optionally followed by `K`, `M`, `G` or `T`
/// (powers of 1024; a trailing `B` or `iB` is accepted).
pub fn parse_size(text: &str) -> Option<u64> {
    let text = text.trim();
    let split = text
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(text.len());
    let number: f64 = text[..split].parse().ok()?;
    let unit = text[split..].trim().to_ascii_lowercase();
    let unit = unit.trim_end_matches("ib").trim_end_matches('b');
    let shift = match unit {
        "" => 0,
        "k" => 10,
        "m" => 20,
        "g" => 30,
        "t" => 40,
        _ => return None,
    };
    let bytes = number * (1u64 << shift) as f64;
    (bytes.is_finite() && bytes >= 0.0).then_some(bytes as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("7d"), Some(Duration::from_secs(7 * 86400)));
        assert_eq!(parse_duration("3"), Some(Duration::from_secs(3 * 86400)));
        assert_eq!(parse_duration("12h"), Some(Duration::from_secs(43200)));
        assert_eq!(parse_duration("1.5m"), Some(Duration::from_secs(90)));
        assert_eq!(parse_duration("x"), None);
        assert_eq!(parse_duration("3y"), None);
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("512"), Some(512));
        assert_eq!(parse_size("2G"), Some(2 << 30));
        assert_eq!(parse_size("1.5GiB"), Some(3 << 29));
        assert_eq!(parse_size("100 MB"), Some(100 << 20));
        assert_eq!(parse_size("1Q"), None);
    }

    #[test]
    fn lookup_and_merge() {
        let mut near = "[ship]\nnice = 5\n[build]\njobs = 2\n"
            .parse::<Table>()
            .unwrap();
        let far = "[ship]\nnice = 9\nionice = 'idle'\n"
            .parse::<Table>()
            .unwrap();
        merge(&mut near, far);
        let cfg = Config {
            root: near,
            ..Config::default()
        };
        assert_eq!(cfg.get("ship.nice").and_then(Value::as_integer), Some(5));
        assert_eq!(cfg.get("ship.ionice").and_then(Value::as_str), Some("idle"));
        assert_eq!(cfg.get("build.jobs").and_then(Value::as_integer), Some(2));
        assert!(cfg.get("build.jobs.x").is_none());
    }

    #[test]
    fn command_line_wins() {
        let table = |text: &str| text.parse::<Table>().unwrap();
        let cfg = Config::from_toml("[build]\njobs = 2\ntarget = 'a'\n[ship]\nnice = 5\n")
            .unwrap()
            .with_cli(vec![
                table("build.jobs = 3"),
                table("build.jobs = 4\nship.gc = false"),
            ]);
        // The later argument wins over the earlier, both over the file.
        assert_eq!(cfg.cargo("build.jobs"), Some(Value::Integer(4)));
        assert_eq!(cfg.get("build.target").and_then(Value::as_str), Some("a"));
        assert_eq!(cfg.get("ship.nice").and_then(Value::as_integer), Some(5));
        assert_eq!(cfg.get("ship.gc").and_then(Value::as_bool), Some(false));
        assert_eq!(cfg.cargo_str("build.target").as_deref(), Some("a"));
        assert_eq!(cfg.cargo("build.no-such-key-ship-test"), None);
    }
}
