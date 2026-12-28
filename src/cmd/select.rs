//! Which packages and which of their targets a command line means, by
//! cargo's rules and with cargo's messages.
//!
//! # What differs from cargo
//!
//! - `-p` selects workspace members only. Cargo also builds a dependency
//!   alone (`-p serde`); that is refused as not supported yet.
//! - A package is named by `name` or `name@version`, with `*` and `?` in
//!   the name; cargo's full package ID specifications (URLs) are not read.
//! - A target that is not found is answered with the list of the targets
//!   there are; cargo first looks for one with a similar name.
//! - `--benches` and `--bench` build with the profile of the command:
//!   there is no `bench` command yet to give them their own.

use crate::build::{Intent, Mode, Selected};
use crate::cli::{BuildArgs, Targets};
use crate::lock::PackageId;
use crate::manifest::{Package, Target, TargetKind};
use crate::resolve::Resolve;
use crate::ui::Shell;
use std::path::Path;
use std::sync::Arc;

/// How the packages were chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// No option: the default members.
    Default,
    /// `--workspace`.
    Workspace,
    /// `-p`.
    Named,
}

/// A selected workspace member.
#[derive(Debug, Clone)]
pub struct Member {
    /// Its identifier in the dependency graph.
    pub id: PackageId,
    /// Its manifest.
    pub manifest: Arc<Package>,
}

/// The packages a command is about.
#[derive(Debug, Clone)]
pub struct Packages {
    /// The members, in workspace order.
    pub members: Vec<Member>,
    /// How they were chosen.
    pub scope: Scope,
}

impl Packages {
    /// Whether a target of these packages has to be named with its
    /// package (`-p`) to be found again: cargo's rule for the `to rerun`
    /// line of a failing test.
    pub fn needs_package_flag(&self, resolved: &Resolve) -> bool {
        match self.scope {
            Scope::Default => resolved.default_members().len() > 1,
            Scope::Workspace => resolved.members().count() > 1,
            Scope::Named => true,
        }
    }

    /// Where a target was looked for, for "no bin target named ...".
    fn describe(&self) -> String {
        if self.scope == Scope::Default {
            return "default-run packages".to_string();
        }
        let names: Vec<String> = self
            .members
            .iter()
            .map(|member| format!("`{}`", member.id.name))
            .collect();
        let noun = if names.len() == 1 {
            "package"
        } else {
            "packages"
        };
        format!("{} {noun}", names.join(", "))
    }
}

/// Whether `text` matches the pattern `pattern`, where `*` stands for any
/// run of characters and `?` for one.
fn glob_match(pattern: &str, text: &str) -> bool {
    fn go(pattern: &[char], text: &[char]) -> bool {
        match pattern.split_first() {
            None => text.is_empty(),
            Some(('*', rest)) => (0..=text.len()).any(|skip| go(rest, &text[skip..])),
            Some(('?', rest)) => !text.is_empty() && go(rest, &text[1..]),
            Some((c, rest)) => text.first() == Some(c) && go(rest, &text[1..]),
        }
    }
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    go(&pattern, &text)
}

fn is_glob(pattern: &str) -> bool {
    pattern.contains(['*', '?'])
}

/// Whether the package `id` is what the `-p` value `spec` names.
fn spec_matches(spec: &str, id: &PackageId) -> bool {
    let (name, version) = match spec.split_once('@') {
        Some((name, version)) => (name, Some(version)),
        None => (spec, None),
    };
    let version_ok = version.is_none_or(|version| {
        let full = id.version.to_string();
        // `1`, `1.2` and `1.2.3` all name 1.2.3.
        full == version || full.starts_with(&format!("{version}."))
    });
    version_ok && glob_match(name, &id.name)
}

