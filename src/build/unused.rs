//! The dependencies of a package that nothing in it uses: cargo 1.101's
//! lint `cargo::unused_dependencies`, on by default.
//!
//! Every compiler run is asked which of the crates it was given with
//! `--extern` it did not use (`--json=unused-externs-silent` with
//! `--force-warn=unused_crate_dependencies`; `use foo as _` is a use). The
//! answer is one line of the compiler's messages, recorded with them, so
//! that a unit that is up to date still has it. One target not using a
//! dependency says nothing: [`find`] puts together what all the targets of
//! a package said, at the end of a build, also of one that failed.
//!
//! # What is looked at
//!
//! The members of the workspace the command selects, not what they depend
//! on:
//!
//! - `[dependencies]`, the optional ones that are on and the tables of the
//!   platform built for included: against the library and the binaries, all
//!   of them, and so only when the command is about all of them
//!   ([`Request::exhaustive`]) and built or checked them all. A binary
//!   built as a test counts as the binary, as for cargo. What only a test,
//!   an example or a benchmark uses is unused here, and the help says to
//!   move it;
//! - `[build-dependencies]`: against the build script, whatever targets
//!   the command names. Without a build script, [`without_script`] finds
//!   them before anything is built;
//! - `[dev-dependencies]`: never, since tests, examples, benchmarks and
//!   documentation tests are seldom all built.
//!
//! A crate that is also below another dependency of the package is left
//! alone: naming it may be there to turn a feature on or to hold a
//! version.
//!
//! # The level
//!
//! `[lints.cargo] unused_dependencies` or one of the groups it is in,
//! `style` and `default`; `[workspace.lints.cargo]` for a package that
//! inherits it. `allow` says nothing; `deny` and `forbid` are errors: what
//! was built stays, and the command fails. `RUSTFLAGS` (`--cap-lints`,
//! `-Dwarnings`) and `[lints.rust]` have no part in it.
//!
//! # Where this differs from cargo
//!
//! Cargo reports a dependency when as many compiler runs did not use it as
//! it expected to be given it. In `cargo test`, where a program is compiled
//! once as itself and once as a test, the two numbers can differ and an
//! unused dependency goes unreported; or a dependency is reported that a
//! program left out of the tests uses, or a dev-dependency that an example
//! uses. Here `test` reports what `build` would, when it compiles every
//! library and binary, and nothing otherwise.

use super::input::{DepKind, PackageKind, Request};
use super::unit::{Compiler, DepRole, Plan, Side, Unit, UnitMode};
use crate::cfgexpr::{CfgSet, Platform};
use crate::manifest::{self, Package, TargetKind};
use crate::rustc::version::Version;
use std::collections::HashSet;
use std::ops::Range;
use std::path::Path;
use toml::de::{DeTable, DeValue};

/// The lint, without its tool.
const LINT: &str = "unused_dependencies";
/// The groups of cargo's lints it belongs to.
const GROUPS: [&str; 2] = ["default", "style"];
/// The columns a line of the manifest is cut to when standard error is not
/// a terminal, as cargo has it.
const WIDTH: usize = 140;

/// Whether the compiler can say which crates it did not use without
/// `-Zunstable-options`. 1.70 cannot; 1.81 is the oldest one known to,
/// and `ship` gives every compiler `--check-cfg`, which takes 1.80.
pub fn supported(version: &Version) -> bool {
    version.at_least(1, 81, 0)
}

/// An entry of a manifest that nothing uses.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    /// Its key.
    name: String,
    /// Its table.
    kind: manifest::DepKind,
    /// The `<spec>` of `[target.<spec>.dependencies]`.
    target: Option<String>,
    /// Whether a test, an example or a benchmark that was built uses it.
    dev_use: bool,
}

/// The unused dependencies of a package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// The package: an index into [`Request::packages`].
    pub package: usize,
    entries: Vec<Entry>,
}

/// What to print about a package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    /// The diagnostics.
    pub text: String,
    /// The line that ends them, without `warning: ` or `error: `.
    pub summary: String,
    /// Whether they are errors.
    pub error: bool,
}

