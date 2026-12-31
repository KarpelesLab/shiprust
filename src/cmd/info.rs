//! `ship info`: what a package is, from its manifest.
//!
//! ```text
//! ship info <name>[@<version>] [--registry <name> | --index <url>]
//! ```
//!
//! The package is looked for as cargo 1.101 looks for it:
//!
//! 1. a member of the workspace of the current directory, of that name
//!    (and version): its own manifest is shown, `(from ./<directory>)`;
//! 2. a package of the workspace's `Cargo.lock` that comes from the
//!    registry: the locked version, and a note about `ship tree --invert`
//!    (the index is still asked, silently, for the newest version);
//!    without `--registry` or `--index`, also one that comes from a
//!    directory or a git repository, `(from <repository>#<commit>)`;
//! 3. the registry: the newest version that is not yanked and whose
//!    `rust-version` the compiler in use satisfies (the newest of all when
//!    none does); with a version, the newest that matches it. The crate is
//!    downloaded into the cache, since the index does not hold what is
//!    shown.
//!
//! What is printed, on standard output, is cargo's:
//!
//! ```text
//! featy #one #two
//! a crate with features
//! version: 0.1.0 (latest 0.2.0 from registry `loop`)
//! license: MIT OR Apache-2.0
//! rust-version: 1.70
//! documentation: https://example.invalid/docs
//! homepage: https://example.invalid/home
//! repository: https://example.invalid/repo
//! crates.io: https://crates.io/crates/featy/0.1.0     (crates.io only)
//! features:
//!  +default = [std, extra]
//!   alloc   = []
//!   lonely  = []
//! ```
//!
//! The `+` marks `default` alone, whatever a workspace that depends on the
//! package asks of it: cargo 1.101 shows the same features of a dependency
//! declared with `default-features = false` or `features = [...]` as of any
//! other package. The features `default` turns on come next, then the
//! others (dimmed in colour). Past 30 features the list is cut down to
//! counts, unless `-v` is given.
//!
//! `-v` adds the `dependencies:` and `build-dependencies:`, each as
//! `name@requirement`: first those always there, marked `+`, then the
//! optional ones that `default` turns on, then the other optional ones
//! (dimmed), each group by name.
//!
//! # What differs from cargo
//!
//! - cargo writes a `Cargo.lock` when the workspace has none; `ship info`
//!   does not, and so finds a dependency of the workspace that is in no
//!   registry only when there is one.

use super::publish::index_options;
use super::{Failure, Outcome, Session};
use crate::cli::InfoArgs;
use crate::lock::Lockfile;
use crate::manifest::{DepKind, FeatureValue, Package, Workspace};
use crate::registry::auth::{self, Target};
use crate::registry::{self, CrateRef, Lookup, Registry};
use crate::resolve::RustVersion;
use crate::rustc::color::ColorChoice;
use crate::semver::{Version, VersionReq};
use std::collections::BTreeSet;
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;

/// Past this many features, counts are shown instead of the features.
const MAX_FEATURES: usize = 30;

/// What `name@version` asks for.
struct Wanted {
    /// The name.
    name: String,
    /// The version as given, and what it matches.
    version: Option<(String, VersionReq)>,
}

impl Wanted {
    /// Reads `name` or `name@version`; a version of one or two numbers
    /// stands for every version that starts so.
    fn parse(spec: &str) -> Result<Wanted, Failure> {
        let (name, version) = match spec.split_once('@') {
            Some((name, version)) => (name, Some(version)),
            None => (spec, None),
        };
        if name.is_empty() || name.contains(['/', ':', '\\']) {
            return Err(Failure::new(format!(
                "invalid package ID specification: `{spec}`\n\n\
                 `ship info` takes `name` or `name@version`"
            )));
        }
        let version = match version {
            None => None,
            Some(text) => {
                let req = match Version::parse(text) {
                    Ok(version) => VersionReq::exact(&version),
                    Err(_) => VersionReq::parse(&format!("={text}")).map_err(|e| {
                        Failure::new(format!(
                            "invalid package ID specification: `{spec}`\n\nCaused by:\n  {e}"
                        ))
                    })?,
                };
                Some((text.to_string(), req))
            }
        };
        Ok(Wanted {
            name: name.to_string(),
            version,
        })
    }

