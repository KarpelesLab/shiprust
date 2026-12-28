//! A registry on the loopback interface for the tests: a sparse index and
//! the crate files it names, served from memory. Nothing here reaches any
//! other host.

use super::{Sandbox, ok};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

/// The files of a registry, by path, and the requests it received.
#[derive(Default)]
struct Shared {
    files: HashMap<String, Vec<u8>>,
    requests: Vec<String>,
}

/// A registry serving on `url` what [`Loopback::publish`] gave it.
pub struct Loopback {
    /// `http://127.0.0.1:<port>`.
    pub url: String,
    shared: Arc<Mutex<Shared>>,
}

/// Where the index keeps the entry of `name`.
pub fn index_path(name: &str) -> String {
    match name.len() {
        1 => format!("1/{name}"),
        2 => format!("2/{name}"),
        3 => format!("3/{}/{name}", &name[..1]),
        _ => format!("{}/{}/{name}", &name[..2], &name[2..4]),
    }
}

/// `bytes` in hexadecimal.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl Loopback {
    /// Starts a registry with an empty index.
    pub fn start() -> Loopback {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let shared = Arc::new(Mutex::new(Shared::default()));
        let registry = Loopback {
            url: url.clone(),
            shared: shared.clone(),
        };
        registry.add(
            "/config.json",
            format!("{{\"dl\":\"{url}/dl\",\"api\":\"{url}\"}}").into_bytes(),
        );
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let shared = shared.clone();
                std::thread::spawn(move || serve(stream, &shared));
            }
        });
        registry
    }

    /// The value of `registries.<name>.index` for this registry.
    pub fn index(&self) -> String {
        format!("sparse+{}/", self.url)
    }

    /// Serves `bytes` at `path` (`/config.json`).
    pub fn add(&self, path: &str, bytes: Vec<u8>) {
        let mut shared = self.shared.lock().unwrap();
        shared.files.insert(path.to_string(), bytes);
    }

    /// Stops serving `path`.
    pub fn remove(&self, path: &str) {
        self.shared.lock().unwrap().files.remove(path);
    }

    /// The paths asked for so far, as `METHOD path`.
    pub fn requests(&self) -> Vec<String> {
        self.shared.lock().unwrap().requests.clone()
    }

    /// Packages the package `name` `version` of the directory `dir` of
    /// `sandbox` with `ship package`, and has the registry hold it: its
    /// crate file and its line of the index, with the dependencies `deps`
    /// (the JSON objects of the index, separated by commas). Returns the
    /// checksum of the crate file.
    pub fn publish(
        &self,
        sandbox: &Sandbox,
        dir: &str,
        name: &str,
        version: &str,
        deps: &str,
    ) -> String {
        let out = sandbox.path(&format!("packaged-{name}"));
        ok(&mut sandbox.ship(
            dir,
            &[
                "package",
                "--no-verify",
                "--allow-dirty",
                "--target-dir",
                out.to_str().unwrap(),
            ],
        ));
        let file = out.join("package").join(format!("{name}-{version}.crate"));
        let bytes = std::fs::read(&file).unwrap();
        let checksum = hex(&purecrypto::hash::sha256(&bytes));
        self.add(&format!("/dl/{name}/{version}/download"), bytes);
        let line = format!(
            "{{\"name\":\"{name}\",\"vers\":\"{version}\",\"deps\":[{deps}],\
             \"cksum\":\"{checksum}\",\"features\":{{}},\"yanked\":false}}\n"
        );
        let path = format!("/{}", index_path(name));
        let mut shared = self.shared.lock().unwrap();
        shared
            .files
            .entry(path)
            .or_default()
            .extend_from_slice(line.as_bytes());
        checksum
    }
}

fn serve(mut stream: TcpStream, shared: &Mutex<Shared>) {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => return,
        }
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let mut first = head.lines().next().unwrap_or("").split(' ');
    let method = first.next().unwrap_or("").to_string();
    let path = first.next().unwrap_or("").to_string();
    let found = {
        let mut shared = shared.lock().unwrap();
        shared.requests.push(format!("{method} {path}"));
        shared.files.get(&path).cloned()
    };
    let (status, body) = match found {
        Some(body) if method == "GET" => (200, body),
        _ => (404, Vec::new()),
    };
    let head = format!(
        "HTTP/1.1 {status} Whatever\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&body);
}