/// The members the command line selects: `--workspace` (less `--exclude`),
/// `-p`, or the default members.
pub fn packages(
    resolved: &Resolve,
    workspace_root: &Path,
    args: &BuildArgs,
    shell: &mut Shell,
) -> Result<Packages, String> {
    let member = |id: &PackageId| -> Result<Member, String> {
        let manifest = resolved
            .get(id)
            .and_then(|package| package.manifest.clone())
            .ok_or_else(|| format!("package `{id}` has no manifest"))?;
        Ok(Member {
            id: id.clone(),
            manifest,
        })
    };
    if !args.exclude.is_empty() && !args.workspace {
        return Err("--exclude can only be used together with --workspace".to_string());
    }
    let all: Vec<PackageId> = resolved.members().map(|p| p.id.clone()).collect();
    let (ids, scope) = if args.workspace {
        let missing: Vec<&str> = args
            .exclude
            .iter()
            .filter(|spec| !all.iter().any(|id| spec_matches(spec, id)))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            shell.warning(format_args!(
                "excluded package(s) `{}` not found in workspace `{}`",
                missing.join(", "),
                workspace_root.display()
            ));
        }
        let kept = all
            .into_iter()
            .filter(|id| !args.exclude.iter().any(|spec| spec_matches(spec, id)))
            .collect();
        (kept, Scope::Workspace)
    } else if !args.packages.is_empty() {
        for spec in &args.packages {
            if all.iter().any(|id| spec_matches(spec, id)) {
                continue;
            }
            if resolved
                .packages()
                .iter()
                .any(|package| spec_matches(spec, &package.id))
            {
                return Err(format!(
                    "package `{spec}` is a dependency, not a member of the workspace: \
                     building a dependency by itself is not supported yet"
                ));
            }
            return Err(format!(
                "package ID specification `{spec}` did not match any packages"
            ));
        }
        let kept = all
            .into_iter()
            .filter(|id| args.packages.iter().any(|spec| spec_matches(spec, id)))
            .collect();
        (kept, Scope::Named)
    } else {
        (resolved.default_members(), Scope::Default)
    };
    let members = ids.iter().map(member).collect::<Result<_, _>>()?;
    Ok(Packages { members, scope })
}

/// The targets of one package to build.
pub type Roots = Vec<(PackageId, Vec<Selected>)>;

fn mode_of(intent: Intent, test: bool) -> Mode {
    match (intent, test) {
        (Intent::Check, false) => Mode::Check,
        (Intent::Check, true) => Mode::CheckTest,
        (Intent::Build, false) => Mode::Build,
        _ => Mode::Test,
    }
}

fn kind_word(kind: TargetKind) -> &'static str {
    match kind {
        TargetKind::Lib => "lib",
        TargetKind::Bin => "bin",
        TargetKind::Example => "example",
        TargetKind::Test => "test",
        TargetKind::Bench => "bench",
        TargetKind::CustomBuild => "build script",
    }
}

/// Collects the targets a rule selects into `roots`.
struct Picker<'a> {
    packages: &'a Packages,
    roots: Roots,
}

impl Picker<'_> {
    fn add(&mut self, package: usize, target: &Target, mode: Mode, explicit: bool) {
        let list = &mut self.roots[package].1;
        if let Some(found) = list
            .iter_mut()
            .find(|s| s.kind == target.kind && s.name == target.name && s.mode == mode)
        {
            found.explicit |= explicit;
            return;
        }
        list.push(Selected {
            kind: target.kind,
            name: target.name.clone(),
            mode,
            explicit,
        });
    }

    /// Every target `keep` accepts, in every package.
    fn all(&mut self, keep: impl Fn(&Target) -> bool, mode: Mode) {
        for (index, member) in self.packages.members.iter().enumerate() {
            for target in member.manifest.targets.iter().filter(|t| keep(t)) {
                self.add(index, target, mode, false);
            }
        }
    }

    /// The targets of `kind` named (or matched by the patterns) `names`:
    /// each must be found in a package at least.
    fn named(&mut self, kind: TargetKind, names: &[String], mode: Mode) -> Result<(), String> {
        for name in names {
            let mut found = false;
            for (index, member) in self.packages.members.iter().enumerate() {
                for target in &member.manifest.targets {
                    if target.kind == kind && glob_match(name, &target.name) {
                        found = true;
                        self.add(index, target, mode, true);
                    }
                }
            }
            if !found {
                return Err(not_found(self.packages, kind, name));
            }
        }
        Ok(())
    }
}