    /// Whether `version` is one that is asked for.
    fn matches(&self, version: &Version) -> bool {
        self.version
            .as_ref()
            .is_none_or(|(_, req)| req.matches(version))
    }

    /// The specification as cargo's messages show it.
    fn shown(&self) -> String {
        match &self.version {
            Some((text, _)) => format!("{}@{text}", self.name),
            None => self.name.clone(),
        }
    }
}

/// What is shown of a package, beyond its manifest.
struct View<'a> {
    /// The manifest.
    package: &'a Package,
    /// Its `keywords`.
    keywords: Vec<String>,
    /// What follows the version, without the brackets: `from ./`, or
    /// ``from registry `loop` ``; nothing for crates.io.
    from: Option<String>,
    /// The newest version of the registry, when it is another one.
    latest: Option<String>,
    /// Whether the package is of crates.io, which has a page for it.
    crates_io: bool,
    /// `-v`: every feature, however many.
    verbose: bool,
    /// Whether to colour.
    color: bool,
}

/// `ship info`.
pub fn info(session: &mut Session, args: &InfoArgs) -> Outcome {
    let wanted = Wanted::parse(&args.spec)?;
    let verbose = session.global.verbose > 0;
    let color = match session.global.color {
        Some(ColorChoice::Always) => true,
        Some(ColorChoice::Never) => false,
        _ => session.shell.color() && std::io::stdout().is_terminal(),
    };
    // Outside a workspace there is only the registry.
    let ws = Workspace::load(&session.ctx.cwd, None).ok();
    let local = ws.as_ref().and_then(|ws| {
        ws.members.iter().find(|member| {
            member.name == wanted.name
                && Version::parse(&member.version).is_ok_and(|version| wanted.matches(&version))
        })
    });
    if let Some(package) = local {
        let view = View {
            package,
            keywords: keywords(&package.manifest_path, ws.as_ref()),
            from: Some(format!("from {}", relative(&session.ctx.cwd, &package.dir))),
            latest: None,
            crates_io: false,
            verbose,
            color,
        };
        return print(&view);
    }

    // What the lock file of the workspace holds wins.
    let lock = ws.as_ref().and_then(|ws| {
        let text = std::fs::read_to_string(ws.root_dir.join("Cargo.lock")).ok()?;
        Lockfile::parse(&text).ok()
    });
    if let Some(lock) = &lock
        && args.registry.registry.is_none()
        && args.registry.index.is_none()
        && let Some(done) = unregistered(session, &wanted, lock, verbose, color)?
    {
        return Ok(done);
    }

    let mut options = registry::Options::from_config(&session.ctx.cfg).map_err(Failure::new)?;
    options.offline |= session.global.is_offline();
    let offline = options.offline;
    let target = auth::target(
        &session.ctx.cfg,
        &options,
        args.registry.registry.as_deref(),
        args.registry.index.as_deref(),
    )?;
    let from = (!target.is_crates_io()).then(|| {
        let named = target.index.strip_prefix("sparse+");
        let name = named.and_then(|url| options.registry_name(url));
        format!(
            "from registry `{}`",
            name.unwrap_or_else(|| target.display_name())
        )
    });
    let registry = if target.is_crates_io() {
        Registry::with_options(options)
    } else {
        Registry::with_options(index_options(&options, &target)?)
    };

    let locked = lock.and_then(|lock| {
        let source = target.source();
        lock.packages
            .into_iter()
            .filter(|package| {
                package.name == wanted.name
                    && package.source.as_ref() == Some(&source)
                    && package.checksum.is_some()
                    && wanted.matches(&package.version)
            })
            .max_by(|a, b| a.version.cmp(&b.version))
    });
    let (krate, latest) = match &locked {
        Some(package) => {
            // Asked without a word, as cargo does; no answer, no `latest`.
            let lookup = registry.query_many(&[wanted.name.as_str()], &mut |_| {});
            let latest = match lookup.first() {
                Some(Ok(Lookup::Found(file))) => latest_of(&file.entries),
                _ => None,
            };
            (
                CrateRef {
                    name: package.name.clone(),
                    version: package.version.to_string(),
                    checksum: package.checksum.clone().unwrap_or_default(),
                },
                latest
                    .filter(|latest| *latest != package.version)
                    .map(|latest| latest.to_string()),
            )
        }
        None => {
            if !offline {
                let index = match target.is_crates_io() {
                    true => registry.options().index_shown(),
                    false => target.index_shown(),
                };
                session.shell.status("Updating", index);
            }
            let toolchain = super::update::rustc_version(session);
            pick(&registry, &target, &wanted, toolchain.as_ref())?
        }
    };

    let cached = registry.source_dir(&krate);
    if cached.is_none() && !registry.has_crate_file(&krate) {
        session.shell.status("Downloading", "crates ...");
    }
    let dir = match registry
        .download_many(std::slice::from_ref(&krate), &mut |_| {})
        .pop()
    {
        Some(Ok(dir)) => dir,
        Some(Err(e)) => return Err(Failure::new(e)),
        None => return Err(missing(&wanted, &target)),
    };
    if cached.is_none() {
        let registry_shown = match &from {
            Some(from) => format!(" ({})", from.trim_start_matches("from ")),
            None => String::new(),
        };
        session.shell.status(
            "Downloaded",
            format_args!("{} v{}{registry_shown}", krate.name, krate.version),
        );
    }
    let manifest_path = dir.join("Cargo.toml");
    let package = Package::load(&manifest_path).map_err(Failure::new)?;
    let view = View {
        package: &package,
        keywords: keywords(&manifest_path, None),
        from,
        latest,
        crates_io: target.is_crates_io(),
        verbose,
        color,
    };
    let done = print(&view);
    if locked.is_some() {
        note_tree(session, &krate.name, &krate.version);
    }
    done
}

