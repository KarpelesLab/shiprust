//! Which packages and which of their targets a command line means, by
//! cargo's rules and with cargo's messages.
//!
//! # What differs from cargo
//!
//! - A target that is not found is answered with the list of the targets
//!   there are; cargo first looks for one with a similar name.
//! - `-p` with a pattern (`*`, `?`) selects among the workspace members,
//!   as in cargo; any other value is a package ID specification
//!   ([`super::spec`]) and may name any package of the graph. A package
//!   that is not a member is built with the features the selected members
//!   (or, when none is selected, the default members) give it.

use super::spec::{self, Candidate, Spec};
use crate::build::{Intent, Mode, Selected};
use crate::cfgexpr::CfgSet;
use crate::cli::{BuildArgs, Targets};
use crate::lock::PackageId;
use crate::manifest::{Package, Target, TargetKind, Workspace};
use crate::resolve::{CliFeatures, FeatureRequest, Location, PackageInfo, Resolve, TargetCfg};
use crate::ui::Shell;
use std::collections::HashSet;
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

/// A selected package: a workspace member, or with `-p` any package of
/// the graph.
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
    /// The selected packages: the members in workspace order, then the
    /// others.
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

/// For a walk of the features that does not tell the host from the
/// target.
pub(super) struct NoInfo;

impl PackageInfo for NoInfo {
    fn is_proc_macro(&self, _id: &PackageId) -> bool {
        false
    }

    fn lib_name(&self, _id: &PackageId) -> Option<String> {
        None
    }
}

/// Every package of the graph as what a specification may name.
pub fn candidates(resolved: &Resolve) -> Vec<Candidate<'_>> {
    resolved
        .packages()
        .iter()
        .map(|package| Candidate {
            id: &package.id,
            dir: match &package.summary.location {
                Location::Path(dir) => Some(dir.as_path()),
                Location::Remote(_) => None,
            },
        })
        .collect()
}

/// Whether the member `candidate` is what the `--exclude` or `-p` value
/// `spec` names: a pattern on the name, or a specification.
fn member_matches(spec: &str, candidate: &Candidate<'_>) -> bool {
    if is_glob(spec) {
        return glob_match(spec, &candidate.id.name);
    }
    Spec::parse(spec).is_ok_and(|spec| spec.matches(candidate))
}

/// The members of `ws` the command line selects, in workspace order, before
/// anything is resolved: only members can be named. A pattern or a name
/// `--exclude` does not find is left to [`packages`] to warn about.
pub fn members<'a>(ws: &'a Workspace, args: &BuildArgs) -> Result<Vec<&'a Package>, String> {
    if !args.workspace && args.packages.is_empty() {
        return Ok(ws.default_packages());
    }
    let specs = if args.workspace {
        &args.exclude
    } else {
        &args.packages
    };
    let mut found = vec![false; specs.len()];
    let mut kept = Vec::new();
    for member in &ws.members {
        let version = member.version.parse().map_err(|e| format!("{e}"))?;
        let id = PackageId::new(member.name.clone(), version, None);
        let candidate = Candidate {
            id: &id,
            dir: Some(&member.dir),
        };
        let mut named = false;
        for (spec, found) in specs.iter().zip(&mut found) {
            if member_matches(spec, &candidate) {
                *found = true;
                named = true;
            }
        }
        if named != args.workspace {
            kept.push(member);
        }
    }
    let missing = |glob: bool| -> Vec<String> {
        let specs = specs.iter().zip(&found);
        specs
            .filter(|(spec, found)| !**found && is_glob(spec) == glob)
            .map(|(spec, _)| format!("`{spec}`"))
            .collect()
    };
    if !args.workspace {
        for (glob, what) in [(false, "package(s)"), (true, "package pattern(s)")] {
            let missing = missing(glob);
            if !missing.is_empty() {
                return Err(format!(
                    "{what} {} not found in workspace `{}`",
                    missing.join(", "),
                    ws.root_dir.display()
                ));
            }
        }
    }
    Ok(kept)
}

/// The packages the command line selects, and how: `--workspace` (less
/// `--exclude`), `-p`, or the default members.
pub fn packages(
    resolved: &Resolve,
    workspace_root: &Path,
    args: &BuildArgs,
    shell: &mut Shell,
) -> Result<(Vec<PackageId>, Scope), String> {
    if !args.exclude.is_empty() && !args.workspace {
        return Err("--exclude can only be used together with --workspace".to_string());
    }
    let everything = candidates(resolved);
    let members: Vec<Candidate<'_>> = everything
        .iter()
        .filter(|candidate| resolved.get(candidate.id).is_some_and(|p| p.member))
        .copied()
        .collect();
    // In the order of the workspace.
    let in_order = |keep: &dyn Fn(&Candidate<'_>) -> bool| -> Vec<PackageId> {
        resolved
            .members()
            .filter(|package| {
                members
                    .iter()
                    .any(|candidate| *candidate.id == package.id && keep(candidate))
            })
            .map(|package| package.id.clone())
            .collect()
    };
    if args.workspace {
        let missing: Vec<&str> = args
            .exclude
            .iter()
            .filter(|spec| !members.iter().any(|c| member_matches(spec, c)))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            shell.warning(format_args!(
                "excluded package(s) `{}` not found in workspace `{}`",
                missing.join(", "),
                workspace_root.display()
            ));
        }
        let kept = in_order(&|c| !args.exclude.iter().any(|spec| member_matches(spec, c)));
        return Ok((kept, Scope::Workspace));
    }
    if args.packages.is_empty() {
        return Ok((resolved.default_members(), Scope::Default));
    }
    // A package that is not a member is one of those the whole workspace
    // uses with its default features, as cargo has it; features cannot
    // be asked of it.
    let is_member = |spec: &str| members.iter().any(|c| member_matches(spec, c));
    let used: Vec<Candidate<'_>> = if args.packages.iter().all(|spec| is_member(spec)) {
        members.clone()
    } else {
        if !args.features.is_empty() || args.all_features || args.no_default_features {
            return Err("cannot specify features for packages outside of workspace".to_string());
        }
        let ids: Vec<PackageId> = resolved.members().map(|p| p.id.clone()).collect();
        let every = TargetCfg {
            triple: crate::resolve::ALL_PLATFORMS,
            cfg: &CfgSet::default(),
        };
        let request = FeatureRequest {
            members: &ids,
            cli: &CliFeatures::default(),
            dev: true,
            target: every,
            host: every,
        };
        let active: HashSet<PackageId> =
            crate::resolve::unified_features(resolved, &NoInfo, &request)
                .map_err(|e| e.to_string())?
                .packages()
                .map(|active| active.id.clone())
                .collect();
        everything
            .iter()
            .filter(|candidate| active.contains(candidate.id))
            .copied()
            .collect()
    };
    let mut patterns: Vec<&str> = Vec::new();
    let mut named: Vec<&PackageId> = Vec::new();
    for spec in &args.packages {
        if is_glob(spec) {
            if !members.iter().any(|c| glob_match(spec, &c.id.name)) {
                return Err(format!(
                    "package pattern(s) `{spec}` not found in workspace `{}`",
                    workspace_root.display()
                ));
            }
            patterns.push(spec);
        } else {
            named.push(spec::find(spec, &used)?);
        }
    }
    let mut kept =
        in_order(&|c| named.contains(&c.id) || patterns.iter().any(|p| glob_match(p, &c.id.name)));
    for id in named {
        if !kept.contains(id) {
            kept.push(id.clone());
        }
    }
    Ok((kept, Scope::Named))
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
}
