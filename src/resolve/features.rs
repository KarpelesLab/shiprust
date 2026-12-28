//! The feature resolver: which features and which dependencies each
//! package is built with.
//!
//! The version resolver settles the graph for every feature and every
//! platform. A build uses a part of it: the selected workspace members,
//! with the features the command line asks for, on one target platform.
//! [`resolve_features`] walks that part the way cargo's feature resolver
//! does and says, for every package that takes part and for each
//! [`Context`] it is built in, the features it has and the dependencies it
//! is compiled against.
//!
//! # Contexts
//!
//! A package is built for the [`Context::Target`] platform, or for the
//! [`Context::Host`] when it is (a dependency of) a build script's
//! `[build-dependencies]` or a procedural macro. One package may be built
//! in both.
//!
//! # Resolver versions
//!
//! With `resolver = "1"` a package has one set of features, the union of
//! what anything in the graph asks of it: on any platform, from
//! dev-dependencies even when no test is built, and for the host and the
//! target alike.
//!
//! With `resolver = "2"` or `"3"`, features asked for the host are kept
//! apart from those asked for the target, the dev-dependencies of the
//! workspace members only count when the build wants them
//! ([`FeatureRequest::dev`]), and a dependency that is not for the platform
//! being built for enables nothing.

use super::summary::Dep;
use super::{PackageInfo, Resolve, ResolveError, TargetCfg};
use crate::lock::PackageId;
use crate::manifest::{DepKind, FeatureValue, Resolver};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// The features asked for on the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliFeatures {
    /// `--features`: names, or `package/feature`.
    pub features: BTreeSet<FeatureValue>,
    /// `--all-features`.
    pub all_features: bool,
    /// Not `--no-default-features`.
    pub default_features: bool,
}

impl Default for CliFeatures {
    /// No flag at all: the default features.
    fn default() -> CliFeatures {
        CliFeatures {
            features: BTreeSet::new(),
            all_features: false,
            default_features: true,
        }
    }
}

impl CliFeatures {
    /// Reads the flags. Each `--features` value is a list separated by
    /// commas or spaces.
    pub fn parse(
        features: &[String],
        all_features: bool,
        no_default_features: bool,
    ) -> Result<CliFeatures, ResolveError> {
        let mut parsed = BTreeSet::new();
        for name in features
            .iter()
            .flat_map(|list| list.split([',', ' ', '\t', '\n']))
            .filter(|name| !name.is_empty())
        {
            let value = FeatureValue::parse(name);
            match &value {
                FeatureValue::Dep { .. } => {
                    return Err(ResolveError::Features(format!(
                        "feature `{name}` in command-line is not allowed to use explicit \
                         `dep:` syntax"
                    )));
                }
                FeatureValue::DepFeature { dep_feature, .. } if dep_feature.contains('/') => {
                    return Err(ResolveError::Features(format!(
                        "multiple slashes in feature `{name}` is not allowed"
                    )));
                }
                _ => {}
            }
            parsed.insert(value);
        }
        Ok(CliFeatures {
            features: parsed,
            all_features,
            default_features: !no_default_features,
        })
    }

    /// `--all-features`.
    #[cfg(test)]
    pub fn all() -> CliFeatures {
        CliFeatures {
            features: BTreeSet::new(),
            all_features: true,
            default_features: true,
        }
    }
}

/// What is being built.
#[derive(Debug, Clone, Copy)]
pub struct FeatureRequest<'a> {
    /// The workspace members selected (`-p`, `--workspace`, or the
    /// default ones: see [`Resolve::default_members`]).
    pub members: &'a [PackageId],
    /// The features asked for.
    pub cli: &'a CliFeatures,
    /// Whether tests, examples or benchmarks are built, which need the
    /// dev-dependencies of the selected members.
    pub dev: bool,
    /// The platform being built for (the host again without `--target`).
    pub target: TargetCfg<'a>,
    /// The platform build scripts and procedural macros run on.
    pub host: TargetCfg<'a>,
}

/// What a package is built for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Context {
    /// The machine running the build: a build script's dependencies,
    /// procedural macros, and what those depend on.
    Host,
    /// The platform the build is for.
    Target,
}

