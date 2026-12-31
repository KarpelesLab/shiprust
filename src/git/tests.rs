//! Tests of the git cache, on repositories made here with `puregit`: read
//! directly (`file://`), served in-process by `puregit`'s server (the smart
//! protocol without a socket), and served over HTTP on the loopback.
//!
//! The resolver's tests make their repositories with [`Origin`] too.

use super::remote::{Remote, Reply, parse_response};
use super::*;
use puregit::object::{Commit, FileMode, ObjectType, Signature, Tag, Tree, TreeEntry};
use puregit::protocol::pktline;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

const QUIET: Options = Options {
    offline: false,
    quiet: true,
};
const OFFLINE: Options = Options {
    offline: true,
    quiet: true,
};

/// A scratch directory, removed when dropped.
struct Temp(PathBuf);

impl Temp {
    fn new(tag: &str) -> Temp {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "shiprust-git-{}-{}-{tag}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Temp(dir.canonicalize().unwrap())
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }

    fn cache(&self) -> Cache {
        Cache::at(self.path("cache"))
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The `file:///` URL of an absolute path, on every platform: `/` between
/// the parts, each percent-encoded, and on Windows the drive without the
/// verbatim prefix of a canonicalised path (`\\?\C:\dir` is
/// `file:///C:/dir`, `\\server\share\dir` is `file://server/share/dir`).
pub(crate) fn file_url(path: &Path) -> String {
    use std::path::{Component, Prefix};
    assert!(path.is_absolute(), "{} is not absolute", path.display());
    let encode = |part: &std::ffi::OsStr| {
        let mut out = String::new();
        for &byte in part.to_str().expect("a UTF-8 path").as_bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                    out.push(byte as char)
                }
                _ => out.push_str(&format!("%{byte:02X}")),
            }
        }
        out
    };
    let mut url = "file://".to_string();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                    url.push('/');
                    url.push(letter as char);
                    url.push(':');
                }
                Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                    url.push_str(&encode(server));
                    url.push('/');
                    url.push_str(&encode(share));
                }
                other => panic!("no file URL for {other:?}"),
            },
            Component::RootDir => {}
            Component::Normal(part) => {
                url.push('/');
                url.push_str(&encode(part));
            }
            Component::CurDir | Component::ParentDir => panic!("{} is not clean", path.display()),
        }
    }
    url
}

