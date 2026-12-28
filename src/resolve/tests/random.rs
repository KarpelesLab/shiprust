//! Small random registries: what the resolver answers is checked against
//! the rules, and against a solver that tries everything.

use super::*;
use crate::semver::{Version, VersionReq};

/// xorshift64*: the same registries on every run.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545f4914f6cdd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() >> 33) as usize % n
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }
}

const VERSIONS: &[&str] = &[
    "0.1.0", "0.1.1", "0.2.0", "1.0.0", "1.1.0", "1.2.0", "2.0.0", "2.1.0",
];
const REQS: &[&str] = &[
    "0.1",
    "0.2",
    "=0.1.0",
    "1",
    "1.1",
    "~1.0",
    "=1.1.0",
    "2",
    "=2.0.0",
    ">=1",
    ">=1.1, <2.1",
    "*",
    "<1.2",
    ">=0.2",
];

/// A registry of `count` packages; a package depends on later ones only,
/// so that there is no cycle. Returns the requirements of the root too.
fn generate(random: &mut Random, count: usize) -> (Vec<Crate>, Vec<(String, String)>) {
    let mut crates = Vec::new();
    for package in 0..count {
        let name = format!("p{package}");
        let mut versions: Vec<&str> = VERSIONS
            .iter()
            .copied()
            .filter(|_| random.below(5) < 2)
            .collect();
        if versions.is_empty() {
            versions.push(random.pick(VERSIONS));
        }
        for version in versions {
            let mut published = krate(&name, version);
            if random.below(12) == 0 {
                published = published.yanked();
            }
            for other in package + 1..count {
                if random.below(5) < 2 {
                    published = published.dep(dep(&format!("p{other}"), random.pick(REQS)));
                }
            }
            crates.push(published);
        }
    }
    let mut root = Vec::new();
    for package in 0..count {
        if package == 0 || random.below(3) == 0 {
            root.push((format!("p{package}"), random.pick(REQS).to_string()));
        }
    }
    (crates, root)
}

type Chosen = Vec<(String, Version)>;

/// Tries every candidate of every requirement, in the order they come.
fn brute_force(crates: &[Crate], pending: &mut Vec<(String, String)>, chosen: &mut Chosen) -> bool {
    let Some((name, req)) = pending.pop() else {
        return true;
    };
    let req_parsed = VersionReq::parse(&req).unwrap();
    for candidate in crates.iter().filter(|c| c.name == name && !c.yanked) {
        let version = Version::parse(&candidate.version).unwrap();
        if !req_parsed.matches(&version) {
            continue;
        }
        let same = chosen.iter().any(|(n, v)| *n == name && *v == version);
        let clash = chosen
            .iter()
            .any(|(n, v)| *n == name && *v != version && v.compat() == version.compat());
        if clash {
            continue;
        }
        let mark = pending.len();
        if !same {
            chosen.push((name.clone(), version));
            pending.extend(
                candidate
                    .deps
                    .iter()
                    .map(|d| (d.name.clone(), d.req.clone())),
            );
        }
        if brute_force(crates, pending, chosen) {
            return true;
        }
        pending.truncate(mark);
        if !same {
            chosen.pop();
        }
    }
    pending.push((name, req));
    false
}

/// The rules a resolution must respect, checked on the result alone.
fn check_rules(resolved: &Resolve, crates: &[Crate]) {
    let mut ranges = HashSet::new();
    for package in resolved.packages() {
        let version = package.id.version.clone();
        assert!(
            ranges.insert((package.id.name.clone(), version.compat())),
            "two compatible versions of {}",
            package.id.name
        );
        if package.id.source.is_some() {
            let published = crates
                .iter()
                .find(|c| c.name == package.id.name && c.version == package.id.version.to_string())
                .expect("a published version");
            assert!(!published.yanked, "{} is yanked", package.id);
            assert_eq!(package.summary.checksum.as_ref(), Some(&published.checksum));
        }
        // Every dependency has one edge, to a version it accepts.
        for (index, dep) in package.summary.deps.iter().enumerate() {
            let edges: Vec<&ResolvedDep> = package
                .deps
                .iter()
                .filter(|edge| edge.decls.contains(&index))
                .collect();
            assert_eq!(edges.len(), 1, "{} of {}", dep.name, package.id);
            let target = &resolved.packages()[edges[0].pkg];
            assert_eq!(target.id.name, dep.package);
            let version = target.id.version.clone();
            assert!(
                dep.req.as_ref().is_none_or(|req| req.matches(&version)),
                "{} of {} got {}",
                dep.name,
                package.id,
                version
            );
        }
    }
    // Nothing that is not needed.
    let all: Vec<PackageId> = resolved.packages().iter().map(|p| p.id.clone()).collect();
    let cfg = CfgSet::from_rustc("unix\n").unwrap();
    let platform = TargetCfg {
        triple: "x86_64-unknown-linux-gnu",
        cfg: &cfg,
    };
    let reachable = resolved.reachable(&resolved.default_members(), true, &[platform]);
    assert_eq!(reachable.len(), all.len());
}

#[test]
fn random_registries() {
    let mut random = Random(0x9e3779b97f4a7c15);
    let (mut solved, mut unsolvable) = (0, 0);
    for case in 0..400 {
        let (crates, root) = generate(&mut random, 3 + case % 5);
        let deps: Vec<String> = root.iter().map(|(n, r)| format!("{n} = \"{r}\"")).collect();
        let mut world = World::with_root(&format!("random-{case}"), &deps.join("\n"));
        world.crates = crates.clone();
        let describe = || {
            let lines: Vec<String> = crates.iter().map(Crate::line).collect();
            format!("case {case}\nroot: {deps:?}\n{}", lines.join("\n"))
        };
        let mut pending: Vec<(String, String)> = root.clone();
        let expected = brute_force(&crates, &mut pending, &mut Vec::new());
        match world.resolve() {
            Ok(resolved) => {
                assert!(expected, "a solution where there is none\n{}", describe());
                check_rules(&resolved, &crates);
                solved += 1;
                // With its own lock file, the same answer and no query.
                world.queried();
                let again = world.ok();
                assert_eq!(again.lock_status(), LockStatus::Unchanged, "{}", describe());
                assert_eq!(again.lock_text(), resolved.lock_text());
                assert!(world.queried().is_empty(), "{}", describe());
            }
            Err(ResolveError::Conflict(message)) => {
                assert!(!expected, "no solution found: {message}\n{}", describe());
                unsolvable += 1;
            }
            Err(other) => panic!("{other}\n{}", describe()),
        }
    }
    // The generator makes both kinds.
    assert!(
        solved > 50 && unsolvable > 50,
        "{solved} solved, {unsolvable} not"
    );
}
