//! `ship tree`: the dependency graph as a tree, as `cargo tree` prints it.
//!
//! The graph is the one a build would use: the selected members with the
//! features asked for, on the host platform (or `--target`; `all` for
//! every platform), with the features the feature resolver gives each
//! package. A package that is built with two feature sets, or for the
//! host and for a `--target`, is two nodes, as in cargo.
//!
//! - `-e`/`--edges`: `normal`, `build`, `dev`, `all`, the `no-` forms,
//!   `no-proc-macro`, and `features`, which shows the features between a
//!   package and its dependencies.
//! - `-i`/`--invert [SPEC]`: who depends on a package.
//! - `-d`/`--duplicates`: the packages that come in several versions (or
//!   feature sets), inverted.
//! - `--prune`, `--depth` (a number, or `workspace`), `--prefix`,
//!   `--no-dedupe`, `--charset`, `-f`/`--format` (`{p}`, `{l}`, `{r}`,
//!   `{f}`, `{lib}`).
//!
//! # Not supported yet
//!
//! More than one `--target`, and `-e public` (unstable in cargo).

use super::deps::{self, Platform};
use super::spec::{self, Candidate, Spec};
use super::{Failure, Outcome, Session, select};
use crate::cli::TreeArgs;
use crate::lock::PackageId;
use crate::manifest::{DepKind, FeatureValue};
use crate::resolve::{
    self, Activation, CliFeatures, Context, FeatureRequest, Location, PackageInfo, PackageSet,
    Resolve,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::process::ExitCode;

/// What a node is built for, when that tells nodes apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Kind {
    Host,
    Target,
}

/// A node of the graph. The order is the one nodes are listed in.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Node {
    /// A package (its index in the resolved graph, which is sorted) as
    /// built with these features.
    Package {
        pkg: usize,
        features: Vec<String>,
        kind: Kind,
    },
    /// The feature `name` of the package node `node`.
    Feature { node: usize, name: String },
}

/// The kinds of edges, in the order their sections are printed.
const NORMAL: usize = 0;
const BUILD: usize = 1;
const DEV: usize = 2;
const FEATURE: usize = 3;

fn edge_kind(kind: DepKind) -> usize {
    match kind {
        DepKind::Normal => NORMAL,
        DepKind::Build => BUILD,
        DepKind::Dev => DEV,
    }
}

/// `-e`: which edges to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Edges {
    kinds: [bool; 3],
    features: bool,
    no_proc_macro: bool,
}

impl Edges {
    fn parse(given: &[String]) -> Result<Edges, String> {
        let mut kinds: Vec<&str> = given.iter().map(String::as_str).collect();
        let no_proc_macro = kinds.contains(&"no-proc-macro");
        kinds.retain(|kind| *kind != "no-proc-macro");
        if kinds.is_empty() {
            kinds.extend(["normal", "build", "dev"]);
        }
        let unknown = |kind: &str| {
            format!(
                "unknown edge kind `{kind}`, valid values are \"normal\", \"build\", \"dev\", \
                 \"no-normal\", \"no-build\", \"no-dev\", \"no-proc-macro\", \"features\", or \
                 \"all\""
            )
        };
        let index = |name: &str| match name {
            "normal" => Some(NORMAL),
            "build" => Some(BUILD),
            "dev" => Some(DEV),
            _ => None,
        };
        let mut edges = Edges {
            kinds: [false; 3],
            features: false,
            no_proc_macro,
        };
        let negative = kinds.iter().filter(|kind| kind.starts_with("no-")).count();
        if negative == 0 {
            for kind in &kinds {
                match *kind {
                    "all" => edges.kinds = [true; 3],
                    "features" => edges.features = true,
                    "public" => {
                        return Err("`-e public` is not supported yet".to_string());
                    }
                    other => match index(other) {
                        Some(i) => edges.kinds[i] = true,
                        None => return Err(unknown(other)),
                    },
                }
            }
            // `-e features` alone is every kind of dependency, with features.
            if edges.features && edges.kinds == [false; 3] {
                edges.kinds = [true; 3];
            }
        } else if negative == kinds.len() {
            edges.kinds = [true; 3];
            for kind in &kinds {
                match index(&kind[3..]) {
                    Some(i) => edges.kinds[i] = false,
                    None => return Err(unknown(kind)),
                }
            }
        } else {
            return Err("`--edges` with `no-*` kinds cannot be used with other kinds".to_string());
        }
        Ok(edges)
    }
}

