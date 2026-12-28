//! The resolver with the real registry client, against a registry served
//! on the loopback interface: what is asked of it, and when nothing is.

use super::*;
use crate::install::download;
use crate::registry::{Options, Registry};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Mutex;

/// One tar header block.
fn tar_header(name: &str, size: usize) -> Vec<u8> {
    let mut block = [0u8; 512];
    block[..name.len()].copy_from_slice(name.as_bytes());
    block[100..108].copy_from_slice(b"0000644\0");
    block[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
    block[156] = b'0';
    block[257..263].copy_from_slice(b"ustar\0");
    block[263..265].copy_from_slice(b"00");
    block[148..156].fill(b' ');
    let sum: u32 = block.iter().map(|&b| b as u32).sum();
    block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    block.to_vec()
}

/// A `.crate` file holding `files`.
fn crate_file(top: &str, files: &[(&str, &str)]) -> Vec<u8> {
    let mut tar = Vec::new();
    for (name, text) in files {
        tar.extend(tar_header(&format!("{top}/{name}"), text.len()));
        tar.extend_from_slice(text.as_bytes());
        tar.resize(tar.len().next_multiple_of(512), 0);
    }
    tar.extend_from_slice(&[0u8; 1024]);
    let mut writer = compcol::io::EncoderWriter::new(Vec::new(), compcol::gzip::Encoder::new());
    writer.write_all(&tar).unwrap();
    writer.finish().unwrap()
}

#[derive(Default)]
struct State {
    files: HashMap<String, Vec<u8>>,
    /// The paths requested, in order.
    requests: Vec<String>,
}

/// An HTTP/1.1 server with keep-alive and entity tags.
struct Server {
    url: String,
    state: Arc<Mutex<State>>,
    /// The index lines published so far, by crate.
    index: HashMap<String, String>,
}

impl Server {
    fn start() -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State::default()));
        let shared = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let state = shared.clone();
                std::thread::spawn(move || serve(stream, &state));
            }
        });
        let server = Server {
            url,
            state,
            index: HashMap::new(),
        };
        server.put(
            "/config.json",
            format!("{{\"dl\":\"{}/crates\"}}", server.url).as_bytes(),
        );
        server
    }

    fn put(&self, path: &str, body: &[u8]) {
        self.state
            .lock()
            .unwrap()
            .files
            .insert(path.to_string(), body.to_vec());
    }

    /// Publishes a version: its crate file (a manifest made of `manifest`
    /// and an empty library) and its index line.
    fn publish(&mut self, mut published: Crate, manifest_rest: &str) {
        let top = format!("{}-{}", published.name, published.version);
        let body = crate_file(
            &top,
            &[
                (
                    "Cargo.toml",
                    &manifest(&published.name, &published.version, manifest_rest),
                ),
                ("src/lib.rs", ""),
            ],
        );
        published.checksum = download::hex(&purecrypto::hash::sha256(&body));
        self.put(
            &format!("/crates/{}/{}/download", published.name, published.version),
            &body,
        );
        let lines = self.index.entry(published.name.clone()).or_default();
        lines.push_str(&published.line());
        lines.push('\n');
        let lines = lines.clone();
        self.put(
            &format!("/{}", registry::index::index_path(&published.name)),
            lines.as_bytes(),
        );
    }

    fn requests(&self) -> Vec<String> {
        self.state.lock().unwrap().requests.clone()
    }

    fn options(&self, root: PathBuf) -> Options {
        Options {
            index_url: self.url.clone(),
            ..Options::new(root)
        }
    }
}

fn serve(mut stream: TcpStream, state: &Mutex<State>) {
    loop {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            match stream.read(&mut byte) {
                Ok(1) => head.push(byte[0]),
                _ => return,
            }
        }
        let head = String::from_utf8_lossy(&head).into_owned();
        let path = head.split(' ').nth(1).unwrap_or("").to_string();
        let if_none_match = head
            .lines()
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.eq_ignore_ascii_case("if-none-match"))
            .map(|(_, v)| v.trim().to_string());
        let (status, headers, body) = {
            let mut state = state.lock().unwrap();
            state.requests.push(path.clone());
            match state.files.get(&path) {
                None => (404, String::new(), Vec::new()),
                Some(body) => {
                    let etag = format!(
                        "\"{}\"",
                        &download::hex(&purecrypto::hash::sha256(body))[..16]
                    );
                    let header = format!("ETag: {etag}\r\n");
                    if if_none_match == Some(etag) {
                        (304, header, Vec::new())
                    } else {
                        (200, header, body.clone())
                    }
                }
            }
        };
        let length = if status == 304 {
            String::new()
        } else {
            format!("Content-Length: {}\r\n", body.len())
        };
        let head = format!("HTTP/1.1 {status} Whatever\r\n{headers}{length}\r\n");
        if stream.write_all(head.as_bytes()).is_err() || stream.write_all(&body).is_err() {
            return;
        }
    }
}