/// How to see what depends on a package of the lock file.
fn note_tree(session: &mut Session, name: &str, version: &str) {
    session.shell.note(format_args!(
        "to see how you depend on {name}, run `ship tree --invert {name}@{version}`"
    ));
}

/// Shows the package of the lock file that is asked for when it comes from
/// a directory or a git repository; `None` when there is none.
fn unregistered(
    session: &mut Session,
    wanted: &Wanted,
    lock: &Lockfile,
    verbose: bool,
    color: bool,
) -> Result<Option<ExitCode>, Failure> {
    let elsewhere = lock.packages.iter().any(|package| {
        package.name == wanted.name
            && wanted.matches(&package.version)
            && package.source.as_ref().is_none_or(|s| s.is_git())
    });
    if !elsewhere {
        return Ok(None);
    }
    let graph = super::deps::load(session, None, false, false)?;
    let found = graph.resolved.packages().iter().filter(|package| {
        package.id.name == wanted.name
            && wanted.matches(&package.id.version)
            && package.id.source.as_ref().is_none_or(|s| s.is_git())
    });
    let Some(id) = found
        .max_by(|a, b| a.id.version.cmp(&b.id.version))
        .map(|package| package.id.clone())
    else {
        return Ok(None);
    };
    let packages = super::deps::load_packages(session, &graph, std::slice::from_ref(&id))?;
    let Some(package) = packages.get(&id) else {
        return Ok(None);
    };
    let from = match id.source {
        None => relative(&session.ctx.cwd, &package.dir),
        Some(_) => {
            let options = graph.registry.options();
            super::tree::source_shown(&graph.resolved, &id, options).unwrap_or_default()
        }
    };
    let done = print(&View {
        package,
        keywords: keywords(&package.manifest_path, None),
        from: Some(format!("from {from}")),
        latest: None,
        crates_io: false,
        verbose,
        color,
    })?;
    note_tree(session, &id.name, &id.version.to_string());
    Ok(Some(done))
}

/// The error for a package the registry does not have.
fn missing(wanted: &Wanted, target: &Target) -> Failure {
    Failure::new(format!(
        "could not find `{}` in registry `{}`",
        wanted.shown(),
        target.index
    ))
}

