//! Tests of the registry client. All offline: a server on the loopback
//! interface hands out a synthetic index and synthetic crate files. The one
//! test that talks to crates.io is `#[ignore]`d.

use super::index::{check_name, check_version, index_path, parse_file, parse_line, prefix};
use super::*;
use crate::install::download;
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
    /// The `Authorization` a request must carry not to be answered 401.
    token: Option<String>,
    /// Send `Last-Modified` (this value) instead of `ETag`.
    last_modified: Option<String>,
    /// Compress bodies for clients that accept gzip.
    gzip: bool,
    /// Wait this long before answering.
    delay: Duration,
    /// Path → what goes wrong instead of an answer, this many times.
    troubles: HashMap<String, (Trouble, usize)>,
    /// No request that arrives between these two times is answered.
    silent: Option<(Instant, Instant)>,
}

/// What a server in trouble does with a request.
#[derive(Clone, Copy)]
enum Trouble {
    /// Reads the request and says nothing.
    Silent,
    /// Sends the head and half of the body, then says nothing more.
    StallBody,
    /// Sends the head and half of the body, then closes the connection.
    CutBody,
}

/// How long a server in trouble keeps a connection open, saying nothing:
/// far longer than any test waits.
const HOLD: Duration = Duration::from_secs(30);

/// Time limits for tests: short, so that a test of a stalled server takes a
/// second or two, and far above what the loopback interface needs.
fn quick() -> http::Timeouts {
    http::Timeouts {
        limits: [500, 500, 1000].map(Duration::from_millis).to_vec(),
        pause: Duration::from_millis(10),
        rest: Duration::from_millis(20),
    }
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
        let (answer, delay, trouble) = {
            let mut state = state.lock().unwrap();
            state.requests.push(head.clone());
            let trouble = match state.troubles.get_mut(&path) {
                Some((trouble, left)) if *left > 0 => {
                    *left -= 1;
                    Some(*trouble)
                }
                _ => match state.silent {
                    Some((from, until)) if (from..until).contains(&Instant::now()) => {
                        Some(Trouble::Silent)
                    }
                    _ => None,
                },
            };
            let failure = match state.failures.get_mut(&path) {
                Some((status, left)) if *left > 0 => {
                    *left -= 1;
                    Some(*status)
                }
                _ => state.statuses.get(&path).copied(),
            };
            let failure = match &state.token {
                Some(token) if header("authorization").as_ref() != Some(token) => Some(401),
                _ => failure,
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
            (answer, state.delay, trouble)
        };
        std::thread::sleep(delay);
        let (status, headers, body) = answer;
        match trouble {
            None => {}
            Some(Trouble::Silent) => {
                std::thread::sleep(HOLD);
                return;
            }
            Some(trouble) => {
                let head = format!(
                    "HTTP/1.1 {status} Whatever\r\n{headers}Content-Length: {}\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body[..body.len() / 2]);
                let _ = stream.flush();
                if matches!(trouble, Trouble::StallBody) {
                    std::thread::sleep(HOLD);
                }
                return;
            }
        }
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

    assert_eq!(registry.stats().retries, 2);

    // Four failures are one too many; a refusal is not tried again.
    server
        .state()
        .failures
        .insert("/ot/he/other".into(), (500, 4));
    server.state().statuses.insert("/de/ni/denied".into(), 403);
    let error = registry.query("other").unwrap_err().to_string();
    assert!(
        error.contains("/ot/he/other") && error.contains("500"),
        "{error}"
    );
    assert_eq!(server.requests("/ot/he/other").len(), 4);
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

// ─── Servers and networks in trouble ────────────────────────────────────

/// A registry with [`quick`] time limits.
fn quick_registry(server: &Server, temp: &Temp) -> Registry {
    Registry::with_options(Options {
        timeouts: quick(),
        ..server.options(temp)
    })
}

fn trouble(server: &Server, path: &str, trouble: Trouble, times: usize) {
    server
        .state()
        .troubles
        .insert(path.to_string(), (trouble, times));
}

#[test]
fn gives_up_on_a_silent_server_and_asks_again() {
    let temp = Temp::new("silent");
    let server = Server::start();
    server.put(
        "/de/mo/demo",
        line("demo", "0.1.0", &"ab".repeat(32), "").as_bytes(),
    );
    // Twice, the server takes the request and never answers.
    trouble(&server, "/de/mo/demo", Trouble::Silent, 2);
    let registry = quick_registry(&server, &temp);
    let start = Instant::now();
    assert_eq!(registry.query("demo").unwrap().entries().len(), 1);
    let elapsed = start.elapsed();
    assert_eq!(server.requests("/de/mo/demo").len(), 3);
    assert_eq!(registry.stats().retries, 2);
    // Two limits of half a second, not rsurl's minute.
    assert!(elapsed >= Duration::from_millis(900), "took {elapsed:?}");
    assert!(elapsed < Duration::from_secs(5), "took {elapsed:?}");
}

#[test]
fn a_server_that_never_answers_costs_seconds() {
    let temp = Temp::new("dead");
    let server = Server::start();
    let names: Vec<String> = (0..40).map(|i| format!("dead{i:02}")).collect();
    for name in &names {
        let path = format!("/{}", index_path(name));
        server.put(&path, line(name, "0.1.0", &"ab".repeat(32), "").as_bytes());
        trouble(&server, &path, Trouble::Silent, usize::MAX);
    }
    // One at a time; a request waits for 0.3 + 0.3 + 0.6 s in all.
    let registry = Registry::with_options(Options {
        connections: 1,
        timeouts: http::Timeouts {
            limits: [300, 300, 600].map(Duration::from_millis).to_vec(),
            pause: Duration::from_millis(10),
            rest: Duration::ZERO,
        },
        ..server.options(&temp)
    });
    let asked: Vec<&str> = names.iter().map(String::as_str).collect();
    let start = Instant::now();
    let results = registry.query_many(&asked, &mut no_progress());
    let elapsed = start.elapsed();
    let errors: Vec<String> = results
        .iter()
        .map(|r| r.as_ref().unwrap_err().to_string())
        .collect();
    // The first request waits 0.3, 0.3 then 0.6 s, the next ones 0.6 s
    // twice: their patience. The eighth attempt in a row without an answer
    // (the first of the fourth request) is the last: nothing was heard for
    // longer than a request tries, the other 36 are not made.
    assert!(
        errors[0].contains("no answer for 600ms (3 tries)"),
        "{errors:#?}"
    );
    assert!(errors[1].contains("(2 tries)"), "{errors:#?}");
    assert!(errors[2].contains("(2 tries)"), "{errors:#?}");
    assert!(
        errors[3].contains("(1 try; nothing answers any more)"),
        "{errors:#?}"
    );
    for error in &errors[4..] {
        assert!(error.contains("not tried"), "{error}");
    }
    assert_eq!(server.request_count(), 8);
    assert!(elapsed >= Duration::from_millis(4100), "took {elapsed:?}");
    assert!(elapsed < Duration::from_secs(12), "took {elapsed:?}");
    // For the rest of the command.
    let start = Instant::now();
    assert!(registry.query("demo").is_err());
    assert!(start.elapsed() < Duration::from_millis(300));
    assert_eq!(server.request_count(), 8);
}

#[test]
fn a_dead_server_is_given_up_with_many_requests_at_once() {
    let temp = Temp::new("dead-many");
    let server = Server::start();
    let names: Vec<String> = (0..60).map(|i| format!("dead{i:02}")).collect();
    for name in &names {
        let path = format!("/{}", index_path(name));
        server.put(&path, line(name, "0.1.0", &"ab".repeat(32), "").as_bytes());
        trouble(&server, &path, Trouble::Silent, usize::MAX);
    }
    let registry = Registry::with_options(Options {
        connections: 16,
        timeouts: quick(),
        ..server.options(&temp)
    });
    let asked: Vec<&str> = names.iter().map(String::as_str).collect();
    let start = Instant::now();
    let results = registry.query_many(&asked, &mut no_progress());
    let elapsed = start.elapsed();
    assert!(results.iter().all(Result::is_err));
    // Not 60 requests of 2 s each, 16 at a time (8 s), let alone one at a
    // time: what one request tries for (2 s), and the attempts under way.
    assert!(elapsed >= Duration::from_millis(1900), "took {elapsed:?}");
    assert!(elapsed < Duration::from_secs(6), "took {elapsed:?}");
    assert!(server.request_count() < 60, "{}", server.request_count());
}

#[test]
fn fewer_requests_run_at_once_after_a_silence() {
    let temp = Temp::new("pace");
    let server = Server::start();
    server.state().delay = Duration::from_millis(30);
    let names: Vec<String> = (0..48).map(|i| format!("crate{i:02}")).collect();
    for name in &names {
        let path = format!("/{}", index_path(name));
        server.put(&path, line(name, "1.0.0", &"ab".repeat(32), "").as_bytes());
    }
    // The first eight requests get no answer the first time.
    for name in &names[..8] {
        trouble(
            &server,
            &format!("/{}", index_path(name)),
            Trouble::Silent,
            1,
        );
    }
    let mut registry = Registry::with_options(Options {
        connections: 8,
        timeouts: quick(),
        ..server.options(&temp)
    });
    // How many attempts run at once, at most, after the first silence.
    let seen = Arc::new(Mutex::new(Vec::<(Instant, Instant, bool)>::new()));
    let sink = seen.clone();
    registry.client.observer = Some(Arc::new(move |r: &http::Report| {
        let entry = (r.started, r.started + r.total, r.error.is_some());
        sink.lock().unwrap().push(entry);
    }));
    let asked: Vec<&str> = names.iter().map(String::as_str).collect();
    let results = registry.query_many(&asked, &mut no_progress());
    assert!(results.iter().all(Result::is_ok));
    assert_eq!(registry.stats().retries, 8);

    let seen = seen.lock().unwrap();
    let silence = seen.iter().filter(|a| a.2).map(|a| a.1).min().unwrap();
    let after: Vec<_> = seen.iter().filter(|a| a.0 >= silence).collect();
    let at_once = |at: Instant| after.iter().filter(|a| a.0 <= at && at < a.1).count();
    // Half as many right after (the eight that failed together count
    // once), and more again as answers come.
    assert!(at_once(after.iter().map(|a| a.0).min().unwrap()) <= 4);
    let most = after.iter().map(|a| at_once(a.0)).max().unwrap();
    assert!((5..=8).contains(&most), "{most} at once");
}

#[test]
fn waits_for_a_registry_that_stops_answering_for_a_while() {
    let temp = Temp::new("outage");
    let server = Server::start();
    server.state().delay = Duration::from_millis(25);
    let names: Vec<String> = (0..60).map(|i| format!("crate{i:02}")).collect();
    for name in &names {
        let path = format!("/{}", index_path(name));
        server.put(&path, line(name, "1.0.0", &"ab".repeat(32), "").as_bytes());
    }
    // Answers for 0.2 s, then nothing for 3 s: longer than the patience of
    // a request (2 s), as a proxy that has had enough for now.
    let start = Instant::now();
    let outage = (
        start + Duration::from_millis(200),
        start + Duration::from_millis(3200),
    );
    server.state().silent = Some(outage);
    let mut registry = Registry::with_options(Options {
        connections: 4,
        timeouts: http::Timeouts {
            rest: Duration::from_millis(100),
            ..quick()
        },
        ..server.options(&temp)
    });
    let attempts = Arc::new(Mutex::new(Vec::<Instant>::new()));
    let sink = attempts.clone();
    registry.client.observer = Some(Arc::new(move |r: &http::Report| {
        sink.lock().unwrap().push(r.started);
    }));
    let asked: Vec<&str> = names.iter().map(String::as_str).collect();
    let results = registry.query_many(&asked, &mut no_progress());
    let elapsed = start.elapsed();
    // Everything arrived, soon after the server came back.
    for result in &results {
        assert_eq!(result.as_ref().map(|l| l.entries().len()), Ok(1));
    }
    assert!(elapsed >= Duration::from_millis(3200), "took {elapsed:?}");
    assert!(elapsed < Duration::from_secs(12), "took {elapsed:?}");
    // Meanwhile it was asked less and less often: 4 at once, then 2, then
    // 1 at a time, each given half a second, then one every 0.8 s.
    let attempts = attempts.lock().unwrap();
    let during = attempts
        .iter()
        .filter(|at| (outage.0..outage.1).contains(at))
        .count();
    assert!(
        (3..=14).contains(&during),
        "{during} attempts in the outage"
    );
    assert!(registry.stats().retries >= 3);
}

#[test]
fn an_answer_resets_the_count_of_unanswered_attempts() {
    let temp = Temp::new("reset");
    let server = Server::start();
    for name in ["dead", "alive"] {
        let path = format!("/{}", index_path(name));
        server.put(&path, line(name, "0.1.0", &"ab".repeat(32), "").as_bytes());
    }
    trouble(&server, "/de/ad/dead", Trouble::Silent, usize::MAX);
    let registry = Registry::with_options(Options {
        timeouts: http::Timeouts {
            limits: vec![Duration::from_millis(250)],
            pause: Duration::ZERO,
            rest: Duration::ZERO,
        },
        ..server.options(&temp)
    });
    let dead = || registry.query("dead").unwrap_err().to_string();
    for _ in 0..5 {
        let error = dead();
        assert!(error.contains("no answer for 250ms (1 try)"), "{error}");
    }
    // An answer in between: the server is there, the count starts again,
    // and there is three times the patience, for a request (three tries)
    // and for the registry (eight attempts all the same).
    assert!(registry.query("alive").is_ok());
    for _ in 0..2 {
        let error = dead();
        assert!(error.contains("(3 tries)"), "{error}");
    }
    let error = dead();
    assert!(
        error.contains("(2 tries; nothing answers any more)"),
        "{error}"
    );
    assert!(dead().contains("not tried"));
    assert_eq!(server.requests("/de/ad/dead").len(), 13);
}

#[test]
fn recovers_from_a_body_that_stalls_or_ends_early() {
    let temp = Temp::new("body");
    let server = Server::start();
    // Large enough not to fit in the head's packet.
    let lines: String = (0..400)
        .map(|i| line("demo", &format!("0.{i}.0"), &"ab".repeat(32), "") + "\n")
        .collect();
    server.put("/de/mo/demo", lines.as_bytes());
    server.put("/ot/he/other", lines.replace("demo", "other").as_bytes());
    trouble(&server, "/de/mo/demo", Trouble::StallBody, 1);
    trouble(&server, "/ot/he/other", Trouble::CutBody, 2);
    let registry = quick_registry(&server, &temp);

    let start = Instant::now();
    assert_eq!(registry.query("demo").unwrap().entries().len(), 400);
    let elapsed = start.elapsed();
    assert_eq!(server.requests("/de/mo/demo").len(), 2);
    assert!(elapsed >= Duration::from_millis(450), "took {elapsed:?}");
    assert!(elapsed < Duration::from_secs(4), "took {elapsed:?}");

    let start = Instant::now();
    assert_eq!(registry.query("other").unwrap().entries().len(), 400);
    assert_eq!(server.requests("/ot/he/other").len(), 3);
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(registry.stats().retries, 3);

    // The same for a crate file: nothing of the failed transfers is kept.
    let krate = server.publish_one("stalled", "1.0.0");
    let path = "/crates/stalled/1.0.0/download";
    trouble(&server, path, Trouble::StallBody, 1);
    let mut sizes = Vec::new();
    let start = Instant::now();
    let dirs = registry.download_many(std::slice::from_ref(&krate), &mut |p| sizes.push(p.bytes));
    let elapsed = start.elapsed();
    let dir = dirs[0].as_ref().unwrap();
    assert!(dir.join("src/lib.rs").is_file());
    assert_eq!(server.requests(path).len(), 2);
    assert!(elapsed < Duration::from_secs(4), "took {elapsed:?}");
    // The bytes of the first transfer are not counted twice.
    let size = crate_file("stalled", "1.0.0").len() as u64;
    assert_eq!(sizes.iter().max(), Some(&size));
    assert_eq!(sizes.last(), Some(&size));
    trouble(&server, "/crates/cut/1.0.0/download", Trouble::CutBody, 1);
    let krate = server.publish_one("cut", "1.0.0");
    assert!(registry.download(&krate).is_ok());
    assert_eq!(server.requests("/crates/cut/1.0.0/download").len(), 2);
}

/// Sends every request through the proxy it names.
#[derive(Debug)]
struct Through(String);

impl rsurl::net::ProxyResolver for Through {
    fn resolve(&self, _: &rsurl::Url) -> rsurl::net::ProxyChoice {
        rsurl::net::ProxyChoice::Proxy(self.0.clone())
    }
}

#[test]
fn gives_up_on_a_proxy_that_does_not_answer() {
    let temp = Temp::new("proxy");
    // Accepts connections, reads nothing, says nothing.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = format!("http://{}", listener.local_addr().unwrap());
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = accepted.clone();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming().flatten() {
            count.fetch_add(1, Ordering::SeqCst);
            held.push(stream);
        }
    });
    let mut registry = Registry::with_options(Options {
        timeouts: quick(),
        index_url: "https://registry.invalid".into(),
        ..Options::new(temp.0.join("registry"))
    });
    registry.client.resolver = Arc::new(Through(proxy));
    let start = Instant::now();
    let error = registry.query("demo").unwrap_err().to_string();
    let elapsed = start.elapsed();
    assert!(error.contains("(3 tries)"), "{error}");
    // A tunnel was asked for each time, and given up: 0.5 + 0.5 + 1 s.
    assert_eq!(accepted.load(Ordering::SeqCst), 3);
    assert!(elapsed >= Duration::from_millis(1900), "took {elapsed:?}");
    assert!(elapsed < Duration::from_secs(8), "took {elapsed:?}");
}

#[test]
fn fails_fast_when_nothing_listens() {
    let temp = Temp::new("refused");
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let registry = Registry::with_options(Options {
        timeouts: quick(),
        index_url: format!("http://127.0.0.1:{port}"),
        ..Options::new(temp.0.join("registry"))
    });
    let start = Instant::now();
    let error = registry.query("demo").unwrap_err().to_string();
    assert!(error.contains("(3 tries)"), "{error}");
    // Windows does not refuse at once: it tries a closed port again for a
    // second or two before it reports the refusal, so each try runs into
    // its time limit there.
    let limit = Duration::from_secs(if cfg!(windows) { 10 } else { 2 });
    let elapsed = start.elapsed();
    assert!(elapsed < limit, "took {elapsed:?}");
}

#[test]
fn progress_goes_on_while_a_request_is_tried_again() {
    let temp = Temp::new("heartbeat");
    let server = Server::start();
    for name in ["slow", "fast"] {
        let path = format!("/{}", index_path(name));
        server.put(&path, line(name, "0.1.0", &"ab".repeat(32), "").as_bytes());
    }
    trouble(&server, "/sl/ow/slow", Trouble::Silent, 2);
    let registry = quick_registry(&server, &temp);
    let mut calls: Vec<(Instant, usize)> = Vec::new();
    let results = registry.query_many(&["slow", "fast"], &mut |p| {
        calls.push((Instant::now(), p.done));
        assert_eq!(p.total, 2);
    });
    assert!(results.iter().all(Result::is_ok));
    // About a second passed with nothing to report: the callback was
    // called all along, never silent for long.
    assert!(calls.len() >= 5, "{} calls", calls.len());
    let gap = calls.windows(2).map(|w| w[1].0 - w[0].0).max().unwrap();
    assert!(gap < Duration::from_millis(900), "silent for {gap:?}");
    assert_eq!(calls.last().unwrap().1, 2);
    assert!(calls.windows(2).all(|w| w[0].1 <= w[1].1));
}

#[test]
fn a_batch_survives_a_job_that_panics() {
    let temp = Temp::new("panic");
    let registry = Registry::with_options(Options {
        connections: 2,
        ..Options::new(temp.0.join("registry"))
    });
    let items: Vec<u32> = (0..20).collect();
    let mut done = 0;
    let results = registry.batch(
        &items,
        |i| format!("item {i}"),
        |i, _| {
            assert!(*i != 3 && *i != 4 && *i != 11, "boom {i}");
            Ok(*i * 2)
        },
        &mut |p| {
            if p.finished.is_some() {
                done += 1;
            }
        },
    );
    // Every item has its result, in order; the threads went on.
    assert_eq!(done, 20);
    for (i, result) in items.iter().zip(&results) {
        match i {
            3 | 4 | 11 => {
                let error = result.as_ref().unwrap_err().to_string();
                assert!(
                    error.contains(&format!("item {i}")) && error.contains("boom"),
                    "{error}"
                );
            }
            _ => assert_eq!(result, &Ok(i * 2)),
        }
    }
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
    server.state().delay = Duration::from_millis(150);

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
    // One at a time, 25 requests of 150 ms take almost four seconds.
    assert!(elapsed < Duration::from_secs(3), "took {elapsed:?}");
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

#[test]
fn using_a_source_refreshes_its_marker_once_a_day() {
    let temp = Temp::new("marker");
    let registry = Registry::with_options(Options::new(temp.0.clone()));
    let krate = CrateRef {
        name: "demo".into(),
        version: "1.0.0".into(),
        checksum: "0".repeat(64),
    };
    assert_eq!(registry.source_dir(&krate), None);
    let dir = temp.0.join("src").join("demo-1.0.0");
    fs::create_dir_all(&dir).unwrap();
    let marker = dir.join(source::MARKER);
    fs::write(&marker, "").unwrap();
    let set = |age: u64| {
        let time = SystemTime::now() - Duration::from_secs(age);
        File::options()
            .write(true)
            .open(&marker)
            .unwrap()
            .set_modified(time)
            .unwrap();
        time
    };
    let modified = || fs::metadata(&marker).unwrap().modified().unwrap();
    // Used an hour ago: left alone.
    let hour = set(3600);
    assert_eq!(registry.source_dir(&krate), Some(dir.clone()));
    assert!(modified().duration_since(hour).unwrap() < Duration::from_secs(60));
    // Two days ago: now.
    set(2 * 24 * 3600);
    assert_eq!(registry.source_dir(&krate), Some(dir.clone()));
    assert!(SystemTime::now().duration_since(modified()).unwrap() < Duration::from_secs(600));
}

// ─── What is not supported ──────────────────────────────────────────────

#[test]
fn says_what_is_not_supported() {
    let options = |toml: &str| Options::from_config(&Config::from_toml(toml).unwrap());
    // crates.io replaced: by a mirror, a directory, a local registry.
    let error = options("[source.crates-io]\nreplace-with = \"vendored\"\n").unwrap_err();
    assert!(
        error
            .to_string()
            .contains("could not find a configured source with the name `vendored`"),
        "{error}"
    );
    let mirror = options(
        "[source.crates-io]\nreplace-with = \"a\"\n[source.a]\n\
         directory = \"/some/dir\"\nreplace-with = \"m\"\n\
         [source.m]\nregistry = \"sparse+https://mirror.example/index/\"\n",
    )
    .unwrap();
    assert_eq!(mirror.index_url, "https://mirror.example/index");
    // What stands for crates.io is what `Updating` names, as in cargo.
    assert_eq!(mirror.index_shown(), "`m` index");
    assert_eq!(
        Options::new(PathBuf::from("cache")).index_shown(),
        "crates.io index"
    );
    let dir = mirror
        .root
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(
        dir.starts_with("mirror.example-") && dir.len() == 31,
        "{dir}"
    );
    let named = options(
        "[source.crates-io]\nreplace-with = \"m\"\n\
         [registries.m]\nindex = \"sparse+https://mirror.example/index/\"\n",
    )
    .unwrap();
    assert_eq!(
        (named.index_url, named.root),
        (mirror.index_url, mirror.root.clone())
    );
    assert_eq!(
        named.registries,
        [(
            "m".to_string(),
            "sparse+https://mirror.example/index/".to_string()
        )]
    );
    let vendored = options(
        "[source.crates-io]\nreplace-with = \"v\"\n[source.v]\ndirectory = \"/some/vendor\"\n",
    )
    .unwrap();
    assert_eq!(
        vendored.replacement.as_deref(),
        Some(Path::new("/some/vendor"))
    );
    assert_eq!(vendored.index_url, CRATES_IO_INDEX);
    let local = options(
        "[source.crates-io]\nreplace-with = \"l\"\n[source.l]\nlocal-registry = \"/some/reg\"\n",
    )
    .unwrap();
    assert_eq!(local.local.as_deref(), Some(Path::new("/some/reg")));
    assert_ne!(local.root, vendored.root);
    // crates.io can say where it is itself.
    let own = options("[source.crates-io]\ndirectory = \"/some/vendor\"\n").unwrap();
    assert_eq!(own.replacement, vendored.replacement);
    let own = options(
        "[source.crates-io]\nregistry = \"https://github.com/rust-lang/crates.io-index\"\n",
    )
    .unwrap();
    assert_eq!(
        (own.index_url.as_str(), own.mirror),
        (CRATES_IO_INDEX, None)
    );
    for (toml, needle) in [
        (
            "[source.crates-io]\nreplace-with = \"a\"\n[source.a]\ndirectory = \"/d\"\nreplace-with = \"crates-io\"\n",
            "detected a cycle of `replace-with` sources, the source `crates-io` is eventually replaced with itself",
        ),
        (
            "[source.crates-io]\nreplace-with = \"a\"\n[source.a]\nreplace-with = \"b\"\n[source.b]\ndirectory = \"/d\"\n",
            "no source location specified for `source.a`, need `registry`, `local-registry`, `directory`, or `git` defined",
        ),
        // Those that nothing uses are checked as well.
        (
            "[source.a]\n",
            "no source location specified for `source.a`",
        ),
        (
            "[source.a]\ndirectory = \"/d\"\nlocal-registry = \"/e\"\n",
            "more than one source location specified for `source.a`",
        ),
        (
            "[source.a]\ndirectory = \"/d\"\ntag = \"x\"\n",
            "source definition `source.a` specifies `tag`, but that requires a `git` key to be specified",
        ),
        (
            "[source.a]\ndirectory = 1\n",
            "`source.a.directory` expected a string, but found a integer",
        ),
        (
            "[source]\na = 1\n",
            "invalid configuration for key `source.a`\nexpected a table, but found a integer",
        ),
        (
            "[source.a]\nregistry = \"nourl\"\n",
            "configuration key `source.a.registry` specified an invalid URL",
        ),
        (
            "[source.b]\ngit = \"https://example.com/r\"\ntag = \"x\"\n[source.a]\ngit = \"https://example.com/r\"\ntag = \"x\"\n",
            "source `b` defines source https://example.com/r?tag=x, but that source is already defined by `a`\nnote: Sources",
        ),
        (
            "[source.a]\nregistry = \"https://github.com/rust-lang/crates.io-index\"\n",
            "source `a` defines source registry `crates-io`, but that source is already defined by `crates-io`",
        ),
        (
            "[source.a]\nregistry = \"sparse+https://example.com/\"\nreplace-with = \"crates-io\"\n",
            "replacing a source other than crates.io",
        ),
        (
            "[source.crates-io]\nreplace-with = \"a\"\n[source.a]\nregistry = \"https://example.com/index\"\n",
            "a registry with a git index (https://example.com/index; only `sparse+http(s)://` indexes are read) is not supported yet",
        ),
        (
            "[source.crates-io]\nreplace-with = \"a\"\n[source.a]\ngit = \"https://example.com/repo\"\n",
            "not supported yet",
        ),
        (
            "[source.\"git+https://example.com/repo\"]\ngit = \"https://example.com/repo\"\nreplace-with = \"v\"\n[source.v]\nregistry = \"sparse+https://example.com/\"\n",
            "replacing a source other than crates.io",
        ),
        (
            "[source.crates-io]\nreplace-with = \"a\"\n[source.a]\nbranch = \"x\"\n",
            "source definition `source.a` specifies `branch`, but that requires a `git` key",
        ),
    ] {
        let error = options(toml).unwrap_err().to_string();
        assert!(error.contains(needle), "{error}");
    }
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
    // Without a token for it, nothing is asked of it.
    let error = server.registry(&temp).download(&krate).unwrap_err();
    assert!(
        error.to_string().contains("requires authentication"),
        "{error}"
    );
    assert!(server.requests("/crates/demo/0.1.0/download").is_empty());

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

/// A registry whose `config.json` says `auth-required` gets the token of
/// its `[registries]` entry with the index and the crate requests; one
/// that does not say so never sees a token.
#[test]
fn sends_the_token_only_to_a_registry_that_requires_it() {
    let temp = Temp::new("token");
    for required in [true, false] {
        let server = Server::start();
        if required {
            server.put(
                "/config.json",
                format!(
                    "{{\"dl\":\"{}/crates\",\"auth-required\":true}}",
                    server.url
                )
                .as_bytes(),
            );
        }
        let krate = server.publish_one("demo", "0.1.0");
        if required {
            // Even `config.json` is refused without the token.
            server.state().token = Some("sekret-token".into());
        }
        let index = format!("sparse+{}/", server.url);
        let cfg = Config::from_toml(&format!(
            "[registries.private]\nindex = \"{index}\"\ntoken = \"sekret-token\"\n"
        ))
        .unwrap();
        let mut options = server.options(&temp);
        options.root = temp.0.join(format!("registry-{required}"));
        options.registries = vec![("private".into(), index)];
        options.credentials = Some(Arc::new(cfg));
        let registry = Registry::with_options(options);
        assert!(matches!(registry.query("demo").unwrap(), Lookup::Found(_)));
        registry.download(&krate).unwrap();
        for path in ["/de/mo/demo", "/crates/demo/0.1.0/download"] {
            let heads = server.requests(path);
            let sent = |head: &String| {
                head.lines()
                    .any(|line| line.eq_ignore_ascii_case("authorization: sekret-token"))
            };
            assert_eq!(heads.last().map(sent), Some(required), "{path}");
            if !required {
                assert!(!heads.iter().any(sent), "{path}");
            }
        }
    }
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

// ─── Where the time goes, on the real network ───────────────────────────

/// Crates many projects depend on (and one that does not exist): what a
/// cold resolution of a large project asks the index for.
const POPULAR: &str = "\
    serde serde_derive serde_json syn quote proc-macro2 unicode-ident libc cfg-if rand rand_core \
    rand_chacha getrandom bitflags log itoa ryu memchr regex regex-syntax regex-automata \
    aho-corasick once_cell lazy_static autocfg version_check cc pkg-config tokio bytes futures \
    futures-core futures-util pin-project-lite mio socket2 hashbrown indexmap smallvec \
    parking_lot scopeguard lock_api clap anyhow thiserror tracing time chrono url \
    percent-encoding idna base64 futures-channel futures-sink futures-task futures-io \
    futures-macro futures-executor pin-utils slab tokio-util tokio-macros tokio-stream \
    tokio-rustls tokio-native-tls hyper hyper-util hyper-rustls hyper-tls http http-body \
    http-body-util httparse httpdate h2 tower tower-service tower-layer tower-http axum \
    axum-core reqwest rustls rustls-pemfile rustls-webpki rustls-pki-types rustls-native-certs \
    webpki-roots ring untrusted spin subtle zeroize sha2 sha1 md-5 digest block-buffer \
    crypto-common generic-array typenum cpufeatures hmac aes cipher ctr ghash polyval \
    universal-hash aead chacha20 poly1305 chacha20poly1305 curve25519-dalek ed25519-dalek \
    x25519-dalek signature rsa num-bigint num-integer num-traits num-rational num-complex \
    num-iter num_cpus byteorder either itertools crossbeam-utils crossbeam-channel \
    crossbeam-epoch crossbeam-deque crossbeam-queue rayon rayon-core parking_lot_core \
    thread_local dashmap ahash fnv rustc-hash siphasher foldhash equivalent allocator-api2 \
    zerocopy zerocopy-derive ppv-lite86 static_assertions heck unicode-segmentation \
    unicode-width unicode-normalization unicode-bidi unicode-xid tinyvec tinyvec_macros strsim \
    clap_builder clap_derive clap_lex anstyle anstream anstyle-parse anstyle-query colorchoice \
    utf8parse is_terminal_polyfill termcolor atty textwrap os_str_bytes thiserror-impl \
    tracing-core tracing-attributes tracing-subscriber tracing-log sharded-slab matchers \
    nu-ansi-term overload valuable toml toml_edit toml_datetime serde_spanned winnow serde_yaml \
    serde_urlencoded serde_with serde_repr form_urlencoded mime mime_guess encoding_rs ipnet \
    iana-time-zone num_threads time-core time-macros deranged powerfmt uuid semver rustc_version \
    rustversion paste proc-macro-error proc-macro-crate darling darling_core darling_macro \
    ident_case derive_more strum strum_macros async-trait async-stream async-stream-impl \
    pin-project pin-project-internal tempfile fastrand rustix linux-raw-sys errno nix memoffset \
    walkdir same-file glob globset ignore bstr filetime dirs dirs-sys home which shlex jobserver \
    flate2 miniz_oxide adler adler2 crc32fast zstd zstd-safe zstd-sys tar zip bzip2 xz2 lzma-sys \
    libz-sys openssl openssl-sys openssl-probe native-tls foreign-types foreign-types-shared \
    vcpkg cmake bindgen cexpr clang-sys nom minimal-lexical lazycell peeking_take_while \
    libloading prettyplease petgraph fixedbitset bytemuck arrayvec arrayref constant_time_eq \
    blake3 hex data-encoding base64ct const-oid der spki pkcs8 pkcs1 pem-rfc7468 sec1 \
    elliptic-curve p256 ecdsa ff group crypto-bigint rand_xorshift rand_distr wasi wasm-bindgen \
    wasm-bindgen-macro js-sys web-sys windows-sys windows-targets winapi hermit-abi \
    redox_syscall bumpalo cfg_aliases document-features no-such-crate-ship-test-zzz";

/// Fifty of them whose crate files are small.
const SMALL: &str = "\
    cfg-if itoa scopeguard autocfg lazy_static once_cell fnv either byteorder bitflags log ryu \
    memoffset pin-utils slab static_assertions version_check unicode-ident unicode-xid \
    equivalent adler2 hex heck strsim tinyvec_macros percent-encoding form_urlencoded \
    pin-project-lite futures-core futures-sink futures-task futures-io lock_api shlex home \
    same-file utf8parse anstyle colorchoice is_terminal_polyfill foreign-types-shared \
    openssl-probe untrusted subtle zeroize constant_time_eq arrayref base64ct const-oid \
    cpufeatures";

/// Measures the requests of a cold run against crates.io: the index files
/// of [`POPULAR`], then the crate files of [`SMALL`]. Prints one line per
/// attempt that failed or took more than a second (every attempt with
/// `SHIP_TEST_VERBOSE`), and a summary: whether connections were reused,
/// how long the requests took, how many were made again.
///
/// ```text
/// CARGO_HOME=/somewhere/to/throw/away SHIP_TEST_CONNECTIONS=8 \
///     cargo test -- --ignored --nocapture real_network_timings
/// ```
///
/// `SHIP_TEST_CONNECTIONS` defaults to the registry's default. Run it with
/// and without the proxy variables to compare. Be considerate: this is
/// some 360 requests to crates.io.
#[test]
#[ignore = "needs the network"]
fn real_network_timings() {
    let temp;
    let root = match std::env::var_os("CARGO_HOME") {
        Some(home) => PathBuf::from(home).join("ship/registry/crates.io"),
        None => {
            temp = Temp::new("timings");
            temp.0.join("registry")
        }
    };
    let _ = fs::remove_dir_all(&root);
    let mut options = Options::new(root);
    if let Some(n) = std::env::var("SHIP_TEST_CONNECTIONS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        options.connections = n;
    }
    let verbose = std::env::var_os("SHIP_TEST_VERBOSE").is_some();
    let connections = options.connections;
    let mut registry = Registry::with_options(options);
    let reports = Arc::new(Mutex::new(Vec::<http::Report>::new()));
    let sink = reports.clone();
    registry.client.observer = Some(Arc::new(move |report| {
        sink.lock().unwrap().push(report.clone());
    }));
    let url = rsurl::Url::parse(CRATES_IO_INDEX).unwrap();
    let route = match download::environment_proxy().resolve(&url) {
        rsurl::net::ProxyChoice::Proxy(_) => "through a proxy",
        _ => "no proxy",
    };
    println!("{connections} at a time, {route}");

    // Says how a batch went.
    let origin = Instant::now();
    let summarize = |what: &str, wall: Duration, silence: Duration| {
        let mut reports = std::mem::take(&mut *reports.lock().unwrap());
        reports.sort_by_key(|r| r.started);
        let at = |trace: &[(Duration, String)], what: &str| {
            let line = trace.iter().find(|(_, line)| line.contains(what));
            line.map(|(at, _)| format!("{at:.0?}"))
                .unwrap_or_else(|| "-".into())
        };
        let (mut new, mut reused, mut failed) = (0, 0, 0);
        let mut times = Vec::new();
        for r in &reports {
            let connection = if r.trace.iter().any(|(_, l)| l.contains("Trying ")) {
                new += 1;
                "new"
            } else if r.trace.iter().any(|(_, l)| l.contains("Reusing")) {
                reused += 1;
                "reused"
            } else {
                "?"
            };
            match &r.error {
                Some(_) => failed += 1,
                None => times.push(r.total),
            }
            if verbose || r.error.is_some() || r.total > Duration::from_secs(1) {
                println!(
                    "  +{:.3?} {} try {}: {connection} connection (tcp {}, tunnel {}, tls {}), \
                     head {}, total {:.0?}, {} bytes, {}",
                    r.started - origin,
                    r.url.rsplit_once(".io/").map_or("", |(_, path)| path),
                    r.attempt,
                    at(&r.trace, "Connected to"),
                    at(&r.trace, "CONNECT tunnel established"),
                    at(&r.trace, "SSL connection using"),
                    r.head.map_or("-".into(), |d| format!("{d:.0?}")),
                    r.total,
                    r.bytes,
                    match (&r.error, r.status) {
                        (Some(error), _) => error.clone(),
                        (None, status) => format!("status {}", status.unwrap_or(0)),
                    }
                );
            }
        }
        times.sort_unstable();
        let quantile = |q: usize| {
            times
                .get(times.len() * q / 100)
                .copied()
                .unwrap_or_default()
        };
        println!(
            "{what}: {wall:.2?}; {} attempts ({failed} failed), {new} new connections, \
             {reused} reused; an answered attempt took {:.0?} (median), {:.0?} (9 in 10), \
             {:.0?} (longest); longest silence of the progress callback {silence:.0?}",
            reports.len(),
            quantile(50),
            quantile(90),
            times.last().copied().unwrap_or_default(),
        );
    };

    let names: Vec<&str> = POPULAR.split_whitespace().collect();
    let (mut last, mut silence) = (Instant::now(), Duration::ZERO);
    let start = Instant::now();
    let results = registry.query_many(&names, &mut |_| {
        silence = silence.max(last.elapsed());
        last = Instant::now();
    });
    let wall = start.elapsed();
    summarize(&format!("{} index files", names.len()), wall, silence);
    let errors: Vec<String> = results
        .iter()
        .filter_map(|r| r.as_ref().err().map(Error::to_string))
        .collect();
    assert!(errors.is_empty(), "{errors:#?}");

    let crates: Vec<CrateRef> = SMALL
        .split_whitespace()
        .map(|name| {
            let lookup = registry.query(name).unwrap();
            let newest = lookup.entries().iter().rev().find(|e| !e.yanked);
            newest.unwrap_or_else(|| panic!("{name}")).crate_ref()
        })
        .collect();
    let (mut last, mut silence) = (Instant::now(), Duration::ZERO);
    let start = Instant::now();
    let dirs = registry.download_many(&crates, &mut |_| {
        silence = silence.max(last.elapsed());
        last = Instant::now();
    });
    let wall = start.elapsed();
    let stats = registry.stats();
    summarize(
        &format!(
            "{} crate files ({} KiB) and config.json",
            crates.len(),
            stats.crate_bytes >> 10
        ),
        wall,
        silence,
    );
    for (krate, dir) in crates.iter().zip(dirs) {
        let dir = dir.unwrap_or_else(|e| panic!("{}: {e}", krate.dir_name()));
        assert!(dir.join("Cargo.toml").is_file());
    }
    println!("{} requests were made again", stats.retries);
}