/// One dependency a package is compiled against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveDep {
    /// The key of the dependency in the manifest.
    pub name: String,
    /// The name the code uses, as `--extern` wants it: the manifest key of
    /// a renamed dependency, else the name of the dependency's library;
    /// `-` is `_` either way.
    pub extern_name: String,
    /// The package.
    pub id: PackageId,
    /// What it is built for.
    pub context: Context,
    /// Which table declares it. A `Build` dependency is for the build
    /// script alone; a `Dev` one for tests, examples and benchmarks.
    pub kind: DepKind,
    /// The declaration: its index in the [`super::Summary::deps`] of the
    /// dependent.
    pub decl: usize,
}

/// A package as it takes part in the build, in one context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivePackage {
    /// The package.
    pub id: PackageId,
    /// What it is built for.
    pub context: Context,
    /// Its enabled features, sorted: one `--cfg feature="..."` each. The
    /// build script of the package is compiled with the same ones.
    pub features: Vec<String>,
    /// Its enabled dependencies that apply to the platform of `context`
    /// (of the host, for the `Build` ones), one entry per declaration, in
    /// the order of the package's summary (not the manifest's).
    pub deps: Vec<ActiveDep>,
}

/// The packages of a build with their features: the result of
/// [`resolve_features`].
///
/// It is a superset of what gets compiled: the build planner walks it
/// from the roots it builds, following the `Dev` dependencies of the
/// roots only when it builds their tests. A member that is a procedural
/// macro has a `Target` entry that a planner building only its library
/// never reaches.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Activation {
    /// The selected members, in workspace order. A member that is a
    /// procedural macro is there for the host as well.
    pub roots: Vec<(PackageId, Context)>,
    packages: BTreeMap<(PackageId, Context), ActivePackage>,
}

impl Activation {
    /// The package `id` as built for `context`, if the build needs that.
    #[cfg(test)]
    pub fn get(&self, id: &PackageId, context: Context) -> Option<&ActivePackage> {
        self.packages.get(&(id.clone(), context))
    }

    /// Every package the build needs, in each context it is needed in,
    /// sorted by package then context.
    pub fn packages(&self) -> impl Iterator<Item = &ActivePackage> {
        self.packages.values()
    }

    /// How many (package, context) pairs there are.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.packages.len()
    }
}

/// Resolves the features of a build. See the [module documentation](self).
///
/// `info` must know every package of [`Resolve::reachable`] for the
/// request's members and platforms (a [`super::PackageSet`] loaded for
/// those does): whether a package is a procedural macro decides where it
/// is built.
pub fn resolve_features(
    resolve: &Resolve,
    info: &dyn PackageInfo,
    request: &FeatureRequest<'_>,
) -> Result<Activation, ResolveError> {
    resolve_with(
        resolve,
        info,
        request,
        resolve.resolver() == Resolver::V1,
        false,
    )
}

/// The features of the request with one set per package whatever the
/// resolver version of the workspace: the union of what anything asks of
/// it, as the version resolver itself sees features: there a weak
/// `dep?/feature` enables the dependency too, a lock file having to cover
/// every build. This is what `cargo metadata` reports.
pub fn unified_features(
    resolve: &Resolve,
    info: &dyn PackageInfo,
    request: &FeatureRequest<'_>,
) -> Result<Activation, ResolveError> {
    resolve_with(resolve, info, request, true, true)
}