/// The version of the registry to show, and the newest one when it is
/// another.
fn pick(
    registry: &Registry,
    target: &Target,
    wanted: &Wanted,
    toolchain: Option<&RustVersion>,
) -> Result<(CrateRef, Option<String>), Failure> {
    let file = match registry
        .query_many(&[wanted.name.as_str()], &mut |_| {})
        .pop()
    {
        Some(Ok(Lookup::Found(file))) => file,
        Some(Ok(Lookup::NotFound)) | None => return Err(missing(wanted, target)),
        Some(Err(e)) => return Err(Failure::new(e)),
    };
    let versions: Vec<(Version, &registry::IndexEntry)> = file
        .entries
        .iter()
        .filter(|entry| !entry.yanked)
        .filter_map(|entry| Some((Version::parse(&entry.vers).ok()?, entry)))
        .collect();
    let newest = |fits: &dyn Fn(&registry::IndexEntry) -> bool| {
        versions
            .iter()
            .filter(|(version, entry)| wanted.matches(version) && fits(entry))
            .max_by(|a, b| a.0.cmp(&b.0))
    };
    // One the compiler in use can build, when no version is asked for.
    let buildable = |entry: &registry::IndexEntry| match (&entry.rust_version, toolchain) {
        (Some(needs), Some(has)) => RustVersion::parse(needs).is_none_or(|needs| needs <= *has),
        _ => true,
    };
    let chosen = match &wanted.version {
        None => newest(&buildable).or_else(|| newest(&|_| true)),
        Some(_) => newest(&|_| true),
    };
    let (version, entry) = chosen.ok_or_else(|| missing(wanted, target))?;
    let latest = latest_of(&file.entries);
    Ok((
        CrateRef {
            name: entry.name.clone(),
            version: entry.vers.clone(),
            checksum: entry.cksum.clone(),
        },
        latest
            .filter(|latest| latest != version)
            .map(|latest| latest.to_string()),
    ))
}

/// The newest version of the index that is not yanked.
fn latest_of(entries: &[registry::IndexEntry]) -> Option<Version> {
    let versions = entries.iter().filter(|entry| !entry.yanked);
    versions
        .filter_map(|entry| Version::parse(&entry.vers).ok())
        .max()
}

