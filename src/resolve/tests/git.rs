//! Git dependencies. Offline: the repositories are made here with the
//! helpers of the git module's tests and read over `file://`. The check
//! against cargo is `#[ignore]`d: it uses the network and runs cargo.

use super::*;
use crate::git::tests::{Item, Origin};
use crate::git::{self, Cache};

/// A world whose git dependencies are fetched into `cache` under the
/// scratch directory.
struct GitWorld {
    world: World,
    cache: &'static str,
    offline: bool,
}

impl GitWorld {
    fn new(tag: &str) -> GitWorld {
        GitWorld {
            world: World::new(tag),
            cache: "cache",
            offline: false,
        }
    }

    fn sources(&self) -> Sources<'static> {
        let mut sources = Sources::new();
        sources.add(Box::new(MemorySource::new(
            &self.world.crates,
            self.world.shared.clone(),
        )));
        let options = git::Options {
            offline: self.offline,
            quiet: true,
        };
        let cache = Cache::at(self.world.temp.dir(self.cache));
        sources.enable_git(Some(cache), options);
        sources
    }

    fn resolve(&mut self) -> Result<Resolve, ResolveError> {
        let ws = self.world.workspace();
        let mut sources = self.sources();
        let resolved = resolve(
            &ws,
            self.world.lock.as_deref(),
            &mut sources,
            &self.world.options,
            &mut |_| {},
        )?;
        self.world.lock = Some(resolved.lock_text().to_string());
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

    fn origin(&self, name: &str) -> Origin {
        Origin::new(self.world.temp.dir(&format!("repos/{name}")))
    }
}

/// The files of a package with a library.
fn files<'a>(dir: &str, manifest: &'a str) -> Vec<(String, Item<'a>)> {
    let at = |file: &str| match dir {
        "" => file.to_string(),
        dir => format!("{dir}/{file}"),
    };
    vec![
        (at("Cargo.toml"), Item::File(manifest)),
        (at("src/lib.rs"), Item::File("")),
    ]
}