/// What a unit counts for, `None` when it says nothing of its package's
/// dependencies. A library compiled as a test executable is a test; the
/// check of one, and a binary compiled as a test, count as themselves, as
/// for cargo.
fn counts_for(kind: TargetKind, mode: UnitMode) -> Option<DepKind> {
    if !matches!(
        mode,
        UnitMode::Build | UnitMode::Check { .. } | UnitMode::Test
    ) {
        return None;
    }
    Some(match kind {
        TargetKind::Lib if mode == UnitMode::Test => DepKind::Dev,
        TargetKind::Lib | TargetKind::Bin => DepKind::Normal,
        TargetKind::Example | TargetKind::Test | TargetKind::Bench => DepKind::Dev,
        TargetKind::CustomBuild => DepKind::Build,
    })
}

/// The units below the direct dependencies of `units`, those of package
/// `pkg` left out.
fn indirect(plan: &Plan, pkg: usize, units: &[usize]) -> HashSet<usize> {
    let mut below = HashSet::new();
    let mut stack: Vec<usize> = units
        .iter()
        .flat_map(|&unit| &plan.units[unit].deps)
        .filter(|dep| matches!(dep.role, DepRole::Extern(_)) && plan.units[dep.unit].pkg != pkg)
        .map(|dep| dep.unit)
        .collect();
    let mut seen: HashSet<usize> = stack.iter().copied().collect();
    while let Some(at) = stack.pop() {
        for dep in &plan.units[at].deps {
            below.insert(dep.unit);
            if seen.insert(dep.unit) {
                stack.push(dep.unit);
            }
        }
    }
    below
}

/// The unused dependencies of the packages `req` is about, in its order.
///
/// `said` has, for each unit of `plan`, the crates it did not use, or
/// `None` when it did not say: it was not run, failed too early, or the
/// compiler is too old ([`supported`]).
pub fn find(
    req: &Request,
    plan: &Plan,
    compiler: &Compiler,
    said: &[Option<Vec<String>>],
) -> Vec<Found> {
    let mut found = Vec::new();
    for root in &req.roots {
        let Some(pkg) = req.packages.iter().position(|p| p.id == root.package) else {
            continue;
        };
        let compiled = plan.roots.iter().any(|&unit| {
            let of = &plan.units[unit];
            of.pkg == pkg && counts_for(kind_of(req, of), of.mode).is_some()
        });
        if req.packages[pkg].kind != PackageKind::Member || !compiled {
            continue;
        }
        let units_for = |kind: DepKind| -> Vec<usize> {
            (0..plan.units.len())
                .filter(|&unit| {
                    let of = &plan.units[unit];
                    of.pkg == pkg && counts_for(kind_of(req, of), of.mode) == Some(kind)
                })
                .collect()
        };
        let mut entries = Vec::new();
        let normal = units_for(DepKind::Normal);
        if req.exhaustive && covers(req, plan, pkg, &normal) {
            let tests = units_for(DepKind::Dev);
            entries.extend(unused(
                req,
                plan,
                compiler,
                said,
                (pkg, DepKind::Normal),
                &normal,
                &tests,
            ));
        }
        let scripts = units_for(DepKind::Build);
        entries.extend(unused(
            req,
            plan,
            compiler,
            said,
            (pkg, DepKind::Build),
            &scripts,
            &[],
        ));
        if !entries.is_empty() {
            found.push(Found {
                package: pkg,
                entries,
            });
        }
    }
    found
}

fn kind_of(req: &Request, unit: &Unit) -> TargetKind {
    req.packages[unit.pkg].manifest.targets[unit.target].kind
}

/// Whether `units` have every library and binary of the package among
/// them whose `required-features` are on.
fn covers(req: &Request, plan: &Plan, pkg: usize, units: &[usize]) -> bool {
    let Some(&first) = units.first() else {
        return false;
    };
    let features = &plan.units[first].features;
    let targets = &req.packages[pkg].manifest.targets;
    targets.iter().enumerate().all(|(index, target)| {
        !matches!(target.kind, TargetKind::Lib | TargetKind::Bin)
            || !target
                .required_features
                .iter()
                .all(|f| features.contains(f))
            || units.iter().any(|&unit| plan.units[unit].target == index)
    })
}

