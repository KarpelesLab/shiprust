//! The profiles of a build: the manifest's, then the configuration's, then
//! the environment's, as cargo layers them.
//!
//! `[profile.<name>]` tables of the cargo configuration files and of
//! `--config` go over the tables of the root `Cargo.toml`, setting by
//! setting, `package` overrides and `build-override` included; then a
//! `CARGO_PROFILE_<NAME>_<KEY>` variable goes over both (and under
//! `--config`). A profile may be declared by the configuration alone.
//!
//! # What differs from cargo
//!
//! - `CARGO_PROFILE_<NAME>_PACKAGE_<SPEC>_<KEY>` variables (package
//!   overrides from the environment) are refused as not supported yet.
//! - A key cargo does not know in a configuration profile is ignored
//!   without a warning.

use super::Failure;
use crate::config::{self, Config};
use crate::manifest::Workspace;
use crate::ui::Shell;
use std::path::Path;
use toml::{Table, Value};

/// The settings a profile table has, each a variable of the environment
/// too.
const KEYS: &[&str] = &[
    "inherits",
    "opt-level",
    "debug",
    "split-debuginfo",
    "strip",
    "debug-assertions",
    "overflow-checks",
    "lto",
    "panic",
    "incremental",
    "codegen-units",
    "rpath",
    "rustflags",
    "trim-paths",
];

/// The settings that are text whatever they look like.
const TEXT_KEYS: &[&str] = &["inherits", "split-debuginfo", "panic"];

/// A value of the environment as the TOML value it stands for: a number,
/// a boolean, else text.
fn typed(key: &str, text: String) -> Value {
    if TEXT_KEYS.contains(&key) {
        return Value::String(text);
    }
    if let Ok(number) = text.parse::<i64>() {
        return Value::Integer(number);
    }
    match text.as_str() {
        "true" => Value::Boolean(true),
        "false" => Value::Boolean(false),
        _ => Value::String(text),
    }
}

/// The `[profile.<name>]` table of the configuration with the
/// environment's values in it; `None` when neither says anything.
pub fn config_table(cfg: &Config, name: &str) -> Result<Option<Table>, String> {
    let path = format!("profile.{name}");
    let mut table = match cfg.get(&path) {
        Some(Value::Table(table)) => table.clone(),
        Some(other) => {
            return Err(format!(
                "expected a table in the configuration, found {other}"
            ));
        }
        None => Table::new(),
    };
    let packages = format!("{}_", config::env_name(&format!("{path}.package")));
    if let Some((variable, _)) = std::env::vars_os().find(|(variable, _)| {
        variable
            .to_str()
            .is_some_and(|variable| variable.starts_with(&packages))
    }) {
        return Err(format!(
            "package overrides from the environment (`{}`) are not supported yet",
            variable.to_string_lossy()
        ));
    }
    for key in KEYS {
        if let Some(text) = cfg.cargo_env(&format!("{path}.{key}")) {
            table.insert(key.to_string(), typed(key, text));
        }
        if *key == "inherits" {
            continue;
        }
        if let Some(text) = cfg.cargo_env(&format!("{path}.build-override.{key}")) {
            let entry = table
                .entry("build-override")
                .or_insert_with(|| Value::Table(Table::new()));
            if let Value::Table(build) = entry {
                build.insert(key.to_string(), typed(key, text));
            }
        }
    }
    Ok((!table.is_empty()).then_some(table))
}

/// Layers the configuration's profiles over those of `ws` for a command
/// that uses the profile `requested`, and says what cargo would warn of.
pub fn apply(
    cfg: &Config,
    ws: &mut Workspace,
    requested: &str,
    shell: &mut Shell,
) -> Result<(), Failure> {
    let origin = Path::new("cargo configuration");
    let findings = ws
        .profiles
        .apply_config(requested, origin, &mut |name| config_table(cfg, name))
        .map_err(Failure::new)?;
    for warning in &findings.warnings {
        shell.warning(warning);
    }
    if !findings.unsupported.is_empty() {
        let lines: Vec<String> = findings.unsupported.iter().map(|u| u.to_string()).collect();
        return Err(Failure::new(lines.join("\n")));
    }
    if !ws.profiles.contains(requested) {
        return Err(Failure::new(format!(
            "profile `{requested}` is not defined"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environment_values_are_typed() {
        assert_eq!(typed("opt-level", "1".into()), Value::Integer(1));
        assert_eq!(typed("opt-level", "s".into()), Value::String("s".into()));
        assert_eq!(typed("debug", "true".into()), Value::Boolean(true));
        assert_eq!(
            typed("debug", "line-tables-only".into()),
            Value::String("line-tables-only".into())
        );
        assert_eq!(typed("inherits", "1".into()), Value::String("1".into()));
    }

    #[test]
    fn tables_of_the_configuration() {
        let cfg =
            Config::from_toml("[profile.dev]\nopt-level = 1\n[profile.dev.package.a]\ndebug = 0\n")
                .unwrap()
                .with_cli(vec!["profile.dev.debug = 1".parse().unwrap()]);
        let table = config_table(&cfg, "dev").unwrap().unwrap();
        assert_eq!(table.get("opt-level"), Some(&Value::Integer(1)));
        assert_eq!(table.get("debug"), Some(&Value::Integer(1)));
        assert!(table.get("package").is_some());
        // Nothing in files nor (one hopes) in the environment of the tests.
        assert!(
            config_table(&cfg, "ship-test-no-such-profile")
                .unwrap()
                .is_none()
        );
    }
}
