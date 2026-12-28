//! `ship config get`: the configuration as `ship` reads it.
//!
//! ```text
//! ship config get [KEY] [--format toml|json|json-value] [--show-origin] [--merged yes|no]
//! ```
//!
//! cargo has this command on its nightly channel only; `ship` has it
//! everywhere, with cargo's output:
//!
//! ```text
//! $ ship config get build
//! build.jobs = 2
//! build.rustflags = ["-Cbar"]
//! $ ship config get --show-origin build.jobs
//! build.jobs = 2 # /work/.cargo/config.toml
//! $ ship config get --merged no build.jobs
//! # /work/.cargo/config.toml
//! build.jobs = 2
//!
//! # /home/me/.cargo/config.toml
//! build.jobs = 4
//!
//! ```
//!
//! - Without a key, everything is shown; with one, the value or the
//!   table under it. A key that is not set is an error.
//! - `--format json` prints one object from the root of the
//!   configuration, `json-value` the value alone; neither takes
//!   `--show-origin` or `--merged no`.
//! - The environment variable of the very key that is asked for
//!   (`CARGO_BUILD_JOBS` for `build.jobs`, `SHIP_GC` for `ship.gc`) is
//!   the value, unless a `--config` argument sets the key. Those that may
//!   set something under a table are only listed after it, as cargo does.
//!
//! # What differs from cargo
//!
//! What is shown is what `ship` uses, so the differences of
//! [`crate::config`] show: an array that several files set is the nearest
//! file's and not the concatenation, and the paths of the `[source]` and
//! `[patch]` tables are absolute.

use super::{Failure, Outcome, Session};
use crate::cli::{ConfigArgs, ConfigFormat};
use crate::config::{Origin, env_name};
use std::process::ExitCode;
use toml::{Table, Value};