/// The entries of one kind that none of `units` uses; `tests` are the
/// units whose use is worth a word in the help.
fn unused(
    req: &Request,
    plan: &Plan,
    compiler: &Compiler,
    said: &[Option<Vec<String>>],
    (pkg, kind): (usize, DepKind),
    units: &[usize],
    tests: &[usize],
) -> Vec<Entry> {
    // Each must have answered: the one that did not may be the user.
    if units.iter().any(|&unit| said[unit].is_none()) {
        return Vec::new();
    }
    let given = |unit: usize, name: &str| {
        plan.units[unit]
            .deps
            .iter()
            .find(|dep| matches!(&dep.role, DepRole::Extern(n) if n == name))
            .map(|dep| dep.unit)
    };
    let uses = |unit: usize, name: &str| {
        given(unit, name).is_some()
            && said[unit]
                .as_ref()
                .is_some_and(|names| !names.iter().any(|n| n == name))
    };
    let below = indirect(plan, pkg, units);
    let package = &req.packages[pkg];
    let mut entries: Vec<Entry> = Vec::new();
    // Of the crates given, by the platform they are for.
    let mut seen: HashSet<(Side, &str)> = HashSet::new();
    for &unit in units {
        let of = &plan.units[unit];
        let side = match kind {
            DepKind::Build => Side::Host,
            _ => of.side,
        };
        let activation = [&package.target, &package.host];
        let deps = activation.into_iter().flatten().flat_map(|a| &a.deps);
        for dep in deps.filter(|dep| dep.kind == kind) {
            let name = dep.extern_name.as_str();
            let Some(dep_unit) = given(unit, name) else {
                continue;
            };
            if !seen.insert((side, name))
                || below.contains(&dep_unit)
                || units.iter().any(|&unit| uses(unit, name))
            {
                continue;
            }
            let info = match side {
                Side::Host => &compiler.host,
                Side::Target => &compiler.target,
            };
            let cfgs = CfgSet::from_rustc(&info.cfg_lines.join("\n")).unwrap_or_default();
            let library = req.packages[plan.units[dep_unit].pkg]
                .manifest
                .lib()
                .map(|lib| lib.crate_name());
            let dev_use = tests.iter().any(|&unit| uses(unit, name));
            for written in &package.manifest.dependencies {
                // An entry that renames gives the crate its own name; one
                // that does not leaves it the library's, which need not be
                // the package's.
                let called = if written.name == written.package {
                    library.as_deref() == Some(name)
                } else {
                    written.crate_name() == name
                };
                let same =
                    called && same_kind(written.kind, kind) && written.package == dep.package.name;
                let here = written.target.as_ref().is_none_or(|spec| {
                    Platform::parse(spec).is_ok_and(|p| p.matches(&info.triple, &cfgs))
                });
                let entry = Entry {
                    name: written.name.clone(),
                    kind: written.kind,
                    target: written.target.clone(),
                    dev_use,
                };
                if same && here && !entries.contains(&entry) {
                    entries.push(entry);
                }
            }
        }
    }
    entries.sort_by(|a, b| (&a.name, &a.target).cmp(&(&b.name, &b.target)));
    entries
}

fn same_kind(written: manifest::DepKind, kind: DepKind) -> bool {
    matches!(
        (written, kind),
        (manifest::DepKind::Normal, DepKind::Normal)
            | (manifest::DepKind::Dev, DepKind::Dev)
            | (manifest::DepKind::Build, DepKind::Build)
    )
}

/// The `[build-dependencies]` of a package that has no build script to use
/// them, which takes no compiler to tell. Like cargo, `[target]` tables
/// are not looked at.
pub fn without_script(
    package: &Package,
    workspace_root: &Path,
    color: bool,
    width: Option<usize>,
) -> Option<Shown> {
    if package
        .targets
        .iter()
        .any(|target| target.kind == TargetKind::CustomBuild)
    {
        return None;
    }
    let mut entries: Vec<Entry> = package
        .dependencies
        .iter()
        .filter(|dep| dep.kind == manifest::DepKind::Build && dep.target.is_none())
        .map(|dep| Entry {
            name: dep.name.clone(),
            kind: dep.kind,
            target: None,
            dev_use: false,
        })
        .collect();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    show(package, &entries, true, workspace_root, color, width)
}

