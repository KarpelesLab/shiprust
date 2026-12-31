//! The targets of a package: `[lib]`, `[[bin]]`, `[[example]]`, `[[test]]`,
//! `[[bench]]`, the build script, and cargo's discovery of the ones that are
//! not declared.

use super::package::Edition;
use super::table::{Diag, Tbl};
use super::{Error, Stage, normalize};
use std::path::{Path, PathBuf};
use toml::Value;

/// What a target is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TargetKind {
    /// The library (`[lib]`), a procedural macro included.
    Lib,
    /// A binary (`[[bin]]`).
    Bin,
    /// An example (`[[example]]`).
    Example,
    /// An integration test (`[[test]]`).
    Test,
    /// A benchmark (`[[bench]]`).
    Bench,
    /// The build script.
    CustomBuild,
}

impl TargetKind {
    /// How cargo names the kind when it lists targets.
    fn listed(self) -> &'static str {
        match self {
            TargetKind::Test => "integration-test",
            TargetKind::CustomBuild => "build-script",
            other => other.section(),
        }
    }

    /// The name of the manifest section, also used in messages.
    fn section(self) -> &'static str {
        match self {
            TargetKind::Lib => "lib",
            TargetKind::Bin => "bin",
            TargetKind::Example => "example",
            TargetKind::Test => "test",
            TargetKind::Bench => "bench",
            TargetKind::CustomBuild => "build",
        }
    }

    fn human(self) -> &'static str {
        match self {
            TargetKind::Lib => "library",
            TargetKind::Bin => "binary",
            TargetKind::Example => "example",
            TargetKind::Test => "test",
            TargetKind::Bench => "benchmark",
            TargetKind::CustomBuild => "build script",
        }
    }
}

/// One thing a package can build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// What it is.
    pub kind: TargetKind,
    /// Its name as cargo shows it: hyphens are kept (see
    /// [`Target::crate_name`]). A build script is `build-script-<file stem>`.
    pub name: String,
    /// The absolute path of its root source file.
    pub path: PathBuf,
    /// The crate types to build: `["lib"]`, `["proc-macro"]`, `["bin"]`,
    /// `["cdylib", "rlib"]`, ...
    pub crate_types: Vec<String>,
    /// Whether it is a procedural macro (built for the host).
    pub proc_macro: bool,
    /// Whether `ship test` builds and runs its unit tests by default.
    pub test: bool,
    /// Whether its documentation tests are run (libraries only).
    pub doctest: bool,
    /// Whether `ship bench` builds and runs it by default.
    pub bench: bool,
    /// Whether it is documented by default.
    pub doc: bool,
    /// Whether tests use the built-in harness (`--test`) rather than the
    /// target's own `main`.
    pub harness: bool,
    /// The edition it is compiled with.
    pub edition: Edition,
    /// The features without which the target is skipped.
    pub required_features: Vec<String>,
}

impl Target {
    /// The name given to `--crate-name`: the target name with `-` replaced
    /// by `_`.
    pub fn crate_name(&self) -> String {
        self.name.replace('-', "_")
    }

    /// Whether other targets and packages can link to it as a Rust library:
    /// its crate types include `lib`, `rlib`, `dylib` or `proc-macro`.
    pub fn is_linkable(&self) -> bool {
        self.kind == TargetKind::Lib
            && self
                .crate_types
                .iter()
                .any(|t| matches!(t.as_str(), "lib" | "rlib" | "dylib" | "proc-macro"))
    }

    /// Whether documentation tests can run against it: [`Target::doctest`]
    /// and a crate type of `lib`, `rlib` or `proc-macro`.
    pub fn doctestable(&self) -> bool {
        self.doctest
            && self.kind == TargetKind::Lib
            && self
                .crate_types
                .iter()
                .any(|t| matches!(t.as_str(), "lib" | "rlib" | "proc-macro"))
    }
}

/// A target found on disk: its name and its path relative to the package.
type Inferred = (String, PathBuf);

/// The `.rs` files of the directory `rel` of the package, and its
/// subdirectories holding a `main.rs`, sorted by name.
fn infer_from_directory(dir: &Path, rel: &Path) -> Vec<Inferred> {
    let Ok(entries) = std::fs::read_dir(dir.join(rel)) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        if file_name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                out.push((stem.to_string(), rel.join(file_name)));
            }
        } else if path.is_dir() && path.join("main.rs").exists() {
            out.push((file_name.to_string(), rel.join(file_name).join("main.rs")));
        }
    }
    out.sort();
    out
}