/// What a path of a tree to build holds.
pub(crate) enum Item<'a> {
    File(&'a str),
    Exec(&'a str),
    Link(&'a str),
    Submodule(ObjectId),
}
use Item::{Exec, File as Plain, Link, Submodule};

/// A repository to fetch from.
pub(crate) struct Origin {
    repo: Repository,
    pub(crate) dir: PathBuf,
}

impl Origin {
    pub(crate) fn new(dir: PathBuf) -> Origin {
        fs::create_dir_all(&dir).unwrap();
        Origin {
            repo: Repository::init(&dir).unwrap(),
            dir,
        }
    }

    /// The `file://` URL of the repository.
    pub(crate) fn url(&self) -> String {
        file_url(&self.dir)
    }

    /// Writes the tree holding `files` (paths with `/`) and returns its id.
    fn tree(&self, files: &[(&str, Item<'_>)]) -> ObjectId {
        let mut entries = Vec::new();
        let mut dirs: BTreeMap<&str, Vec<(&str, &Item<'_>)>> = BTreeMap::new();
        for (path, item) in files {
            self.place(path, item, &mut entries, &mut dirs);
        }
        self.finish(entries, dirs)
    }

    fn place<'a>(
        &self,
        path: &'a str,
        item: &'a Item<'a>,
        entries: &mut Vec<TreeEntry>,
        dirs: &mut BTreeMap<&'a str, Vec<(&'a str, &'a Item<'a>)>>,
    ) {
        if let Some((dir, rest)) = path.split_once('/') {
            dirs.entry(dir).or_default().push((rest, item));
            return;
        }
        let blob = |text: &str| self.repo.write_object(ObjectType::Blob, text.as_bytes());
        let (mode, id) = match item {
            Plain(text) => (FileMode::Regular, blob(text).unwrap()),
            Exec(text) => (FileMode::Executable, blob(text).unwrap()),
            Link(target) => (FileMode::Symlink, blob(target).unwrap()),
            Submodule(commit) => (FileMode::Gitlink, *commit),
        };
        entries.push(TreeEntry {
            mode,
            name: path.as_bytes().to_vec(),
            id,
        });
    }

    fn finish(
        &self,
        mut entries: Vec<TreeEntry>,
        dirs: BTreeMap<&str, Vec<(&str, &Item<'_>)>>,
    ) -> ObjectId {
        for (name, files) in dirs {
            let mut sub_entries = Vec::new();
            let mut sub_dirs = BTreeMap::new();
            for (path, item) in files {
                self.place(path, item, &mut sub_entries, &mut sub_dirs);
            }
            entries.push(TreeEntry {
                mode: FileMode::Tree,
                name: name.as_bytes().to_vec(),
                id: self.finish(sub_entries, sub_dirs),
            });
        }
        let payload = Tree { entries }.serialize();
        self.repo.write_object(ObjectType::Tree, &payload).unwrap()
    }

    /// Writes a tree from raw entries, as a hostile repository could.
    fn raw_tree(&self, entries: &[(&str, &str, ObjectId)]) -> ObjectId {
        let mut payload = Vec::new();
        for (mode, name, id) in entries {
            payload.extend_from_slice(format!("{mode} {name}\0").as_bytes());
            payload.extend_from_slice(id.as_bytes());
        }
        self.repo.write_object(ObjectType::Tree, &payload).unwrap()
    }

    fn blob(&self, text: &str) -> ObjectId {
        let blob = self.repo.write_object(ObjectType::Blob, text.as_bytes());
        blob.unwrap()
    }

    fn commit_tree(&self, tree: ObjectId, parents: &[ObjectId]) -> ObjectId {
        let who = Signature {
            name: b"A Tester".to_vec(),
            email: b"tester@example.com".to_vec(),
            time: 1_700_000_000 + parents.len() as i64,
            tz: b"+0000".to_vec(),
        };
        let commit = Commit {
            tree,
            parents: parents.to_vec(),
            author: who.clone(),
            committer: who,
            extra_headers: Vec::new(),
            message: b"a commit\n".to_vec(),
        };
        let payload = commit.serialize();
        self.repo
            .write_object(ObjectType::Commit, &payload)
            .unwrap()
    }

    /// Writes a commit holding `files` and returns its id; no reference is
    /// moved.
    pub(crate) fn commit(&self, files: &[(&str, Item<'_>)], parents: &[ObjectId]) -> ObjectId {
        self.commit_tree(self.tree(files), parents)
    }

    /// Points the reference `name` (`refs/heads/main`) at `id`.
    pub(crate) fn set(&self, name: &str, id: ObjectId) {
        self.repo
            .refs()
            .update(name, &Reference::Direct(id))
            .unwrap();
    }

    /// An annotated tag of `commit`; returns the id of the tag object.
    pub(crate) fn annotate(&self, name: &str, commit: ObjectId) -> ObjectId {
        let tag = Tag {
            object: commit,
            object_type: ObjectType::Commit,
            name: name.as_bytes().to_vec(),
            tagger: None,
            message: b"a tag\n".to_vec(),
        };
        let payload = tag.serialize();
        let id = self.repo.write_object(ObjectType::Tag, &payload).unwrap();
        self.set(&format!("refs/tags/{name}"), id);
        id
    }
}

/// A repository with three commits: `c1` (tag `v1`), its child `c2` (the
/// default branch `main`, annotated tag `v2`) and `c3` (branch `dev`).
struct Sample {
    origin: Origin,
    c1: ObjectId,
    c2: ObjectId,
    c3: ObjectId,
}

fn sample(dir: PathBuf) -> Sample {
    let origin = Origin::new(dir);
    let files = |version: &'static str| {
        vec![
            ("Cargo.toml", Plain("[package]\nname = \"sample\"\n")),
            ("version.txt", Plain(version)),
            ("src/lib.rs", Plain("pub fn f() {}\n")),
            ("tools/run.sh", Exec("#!/bin/sh\n")),
            ("docs/readme", Link("../version.txt")),
        ]
    };
    let c1 = origin.commit(&files("one"), &[]);
    let c2 = origin.commit(&files("two"), &[c1]);
    let c3 = origin.commit(&files("three"), &[c2]);
    origin.set("refs/heads/main", c2);
    origin.set("refs/heads/dev", c3);
    origin.set("refs/tags/v1", c1);
    origin.annotate("v2", c2);
    Sample { origin, c1, c2, c3 }
}

fn version(checkout: &Checkout) -> String {
    fs::read_to_string(checkout.dir.join("version.txt")).unwrap()
}

/// A cache whose remotes are `origin` served in-process by `puregit`'s
/// upload-pack, whatever the URL; counts the connections.
fn served_cache(root: PathBuf, origin_dir: &Path) -> (Cache, Arc<AtomicUsize>) {
    let connections = Arc::new(AtomicUsize::new(0));
    let (count, dir) = (connections.clone(), origin_dir.to_path_buf());
    let connect = move |_url: &str, _: &[String]| {
        count.fetch_add(1, Ordering::SeqCst);
        // The transport borrows the repository for as long as it lives.
        let repo: &'static Repository = Box::leak(Box::new(Repository::open(&dir).unwrap()));
        let transport = puregit::server::LocalTransport::new(repo);
        Ok(Remote::smart(Box::new(transport)))
    };
    let cache = Cache {
        root,
        connect: Box::new(connect),
    };
    (cache, connections)
}

#[test]
fn canonical_urls() {
    let same = |a: &str, b: &str| {
        assert_eq!(canonical_url(a), canonical_url(b), "{a} {b}");
        assert_eq!(ident(a), ident(b));
    };
    assert_eq!(
        canonical_url("https://GitHub.com/Owner/Repo.git/"),
        "https://github.com/owner/repo"
    );
    same(
        "https://github.com/owner/repo",
        "https://github.com/Owner/Repo.git",
    );
    same(
        "http://github.com/owner/repo",
        "https://github.com/owner/repo/",
    );
    same("https://Example.com/a/b.git", "https://example.com/a/b");
    // Elsewhere the path keeps its case, and the scheme counts.
    assert_eq!(
        canonical_url("HTTPS://user@Example.com:8443/A/B.git"),
        "https://user@example.com:8443/A/B"
    );
    assert_ne!(
        ident("https://example.com/a/b"),
        ident("https://example.com/A/b")
    );
    assert_ne!(
        ident("https://example.com/a/b"),
        ident("http://example.com/a/b")
    );
    assert_eq!(canonical_url("file:///srv/git/x.git"), "file:///srv/git/x");

    let name = ident("https://github.com/owner/My-Repo.git");
    assert!(name.starts_with("my-repo-"), "{name}");
    assert_eq!(name.len(), "my-repo-".len() + 16);
    assert!(ident("https://example.com/").starts_with("example.com-"));
    assert!(ident("file:///../..").starts_with("repo-"));
}

#[test]
fn file_urls_name_local_directories() {
    use super::remote::local_path;
    let unix = |url: &str| local_path(url, false);
    assert_eq!(unix("file:///srv/git/x").as_deref(), Some("/srv/git/x"));
    assert_eq!(unix("FILE://localhost/srv/x").as_deref(), Some("/srv/x"));
    assert_eq!(
        unix("file:///a%20b/c%2Fd%zz").as_deref(),
        Some("/a b/c/d%zz")
    );
    // A backslash is a character like another there.
    assert_eq!(unix("file:///a\\b").as_deref(), Some("/a\\b"));
    for url in [
        "file://host/srv/x",
        "file://srv/x",
        "file://",
        "file:///a%00b",
        "file:///%ff",
    ] {
        assert_eq!(unix(url), None, "{url}");
    }

    let windows = |url: &str| local_path(url, true);
    let repo = Some("C:\\dir\\repo");
    for url in [
        "file:///C:/dir/repo",
        "file://C:/dir/repo",
        "file://C:\\dir\\repo",
        "file:///C:\\dir\\repo",
        "file://localhost/C:/dir/repo",
        "file://LocalHost\\C:\\dir/repo",
        // A canonicalised path glued onto `file://`, which is what a
        // program gets from `format!("file://{}", path.display())`.
        "file://\\\\?\\C:\\dir\\repo",
        "file:///\\\\?\\C:\\dir\\repo",
        "file:////?/C:/dir/repo",
        "file:///C%3A/dir/repo",
    ] {
        assert_eq!(windows(url).as_deref(), repo, "{url}");
    }
    assert_eq!(
        windows("file:///c:/My%20Repo").as_deref(),
        Some("c:\\My Repo")
    );
    assert_eq!(windows("file:///C:").as_deref(), Some("C:\\"));
    let share = Some("\\\\server\\share\\repo");
    for url in [
        "file://server/share/repo",
        "file:////server/share/repo",
        "file://\\\\server\\share\\repo",
        "file://\\\\?\\UNC\\server\\share\\repo",
        "file:////?/unc/server/share/repo",
    ] {
        assert_eq!(windows(url).as_deref(), share, "{url}");
    }
    // No drive: the current one.
    assert_eq!(windows("file:///dir/repo").as_deref(), Some("\\dir\\repo"));
    assert_eq!(windows("file://localhost/dir").as_deref(), Some("\\dir"));
    for url in [
        "file://",
        "file:///",
        "file://localhost/",
        "file:////?/",
        "file:///a%00",
    ] {
        assert_eq!(windows(url), None, "{url}");
    }

    // What the tests make of a path reads back as that path.
    let here = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join("a b#c%d?e");
    let url = file_url(&here);
    assert!(url.starts_with("file:///"), "{url}");
    assert!(url.ends_with("/a%20b%23c%25d%3Fe"), "{url}");
    assert!(!url.contains(['\\', '?', ' ']), "{url}");
    let back = PathBuf::from(local_path(&url, cfg!(windows)).unwrap());
    assert_eq!(back.file_name(), here.file_name());
    assert_eq!(file_url(&back), url);
    #[cfg(unix)]
    assert_eq!(back, here);
}

#[test]
fn names_windows_cannot_hold() {
    let ok = checkout::windows_can_hold;
    for name in [
        "a",
        "Cargo.toml",
        ".hidden",
        "a b",
        "com0",
        "com10",
        "lpt",
        "console",
        "nul_",
        "a.nul",
        "é",
    ] {
        assert!(ok(name), "{name}");
    }
    for name in [
        "",
        "CON",
        "con",
        "Prn",
        "aux",
        "NUL",
        "COM1",
        "com9",
        "lpt1",
        "LPT9",
        "conin$",
        "CONOUT$",
        "aux.rs",
        "nul.tar.gz",
        "con .txt",
        "a?b",
        "a*b",
        "a<b",
        "a>b",
        "a|b",
        "a\"b",
        "a:b",
        "a\\b",
        "a\tb",
        "end.",
        "end ",
        "nul.",
    ] {
        assert!(!ok(name), "{name:?}");
    }
}

#[test]
fn unsupported_urls_say_so() {
    let t = Temp::new("urls");
    let cache = t.cache();
    let try_url = |url: &str| {
        cache
            .checkout(url, &GitReference::DefaultBranch, None, &QUIET)
            .unwrap_err()
    };
    assert!(try_url("ssh://-oProxyCommand=x/a/b").contains("starts with `-`"));
    assert!(try_url("git@example.com:-a").contains("starts with `-`"));
    assert!(try_url("git://example.com/a").contains("git:// is not supported"));
    assert!(try_url("ftp://example.com/a").contains("unsupported URL scheme"));
    assert!(try_url("a/b").contains("needs a URL"));
    let missing = file_url(&t.path("nothing"));
    let err = try_url(&missing);
    assert!(err.contains("is not a git repository"), "{err}");
    // A file URL with a host is another machine. (On Windows it is a share,
    // which is not tried here: looking for the machine takes a while.)
    #[cfg(not(windows))]
    {
        let err = try_url("file://example.invalid/share/repo");
        assert!(err.contains("does not name a local directory"), "{err}");
    }
    // A commit id that is not one.
    let err = cache
        .checkout(
            &missing,
            &GitReference::DefaultBranch,
            Some("abc123"),
            &QUIET,
        )
        .unwrap_err();
    assert!(err.contains("not a full commit id"), "{err}");
}

/// The references of the sample, each with the commit it must resolve to.
fn reference_cases(s: &Sample) -> Vec<(GitReference, ObjectId, &'static str)> {
    let rev = |text: &str| GitReference::Rev(text.to_string());
    vec![
        (GitReference::DefaultBranch, s.c2, "two"),
        (GitReference::Branch("dev".into()), s.c3, "three"),
        (GitReference::Branch("main".into()), s.c2, "two"),
        (GitReference::Tag("v1".into()), s.c1, "one"),
        // An annotated tag: its commit, not the tag object.
        (GitReference::Tag("v2".into()), s.c2, "two"),
        (rev(&s.c1.to_hex()), s.c1, "one"),
        (rev(&s.c3.to_hex()[..9]), s.c3, "three"),
        (rev("refs/heads/dev"), s.c3, "three"),
        (rev("v1"), s.c1, "one"),
        (rev("dev"), s.c3, "three"),
    ]
}

fn check_references(cache: &Cache, url: &str, s: &Sample) {
    for (reference, commit, text) in reference_cases(s) {
        let got = cache.checkout(url, &reference, None, &QUIET).unwrap();
        assert_eq!(got.commit, commit.to_hex(), "{reference:?}");
        assert_eq!(version(&got), text, "{reference:?}");
        assert_eq!(cache.cached(url, &got.commit), Some(got.dir.clone()));
        let expected = cache.root().join("checkouts").join(ident(url));
        assert_eq!(got.dir, expected.join(commit.to_hex()));
    }
    let fails =
        |reference: GitReference| cache.checkout(url, &reference, None, &QUIET).unwrap_err();
    let err = fails(GitReference::Branch("nope".into()));
    assert!(err.contains("has no branch `nope`"), "{err}");
    assert!(err.contains(url), "{err}");
    let err = fails(GitReference::Tag("dev".into()));
    assert!(err.contains("has no tag `dev`"), "{err}");
    let err = fails(GitReference::Rev("refs/heads/nope".into()));
    assert!(err.contains("has no revision"), "{err}");
    let err = fails(GitReference::Rev("not-there".into()));
    assert!(err.contains("has no revision `not-there`"), "{err}");
    let err = fails(GitReference::Rev("0123abcd".into()));
    assert!(err.contains("has no revision `0123abcd`"), "{err}");
}

#[test]
fn resolves_references_of_a_local_repository() {
    let t = Temp::new("local");
    let s = sample(t.path("origin"));
    let cache = t.cache();
    check_references(&cache, &s.origin.url(), &s);
    // The layout of the cache.
    let ident = ident(&s.origin.url());
    assert!(t.path("cache/db").join(&ident).join(".git/HEAD").is_file());
    assert!(t.path("cache/db").join(format!("{ident}.lock")).is_file());
    let checkouts = t.path("cache/checkouts").join(&ident);
    let mut names: Vec<String> = fs::read_dir(&checkouts)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    let mut expected = Vec::new();
    for commit in [s.c1, s.c2, s.c3] {
        expected.push(commit.to_hex());
        expected.push(format!("{commit}.ok"));
    }
    expected.sort();
    assert_eq!(names, expected);
}

/// A linked worktree, whose `.git` is a file, names its repository.
#[test]
fn a_linked_worktree_is_a_repository() {
    let t = Temp::new("worktree");
    let s = sample(t.path("origin"));
    let origin = Repository::open(&s.origin.dir).unwrap();
    origin.add_worktree(&t.path("linked"), &s.c2).unwrap();
    assert!(t.path("linked/.git").is_file());
    let got = t.cache().checkout(
        &file_url(&t.path("linked")),
        &GitReference::DefaultBranch,
        None,
        &QUIET,
    );
    assert_eq!(got.unwrap().commit, s.c2.to_hex());
}

#[test]
fn resolves_references_over_the_smart_protocol() {
    let t = Temp::new("smart");
    let s = sample(t.path("origin"));
    let (cache, connections) = served_cache(t.path("cache"), &s.origin.dir);
    let url = "https://example.com/Some/Sample.git";
    check_references(&cache, url, &s);
    assert!(connections.load(Ordering::SeqCst) > 0);

    // Fetches are shallow: the database knows where history is cut.
    let db = cache.open_db(&ident(url)).unwrap().unwrap();
    assert!(!db.shallow().unwrap().is_empty());
    for commit in [s.c1, s.c2, s.c3] {
        assert!(has_commit(&db, &commit));
    }
}

#[test]
fn a_shallow_fetch_leaves_history_out() {
    let t = Temp::new("shallow");
    let s = sample(t.path("origin"));
    let (cache, _) = served_cache(t.path("cache"), &s.origin.dir);
    let url = "https://example.com/sample";
    let got = cache
        .checkout(url, &GitReference::Branch("dev".into()), None, &QUIET)
        .unwrap();
    assert_eq!(got.commit, s.c3.to_hex());
    let db = cache.open_db(&ident(url)).unwrap().unwrap();
    use puregit::odb::ObjectDatabase;
    assert!(db.objects().contains(&s.c3));
    assert!(!db.objects().contains(&s.c2));
    assert!(!db.objects().contains(&s.c1));
    assert_eq!(db.shallow().unwrap(), [s.c3]);

    // A later commit of the branch: what the database holds is offered,
    // and what comes back completes it.
    let c4 = s.origin.commit(
        &[
            ("Cargo.toml", Plain("[package]\nname = \"sample\"\n")),
            ("version.txt", Plain("four")),
            ("src/lib.rs", Plain("pub fn f() {}\n")),
            ("src/new.rs", Plain("// new\n")),
        ],
        &[s.c3],
    );
    s.origin.set("refs/heads/dev", c4);
    let got = cache
        .checkout(url, &GitReference::Branch("dev".into()), None, &QUIET)
        .unwrap();
    assert_eq!(got.commit, c4.to_hex());
    assert_eq!(version(&got), "four");
    assert!(got.dir.join("src/new.rs").is_file());
    assert!(got.dir.join("src/lib.rs").is_file());

    // An old commit by its id.
    let got = cache
        .checkout(
            url,
            &GitReference::DefaultBranch,
            Some(&s.c1.to_hex()),
            &QUIET,
        )
        .unwrap();
    assert_eq!(
        (got.commit.as_str(), version(&got).as_str()),
        (s.c1.to_hex().as_str(), "one")
    );

    // And one that no reference names any more, into an empty cache.
    let (fresh, _) = served_cache(t.path("fresh"), &s.origin.dir);
    let got = fresh
        .checkout(
            url,
            &GitReference::DefaultBranch,
            Some(&s.c3.to_hex()),
            &QUIET,
        )
        .unwrap();
    assert_eq!(version(&got), "three");
}

/// A remote that, like git servers by default, only sends what its
/// references name.
struct TipsOnly<'a>(puregit::server::LocalTransport<'a>);

impl puregit::transport::Transport for TipsOnly<'_> {
    fn discover(
        &mut self,
        service: puregit::transport::Service,
    ) -> puregit::Result<puregit::protocol::RefAdvertisement> {
        self.0.discover(service)
    }

    fn exchange(
        &mut self,
        service: puregit::transport::Service,
        request: &[u8],
    ) -> puregit::Result<Vec<u8>> {
        let tips = self.0.discover(service)?.refs;
        let packets = pktline::decode_all(request)?;
        let asked = puregit::protocol::FetchRequest::parse(HashAlgo::Sha1, &packets)?;
        match asked
            .wants
            .iter()
            .find(|want| !tips.iter().any(|tip| tip.id == **want))
        {
            Some(want) => {
                pktline::encode_data(format!("ERR upload-pack: not our ref {want}").as_bytes())
            }
            None => self.0.exchange(service, request),
        }
    }
}

#[test]
fn a_remote_that_refuses_commit_ids_is_fetched_in_full() {
    let t = Temp::new("tips");
    let s = sample(t.path("origin"));
    let dir = s.origin.dir.clone();
    let connect = move |_url: &str, _: &[String]| {
        let repo: &'static Repository = Box::leak(Box::new(Repository::open(&dir).unwrap()));
        let transport = TipsOnly(puregit::server::LocalTransport::new(repo));
        Ok(Remote::smart(Box::new(transport)))
    };
    let cache = Cache {
        root: t.path("cache"),
        connect: Box::new(connect),
    };
    let url = "https://example.com/sample";
    // A reference is a tip: shallow, as usual.
    let got = cache
        .checkout(url, &GitReference::Tag("v1".into()), None, &QUIET)
        .unwrap();
    assert_eq!(version(&got), "one");
    // A commit behind the tips, by its id: refused, then had in full.
    let unnamed = s
        .origin
        .commit(&[("version.txt", Plain("unnamed"))], &[s.c3]);
    let tip = s
        .origin
        .commit(&[("version.txt", Plain("tip"))], &[unnamed]);
    s.origin.set("refs/heads/dev", tip);
    let got = cache
        .checkout(
            url,
            &GitReference::DefaultBranch,
            Some(&unnamed.to_hex()),
            &QUIET,
        )
        .unwrap();
    assert_eq!(version(&got), "unnamed");
    // One that is not there at all.
    let lost = Origin::new(t.path("other")).commit(&[("x", Plain("x"))], &[]);
    let err = cache
        .checkout(
            url,
            &GitReference::DefaultBranch,
            Some(&lost.to_hex()),
            &QUIET,
        )
        .unwrap_err();
    assert!(err.contains("not our ref"), "{err}");
}

#[test]
fn a_locked_commit_checked_out_needs_no_network() {
    let t = Temp::new("precise");
    let s = sample(t.path("origin"));
    let (cache, connections) = served_cache(t.path("cache"), &s.origin.dir);
    let url = "https://example.com/sample";
    let main = GitReference::Branch("main".into());
    let c2 = s.c2.to_hex();

    // Offline with an empty cache: clear errors.
    let err = cache.checkout(url, &main, Some(&c2), &OFFLINE).unwrap_err();
    assert!(
        err.contains("is not in the cache, and ship is offline"),
        "{err}"
    );
    let err = cache.checkout(url, &main, None, &OFFLINE).unwrap_err();
    assert!(
        err.contains("the branch `main` is not known to the cache"),
        "{err}"
    );
    assert_eq!(connections.load(Ordering::SeqCst), 0);

    let first = cache.checkout(url, &main, Some(&c2), &QUIET).unwrap();
    assert_eq!(first.commit, c2);
    let used = connections.load(Ordering::SeqCst);
    assert_eq!(used, 1);

    // Again, online or not, by any spelling of the URL and the id: the
    // remote is not asked anything.
    for options in [QUIET, OFFLINE] {
        let again = cache.checkout(url, &main, Some(&c2), &options).unwrap();
        assert_eq!(again, first);
    }
    let again = cache
        .checkout(
            "https://Example.com/sample.git/",
            &main,
            Some(&c2.to_uppercase()),
            &QUIET,
        )
        .unwrap();
    assert_eq!(again, first);
    assert_eq!(connections.load(Ordering::SeqCst), used);

    // The checkout is gone but the database has the commit: still none.
    fs::remove_file(first.dir.with_extension("ok")).unwrap();
    fs::remove_dir_all(&first.dir).unwrap();
    assert_eq!(cache.cached(url, &c2), None);
    let again = cache.checkout(url, &main, Some(&c2), &OFFLINE).unwrap();
    assert_eq!(again, first);
    assert_eq!(version(&again), "two");
    assert_eq!(connections.load(Ordering::SeqCst), used);

    // Without a locked commit the reference is asked for; unchanged, it
    // costs the list of references and no fetch.
    let got = cache.checkout(url, &main, None, &QUIET).unwrap();
    assert_eq!(got, first);
    assert_eq!(connections.load(Ordering::SeqCst), used + 1);
    // And offline it is what it was last time.
    let got = cache.checkout(url, &main, None, &OFFLINE).unwrap();
    assert_eq!(got, first);
    let dev = GitReference::Branch("dev".into());
    assert!(cache.checkout(url, &dev, None, &OFFLINE).is_err());
    assert_eq!(connections.load(Ordering::SeqCst), used + 1);

    // A commit the repository does not have.
    let unknown = "0123456789abcdef0123456789abcdef01234567";
    let err = cache
        .checkout(url, &main, Some(unknown), &QUIET)
        .unwrap_err();
    assert!(err.contains(unknown), "{err}");
    assert_eq!(cache.cached(url, unknown), None);
}

/// Using a checkout says so on its mark, at most once a day: the cache's
/// collection reads that time, not access times.
#[test]
fn using_a_checkout_refreshes_its_mark() {
    let t = Temp::new("touch");
    let s = sample(t.path("origin"));
    let cache = t.cache();
    let url = s.origin.url();
    let main = GitReference::Branch("main".into());
    let first = cache.checkout(&url, &main, None, &QUIET).unwrap();
    let mark = first.dir.with_extension("ok");
    let age = |mark: &Path| {
        let modified = fs::metadata(mark).unwrap().modified().unwrap();
        SystemTime::now().duration_since(modified).unwrap()
    };
    let set = |ago: u64| {
        let time = SystemTime::now() - std::time::Duration::from_secs(ago);
        let file = File::options().write(true).open(&mark).unwrap();
        file.set_modified(time).unwrap();
    };
    let hour = std::time::Duration::from_secs(3600);
    // Used an hour ago: left alone.
    set(2 * 3600);
    assert!(cache.cached(&url, &first.commit).is_some());
    assert!(age(&mark) > hour, "{:?}", age(&mark));
    // Three days ago: now, by either way to the checkout.
    set(3 * 86400);
    assert!(cache.cached(&url, &first.commit).is_some());
    assert!(age(&mark) < hour, "{:?}", age(&mark));
    set(3 * 86400);
    let again = cache
        .checkout(&url, &main, Some(&first.commit), &OFFLINE)
        .unwrap();
    assert_eq!(again, first);
    assert!(age(&mark) < hour, "{:?}", age(&mark));
}

#[test]
fn a_checkout_without_its_mark_is_written_again() {
    let t = Temp::new("mark");
    let s = sample(t.path("origin"));
    let cache = t.cache();
    let url = s.origin.url();
    let c1 = s.c1.to_hex();
    let parent = t.path("cache/checkouts").join(ident(&url));
    // What a killed ship could leave: a temporary directory, and a
    // directory under the final name that was never marked.
    fs::create_dir_all(parent.join(".tmp-1-000000001/junk")).unwrap();
    fs::create_dir_all(parent.join(&c1)).unwrap();
    fs::write(parent.join(&c1).join("half"), "").unwrap();
    assert_eq!(cache.cached(&url, &c1), None);

    let got = cache
        .checkout(&url, &GitReference::DefaultBranch, Some(&c1), &QUIET)
        .unwrap();
    assert_eq!(version(&got), "one");
    assert!(!got.dir.join("half").exists());
    assert!(!parent.join(".tmp-1-000000001").exists());
    assert_eq!(
        fs::read_to_string(parent.join(format!("{c1}.ok"))).unwrap(),
        format!("{url}\n")
    );
}

#[cfg(unix)]
#[test]
fn modes_and_links_are_kept() {
    use std::os::unix::fs::PermissionsExt;
    let t = Temp::new("modes");
    let s = sample(t.path("origin"));
    let got = t
        .cache()
        .checkout(&s.origin.url(), &GitReference::DefaultBranch, None, &QUIET)
        .unwrap();
    let mode = |rel: &str| {
        let meta = fs::symlink_metadata(got.dir.join(rel)).unwrap();
        meta.permissions().mode() & 0o777
    };
    assert_eq!(mode("tools/run.sh") & 0o111, 0o111);
    assert_eq!(mode("src/lib.rs") & 0o111, 0);
    assert_eq!(mode("Cargo.toml") & 0o111, 0);
    let link = got.dir.join("docs/readme");
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("../version.txt"));
    assert_eq!(fs::read_to_string(&link).unwrap(), "two");
    // No repository in the checkout.
    assert!(!got.dir.join(".git").exists());
}

#[test]
fn a_hostile_tree_cannot_write_outside_its_checkout() {
    let t = Temp::new("hostile");
    let origin = Origin::new(t.path("origin"));
    let cache = t.cache();
    let url = origin.url();
    let outside = t.path("outside");
    fs::create_dir_all(&outside).unwrap();
    let pwned = origin.blob("pwned");
    let inner = origin.raw_tree(&[("100644", "pwned", pwned)]);
    let checkouts = t.path("cache/checkouts").join(ident(&url));

    let attempt = |tree: ObjectId| {
        let commit = origin.commit_tree(tree, &[]);
        let result = cache.checkout(
            &url,
            &GitReference::DefaultBranch,
            Some(&commit.to_hex()),
            &QUIET,
        );
        // Whatever happened, nothing is outside, and a refused checkout
        // leaves nothing behind.
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        assert!(!t.path("cache/checkouts/pwned").exists());
        assert!(!t.path("cache/pwned").exists());
        if result.is_err() {
            assert_eq!(cache.cached(&url, &commit.to_hex()), None);
            let hex = commit.to_hex();
            // The directory is only there once something was checked out.
            let left = fs::read_dir(&checkouts).into_iter().flatten().flatten();
            let left: Vec<_> = left
                .map(|entry| entry.file_name().into_string().unwrap())
                .filter(|name| name.starts_with(".tmp-") || name.starts_with(&hex))
                .collect();
            assert!(left.is_empty(), "{left:?}");
        }
        result
    };

    // Names that climb out, or that git reserves.
    for name in ["..", ".", ".git", ".GIT"] {
        let err = attempt(origin.raw_tree(&[("100644", name, pwned)])).unwrap_err();
        assert!(err.contains("unsafe file name"), "{name}: {err}");
        let err = attempt(origin.raw_tree(&[("40000", name, inner)])).unwrap_err();
        assert!(err.contains("unsafe file name"), "{name}: {err}");
    }
    // A name with a separator does not even read as a tree.
    assert!(attempt(origin.raw_tree(&[("100644", "../../pwned", pwned)])).is_err());

    // Names Windows cannot hold (separators and drives, devices, characters it
    // reserves, an end it drops): refused there, as git does, and plain files
    // elsewhere.
    for name in [
        "a\\b",
        "C:",
        "CON",
        "aux.rs",
        "Lpt1",
        "a?b",
        "a<b",
        "trailing.",
        "trailing ",
    ] {
        let result = attempt(origin.raw_tree(&[("100644", name, pwned)]));
        if cfg!(windows) {
            let err = result.unwrap_err();
            assert!(err.contains("unsafe file name"), "{name}: {err}");
            let err = attempt(origin.raw_tree(&[("40000", name, inner)])).unwrap_err();
            assert!(err.contains("unsafe file name"), "{name}: {err}");
        } else {
            let got = result.unwrap();
            assert_eq!(fs::read_to_string(got.dir.join(name)).unwrap(), "pwned");
        }
    }
    // Names that only look like those are files everywhere.
    for name in ["console", "com0", "nul_", "a.b", ".hidden"] {
        let got = attempt(origin.raw_tree(&[("100644", name, pwned)])).unwrap();
        assert_eq!(fs::read_to_string(got.dir.join(name)).unwrap(), "pwned");
    }

    // A link out of the checkout, then the same name as a directory to write
    // through it. Where links are not made (Windows: no privilege needed, a
    // link is a file holding its target), the name is a file and the
    // directory is refused all the same.
    let target = origin.blob(outside.to_str().unwrap());
    let tree = origin.raw_tree(&[("120000", "evil", target), ("40000", "evil", inner)]);
    let err = attempt(tree).unwrap_err();
    assert!(err.contains("evil"), "{err}");
    // The same through a file of that name.
    let tree = origin.raw_tree(&[("120000", "evil", target), ("100644", "evil", pwned)]);
    let got = attempt(tree).unwrap();
    assert_eq!(fs::read_to_string(got.dir.join("evil")).unwrap(), "pwned");
    assert!(
        !fs::symlink_metadata(got.dir.join("evil"))
            .unwrap()
            .is_symlink()
    );
    // And one level down: a link, then a path through it.
    let up = origin.blob("../../../../outside");
    let sub = origin.raw_tree(&[("120000", "out", up), ("40000", "out", inner)]);
    assert!(attempt(origin.raw_tree(&[("40000", "dir", sub)])).is_err());

    // A link that points outside is a link, as in git: it is made, and
    // never written through.
    let tree = origin.raw_tree(&[("120000", "abs", target), ("100644", "file", pwned)]);
    let got = attempt(tree).unwrap();
    let abs = got.dir.join("abs");
    #[cfg(unix)]
    assert_eq!(fs::read_link(&abs).unwrap(), outside);
    #[cfg(not(unix))]
    {
        assert!(!fs::symlink_metadata(&abs).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(&abs).unwrap(), outside.to_str().unwrap());
    }

    // An object that is not what the tree says it is.
    let err = attempt(origin.raw_tree(&[("40000", "dir", pwned)])).unwrap_err();
    assert!(err.contains("is not a tree"), "{err}");
    let err = attempt(origin.raw_tree(&[("100644", "file", inner)])).unwrap_err();
    assert!(err.contains("is not a file"), "{err}");
}

#[test]
fn concurrent_checkouts_share_the_work() {
    let t = Temp::new("concurrent");
    let s = sample(t.path("origin"));
    let (cache, connections) = served_cache(t.path("cache"), &s.origin.dir);
    let url = "https://example.com/sample";
    let cases = reference_cases(&s);
    std::thread::scope(|scope| {
        let mut threads = Vec::new();
        for round in 0..4 {
            for (reference, commit, text) in &cases {
                let cache = &cache;
                // Half by the locked commit, half by the reference.
                let precise = (round % 2 == 0).then(|| commit.to_hex());
                threads.push(scope.spawn(move || {
                    let got = cache
                        .checkout(url, reference, precise.as_deref(), &QUIET)
                        .unwrap();
                    assert_eq!(got.commit, commit.to_hex());
                    assert_eq!(version(&got), *text);
                    assert!(got.dir.join("src/lib.rs").is_file());
                    got.dir
                }));
            }
        }
        for thread in threads {
            thread.join().unwrap();
        }
    });
    assert!(connections.load(Ordering::SeqCst) > 0);
    // Three commits, each checked out once, and nothing half done.
    let checkouts = t.path("cache/checkouts").join(ident(url));
    let names: Vec<String> = fs::read_dir(&checkouts)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names.len(), 6, "{names:?}");
    assert!(names.iter().all(|name| !name.starts_with(".tmp-")));
}

#[test]
fn submodules_are_checked_out() {
    let t = Temp::new("submodules");
    let deep = Origin::new(t.path("repos/deep"));
    let deep_commit = deep.commit(&[("deep.txt", Plain("deep"))], &[]);
    deep.set("refs/heads/main", deep_commit);

    let lib = Origin::new(t.path("repos/lib"));
    let deep_url = deep.url();
    let lib_modules = format!("[submodule \"deep\"]\n\tpath = deep\n\turl = {deep_url}\n");
    let lib_old = lib.commit(&[("lib.txt", Plain("old"))], &[]);
    let lib_commit = lib.commit(
        &[
            ("lib.txt", Plain("lib")),
            (".gitmodules", Plain(&lib_modules)),
            ("deep", Submodule(deep_commit)),
        ],
        &[lib_old],
    );
    // The branch has moved on: the commit a submodule is at is asked for
    // by its id.
    let lib_new = lib.commit(&[("lib.txt", Plain("new"))], &[lib_commit]);
    lib.set("refs/heads/main", lib_new);

    let app = Origin::new(t.path("repos/app"));
    let modules = "[submodule \"lib\"]\n\tpath = vendor/lib\n\turl = ../lib\n\
                   [submodule \"skipped\"]\n\tpath = skipped\n\turl = ../lib\n\tupdate = none\n";
    let commit = app.commit(
        &[
            ("app.txt", Plain("app")),
            (".gitmodules", Plain(modules)),
            ("vendor/lib", Submodule(lib_commit)),
            ("skipped", Submodule(lib_commit)),
            // A commit entry `.gitmodules` does not describe.
            ("stray", Submodule(lib_commit)),
        ],
        &[],
    );
    app.set("refs/heads/main", commit);

    let cache = t.cache();
    let got = cache
        .checkout(&app.url(), &GitReference::DefaultBranch, None, &QUIET)
        .unwrap();
    let read = |rel: &str| fs::read_to_string(got.dir.join(rel)).unwrap();
    assert_eq!(read("app.txt"), "app");
    assert_eq!(read("vendor/lib/lib.txt"), "lib");
    assert_eq!(read("vendor/lib/deep/deep.txt"), "deep");
    for empty in ["skipped", "stray"] {
        assert_eq!(fs::read_dir(got.dir.join(empty)).unwrap().count(), 0);
    }
    // Each repository has its own database.
    assert_eq!(fs::read_dir(t.path("cache/db")).unwrap().count(), 6);

    // A submodule that cannot be had fails the checkout, which is not
    // left half done.
    let gone = "[submodule \"x\"]\n\tpath = x\n\turl = ../nowhere\n";
    let commit = app.commit(
        &[(".gitmodules", Plain(gone)), ("x", Submodule(lib_commit))],
        &[],
    );
    let err = cache
        .checkout(
            &app.url(),
            &GitReference::DefaultBranch,
            Some(&commit.to_hex()),
            &QUIET,
        )
        .unwrap_err();
    assert!(err.contains("submodule x"), "{err}");
    assert_eq!(cache.cached(&app.url(), &commit.to_hex()), None);

    // A repository that is its own submodule does not wait for itself.
    let own = format!("[submodule \"me\"]\n\tpath = me\n\turl = {}\n", app.url());
    let inner = app.commit(&[("inner.txt", Plain("inner"))], &[]);
    let commit = app.commit(
        &[(".gitmodules", Plain(&own)), ("me", Submodule(inner))],
        &[],
    );
    let got = cache
        .checkout(
            &app.url(),
            &GitReference::DefaultBranch,
            Some(&commit.to_hex()),
            &QUIET,
        )
        .unwrap();
    assert_eq!(
        fs::read_to_string(got.dir.join("me/inner.txt")).unwrap(),
        "inner"
    );
}

#[test]
fn gitmodules_and_submodule_urls() {
    let text = "# comment\n[core]\n\tpath = no\n\turl = no\n\
                [submodule \"a\"]\n\tpath = libs/a/\n\turl = \"https://example.com/a.git\" ; why\n\
                [submodule \"b\"]\n  url=../b # sibling\n  path=b\n  update = none\n\
                [submodule \"no-url\"]\n\tpath = c\n";
    let modules = checkout::parse_gitmodules(text);
    let module = |path: &str, url: &str, skip| checkout::Module {
        path: path.to_string(),
        url: url.to_string(),
        skip,
    };
    assert_eq!(
        modules,
        [
            module("libs/a", "https://example.com/a.git", false),
            module("b", "../b", true),
        ]
    );

    let join = checkout::submodule_url;
    let parent = "https://example.com/owner/repo.git";
    assert_eq!(join(parent, "https://other.com/x"), "https://other.com/x");
    assert_eq!(
        join(parent, "../lib.git"),
        "https://example.com/owner/lib.git"
    );
    assert_eq!(
        join(parent, "./sub"),
        "https://example.com/owner/repo.git/sub"
    );
    assert_eq!(join(parent, "../../o2/lib"), "https://example.com/o2/lib");
    // Not above the host.
    assert_eq!(join(parent, "../../../../x"), "https://example.com/x");
    assert_eq!(
        join("file:///srv/git/app/", "../lib"),
        "file:///srv/git/lib"
    );
    // The short form of SSH, down to the home directory there.
    assert_eq!(join("git@host:o/repo.git", "../lib"), "git@host:o/lib");
    assert_eq!(join("git@host:repo.git", "../lib"), "git@host:lib");
    assert_eq!(join("git@host:/srv/repo", "../lib"), "git@host:/srv/lib");
    assert_eq!(
        join("ssh://git@host:22/repo", "../../lib"),
        "ssh://git@host:22/lib"
    );
}

#[test]
fn upload_pack_responses() {
    let algo = HashAlgo::Sha1;
    let id = ObjectId::from_hex(algo, &"ab".repeat(20)).unwrap();
    let line = |text: &str| pktline::encode_data(text.as_bytes()).unwrap();
    let band = |band: u8, data: &[u8]| {
        let mut payload = vec![band];
        payload.extend_from_slice(data);
        pktline::encode_data(&payload).unwrap()
    };

    // Raw: shallow lines, a flush, NAK, then the pack to the end.
    let mut raw = line(&format!("shallow {id}\n"));
    raw.extend_from_slice(b"0000");
    raw.extend(line("NAK\n"));
    raw.extend_from_slice(b"PACK-raw-bytes");
    let reply = parse_response(algo, &raw).unwrap();
    assert_eq!(
        reply,
        Reply {
            pack: b"PACK-raw-bytes".to_vec(),
            shallow: vec![id],
            unshallow: Vec::new(),
        }
    );

    // Side-band: the pack in pieces, progress between, a flush at the end.
    let mut banded = line(&format!("unshallow {id}\n"));
    banded.extend_from_slice(b"0000");
    banded.extend(line("ACK 1234 common\n"));
    banded.extend(band(2, b"counting objects\n"));
    banded.extend(band(1, b"PACK-first"));
    banded.extend(band(2, b"more progress\n"));
    banded.extend(band(1, b"-second"));
    banded.extend_from_slice(b"0000");
    banded.extend(band(1, b"ignored after the end"));
    let reply = parse_response(algo, &banded).unwrap();
    assert_eq!(reply.pack, b"PACK-first-second");
    assert_eq!((reply.shallow, reply.unshallow), (vec![], vec![id]));

    // Refusals and nonsense.
    let err = parse_response(algo, &line("ERR upload-pack: not our ref abcd\n")).unwrap_err();
    assert!(err.contains("not our ref"), "{err}");
    let err = parse_response(algo, &band(3, b"out of memory\n")).unwrap_err();
    assert!(err.contains("out of memory"), "{err}");
    assert!(
        parse_response(algo, &line("NAK\n"))
            .unwrap_err()
            .contains("no packfile")
    );
    assert!(
        parse_response(algo, b"")
            .unwrap_err()
            .contains("no packfile")
    );
    assert!(
        parse_response(algo, b"00")
            .unwrap_err()
            .contains("cut short")
    );
    assert!(parse_response(algo, b"zzzz").is_err());
    assert!(parse_response(algo, &line("shallow nothex\n")).is_err());
}

#[test]
fn finds_packages_in_a_checkout() {
    let t = Temp::new("search");
    let root = t.path("checkout");
    let put = |rel: &str, text: &str| {
        let file = root.join(rel);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    };
    let package = |name: &str| format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n");
    // A virtual workspace at the top.
    put("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n");
    put("crates/alpha/Cargo.toml", &package("alpha"));
    put("crates/beta/Cargo.toml", &package("beta"));
    put("crates/beta/examples/demo/Cargo.toml", &package("demo"));
    // An unrelated workspace further down, with a package of its own.
    put(
        "tools/Cargo.toml",
        "[workspace]\n[package]\nname = \"tools\"\n",
    );
    put("tools/helper/Cargo.toml", &package("helper"));
    // A second package of a name: the first in the walk wins.
    put("zz/alpha/Cargo.toml", &package("alpha"));
    // Not looked at: build output, hidden directories, broken manifests.
    put(
        "target/package/alpha-0.1.0/Cargo.toml",
        &package("packaged"),
    );
    put("crates/beta/target/debug/Cargo.toml", &package("built"));
    put(".github/x/Cargo.toml", &package("hidden"));
    put("broken/Cargo.toml", "[package\n");
    put("nameless/Cargo.toml", "[package]\nversion = \"1.0.0\"\n");
    // `target` is only build output next to a manifest.
    put("docs/target/Cargo.toml", &package("in-docs-target"));
    #[cfg(unix)]
    {
        // A link back up, and one out of the checkout: not followed.
        std::os::unix::fs::symlink("..", root.join("crates/loop")).unwrap();
        fs::create_dir_all(t.path("elsewhere")).unwrap();
        fs::write(t.path("elsewhere/Cargo.toml"), package("elsewhere")).unwrap();
        std::os::unix::fs::symlink(t.path("elsewhere"), root.join("linked")).unwrap();
    }

    let all = packages(&root).unwrap();
    let names: Vec<&str> = all.iter().map(|found| found.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "alpha",
            "beta",
            "demo",
            "in-docs-target",
            "tools",
            "helper",
            "alpha"
        ]
    );
    assert_eq!(
        find_package(&root, "alpha").unwrap(),
        root.join("crates/alpha/Cargo.toml")
    );
    assert_eq!(
        find_package(&root, "helper").unwrap(),
        root.join("tools/helper/Cargo.toml")
    );
    let err = find_package(&root, "packaged").unwrap_err();
    assert!(err.contains("no package named `packaged`"), "{err}");
    assert!(
        err.contains("alpha, beta, demo, helper, in-docs-target, tools"),
        "{err}"
    );

    // What is found loads as a package.
    let manifest = find_package(&root, "beta").unwrap();
    fs::create_dir_all(root.join("crates/beta/src")).unwrap();
    fs::write(root.join("crates/beta/src/lib.rs"), "").unwrap();
    let loaded = crate::manifest::Package::load(&manifest).unwrap();
    assert_eq!(loaded.name, "beta");

    let empty = t.path("empty");
    fs::create_dir_all(&empty).unwrap();
    assert!(
        find_package(&empty, "x")
            .unwrap_err()
            .contains("it has no package")
    );
    assert!(packages(&t.path("missing")).is_err());

    // Too deep to be a repository worth reading to the end.
    let mut deep = t.path("deep");
    for _ in 0..=search::MAX_DEPTH {
        deep.push("d");
    }
    fs::create_dir_all(&deep).unwrap();
    let err = packages(&t.path("deep")).unwrap_err();
    assert!(err.contains("levels deep"), "{err}");
}