impl Found {
    /// What to print of it, `manifest` being the package's; `None` when its
    /// lints allow it. `width` is that of the terminal, if there is one.
    pub fn show(
        &self,
        manifest: &Package,
        workspace_root: &Path,
        color: bool,
        width: Option<usize>,
    ) -> Option<Shown> {
        show(manifest, &self.entries, false, workspace_root, color, width)
    }
}

/// The level of the lint for a package, and whether its `[lints]` set it.
fn level(package: &Package) -> (manifest::LintLevel, bool) {
    use manifest::LintLevel;
    package
        .lints
        .lints
        .iter()
        .filter(|lint| {
            lint.tool == "cargo" && (lint.name == LINT || GROUPS.contains(&lint.name.as_str()))
        })
        // `forbid` is final; then the highest priority, and the first name
        // where two are the same, as in cargo.
        .max_by_key(|lint| {
            (
                lint.level == LintLevel::Forbid,
                lint.priority,
                std::cmp::Reverse(&lint.name),
            )
        })
        .map_or((LintLevel::Warn, false), |lint| (lint.level, true))
}

fn show(
    package: &Package,
    entries: &[Entry],
    no_script: bool,
    workspace_root: &Path,
    color: bool,
    width: Option<usize>,
) -> Option<Shown> {
    use manifest::LintLevel;
    let (level, set) = level(package);
    if entries.is_empty() || level == LintLevel::Allow {
        return None;
    }
    let error = level != LintLevel::Warn;
    let word = match level {
        LintLevel::Forbid => "forbid",
        LintLevel::Deny => "deny",
        _ => "warn",
    };
    let by = if set { "in `[lints]`" } else { "by default" };
    let file = package
        .manifest_path
        .strip_prefix(workspace_root)
        .unwrap_or(&package.manifest_path);
    let text = std::fs::read_to_string(&package.manifest_path).unwrap_or_default();
    let styles = Styles::new(color, error);
    let mut out = String::new();
    for (index, entry) in entries.iter().enumerate() {
        let what = if no_script {
            "unused build dependency"
        } else {
            "unused dependency"
        };
        out.push_str(&styles.title(&format!("{what} `{}`", entry.name)));
        let place = locate(&text, entry, no_script);
        let gutter = match place {
            Some(place) => snippet(
                &mut out,
                &styles,
                &file.display().to_string(),
                &text,
                place,
                width.unwrap_or(WIDTH),
            ),
            None => 1,
        };
        if index == 0 {
            out.push_str(&format!(
                "{} {}{}: `cargo::{LINT}` is set to `{word}` {by}\n",
                " ".repeat(gutter),
                styles.frame("= "),
                styles.bold("note"),
            ));
        }
        out.push_str(&format!(
            "{}: consider removing the dependency on `{}`\n",
            styles.help(),
            entry.name
        ));
        if entry.dev_use {
            out.push_str(&format!(
                "{}: to still use for development builds, move to `dev-dependencies`\n",
                styles.help()
            ));
        }
    }
    let count = entries.len();
    let summary = if error {
        let what = if no_script { "parse" } else { "finalize" };
        format!(
            "could not {what} `{}` (manifest) due to {}",
            package.name,
            crate::ui::plural(count, "previous error")
        )
    } else {
        format!(
            "`{}` (manifest) generated {}",
            package.name,
            crate::ui::plural(count, "warning")
        )
    };
    Some(Shown {
        text: out,
        summary,
        error,
    })
}

/// The table `name` in `of`.
fn table<'t, 'i>(of: &'t DeTable<'i>, name: &str) -> Option<&'t DeTable<'i>> {
    of.iter()
        .find(|(key, _)| key.get_ref() == name)
        .and_then(|(_, value)| match value.get_ref() {
            DeValue::Table(table) => Some(table),
            _ => None,
        })
}