#[test]
fn a_complete_lock_asks_the_registry_nothing() {
    let temp = Temp::new("server");
    temp.package(
        "ws",
        &manifest(
            "root",
            "0.1.0",
            "[dependencies]\na = \"1\"\nmac = \"1\"\n\
             [target.'cfg(windows)'.dependencies]\nwin = \"1\"\n",
        ),
    );
    let mut server = Server::start();
    server.publish(
        krate("a", "1.0.0").dep(dep("b", "1")),
        "[dependencies]\nb = \"1\"\n",
    );
    server.publish(krate("b", "1.0.0"), "");
    server.publish(krate("b", "1.1.0"), "");
    server.publish(krate("mac", "1.0.0"), "[lib]\nproc-macro = true\n");
    server.publish(krate("win", "1.0.0"), "");
    let ws = Workspace::load(&temp.dir("ws"), None).unwrap();
    let cache = temp.dir("registry");
    let options = ResolveOptions::default();

    // Cold: one index file per package, in two batches.
    let registry = Registry::with_options(server.options(cache.clone()));
    let mut batches = Vec::new();
    let resolved = resolve_workspace(&ws, &registry, &options, &mut |p| {
        if p.done == p.total {
            batches.push(p.total);
        }
    })
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        versions(&resolved),
        ["a 1.0.0", "b 1.1.0", "mac 1.0.0", "root 0.1.0", "win 1.0.0"]
    );
    assert_eq!(resolved.lock_status(), LockStatus::Created);
    assert_eq!(registry.stats().index_requests, 4);
    assert_eq!(batches, [3, 1]);
    assert!(resolved.write_lock().unwrap());
    let asked = server.requests().len();
    assert_eq!(asked, 4);

    // Warm, with the lock file: not one request.
    let registry = Registry::with_options(server.options(cache.clone()));
    let resolved = resolve_workspace(&ws, &registry, &options, &mut |_| {}).unwrap();
    assert_eq!(resolved.lock_status(), LockStatus::Unchanged);
    assert_eq!(registry.stats(), registry::Stats::default());
    assert_eq!(server.requests().len(), asked);
    assert!(!resolved.write_lock().unwrap());

    // The code of what a Linux build needs: `win` is left alone.
    let linux = CfgSet::from_rustc("unix\ntarget_os=\"linux\"\n").unwrap();
    let linux = TargetCfg {
        triple: "x86_64-unknown-linux-gnu",
        cfg: &linux,
    };
    let members = resolved.default_members();
    let needed = resolved.reachable(&members, false, &[linux]);
    let mut sources = Sources::with_registry(&registry);
    let mut finished = Vec::new();
    let packages = load_packages(&resolved, &needed, &mut sources, &mut |p| {
        finished.extend(p.finished.map(str::to_string));
    })
    .unwrap_or_else(|e| panic!("{e}"));
    finished.sort();
    assert_eq!(finished, ["a-1.0.0", "b-1.1.0", "mac-1.0.0"]);
    assert_eq!(registry.stats().crate_downloads, 3);
    assert_eq!(registry.stats().index_requests, 1, "config.json");
    assert_eq!(packages.len(), 4);
    let id = |name: &str| {
        let package = resolved
            .packages()
            .iter()
            .find(|p| p.id.name == name)
            .unwrap();
        package.id.clone()
    };
    assert!(packages.is_proc_macro(&id("mac")));
    assert!(!packages.is_proc_macro(&id("a")));
    assert_eq!(packages.lib_name(&id("a")).as_deref(), Some("a"));
    assert_eq!(
        packages.get(&id("b")).unwrap().dir,
        cache.join("src").join("b-1.1.0")
    );
    assert_eq!(packages.get(&id("root")).unwrap().dir, temp.dir("ws"));
    assert!(packages.get(&id("win")).is_none());

    // Features, with what the manifests say: the macro is for the host.
    let cli = CliFeatures::default();
    let request = FeatureRequest {
        members: &members,
        cli: &cli,
        dev: false,
        target: linux,
        host: linux,
    };
    let build = resolve_features(&resolved, &packages, &request).unwrap();
    let units: Vec<String> = build
        .packages()
        .map(|p| format!("{} {:?}", p.id.name, p.context))
        .collect();
    assert_eq!(units, ["a Target", "b Target", "mac Host", "root Target"]);

    // Everything is there now: a new run downloads nothing.
    let asked = server.requests().len();
    let registry = Registry::with_options(server.options(cache.clone()));
    let resolved = resolve_workspace(&ws, &registry, &options, &mut |_| {}).unwrap();
    let mut sources = Sources::with_registry(&registry);
    let again = load_packages(&resolved, &needed, &mut sources, &mut |_| {}).unwrap();
    assert_eq!(again.len(), 4);
    assert_eq!(registry.stats(), registry::Stats::default());
    assert_eq!(server.requests().len(), asked);

    // Offline: the same from the cache; what it lacks is named.
    let offline = |root: PathBuf| {
        Registry::with_options(Options {
            offline: true,
            ..server.options(root)
        })
    };
    let registry = offline(cache.clone());
    let resolved = resolve_workspace(&ws, &registry, &options, &mut |_| {}).unwrap();
    assert_eq!(resolved.lock_status(), LockStatus::Unchanged);
    let windows = CfgSet::from_rustc("windows\n").unwrap();
    let windows = TargetCfg {
        triple: "x86_64-pc-windows-msvc",
        cfg: &windows,
    };
    let needed = resolved.reachable(&members, false, &[windows, linux]);
    let mut sources = Sources::with_registry(&registry);
    match load_packages(&resolved, &needed, &mut sources, &mut |_| {}) {
        Err(ResolveError::Offline(missing)) => {
            assert_eq!(missing.len(), 1, "{missing:?}");
            assert!(missing[0].contains("win"), "{missing:?}");
        }
        other => panic!("{:?}", other.map(|set| set.len())),
    }
    let registry = offline(temp.dir("empty"));
    fs::remove_file(temp.dir("ws/Cargo.lock")).unwrap();
    match resolve_workspace(&ws, &registry, &options, &mut |_| {}) {
        Err(ResolveError::Offline(missing)) => assert_eq!(
            missing,
            [
                "the index entry of crate `a`",
                "the index entry of crate `mac`",
                "the index entry of crate `win`",
            ]
        ),
        other => panic!("{:?}", other.map(|r| versions(&r))),
    }
    assert_eq!(server.requests().len(), asked);

    // `--locked` without a lock file, through the same entry point.
    let registry = Registry::with_options(server.options(cache));
    let locked = ResolveOptions {
        locked: true,
        ..ResolveOptions::default()
    };
    assert!(matches!(
        resolve_workspace(&ws, &registry, &locked, &mut |_| {}),
        Err(ResolveError::Locked { missing: true, .. })
    ));
}

