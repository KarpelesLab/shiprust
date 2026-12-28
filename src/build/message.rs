//! The JSON messages of `--message-format json`: cargo's, field for field.
//!
//! One object per line, on standard output, told apart by `reason`:
//!
//! - `compiler-message`: a diagnostic of the compiler, as the compiler
//!   wrote it, with the package and target it is about;
//! - `compiler-artifact`: a unit is built (or was up to date: `fresh`),
//!   with its files;
//! - `build-script-executed`: what a build script said;
//! - `build-finished`: the last line, with whether the build succeeded.
//!
//! This is what rust-analyzer and other tools read from `cargo check
//! --message-format json`. The functions here make the lines; the build
//! hands them out as [`super::Event::Json`], in the order things happen.
//!
//! As in cargo, the members of a diagnostic come out sorted by name
//! between `rendered` and `code`, whatever order the compiler wrote them
//! in ([`compiler_message`]).

use super::input::{PackageId, PackageInput};
use super::script::BuildOutput;
use crate::json::{self, Value};
use crate::manifest::{DebugInfo, ProfileSettings, Target, TargetKind};
use std::path::Path;

/// A package as cargo's JSON names it, a package ID specification:
/// `path+file:///dir/foo#0.1.0` (`path+file:///dir#foo@0.1.0` when the
/// directory is not named after the package),
/// `registry+https://github.com/rust-lang/crates.io-index#foo@1.0.0`,
/// `git+https://host/repo?tag=v1#foo@1.0.0`.
pub fn package_id(id: &PackageId) -> String {
    let url = match id.source.strip_prefix("path+") {
        Some(dir) => format!("path+{}", file_url(dir)),
        // A git source ends with the commit, which the specification
        // leaves out.
        None => match id.source.strip_prefix("git+") {
            Some(git) => format!("git+{}", git.split('#').next().unwrap_or(git)),
            None => id.source.clone(),
        },
    };
    let path = url.split(['?', '#']).next().unwrap_or(&url);
    let last = path.rsplit('/').next().unwrap_or("");
    if last == id.name {
        format!("{url}#{}", id.version)
    } else {
        format!("{url}#{}@{}", id.name, id.version)
    }
}

/// The `file://` URL of an absolute directory.
fn file_url(dir: &str) -> String {
    // Windows: `C:\dir` is `file:///C:/dir`, without a verbatim prefix.
    let dir = dir.strip_prefix(r"\\?\").unwrap_or(dir);
    let dir = if cfg!(windows) {
        dir.replace('\\', "/")
    } else {
        dir.to_string()
    };
    let mut url = String::from("file://");
    if !dir.starts_with('/') {
        url.push('/');
    }
    for byte in dir.bytes() {
        let plain = byte.is_ascii_alphanumeric() || b"/-_.~!$&'()*+,;=:@".contains(&byte);
        if plain {
            url.push(char::from(byte));
        } else {
            url.push_str(&format!("%{byte:02X}"));
        }
    }
    url
}

fn string(text: &str) -> Value {
    Value::String(text.to_string())
}

fn path(path: &Path) -> Value {
    Value::String(path.to_string_lossy().into_owned())
}

fn strings(items: &[String]) -> Value {
    Value::Array(items.iter().map(|item| string(item)).collect())
}

fn object(members: Vec<(&str, Value)>) -> Value {
    Value::Object(
        members
            .into_iter()
            .map(|(name, value)| (name.to_string(), value))
            .collect(),
    )
}

/// The `target` member: what cargo says of a target.
fn target(target: &Target) -> Value {
    let kind = match target.kind {
        TargetKind::Lib => strings(&target.crate_types),
        TargetKind::Bin => strings(&["bin".to_string()]),
        TargetKind::Example => strings(&["example".to_string()]),
        TargetKind::Test => strings(&["test".to_string()]),
        TargetKind::Bench => strings(&["bench".to_string()]),
        TargetKind::CustomBuild => strings(&["custom-build".to_string()]),
    };
    let mut members = vec![
        ("kind", kind),
        ("crate_types", strings(&target.crate_types)),
        ("name", string(&target.name)),
        ("src_path", path(&target.path)),
        ("edition", string(target.edition.as_str())),
    ];
    if !target.required_features.is_empty() {
        members.push(("required-features", strings(&target.required_features)));
    }
    members.push(("doc", Value::Bool(target.doc)));
    members.push(("doctest", Value::Bool(target.doctestable())));
    members.push(("test", Value::Bool(target.test)));
    object(members)
}

/// The members every message about a target starts with.
fn head<'a>(reason: &str, package: &PackageInput, of: &Target) -> Vec<(&'a str, Value)> {
    vec![
        ("reason", string(reason)),
        ("package_id", string(&package_id(&package.id))),
        ("manifest_path", path(&package.manifest.manifest_path)),
        ("target", target(of)),
    ]
}

/// `value` with the members of every object in it sorted by name, as
/// cargo's JSON writer leaves them.
fn sorted(value: Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.into_iter().map(sorted).collect()),
        Value::Object(members) => {
            let mut members: Vec<(String, Value)> = members
                .into_iter()
                .map(|(name, value)| (name, sorted(value)))
                .collect();
            members.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(members)
        }
        other => other,
    }
}