fn infer_bins(dir: &Path, package_name: &str) -> Vec<Inferred> {
    let mut out = Vec::new();
    let main = Path::new("src").join("main.rs");
    if dir.join(&main).exists() {
        out.push((package_name.to_string(), main));
    }
    out.extend(infer_from_directory(dir, &Path::new("src").join("bin")));
    out
}

/// Where cargo used to look for a binary without a `path` (2015 edition).
fn legacy_bin_path(dir: &Path, name: &str, has_lib: bool) -> Option<PathBuf> {
    let src = Path::new("src");
    let mut candidates = Vec::new();
    if !has_lib {
        candidates.push(src.join(format!("{name}.rs")));
    }
    candidates.push(src.join("main.rs"));
    candidates.push(src.join("bin").join("main.rs"));
    candidates.into_iter().find(|rel| dir.join(rel).exists())
}

/// The package-level facts target collection needs.
pub(super) struct Context<'a> {
    pub dir: &'a Path,
    pub package_name: &'a str,
    pub edition: Edition,
}

/// Every target of a package. `root` is the manifest and `pkg` its
/// `[package]` table.
pub(super) fn collect(
    root: &Tbl<'_>,
    pkg: &Tbl<'_>,
    cx: &Context<'_>,
    diag: &mut Diag,
) -> Result<Vec<Target>, Error> {
    let mut out = Vec::new();
    let lib = library(root, pkg, cx, diag)?;
    let has_lib = lib.is_some();
    out.extend(lib);

    let dir = cx.dir;
    let kinds = [
        (
            TargetKind::Bin,
            "autobins",
            infer_bins(dir, cx.package_name),
        ),
        (
            TargetKind::Example,
            "autoexamples",
            infer_from_directory(dir, Path::new("examples")),
        ),
        (
            TargetKind::Test,
            "autotests",
            infer_from_directory(dir, Path::new("tests")),
        ),
        (
            TargetKind::Bench,
            "autobenches",
            infer_from_directory(dir, Path::new("benches")),
        ),
    ];
    for (kind, auto_key, inferred) in kinds {
        let auto = pkg.bool(auto_key)?;
        out.extend(section(root, kind, auto, &inferred, has_lib, cx, diag)?);
    }
    out.extend(build_script(pkg, cx, diag)?);
    shared_files(&out, diag);
    Ok(out)
}

/// Warns about the source files that are of several targets.
fn shared_files(targets: &[Target], diag: &mut Diag) {
    for (i, target) in targets.iter().enumerate() {
        let same = |t: &&Target| t.path == target.path;
        if targets[..i].iter().any(|t| same(&t)) || targets[i + 1..].iter().all(|t| !same(&t)) {
            continue;
        }
        let list: Vec<String> = targets
            .iter()
            .filter(same)
            .map(|t| format!("  * `{}` target `{}`", t.kind.listed(), t.name))
            .collect();
        diag.warn(
            Stage::Sources,
            format!(
                "file `{}` found to be present in multiple build targets:\n{}",
                target.path.display(),
                list.join("\n")
            ),
        );
    }
}

/// The crate types and the `proc-macro` flag of the table `tbl` of the
/// target `name`.
fn crate_types(
    tbl: &Tbl<'_>,
    kind: TargetKind,
    name: &str,
    cx: &Context<'_>,
    diag: &mut Diag,
) -> Result<(Option<Vec<String>>, Option<bool>), Error> {
    let place = format!("the `{name}` {} target", kind.human());
    for spellings in [("proc_macro", "proc-macro"), ("crate_type", "crate-type")] {
        diag.underscore(Stage::Targets, cx.edition, tbl, spellings, &place)?;
    }
    let types = match tbl.strings("crate-type")? {
        Some(types) => {
            tbl.ignore("crate_type");
            Some(types)
        }
        None => tbl.strings("crate_type")?,
    };
    let proc_macro = match tbl.bool("proc-macro")? {
        Some(value) => {
            tbl.ignore("proc_macro");
            Some(value)
        }
        None => tbl.bool("proc_macro")?,
    };
    Ok((types, proc_macro))
}