/// The graph that is printed.
struct Graph<'a> {
    resolved: &'a Resolve,
    packages: &'a PackageSet,
    activation: &'a Activation,
    by_context: HashMap<(&'a PackageId, Context), &'a resolve::ActivePackage>,
    edges_shown: Edges,
    /// Whether a `--target` tells host nodes from target nodes.
    split_kinds: bool,
    nodes: Vec<Node>,
    index: HashMap<Node, usize>,
    /// The edges of each node, by kind.
    edges: Vec<[Vec<usize>; 4]>,
    /// For each package node, its dependencies by the name the manifest
    /// gives them: the node, and whether the dependency is optional.
    dep_names: HashMap<usize, BTreeMap<String, BTreeSet<(usize, bool)>>>,
    /// The feature nodes the command line asked for.
    cli_features: HashSet<usize>,
}

impl<'a> Graph<'a> {
    fn add_node(&mut self, node: Node) -> usize {
        let index = self.nodes.len();
        self.index.insert(node.clone(), index);
        self.nodes.push(node);
        self.edges.push(Default::default());
        index
    }

    fn add_edge(&mut self, from: usize, kind: usize, to: usize) {
        let list = &mut self.edges[from][kind];
        if !list.contains(&to) {
            list.push(to);
        }
    }

    /// Adds the package `pkg` as built for `context`, and what it depends
    /// on, depth first in cargo's order.
    fn add_pkg(&mut self, pkg: usize, context: Context) -> usize {
        let resolved = self.resolved;
        let id = &resolved.packages()[pkg].id;
        let active = self.by_context.get(&(id, context)).copied();
        let features = active.map(|a| a.features.clone()).unwrap_or_default();
        let kind = if self.split_kinds && context == Context::Target {
            Kind::Target
        } else {
            Kind::Host
        };
        let node = Node::Package {
            pkg,
            features,
            kind,
        };
        if let Some(&known) = self.index.get(&node) {
            return known;
        }
        let from = self.add_node(node);
        let mut names: BTreeMap<String, BTreeSet<(usize, bool)>> = BTreeMap::new();
        let Some(active) = active else {
            self.dep_names.insert(from, names);
            return from;
        };
        let summary = &resolved.packages()[pkg].summary;
        // By package, then by the name in the manifest.
        let mut deps: Vec<(usize, &str, &resolve::ActiveDep)> = active
            .deps
            .iter()
            .filter_map(|dep| Some((resolved.index_of(&dep.id)?, dep.name.as_str(), dep)))
            .collect();
        deps.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
        for (dep_pkg, _, dep) in deps {
            if !self.edges_shown.kinds[edge_kind(dep.kind)] {
                continue;
            }
            if self.edges_shown.no_proc_macro && self.packages.is_proc_macro(&dep.id) {
                continue;
            }
            let to = self.add_pkg(dep_pkg, dep.context);
            let kind = edge_kind(dep.kind);
            if !self.edges_shown.features {
                self.add_edge(from, kind, to);
                continue;
            }
            // With the features in between.
            let decl = &summary.deps[dep.decl];
            names
                .entry(decl.name.clone())
                .or_default()
                .insert((to, decl.optional));
            if decl.default_features {
                self.add_feature("default", Some((from, kind)), to);
            }
            for feature in &decl.features {
                self.add_feature(feature, Some((from, kind)), to);
            }
            if !decl.default_features && decl.features.is_empty() {
                self.add_edge(from, kind, to);
            }
        }
        self.dep_names.insert(from, names);
        from
    }

    /// Puts the feature `name` of the package node `to` in the graph, after
    /// `from` if there is one. Returns whether the node is new, and it.
    fn add_feature(
        &mut self,
        name: &str,
        from: Option<(usize, usize)>,
        to: usize,
    ) -> (bool, usize) {
        let node = Node::Feature {
            node: to,
            name: name.to_string(),
        };
        let (new, index) = match self.index.get(&node) {
            Some(&index) => (false, index),
            None => (true, self.add_node(node)),
        };
        if let Some((from, kind)) = from {
            self.add_edge(from, kind, index);
        }
        self.add_edge(index, FEATURE, to);
        (new, index)
    }