/// The `compiler-message` line of a diagnostic the compiler wrote as
/// `line` about a target; `None` when the line is not a diagnostic.
///
/// As cargo writes it: with `ansi` (`json-diagnostic-rendered-ansi`) the
/// compiler's object as it is; without, `rendered` first and without its
/// colours, then the other members sorted by name, then `code`.
pub fn compiler_message(
    package: &PackageInput,
    of: &Target,
    line: &str,
    ansi: bool,
) -> Option<String> {
    let Ok(Value::Object(members)) = json::parse(line) else {
        return None;
    };
    let mut rendered = None;
    let mut code = Value::Null;
    let mut rest = Vec::new();
    for (name, value) in &members {
        match (name.as_str(), value) {
            ("rendered", Value::String(text)) => rendered = Some(text.clone()),
            ("code", value) => code = sorted(value.clone()),
            (_, value) => rest.push((name.clone(), value.clone())),
        }
    }
    let rendered = rendered?;
    let message = if ansi {
        Value::Object(members)
    } else {
        let rendered = crate::rustc::diag::strip_ansi(&rendered);
        let mut message = vec![("rendered".to_string(), Value::String(rendered))];
        if let Value::Object(rest) = sorted(Value::Object(rest)) {
            message.extend(rest);
        }
        message.push(("code".to_string(), code));
        Value::Object(message)
    };
    let mut members = head("compiler-message", package, of);
    members.push(("message", message));
    Some(object(members).to_string())
}

/// What a `compiler-artifact` line says beyond the package and target.
#[derive(Debug, Clone)]
pub struct ArtifactInfo<'a> {
    /// The settings the unit was compiled with.
    pub profile: &'a ProfileSettings,
    /// Whether it was compiled as a test.
    pub test: bool,
    /// The features that are on.
    pub features: &'a [String],
    /// Its files, where a user finds them.
    pub filenames: Vec<std::path::PathBuf>,
    /// The program, when the unit makes one to run.
    pub executable: Option<std::path::PathBuf>,
    /// Whether the unit was up to date.
    pub fresh: bool,
}

/// The `compiler-artifact` line of a unit.
pub fn compiler_artifact(package: &PackageInput, of: &Target, info: &ArtifactInfo<'_>) -> String {
    let profile = info.profile;
    // As cargo writes it: a number for the levels that have one.
    let debuginfo = match profile.debug {
        DebugInfo::None => Value::Number(0.0),
        DebugInfo::Limited => Value::Number(1.0),
        DebugInfo::Full => Value::Number(2.0),
        DebugInfo::LineDirectivesOnly => string("line-directives-only"),
        DebugInfo::LineTablesOnly => string("line-tables-only"),
    };
    let mut members = head("compiler-artifact", package, of);
    members.push((
        "profile",
        object(vec![
            ("opt_level", string(&profile.opt_level)),
            ("debuginfo", debuginfo),
            ("debug_assertions", Value::Bool(profile.debug_assertions)),
            ("overflow_checks", Value::Bool(profile.overflow_checks)),
            ("test", Value::Bool(info.test)),
        ]),
    ));
    members.push(("features", strings(info.features)));
    members.push((
        "filenames",
        Value::Array(info.filenames.iter().map(|file| path(file)).collect()),
    ));
    members.push((
        "executable",
        info.executable.as_deref().map_or(Value::Null, path),
    ));
    members.push(("fresh", Value::Bool(info.fresh)));
    object(members).to_string()
}

/// The `build-script-executed` line of a build script that said `output`
/// and wrote to `out_dir`.
pub fn build_script_executed(
    package: &PackageInput,
    output: &BuildOutput,
    out_dir: &Path,
) -> String {
    let env = output
        .env
        .iter()
        .map(|(name, value)| Value::Array(vec![string(name), string(value)]))
        .collect();
    object(vec![
        ("reason", string("build-script-executed")),
        ("package_id", string(&package_id(&package.id))),
        ("linked_libs", strings(&output.library_links)),
        ("linked_paths", strings(&output.library_paths)),
        ("cfgs", strings(&output.cfgs)),
        ("env", Value::Array(env)),
        ("out_dir", path(out_dir)),
    ])
    .to_string()
}

/// The `build-finished` line.
pub fn build_finished(success: bool) -> String {
    object(vec![
        ("reason", string("build-finished")),
        ("success", Value::Bool(success)),
    ])
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_ids_are_cargo_specifications() {
        let id = |name: &str, source: &str| package_id(&PackageId::new(name, "0.1.0", source));
        if cfg!(unix) {
            assert_eq!(id("app", "path+/w s/app"), "path+file:///w%20s/app#0.1.0");
            assert_eq!(id("app", "path+/ws/x"), "path+file:///ws/x#app@0.1.0");
        }
        assert_eq!(
            id(
                "serde",
                "registry+https://github.com/rust-lang/crates.io-index"
            ),
            "registry+https://github.com/rust-lang/crates.io-index#serde@0.1.0"
        );
        assert_eq!(
            id("foo", "git+https://host/repo?tag=v1#0123456789"),
            "git+https://host/repo?tag=v1#foo@0.1.0"
        );
        assert_eq!(
            id("repo", "git+https://host/repo#0123456789"),
            "git+https://host/repo#0.1.0"
        );
    }

    #[test]
    fn members_are_sorted_after_rendered() {
        let value = json::parse(r#"{"b":{"z":1,"a":[{"y":2,"x":3}]},"a":null}"#).unwrap();
        assert_eq!(
            sorted(value).to_string(),
            r#"{"a":null,"b":{"a":[{"x":3,"y":2}],"z":1}}"#
        );
        assert_eq!(
            build_finished(false),
            r#"{"reason":"build-finished","success":false}"#
        );
    }
}