/// The keys every target table has, over the defaults of `target`.
fn common_keys(tbl: &Tbl<'_>, target: &mut Target, diag: &mut Diag) -> Result<(), Error> {
    if let Some(value) = tbl.bool("test")? {
        target.test = value;
    }
    if let Some(value) = tbl.bool("doctest")? {
        target.doctest = value;
    }
    if let Some(value) = tbl.bool("bench")? {
        target.bench = value;
    }
    if let Some(value) = tbl.bool("doc")? {
        target.doc = value;
    }
    if let Some(value) = tbl.bool("harness")? {
        target.harness = value;
    }
    if let Some(value) = tbl.str("edition")? {
        diag.warn(
            Stage::Sources,
            format!(
                "`edition` is set on {} `{}` which is deprecated",
                target.kind.human(),
                target.name
            ),
        );
        target.edition = Edition::parse(value).ok_or_else(|| {
            tbl.err(
                "edition",
                format!("unknown edition `{value}`, expected one of 2015, 2018, 2021, 2024"),
            )
        })?;
    }
    if let Some(features) = tbl.strings("required-features")? {
        target.required_features = features;
    }
    tbl.ignore("doc-scrape-examples");
    Ok(())
}

fn library(
    root: &Tbl<'_>,
    pkg: &Tbl<'_>,
    cx: &Context<'_>,
    diag: &mut Diag,
) -> Result<Option<Target>, Error> {
    let declared = root.table("lib")?;
    let autolib = pkg.bool("autolib")?.unwrap_or(true);
    let default_path = Path::new("src").join("lib.rs");
    let found = autolib && cx.dir.join(&default_path).exists();
    let Some(tbl) = declared else {
        if !found {
            return Ok(None);
        }
        return Ok(Some(Target {
            kind: TargetKind::Lib,
            name: cx.package_name.replace('-', "_"),
            path: cx.dir.join(default_path),
            crate_types: vec!["lib".to_string()],
            proc_macro: false,
            test: true,
            doctest: true,
            bench: true,
            doc: true,
            harness: true,
            edition: cx.edition,
            required_features: Vec::new(),
        }));
    };

    let name = match tbl.str("name")? {
        Some(name) => {
            if name.is_empty() {
                return Err(tbl.err("name", "library target names cannot be empty"));
            }
            if name.contains('-') {
                return Err(tbl.err(
                    "name",
                    format!("library target names cannot contain hyphens: {name}"),
                ));
            }
            name.to_string()
        }
        None => cx.package_name.replace('-', "_"),
    };
    let path = match tbl.str("path")? {
        Some(path) => PathBuf::from(path),
        None if cx.dir.join(&default_path).exists() => default_path,
        None => {
            let legacy = Path::new("src").join(format!("{name}.rs"));
            if cx.edition == Edition::E2015 && cx.dir.join(&legacy).exists() {
                diag.warn(
                    Stage::Targets,
                    format!(
                        "path `{}` was erroneously implicitly accepted for library `{name}`,\n\
                     please rename the file to `src/lib.rs` or set lib.path in Cargo.toml",
                        legacy.display()
                    ),
                );
                legacy
            } else {
                return Err(tbl.err_here(format!(
                    "can't find library `{name}`, rename file to `src/lib.rs` or specify lib.path"
                )));
            }
        }
    };
    let (types, proc_macro) = crate_types(&tbl, TargetKind::Lib, &name, cx, diag)?;
    let (crate_types, proc_macro) = match (types, proc_macro) {
        (Some(types), _)
            if types.iter().any(|t| t == "dylib") && types.iter().any(|t| t == "cdylib") =>
        {
            return Err(tbl.err(
                "crate-type",
                format!("library `{name}` cannot set the crate type of both `dylib` and `cdylib`"),
            ));
        }
        (Some(types), _) if types.iter().any(|t| t == "proc-macro") => {
            diag.warn(
                Stage::Sources,
                format!(
                    "library `{name}` should only specify `proc-macro = true` instead of setting \
                 `crate-type`"
                ),
            );
            if types.len() > 1 {
                return Err(tbl.err(
                    "crate-type",
                    "cannot mix `proc-macro` crate type with others",
                ));
            }
            (types, true)
        }
        (Some(types), Some(true)) => {
            // The crate types win, as in cargo.
            diag.warn(
                Stage::Sources,
                format!(
                    "library `{name}` has conflicting `proc-macro = true` and `crate-type` \
                 settings\nnote: this was previously accepted but will become a hard error in the \
                 future; see <https://github.com/rust-lang/cargo/issues/17579>\nhelp: remove \
                 `proc-macro` if this library is not intended to be a proc macro"
                ),
            );
            (types, false)
        }
        (Some(types), _) => (types, false),
        (None, Some(true)) => (vec!["proc-macro".to_string()], true),
        (None, _) => (vec!["lib".to_string()], false),
    };
    let mut target = Target {
        kind: TargetKind::Lib,
        name,
        path: normalize(&cx.dir.join(path)),
        crate_types,
        proc_macro,
        test: true,
        doctest: true,
        bench: true,
        doc: true,
        harness: true,
        edition: cx.edition,
        required_features: Vec::new(),
    };
    common_keys(&tbl, &mut target, diag)?;
    tbl.finish(Stage::Keys, diag);
    Ok(Some(target))
}