fn resolve_with(
    resolve: &Resolve,
    info: &dyn PackageInfo,
    request: &FeatureRequest<'_>,
    v1: bool,
    weak_enables: bool,
) -> Result<Activation, ResolveError> {
    let mut walk = Walk {
        resolve,
        request,
        decouple_host: !v1,
        decouple_dev: !v1 && !request.dev,
        ignore_inactive: !v1,
        weak_enables,
        roots: HashSet::new(),
        proc_macro: resolve
            .packages()
            .iter()
            .map(|package| info.is_proc_macro(&package.id))
            .collect(),
        features: vec![[None, None]; resolve.packages().len()],
        deps: vec![[BTreeSet::new(), BTreeSet::new()]; resolve.packages().len()],
        processed: HashSet::new(),
        deferred: HashMap::new(),
    };

    let members = requested_members(resolve, request)?;
    walk.roots = members.iter().map(|(member, _)| *member).collect();
    for (member, values) in &members {
        check_requested(resolve, *member, values)?;
        if !v1 && walk.proc_macro[*member] {
            walk.activate_pkg(*member, false, values);
            walk.activate_pkg(*member, true, values);
        } else {
            walk.activate_pkg(*member, false, values);
        }
    }

    // What is built: from the selected members, along the dependencies
    // that are enabled and apply to the platform.
    let selected: HashSet<usize> = request
        .members
        .iter()
        .filter_map(|id| resolve.index_of(id))
        .collect();
    let mut out = Activation::default();
    let mut todo: Vec<(usize, Context)> = Vec::new();
    for member in resolve.member_indexes() {
        if !selected.contains(&member) {
            continue;
        }
        todo.push((member, Context::Target));
        out.roots
            .push((resolve.packages()[member].id.clone(), Context::Target));
        if walk.proc_macro[member] {
            todo.push((member, Context::Host));
            out.roots
                .push((resolve.packages()[member].id.clone(), Context::Host));
        }
    }
    while let Some((pkg, context)) = todo.pop() {
        let package = &resolve.packages()[pkg];
        let key = (package.id.clone(), context);
        if out.packages.contains_key(&key) {
            continue;
        }
        let host = context == Context::Host;
        let slot = walk.slot(host);
        let platform = if host { request.host } else { request.target };
        let mut deps = Vec::new();
        let mut declared: Vec<(usize, usize)> = package
            .deps
            .iter()
            .flat_map(|edge| edge.decls.iter().map(move |&decl| (decl, edge.pkg)))
            .collect();
        declared.sort_unstable();
        for (decl, dep_pkg) in declared {
            let dep = &package.summary.deps[decl];
            if dep.kind == DepKind::Dev && !(request.dev && selected.contains(&pkg)) {
                continue;
            }
            let dep_platform = if dep.kind == DepKind::Build {
                request.host
            } else {
                platform
            };
            if !dep.applies_to(dep_platform.triple, dep_platform.cfg) {
                continue;
            }
            if dep.optional && !walk.deps[pkg][slot].contains(&dep.name) {
                continue;
            }
            let dep_context = if host || dep.kind == DepKind::Build || walk.proc_macro[dep_pkg] {
                Context::Host
            } else {
                Context::Target
            };
            let dep_id = &resolve.packages()[dep_pkg].id;
            deps.push(ActiveDep {
                name: dep.name.clone(),
                extern_name: extern_name(dep, dep_id, info),
                id: dep_id.clone(),
                context: dep_context,
                kind: dep.kind,
                decl,
            });
            todo.push((dep_pkg, dep_context));
        }
        let features = walk.features[pkg][slot].clone().unwrap_or_default();
        out.packages.insert(
            key,
            ActivePackage {
                id: package.id.clone(),
                context,
                features: features.into_iter().collect(),
                deps,
            },
        );
    }
    Ok(out)
}

/// The name a dependency has in the code of its dependent.
fn extern_name(dep: &Dep, id: &PackageId, info: &dyn PackageInfo) -> String {
    if dep.is_renamed() {
        dep.name.replace('-', "_")
    } else {
        info.lib_name(id)
            .unwrap_or_else(|| id.name.replace('-', "_"))
    }
}

