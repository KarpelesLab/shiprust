//! Tests of the resolver. All offline: registries are synthetic, fed to
//! the resolver as index lines (or, for one test, served on the loopback
//! interface). The tests that talk to crates.io are `#[ignore]`d.

use super::*;
use crate::lock::SourceId;
use crate::registry;
use std::cell::RefCell;
use std::fs;
use std::rc::Rc;
use std::time::Instant;

mod features;
mod git;
mod locks;
mod patch;
mod random;
mod real;
mod server;
mod versions;

// ─── A scratch directory ────────────────────────────────────────────────

struct Temp(PathBuf);

impl Temp {
    fn new(tag: &str) -> Temp {
        let dir =
            std::env::temp_dir().join(format!("shiprust-resolve-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Temp(dir.canonicalize().unwrap())
    }

    fn file(&self, path: &str, text: &str) {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// A package in `dir`: its manifest and an empty library.
    fn package(&self, dir: &str, manifest: &str) {
        self.file(&format!("{dir}/Cargo.toml"), manifest);
        self.file(&format!("{dir}/src/lib.rs"), "");
    }

    fn dir(&self, path: &str) -> PathBuf {
        self.0.join(path)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A manifest: the `[package]` table, then `rest`.
fn manifest(name: &str, version: &str, rest: &str) -> String {
    format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2021\"\n{rest}")
}

// ─── A synthetic registry ───────────────────────────────────────────────

/// A dependency of a published version, as its index line has it.
#[derive(Clone)]
struct Spec {
    name: String,
    req: String,
    features: Vec<String>,
    optional: bool,
    default_features: bool,
    target: Option<String>,
    kind: &'static str,
    package: Option<String>,
}

fn dep(name: &str, req: &str) -> Spec {
    Spec {
        name: name.to_string(),
        req: req.to_string(),
        features: Vec::new(),
        optional: false,
        default_features: true,
        target: None,
        kind: "normal",
        package: None,
    }
}

impl Spec {
    fn optional(mut self) -> Spec {
        self.optional = true;
        self
    }
    fn features(mut self, features: &[&str]) -> Spec {
        self.features = features.iter().map(|f| f.to_string()).collect();
        self
    }
    fn no_default(mut self) -> Spec {
        self.default_features = false;
        self
    }
    fn target(mut self, target: &str) -> Spec {
        self.target = Some(target.to_string());
        self
    }
    fn kind(mut self, kind: &'static str) -> Spec {
        self.kind = kind;
        self
    }
    fn package(mut self, package: &str) -> Spec {
        self.package = Some(package.to_string());
        self
    }
}

/// A published version.
#[derive(Clone)]
struct Crate {
    name: String,
    version: String,
    deps: Vec<Spec>,
    features: Vec<(String, Vec<String>)>,
    yanked: bool,
    links: Option<String>,
    rust_version: Option<String>,
    checksum: String,
}

fn krate(name: &str, version: &str) -> Crate {
    // Any 64 hexadecimal digits that depend on the name and the version.
    let mut hash = 0xcbf29ce484222325u64;
    for byte in name.bytes().chain(*b"@").chain(version.bytes()) {
        hash = (hash ^ byte as u64).wrapping_mul(0x100000001b3);
    }
    Crate {
        name: name.to_string(),
        version: version.to_string(),
        deps: Vec::new(),
        features: Vec::new(),
        yanked: false,
        links: None,
        rust_version: None,
        checksum: format!("{hash:016x}").repeat(4),
    }
}

impl Crate {
    fn dep(mut self, spec: Spec) -> Crate {
        self.deps.push(spec);
        self
    }
    fn feature(mut self, name: &str, values: &[&str]) -> Crate {
        self.features.push((
            name.to_string(),
            values.iter().map(|v| v.to_string()).collect(),
        ));
        self
    }
    fn yanked(mut self) -> Crate {
        self.yanked = true;
        self
    }
    fn links(mut self, links: &str) -> Crate {
        self.links = Some(links.to_string());
        self
    }
    fn rust_version(mut self, version: &str) -> Crate {
        self.rust_version = Some(version.to_string());
        self
    }

    /// The line of the version in its index file.
    fn line(&self) -> String {
        let quote = |text: &str| {
            let mut out = String::new();
            crate::json::write_string(&mut out, text);
            out
        };
        let list = |items: &[String]| {
            let items: Vec<String> = items.iter().map(|i| quote(i)).collect();
            format!("[{}]", items.join(","))
        };
        let deps: Vec<String> = self
            .deps
            .iter()
            .map(|d| {
                let mut out = format!(
                    "{{\"name\":{},\"req\":{},\"features\":{},\"optional\":{},\"default_features\":{},\"kind\":{}",
                    quote(&d.name),
                    quote(&d.req),
                    list(&d.features),
                    d.optional,
                    d.default_features,
                    quote(d.kind)
                );
                if let Some(target) = &d.target {
                    out.push_str(&format!(",\"target\":{}", quote(target)));
                }
                if let Some(package) = &d.package {
                    out.push_str(&format!(",\"package\":{}", quote(package)));
                }
                out + "}"
            })
            .collect();
        let features: Vec<String> = self
            .features
            .iter()
            .map(|(name, values)| format!("{}:{}", quote(name), list(values)))
            .collect();
        let mut out = format!(
            "{{\"name\":{},\"vers\":{},\"deps\":[{}],\"cksum\":{},\"features\":{{}},\"features2\":{{{}}},\"yanked\":{},\"v\":2",
            quote(&self.name),
            quote(&self.version),
            deps.join(","),
            quote(&self.checksum),
            features.join(","),
            self.yanked
        );
        if let Some(links) = &self.links {
            out.push_str(&format!(",\"links\":{}", quote(links)));
        }
        if let Some(rust_version) = &self.rust_version {
            out.push_str(&format!(",\"rust_version\":{}", quote(rust_version)));
        }
        out + "}"
    }

    /// The summary the resolver makes of the version; `None` for a version
    /// it leaves out.
    fn summary(&self) -> Option<Summary> {
        let entry = registry::index::parse_line(&self.line()).expect("a valid index line");
        Summary::from_index(&entry, &SourceId::crates_io()).ok()
    }
}

/// What a [`MemorySource`] was asked, and the cache it keeps between
/// resolutions (what `summaries/` is to the real registry source).
#[derive(Default)]
struct Shared {
    /// The names of each `query` batch.
    batches: RefCell<Vec<Vec<String>>>,
    cache: RefCell<HashMap<PackageId, Summary>>,
    /// Names that cannot be queried: "offline, and not in the cache".
    unreachable: RefCell<HashSet<String>>,
}

/// crates.io, from memory.
struct MemorySource {
    id: SourceId,
    crates: HashMap<String, Vec<Summary>>,
    shared: Rc<Shared>,
}

impl MemorySource {
    fn new(crates: &[Crate], shared: Rc<Shared>) -> MemorySource {
        let mut by_name: HashMap<String, Vec<Summary>> = HashMap::new();
        for krate in crates {
            if let Some(summary) = krate.summary() {
                by_name.entry(krate.name.clone()).or_default().push(summary);
            }
        }
        MemorySource {
            id: SourceId::crates_io(),
            crates: by_name,
            shared,
        }
    }
}

impl Source for MemorySource {
    fn id(&self) -> &SourceId {
        &self.id
    }

    fn query(
        &mut self,
        names: &[&str],
        _progress: &mut dyn FnMut(Progress<'_>),
    ) -> Vec<Result<Vec<Summary>, ResolveError>> {
        self.shared
            .batches
            .borrow_mut()
            .push(names.iter().map(|n| n.to_string()).collect());
        names
            .iter()
            .map(|name| {
                if self.shared.unreachable.borrow().contains(*name) {
                    return Err(ResolveError::Offline(vec![format!(
                        "the index entry of crate `{name}`"
                    )]));
                }
                Ok(self.crates.get(*name).cloned().unwrap_or_default())
            })
            .collect()
    }

    fn cached(&mut self, id: &PackageId, checksum: Option<&str>) -> Option<Summary> {
        let summary = self.shared.cache.borrow().get(id).cloned()?;
        match checksum {
            Some(checksum) if summary.checksum.as_deref() != Some(checksum) => None,
            _ => Some(summary),
        }
    }

    fn remember(&mut self, selected: &[&Summary]) {
        let mut cache = self.shared.cache.borrow_mut();
        for summary in selected {
            cache.insert(summary.id.clone(), (*summary).clone());
        }
    }

    fn download(
        &mut self,
        packages: &[&Summary],
        _progress: &mut dyn FnMut(Progress<'_>),
    ) -> Vec<Result<PathBuf, ResolveError>> {
        packages
            .iter()
            .map(|p| Err(ResolveError::Graph(format!("no code for {}", p.id))))
            .collect()
    }
}

/// A workspace on disk, a registry in memory and the lock file between
/// resolutions.
struct World {
    temp: Temp,
    crates: Vec<Crate>,
    shared: Rc<Shared>,
    /// The text of `Cargo.lock`, as the last successful resolution left it.
    lock: Option<String>,
    options: ResolveOptions,
    /// The directory the workspace is loaded from, under the scratch one.
    start: String,
}

impl World {
    fn new(tag: &str) -> World {
        World {
            temp: Temp::new(tag),
            crates: Vec::new(),
            shared: Rc::default(),
            lock: None,
            options: ResolveOptions::default(),
            start: String::new(),
        }
    }

    /// A world whose workspace is one package, `root`, with `deps` as its
    /// `[dependencies]`.
    fn with_root(tag: &str, deps: &str) -> World {
        let world = World::new(tag);
        world.root(deps);
        world
    }

    /// (Re)writes the root package with `deps` as its `[dependencies]`.
    fn root(&self, deps: &str) {
        self.temp.package(
            ".",
            &manifest("root", "0.1.0", &format!("[dependencies]\n{deps}")),
        );
    }

    fn publish(&mut self, krate: Crate) -> &mut World {
        self.crates.push(krate);
        self
    }

    fn workspace(&self) -> Workspace {
        Workspace::load(&self.temp.dir(&self.start), None).unwrap_or_else(|e| panic!("{e}"))
    }

    /// Resolves; a new lock file is "written".
    fn resolve(&mut self) -> Result<Resolve, ResolveError> {
        let ws = self.workspace();
        let mut sources = Sources::new();
        sources.add(Box::new(MemorySource::new(
            &self.crates,
            self.shared.clone(),
        )));
        let resolved = resolve(
            &ws,
            self.lock.as_deref(),
            &mut sources,
            &self.options,
            &mut |_| {},
        )?;
        self.lock = Some(resolved.lock_text().to_string());
        Ok(resolved)
    }

    fn ok(&mut self) -> Resolve {
        self.resolve().unwrap_or_else(|e| panic!("{e}"))
    }

    fn err(&mut self) -> String {
        match self.resolve() {
            Ok(_) => panic!("resolved"),
            Err(error) => error.to_string(),
        }
    }

    /// Every name the registry was asked for since the last call, sorted.
    fn queried(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .shared
            .batches
            .borrow_mut()
            .drain(..)
            .flatten()
            .collect();
        names.sort();
        names
    }
}

/// `name version` of every package, sorted.
fn versions(resolved: &Resolve) -> Vec<String> {
    resolved
        .packages()
        .iter()
        .map(|p| format!("{} {}", p.id.name, p.id.version))
        .collect()
}

/// `name version` of the registry packages, sorted.
fn registry_versions(resolved: &Resolve) -> Vec<String> {
    resolved
        .packages()
        .iter()
        .filter(|p| p.id.source.is_some())
        .map(|p| format!("{} {}", p.id.name, p.id.version))
        .collect()
}

/// The names of the packages `name` depends on, sorted.
fn deps_of(resolved: &Resolve, name: &str) -> Vec<String> {
    let package = resolved
        .packages()
        .iter()
        .find(|p| p.id.name == name)
        .unwrap_or_else(|| panic!("no package {name}"));
    package
        .deps
        .iter()
        .map(|edge| {
            let dep = &resolved.packages()[edge.pkg];
            format!("{} {}", dep.id.name, dep.id.version)
        })
        .collect()
}