/// A target of an array section before its path is known.
struct Declared<'t, 'a> {
    tbl: Option<&'t Tbl<'a>>,
    name: String,
    path: Option<PathBuf>,
}

/// The targets of one of `[[bin]]`, `[[example]]`, `[[test]]`, `[[bench]]`:
/// the declared ones, and the discovered ones (`inferred`) that cargo adds.
fn section(
    root: &Tbl<'_>,
    kind: TargetKind,
    autodiscover: Option<bool>,
    inferred: &[Inferred],
    has_lib: bool,
    cx: &Context<'_>,
    diag: &mut Diag,
) -> Result<Vec<Target>, Error> {
    let key = kind.section();
    let human = kind.human();
    let auto_key = match kind {
        TargetKind::Bin => "autobins",
        TargetKind::Example => "autoexamples",
        TargetKind::Test => "autotests",
        _ => "autobenches",
    };
    let tables = root.tables(key)?;
    let mut targets: Vec<Declared<'_, '_>> = Vec::new();
    match &tables {
        None => {
            if autodiscover != Some(false) {
                targets.extend(inferred.iter().map(|(name, path)| Declared {
                    tbl: None,
                    name: name.clone(),
                    path: Some(path.clone()),
                }));
            }
        }
        Some(tables) => {
            for tbl in tables {
                let Some(name) = tbl.str("name")? else {
                    return Err(tbl.err("name", format!("{human} target {key}.name is required")));
                };
                if name.is_empty() {
                    return Err(tbl.err("name", format!("{human} target names cannot be empty")));
                }
                targets.push(Declared {
                    tbl: Some(tbl),
                    name: name.to_string(),
                    path: tbl.str("path")?.map(PathBuf::from),
                });
            }
            // A discovered target is added unless a declared one has its
            // name or its file.
            let same_file = |a: &Path, b: &Path| normalize(&cx.dir.join(a)) == cx.dir.join(b);
            let remaining: Vec<&Inferred> = inferred
                .iter()
                .filter(|(name, path)| {
                    !targets.iter().any(|t| {
                        t.name == *name || t.path.as_deref().is_some_and(|p| same_file(p, path))
                    })
                })
                .collect();
            let autodiscover =
                match autodiscover {
                    Some(value) => value,
                    // The 2015 edition turns discovery off for a kind as soon as
                    // one target of that kind is declared.
                    None if cx.edition == Edition::E2015 => {
                        if !remaining.is_empty() {
                            let files: Vec<String> = remaining
                                .iter()
                                .map(|(_, path)| format!("* {}", path.display()))
                                .collect();
                            diag.warn(Stage::Targets, format!(
                            "An explicit [[{key}]] section is specified in Cargo.toml which \
                             currently\ndisables Cargo from automatically inferring other \
                             {human} targets.\nThis inference behavior will change in the Rust \
                             2018 edition and the following\nfiles will be included as a {human} \
                             target:\n\n{}\n\nThis is likely to break cargo build or cargo \
                             test as these files may not be\nready to be compiled as a {human} \
                             target today. You can future-proof yourself\nand disable this \
                             warning by adding `{auto_key} = false` to your [package]\nsection. \
                             You may also move the files to a location where Cargo would \
                             not\nautomatically infer them to be a target, such as in \
                             subfolders.\n\nFor more information on this warning you can \
                             consult\nhttps://github.com/rust-lang/cargo/issues/5330",
                            files.join("\n")
                        ));
                        }
                        false
                    }
                    None => true,
                };
            if autodiscover {
                targets.extend(remaining.into_iter().map(|(name, path)| Declared {
                    tbl: None,
                    name: name.clone(),
                    path: Some(path.clone()),
                }));
            }
        }
    }

    let mut out: Vec<Target> = Vec::new();
    for declared in targets {
        let name = declared.name;
        let err = |message: String| match declared.tbl {
            Some(tbl) => tbl.err_here(message),
            None => Error::new(&diag.file, Some(key.to_string()), message),
        };
        if out.iter().any(|t| t.name == name) {
            return Err(err(format!(
                "found duplicate {human} name {name}, but all {human} targets must have a unique \
                 name"
            )));
        }
        let path = match declared.path {
            Some(path) => path,
            None => {
                let mut matching = inferred.iter().filter(|(n, _)| *n == name);
                let legacy = || {
                    (kind == TargetKind::Bin && cx.edition == Edition::E2015)
                        .then(|| legacy_bin_path(cx.dir, &name, has_lib))
                        .flatten()
                };
                match (matching.next(), matching.next()) {
                    (Some((_, path)), None) => path.clone(),
                    (None, _) => match legacy() {
                        Some(path) => path,
                        None => {
                            let base = match kind {
                                TargetKind::Bin => "src/bin",
                                TargetKind::Example => "examples",
                                TargetKind::Test => "tests",
                                _ => "benches",
                            };
                            return Err(err(format!(
                                "can't find `{name}` {key} at `{base}/{name}.rs` or \
                                 `{base}/{name}/main.rs`. Please specify {key}.path if you want \
                                 to use a non-default path."
                            )));
                        }
                    },
                    (Some((_, first)), Some((_, second))) => match legacy() {
                        Some(path) => path,
                        None => {
                            return Err(err(format!(
                                "cannot infer path for `{name}` {key}\nCargo doesn't know which \
                                 to use because multiple target files found at `{}` and `{}`.",
                                first.display(),
                                second.display()
                            )));
                        }
                    },
                }
            }
        };
        let mut target = Target {
            kind,
            name,
            path: normalize(&cx.dir.join(path)),
            crate_types: vec!["bin".to_string()],
            proc_macro: false,
            test: matches!(kind, TargetKind::Bin | TargetKind::Test),
            doctest: false,
            bench: matches!(kind, TargetKind::Bin | TargetKind::Bench),
            doc: kind == TargetKind::Bin,
            harness: true,
            edition: cx.edition,
            required_features: Vec::new(),
        };
        if let Some(tbl) = declared.tbl {
            common_keys(tbl, &mut target, diag)?;
            let (types, proc_macro) = crate_types(tbl, kind, &target.name, cx, diag)?;
            if kind == TargetKind::Example {
                if let Some(types) = types {
                    target.crate_types = types;
                }
            } else if let Some(types) = types
                && kind == TargetKind::Bin
            {
                return Err(tbl.err(
                    "crate-type",
                    format!(
                        "the target `{}` is a {human} and can't have any crate-types set \
                         (currently \"{}\")",
                        target.name,
                        types.join(", ")
                    ),
                ));
            }
            if proc_macro == Some(true) && kind == TargetKind::Bin {
                return Err(tbl.err(
                    "proc-macro",
                    format!(
                        "the target `{}` is a {human} and can't have `proc-macro` set `true`",
                        target.name
                    ),
                ));
            }
            tbl.finish(Stage::Keys, diag);
        }
        out.push(target);
    }
    Ok(out)
}

