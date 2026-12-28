//! Tests of the registry client. All offline: a server on the loopback
//! interface hands out a synthetic index and synthetic crate files. The one
//! test that talks to crates.io is `#[ignore]`d.

use super::index::{check_name, check_version, index_path, parse_file, parse_line, prefix};
use super::*;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

// ─── Building crate files ───────────────────────────────────────────────

/// One tar header block (and nothing else): `flag` is the entry type.
fn tar_header(name: &str, size: usize, mode: u32, flag: u8, link: &str) -> Vec<u8> {
    let mut block = [0u8; 512];
    block[..name.len()].copy_from_slice(name.as_bytes());
    block[100..108].copy_from_slice(format!("{mode:07o}\0").as_bytes());
    block[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
    block[156] = flag;
    block[157..157 + link.len()].copy_from_slice(link.as_bytes());
    block[257..263].copy_from_slice(b"ustar\0");
    block[263..265].copy_from_slice(b"00");
    block[148..156].fill(b' ');
    let sum: u32 = block.iter().map(|&b| b as u32).sum();
    block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    block.to_vec()
}

/// An entry of a tar archive under construction.
enum Entry<'a> {
    File(&'a str, u32, &'a [u8]),
    Dir(&'a str),
}

fn tar(entries: &[Entry]) -> Vec<u8> {
    let mut out = Vec::new();
    for entry in entries {
        match entry {
            Entry::File(name, mode, data) => {
                out.extend(tar_header(name, data.len(), *mode, b'0', ""));
                out.extend_from_slice(data);
                out.resize(out.len().next_multiple_of(512), 0);
            }
            Entry::Dir(name) => out.extend(tar_header(name, 0, 0o755, b'5', "")),
        }
    }
    out.extend_from_slice(&[0u8; 1024]);
    out
}

fn gz(data: &[u8]) -> Vec<u8> {
    let mut writer = compcol::io::EncoderWriter::new(Vec::new(), compcol::gzip::Encoder::new());
    writer.write_all(data).unwrap();
    writer.finish().unwrap()
}

fn sha256(data: &[u8]) -> String {
    download::hex(&purecrypto::hash::sha256(data))
}

/// The crate file of a small crate.
fn crate_file(name: &str, version: &str) -> Vec<u8> {
    let top = format!("{name}-{version}");
    gz(&tar(&[
        Entry::File(
            &format!("{top}/Cargo.toml"),
            0o644,
            format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\n").as_bytes(),
        ),
        Entry::Dir(&format!("{top}/src/")),
        Entry::File(&format!("{top}/src/lib.rs"), 0o644, b"pub fn hello() {}\n"),
        Entry::File(&format!("{top}/build.sh"), 0o755, b"#!/bin/sh\n"),
        // cargo's marker, should a crate file carry one: not unpacked.
        Entry::File(&format!("{top}/.cargo-ok"), 0o644, b"ok"),
    ]))
}

/// An index line for `name` `version`, with `extra` members.
fn line(name: &str, version: &str, cksum: &str, extra: &str) -> String {
    format!(
        "{{\"name\":\"{name}\",\"vers\":\"{version}\",\"deps\":[],\"cksum\":\"{cksum}\",\"features\":{{}},\"yanked\":false{extra}}}\n"
    )
}

// ─── A scratch directory ────────────────────────────────────────────────

struct Temp(PathBuf);

impl Temp {
    fn new(tag: &str) -> Temp {
        let dir =
            std::env::temp_dir().join(format!("shiprust-registry-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Temp(dir.canonicalize().unwrap())
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// ─── A registry server ──────────────────────────────────────────────────

#[derive(Default)]
struct State {
    /// Path → body.
    files: HashMap<String, Vec<u8>>,
    /// The request heads received, in order.
    requests: Vec<String>,
    /// Path → status to answer instead, this many times.
    failures: HashMap<String, (u16, usize)>,
    /// Path → status to answer always.
    statuses: HashMap<String, u16>,
    /// Send `Last-Modified` (this value) instead of `ETag`.
    last_modified: Option<String>,
    /// Compress bodies for clients that accept gzip.
    gzip: bool,
    /// Wait this long before answering.
    delay: Duration,
}

/// An HTTP/1.1 server on the loopback interface, with keep-alive, entity
/// tags and conditional requests.
struct Server {
    url: String,
    state: Arc<Mutex<State>>,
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
        let server = Server { url, state };
        // The download URLs are `<url>/crates/<name>/<version>/download`.
        server.put(
            "/config.json",
            format!("{{\"dl\":\"{}/crates\",\"api\":\"{0}\"}}", server.url).as_bytes(),
        );
        server
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn put(&self, path: &str, body: &[u8]) {
        self.state().files.insert(path.to_string(), body.to_vec());
    }

    /// Publishes a crate: its index file (given whole) is not touched; the
    /// crate file is served and its index line returned.
    fn publish(&self, name: &str, version: &str) -> (CrateRef, String) {
        let body = crate_file(name, version);
        let cksum = sha256(&body);
        self.put(&format!("/crates/{name}/{version}/download"), &body);
        let krate = CrateRef {
            name: name.to_string(),
            version: version.to_string(),
            checksum: cksum.clone(),
        };
        (krate, line(name, version, &cksum, ""))
    }

    /// Publishes one version of a crate, index file included.
    fn publish_one(&self, name: &str, version: &str) -> CrateRef {
        let (krate, line) = self.publish(name, version);
        self.put(&format!("/{}", index_path(name)), line.as_bytes());
        krate
    }

    /// The request heads for `path`.
    fn requests(&self, path: &str) -> Vec<String> {
        let first = format!("GET {path} ");
        self.state()
            .requests
            .iter()
            .filter(|r| r.starts_with(&first))
            .cloned()
            .collect()
    }

    fn request_count(&self) -> usize {
        self.state().requests.len()
    }

    fn registry(&self, temp: &Temp) -> Registry {
        Registry::with_options(self.options(temp))
    }

    fn options(&self, temp: &Temp) -> Options {
        Options {
            index_url: self.url.clone(),
            ..Options::new(temp.0.join("registry"))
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
        let header = |name: &str| {
            head.lines()
                .filter_map(|l| l.split_once(':'))
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.trim().to_string())
        };
        let (answer, delay) = {
            let mut state = state.lock().unwrap();
            state.requests.push(head.clone());
            let failure = match state.failures.get_mut(&path) {
                Some((status, left)) if *left > 0 => {
                    *left -= 1;
                    Some(*status)
                }
                _ => state.statuses.get(&path).copied(),
            };
            let answer = match (failure, state.files.get(&path)) {
                (Some(status), _) => (status, String::new(), Vec::new()),
                (None, None) => (404, String::new(), Vec::new()),
                (None, Some(body)) => {
                    let etag = format!("\"{}\"", &sha256(body)[..16]);
                    let (validator, current) = match &state.last_modified {
                        Some(date) => (
                            format!("Last-Modified: {date}\r\n"),
                            header("if-modified-since").as_ref() == Some(date),
                        ),
                        None => (
                            format!("ETag: {etag}\r\n"),
                            header("if-none-match") == Some(etag),
                        ),
                    };
                    let accepts_gzip =
                        header("accept-encoding").is_some_and(|v| v.contains("gzip"));
                    if current {
                        (304, validator, Vec::new())
                    } else if state.gzip && accepts_gzip {
                        (200, validator + "Content-Encoding: gzip\r\n", gz(body))
                    } else {
                        (200, validator, body.clone())
                    }
                }
            };
            (answer, state.delay)
        };
        std::thread::sleep(delay);
        let (status, headers, body) = answer;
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

fn no_progress() -> impl FnMut(Progress<'_>) {
    |_| {}
}

// ─── The index format ───────────────────────────────────────────────────

#[test]
fn path_scheme() {
    assert_eq!(index_path("a"), "1/a");
    assert_eq!(index_path("Ab"), "2/ab");
    assert_eq!(index_path("syn"), "3/s/syn");
    assert_eq!(index_path("Syn"), "3/s/syn");
    assert_eq!(index_path("serde"), "se/rd/serde");
    assert_eq!(index_path("Inflector"), "in/fl/inflector");
    assert_eq!(index_path("cfg-if"), "cf/g-/cfg-if");
    assert_eq!(index_path("rand_core"), "ra/nd/rand_core");
    assert_eq!(prefix("Inflector"), "In/fl");
    assert_eq!(prefix("a"), "1");
    assert_eq!(prefix("syn"), "3/s");
}

#[test]
fn names_and_versions() {
    for name in ["a", "serde", "cfg-if", "rand_core", "3d", "Inflector"] {
        check_name(name).unwrap();
    }
    for name in [
        "",
        "../x",
        "a/b",
        "a.b",
        "-a",
        "_a",
        "é",
        "a b",
        "nul",
        "AUX",
        "com1",
        &"x".repeat(65),
    ] {
        check_name(name).unwrap_err();
    }
    for version in ["1.0.0", "0.1.0-alpha.1", "1.0.0+build.5", "1.0.0-rc.1+b"] {
        check_version(version).unwrap();
    }
    for version in ["", "..", "v1", "1/2", "1.0.0 ", "1.0\\0", ".1"] {
        check_version(version).unwrap_err();
    }
}

#[test]
fn download_urls() {
    let krate = CrateRef {
        name: "Inflector".into(),
        version: "0.11.4".into(),
        checksum: "ab".repeat(32),
    };
    let config = |dl: &str| RegistryConfig {
        dl: dl.into(),
        api: None,
        auth_required: false,
    };
    // No marker: cargo's default path is appended.
    assert_eq!(
        config("https://static.crates.io/crates").download_url(&krate),
        "https://static.crates.io/crates/Inflector/0.11.4/download"
    );
    assert_eq!(
        config("https://x/{prefix}/{crate}/{crate}-{version}.crate").download_url(&krate),
        "https://x/In/fl/Inflector/Inflector-0.11.4.crate"
    );
    assert_eq!(
        config("https://x/{lowerprefix}/{sha256-checksum}").download_url(&krate),
        format!("https://x/in/fl/{}", "ab".repeat(32))
    );

    let parsed = RegistryConfig::parse(
        r#"{"dl":"https://static.crates.io/crates","api":"https://crates.io"}"#,
    )
    .unwrap();
    assert_eq!(parsed.dl, "https://static.crates.io/crates");
    assert_eq!(parsed.api.as_deref(), Some("https://crates.io"));
    assert!(!parsed.auth_required);
    assert!(
        RegistryConfig::parse(r#"{"dl":"x","auth-required":true}"#)
            .unwrap()
            .auth_required
    );
    RegistryConfig::parse(r#"{"api":"x"}"#).unwrap_err();
    RegistryConfig::parse("not json").unwrap_err();
}

#[test]
fn parses_index_lines() {
    let cksum = "0123456789abcdef".repeat(4);
    let text = format!(
        r#"{{"name":"demo","vers":"0.1.0","deps":[],"cksum":"{cksum}","features":{{}},"yanked":false}}
{{"name":"demo","vers":"0.2.0","deps":[
  {{"name":"serde","req":"^1.0","features":["derive"],"optional":true,"default_features":false,"target":null,"kind":"normal"}},
  {{"name":"json","req":"^1","features":[],"optional":false,"default_features":true,"target":"cfg(unix)","kind":"dev","registry":"https://example.com/index","package":"serde_json"}},
  {{"name":"cc","req":">=1.0, <2","kind":"build"}}
 ],"cksum":"{cksum}","features":{{"default":["std"],"std":[]}},"features2":{{"serde":["dep:serde"],"std":["serde?/std"]}},"yanked":true,"links":"demo","rust_version":"1.70","v":2}}

{{"name":"demo","vers":"0.3.0","deps":[],"cksum":"{cksum}","features":{{}},"yanked":false,"v":3}}
this line is not JSON
{{"name":"demo","vers":"0.4.0","deps":[],"cksum":"short","features":{{}},"yanked":false}}
{{"name":"demo","vers":"0.5.0","deps":[{{"name":"x","req":"1","kind":"weird"}}],"cksum":"{cksum}"}}
{{"name":"demo","vers":"0.6.0","cksum":"{cksum}","yanked":null,"links":null}}
"#
    )
    // The second entry is written on several lines above for readability.
    .replace("[\n  ", "[")
    .replace(",\n  ", ",")
    .replace("\n ]", "]");
    let file = parse_file(&text);
    // Left out: `v` 3, the line that is not JSON, the bad checksum, the
    // unknown dependency kind.
    assert_eq!(file.skipped, 4);
    let versions: Vec<&str> = file.entries.iter().map(|e| e.vers.as_str()).collect();
    assert_eq!(versions, ["0.1.0", "0.2.0", "0.6.0"]);

    let first = &file.entries[0];
    assert_eq!((first.name.as_str(), first.v), ("demo", 1));
    assert!(!first.yanked && first.deps.is_empty() && first.features.is_empty());
    assert_eq!(
        (first.links.as_ref(), first.rust_version.as_ref()),
        (None, None)
    );
    assert_eq!(first.crate_ref().dir_name(), "demo-0.1.0");
    assert_eq!(first.crate_ref().checksum, cksum);

    let second = &file.entries[1];
    assert!(second.yanked);
    assert_eq!(second.v, 2);
    assert_eq!(second.links.as_deref(), Some("demo"));
    assert_eq!(second.rust_version.as_deref(), Some("1.70"));
    // `features2` is merged into `features`, extending a feature in both.
    let features: Vec<(&str, Vec<&str>)> = second
        .features
        .iter()
        .map(|(k, v)| (k.as_str(), v.iter().map(String::as_str).collect()))
        .collect();
    assert_eq!(
        features,
        [
            ("default", vec!["std"]),
            ("serde", vec!["dep:serde"]),
            ("std", vec!["serde?/std"]),
        ]
    );
    let [serde, json, cc] = second.deps.as_slice() else {
        panic!("three dependencies expected");
    };
    assert_eq!(serde.crate_name(), "serde");
    assert_eq!(serde.req, "^1.0");
    assert_eq!(serde.features, ["derive"]);
    assert!(serde.optional && !serde.default_features);
    assert_eq!(serde.kind, DepKind::Normal);
    assert_eq!(
        (serde.target.as_ref(), serde.registry.as_ref()),
        (None, None)
    );
    // A renamed dependency: `json` in the manifest, `serde_json` in the
    // registry.
    assert_eq!(
        (json.name.as_str(), json.crate_name()),
        ("json", "serde_json")
    );
    assert_eq!(json.package.as_deref(), Some("serde_json"));
    assert_eq!(json.target.as_deref(), Some("cfg(unix)"));
    assert_eq!(json.kind, DepKind::Dev);
    assert_eq!(json.registry.as_deref(), Some("https://example.com/index"));
    // Members left out take their defaults.
    assert_eq!(cc.kind, DepKind::Build);
    assert!(!cc.optional && cc.default_features && cc.features.is_empty());
    assert_eq!(cc.req, ">=1.0, <2");

    // A member of the wrong type makes the line unusable.
    assert!(parse_line(&line("demo", "1.0.0", &cksum, "")).is_some());
    assert!(parse_line(&line("demo", "1.0.0", &cksum, ",\"links\":5")).is_none());
    assert!(parse_line(&line("demo", "1.0.0", &cksum, ",\"v\":\"2\"")).is_none());
    assert!(parse_line(&line("../demo", "1.0.0", &cksum, "")).is_none());
    assert!(parse_line(&line("demo", "../1.0.0", &cksum, "")).is_none());
}

// ─── The index, over HTTP ───────────────────────────────────────────────

#[test]
fn queries_and_revalidates() {
    let temp = Temp::new("revalidate");
    let server = Server::start();
    let cksum = "ab".repeat(32);
    let v1 = line("demo", "0.1.0", &cksum, "");
    server.put("/de/mo/demo", v1.as_bytes());

    // Cold: a plain request; the file is cached.
    let registry = server.registry(&temp);
    let lookup = registry.query("demo").unwrap();
    assert_eq!(lookup.entries().len(), 1);
    assert_eq!(lookup.entries()[0].vers, "0.1.0");
    let requests = server.requests("/de/mo/demo");
    assert_eq!(requests.len(), 1);
    let head = requests[0].to_ascii_lowercase();
    assert!(!head.contains("if-none-match") && !head.contains("if-modified-since"));
    assert!(temp.0.join("registry/index/de/mo/demo").is_file());
    // Asked again of the same registry: no request. Any case of the name.
    assert_eq!(registry.query("Demo").unwrap(), lookup);
    assert_eq!(server.requests("/de/mo/demo").len(), 1);
    let stats = registry.stats();
    assert_eq!((stats.index_requests, stats.index_not_modified), (1, 0));
    assert_eq!(stats.index_bytes, v1.len() as u64);

    // Another run: a conditional request, answered 304, served from the
    // cache.
    let registry = server.registry(&temp);
    assert_eq!(registry.query("demo").unwrap(), lookup);
    let requests = server.requests("/de/mo/demo");
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]
            .to_ascii_lowercase()
            .contains("if-none-match: \"")
    );
    let stats = registry.stats();
    assert_eq!((stats.index_requests, stats.index_not_modified), (1, 1));
    assert_eq!(stats.index_bytes, 0);

    // A new version is published: the conditional request gets the new
    // file, which replaces the cached one.
    let v2 = v1.clone() + &line("demo", "0.2.0", &cksum, "");
    server.put("/de/mo/demo", v2.as_bytes());
    let registry = server.registry(&temp);
    assert_eq!(registry.query("demo").unwrap().entries().len(), 2);
    assert_eq!(registry.stats().index_not_modified, 0);
    let registry = server.registry(&temp);
    assert_eq!(registry.query("demo").unwrap().entries().len(), 2);
    assert_eq!(registry.stats().index_not_modified, 1);

    // The crate is removed from the registry: gone from the cache too.
    server.state().files.remove("/de/mo/demo");
    let registry = server.registry(&temp);
    assert_eq!(registry.query("demo").unwrap(), Lookup::NotFound);
    assert!(!temp.0.join("registry/index/de/mo/demo").exists());
}

#[test]
fn revalidates_with_last_modified() {
    let temp = Temp::new("last-modified");
    let server = Server::start();
    let date = "Tue, 01 Dec 2026 10:00:00 GMT";
    server.state().last_modified = Some(date.to_string());
    server.put(
        "/de/mo/demo",
        line("demo", "0.1.0", &"ab".repeat(32), "").as_bytes(),
    );

    assert_eq!(
        server
            .registry(&temp)
            .query("demo")
            .unwrap()
            .entries()
            .len(),
        1
    );
    let registry = server.registry(&temp);
    assert_eq!(registry.query("demo").unwrap().entries().len(), 1);
    assert_eq!(registry.stats().index_not_modified, 1);
    let requests = server.requests("/de/mo/demo");
    assert!(requests[1].contains(&format!("If-Modified-Since: {date}\r\n")));
}

#[test]
fn reads_compressed_index_files() {
    let temp = Temp::new("gzip");
    let server = Server::start();
    server.state().gzip = true;
    let text: String = (0..200)
        .map(|i| line("demo", &format!("0.{i}.0"), &"ab".repeat(32), ""))
        .collect();
    server.put("/de/mo/demo", text.as_bytes());

    let registry = server.registry(&temp);
    assert_eq!(registry.query("demo").unwrap().entries().len(), 200);
    assert!(server.requests("/de/mo/demo")[0].contains("Accept-Encoding: gzip\r\n"));
    // The cache holds the file decompressed, and the next run revalidates.
    let registry = server.registry(&temp);
    assert_eq!(registry.query("demo").unwrap().entries().len(), 200);
    assert_eq!(registry.stats().index_not_modified, 1);
}

#[test]
fn missing_crate_is_not_an_error() {
    let temp = Temp::new("missing");
    let server = Server::start();
    server.state().statuses.insert("/go/ne/gone".into(), 410);
    server.state().statuses.insert("/le/ga/legal".into(), 451);
    let registry = server.registry(&temp);
    for name in ["nosuch", "gone", "legal"] {
        assert_eq!(registry.query(name).unwrap(), Lookup::NotFound);
        assert!(registry.query(name).unwrap().entries().is_empty());
    }
    // Asked once each.
    assert_eq!(server.request_count(), 3);
    // A name that cannot be a crate is an error, and no request.
    assert!(matches!(
        registry.query("../etc/passwd"),
        Err(Error::Other(_))
    ));
    assert_eq!(server.request_count(), 3);
}

#[test]
fn retries_transient_failures() {
    let temp = Temp::new("retry");
    let server = Server::start();
    server.put(
        "/de/mo/demo",
        line("demo", "0.1.0", &"ab".repeat(32), "").as_bytes(),
    );
    server
        .state()
        .failures
        .insert("/de/mo/demo".into(), (503, 2));
    let registry = server.registry(&temp);
    assert_eq!(registry.query("demo").unwrap().entries().len(), 1);
    assert_eq!(server.requests("/de/mo/demo").len(), 3);

    // Three failures are one too many; a refusal is not tried again.
    server
        .state()
        .failures
        .insert("/ot/he/other".into(), (500, 3));
    server.state().statuses.insert("/de/ni/denied".into(), 403);
    let error = registry.query("other").unwrap_err().to_string();
    assert!(
        error.contains("/ot/he/other") && error.contains("500"),
        "{error}"
    );
    assert_eq!(server.requests("/ot/he/other").len(), 3);
    let error = registry.query("denied").unwrap_err().to_string();
    assert!(error.contains("403"), "{error}");
    assert_eq!(server.requests("/de/ni/denied").len(), 1);
    // An error is not remembered: the next query asks again.
    assert!(registry.query("denied").is_err());
    assert_eq!(server.requests("/de/ni/denied").len(), 2);
}

#[test]
fn requests_say_nothing_about_the_user() {
    let temp = Temp::new("headers");
    let server = Server::start();
    let krate = server.publish_one("demo", "0.1.0");
    let registry = server.registry(&temp);
    registry.query("demo").unwrap();
    registry.download(&krate).unwrap();
    let registry = server.registry(&temp);
    registry.query("demo").unwrap();

    let state = server.state();
    assert_eq!(state.requests.len(), 4);
    let allowed = [
        "host",
        "user-agent",
        "accept",
        "accept-encoding",
        "connection",
        "if-none-match",
    ];
    for request in &state.requests {
        let mut lines = request.lines();
        assert!(lines.next().unwrap().starts_with("GET /"));
        for header in lines.filter(|l| !l.is_empty()) {
            let (name, value) = header.split_once(':').unwrap();
            let name = name.to_ascii_lowercase();
            assert!(
                allowed.contains(&name.as_str()),
                "unexpected header: {header}"
            );
            if name == "user-agent" {
                assert_eq!(value.trim(), concat!("ship/", env!("CARGO_PKG_VERSION")));
            }
        }
    }
}

#[test]
fn offline_answers_from_the_cache() {
    let temp = Temp::new("offline");
    let server = Server::start();
    let cached = server.publish_one("cached", "1.0.0");
    let packed = server.publish_one("packed", "1.0.0");
    let never = server.publish_one("never", "1.0.0");

    // Online: `cached` is queried and unpacked; of `packed` only the crate
    // file is kept.
    let registry = server.registry(&temp);
    registry.query("cached").unwrap();
    let dir = registry.download(&cached).unwrap();
    registry.download(&packed).unwrap();
    fs::remove_dir_all(temp.0.join("registry/src/packed-1.0.0")).unwrap();
    let before = server.request_count();

    let offline = Registry::with_options(Options {
        offline: true,
        ..server.options(&temp)
    });
    assert_eq!(offline.query("cached").unwrap().entries()[0].vers, "1.0.0");
    assert_eq!(offline.source_dir(&cached), Some(dir.clone()));
    assert_eq!(offline.download(&cached).unwrap(), dir);
    // Unpacked again from the cached crate file.
    assert_eq!(offline.source_dir(&packed), None);
    let unpacked = offline.download(&packed).unwrap();
    assert!(unpacked.join("src/lib.rs").is_file());

    // What is not cached is named.
    let error = offline.query("never").unwrap_err();
    assert_eq!(
        error,
        Error::Offline("the index entry of crate `never`".into())
    );
    assert!(error.to_string().contains("offline"), "{error}");
    let error = offline.download(&never).unwrap_err();
    assert_eq!(
        error,
        Error::Offline("the crate file of never-1.0.0".into())
    );
    let results = offline.query_many(&["cached", "never"], &mut no_progress());
    assert!(results[0].is_ok());
    assert!(matches!(&results[1], Err(Error::Offline(what)) if what.contains("`never`")));

    assert_eq!(server.request_count(), before, "offline made a request");
    assert_eq!(offline.stats(), Stats::default());
}

#[test]
fn queries_many_crates_at_once() {
    let temp = Temp::new("many");
    let server = Server::start();
    server.state().delay = Duration::from_millis(40);
    let names: Vec<String> = (0..40).map(|i| format!("crate{i:02}")).collect();
    for name in &names {
        server.put(
            &format!("/{}", index_path(name)),
            line(name, "1.0.0", &"ab".repeat(32), "").as_bytes(),
        );
    }
    let mut asked: Vec<&str> = names.iter().map(String::as_str).collect();
    asked.push("nosuch");
    asked.push("not/a/name");
    asked.push("crate00");

    let registry = server.registry(&temp);
    let mut seen: Vec<(usize, usize, String)> = Vec::new();
    let start = Instant::now();
    let results = registry.query_many(&asked, &mut |p| {
        if let Some(name) = p.finished {
            seen.push((p.done, p.total, name.to_string()));
        }
    });
    let elapsed = start.elapsed();

    // In the order asked.
    assert_eq!(results.len(), 43);
    for (name, result) in names.iter().zip(&results) {
        assert_eq!(&result.as_ref().unwrap().entries()[0].name, name);
    }
    assert_eq!(results[40], Ok(Lookup::NotFound));
    assert!(results[41].is_err());
    assert_eq!(results[42], results[0]);
    // Progress: one call per item, counting up.
    assert_eq!(seen.len(), 43);
    for (i, (done, total, _)) in seen.iter().enumerate() {
        assert_eq!((*done, *total), (i + 1, 43));
    }
    let mut finished: Vec<&str> = seen.iter().map(|(_, _, name)| name.as_str()).collect();
    finished.sort_unstable();
    let mut expected = asked.clone();
    expected.sort_unstable();
    assert_eq!(finished, expected);
    // In parallel: one at a time, 41 requests of 40 ms take 1.6 s.
    assert!(elapsed < Duration::from_millis(1200), "took {elapsed:?}");

    // Revalidated, in parallel as well.
    let registry = server.registry(&temp);
    let results = registry.query_many(&asked, &mut no_progress());
    assert!(results[..41].iter().all(Result::is_ok));
    assert_eq!(registry.stats().index_not_modified, 40);
}

// ─── Crates ─────────────────────────────────────────────────────────────

#[test]
fn downloads_and_unpacks() {
    let temp = Temp::new("download");
    let server = Server::start();
    let krate = server.publish_one("demo", "0.1.0+meta");
    let registry = server.registry(&temp);
    let entry = registry.query("demo").unwrap().entries()[0].clone();
    assert_eq!(entry.crate_ref(), krate);

    assert_eq!(registry.source_dir(&krate), None);
    let dir = registry.download(&krate).unwrap();
    assert_eq!(dir, temp.0.join("registry/src/demo-0.1.0+meta"));
    assert_eq!(registry.source_dir(&krate), Some(dir.clone()));
    assert_eq!(
        fs::read_to_string(dir.join("src/lib.rs")).unwrap(),
        "pub fn hello() {}\n"
    );
    assert!(dir.join("Cargo.toml").is_file());
    assert!(dir.join(".ship-ok").is_file());
    assert!(!dir.join(".cargo-ok").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |file: &str| fs::metadata(dir.join(file)).unwrap().permissions().mode();
        assert_eq!(mode("build.sh") & 0o111, 0o111);
        assert_eq!(mode("src/lib.rs") & 0o111, 0);
    }
    // The crate file is kept; nothing temporary is left.
    assert!(
        temp.0
            .join("registry/crates/demo-0.1.0+meta.crate")
            .is_file()
    );
    for sub in ["crates", "src"] {
        for entry in fs::read_dir(temp.0.join("registry").join(sub)).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.starts_with('.'), "left behind: {sub}/{name}");
        }
    }
    let stats = registry.stats();
    assert_eq!(stats.crate_downloads, 1);
    assert!(stats.crate_bytes > 0);

    // Again, and from another registry: no request at all.
    let before = server.request_count();
    assert_eq!(registry.download(&krate).unwrap(), dir);
    let registry = server.registry(&temp);
    assert_eq!(registry.download(&krate).unwrap(), dir);
    assert_eq!(server.request_count(), before);
    assert_eq!(registry.stats(), Stats::default());

    // A crate the registry does not have.
    let ghost = CrateRef {
        name: "ghost".into(),
        version: "1.0.0".into(),
        checksum: "00".repeat(32),
    };
    let error = registry.download(&ghost).unwrap_err().to_string();
    assert!(
        error.contains("ghost-1.0.0") && error.contains("not found"),
        "{error}"
    );
}

#[test]
fn refuses_a_crate_file_with_another_checksum() {
    let temp = Temp::new("checksum");
    let server = Server::start();
    let mut krate = server.publish_one("demo", "0.1.0");
    let real = std::mem::replace(&mut krate.checksum, "00".repeat(32));
    let registry = server.registry(&temp);
    let error = registry.download(&krate).unwrap_err();
    assert_eq!(
        error,
        Error::Checksum {
            krate: "demo-0.1.0".into(),
            expected: "00".repeat(32),
            actual: real.clone(),
        }
    );
    assert!(error.to_string().contains("does not match its checksum"));
    // Nothing was kept.
    assert_eq!(
        fs::read_dir(temp.0.join("registry/crates"))
            .unwrap()
            .count(),
        0
    );
    assert_eq!(
        fs::read_dir(temp.0.join("registry/src")).unwrap().count(),
        0
    );
    assert_eq!(registry.source_dir(&krate), None);

    // Not a checksum at all: refused before any request.
    let before = server.request_count();
    krate.checksum = "zz".into();
    assert!(registry.download(&krate).is_err());
    assert_eq!(server.request_count(), before);

    // With the right one it works, uppercase or not.
    krate.checksum = real.to_ascii_uppercase();
    assert!(
        registry
            .download(&krate)
            .unwrap()
            .join("Cargo.toml")
            .is_file()
    );
}

#[test]
fn repairs_a_damaged_cache() {
    let temp = Temp::new("repair");
    let server = Server::start();
    let krate = server.publish_one("demo", "0.1.0");
    let root = temp.0.join("registry");
    let dir = server.registry(&temp).download(&krate).unwrap();

    // A source directory without its marker is half-unpacked: not used,
    // and unpacked again (from the cached crate file).
    fs::remove_file(dir.join(".ship-ok")).unwrap();
    fs::remove_file(dir.join("src/lib.rs")).unwrap();
    fs::write(dir.join("stray"), "x").unwrap();
    // What an interrupted unpacking leaves.
    fs::create_dir_all(root.join("src/.tmp-demo-0.1.0@1-1/demo-0.1.0")).unwrap();
    let registry = server.registry(&temp);
    assert_eq!(registry.source_dir(&krate), None);
    assert_eq!(registry.download(&krate).unwrap(), dir);
    assert!(dir.join("src/lib.rs").is_file() && !dir.join("stray").exists());
    assert!(!root.join("src/.tmp-demo-0.1.0@1-1").exists());
    assert_eq!(registry.stats().crate_downloads, 0);

    // A crate file that changed on disk is not trusted: downloaded again.
    fs::remove_dir_all(&dir).unwrap();
    fs::write(root.join("crates/demo-0.1.0.crate"), "garbage").unwrap();
    let registry = server.registry(&temp);
    assert_eq!(registry.download(&krate).unwrap(), dir);
    assert_eq!(registry.stats().crate_downloads, 1);
    assert!(dir.join("src/lib.rs").is_file());

    // A cache file that is not one is fetched again.
    assert_eq!(registry.query("demo").unwrap().entries().len(), 1);
    fs::write(root.join("index/de/mo/demo"), "garbage").unwrap();
    let registry = server.registry(&temp);
    assert_eq!(registry.query("demo").unwrap().entries().len(), 1);
    assert_eq!(registry.stats().index_not_modified, 0);
}

#[test]
fn refuses_tarballs_that_escape() {
    let temp = Temp::new("escape");
    let server = Server::start();
    let registry = server.registry(&temp);
    let root = temp.0.join("registry");
    // A file the bad archives aim at: three levels above the directory a
    // crate is unpacked in.
    let target = temp.0.join("target.txt");
    fs::write(&target, "untouched").unwrap();

    // Each case: the entries after a good first one, as (type flag, name,
    // link target), `TOP` standing for the crate's directory; and what the
    // error says.
    type Case = (
        &'static str,
        &'static [(u8, &'static str, &'static str)],
        &'static str,
    );
    let cases: &[Case] = &[
        (
            "dotdot",
            &[(b'0', "TOP/../../../target.txt", "")],
            "unsafe path",
        ),
        (
            "dotdot-first",
            &[(b'0', "../target.txt", "")],
            "unsafe path",
        ),
        (
            "absolute",
            &[(b'0', "/nonexistent-ship-test/target.txt", "")],
            "unsafe path",
        ),
        (
            "other-dir",
            &[(b'0', "other-1.0.0/src/lib.rs", "")],
            "outside TOP/",
        ),
        ("sibling", &[(b'0', "TOP-extra/lib.rs", "")], "outside TOP/"),
        ("no-dir", &[(b'0', "lib.rs", "")], "outside TOP/"),
        (
            "symlink",
            &[
                (b'2', "TOP/link", "../../.."),
                (b'0', "TOP/link/target.txt", ""),
            ],
            "has a link",
        ),
        (
            "symlink-inside",
            &[(b'2', "TOP/link", "Cargo.toml")],
            "has a link",
        ),
        (
            "hardlink",
            &[(b'1', "TOP/link", "TOP/Cargo.toml")],
            "has a link",
        ),
        ("device", &[(b'3', "TOP/null", "")], "unsupported entry"),
        (
            "file-over-dir",
            &[(b'5', "TOP/src/", ""), (b'0', "TOP/src", "")],
            "src",
        ),
    ];
    for (i, (tag, entries, message)) in cases.iter().enumerate() {
        let krate = CrateRef {
            name: format!("evil{i}"),
            version: "1.0.0".into(),
            checksum: String::new(),
        };
        let top = krate.dir_name();
        let mut archive = tar(&[Entry::File(
            &format!("{top}/Cargo.toml"),
            0o644,
            b"[package]\n",
        )]);
        archive.truncate(archive.len() - 1024);
        for (flag, name, link) in *entries {
            let data: &[u8] = if *flag == b'0' { b"owned" } else { b"" };
            archive.extend(tar_header(
                &name.replace("TOP", &top),
                data.len(),
                0o644,
                *flag,
                &link.replace("TOP", &top),
            ));
            archive.extend_from_slice(data);
            archive.resize(archive.len().next_multiple_of(512), 0);
        }
        archive.extend_from_slice(&[0u8; 1024]);
        let body = gz(&archive);
        let krate = CrateRef {
            checksum: sha256(&body),
            ..krate
        };
        server.put(&format!("/crates/{}/1.0.0/download", krate.name), &body);

        let error = registry.download(&krate).unwrap_err().to_string();
        assert!(
            error.contains(&format!("cannot unpack {top}"))
                && error.contains(&message.replace("TOP", &top)),
            "{tag}: {error}"
        );
        assert_eq!(registry.source_dir(&krate), None, "{tag}");
        // Neither the source directory nor anything temporary is left.
        let left: Vec<_> = fs::read_dir(root.join("src")).unwrap().flatten().collect();
        assert!(left.is_empty(), "{tag}: left behind {left:?}");
    }
    assert_eq!(fs::read_to_string(&target).unwrap(), "untouched");
    // Nothing appeared next to the cache either.
    let mut around: Vec<String> = fs::read_dir(&temp.0)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    around.sort();
    assert_eq!(around, ["registry", "target.txt"]);
    let mut inside: Vec<String> = fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    inside.sort();
    assert_eq!(inside, ["crates", "index", "locks", "src"]);
}

#[test]
fn downloads_the_same_crate_from_many_threads() {
    let temp = Temp::new("concurrent");
    let server = Server::start();
    server.state().delay = Duration::from_millis(50);
    let krate = server.publish_one("demo", "0.1.0");
    let other = server.publish_one("other", "2.0.0");

    // Several registries, as several ship processes would have, each used
    // from several threads.
    let registries: Vec<Registry> = (0..3).map(|_| server.registry(&temp)).collect();
    let dirs: Vec<PathBuf> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..12)
            .map(|i| {
                let registry = &registries[i % 3];
                let krate = &krate;
                scope.spawn(move || registry.download(krate).unwrap())
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert!(dirs.iter().all(|d| d == &dirs[0]));
    assert!(dirs[0].join("src/lib.rs").is_file());
    // Downloaded once, by whoever came first.
    assert_eq!(server.requests("/crates/demo/0.1.0/download").len(), 1);
    let downloads: u64 = registries.iter().map(|r| r.stats().crate_downloads).sum();
    assert_eq!(downloads, 1);

    // A batch naming a crate several times.
    let batch = [other.clone(), krate.clone(), other.clone(), other.clone()];
    let mut last = None;
    let mut bytes = 0;
    let results = registries[0].download_many(&batch, &mut |p| {
        assert!(p.bytes >= bytes, "bytes went backwards");
        bytes = p.bytes;
        last = Some((p.done, p.total));
    });
    assert_eq!(last, Some((4, 4)));
    assert!(bytes > 0);
    let dirs: Vec<PathBuf> = results.into_iter().map(Result::unwrap).collect();
    assert_eq!(dirs[0], temp.0.join("registry/src/other-2.0.0"));
    assert_eq!(dirs[1], temp.0.join("registry/src/demo-0.1.0"));
    assert_eq!((&dirs[2], &dirs[3]), (&dirs[0], &dirs[0]));
    assert_eq!(server.requests("/crates/other/2.0.0/download").len(), 1);
}

#[test]
fn downloads_many_crates_at_once() {
    let temp = Temp::new("download-many");
    let server = Server::start();
    let mut crates: Vec<CrateRef> = (0..24)
        .map(|i| server.publish_one(&format!("crate{i:02}"), "1.0.0"))
        .collect();
    // One that fails does not stop the others.
    crates[5].checksum = "00".repeat(32);
    server.state().delay = Duration::from_millis(40);

    let registry = server.registry(&temp);
    let mut finished = Vec::new();
    let start = Instant::now();
    let results = registry.download_many(&crates, &mut |p| {
        if let Some(name) = p.finished {
            finished.push(name.to_string());
        }
    });
    let elapsed = start.elapsed();
    assert_eq!(results.len(), 24);
    for (i, (krate, result)) in crates.iter().zip(&results).enumerate() {
        if i == 5 {
            assert!(matches!(result, Err(Error::Checksum { .. })));
        } else {
            let dir = result.as_ref().unwrap();
            assert!(dir.ends_with(krate.dir_name()) && dir.join("src/lib.rs").is_file());
        }
    }
    finished.sort();
    let mut expected: Vec<String> = crates.iter().map(CrateRef::dir_name).collect();
    expected.sort();
    assert_eq!(finished, expected);
    assert_eq!(registry.stats().crate_downloads, 23);
    // config.json was asked for once, whatever the number of threads.
    assert_eq!(server.requests("/config.json").len(), 1);
    // One at a time, 25 requests of 40 ms take a second.
    assert!(elapsed < Duration::from_millis(800), "took {elapsed:?}");
}

#[test]
fn follows_the_download_template() {
    let temp = Temp::new("template");
    let server = Server::start();
    let body = crate_file("Demo", "1.0.0");
    let krate = CrateRef {
        name: "Demo".into(),
        version: "1.0.0".into(),
        checksum: sha256(&body),
    };
    server.put(
        "/config.json",
        format!(
            "{{\"dl\":\"{}/files/{{lowerprefix}}/{{crate}}-{{version}}.crate\"}}",
            server.url
        )
        .as_bytes(),
    );
    server.put("/files/de/mo/Demo-1.0.0.crate", &body);
    let registry = server.registry(&temp);
    assert_eq!(registry.config().unwrap().api, None);
    let dir = registry.download(&krate).unwrap();
    assert!(dir.ends_with("Demo-1.0.0") && dir.join("Cargo.toml").is_file());
}

// ─── What is not supported ──────────────────────────────────────────────

#[test]
fn says_what_is_not_supported() {
    let options = |toml: &str| Options::from_config(&Config::from_toml(toml).unwrap());
    let error = options("[source.crates-io]\nreplace-with = \"vendored\"\n").unwrap_err();
    assert!(matches!(error, Error::Unsupported(_)));
    let error = error.to_string();
    assert!(
        error.contains("vendored") && error.contains("not supported yet"),
        "{error}"
    );
    let error = options("[registries.crates-io]\nprotocol = \"git\"\n").unwrap_err();
    assert!(matches!(error, Error::Unsupported(_)), "{error}");

    let defaults = options("[registries.crates-io]\nprotocol = \"sparse\"\n").unwrap();
    assert_eq!(defaults.index_url, CRATES_IO_INDEX);
    assert!(defaults.root.ends_with("ship/registry/crates.io"));
    assert_eq!(defaults.connections, 16);
    let tuned = options("[net]\noffline = true\n[ship]\nregistry-connections = 4\n").unwrap();
    assert!(tuned.offline);
    assert_eq!(tuned.connections, 4);
    options("[ship]\nregistry-connections = 0\n").unwrap_err();

    // A registry that wants a token.
    let temp = Temp::new("auth");
    let server = Server::start();
    server.put(
        "/config.json",
        br#"{"dl":"http://x/","auth-required":true}"#,
    );
    let krate = server.publish_one("demo", "0.1.0");
    let error = server.registry(&temp).download(&krate).unwrap_err();
    assert!(matches!(error, Error::Unsupported(_)), "{error}");

    // An index over HTTPS must not send downloads to plain HTTP.
    let config = RegistryConfig {
        dl: "http://example.com/crates".into(),
        api: None,
        auth_required: false,
    };
    let registry = Registry::with_options(Options::new(temp.0.join("https")));
    *registry.config.lock().unwrap() = Some(Arc::new(config));
    let error = registry.download(&krate).unwrap_err().to_string();
    assert!(error.contains("not an https URL"), "{error}");
}

// ─── The real crates.io ─────────────────────────────────────────────────

/// Talks to crates.io: `cargo test -- --ignored --nocapture real_registry`.
/// The cache is under `$CARGO_HOME` when that is set (to somewhere to
/// throw away), under the temporary directory otherwise.
#[test]
#[ignore = "needs the network"]
fn real_registry() {
    let temp;
    let root = match std::env::var_os("CARGO_HOME") {
        Some(home) => PathBuf::from(home).join("ship/registry/crates.io"),
        None => {
            temp = Temp::new("real");
            temp.0.join("registry")
        }
    };
    let _ = fs::remove_dir_all(&root);
    let names = [
        "serde",
        "serde_derive",
        "serde_json",
        "syn",
        "quote",
        "proc-macro2",
        "unicode-ident",
        "libc",
        "cfg-if",
        "rand",
        "rand_core",
        "rand_chacha",
        "getrandom",
        "bitflags",
        "log",
        "itoa",
        "ryu",
        "memchr",
        "regex",
        "regex-syntax",
        "regex-automata",
        "aho-corasick",
        "once_cell",
        "lazy_static",
        "autocfg",
        "version_check",
        "cc",
        "pkg-config",
        "tokio",
        "bytes",
        "futures",
        "futures-core",
        "futures-util",
        "pin-project-lite",
        "mio",
        "socket2",
        "hashbrown",
        "indexmap",
        "smallvec",
        "parking_lot",
        "scopeguard",
        "lock_api",
        "clap",
        "anyhow",
        "thiserror",
        "tracing",
        "time",
        "chrono",
        "url",
        "percent-encoding",
        "idna",
        "base64",
        "a",
        "no-such-crate-ship-test-zzz",
    ];

    let registry = Registry::with_options(Options::new(root.clone()));
    let start = Instant::now();
    let results = registry.query_many(&names, &mut no_progress());
    let cold = start.elapsed();
    let stats = registry.stats();
    println!(
        "cold: {} index files in {cold:?} ({} requests, {} KiB)",
        names.len(),
        stats.index_requests,
        stats.index_bytes >> 10
    );
    for (name, result) in names.iter().zip(&results) {
        let lookup = result.as_ref().unwrap_or_else(|e| panic!("{name}: {e}"));
        if name.starts_with("no-such") {
            assert_eq!(lookup, &Lookup::NotFound);
        } else {
            assert!(!lookup.entries().is_empty(), "{name} has no version");
            assert!(
                lookup
                    .entries()
                    .iter()
                    .all(|e| e.name.eq_ignore_ascii_case(name))
            );
            if let Lookup::Found(file) = lookup {
                assert_eq!(file.skipped, 0, "{name}: lines not understood");
            }
        }
    }
    let serde = results[0].as_ref().unwrap();
    assert!(serde.entries().iter().any(|e| e.vers == "1.0.0"));
    assert!(
        serde
            .entries()
            .iter()
            .any(|e| e.deps.iter().any(|d| d.name == "serde_derive"))
    );

    let registry = Registry::with_options(Options::new(root.clone()));
    let start = Instant::now();
    let again = registry.query_many(&names, &mut no_progress());
    let warm = start.elapsed();
    let stats = registry.stats();
    println!(
        "revalidated: {} index files in {warm:?} ({} requests, {} not modified, {} KiB)",
        names.len(),
        stats.index_requests,
        stats.index_not_modified,
        stats.index_bytes >> 10
    );
    assert_eq!(again, results);
    assert!(stats.index_not_modified >= names.len() as u64 - 5);

    let offline = Registry::with_options(Options {
        offline: true,
        ..Options::new(root.clone())
    });
    let start = Instant::now();
    let cached = offline.query_many(&names[..names.len() - 1], &mut no_progress());
    println!(
        "offline: {} index files in {:?}",
        cached.len(),
        start.elapsed()
    );
    assert_eq!(cached[..], results[..names.len() - 1]);

    // Download and unpack a few small crates.
    let wanted = [
        ("cfg-if", "1.0.0"),
        ("itoa", "1.0.11"),
        ("scopeguard", "1.2.0"),
    ];
    let crates: Vec<CrateRef> = wanted
        .iter()
        .map(|(name, version)| {
            let lookup = registry.query(name).unwrap();
            let entry = lookup.entries().iter().find(|e| e.vers == *version);
            entry
                .unwrap_or_else(|| panic!("{name} {version}"))
                .crate_ref()
        })
        .collect();
    println!(
        "download URL: {}",
        registry.config().unwrap().download_url(&crates[0])
    );
    let start = Instant::now();
    let dirs = registry.download_many(&crates, &mut no_progress());
    println!(
        "downloaded and unpacked {} crates ({} KiB) in {:?}",
        crates.len(),
        registry.stats().crate_bytes >> 10,
        start.elapsed()
    );
    for (krate, dir) in crates.iter().zip(dirs) {
        let dir = dir.unwrap_or_else(|e| panic!("{}: {e}", krate.dir_name()));
        assert!(dir.starts_with(&root));
        assert!(dir.join("Cargo.toml").is_file() && dir.join("src/lib.rs").is_file());
        assert_eq!(offline.source_dir(krate), Some(dir));
    }
    // A wrong checksum is refused by the real thing too.
    let mut wrong = registry.query("autocfg").unwrap().entries()[0].crate_ref();
    wrong.checksum = "00".repeat(32);
    assert!(matches!(
        registry.download(&wrong),
        Err(Error::Checksum { .. })
    ));
}