fn commit(
    origin: &Origin,
    files: &[(String, Item<'_>)],
    parents: &[puregit::oid::ObjectId],
) -> String {
    let borrowed: Vec<(&str, Item<'_>)> = files
        .iter()
        .map(|(path, item)| {
            let item = match item {
                Item::File(text) => Item::File(text),
                _ => unreachable!("only files"),
            };
            (path.as_str(), item)
        })
        .collect();
    let id = origin.commit(&borrowed, parents);
    id.to_hex()
}

fn oid(hex: &str) -> puregit::oid::ObjectId {
    puregit::oid::ObjectId::from_hex(puregit::oid::HashAlgo::Sha1, hex).unwrap()
}

/// A repository holding the package `sample`: 1.0.0 (tag `v1`), then 2.0.0
/// (the default branch `main`), then 3.0.0 (branch `dev`). Returns the
/// three commits.
fn sample(origin: &Origin) -> [String; 3] {
    let v = |version: &str| manifest("sample", version, "");
    let (m1, m2, m3) = (v("1.0.0"), v("2.0.0"), v("3.0.0"));
    let c1 = commit(origin, &files("", &m1), &[]);
    let c2 = commit(origin, &files("", &m2), &[oid(&c1)]);
    let c3 = commit(origin, &files("", &m3), &[oid(&c2)]);
    origin.set("refs/heads/main", oid(&c2));
    origin.set("refs/heads/dev", oid(&c3));
    origin.set("refs/tags/v1", oid(&c1));
    [c1, c2, c3]
}

/// The `source` lines of the git packages of a lock file, sorted.
fn git_sources(lock: &str) -> Vec<String> {
    let mut lines: Vec<String> = lock
        .lines()
        .filter_map(|line| line.strip_prefix("source = \"git+"))
        .map(|rest| rest.trim_end_matches('"').to_string())
        .collect();
    lines.sort();
    lines
}

fn package<'r>(resolved: &'r Resolve, name: &str) -> &'r ResolvedPackage {
    let mut named = resolved.packages().iter().filter(|p| p.id.name == name);
    let package = named.next().unwrap_or_else(|| panic!("no package {name}"));
    assert!(named.next().is_none(), "several packages named {name}");
    package
}

fn precise(resolved: &Resolve, name: &str) -> String {
    let source = package(resolved, name).id.source.clone().unwrap();
    source.precise.unwrap()
}

#[test]
fn a_tag_a_branch_a_revision_and_the_default_branch() {
    let mut w = GitWorld::new("git-refs");
    let origin = w.origin("sample");
    let [c1, c2, c3] = sample(&origin);
    let url = origin.url();
    w.world.root(&format!(
        "by_tag = {{ package = \"sample\", git = \"{url}\", tag = \"v1\" }}\n\
         by_branch = {{ package = \"sample\", git = \"{url}\", branch = \"dev\" }}\n\
         by_rev = {{ package = \"sample\", git = \"{url}\", rev = \"{c1}\" }}\n\
         by_default = {{ package = \"sample\", git = \"{url}\" }}\n",
    ));
    let resolved = w.ok();
    assert_eq!(
        versions(&resolved),
        [
            "root 0.1.0",
            "sample 1.0.0",
            "sample 1.0.0",
            "sample 2.0.0",
            "sample 3.0.0"
        ]
    );
    // As cargo writes them: the URL of the manifest, the reference, the
    // commit; and no checksum.
    let lock = resolved.lock_text();
    let mut expected = vec![
        format!("{url}?tag=v1#{c1}"),
        format!("{url}?branch=dev#{c3}"),
        format!("{url}?rev={c1}#{c1}"),
        format!("{url}#{c2}"),
    ];
    expected.sort();
    assert_eq!(git_sources(lock), expected, "{lock}");
    assert!(!lock.contains("checksum"), "{lock}");
    // The dependencies of the root name each by its source, without the
    // commit, where the version does not tell them apart.
    assert!(
        lock.contains(&format!(" \"sample 1.0.0 (git+{url}?tag=v1)\",\n")),
        "{lock}"
    );
    assert!(lock.contains(" \"sample 2.0.0\",\n"), "{lock}");
    assert_eq!(Lockfile::parse(lock).unwrap().encode(), lock);

    // Git packages are not members and have no manifest of their own in
    // the graph; their location is the source without the commit.
    for package in resolved.packages().iter().filter(|p| p.id.name == "sample") {
        assert!(!package.member && package.manifest.is_none());
        let source = package.id.source.as_ref().unwrap();
        assert!(source.is_git() && source.precise.is_some());
        assert_eq!(
            package.summary.location,
            Location::Remote(source.without_precise())
        );
        assert_eq!(package.summary.checksum, None);
    }
}

#[test]
fn a_locked_commit_is_kept_and_needs_no_fetch() {
    let mut w = GitWorld::new("git-lock");
    let origin = w.origin("sample");
    let [_, c2, c3] = sample(&origin);
    let url = origin.url();
    w.world.root(&format!(
        "sample = {{ git = \"{url}\", branch = \"main\" }}\n"
    ));
    let first = w.ok();
    assert_eq!(first.lock_status(), LockStatus::Created);
    assert_eq!(precise(&first, "sample"), c2);

    // The branch moves on: the lock file keeps its commit.
    origin.set("refs/heads/main", oid(&c3));
    let second = w.ok();
    assert_eq!(second.lock_status(), LockStatus::Unchanged);
    assert_eq!(second.lock_text(), first.lock_text());
    assert_eq!(second.lock_changes(), (&[][..], &[][..]));

    // The repository is gone: the checkout is all a locked commit needs,
    // online, offline and with `--locked`.
    let away = w.world.temp.dir("repos/away");
    fs::rename(&origin.dir, &away).unwrap();
    assert_eq!(w.ok().lock_text(), first.lock_text());
    w.offline = true;
    w.world.options.locked = true;
    let third = w.ok();
    assert_eq!(third.lock_status(), LockStatus::Unchanged);
    assert_eq!(versions(&third), ["root 0.1.0", "sample 2.0.0"]);
    w.offline = false;
    w.world.options.locked = false;

    // Without the lock file the repository is asked, and it is not there.
    let lock = w.world.lock.take();
    let error = w.err();
    assert!(error.contains("is not a git repository"), "{error}");
    fs::rename(&away, &origin.dir).unwrap();

    // Another machine, with the lock file: the locked commit is fetched,
    // not the one the branch names now.
    w.world.lock = lock;
    w.cache = "cache2";
    let fourth = w.ok();
    assert_eq!(fourth.lock_status(), LockStatus::Unchanged);
    assert_eq!(precise(&fourth, "sample"), c2);
    let checkouts = w.world.temp.dir("cache2/checkouts");
    let repo = fs::read_dir(&checkouts).unwrap().next().unwrap().unwrap();
    assert!(repo.path().join(&c2).is_dir());
    assert!(!repo.path().join(&c3).exists());

    // And without it, the branch as it is now.
    w.world.lock = None;
    let fifth = w.ok();
    assert_eq!(precise(&fifth, "sample"), c3);
    assert_eq!(versions(&fifth), ["root 0.1.0", "sample 3.0.0"]);
}

#[test]
fn a_changed_reference_is_resolved_again() {
    let mut w = GitWorld::new("git-changed");
    let origin = w.origin("sample");
    let [c1, c2, c3] = sample(&origin);
    let url = origin.url();
    w.world.root(&format!(
        "sample = {{ git = \"{url}\", branch = \"main\" }}\n"
    ));
    assert_eq!(precise(&w.ok(), "sample"), c2);

    w.world.root(&format!(
        "sample = {{ git = \"{url}\", branch = \"dev\" }}\n"
    ));
    let resolved = w.ok();
    assert_eq!(resolved.lock_status(), LockStatus::Updated);
    assert_eq!(precise(&resolved, "sample"), c3);
    assert_eq!(
        git_sources(resolved.lock_text()),
        [format!("{url}?branch=dev#{c3}")]
    );
    let (added, removed) = resolved.lock_changes();
    assert_eq!((added.len(), removed.len()), (1, 1));
    assert_eq!(
        removed[0].source.as_ref().unwrap().precise,
        Some(c2.clone())
    );

    // `--locked` refuses the change.
    w.world
        .root(&format!("sample = {{ git = \"{url}\", tag = \"v1\" }}\n"));
    w.world.options.locked = true;
    let error = w.err();
    assert!(error.contains("cannot update the lock file"), "{error}");
    w.world.options.locked = false;
    assert_eq!(precise(&w.ok(), "sample"), c1);

    // A requirement the locked version does not meet moves the source to
    // what its reference names now.
    w.world.root(&format!(
        "sample = {{ git = \"{url}\", branch = \"main\" }}\n"
    ));
    assert_eq!(precise(&w.ok(), "sample"), c2);
    origin.set("refs/heads/main", oid(&c3));
    assert_eq!(precise(&w.ok(), "sample"), c2);
    w.world.root(&format!(
        "sample = {{ git = \"{url}\", branch = \"main\", version = \"3\" }}\n"
    ));
    let resolved = w.ok();
    assert_eq!(precise(&resolved, "sample"), c3);
    assert_eq!(versions(&resolved), ["root 0.1.0", "sample 3.0.0"]);
}

/// A repository that is a workspace: `alpha` (in `crates/alpha`) depends on
/// `beta` by path and inherits from the workspace; `beta` depends on
/// `hidden`, which the search does not reach; `mac` is a procedural macro.
fn workspace_repo(origin: &Origin, beta_deps: &str) -> String {
    let root = "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n\
                [workspace.package]\nversion = \"0.4.0\"\nedition = \"2021\"\n\
                [workspace.dependencies]\nbeta = { path = \"crates/beta\", version = \"0.2\" }\n";
    let alpha = "[package]\nname = \"alpha\"\nversion.workspace = true\n\
                 edition.workspace = true\n\
                 [dependencies]\nbeta = { workspace = true, features = [\"extra\"] }\n\
                 mac = { path = \"../mac\" }\n\
                 [dev-dependencies]\nnowhere = { path = \"../../../nowhere\" }\n";
    let beta = manifest(
        "beta",
        "0.2.1",
        &format!(
            "[features]\nextra = []\n[dependencies]\nhidden = {{ path = \"../../.hidden/hidden\" }}\n{beta_deps}"
        ),
    );
    let hidden = manifest("hidden", "0.0.1", "");
    let mac = manifest("mac", "0.1.0", "[lib]\nproc-macro = true\n");
    let mut all = vec![("Cargo.toml".to_string(), Item::File(root))];
    all.extend(files("crates/alpha", alpha));
    all.extend(files("crates/beta", &beta));
    all.extend(files(".hidden/hidden", &hidden));
    all.extend(files("crates/mac", &mac));
    let id = commit(origin, &all, &[]);
    origin.set("refs/heads/main", oid(&id));
    id
}

#[test]
fn packages_of_one_repository_and_their_path_dependencies() {
    let mut w = GitWorld::new("git-workspace");
    let origin = w.origin("multi");
    let id = workspace_repo(&origin, "");
    let url = origin.url();
    // Two dependencies on the repository: one commit.
    w.world.root(&format!(
        "alpha = {{ git = \"{url}\" }}\nmac = {{ git = \"{url}\" }}\n"
    ));
    let resolved = w.ok();
    assert_eq!(
        versions(&resolved),
        [
            "alpha 0.4.0",
            "beta 0.2.1",
            "hidden 0.0.1",
            "mac 0.1.0",
            "root 0.1.0"
        ]
    );
    // The path dependencies are packages of the same source.
    let source = format!("{url}#{id}");
    assert_eq!(git_sources(resolved.lock_text()), vec![source.clone(); 4]);
    assert_eq!(deps_of(&resolved, "alpha"), ["beta 0.2.1", "mac 0.1.0"]);
    assert_eq!(deps_of(&resolved, "beta"), ["hidden 0.0.1"]);
    assert_eq!(deps_of(&resolved, "root"), ["alpha 0.4.0", "mac 0.1.0"]);
    let beta = package(&resolved, "beta");
    assert!(beta.features.contains("extra"));
    let expected = "[[package]]\nname = \"alpha\"\nversion = \"0.4.0\"\n".to_string()
        + &format!("source = \"git+{source}\"\ndependencies = [\n \"beta\",\n \"mac\",\n]\n");
    assert!(
        resolved.lock_text().contains(&expected),
        "{}",
        resolved.lock_text()
    );

    // With the lock file: the same, and nothing is asked of the repository.
    fs::rename(&origin.dir, w.world.temp.dir("repos/away")).unwrap();
    let again = w.ok();
    assert_eq!(again.lock_status(), LockStatus::Unchanged);

    // The code: the directory of each package in the checkout.
    let linux = CfgSet::from_rustc("unix\ntarget_os=\"linux\"\n").unwrap();
    let linux = TargetCfg {
        triple: "x86_64-unknown-linux-gnu",
        cfg: &linux,
    };
    let members = again.default_members();
    let needed = again.reachable(&members, false, &[linux]);
    assert_eq!(needed.len(), 5);
    let mut sources = w.sources();
    let set = load_packages(&again, &needed, &mut sources, &mut |_| {}).unwrap();
    assert_eq!(set.len(), 5);
    let checkout = Cache::at(w.world.temp.dir("cache"))
        .cached(&url, &id)
        .expect("checked out");
    let dir = |name: &str| set.get(&package(&again, name).id).unwrap().dir.clone();
    assert_eq!(dir("alpha"), checkout.join("crates/alpha"));
    assert_eq!(dir("beta"), checkout.join("crates/beta"));
    assert_eq!(dir("hidden"), checkout.join(".hidden/hidden"));
    assert_eq!(dir("root"), w.world.temp.dir(""));
    // What the workspace of the repository gives its members is there.
    let alpha = set.get(&package(&again, "alpha").id).unwrap();
    assert_eq!(alpha.version, "0.4.0");
    assert!(set.is_proc_macro(&package(&again, "mac").id));

    // Features: like registry packages.
    let cli = CliFeatures::default();
    let request = FeatureRequest {
        members: &members,
        cli: &cli,
        dev: false,
        target: linux,
        host: linux,
    };
    let build = resolve_features(&again, &set, &request).unwrap();
    let units: Vec<String> = build
        .packages()
        .map(|p| format!("{} {:?}", p.id.name, p.context))
        .collect();
    assert_eq!(
        units,
        [
            "alpha Target",
            "beta Target",
            "hidden Target",
            "mac Host",
            "root Target"
        ]
    );
}

#[test]
fn a_git_package_depends_on_registry_and_git_packages() {
    let mut w = GitWorld::new("git-registry");
    let sample_origin = w.origin("sample");
    let [_, c2, _] = sample(&sample_origin);
    let sample_url = sample_origin.url();
    let origin = w.origin("multi");
    let id = workspace_repo(
        &origin,
        &format!("reg = \"1\"\nsample = {{ git = \"{sample_url}\", branch = \"main\" }}\n"),
    );
    let url = origin.url();
    w.world
        .publish(krate("reg", "1.0.0").dep(dep("leaf", "1")))
        .publish(krate("reg", "1.2.0").dep(dep("leaf", "1")))
        .publish(krate("leaf", "1.0.0"))
        // Not the git package of that name.
        .publish(krate("beta", "0.2.5"));
    w.world.root(&format!(
        "beta = {{ git = \"{url}\", branch = \"main\", version = \"0.2\" }}\n"
    ));
    let resolved = w.ok();
    assert_eq!(
        versions(&resolved),
        [
            "beta 0.2.1",
            "hidden 0.0.1",
            "leaf 1.0.0",
            "reg 1.2.0",
            "root 0.1.0",
            "sample 2.0.0"
        ]
    );
    assert_eq!(
        deps_of(&resolved, "beta"),
        ["hidden 0.0.1", "reg 1.2.0", "sample 2.0.0"]
    );
    assert_eq!(
        git_sources(resolved.lock_text()),
        [
            format!("{url}?branch=main#{id}"),
            format!("{url}?branch=main#{id}"),
            format!("{sample_url}?branch=main#{c2}"),
        ]
    );
    assert!(
        package(&resolved, "reg")
            .id
            .source
            .as_ref()
            .unwrap()
            .is_registry()
    );
    assert_eq!(w.world.queried(), ["leaf", "reg"]);

    // With the lock file nobody is asked, and a newer `reg` changes
    // nothing.
    w.world.publish(krate("reg", "1.3.0"));
    let again = w.ok();
    assert_eq!(again.lock_status(), LockStatus::Unchanged);
    assert_eq!(w.world.queried(), Vec::<String>::new());
}

#[test]
fn errors_name_the_package_the_version_and_the_repository() {
    let mut w = GitWorld::new("git-errors");
    let origin = w.origin("sample");
    let [_, c2, _] = sample(&origin);
    let url = origin.url();

    // A requirement the package of the repository does not meet.
    w.world.root(&format!(
        "sample = {{ git = \"{url}\", version = \"1.5\" }}\n"
    ));
    let error = w.err();
    assert!(
        error.starts_with(
            "failed to select a version for the requirement `sample = \"^1.5\"`\n\
             candidate versions found which didn't match: 2.0.0\n"
        ),
        "{error}"
    );
    assert!(
        error.contains(&format!("location searched: Git repository {url}\n")),
        "{error}"
    );
    assert!(
        error.contains("required by package `root v0.1.0"),
        "{error}"
    );

    // A package the repository does not have.
    w.world
        .root(&format!("other = {{ git = \"{url}\", tag = \"v1\" }}\n"));
    let error = w.err();
    assert!(
        error.starts_with(&format!(
            "no matching package named `other` found\nlocation searched: Git repository {url}?tag=v1\n"
        )),
        "{error}"
    );

    // A reference it does not have, a repository that is not there.
    w.world.root(&format!(
        "sample = {{ git = \"{url}\", branch = \"nope\" }}\n"
    ));
    let error = w.err();
    assert!(
        error.starts_with("failed to get `sample` as a dependency of package `root v0.1.0 ("),
        "{error}"
    );
    assert!(
        error.ends_with(&format!(
            ")`\n\nCaused by:\n  failed to load source for dependency `sample`\n\n\
             Caused by:\n  unable to update {url}?branch=nope\n\n\
             Caused by:\n  the repository has no branch `nope`"
        )),
        "{error}"
    );
    w.world
        .root("sample = { git = \"ssh://git@example.com/a/b\" }\n");
    let error = w.err();
    assert!(
        error.contains("cannot run `no-ssh-in-unit-tests`"),
        "{error}"
    );

    // A manifest in the repository that cannot be used.
    let broken = w.origin("broken");
    let bad = commit(
        &broken,
        &files("", "[package]\nname = \"broken\"\nversion = 1\n"),
        &[],
    );
    broken.set("refs/heads/main", oid(&bad));
    w.world
        .root(&format!("broken = {{ git = \"{}\" }}\n", broken.url()));
    let error = w.err();
    assert!(
        error.starts_with("failed to get `broken` as a dependency of package `root v0.1.0"),
        "{error}"
    );

    // Offline: what the cache lacks is named; what it has resolves.
    w.offline = true;
    w.cache = "empty";
    w.world.root(&format!(
        "sample = {{ git = \"{url}\", branch = \"main\" }}\n"
    ));
    let error = w.err();
    assert!(error.starts_with("ship is offline"), "{error}");
    assert!(
        error.contains(&format!("the branch `main` of the git repository {url}")),
        "{error}"
    );
    w.offline = false;
    let online = w.ok();
    w.offline = true;
    assert_eq!(w.ok().lock_text(), online.lock_text());
    // The reference, as it was last seen, also without the lock file.
    w.world.lock = None;
    assert_eq!(w.ok().lock_text(), online.lock_text());
    // A locked commit that is nowhere.
    let lock = online.lock_text().replace(&c2, &"0".repeat(40));
    w.world.lock = Some(lock);
    let error = w.err();
    assert!(
        error.contains(&format!(
            "commit {} of the git repository {url}",
            "0".repeat(40)
        )),
        "{error}"
    );
}

/// `repo`, `repo.git` and `repo/` are one repository, as in cargo: one
/// package, fetched once, under the URL written first; then the URL the
/// lock file has, however the manifest spells it later.
#[test]
fn spellings_of_one_repository_are_one_source() {
    let mut w = GitWorld::new("git-spellings");
    let origin = w.origin("sample");
    let [_, c2, _] = sample(&origin);
    let url = origin.url();
    let two = |first: &str, second: &str| {
        format!(
            "sample = {{ git = \"{first}\" }}\n\
             again = {{ package = \"sample\", git = \"{second}\" }}\n"
        )
    };
    // The second spelling (dependencies go by name: `again` is first) is
    // of a directory that is not there: were it fetched, resolving would
    // fail.
    w.world.root(&two(&format!("{url}.git/"), &url));
    let first = w.ok();
    assert_eq!(versions(&first), ["root 0.1.0", "sample 2.0.0"]);
    assert_eq!(git_sources(first.lock_text()), [format!("{url}#{c2}")]);

    // The manifest now spells both the other way: the lock file holds.
    w.world.root(&two(&format!("{url}/"), &format!("{url}/")));
    let second = w.ok();
    assert_eq!(second.lock_status(), LockStatus::Unchanged);
    assert_eq!(second.lock_text(), first.lock_text());
}

/// `ship update --precise` with what is not a full commit id: the start
/// of one, a tag; and what names nothing or several commits.
#[test]
fn precise_takes_a_short_commit_id() {
    let mut w = GitWorld::new("git-precise");
    let origin = w.origin("sample");
    let [c1, c2, c3] = sample(&origin);
    let url = origin.url();
    w.world.root(&format!("sample = {{ git = \"{url}\" }}\n"));
    let first = w.ok();
    assert_eq!(precise(&first, "sample"), c2);
    let id = package(&first, "sample").id.clone();
    let to = |w: &mut GitWorld, text: &str| {
        w.world.options.unlock = Unlock::Packages {
            ids: vec![id.clone()],
            recursive: false,
            precise: Some(text.to_string()),
        };
        let result = w.resolve();
        w.world.options.unlock = Unlock::Nothing;
        result
    };
    let moved = to(&mut w, &c3[..7]).unwrap();
    assert_eq!(precise(&moved, "sample"), c3);
    // The source is still the default branch.
    assert_eq!(git_sources(moved.lock_text()), [format!("{url}#{c3}")]);
    let moved = to(&mut w, &c1[..9].to_uppercase()).unwrap();
    assert_eq!(precise(&moved, "sample"), c1);
    let moved = to(&mut w, &c2).unwrap();
    assert_eq!(precise(&moved, "sample"), c2);
    let moved = to(&mut w, "v1").unwrap();
    assert_eq!(precise(&moved, "sample"), c1);
    // And it stays there.
    assert_eq!(precise(&w.ok(), "sample"), c1);

    let error = to(&mut w, "0123abc").unwrap_err().to_string();
    assert!(
        error.ends_with(&format!(
            "failed to load source for dependency `sample`\n\n\
             Caused by:\n  unable to update {url}#0123abc\n\n\
             Caused by:\n  the repository has no revision `0123abc`"
        )),
        "{error}"
    );

    // Commits until two start with the same four digits.
    let mut seen: HashMap<String, String> = HashMap::new();
    let mut parent = oid(&c3);
    let short = loop {
        let files = files("", "[package]\nname = \"sample\"\nversion = \"4.0.0\"\n");
        parent = oid(&commit(&origin, &files, &[parent]));
        let hex = parent.to_hex();
        if seen.insert(hex[..4].to_string(), hex.clone()).is_some() {
            break hex[..4].to_string();
        }
    };
    origin.set("refs/heads/dev", parent);
    let error = to(&mut w, &short).unwrap_err().to_string();
    assert!(
        error.ends_with(&format!(
            "unable to update {url}#{short}\n\n\
             Caused by:\n  short object ID {short} is ambiguous: several commits start so"
        )),
        "{error}"
    );
}

#[test]
fn urls_are_written_as_cargo_writes_them() {
    let id = |url: &str| git_source::source_id(url, git::GitReference::DefaultBranch).url;
    assert_eq!(
        id("https://github.com/rust-lang/cfg-if"),
        "https://github.com/rust-lang/cfg-if"
    );
    assert_eq!(
        id("HTTPS://GitHub.com:443/Owner/Repo.git/"),
        "https://github.com/Owner/Repo.git/"
    );
    assert_eq!(id("http://Example.com:80"), "http://example.com/");
    assert_eq!(
        id("https://user@Example.com:8443/a?b"),
        "https://user@example.com:8443/a?b"
    );
    assert_eq!(id("file:///Srv/Git/x"), "file:///Srv/Git/x");
    assert_eq!(id("ssh://git@Host/a"), "ssh://git@Host/a");
}

/// The lock file ship writes against the one `cargo generate-lockfile`
/// writes, for a workspace depending on public repositories by tag, by
/// branch, by revision and by default branch, one of them a workspace with
/// path dependencies between its packages. Run by hand, with a scratch
/// `CARGO_HOME` (both caches go there):
///
/// ```text
/// CARGO_HOME=<scratch> SHIP_GIT_ORACLE=<empty scratch dir> \
///     cargo test --bin ship resolve::tests::git::the_lock_file_is_cargos -- --ignored --nocapture
/// ```
#[test]
#[ignore = "uses the network and runs cargo"]
fn the_lock_file_is_cargos() {
    let dir = PathBuf::from(std::env::var("SHIP_GIT_ORACLE").expect("SHIP_GIT_ORACLE"));
    assert!(
        std::env::var_os("CARGO_HOME").is_some(),
        "set CARGO_HOME to a scratch directory"
    );
    let cfg_if = "https://github.com/rust-lang/cfg-if";
    let thiserror = "https://github.com/dtolnay/thiserror";
    let deps = format!(
        "cfg_tag = {{ package = \"cfg-if\", git = \"{cfg_if}\", tag = \"v1.0.4\" }}\n\
         cfg_old = {{ package = \"cfg-if\", git = \"{cfg_if}\", tag = \"1.0.0\", version = \"=1.0.0\" }}\n\
         cfg_branch = {{ package = \"cfg-if\", git = \"{cfg_if}\", branch = \"main\" }}\n\
         cfg_rev = {{ package = \"cfg-if\", git = \"{cfg_if}\", rev = \"5206f545fb32e5d2d2ff78f10c14d3933b7faf26\" }}\n\
         cfg_default = {{ package = \"cfg-if\", git = \"{cfg_if}.git\" }}\n\
         thiserror = {{ git = \"{thiserror}\", tag = \"2.0.12\" }}\n\
         thiserror-impl = {{ git = \"{thiserror}\", tag = \"2.0.12\" }}\n\
         te_master = {{ package = \"thiserror\", git = \"{thiserror}\", branch = \"master\" }}\n"
    );
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("src/lib.rs"), "").unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        manifest("oracle", "0.1.0", &format!("[dependencies]\n{deps}")),
    )
    .unwrap();
    let _ = fs::remove_file(dir.join("Cargo.lock"));

    let ws = Workspace::load(&dir, None).unwrap();
    let cfg = crate::config::Config::load(&dir);
    let registry = Registry::new(&cfg).unwrap();
    let options = ResolveOptions::default();
    let resolve_now = |previous: Option<&str>| {
        let mut sources = Sources::with_registry(&registry);
        resolve(&ws, previous, &mut sources, &options, &mut |_| {})
            .unwrap_or_else(|e| panic!("{e}"))
    };
    let ours = resolve_now(None);

    let status = std::process::Command::new("cargo")
        .arg("generate-lockfile")
        .current_dir(&dir)
        .status()
        .unwrap();
    assert!(status.success());
    let theirs = fs::read_to_string(dir.join("Cargo.lock")).unwrap();
    fs::write(dir.join("Cargo.lock.ship"), ours.lock_text()).unwrap();
    assert_eq!(ours.lock_text(), theirs);

    // And cargo's lock file is one ship has nothing to say about.
    let again = resolve_now(Some(&theirs));
    assert_eq!(again.lock_status(), LockStatus::Unchanged);
}