/// The selected members with the features the command line asks of each,
/// in workspace order.
fn requested_members(
    resolve: &Resolve,
    request: &FeatureRequest<'_>,
) -> Result<Vec<(usize, Vec<FeatureValue>)>, ResolveError> {
    let cli = request.cli;
    let selected: HashSet<usize> = request
        .members
        .iter()
        .filter_map(|id| resolve.index_of(id))
        .collect();
    let packages = resolve.packages();
    let values = |pkg: usize, features: &BTreeSet<FeatureValue>, default: bool| {
        let map = &packages[pkg].summary.features;
        let mut values: Vec<FeatureValue> = features.iter().cloned().collect();
        if default && map.contains_key("default") {
            values.push(FeatureValue::Feature("default".into()));
        }
        if cli.all_features {
            values.extend(map.keys().map(|k| FeatureValue::Feature(k.clone())));
        }
        values
    };

    let new_behavior = resolve.is_virtual() || resolve.resolver() != Resolver::V1;
    let mut out = Vec::new();
    if new_behavior {
        // A feature applies to every selected member that has it, and
        // must apply to one at least.
        let mut found: BTreeSet<&FeatureValue> = BTreeSet::new();
        for member in resolve.member_indexes() {
            if !selected.contains(&member) {
                continue;
            }
            let summary = &packages[member].summary;
            let has = |feature: &str| {
                summary.features.contains_key(feature)
                    || summary.deps.iter().any(|d| d.optional && d.name == feature)
            };
            let mut own = BTreeSet::new();
            for value in &cli.features {
                match value {
                    FeatureValue::Feature(feature) => {
                        if has(feature) {
                            own.insert(value.clone());
                            found.insert(value);
                        }
                    }
                    FeatureValue::Dep { .. } => {}
                    FeatureValue::DepFeature {
                        dep_name,
                        dep_feature,
                        ..
                    } => {
                        if summary.deps.iter().any(|d| d.name == *dep_name) {
                            own.insert(value.clone());
                            found.insert(value);
                        } else if *dep_name == summary.id.name && has(dep_feature) {
                            own.insert(FeatureValue::Feature(dep_feature.clone()));
                            found.insert(value);
                        }
                    }
                }
            }
            out.push((member, values(member, &own, cli.default_features)));
        }
        let missing: Vec<String> = cli
            .features
            .iter()
            .filter(|value| !found.contains(value))
            .map(|value| value.to_string())
            .collect();
        if !missing.is_empty() {
            let names: Vec<&str> = out
                .iter()
                .map(|(member, _)| packages[*member].id.name.as_str())
                .collect();
            let what = if missing.len() == 1 {
                "this feature"
            } else {
                "these features"
            };
            let message = match names.as_slice() {
                [name] => format!(
                    "the package '{name}' does not contain {what}: {}",
                    missing.join(", ")
                ),
                _ => format!(
                    "none of the selected packages contains {what}: {}\nselected packages: {}",
                    missing.join(", "),
                    names.join(", ")
                ),
            };
            return Err(ResolveError::Features(message));
        }
        return Ok(out);
    }

    // Before resolver 2, in a workspace with a root package: the flags are
    // about the package of the current directory, which always takes
    // part; `member/feature` reaches another selected member.
    let current = resolve.current();
    let mut specific: BTreeMap<&str, BTreeSet<FeatureValue>> = BTreeMap::new();
    let mut for_current = BTreeSet::new();
    for value in &cli.features {
        match value {
            FeatureValue::DepFeature {
                dep_name,
                dep_feature,
                ..
            } => {
                let other_member = resolve.member_indexes().any(|member| {
                    Some(member) != current
                        && packages[member].id.name == *dep_name
                        && selected.contains(&member)
                });
                if other_member {
                    specific
                        .entry(dep_name.as_str())
                        .or_default()
                        .insert(FeatureValue::Feature(dep_feature.clone()));
                } else {
                    for_current.insert(value.clone());
                }
            }
            _ => {
                for_current.insert(value.clone());
            }
        }
    }
    for member in resolve.member_indexes() {
        if Some(member) == current {
            out.push((member, values(member, &for_current, cli.default_features)));
        } else if selected.contains(&member) {
            let own = specific
                .remove(packages[member].id.name.as_str())
                .unwrap_or_default();
            out.push((member, values(member, &own, true)));
        }
    }
    Ok(out)
}