#[test]
fn the_package_of_a_checkout_is_found() {
    let t = Temp::new("found");
    let s = sample(t.path("origin"));
    let got = t
        .cache()
        .checkout(
            &s.origin.url(),
            &GitReference::Tag("v1".into()),
            None,
            &QUIET,
        )
        .unwrap();
    assert_eq!(
        find_package(&got.dir, "sample").unwrap(),
        got.dir.join("Cargo.toml")
    );
}

/// How the HTTP server of the tests speaks.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Speaks {
    /// Protocol v2, greeting at once (git's own server).
    V2,
    /// Protocol v2, with the service banner before the greeting (the large
    /// hosts).
    V2Banner,
    /// The older protocol, whatever the client offers.
    V0,
}

/// Serves `repo_dir` over HTTP on the loopback with `puregit`'s server, one
/// request per connection, until `requests` have been answered. Returns
/// the port, and the requests seen once joined.
fn serve_http(
    repo_dir: PathBuf,
    speaks: Speaks,
    requests: usize,
) -> (u16, std::thread::JoinHandle<Vec<String>>) {
    serve_http_to(repo_dir, speaks, requests, None)
}

/// [`serve_http`], which answers 401 to a request without the
/// `Authorization` given: a challenge, and what answers it. With a port,
/// what is under `/old/` moved to the server there.
fn serve_http_to(
    repo_dir: PathBuf,
    speaks: Speaks,
    requests: usize,
    guard: Option<(&'static str, &'static str, Option<u16>)>,
) -> (u16, std::thread::JoinHandle<Vec<String>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let thread = std::thread::spawn(move || {
        let repo = Repository::open(&repo_dir).unwrap();
        let mut seen = Vec::new();
        for _ in 0..requests {
            let (mut stream, _) = listener.accept().unwrap();
            let mut data = Vec::new();
            let mut buf = [0u8; 8192];
            let (head_end, length) = loop {
                let n = stream.read(&mut buf).unwrap();
                assert!(n > 0, "request cut short");
                data.extend_from_slice(&buf[..n]);
                if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&data[..end]).to_ascii_lowercase();
                    let length = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .map_or(0, |v| v.trim().parse::<usize>().unwrap());
                    break (end + 4, length);
                }
            };
            while data.len() < head_end + length {
                let n = stream.read(&mut buf).unwrap();
                assert!(n > 0, "body cut short");
                data.extend_from_slice(&buf[..n]);
            }
            let head = String::from_utf8_lossy(&data[..head_end]).into_owned();
            let mut first = head.lines().next().unwrap().split(' ');
            let (method, target) = (first.next().unwrap(), first.next().unwrap());
            let (path, query) = target.split_once('?').unwrap_or((target, ""));
            let offered = head
                .lines()
                .find(|l| l.to_ascii_lowercase().starts_with("git-protocol:"))
                .map_or("", |l| l.split_once(':').unwrap().1.trim());
            seen.push(format!("{method} {target} [{offered}]"));
            let authorization = head
                .lines()
                .filter_map(|l| l.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                .map(|(_, value)| value.trim());
            if let Some((challenge, expected, _)) = guard {
                let seen = seen.last_mut().unwrap();
                seen.push_str(&format!(" {}", authorization.unwrap_or("-")));
                if authorization != Some(expected) {
                    let head = format!(
                        "HTTP/1.1 401 No\r\nWWW-Authenticate: {challenge}\r\n\
                         Content-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    stream.write_all(head.as_bytes()).unwrap();
                    continue;
                }
            }
            // A renamed repository.
            if path.starts_with("/old/") {
                let port = guard.and_then(|guard| guard.2).unwrap_or(port);
                let to = format!("http://127.0.0.1:{port}/new/{}", &target["/old/".len()..]);
                let head = format!(
                    "HTTP/1.1 301 Moved\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(head.as_bytes()).unwrap();
                continue;
            }
            let protocol = if speaks == Speaks::V0 { "" } else { offered };
            let response = puregit::server::http::handle_http_with_version(
                &repo,
                &puregit::server::http::ServerConfig::read_only(),
                method,
                path,
                query,
                &data[head_end..head_end + length],
                protocol,
            );
            let mut body = response.body;
            if speaks == Speaks::V2Banner && method == "GET" {
                let mut banner = pktline::encode_data(b"# service=git-upload-pack\n").unwrap();
                banner.extend_from_slice(b"0000");
                banner.extend_from_slice(&body);
                body = banner;
            }
            let head = format!(
                "HTTP/1.1 {} X\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response.status,
                response.content_type,
                body.len()
            );
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(&body).unwrap();
        }
        seen
    });
    (port, thread)
}

#[test]
fn fetches_over_http() {
    for speaks in [Speaks::V2, Speaks::V2Banner, Speaks::V0] {
        let t = Temp::new("http");
        let s = sample(t.path("origin"));
        // Per checkout: discovery, the list of references with v2, and the
        // fetch; and one redirect.
        let per_checkout = if speaks == Speaks::V0 { 2 } else { 3 };
        let (port, server) = serve_http(s.origin.dir.clone(), speaks, 3 * per_checkout + 1);
        let cache = t.cache();

        let url = format!("http://127.0.0.1:{port}/new/sample.git");
        let got = cache
            .checkout(&url, &GitReference::Tag("v2".into()), None, &QUIET)
            .unwrap();
        assert_eq!(got.commit, s.c2.to_hex(), "{speaks:?}");
        assert_eq!(version(&got), "two");
        assert!(got.dir.join("tools/run.sh").is_file());
        // A commit by its id, with the first offered as held.
        let c3 = s.c3.to_hex();
        let got = cache
            .checkout(&url, &GitReference::DefaultBranch, Some(&c3), &QUIET)
            .unwrap();
        assert_eq!(version(&got), "three");
        let db = cache.open_db(&ident(&url)).unwrap().unwrap();
        assert_eq!(db.shallow().unwrap().len(), 2, "{speaks:?}");
        // The repository under its old name, which redirects.
        let old = format!("http://127.0.0.1:{port}/old/sample.git/");
        let got = cache
            .checkout(&old, &GitReference::Branch("dev".into()), None, &QUIET)
            .unwrap();
        assert_eq!((version(&got), got.commit), ("three".to_string(), c3));

        let seen = server.join().unwrap();
        let service = "info/refs?service=git-upload-pack [version=2]";
        assert_eq!(
            seen[0],
            format!("GET /new/sample.git/{service}"),
            "{seen:?}"
        );
        let redirected = seen
            .iter()
            .position(|r| r.starts_with("GET /old/"))
            .unwrap();
        assert_eq!(seen[redirected], format!("GET /old/sample.git/{service}"));
        assert_eq!(
            seen[redirected + 1],
            format!("GET /new/sample.git/{service}")
        );
        // What follows a redirect goes where it led.
        let posts: Vec<&String> = seen.iter().filter(|r| r.starts_with("POST ")).collect();
        assert_eq!(posts.len(), 3 * (per_checkout - 1), "{seen:?}");
        let v2 = if speaks == Speaks::V0 {
            ""
        } else {
            "version=2"
        };
        for post in posts {
            assert_eq!(
                *post,
                format!("POST /new/sample.git/git-upload-pack [{v2}]")
            );
        }
    }
}

/// A cache whose requests find the credentials `find` gives.
fn cache_with_login(
    t: &Temp,
    find: fn(&str, Option<&str>) -> Option<super::credentials::Login>,
) -> Cache {
    let mut cache = t.cache();
    cache.connect = Box::new(move |url, prefixes| {
        let mut http = super::http::SmartHttp::new(url, prefixes);
        http.find = find;
        Ok(Remote::smart(Box::new(http)))
    });
    cache
}

/// A server that wants a password is asked again with the user's, and gets
/// it from the start after that; nobody else does.
#[test]
fn a_server_that_asks_is_given_credentials() {
    use super::credentials::Login;
    const BASIC: &str = "Basic realm=\"x\"";
    const ME: &str = "Basic bWU6c2VjcmV0";
    let t = Temp::new("login");
    let s = sample(t.path("origin"));
    let get = |cache: &Cache, url: &str| {
        cache.checkout(url, &GitReference::Tag("v2".into()), None, &QUIET)
    };

    // From a helper, told the server and the user name of the URL.
    let cache = cache_with_login(&t, |url, user| {
        assert!(url.starts_with("http://127.0.0.1:"), "{url}");
        assert!(url.ends_with("/new/sample.git"), "{url}");
        (user == Some("me")).then(|| Login {
            user: "me".into(),
            password: "secret".into(),
        })
    });
    let (port, server) =
        serve_http_to(s.origin.dir.clone(), Speaks::V2, 4, Some((BASIC, ME, None)));
    let got = get(
        &cache,
        &format!("http://me@127.0.0.1:{port}/new/sample.git"),
    )
    .unwrap();
    assert_eq!(version(&got), "two");
    let seen = server.join().unwrap();
    assert!(seen[0].ends_with(" -"), "{seen:?}");
    assert!(seen[1..].iter().all(|r| r.ends_with(ME)), "{seen:?}");

    // From the URL, which no message repeats.
    let t = Temp::new("login-url");
    let cache = cache_with_login(&t, |_, _| panic!("the URL has a password"));
    let guard = Some((BASIC, "Basic eW91OnBAc3M=", None));
    let (port, server) = serve_http_to(s.origin.dir.clone(), Speaks::V0, 3 + 2, guard);
    let got = get(&cache, &format!("http://you:p%40ss@127.0.0.1:{port}/new/s")).unwrap();
    assert_eq!(version(&got), "two");
    let wrong = get(&cache, &format!("http://you:wr0ng@127.0.0.1:{port}/new/t"));
    let err = wrong.unwrap_err();
    assert!(err.contains("HTTP 401") && err.contains("helper"), "{err}");
    assert!(!err.contains("wr0ng"), "{err}");
    assert_eq!(server.join().unwrap().len(), 5);

    // A redirect to another server: it has to ask for itself.
    let t = Temp::new("login-moved");
    let cache = cache_with_login(&t, |_, _| None);
    let (other, second) =
        serve_http_to(s.origin.dir.clone(), Speaks::V2, 1, Some((BASIC, ME, None)));
    let (port, first) = serve_http_to(
        s.origin.dir.clone(),
        Speaks::V2,
        2,
        Some((BASIC, ME, Some(other))),
    );
    let url = format!("http://me:secret@127.0.0.1:{port}/old/sample.git");
    let err = get(&cache, &url).unwrap_err();
    assert!(err.contains("HTTP 401"), "{err}");
    assert!(first.join().unwrap()[1].ends_with(ME));
    let seen = second.join().unwrap();
    assert!(seen[0].ends_with(" -"), "{seen:?}");

    // A server that takes something else than a password is not given one.
    let cache = cache_with_login(&t, |_, _| panic!("not asked for a password"));
    let guard = Some(("Bearer x", ME, None));
    let (port, server) = serve_http_to(s.origin.dir.clone(), Speaks::V2, 1, guard);
    let url = format!("http://me:secret@127.0.0.1:{port}/new/sample.git");
    let err = get(&cache, &url).unwrap_err();
    assert!(err.contains("HTTP 401"), "{err}");
    assert!(server.join().unwrap()[0].ends_with(" -"));
}

#[test]
fn http_failures_are_told() {
    let t = Temp::new("http-errors");
    let cache = t.cache();
    // Not a git server: a page.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        for status in ["200 OK", "404 Not Found", "401 Unauthorized"] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).unwrap();
            let body = "<html>hello</html>";
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(head.as_bytes()).unwrap();
        }
    });
    let url = format!("http://127.0.0.1:{port}/page");
    let attempt = || {
        cache
            .checkout(&url, &GitReference::DefaultBranch, None, &QUIET)
            .unwrap_err()
    };
    let err = attempt();
    assert!(err.contains("is not a smart git server"), "{err}");
    let err = attempt();
    assert!(
        err.contains("HTTP 404") && err.contains("no such repository"),
        "{err}"
    );
    let err = attempt();
    assert!(
        err.contains("HTTP 401") && err.contains("authentication"),
        "{err}"
    );
    server.join().unwrap();
    // Nothing was made of it.
    assert!(!t.path("cache/checkouts").exists());
}