/// Where an entry is in the text of its manifest: its key, and with
/// `whole` its value too when that is written behind the key.
fn locate(text: &str, entry: &Entry, whole: bool) -> Option<Range<usize>> {
    let parsed = DeTable::parse(text).ok()?;
    let mut root = parsed.get_ref();
    if let Some(spec) = &entry.target {
        root = table(table(root, "target")?, spec)?;
    }
    let (name, old) = match entry.kind {
        manifest::DepKind::Normal => ("dependencies", ""),
        manifest::DepKind::Dev => ("dev-dependencies", "dev_dependencies"),
        manifest::DepKind::Build => ("build-dependencies", "build_dependencies"),
    };
    let entries = table(root, name).or_else(|| table(root, old))?;
    let (key, value) = entries
        .iter()
        .find(|(key, _)| key.get_ref() == &entry.name)?;
    let mut span = key.span();
    if whole {
        // Of a table with a header of its own, that is the rest of the
        // header, as cargo shows it.
        span.end = span.end.max(value.span().end);
    }
    Some(span)
}

/// Writes the lines of the manifest `span` is on, as the compiler shows
/// source, and returns the width of the line numbers.
fn snippet(
    out: &mut String,
    styles: &Styles,
    file: &str,
    text: &str,
    span: Range<usize>,
    width: usize,
) -> usize {
    // Line numbers from 1; columns in characters, tabs shown as four.
    let place = |at: usize| {
        let before = &text[..at];
        let start = before.rfind('\n').map_or(0, |at| at + 1);
        (before.matches('\n').count() + 1, &before[start..])
    };
    let wide = |text: &str| text.chars().map(|c| if c == '\t' { 4 } else { 1 }).sum();
    let (first, before) = place(span.start);
    let (last, before_end) = place(span.end);
    let gutter = last.to_string().len();
    let pad = " ".repeat(gutter);
    let bar = styles.frame("|");
    out.push_str(&format!(
        "{pad}{}{file}:{first}:{}\n{pad} {bar}\n",
        styles.frame("--> "),
        before.chars().count() + 1
    ));
    let end: usize = wide(before_end);
    for number in first..=last {
        let line = text.lines().nth(number - 1).unwrap_or_default();
        let mut line = line.replace('\t', "    ");
        let side = match (first == last, number == first) {
            (true, _) => String::new(),
            (false, true) => styles.mark("/ "),
            (false, false) => styles.mark("| "),
        };
        // A long line is cut, unless what is pointed at is in the cut.
        let room = width.saturating_sub(gutter + 3);
        if first == last && line.chars().count() > room && end + 3 <= room {
            line = line.chars().take(room - 3).collect::<String>() + "...";
        }
        let number = styles.frame(&format!("{number:>gutter$}"));
        let line = format!("{number} {bar} {side}{line}");
        out.push_str(line.trim_end());
        out.push('\n');
    }
    let marks = if first == last {
        let start: usize = wide(before);
        format!(
            "{}{}",
            " ".repeat(start),
            styles.mark(&"^".repeat((end - start).max(1)))
        )
    } else {
        styles.mark(&format!("|{}^", "_".repeat(end)))
    };
    out.push_str(&format!("{pad} {bar} {marks}\n{pad} {bar}\n"));
    gutter
}

/// The colours of a diagnostic, as cargo has them.
struct Styles {
    color: bool,
    error: bool,
}

impl Styles {
    fn new(color: bool, error: bool) -> Styles {
        Styles { color, error }
    }

    fn paint(&self, style: &str, text: &str) -> String {
        if self.color {
            format!("{style}{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    fn mark(&self, text: &str) -> String {
        let style = if self.error {
            "\x1b[1m\x1b[91m"
        } else {
            "\x1b[1m\x1b[33m"
        };
        self.paint(style, text)
    }

    fn title(&self, text: &str) -> String {
        let label = if self.error { "error" } else { "warning" };
        format!("{}{}\n", self.mark(label), self.bold(&format!(": {text}")))
    }

    fn bold(&self, text: &str) -> String {
        self.paint("\x1b[1m", text)
    }

    fn frame(&self, text: &str) -> String {
        self.paint("\x1b[1m\x1b[94m", text)
    }

    fn help(&self) -> String {
        self.paint("\x1b[1m\x1b[96m", "help")
    }
}