/// Cargo's message for a target that no selected package has.
fn not_found(packages: &Packages, kind: TargetKind, name: &str) -> String {
    let word = kind_word(kind);
    let how = if is_glob(name) {
        "matches pattern"
    } else {
        "named"
    };
    let mut message = format!("no {word} target {how} `{name}` in {}", packages.describe());
    let mut available: Vec<&str> = packages
        .members
        .iter()
        .flat_map(|member| member.manifest.targets.iter())
        .filter(|target| target.kind == kind)
        .map(|target| target.name.as_str())
        .collect();
    available.sort();
    available.dedup();
    if !available.is_empty() {
        message.push_str(&format!("\nhelp: available {word} targets:"));
        for name in available {
            message.push_str(&format!("\n    {name}"));
        }
    }
    message
}

/// The targets of `packages` the command line selects for a command of
/// `intent`, as cargo chooses them.
pub fn targets(packages: &Packages, filter: &Targets, intent: Intent) -> Result<Roots, String> {
    let empty: Roots = packages
        .members
        .iter()
        .map(|member| (member.id.clone(), Vec::new()))
        .collect();
    if filter.is_default() {
        return Ok(packages
            .members
            .iter()
            .map(|member| {
                (
                    member.id.clone(),
                    Selected::defaults(&member.manifest, intent),
                )
            })
            .collect());
    }
    let mut picker = Picker {
        packages,
        roots: empty,
    };
    let plain = mode_of(intent, false);
    let as_test = mode_of(intent, true);
    let all = filter.all_targets;

    if filter.lib || all {
        let before: usize = picker.roots.iter().map(|(_, list)| list.len()).sum();
        picker.all(|t| t.kind == TargetKind::Lib, plain);
        let after: usize = picker.roots.iter().map(|(_, list)| list.len()).sum();
        if after == before && !all {
            let names: Vec<&str> = packages
                .members
                .iter()
                .map(|member| member.id.name.as_str())
                .collect();
            return Err(match names.as_slice() {
                [name] => format!("no library targets found in package `{name}`"),
                _ => format!("no library targets found in packages: {}", names.join(", ")),
            });
        }
    }
    if filter.bins || all {
        picker.all(|t| t.kind == TargetKind::Bin, plain);
    } else {
        picker.named(TargetKind::Bin, &filter.bin, plain)?;
    }
    if filter.examples || all {
        picker.all(|t| t.kind == TargetKind::Example, plain);
    } else {
        picker.named(TargetKind::Example, &filter.example, plain)?;
    }
    // `--tests` is what `ship test` would build as tests; `--test NAME` is
    // an integration test.
    if filter.tests || all {
        picker.all(|t| t.test && t.kind != TargetKind::CustomBuild, as_test);
    } else {
        picker.named(TargetKind::Test, &filter.test, as_test)?;
    }
    if filter.benches || all {
        picker.all(|t| t.bench && t.kind != TargetKind::CustomBuild, as_test);
    } else {
        picker.named(TargetKind::Bench, &filter.bench, as_test)?;
    }
    Ok(picker.roots)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs() {
        assert!(glob_match("foo", "foo"));
        assert!(!glob_match("foo", "foo2"));
        assert!(glob_match("foo*", "foo-bar"));
        assert!(glob_match("*-bar", "foo-bar"));
        assert!(glob_match("f?o", "foo"));
        assert!(!glob_match("f?o", "fo"));
        assert!(glob_match("*", ""));
        assert!(!glob_match("a*b", "ac"));
    }

    #[test]
    fn specs() {
        let version = "1.2.3".parse().unwrap();
        let id = PackageId::new("foo", version, None);
        assert!(spec_matches("foo", &id));
        assert!(spec_matches("foo@1.2.3", &id));
        assert!(spec_matches("foo@1.2", &id));
        assert!(spec_matches("foo@1", &id));
        assert!(!spec_matches("foo@1.3", &id));
        assert!(!spec_matches("foo@12", &id));
        assert!(spec_matches("f*", &id));
        assert!(!spec_matches("bar", &id));
    }
}