/// The lock file entry of the package `name`.
fn lock_entry(lock: &str, name: &str) -> String {
    lock.split("\n\n")
        .find(|entry| entry.contains(&format!("name = \"{name}\"")))
        .unwrap_or_else(|| panic!("no {name} in {lock}"))
        .to_string()
}

#[test]
fn another_registry_of_the_configuration() {
    let temp = Temp::new("other-registry");
    temp.package(
        "ws",
        &manifest(
            "root",
            "0.1.0",
            "[dependencies]\na = \"1\"\nx = { version = \"1\", registry = \"mine\" }\n\
             [patch.mine]\ny = { path = \"../y\" }\n",
        ),
    );
    temp.package("y", &manifest("y", "1.0.9", ""));
    let mut main = Server::start();
    main.publish(krate("a", "1.0.0"), "");
    main.publish(krate("y", "3.0.0"), "");
    let mut mine = Server::start();
    mine.publish(
        krate("x", "1.0.0").dep(dep("y", "1")).dep(dep("z", "1")),
        "[dependencies]\ny = \"1\"\nz = \"1\"\n",
    );
    mine.publish(krate("y", "1.0.0"), "");
    mine.publish(krate("z", "1.0.0"), "");
    let ws = Workspace::load(&temp.dir("ws"), None).unwrap();
    let cache = temp.dir("registry").join("crates.io");
    let index = format!("sparse+{}/", mine.url);
    let options = |offline: bool| Options {
        registries: vec![("mine".to_string(), index.clone())],
        offline,
        ..main.options(cache.clone())
    };

    let registry = Registry::with_options(options(false));
    let resolved = resolve_workspace(&ws, &registry, &ResolveOptions::default(), &mut |_| {})
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        versions(&resolved),
        ["a 1.0.0", "root 0.1.0", "x 1.0.0", "y 1.0.9", "z 1.0.0"]
    );
    // The lock file names the registry by its index, as cargo does; the
    // patch of that registry is a local package.
    assert!(resolved.write_lock().unwrap());
    let lock = fs::read_to_string(temp.dir("ws/Cargo.lock")).unwrap();
    let source = format!("source = \"sparse+{}/\"", mine.url);
    assert!(lock_entry(&lock, "x").contains(&source), "{lock}");
    assert!(lock_entry(&lock, "z").contains(&source), "{lock}");
    assert!(
        lock_entry(&lock, "a").contains("registry+https://github.com/rust-lang/crates.io-index")
    );
    assert!(!lock_entry(&lock, "y").contains("source"), "{lock}");
    assert!(mine.requests().iter().all(|path| !path.contains("/a")));
    assert!(main.requests().iter().all(|path| !path.ends_with("/x")));

    // Its packages are kept apart from those of crates.io.
    let members = resolved.default_members();
    let cfg = CfgSet::from_rustc("unix\n").unwrap();
    let linux = TargetCfg {
        triple: "x86_64-unknown-linux-gnu",
        cfg: &cfg,
    };
    let needed = resolved.reachable(&members, false, &[linux]);
    let said = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let listen = |sources: &mut Sources<'_>| {
        let said = said.clone();
        sources.on_status(Box::new(move |verb, text| {
            said.borrow_mut().push(format!("{verb} {text}"));
        }));
    };
    let mut sources = Sources::with_registry(&registry);
    listen(&mut sources);
    let packages = load_packages(&resolved, &needed, &mut sources, &mut |_| {})
        .unwrap_or_else(|e| panic!("{e}"));
    drop(sources);
    // Each crate that arrived is said, with its registry when that is
    // not crates.io, as cargo names it.
    let mut lines = said.take();
    lines.sort();
    assert_eq!(
        lines,
        [
            "Downloaded a v1.0.0",
            "Downloaded x v1.0.0 (registry `mine`)",
            "Downloaded z v1.0.0 (registry `mine`)",
        ]
    );
    let id_of = |name: &str| {
        let mut all = resolved.packages().iter();
        all.find(|p| p.id.name == name).unwrap().id.clone()
    };
    assert_eq!(resolved.describe(&id_of("a")), "a v1.0.0");
    assert_eq!(resolved.describe(&id_of("x")), "x v1.0.0 (registry `mine`)");
    assert_eq!(
        resolved.describe(&id_of("y")),
        format!("y v1.0.9 ({})", temp.dir("y").display())
    );
    // So is each index, once, when it is first asked.
    let again = Registry::with_options(options(false));
    let mut sources = Sources::with_registry(&again);
    listen(&mut sources);
    resolve(
        &ws,
        None,
        &mut sources,
        &ResolveOptions::default(),
        &mut |_| {},
    )
    .unwrap_or_else(|e| panic!("{e}"));
    drop(sources);
    let mut lines = said.take();
    lines.sort();
    assert_eq!(lines, ["Updating `mine` index", "Updating crates.io index"]);
    let dir_of = |name: &str| {
        let id = &resolved
            .packages()
            .iter()
            .find(|p| p.id.name == name)
            .unwrap()
            .id;
        packages.get(id).unwrap().dir.clone()
    };
    assert_eq!(dir_of("a"), cache.join("src").join("a-1.0.0"));
    let x = dir_of("x");
    assert!(
        x.ends_with("src/x-1.0.0") && !x.starts_with(&cache),
        "{x:?}"
    );
    assert!(x.starts_with(temp.dir("registry")), "{x:?}");

    // With the lock file and the caches, offline: nothing is asked.
    let asked = (main.requests().len(), mine.requests().len());
    let registry = Registry::with_options(options(true));
    let resolved = resolve_workspace(&ws, &registry, &ResolveOptions::default(), &mut |_| {})
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(resolved.lock_status(), LockStatus::Unchanged);
    let mut sources = Sources::with_registry(&registry);
    load_packages(&resolved, &needed, &mut sources, &mut |_| {}).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(asked, (main.requests().len(), mine.requests().len()));

    // A registry nothing configures, and one with a git index.
    temp.package(
        "ws",
        &manifest(
            "root",
            "0.1.0",
            "[dependencies]\nx = { version = \"1\", registry = \"nope\" }\n",
        ),
    );
    let ws = Workspace::load(&temp.dir("ws"), None).unwrap();
    let error = resolve_workspace(&ws, &registry, &ResolveOptions::default(), &mut |_| {})
        .map(|r| versions(&r))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("registry index was not found in any configuration: `nope`"),
        "{error}"
    );
    let registry = Registry::with_options(Options {
        registries: vec![(
            "nope".to_string(),
            "https://example.com/index.git".to_string(),
        )],
        ..options(true)
    });
    let error = resolve_workspace(&ws, &registry, &ResolveOptions::default(), &mut |_| {})
        .map(|r| versions(&r))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("registries with a git index") && error.contains("not supported yet"),
        "{error}"
    );
}