/// Refuses what the command line asks of `member` that it does not have.
fn check_requested(
    resolve: &Resolve,
    member: usize,
    values: &[FeatureValue],
) -> Result<(), ResolveError> {
    let package = &resolve.packages()[member];
    let summary = &package.summary;
    for value in values {
        match value {
            FeatureValue::Feature(feature) => {
                if summary.features.contains_key(feature) {
                    continue;
                }
                let mut named = summary
                    .deps
                    .iter()
                    .filter(|d| d.name == *feature)
                    .peekable();
                let note = if named.peek().is_none() {
                    format!("does not have the feature `{feature}`")
                } else if named.any(|d| d.optional) {
                    format!(
                        "does not have feature `{feature}`\nhelp: an optional dependency \
                         with that name exists, but the `features` table includes it with \
                         the \"dep:\" syntax so it does not have an implicit feature with \
                         that name"
                    )
                } else {
                    format!(
                        "does not have feature `{feature}`\nhelp: a dependency with that \
                         name exists but it is required dependency and only optional \
                         dependencies can be used as features."
                    )
                };
                return Err(ResolveError::Features(format!(
                    "package `{}` {note}",
                    summary.describe()
                )));
            }
            FeatureValue::Dep { .. } => {}
            FeatureValue::DepFeature {
                dep_name,
                dep_feature,
                ..
            } => {
                if !summary.deps.iter().any(|d| d.name == *dep_name) {
                    return Err(ResolveError::Features(format!(
                        "package `{}` does not have a dependency named `{dep_name}`",
                        summary.describe()
                    )));
                }
                for edge in &package.deps {
                    let named = edge
                        .decls
                        .iter()
                        .any(|&decl| summary.deps[decl].name == *dep_name);
                    let dependency = &resolve.packages()[edge.pkg].summary;
                    if named && !dependency.features.contains_key(dep_feature) {
                        let mut available: Vec<&str> =
                            dependency.features.keys().map(String::as_str).collect();
                        available.sort_unstable();
                        return Err(ResolveError::Features(format!(
                            "failed to select a version for `{dep}`.\n    ... required by \
                             package `{}`\nversions that meet the requirements are: \
                             {}\n\npackage `{}` depends on `{dep}` with feature \
                             `{dep_feature}` but `{dep}` does not have that feature.\nhelp: \
                             available features: {}\n\n\nfailed to select a version for \
                             `{dep}` which could resolve this conflict",
                            summary.describe(),
                            dependency.id.version,
                            summary.id.name,
                            available.join(", "),
                            dep = dependency.id.name,
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

/// cargo's feature resolver. `host` below is "for a build dependency or a
/// procedural macro"; features are kept per package and per that flag when
/// `decouple_host` is set, per package otherwise.
struct Walk<'a> {
    resolve: &'a Resolve,
    request: &'a FeatureRequest<'a>,
    /// Keep the features of host dependencies apart.
    decouple_host: bool,
    /// Leave dev-dependencies out.
    decouple_dev: bool,
    /// Leave out the dependencies that are for another platform.
    ignore_inactive: bool,
    /// Have `dep?/feature` enable the optional dependency `dep`.
    weak_enables: bool,
    /// The members the request is about: the only packages whose
    /// dev-dependencies can count.
    roots: HashSet<usize>,
    proc_macro: Vec<bool>,
    /// The enabled features; `None` until the package is activated.
    features: Vec<[Option<BTreeSet<String>>; 2]>,
    /// The enabled optional dependencies, by manifest key.
    deps: Vec<[BTreeSet<String>; 2]>,
    /// The packages whose dependencies were walked.
    processed: HashSet<(usize, bool)>,
    /// The features `dep?/feature` asks of an optional dependency that
    /// nothing enabled so far.
    deferred: HashMap<(usize, bool, String), BTreeSet<String>>,
}

impl Walk<'_> {
    fn slot(&self, host: bool) -> usize {
        usize::from(host && self.decouple_host)
    }

    /// The dependencies of `pkg` that count: `(package, declaration, host)`.
    fn dependencies(&self, pkg: usize, host: bool) -> Vec<(usize, usize, bool)> {
        let package = &self.resolve.packages()[pkg];
        let mut out = Vec::new();
        for edge in &package.deps {
            for &decl in &edge.decls {
                let dep = &package.summary.deps[decl];
                if self.ignore_inactive && dep.platform.is_some() {
                    let platform = if dep.kind == DepKind::Build || host {
                        self.request.host
                    } else {
                        self.request.target
                    };
                    if !dep.applies_to(platform.triple, platform.cfg) {
                        continue;
                    }
                }
                if dep.kind == DepKind::Dev && (self.decouple_dev || !self.roots.contains(&pkg)) {
                    continue;
                }
                let dep_host = host
                    || (self.decouple_host
                        && (dep.kind == DepKind::Build || self.proc_macro[edge.pkg]));
                out.push((edge.pkg, decl, dep_host));
            }
        }
        out
    }

    /// What a declaration asks of its dependency.
    fn asked_of(&self, dep_pkg: usize, dep: &Dep) -> Vec<FeatureValue> {
        let mut values: Vec<FeatureValue> = dep
            .features
            .iter()
            .map(|f| FeatureValue::parse(f))
            .collect();
        if dep.default_features
            && self.resolve.packages()[dep_pkg]
                .summary
                .features
                .contains_key("default")
        {
            values.push(FeatureValue::Feature("default".into()));
        }
        values
    }

    fn activate_pkg(&mut self, pkg: usize, host: bool, values: &[FeatureValue]) {
        let slot = self.slot(host);
        self.features[pkg][slot].get_or_insert_with(BTreeSet::new);
        for value in values {
            self.activate_value(pkg, host, value);
        }
        if !self.processed.insert((pkg, host)) {
            // Its dependencies were walked. Whatever is enabled on it later
            // is followed right then, in `activate_value`.
            return;
        }
        for (dep_pkg, decl, dep_host) in self.dependencies(pkg, host) {
            let dep = &self.resolve.packages()[pkg].summary.deps[decl];
            if dep.optional {
                // Enabled by a feature, if at all.
                continue;
            }
            let values = self.asked_of(dep_pkg, dep);
            self.activate_pkg(dep_pkg, dep_host, &values);
        }
    }

    fn activate_value(&mut self, pkg: usize, host: bool, value: &FeatureValue) {
        match value {
            FeatureValue::Feature(feature) => self.activate_feature(pkg, host, feature),
            FeatureValue::Dep { dep_name } => self.activate_dep(pkg, host, dep_name),
            FeatureValue::DepFeature {
                dep_name,
                dep_feature,
                weak,
            } => self.activate_dep_feature(pkg, host, dep_name, dep_feature, *weak),
        }
    }

    fn activate_feature(&mut self, pkg: usize, host: bool, feature: &str) {
        let slot = self.slot(host);
        let enabled = self.features[pkg][slot].get_or_insert_with(BTreeSet::new);
        if !enabled.insert(feature.to_string()) {
            return;
        }
        let resolve = self.resolve;
        let Some(values) = resolve.packages()[pkg].summary.features.get(feature) else {
            // The version resolver made sure of the features dependencies
            // are asked for; anything else was checked with the request.
            return;
        };
        for value in values {
            self.activate_value(pkg, host, value);
        }
    }

    fn activate_dep(&mut self, pkg: usize, host: bool, dep_name: &str) {
        let slot = self.slot(host);
        self.deps[pkg][slot].insert(dep_name.to_string());
        let deferred = self.deferred.remove(&(pkg, host, dep_name.to_string()));
        for (dep_pkg, decl, dep_host) in self.dependencies(pkg, host) {
            let dep = &self.resolve.packages()[pkg].summary.deps[decl];
            if dep.name != dep_name {
                continue;
            }
            for feature in deferred.iter().flatten() {
                self.activate_value(dep_pkg, dep_host, &FeatureValue::parse(feature));
            }
            let values = self.asked_of(dep_pkg, dep);
            self.activate_pkg(dep_pkg, dep_host, &values);
        }
    }

    fn activate_dep_feature(
        &mut self,
        pkg: usize,
        host: bool,
        dep_name: &str,
        dep_feature: &str,
        weak: bool,
    ) {
        let slot = self.slot(host);
        for (dep_pkg, decl, dep_host) in self.dependencies(pkg, host) {
            let resolve = self.resolve;
            let summary = &resolve.packages()[pkg].summary;
            let dep = &summary.deps[decl];
            if dep.name != dep_name {
                continue;
            }
            if dep.optional {
                if weak && !self.weak_enables && !self.deps[pkg][slot].contains(dep_name) {
                    self.deferred
                        .entry((pkg, host, dep_name.to_string()))
                        .or_default()
                        .insert(dep_feature.to_string());
                    continue;
                }
                self.activate_dep(pkg, host, dep_name);
                // `dep/feature` used to enable the feature named like the
                // dependency as well; it still does when there is one.
                if !weak && summary.features.contains_key(dep_name) {
                    self.activate_feature(pkg, host, dep_name);
                }
            }
            self.activate_value(dep_pkg, dep_host, &FeatureValue::parse(dep_feature));
        }
    }
}