/// `ship config get`.
pub fn get(session: &mut Session, args: &ConfigArgs) -> Outcome {
    let unsupported = |format: &str, what: &str| {
        Failure::new(format!(
            "the `{format}` format does not support {what}, try the `toml` format instead"
        ))
    };
    let format_name = match args.format {
        ConfigFormat::Toml => None,
        ConfigFormat::Json => Some("json"),
        ConfigFormat::JsonValue => Some("json-value"),
    };
    if let Some(format) = format_name {
        if args.show_origin {
            return Err(unsupported(format, "--show-origin"));
        }
        if args.unmerged {
            return Err(unsupported(format, "--merged=no"));
        }
    }
    let cfg = &session.ctx.cfg;
    let key = args.key.as_deref().map(split_key).unwrap_or_default();
    let variables = variables(&key);

    if args.unmerged {
        let mut out = String::new();
        let mut layers = cfg.layers().into_iter().peekable();
        let section = |out: &mut String, origin: &Origin, table: &Table| {
            if let Some(value) = descend(table, &key) {
                out.push_str(&format!("# {origin}\n"));
                lines(out, &key, &value, &|_| None);
                out.push('\n');
            }
        };
        if let Some((origin, table)) = layers.next_if(|(origin, _)| *origin == Origin::Cli) {
            section(&mut out, &origin, table);
        }
        if !variables.is_empty() {
            out.push_str("# Environment variables\n");
            for (name, value) in &variables {
                out.push_str(&format!("# {name}={value}\n"));
            }
            out.push('\n');
        }
        for (origin, table) in layers {
            section(&mut out, &origin, table);
        }
        print!("{out}");
        return Ok(ExitCode::SUCCESS);
    }

    // The variable of the key itself is the value, when it is not a table.
    let layers = cfg.layers();
    let from_cli = layers
        .first()
        .is_some_and(|(origin, table)| *origin == Origin::Cli && descend(table, &key).is_some());
    let in_files = descend(cfg.merged(), &key);
    let own =
        own_variable(&key).filter(|_| !from_cli && !matches!(in_files, Some(Value::Table(_))));
    let from_env = own.and_then(|name| {
        let text = std::env::var(&name).ok()?;
        Some((name, typed(&text)))
    });
    let value = match (&from_env, &in_files) {
        (Some((_, value)), _) => value,
        (None, Some(value)) => value,
        (None, None) => {
            return Err(Failure::new(format!(
                "config value `{}` is not set",
                args.key.as_deref().unwrap_or_default()
            )));
        }
    };
    // The others are only named.
    let variables: Vec<&(String, String)> = variables
        .iter()
        .filter(|(name, _)| from_env.as_ref().is_none_or(|(own, _)| own != name))
        .collect();

    match args.format {
        ConfigFormat::Toml => {
            let origin = |path: &[String]| -> Option<Origin> {
                if !args.show_origin {
                    return None;
                }
                if let Some((name, _)) = &from_env {
                    return Some(Origin::Env(name.clone()));
                }
                layers
                    .iter()
                    .find(|(_, table)| descend(table, path).is_some())
                    .map(|(origin, _)| origin.clone())
            };
            let mut out = String::new();
            lines(&mut out, &key, value, &origin);
            if !variables.is_empty() {
                out.push_str(
                    "# The following environment variables may affect the loaded values.\n",
                );
                for (name, value) in variables {
                    out.push_str(&format!("# {name}={value}\n"));
                }
            }
            print!("{out}");
        }
        ConfigFormat::Json | ConfigFormat::JsonValue => {
            let mut out = String::new();
            let wrapped = args.format == ConfigFormat::Json;
            if wrapped {
                for part in &key {
                    out.push('{');
                    crate::json::write_string(&mut out, part);
                    out.push(':');
                }
            }
            json(&mut out, value);
            if wrapped {
                out.push_str(&"}".repeat(key.len()));
            }
            println!("{out}");
            if !variables.is_empty() {
                let mut note =
                    "The following environment variables may affect the loaded values.".to_string();
                for (name, value) in variables {
                    note.push_str(&format!("\n{name}={value}"));
                }
                session.shell.note(note);
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// The parts of a dotted key; a part between quotes may hold dots.
fn split_key(key: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut part = String::new();
    let mut quote = None;
    for c in key.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '"' | '\'') => quote = Some(c),
            (None, '.') => parts.push(std::mem::take(&mut part)),
            _ => part.push(c),
        }
    }
    parts.push(part);
    parts
}

/// The value at `key` in `table`; the table itself for no key.
fn descend(table: &Table, key: &[String]) -> Option<Value> {
    let Some((first, rest)) = key.split_first() else {
        return (!table.is_empty()).then(|| Value::Table(table.clone()));
    };
    let mut value = table.get(first)?;
    for part in rest {
        value = value.as_table()?.get(part)?;
    }
    Some(value.clone())
}

/// The variable that sets the key itself: `CARGO_BUILD_JOBS` for
/// `build.jobs`, `SHIP_GC_MAX_AGE` for `ship.gc-max-age`.
fn own_variable(key: &[String]) -> Option<String> {
    match key {
        [] => None,
        [ship, setting] if ship == "ship" => {
            Some(format!("SHIP_{}", setting.to_uppercase().replace('-', "_")))
        }
        _ => Some(env_name(&key.join("."))),
    }
}

/// The variables of the environment that may set something at or under
/// `key`, sorted, each with its value.
fn variables(key: &[String]) -> Vec<(String, String)> {
    let prefixes: Vec<String> = match key {
        [] => vec!["CARGO_".to_string(), "SHIP_".to_string()],
        [ship] if ship == "ship" => vec!["SHIP_".to_string()],
        _ => own_variable(key).into_iter().collect(),
    };
    let mut found: Vec<(String, String)> = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .filter(|(name, _)| prefixes.iter().any(|prefix| name.starts_with(prefix)))
        .collect();
    found.sort();
    found
}

/// What the text of a variable is as a value: a number, a boolean, or
/// the text.
fn typed(text: &str) -> Value {
    if let Ok(number) = text.parse::<i64>() {
        Value::Integer(number)
    } else if let Ok(flag) = text.parse::<bool>() {
        Value::Boolean(flag)
    } else {
        Value::String(text.to_string())
    }
}

/// A part of a key as TOML writes it.
fn key_part(part: &str) -> String {
    let bare = !part.is_empty()
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    match bare {
        true => part.to_string(),
        false => Value::String(part.to_string()).to_string(),
    }
}

/// `value` as `key = value` lines, one per value that is not a table;
/// with an origin, the line ends with it, and an array is one line per
/// item.
fn lines(
    out: &mut String,
    key: &[String],
    value: &Value,
    origin: &dyn Fn(&[String]) -> Option<Origin>,
) {
    let name = || {
        key.iter()
            .map(|p| key_part(p))
            .collect::<Vec<_>>()
            .join(".")
    };
    match value {
        Value::Table(table) => {
            for (part, value) in table {
                let mut key = key.to_vec();
                key.push(part.clone());
                lines(out, &key, value, origin);
            }
        }
        Value::Array(items) => match origin(key) {
            Some(origin) => {
                out.push_str(&format!("{} = [\n", name()));
                for item in items {
                    out.push_str(&format!("    {}, # {origin}\n", inline(item)));
                }
                out.push_str("]\n");
            }
            None => out.push_str(&format!("{} = {}\n", name(), inline(value))),
        },
        _ => match origin(key) {
            Some(origin) => out.push_str(&format!("{} = {} # {origin}\n", name(), inline(value))),
            None => out.push_str(&format!("{} = {}\n", name(), inline(value))),
        },
    }
}

/// A value on one line of TOML.
fn inline(value: &Value) -> String {
    match value {
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(inline).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Table(table) => {
            let entries: Vec<String> = table
                .iter()
                .map(|(key, value)| format!("{} = {}", key_part(key), inline(value)))
                .collect();
            format!("{{ {} }}", entries.join(", "))
        }
        other => other.to_string(),
    }
}

/// A value as JSON, without spaces.
fn json(out: &mut String, value: &Value) {
    match value {
        Value::String(text) => crate::json::write_string(out, text),
        Value::Integer(number) => out.push_str(&number.to_string()),
        Value::Float(number) if number.is_finite() => out.push_str(&number.to_string()),
        Value::Float(_) => out.push_str("null"),
        Value::Boolean(flag) => out.push_str(&flag.to_string()),
        Value::Datetime(when) => crate::json::write_string(out, &when.to_string()),
        Value::Array(items) => {
            out.push('[');
            for (at, item) in items.iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                json(out, item);
            }
            out.push(']');
        }
        Value::Table(table) => {
            out.push('{');
            for (at, (key, value)) in table.iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                crate::json::write_string(out, key);
                out.push(':');
                json(out, value);
            }
            out.push('}');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_lines() {
        assert_eq!(split_key("build.jobs"), ["build", "jobs"]);
        assert_eq!(
            split_key("target.'cfg(unix)'.runner"),
            ["target", "cfg(unix)", "runner"]
        );
        let table: Table = "[build]\njobs = 2\nrustflags = ['-Cbar', 'a b']\n\
                            [target.'cfg(unix)']\nrunner = 'r'\n[env]\nB = { value = 'x' }\n"
            .parse()
            .unwrap();
        let mut out = String::new();
        lines(&mut out, &[], &Value::Table(table.clone()), &|_| None);
        assert_eq!(
            out,
            "build.jobs = 2\nbuild.rustflags = [\"-Cbar\", \"a b\"]\nenv.B.value = \"x\"\n\
             target.\"cfg(unix)\".runner = \"r\"\n"
        );
        let key = split_key("build");
        let mut out = String::new();
        lines(&mut out, &key, &descend(&table, &key).unwrap(), &|_| {
            Some(Origin::Cli)
        });
        assert_eq!(
            out,
            "build.jobs = 2 # --config cli option\nbuild.rustflags = [\n    \
             \"-Cbar\", # --config cli option\n    \"a b\", # --config cli option\n]\n"
        );
        let mut out = String::new();
        json(&mut out, &Value::Table(table));
        assert_eq!(
            out,
            "{\"build\":{\"jobs\":2,\"rustflags\":[\"-Cbar\",\"a b\"]},\
             \"env\":{\"B\":{\"value\":\"x\"}},\"target\":{\"cfg(unix)\":{\"runner\":\"r\"}}}"
        );
        assert_eq!(typed("9"), Value::Integer(9));
        assert_eq!(typed("true"), Value::Boolean(true));
        assert_eq!(typed("/x"), Value::String("/x".into()));
        assert_eq!(
            own_variable(&split_key("ship.gc-max-age")).unwrap(),
            "SHIP_GC_MAX_AGE"
        );
        assert_eq!(
            own_variable(&split_key("build.jobs")).unwrap(),
            "CARGO_BUILD_JOBS"
        );
    }
}