/// Writes the unpacked package `name` in `dir`, with its checksums.
fn vendor(temp: &Temp, dir: &str, name: &str, version: &str, rest: &str, checksum: &str) {
    let files = [
        ("Cargo.toml", manifest(name, version, rest)),
        ("src/lib.rs", "pub fn f() {}\n".to_string()),
    ];
    let mut sums = Vec::new();
    for (path, text) in &files {
        temp.file(&format!("{dir}/{path}"), text);
        sums.push(format!(
            "\"{path}\":\"{}\"",
            download::hex(&purecrypto::hash::sha256(text.as_bytes()))
        ));
    }
    temp.file(
        &format!("{dir}/.cargo-checksum.json"),
        &format!(
            "{{\"files\":{{{}}},\"package\":\"{checksum}\"}}",
            sums.join(",")
        ),
    );
}

#[test]
fn a_directory_in_place_of_crates_io() {
    let temp = Temp::new("directory-source");
    temp.package(
        "ws",
        &manifest("root", "0.1.0", "[dependencies]\na = \"1\"\n"),
    );
    let sum = |c: char| c.to_string().repeat(64);
    vendor(
        &temp,
        "vendor/a",
        "a",
        "1.2.0",
        "[dependencies]\nb = \"0.3\"\n",
        &sum('a'),
    );
    vendor(&temp, "vendor/a-1.0.0", "a", "1.0.0", "", &sum('c'));
    vendor(&temp, "vendor/b", "b", "0.3.1", "", &sum('b'));
    vendor(&temp, "vendor/ab", "ab", "1.0.0", "", &sum('d'));
    let ws = Workspace::load(&temp.dir("ws"), None).unwrap();
    // Offline, and with an index nothing listens at: it is never asked.
    let registry = Registry::with_options(Options {
        replacement: Some(temp.dir("vendor")),
        offline: true,
        index_url: "http://127.0.0.1:9".to_string(),
        ..Options::new(temp.dir("registry"))
    });
    let resolved = resolve_workspace(&ws, &registry, &ResolveOptions::default(), &mut |_| {})
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(versions(&resolved), ["a 1.2.0", "b 0.3.1", "root 0.1.0"]);
    assert!(resolved.write_lock().unwrap());
    let lock = fs::read_to_string(temp.dir("ws/Cargo.lock")).unwrap();
    assert_eq!(
        lock_entry(&lock, "a"),
        format!(
            "[[package]]\nname = \"a\"\nversion = \"1.2.0\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
             checksum = \"{}\"\ndependencies = [\n \"b\",\n]",
            sum('a')
        )
    );
    let resolved = resolve_workspace(&ws, &registry, &ResolveOptions::default(), &mut |_| {})
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(resolved.lock_status(), LockStatus::Unchanged);

    // The packages are used where they are, once their files are checked.
    let members = resolved.default_members();
    let cfg = CfgSet::from_rustc("unix\n").unwrap();
    let linux = TargetCfg {
        triple: "x86_64-unknown-linux-gnu",
        cfg: &cfg,
    };
    let needed = resolved.reachable(&members, false, &[linux]);
    let said = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let mut sources = Sources::with_registry(&registry);
    let heard = said.clone();
    sources.on_status(Box::new(move |verb, text| {
        heard.borrow_mut().push(format!("{verb} {text}"));
    }));
    let packages = load_packages(&resolved, &needed, &mut sources, &mut |_| {})
        .unwrap_or_else(|e| panic!("{e}"));
    // A directory of unpacked packages has nothing to say.
    assert!(said.borrow().is_empty(), "{:?}", said.borrow());
    let a = &resolved
        .packages()
        .iter()
        .find(|p| p.id.name == "a")
        .unwrap()
        .id;
    assert_eq!(packages.get(a).unwrap().dir, temp.dir("vendor/a"));
    temp.file("vendor/b/src/lib.rs", "pub fn changed() {}\n");
    let mut sources = Sources::with_registry(&registry);
    let error = load_packages(&resolved, &needed, &mut sources, &mut |_| {})
        .map(|set| set.len())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("the listed checksum of") && error.contains("has changed"),
        "{error}"
    );
}