/// The build script: `package.build`, or `build.rs` when the file exists.
fn build_script(pkg: &Tbl<'_>, cx: &Context<'_>, diag: &mut Diag) -> Result<Option<Target>, Error> {
    let rel = match pkg.get("build") {
        None => {
            if !cx.dir.join("build.rs").is_file() {
                return Ok(None);
            }
            PathBuf::from("build.rs")
        }
        Some(Value::Boolean(false)) => return Ok(None),
        Some(Value::Boolean(true)) => PathBuf::from("build.rs"),
        Some(Value::String(path)) => PathBuf::from(path),
        Some(Value::Array(items)) => {
            diag.unsupported(pkg.key("build"), "multiple build scripts");
            match items.first() {
                Some(Value::String(path)) => PathBuf::from(path),
                _ => return Ok(None),
            }
        }
        Some(_) => {
            return Err(pkg.err("build", "expected a path or a boolean"));
        }
    };
    let stem = rel
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("build")
        .to_string();
    Ok(Some(Target {
        kind: TargetKind::CustomBuild,
        name: format!("build-script-{stem}"),
        path: normalize(&cx.dir.join(rel)),
        crate_types: vec!["bin".to_string()],
        proc_macro: false,
        test: false,
        doctest: false,
        bench: false,
        doc: false,
        harness: true,
        edition: cx.edition,
        required_features: Vec::new(),
    }))
}