    /// The package of a package node.
    fn pkg_of(&self, node: usize) -> usize {
        match &self.nodes[node] {
            Node::Package { pkg, .. } => *pkg,
            Node::Feature { node, .. } => self.pkg_of(*node),
        }
    }

    /// The features the command line asks of the member at `node`.
    fn add_cli_features(&mut self, node: usize, cli: &CliFeatures, selected: &[PackageId]) {
        let pkg = self.pkg_of(node);
        let package = &self.resolved.packages()[pkg];
        let mut wanted: BTreeSet<FeatureValue> = BTreeSet::new();
        if cli.all_features {
            wanted.extend(
                package
                    .summary
                    .features
                    .keys()
                    .map(|name| FeatureValue::Feature(name.clone())),
            );
        }
        if cli.default_features {
            wanted.insert(FeatureValue::Feature("default".to_string()));
        }
        for value in &cli.features {
            match value {
                FeatureValue::Feature(name) => {
                    if selected.len() == 1 || package.summary.features.contains_key(name) {
                        wanted.insert(value.clone());
                    }
                }
                // `member/feature`: the feature of that member.
                FeatureValue::DepFeature {
                    dep_name,
                    dep_feature,
                    ..
                } if selected.iter().any(|id| id.name == *dep_name) => {
                    if package.id.name == *dep_name {
                        wanted.insert(FeatureValue::Feature(dep_feature.clone()));
                    }
                }
                other => {
                    wanted.insert(other.clone());
                }
            }
        }
        for value in wanted {
            match value {
                FeatureValue::Feature(name) => {
                    let index = self.add_feature(&name, None, node).1;
                    self.cli_features.insert(index);
                }
                FeatureValue::Dep { .. } => {}
                FeatureValue::DepFeature {
                    dep_name,
                    dep_feature,
                    ..
                } => {
                    let connections = self
                        .dep_names
                        .get(&node)
                        .and_then(|names| names.get(&dep_name))
                        .cloned()
                        .unwrap_or_default();
                    for (dep_node, optional) in connections {
                        if optional {
                            let index = self.add_feature(&dep_name, None, node).1;
                            self.cli_features.insert(index);
                        }
                        let index = self.add_feature(&dep_feature, None, dep_node).1;
                        self.cli_features.insert(index);
                    }
                }
            }
        }
    }

    /// Joins every feature in the graph to what its `[features]` entry
    /// enables.
    fn add_internal_features(&mut self) {
        let features: Vec<(usize, usize, String)> = self
            .nodes
            .iter()
            .enumerate()
            .filter_map(|(index, node)| match node {
                Node::Feature { node, name } => Some((*node, index, name.clone())),
                Node::Package { .. } => None,
            })
            .collect();
        for (package, feature, name) in features {
            self.add_feature_rec(&name, feature, package);
        }
    }

    fn add_feature_rec(&mut self, name: &str, from: usize, package: usize) {
        let resolved = self.resolved;
        let summary = &resolved.packages()[self.pkg_of(package)].summary;
        let Some(values) = summary.features.get(name) else {
            return;
        };
        for value in values {
            match value {
                FeatureValue::Feature(other) => {
                    let (new, index) = self.add_feature(other, Some((from, FEATURE)), package);
                    if new {
                        self.add_feature_rec(other, index, package);
                    }
                }
                FeatureValue::Dep { .. } => {}
                FeatureValue::DepFeature {
                    dep_name,
                    dep_feature,
                    weak,
                } => {
                    let connections = self
                        .dep_names
                        .get(&package)
                        .and_then(|names| names.get(dep_name))
                        .cloned()
                        .unwrap_or_default();
                    for (dep_node, optional) in connections {
                        if optional && !weak {
                            self.add_feature(dep_name, Some((from, FEATURE)), package);
                        }
                        let (new, index) =
                            self.add_feature(dep_feature, Some((from, FEATURE)), dep_node);
                        if new {
                            self.add_feature_rec(dep_feature, index, dep_node);
                        }
                    }
                }
            }
        }
    }