#[test]
fn a_local_registry_in_place_of_crates_io() {
    let temp = Temp::new("local-registry");
    temp.package(
        "ws",
        &manifest("root", "0.1.0", "[dependencies]\na = \"1\"\n"),
    );
    let body = crate_file(
        "a-1.0.0",
        &[
            ("Cargo.toml", &manifest("a", "1.0.0", "")),
            ("src/lib.rs", ""),
        ],
    );
    let mut published = krate("a", "1.0.0");
    published.checksum = download::hex(&purecrypto::hash::sha256(&body));
    let local = temp.dir("local");
    fs::create_dir_all(local.join("index/1")).unwrap();
    fs::write(local.join("index/1/a"), published.line() + "\n").unwrap();
    fs::write(local.join("a-1.0.0.crate"), &body).unwrap();
    let ws = Workspace::load(&temp.dir("ws"), None).unwrap();
    let registry = Registry::with_options(Options {
        local: Some(local.clone()),
        offline: true,
        index_url: "http://127.0.0.1:9".to_string(),
        ..Options::new(temp.dir("registry"))
    });
    let resolved = resolve_workspace(&ws, &registry, &ResolveOptions::default(), &mut |_| {})
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(versions(&resolved), ["a 1.0.0", "root 0.1.0"]);
    let members = resolved.default_members();
    let cfg = CfgSet::from_rustc("unix\n").unwrap();
    let linux = TargetCfg {
        triple: "x86_64-unknown-linux-gnu",
        cfg: &cfg,
    };
    let needed = resolved.reachable(&members, false, &[linux]);
    let said = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let mut sources = Sources::with_registry(&registry);
    let heard = said.clone();
    sources.on_status(Box::new(move |verb, text| {
        heard.borrow_mut().push(format!("{verb} {text}"));
    }));
    let packages = load_packages(&resolved, &needed, &mut sources, &mut |_| {})
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        *said.borrow(),
        [format!(
            "Unpacking a v1.0.0 (registry `{}`)",
            local.display()
        )]
    );
    let a = &resolved
        .packages()
        .iter()
        .find(|p| p.id.name == "a")
        .unwrap()
        .id;
    assert_eq!(
        packages.get(a).unwrap().dir,
        temp.dir("registry").join("src").join("a-1.0.0")
    );
    assert_eq!(registry.stats(), registry::Stats::default());

    // A crate file that is not the one of the index is refused.
    fs::remove_dir_all(temp.dir("registry")).unwrap();
    fs::write(local.join("a-1.0.0.crate"), b"something else").unwrap();
    let registry = Registry::with_options(registry.options().clone());
    let mut sources = Sources::with_registry(&registry);
    let error = load_packages(&resolved, &needed, &mut sources, &mut |_| {})
        .map(|set| set.len())
        .unwrap_err()
        .to_string();
    assert!(error.contains("checksum"), "{error}");
}