/// The `keywords` of the manifest at `path`; those of the workspace when
/// it says to take them from there.
fn keywords(path: &Path, ws: Option<&Workspace>) -> Vec<String> {
    let read =
        |path: &Path| -> Option<toml::Table> { std::fs::read_to_string(path).ok()?.parse().ok() };
    let list = |value: &toml::Value| -> Vec<String> {
        let items = value.as_array().map(Vec::as_slice).unwrap_or_default();
        items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_string))
            .collect()
    };
    let Some(manifest) = read(path) else {
        return Vec::new();
    };
    match manifest.get("package").and_then(|p| p.get("keywords")) {
        Some(value @ toml::Value::Array(_)) => list(value),
        Some(toml::Value::Table(_)) => ws
            .and_then(|ws| read(&ws.root_manifest))
            .and_then(|root| {
                let package = root.get("workspace")?.get("package")?;
                package.get("keywords").map(list)
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// `dir` as seen from `cwd`, as cargo shows a local package: `./`,
/// `./member`, `./..`.
fn relative(cwd: &Path, dir: &Path) -> String {
    let (cwd, dir) = (
        std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf()),
        std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()),
    );
    let (mut from, mut to) = (cwd.components().peekable(), dir.components().peekable());
    while let (Some(a), Some(b)) = (from.peek(), to.peek()) {
        if a != b {
            break;
        }
        from.next();
        to.next();
    }
    let mut parts: Vec<String> = from.map(|_| "..".to_string()).collect();
    parts.extend(to.map(|part| part.as_os_str().to_string_lossy().into_owned()));
    format!("./{}", parts.join("/"))
}

/// The features `default` turns on, itself included.
fn activated(package: &Package) -> BTreeSet<&str> {
    let mut on = BTreeSet::new();
    let mut todo = vec!["default"];
    while let Some(name) = todo.pop() {
        let Some((name, values)) = package.features.get_key_value(name) else {
            continue;
        };
        if !on.insert(name.as_str()) {
            continue;
        }
        for value in values {
            if let FeatureValue::Feature(next) = value {
                todo.push(next.as_str());
            }
        }
    }
    on
}

/// The dependencies of one kind as `-v` lists them, under `title`.
fn dependencies(package: &Package, title: &str, kind: DepKind, color: bool) -> String {
    let [header, dim, reset] = match color {
        true => ["\x1b[1m\x1b[92m", "\x1b[2m", "\x1b[0m"],
        false => [""; 3],
    };
    // What `default` turns on. As in cargo, `dep/feature` does not count
    // here and `dep?/feature` does.
    let on: BTreeSet<&str> = activated(package)
        .into_iter()
        .flat_map(|feature| &package.features[feature])
        .filter_map(|value| match value {
            FeatureValue::Dep { dep_name }
            | FeatureValue::DepFeature {
                dep_name,
                weak: true,
                ..
            } => Some(dep_name.as_str()),
            _ => None,
        })
        .collect();
    let mut listed: Vec<(u8, &str, String)> = package
        .dependencies
        .iter()
        .filter(|dep| dep.kind == kind)
        .map(|dep| {
            let rank = match (dep.optional, on.contains(dep.name.as_str())) {
                (false, _) => 0,
                (true, true) => 1,
                (true, false) => 2,
            };
            let req = dep.version_req.as_deref().unwrap_or("*");
            // As the requirement is written, but for its spaces.
            let req: Vec<&str> = req.split(',').map(str::trim).collect();
            (
                rank,
                dep.package.as_str(),
                format!("{}@{}", dep.package, req.join(", ")),
            )
        })
        .collect();
    if listed.is_empty() {
        return String::new();
    }
    listed.sort_by_key(|(rank, name, _)| (*rank, *name));
    let mut out = format!("{header}{title}:{reset}\n");
    for (rank, _, shown) in listed {
        out.push_str(&match rank {
            0 => format!(" {header}+{reset}{shown}\n"),
            1 => format!("  {shown}\n"),
            _ => format!("  {dim}{shown}{reset}\n"),
        });
    }
    out
}

/// What `ship info` prints of a package.
fn render(view: &View<'_>) -> String {
    let [header, anno, warn, error, reset] = if view.color {
        [
            "\x1b[1m\x1b[92m",
            "\x1b[1m\x1b[94m",
            "\x1b[1m\x1b[33m",
            "\x1b[1m\x1b[91m",
            "\x1b[0m",
        ]
    } else {
        [""; 5]
    };
    let package = view.package;
    let mut out = format!("{header}{}{reset}", package.name);
    if !view.keywords.is_empty() {
        let tags: Vec<String> = view.keywords.iter().map(|k| format!("#{k}")).collect();
        out.push_str(&format!(" {anno}{}{reset}", tags.join(" ")));
    }
    out.push('\n');
    if let Some(description) = &package.description {
        out.push_str(description.trim_end());
        out.push('\n');
    }
    out.push_str(&format!("{header}version:{reset} {}", package.version));
    match (&view.latest, &view.from) {
        (Some(latest), Some(from)) => out.push_str(&format!(
            " {warn}(latest {latest} {reset}{anno}{from}{reset}{warn}){reset}"
        )),
        (Some(latest), None) => out.push_str(&format!(" {warn}(latest {latest}){reset}")),
        (None, Some(from)) => out.push_str(&format!(" {anno}({from}){reset}")),
        (None, None) => {}
    }
    out.push('\n');
    // A missing license is an error to cargo's eye, a missing
    // `rust-version` a warning.
    let mut field = |name: &str, value: Option<&str>, missing: Option<&str>| match value {
        Some(value) => out.push_str(&format!("{header}{name}:{reset} {value}\n")),
        None => {
            if let Some(style) = missing {
                out.push_str(&format!("{header}{name}:{reset} {style}unknown{reset}\n"));
            }
        }
    };
    field("license", package.license.as_deref(), Some(error));
    field("rust-version", package.rust_version.as_deref(), Some(warn));
    field("documentation", package.documentation.as_deref(), None);
    field("homepage", package.homepage.as_deref(), None);
    field("repository", package.repository.as_deref(), None);
    if view.crates_io {
        let page = format!(
            "https://crates.io/crates/{}/{}",
            package.name, package.version
        );
        field("crates.io", Some(&page), None);
    }
    if !package.features.is_empty() {
        out.push_str(&features(view));
    }
    if view.verbose {
        for (title, kind) in [
            ("dependencies", DepKind::Normal),
            ("build-dependencies", DepKind::Build),
        ] {
            out.push_str(&dependencies(package, title, kind, view.color));
        }
    }
    out
}

/// The `features:` of a package.
fn features(view: &View<'_>) -> String {
    let [header, dim, italic, reset] = match view.color {
        true => ["\x1b[1m\x1b[92m", "\x1b[2m", "\x1b[3m", "\x1b[0m"],
        false => [""; 4],
    };
    let package = view.package;
    let mut out = format!("{header}features:{reset}\n");
    let on = activated(package);
    let width = package.features.keys().map(String::len).max().unwrap_or(0);
    let values = |values: &[FeatureValue], dimmed: bool| -> String {
        let shown: Vec<String> = values
            .iter()
            .map(|value| match dimmed {
                true => format!("{dim}{value}{reset}"),
                false => value.to_string(),
            })
            .collect();
        shown.join(", ")
    };
    // `default` first, then what it turns on, then the rest.
    let enabled: Vec<&String> = package
        .features
        .keys()
        .filter(|name| on.contains(name.as_str()))
        .collect();
    let disabled = package.features.len() - enabled.len();
    if enabled.len() > MAX_FEATURES && !view.verbose {
        out.push_str(&format!(
            "  {italic}{} activated features{reset}\n",
            enabled.len()
        ));
    } else {
        let default = enabled.iter().filter(|name| name.as_str() == "default");
        let others = enabled.iter().filter(|name| name.as_str() != "default");
        for name in default.chain(others) {
            let mark = match name.as_str() {
                "default" => format!(" {header}+{reset}"),
                _ => "  ".to_string(),
            };
            out.push_str(&format!(
                "{mark}{name:<width$} = [{}]\n",
                values(&package.features[*name], false)
            ));
        }
    }
    if package.features.len() > MAX_FEATURES && !view.verbose {
        if disabled > 0 {
            out.push_str(&format!(
                "  {italic}{disabled} deactivated features{reset}\n"
            ));
        }
    } else {
        for (name, list) in &package.features {
            if !on.contains(name.as_str()) {
                out.push_str(&format!(
                    "  {dim}{name:<width$}{reset} = [{}]\n",
                    values(list, true)
                ));
            }
        }
    }
    out
}

/// Prints the package on standard output.
fn print(view: &View<'_>) -> Outcome {
    // A closed pipe is not a failure.
    let _ = std::io::stdout().write_all(render(view).as_bytes());
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specs() {
        let version = |text: &str| Version::parse(text).unwrap();
        let name = Wanted::parse("dep").unwrap();
        assert!(name.matches(&version("3.0.0-rc.1")));
        assert_eq!(name.shown(), "dep");
        let partial = Wanted::parse("dep@0.2").unwrap();
        assert!(partial.matches(&version("0.2.7")) && !partial.matches(&version("0.3.0")));
        let minor = Wanted::parse("dep@1.1").unwrap();
        assert!(minor.matches(&version("1.1.4")) && !minor.matches(&version("1.2.0")));
        let exact = Wanted::parse("dep@0.2.0").unwrap();
        assert!(exact.matches(&version("0.2.0")) && !exact.matches(&version("0.2.1")));
        assert_eq!(exact.shown(), "dep@0.2.0");
        assert!(Wanted::parse("dep@x").is_err());
        assert!(Wanted::parse("https://example.invalid/dep").is_err());
    }
}