    /// The nodes of the packages `ids`, in order.
    fn nodes_of(&self, ids: &[usize]) -> Vec<usize> {
        let mut found: Vec<usize> = (0..self.nodes.len())
            .filter(|&index| {
                matches!(&self.nodes[index], Node::Package { pkg, .. } if ids.contains(pkg))
            })
            .collect();
        found.sort_by(|&a, &b| self.nodes[a].cmp(&self.nodes[b]));
        found
    }

    /// The nodes that can be reached from `roots`.
    fn reachable(&self, roots: &[usize]) -> HashSet<usize> {
        let mut seen = HashSet::new();
        let mut todo = roots.to_vec();
        while let Some(node) = todo.pop() {
            if seen.insert(node) {
                todo.extend(self.edges[node].iter().flatten().copied());
            }
        }
        seen
    }

    /// Keeps only the nodes of `keep` (the others lose their edges).
    fn retain(&mut self, keep: &HashSet<usize>) {
        for (node, edges) in self.edges.iter_mut().enumerate() {
            for list in edges.iter_mut() {
                if keep.contains(&node) {
                    list.retain(|to| keep.contains(to));
                } else {
                    list.clear();
                }
            }
        }
    }

    /// The package nodes of `within` whose name has more than one package
    /// or feature set, in order.
    fn duplicates(&self, within: &HashSet<usize>) -> Vec<usize> {
        let mut by_name: HashMap<&str, Vec<usize>> = HashMap::new();
        for &index in within {
            if let Node::Package { pkg, .. } = &self.nodes[index] {
                by_name
                    .entry(self.resolved.packages()[*pkg].id.name.as_str())
                    .or_default()
                    .push(index);
            }
        }
        let mut found: Vec<usize> = by_name
            .into_values()
            .filter(|nodes| {
                // The host and the target are not two of a kind.
                let distinct: HashSet<(usize, &Vec<String>)> = nodes
                    .iter()
                    .filter_map(|&index| match &self.nodes[index] {
                        Node::Package { pkg, features, .. } => Some((*pkg, features)),
                        Node::Feature { .. } => None,
                    })
                    .collect();
                distinct.len() > 1
            })
            .flatten()
            .collect();
        found.sort_by(|&a, &b| self.nodes[a].cmp(&self.nodes[b]));
        found
    }

    /// Turns every edge around.
    fn invert(&mut self) {
        let mut inverted: Vec<[Vec<usize>; 4]> = vec![Default::default(); self.edges.len()];
        for (from, edges) in self.edges.iter().enumerate() {
            for (kind, list) in edges.iter().enumerate() {
                for &to in list {
                    if !inverted[to][kind].contains(&from) {
                        inverted[to][kind].push(from);
                    }
                }
            }
        }
        self.edges = inverted;
    }

    /// The edges of one kind of a node, in the order they are printed.
    fn edges_of(&self, node: usize, kind: usize) -> Vec<usize> {
        let mut edges = self.edges[node][kind].clone();
        edges.sort_by(|&a, &b| self.nodes[a].cmp(&self.nodes[b]));
        edges
    }
}

/// A piece of a `--format` string.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Chunk {
    Raw(String),
    Package,
    License,
    Repository,
    Features,
    LibName,
}

fn parse_format(text: &str) -> Result<Vec<Chunk>, String> {
    let mut chunks = Vec::new();
    let mut raw = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                raw.push('{');
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                raw.push('}');
            }
            '{' => {
                let mut name = String::new();
                loop {
                    match chars.next() {
                        Some('}') => break,
                        Some(c) => name.push(c),
                        None => {
                            return Err(format!(
                                "tree format `{text}` not valid\n\nCaused by:\n  missing `}}`"
                            ));
                        }
                    }
                }
                if !raw.is_empty() {
                    chunks.push(Chunk::Raw(std::mem::take(&mut raw)));
                }
                chunks.push(match name.as_str() {
                    "p" => Chunk::Package,
                    "l" => Chunk::License,
                    "r" => Chunk::Repository,
                    "f" => Chunk::Features,
                    "lib" => Chunk::LibName,
                    other => {
                        return Err(format!(
                            "tree format `{text}` not valid\n\nCaused by:\n  unsupported \
                             pattern `{other}`"
                        ));
                    }
                });
            }
            other => raw.push(other),
        }
    }
    if !raw.is_empty() {
        chunks.push(Chunk::Raw(raw));
    }
    Ok(chunks)
}