/// A small public repository, over the network. Run by hand:
/// `cargo test --bin ship git::tests::clones_a_public_repository -- --ignored --nocapture`
/// (the cache is `$SHIP_GIT_TEST_CACHE`, or a scratch directory).
#[test]
#[ignore = "uses the network"]
fn clones_a_public_repository() {
    let t = Temp::new("network");
    let root = match std::env::var_os("SHIP_GIT_TEST_CACHE") {
        Some(dir) => PathBuf::from(dir),
        None => t.path("cache"),
    };
    let cache = Cache::at(&root);
    let url = "https://github.com/rust-lang/cfg-if";
    let options = Options::default();
    let timed = |what: &str, reference: GitReference, precise: Option<&str>| {
        let start = std::time::Instant::now();
        let got = cache.checkout(url, &reference, precise, &options).unwrap();
        println!(
            "{what}: {} in {:.2?} -> {}",
            got.commit,
            start.elapsed(),
            got.dir.display()
        );
        got
    };

    // A lightweight tag, an annotated one, a branch, and old commits by id.
    let old = timed("tag 1.0.0", GitReference::Tag("1.0.0".into()), None);
    assert_eq!(old.commit, "e60fa1efeab0ec6e90c50d93ec526e1410459c23");
    let tagged = timed("tag v1.0.4", GitReference::Tag("v1.0.4".into()), None);
    assert_eq!(tagged.commit, "3510ca6abea34cbbc702509a4e50ea9709925eda");
    let main = timed("branch main", GitReference::Branch("main".into()), None);
    let head = timed("default branch", GitReference::DefaultBranch, None);
    assert_eq!(main, head);
    let by_id = "5206f545fb32e5d2d2ff78f10c14d3933b7faf26";
    let first = timed("locked commit", GitReference::DefaultBranch, Some(by_id));
    assert_eq!(first.commit, by_id);
    let again = timed(
        "locked commit, again",
        GitReference::DefaultBranch,
        Some(by_id),
    );
    assert_eq!(again, first);
    let offline = Options {
        offline: true,
        quiet: true,
    };
    let start = std::time::Instant::now();
    let cached = cache
        .checkout(
            url,
            &GitReference::Tag("v1.0.4".into()),
            Some(&tagged.commit),
            &offline,
        )
        .unwrap();
    println!("offline, checked out: {:.2?}", start.elapsed());
    assert_eq!(cached, tagged);

    for checkout in [&old, &tagged, &main, &first] {
        let manifest = find_package(&checkout.dir, "cfg-if").unwrap();
        assert_eq!(manifest, checkout.dir.join("Cargo.toml"));
        let package = crate::manifest::Package::load(&manifest).unwrap();
        println!(
            "  {} has cfg-if {}",
            &checkout.commit[..12],
            package.version
        );
        assert!(checkout.dir.join("src/lib.rs").is_file());
    }
    let text = fs::read_to_string(tagged.dir.join("Cargo.toml")).unwrap();
    assert!(text.contains("version = \"1.0.4\""), "{text}");
}
