//! The `[lints]` table (and `[workspace.lints]`).

use super::table::{Diag, Tbl, expected, string_array};
use super::{Error, Stage};
use toml::Value;

/// The level a lint is set to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LintLevel {
    /// `"allow"`.
    Allow,
    /// `"warn"`.
    Warn,
    /// `"deny"`.
    Deny,
    /// `"forbid"`.
    Forbid,
}

impl LintLevel {
    /// The compiler flag setting a lint to this level, as cargo spells it.
    pub fn flag(self) -> &'static str {
        match self {
            LintLevel::Allow => "--allow",
            LintLevel::Warn => "--warn",
            LintLevel::Deny => "--deny",
            LintLevel::Forbid => "--forbid",
        }
    }
}

/// One lint (or lint group) of a `[lints.<tool>]` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lint {
    /// `rust`, `clippy`, `rustdoc` or `cargo`.
    pub tool: String,
    /// The lint, without the tool prefix.
    pub name: String,
    /// Its level.
    pub level: LintLevel,
    /// Its priority: lower ones come first on the command line, so higher
    /// ones override them. 0 unless given.
    pub priority: i64,
}

/// The lints of a package.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lints {
    /// Every lint, in the order of the tables.
    pub lints: Vec<Lint>,
    /// `[lints.rust] unexpected_cfgs = { check-cfg = [...] }`: the
    /// `--check-cfg` arguments to add.
    pub check_cfg: Vec<String>,
}

impl Lints {
    /// The compiler arguments these lints stand for, in the order cargo
    /// passes them: `--warn=name` (`--warn=clippy::name` for another tool
    /// than `rust`) by priority, then `--check-cfg <value>` pairs. The lints
    /// of the `cargo` tool are not for the compiler and are left out.
    pub fn rustflags(&self) -> Vec<String> {
        let mut flags: Vec<(i64, std::cmp::Reverse<&str>, String)> = self
            .lints
            .iter()
            .filter(|lint| lint.tool != "cargo")
            .map(|lint| {
                let flag = lint.level.flag();
                let option = if lint.tool == "rust" {
                    format!("{flag}={}", lint.name)
                } else {
                    format!("{flag}={}::{}", lint.tool, lint.name)
                };
                // Within a priority, groups such as `all` sort last (reverse
                // name order), as cargo does.
                (lint.priority, std::cmp::Reverse(lint.name.as_str()), option)
            })
            .collect();
        flags.sort();
        let mut out: Vec<String> = flags.into_iter().map(|(_, _, option)| option).collect();
        for value in &self.check_cfg {
            out.push("--check-cfg".to_string());
            out.push(value.clone());
        }
        out
    }
}

/// Parses the tool tables of a `[lints]` or `[workspace.lints]` table, with
/// its warnings at `stage`. As in cargo, they name the keys the same way in
/// both, and are given again for each package that inherits them.
pub(super) fn parse(tbl: &Tbl<'_>, stage: Stage, diag: &mut Diag) -> Result<Lints, Error> {
    let mut out = Lints::default();
    for (tool, value) in tbl.entries() {
        if !matches!(tool, "rust" | "clippy" | "rustdoc" | "cargo") {
            // The compiler will refuse the flag, as it does under cargo.
            diag.warn(
                stage,
                format!(
                    "unrecognized lint tool `lints.{tool}`, specifying unrecognized tools may \
                     break in the future.\nsupported tools: cargo, clippy, rust, rustdoc"
                ),
            );
        }
        let Value::Table(table) = value else {
            return Err(tbl.err(tool, expected("a table of lints", value)));
        };
        let tool_tbl = tbl.sub(tool, table);
        for (name, value) in tool_tbl.entries() {
            if let Some((left, right)) = name.split_once("::") {
                return Err(tool_tbl.err(
                    name,
                    format!(
                        "`lints.{tool}.{name}` is not a valid lint name; try \
                         `lints.{left}.{right}`"
                    ),
                ));
            }
            let (level, priority) = match value {
                Value::String(level) => (level.as_str(), 0),
                Value::Table(config) => {
                    let lint_tbl = tool_tbl.sub(name, config);
                    for key in config.keys() {
                        let known = match key.as_str() {
                            "level" | "priority" => true,
                            "check-cfg" => tool == "rust" && name == "unexpected_cfgs",
                            _ => false,
                        };
                        if !known {
                            diag.unused(stage, &format!("`lints.{tool}.{name}.{key}`"));
                        }
                    }
                    let Some(level) = lint_tbl.str("level")? else {
                        return Err(lint_tbl.err("level", "missing the lint level"));
                    };
                    let priority = lint_tbl.int("priority")?.unwrap_or(0);
                    if let Some(value) = lint_tbl.get("check-cfg")
                        && tool == "rust"
                        && name == "unexpected_cfgs"
                    {
                        out.check_cfg = string_array(value)
                            .map_err(|_| lint_tbl.err("check-cfg", "must be a list of string"))?;
                    }
                    (level, priority)
                }
                other => {
                    return Err(tool_tbl.err(name, expected("a lint level or a table", other)));
                }
            };
            let level = match level {
                "allow" => LintLevel::Allow,
                "warn" => LintLevel::Warn,
                "deny" => LintLevel::Deny,
                "forbid" => LintLevel::Forbid,
                other => {
                    return Err(tool_tbl.err(
                        name,
                        format!(
                            "unknown lint level `{other}`, expected one of `forbid`, `deny`, \
                             `warn`, `allow`"
                        ),
                    ));
                }
            };
            out.lints.push(Lint {
                tool: tool.to_string(),
                name: name.to_string(),
                level,
                priority,
            });
        }
    }
    Ok(out)
}