/// How to print.
struct Printer<'g, 'a> {
    graph: &'g Graph<'a>,
    format: Vec<Chunk>,
    /// `down`, `tee`, `ell`, `right`.
    symbols: [&'static str; 4],
    prefix: Prefix,
    no_dedupe: bool,
    max_depth: usize,
    members_only: bool,
    prune: Vec<usize>,
    /// The registries the configuration names.
    registries: &'g crate::registry::Options,
    out: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Prefix {
    Indent,
    Depth,
    None,
}

/// Where a package comes from, as cargo shows it after the version;
/// nothing for crates.io.
fn source_shown(
    resolved: &Resolve,
    id: &PackageId,
    registries: &crate::registry::Options,
) -> Option<String> {
    let package = resolved.get(id)?;
    match &package.summary.location {
        Location::Path(dir) => Some(dir.display().to_string()),
        Location::Remote(source) if source.is_git() => {
            let shown = super::update::shown(id);
            let start = shown.find('(')?;
            Some(shown[start + 1..shown.len() - 1].to_string())
        }
        Location::Remote(source) if source.url == crate::lock::SourceId::CRATES_IO => None,
        // By the name the configuration gives it, when it has one.
        Location::Remote(source) => Some(format!(
            "registry `{}`",
            registries.registry_name(&source.url).unwrap_or(&source.url)
        )),
    }
}

impl Printer<'_, '_> {
    fn label(&self, node: usize) -> String {
        let graph = self.graph;
        match &graph.nodes[node] {
            Node::Feature {
                node: package,
                name,
            } => {
                let id = &graph.resolved.packages()[graph.pkg_of(*package)].id;
                let cli = if graph.cli_features.contains(&node) {
                    " (command-line)"
                } else {
                    ""
                };
                format!("{} feature \"{name}\"{cli}", id.name)
            }
            Node::Package { pkg, features, .. } => {
                let id = &graph.resolved.packages()[*pkg].id;
                let manifest = graph.packages.get(id);
                let mut out = String::new();
                for chunk in &self.format {
                    match chunk {
                        Chunk::Raw(text) => out.push_str(text),
                        Chunk::Package => {
                            out.push_str(&format!("{} v{}", id.name, id.version));
                            if graph.packages.is_proc_macro(id) {
                                out.push_str(" (proc-macro)");
                            }
                            if let Some(source) = source_shown(graph.resolved, id, self.registries)
                            {
                                out.push_str(&format!(" ({source})"));
                            }
                        }
                        Chunk::License => {
                            out.push_str(
                                manifest
                                    .and_then(|m| m.license.as_deref())
                                    .unwrap_or_default(),
                            );
                        }
                        Chunk::Repository => out.push_str(
                            manifest
                                .and_then(|m| m.repository.as_deref())
                                .unwrap_or_default(),
                        ),
                        Chunk::Features => out.push_str(&features.join(",")),
                        Chunk::LibName => {
                            if let Some(name) = graph.packages.lib_name(id) {
                                out.push_str(&name);
                            }
                        }
                    }
                }
                out
            }
        }
    }

    fn node(
        &mut self,
        node: usize,
        visited: &mut HashSet<usize>,
        levels: &mut Vec<bool>,
        stack: &mut Vec<usize>,
    ) {
        let new = self.no_dedupe || visited.insert(node);
        let [down, tee, ell, right] = self.symbols;
        match self.prefix {
            Prefix::Depth => self.out.push_str(&levels.len().to_string()),
            Prefix::Indent => {
                if let Some((last, rest)) = levels.split_last() {
                    for continues in rest {
                        self.out.push_str(if *continues { down } else { " " });
                        self.out.push_str("   ");
                    }
                    self.out.push_str(if *last { tee } else { ell });
                    self.out.push_str(right);
                    self.out.push_str(right);
                    self.out.push(' ');
                }
            }
            Prefix::None => {}
        }
        let in_cycle = stack.contains(&node);
        let has_deps = self.graph.edges[node].iter().any(|list| !list.is_empty());
        let star = if (new && !in_cycle) || !has_deps {
            ""
        } else {
            " (*)"
        };
        let label = self.label(node);
        self.out.push_str(&label);
        self.out.push_str(star);
        self.out.push('\n');
        if !new || in_cycle {
            return;
        }
        stack.push(node);
        for kind in [NORMAL, BUILD, DEV, FEATURE] {
            self.dependencies(node, kind, visited, levels, stack);
        }
        stack.pop();
    }

    fn dependencies(
        &mut self,
        node: usize,
        kind: usize,
        visited: &mut HashSet<usize>,
        levels: &mut Vec<bool>,
        stack: &mut Vec<usize>,
    ) {
        let graph = self.graph;
        let deps = graph.edges_of(node, kind);
        if deps.is_empty() {
            return;
        }
        let title = match kind {
            BUILD => Some("[build-dependencies]"),
            DEV => Some("[dev-dependencies]"),
            _ => None,
        };
        if self.prefix == Prefix::Indent
            && let Some(title) = title
        {
            for continues in levels.iter() {
                self.out
                    .push_str(if *continues { self.symbols[0] } else { " " });
                self.out.push_str("   ");
            }
            self.out.push_str(title);
            self.out.push('\n');
        }
        let shown: Vec<usize> = deps
            .into_iter()
            .filter(|&dep| match &graph.nodes[dep] {
                Node::Package { pkg, .. } => {
                    !(self.members_only && !graph.resolved.packages()[*pkg].member)
                        && !self.prune.contains(pkg)
                }
                Node::Feature { .. } => true,
            })
            .collect();
        for (i, &dep) in shown.iter().enumerate() {
            if levels.len() + 1 > self.max_depth {
                continue;
            }
            levels.push(i + 1 < shown.len());
            self.node(dep, visited, levels, stack);
            levels.pop();
        }
    }
}

/// For a walk that does not tell the host from the target.
struct NoInfo;

impl PackageInfo for NoInfo {
    fn is_proc_macro(&self, _id: &PackageId) -> bool {
        false
    }

    fn lib_name(&self, _id: &PackageId) -> Option<String> {
        None
    }
}

/// `ship tree`.
pub fn tree(session: &mut Session, args: &TreeArgs) -> Outcome {
    let edges = Edges::parse(&args.edges)?;
    if edges.features && args.duplicates {
        return Err(Failure::new(
            "the `-e features` flag does not support `--duplicates`",
        ));
    }
    let prefix = match args.prefix.as_deref() {
        None | Some("indent") => Prefix::Indent,
        Some("depth") => Prefix::Depth,
        Some("none") => Prefix::None,
        Some(other) => {
            return Err(Failure::new(format!(
                "invalid value '{other}' for '--prefix <PREFIX>'\n  [possible values: depth, \
                 indent, none]"
            )));
        }
    };
    let symbols = match args.charset.as_deref() {
        None | Some("utf8") => ["│", "├", "└", "─"],
        Some("ascii") => ["|", "|", "`", "-"],
        Some(other) => {
            return Err(Failure::new(format!(
                "invalid value '{other}' for '--charset <CHARSET>'\n  [possible values: utf8, \
                 ascii]"
            )));
        }
    };
    let (max_depth, members_only) = match args.depth.as_deref() {
        None => (usize::MAX, false),
        Some("workspace") => (usize::MAX, true),
        Some(text) => match text.parse::<usize>() {
            Ok(depth) => (depth, false),
            Err(_) => {
                return Err(Failure::new(format!(
                    "invalid value '{text}' for '--depth <DEPTH>': expected a non-negative \
                     integer or `workspace`"
                )));
            }
        },
    };
    let format = parse_format(args.format.as_deref().unwrap_or("{p}"))?;
    let all_targets = args.targets.iter().any(|target| target == "all");
    let specific: Vec<String> = args
        .targets
        .iter()
        .filter(|target| *target != "all")
        .cloned()
        .collect();
    if specific.len() > 1 || (all_targets && !specific.is_empty()) {
        return Err(Failure::new(
            "`ship tree` with more than one `--target` is not supported yet",
        ));
    }
    let mut invert = args.invert_specs.clone();
    if args.invert && invert.is_empty() {
        if args.packages.is_empty() {
            return Err(Failure::new(
                "The `-i` flag requires a package name.\n\nThe `-i` flag is used to inspect the \
                 reverse dependencies of a specific\npackage. It will invert the tree and \
                 display the packages that depend on the\ngiven package.\n\nNote that in a \
                 workspace, by default it will only display the package's\nreverse dependencies \
                 inside the tree of the workspace member in the current\ndirectory. The \
                 --workspace flag can be used to extend it so that it will show\nthe package's \
                 reverse dependencies across the entire workspace. The -p flag\ncan be used to \
                 display the package's reverse dependencies only with the\nsubtree of the \
                 package given to -p.\n",
            ));
        }
        // The old spelling: `tree -i -p foo`.
        invert.extend(args.packages.iter().cloned());
    }

    let graph = deps::load(session, args.manifest_path.as_deref(), false, false)?;
    let resolved = &graph.resolved;
    let everything: Vec<Candidate<'_>> = select::candidates(resolved);
    let matches = |text: &str, index: usize| {
        let id = &resolved.packages()[index].id;
        everything
            .iter()
            .find(|candidate| candidate.id == id)
            .is_some_and(|candidate| Spec::parse(text).is_ok_and(|spec| spec.matches(candidate)))
    };

    // The members the graph is made from: the ones the command line
    // names. A package that is not a member is looked at in the graph of
    // the whole workspace, with the default features.
    let members: Vec<usize> = resolved.member_indexes().collect();
    let mut outside = false;
    let selected: Vec<usize> = if args.workspace {
        let excluded = |index: usize| {
            args.exclude
                .iter()
                .any(|text| resolved.packages()[index].id.name == *text || matches(text, index))
        };
        members.iter().copied().filter(|&m| !excluded(m)).collect()
    } else if !args.packages.is_empty() {
        let named: Vec<usize> = members
            .iter()
            .copied()
            .filter(|&member| args.packages.iter().any(|text| matches(text, member)))
            .collect();
        outside = args
            .packages
            .iter()
            .any(|text| !members.iter().any(|&member| matches(text, member)));
        named
    } else {
        resolved
            .default_members()
            .iter()
            .filter_map(|id| resolved.index_of(id))
            .collect()
    };
    let cli = CliFeatures::parse(
        &args.features.features,
        args.features.all_features,
        args.features.no_default_features,
    )
    .map_err(Failure::new)?;
    let default_cli = CliFeatures::default();
    let (selected, cli) = if outside {
        if cli != default_cli {
            return Err(Failure::new(
                "cannot specify features for packages outside of workspace",
            ));
        }
        (members.clone(), &default_cli)
    } else {
        (selected, &cli)
    };
    let selected_ids: Vec<PackageId> = selected
        .iter()
        .map(|&index| resolved.packages()[index].id.clone())
        .collect();
    let dev = edges.kinds[DEV];
    let every = Platform::all();

    // What a specification can name: the packages those members need
    // with these features, on any platform.
    let within: HashSet<PackageId> = {
        let request = FeatureRequest {
            members: &selected_ids,
            cli,
            dev,
            target: every.target_cfg(),
            host: every.target_cfg(),
        };
        resolve::unified_features(resolved, &NoInfo, &request)
            .map_err(Failure::new)?
            .packages()
            .map(|active| active.id.clone())
            .collect()
    };
    let candidates: Vec<Candidate<'_>> = everything
        .iter()
        .filter(|candidate| within.contains(candidate.id))
        .copied()
        .collect();
    let find = |text: &str| -> Result<usize, Failure> {
        let id = spec::find(text, &candidates)?;
        resolved
            .index_of(id)
            .ok_or_else(|| Failure::new(format!("package `{id}` is not in the graph")))
    };
    let mut roots = Vec::new();
    if !invert.is_empty() {
        for text in &invert {
            roots.push(find(text)?);
        }
    } else if args.packages.is_empty() || args.workspace {
        roots = selected.clone();
    } else {
        for text in &args.packages {
            roots.push(find(text)?);
        }
    }
    let mut prune = Vec::new();
    for text in &args.prune {
        prune.push(find(text)?);
    }

    // The platforms, the sources and the features.
    let (host, targets) = deps::platforms(session, &specific)?;
    let (target, host) = if all_targets {
        (&every, &every)
    } else {
        (targets.first().unwrap_or(&host), &host)
    };
    let needed = resolved.reachable(
        &selected_ids,
        dev,
        &[target.target_cfg(), host.target_cfg()],
    );
    let packages = deps::load_packages(session, &graph, &needed)?;
    let request = FeatureRequest {
        members: &selected_ids,
        cli,
        dev,
        target: target.target_cfg(),
        host: host.target_cfg(),
    };
    let activation =
        resolve::resolve_features(resolved, &packages, &request).map_err(Failure::new)?;

    let mut tree = Graph {
        resolved,
        packages: &packages,
        activation: &activation,
        by_context: HashMap::new(),
        edges_shown: edges,
        split_kinds: !specific.is_empty(),
        nodes: Vec::new(),
        index: HashMap::new(),
        edges: Vec::new(),
        dep_names: HashMap::new(),
        cli_features: HashSet::new(),
    };
    tree.by_context = tree
        .activation
        .packages()
        .map(|active| ((&active.id, active.context), active))
        .collect();
    let mut by_name = selected.clone();
    by_name.sort_by(|&a, &b| {
        resolved.packages()[a]
            .id
            .name
            .cmp(&resolved.packages()[b].id.name)
    });
    for member in by_name {
        let node = tree.add_pkg(member, Context::Target);
        if edges.features {
            tree.add_cli_features(node, cli, &selected_ids);
        }
    }
    if edges.features {
        tree.add_internal_features();
    }

    let mut root_nodes = tree.nodes_of(&roots);
    if args.duplicates {
        let within = tree.reachable(&root_nodes);
        tree.retain(&within);
        root_nodes = tree.duplicates(&within);
    }
    if !invert.is_empty() || args.duplicates {
        tree.invert();
    }
    if root_nodes.is_empty() {
        session.shell.warning(
            "nothing to print.\n\nTo find dependencies that require specific target platforms, \
             try to use option `--target all` first, and then narrow your search scope \
             accordingly.",
        );
        return Ok(ExitCode::SUCCESS);
    }
    let mut printer = Printer {
        graph: &tree,
        registries: graph.registry.options(),
        format,
        symbols,
        prefix,
        no_dedupe: args.no_dedupe,
        max_depth,
        members_only,
        prune,
        out: String::new(),
    };
    let mut visited = HashSet::new();
    for (i, &root) in root_nodes.iter().enumerate() {
        if i != 0 {
            printer.out.push('\n');
        }
        printer.node(root, &mut visited, &mut Vec::new(), &mut Vec::new());
    }
    // A closed pipe (`ship tree | head`) is not an error.
    let _ = std::io::stdout().write_all(printer.out.as_bytes());
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_kinds() {
        let parse =
            |kinds: &[&str]| Edges::parse(&kinds.iter().map(|k| k.to_string()).collect::<Vec<_>>());
        assert_eq!(parse(&[]).unwrap().kinds, [true; 3]);
        assert_eq!(parse(&["normal"]).unwrap().kinds, [true, false, false]);
        assert_eq!(parse(&["no-dev"]).unwrap().kinds, [true, true, false]);
        assert_eq!(parse(&["all"]).unwrap().kinds, [true; 3]);
        let features = parse(&["features"]).unwrap();
        assert!(features.features && features.kinds == [true; 3]);
        let features = parse(&["features", "normal"]).unwrap();
        assert!(features.features && features.kinds == [true, false, false]);
        let no_proc_macro = parse(&["no-proc-macro"]).unwrap();
        assert!(no_proc_macro.no_proc_macro && no_proc_macro.kinds == [true; 3]);
        assert!(parse(&["no-dev", "normal"]).is_err());
        assert!(
            parse(&["nope"])
                .unwrap_err()
                .starts_with("unknown edge kind `nope`")
        );
    }

    #[test]
    fn formats() {
        assert_eq!(
            parse_format("{p} [{f}] {{x}}").unwrap(),
            [
                Chunk::Package,
                Chunk::Raw(" [".into()),
                Chunk::Features,
                Chunk::Raw("] {x}".into()),
            ]
        );
        assert!(
            parse_format("{nope}")
                .unwrap_err()
                .contains("unsupported pattern `nope`")
        );
        assert!(parse_format("{p").is_err());
    }
}
