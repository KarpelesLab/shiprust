//! Tests of the installer. All offline: a server on the loopback interface
//! hands out a synthetic distribution. The one test that downloads a real
//! toolchain is `#[ignore]`d.

use super::manifest::{Format, Manifest, Profile};
use super::tar::{Archive, Kind};
use super::*;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

const HOST: &str = "x86_64-unknown-linux-gnu";

// ─── Building archives ──────────────────────────────────────────────────

/// A tar archive under construction.
#[derive(Default)]
struct Tar(Vec<u8>);

impl Tar {
    fn header(&mut self, name: &str, size: usize, mode: u32, flag: u8, link: &str) {
        let mut block = [0u8; 512];
        // POSIX ustar: a long name is split between `prefix` and `name`.
        let (prefix, short) = if name.len() > 100 {
            let cut = name[..name.len().min(155)]
                .rfind('/')
                .expect("splittable name");
            (&name[..cut], &name[cut + 1..])
        } else {
            ("", name)
        };
        block[..short.len()].copy_from_slice(short.as_bytes());
        block[100..108].copy_from_slice(format!("{mode:07o}\0").as_bytes());
        block[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
        block[156] = flag;
        block[157..157 + link.len()].copy_from_slice(link.as_bytes());
        block[257..263].copy_from_slice(b"ustar\0");
        block[263..265].copy_from_slice(b"00");
        block[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
        block[148..156].fill(b' ');
        let sum: u32 = block.iter().map(|&b| b as u32).sum();
        block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        self.0.extend_from_slice(&block);
    }

    fn data(&mut self, data: &[u8]) {
        self.0.extend_from_slice(data);
        self.0.resize(self.0.len().next_multiple_of(512), 0);
    }

    fn file(&mut self, name: &str, mode: u32, data: &[u8]) -> &mut Tar {
        self.header(name, data.len(), mode, b'0', "");
        self.data(data);
        self
    }

    fn dir(&mut self, name: &str) -> &mut Tar {
        self.header(name, 0, 0o755, b'5', "");
        self
    }

    fn symlink(&mut self, name: &str, target: &str) -> &mut Tar {
        self.header(name, 0, 0o777, b'2', target);
        self
    }

    fn hardlink(&mut self, name: &str, target: &str) -> &mut Tar {
        self.header(name, 0, 0o644, b'1', target);
        self
    }

    /// A file whose name is given by a GNU `L` entry.
    fn gnu_long(&mut self, name: &str, data: &[u8]) -> &mut Tar {
        let mut long = name.as_bytes().to_vec();
        long.push(0);
        self.header("././@LongLink", long.len(), 0o644, b'L', "");
        self.data(&long);
        self.file("truncated", 0o644, data)
    }

    /// A file whose name is given by a pax extended header.
    fn pax(&mut self, name: &str, data: &[u8]) -> &mut Tar {
        let record = |key: &str, value: &str| {
            let body = format!(" {key}={value}\n");
            let mut len = body.len() + 1;
            while format!("{len}").len() + body.len() != len {
                len = format!("{len}").len() + body.len();
            }
            format!("{len}{body}")
        };
        let records = record("mtime", "1.5") + &record("path", name);
        self.header("PaxHeaders/x", records.len(), 0o644, b'x', "");
        self.data(records.as_bytes());
        self.file("truncated", 0o644, data)
    }

    fn finish(&mut self) -> Vec<u8> {
        let mut out = std::mem::take(&mut self.0);
        out.extend_from_slice(&[0u8; 1024]);
        out
    }
}

fn xz(data: &[u8]) -> Vec<u8> {
    let mut writer = compcol::io::EncoderWriter::new(Vec::new(), compcol::xz::Encoder::new());
    writer.write_all(data).unwrap();
    writer.finish().unwrap()
}

fn gz(data: &[u8]) -> Vec<u8> {
    let mut writer = compcol::io::EncoderWriter::new(Vec::new(), compcol::gzip::Encoder::new());
    writer.write_all(data).unwrap();
    writer.finish().unwrap()
}

fn sha256(data: &[u8]) -> String {
    download::hex(&purecrypto::hash::sha256(data))
}

/// A rust-installer tarball with one component.
fn installer_tarball(
    top: &str,
    component: &str,
    files: &[(&str, u32, &str)],
    dirs: &[&str],
) -> Vec<u8> {
    let mut tar = Tar::default();
    tar.dir(&format!("{top}/"));
    tar.file(
        &format!("{top}/components"),
        0o644,
        format!("{component}\n").as_bytes(),
    );
    tar.file(&format!("{top}/rust-installer-version"), 0o644, b"3\n");
    tar.file(&format!("{top}/install.sh"), 0o755, b"#!/bin/sh\n");
    let mut list = String::new();
    for (path, mode, content) in files {
        tar.file(
            &format!("{top}/{component}/{path}"),
            *mode,
            content.as_bytes(),
        );
        if !dirs.iter().any(|d| path.starts_with(&format!("{d}/"))) {
            list.push_str(&format!("file:{path}\n"));
        }
    }
    for dir in dirs {
        list.push_str(&format!("dir:{dir}\n"));
    }
    tar.file(
        &format!("{top}/{component}/manifest.in"),
        0o644,
        list.as_bytes(),
    );
    tar.finish()
}

// ─── A scratch directory ────────────────────────────────────────────────

struct Temp(PathBuf);

impl Temp {
    fn new(tag: &str) -> Temp {
        let dir =
            std::env::temp_dir().join(format!("shiprust-install-{}-{tag}", std::process::id()));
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

// ─── A distribution server ──────────────────────────────────────────────

/// Serves `files` (path → body) over HTTP on the loopback interface, and
/// keeps the requests it received.
struct Server {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
}

fn serve(files: HashMap<String, Vec<u8>>) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                match stream.read(&mut byte) {
                    Ok(1) => request.push(byte[0]),
                    _ => break,
                }
            }
            let request = String::from_utf8_lossy(&request).into_owned();
            let path = request.split(' ').nth(1).unwrap_or("").to_string();
            seen.lock().unwrap().push(request);
            let _ = match files.get(&path) {
                Some(body) => stream
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .and_then(|()| stream.write_all(body)),
                None => stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                ),
            };
        }
    });
    Server { url, requests }
}

/// A synthetic distribution of Rust 1.95.0 for [`HOST`]: rustc (with a
/// directory and a symbolic link), cargo (gzip only), rust-std (sharing
/// `lib/rustlib` with rustc), clippy and rust-docs.
struct Dist {
    files: HashMap<String, Vec<u8>>,
    manifest: String,
}

fn dist() -> Dist {
    let mut files = HashMap::new();
    let mut manifest = String::from(
        "manifest-version = \"2\"\ndate = \"2026-04-16\"\n\n[pkg.rust]\nversion = \"1.95.0 (59807616e 2026-04-14)\"\n",
    );
    let mut add = |pkg: &str, target: &str, tarball: Vec<u8>, format: Format| {
        let (ext, body) = match format {
            Format::Xz => ("xz", xz(&tarball)),
            Format::Gz => ("gz", gz(&tarball)),
        };
        let path = format!("/dist/2026-04-16/{pkg}-1.95.0-{target}.tar.{ext}");
        // As in real manifests, the URLs name Rust's own server.
        let url = format!("{DEFAULT_DIST_SERVER}{path}");
        let hash = sha256(&body);
        let key = if target == "*" { "\"*\"" } else { target };
        manifest.push_str(&format!("\n[pkg.{pkg}.target.{key}]\navailable = true\n"));
        match format {
            Format::Xz => manifest.push_str(&format!(
                "url = \"{url}.unused.gz\"\nhash = \"{hash}\"\nxz_url = \"{url}\"\nxz_hash = \"{hash}\"\n"
            )),
            Format::Gz => manifest.push_str(&format!("url = \"{url}\"\nhash = \"{hash}\"\n")),
        }
        files.insert(path, body);
    };

    let mut rustc = Tar::default();
    let top = format!("rustc-1.95.0-{HOST}");
    rustc
        .file(&format!("{top}/components"), 0o644, b"rustc\n")
        .file(&format!("{top}/rust-installer-version"), 0o644, b"3\n")
        .file(&format!("{top}/rustc/bin/rustc"), 0o755, b"#!/bin/sh\necho rustc 1.95.0\n")
        .dir(&format!("{top}/rustc/lib/rustlib/{HOST}/bin/"))
        .file(&format!("{top}/rustc/lib/rustlib/{HOST}/bin/rust-lld"), 0o755, b"lld")
        .file(&format!("{top}/rustc/lib/librustc_driver.so"), 0o644, b"driver")
        .symlink(&format!("{top}/rustc/lib/librustc.so"), "librustc_driver.so")
        .file(&format!("{top}/rustc/share/doc/rust/README.md"), 0o644, b"readme")
        .file(
            &format!("{top}/rustc/manifest.in"),
            0o644,
            b"file:bin/rustc\nfile:lib/librustc_driver.so\nfile:lib/librustc.so\ndir:lib/rustlib\ndir:share/doc/rust\n",
        );
    add("rustc", HOST, rustc.finish(), Format::Xz);

    add(
        "cargo",
        HOST,
        installer_tarball(
            &format!("cargo-1.95.0-{HOST}"),
            "cargo",
            &[("bin/cargo", 0o755, "#!/bin/sh\necho cargo\n")],
            &[],
        ),
        Format::Gz,
    );
    // rust-std's `dir:lib/rustlib` meets the one rustc installed.
    add(
        "rust-std",
        HOST,
        installer_tarball(
            &format!("rust-std-1.95.0-{HOST}"),
            &format!("rust-std-{HOST}"),
            &[(&format!("lib/rustlib/{HOST}/lib/libstd.rlib"), 0o644, "std")],
            &["lib/rustlib"],
        ),
        Format::Xz,
    );
    add(
        "rust-std",
        "wasm32-unknown-unknown",
        installer_tarball(
            "rust-std-1.95.0-wasm32-unknown-unknown",
            "rust-std-wasm32-unknown-unknown",
            &[(
                "lib/rustlib/wasm32-unknown-unknown/lib/libstd.rlib",
                0o644,
                "wasm std",
            )],
            &["lib/rustlib"],
        ),
        Format::Xz,
    );
    add(
        "clippy-preview",
        HOST,
        installer_tarball(
            &format!("clippy-1.95.0-{HOST}"),
            "clippy-preview",
            &[("bin/cargo-clippy", 0o755, "clippy")],
            &[],
        ),
        Format::Xz,
    );
    add(
        "rust-docs",
        HOST,
        installer_tarball(
            &format!("rust-docs-1.95.0-{HOST}"),
            "rust-docs",
            &[("share/doc/rust/html/index.html", 0o644, "docs")],
            &["share/doc/rust/html"],
        ),
        Format::Xz,
    );
    add(
        "rust-src",
        "*",
        installer_tarball(
            "rust-src-1.95.0",
            "rust-src",
            &[(
                "lib/rustlib/src/rust/library/core/src/lib.rs",
                0o644,
                "core",
            )],
            &["lib/rustlib/src/rust"],
        ),
        Format::Xz,
    );
    manifest.push_str(
        "\n[renames.clippy]\nto = \"clippy-preview\"\n\n[profiles]\n\
         minimal = [\"rustc\", \"cargo\", \"rust-std\", \"rust-mingw\"]\n\
         default = [\"rustc\", \"cargo\", \"rust-std\", \"rust-mingw\", \"rust-docs\", \"rustfmt-preview\", \"clippy-preview\"]\n",
    );
    Dist { files, manifest }
}

impl Dist {
    /// Publishes the manifest as `channel` and starts the server.
    fn serve(mut self, manifest_path: &str) -> Server {
        let hash = format!("{}  channel-rust.toml\n", sha256(self.manifest.as_bytes()));
        self.files
            .insert(format!("{manifest_path}.sha256"), hash.into_bytes());
        self.files
            .insert(manifest_path.to_string(), self.manifest.into_bytes());
        serve(self.files)
    }
}

fn options(server: &Server) -> Options {
    Options {
        dist_server: server.url.clone(),
        quiet: true,
        ..Options::default()
    }
}

/// [`options`], with cargo as a component asked for.
fn with_cargo(server: &Server) -> Options {
    Options {
        components: vec!["cargo".into()],
        ..options(server)
    }
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The entries of `dir`, sorted.
fn listing(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

// ─── Specs ──────────────────────────────────────────────────────────────

#[test]
fn specs() {
    let spec = |s: &str| Spec::parse(s).unwrap();
    assert_eq!(spec("1.95").dir_name(HOST), format!("1.95-{HOST}"));
    assert_eq!(spec("1.95.0").dir_name(HOST), format!("1.95.0-{HOST}"));
    assert_eq!(spec("stable").dir_name(HOST), format!("stable-{HOST}"));
    assert_eq!(
        spec("nightly-2026-01-01").dir_name(HOST),
        format!("nightly-2026-01-01-{HOST}")
    );
    assert_eq!(
        spec("1.95").manifest_url("https://x"),
        "https://x/dist/channel-rust-1.95.toml"
    );
    assert_eq!(
        spec("nightly-2026-01-01").manifest_url("https://x"),
        "https://x/dist/2026-01-01/channel-rust-nightly.toml"
    );
    assert_eq!(
        spec("1.95.0-beta.2").manifest_url("https://x"),
        "https://x/dist/channel-rust-1.95.0-beta.2.toml"
    );
    let full = spec("beta-2026-02-03-aarch64-apple-darwin");
    assert_eq!(full.channel, "beta");
    assert_eq!(full.date.as_deref(), Some("2026-02-03"));
    assert_eq!(full.host.as_deref(), Some("aarch64-apple-darwin"));
    assert_eq!(
        spec("stable-x86_64-pc-windows-msvc").host.as_deref(),
        Some("x86_64-pc-windows-msvc")
    );
    for bad in [
        "",
        "1",
        "1.2.3.4",
        "../x",
        "stable-../../x",
        "nightly/x",
        "1.95-a/b",
        "foo",
        "stable-",
    ] {
        assert!(Spec::parse(bad).is_err(), "{bad:?} should be refused");
    }
}

// ─── Manifests ──────────────────────────────────────────────────────────

#[test]
fn manifest_selection() {
    let manifest = Manifest::parse(&dist().manifest).unwrap();
    assert_eq!(manifest.version(), Some("1.95.0"));
    let names = |profile, components: &[&str], targets: &[&str]| -> Vec<String> {
        let components: Vec<String> = components.iter().map(|c| c.to_string()).collect();
        let targets: Vec<String> = targets.iter().map(|c| c.to_string()).collect();
        manifest
            .select(profile, None, HOST, &components, &targets)
            .unwrap()
            .iter()
            .map(|p| p.component_name())
            .collect()
    };
    // Never cargo, which ship does not run; no rust-mingw for this host, no rustfmt in this distribution: skipped.
    assert_eq!(
        names(Profile::Minimal, &[], &[]),
        [format!("rustc-{HOST}"), format!("rust-std-{HOST}")]
    );
    // The default profile, without the documentation.
    assert_eq!(
        names(Profile::Default, &[], &[]).last().unwrap(),
        &format!("clippy-preview-{HOST}")
    );
    assert_eq!(names(Profile::Default, &[], &[]).len(), 3);
    // Renames, packages for every target, extra targets, no duplicates.
    assert_eq!(
        names(
            Profile::Minimal,
            &["clippy", "rust-src", "cargo"],
            &["wasm32-unknown-unknown"]
        )[2..],
        [
            format!("clippy-preview-{HOST}"),
            "rust-src".to_string(),
            format!("cargo-{HOST}"),
            "rust-std-wasm32-unknown-unknown".to_string()
        ]
    );
    // cargo comes as gzip only, the others as xz.
    let cargo = manifest.package("cargo", HOST).unwrap().unwrap();
    assert_eq!(cargo.format, Format::Gz);
    assert_eq!(
        manifest.package("rustc", HOST).unwrap().unwrap().format,
        Format::Xz
    );

    let select = |components: &[&str], targets: &[&str], host: &str| {
        let components: Vec<String> = components.iter().map(|c| c.to_string()).collect();
        let targets: Vec<String> = targets.iter().map(|c| c.to_string()).collect();
        manifest.select(Profile::Minimal, None, host, &components, &targets)
    };
    assert!(select(&["miri"], &[], HOST).unwrap_err().contains("miri"));
    assert!(
        select(&[], &["mips-unknown-none"], HOST)
            .unwrap_err()
            .contains("rust-std")
    );
    assert!(
        select(&[], &[], "riscv64gc-unknown-linux-gnu")
            .unwrap_err()
            .contains("rustc")
    );

    assert!(Manifest::parse("manifest-version = \"3\"").is_err());
    let bad_hash = dist()
        .manifest
        .replacen("xz_hash = \"", "xz_hash = \"zz", 1);
    assert!(
        Manifest::parse(&bad_hash)
            .unwrap()
            .package("rustc", HOST)
            .is_err()
    );
}

// ─── tar ────────────────────────────────────────────────────────────────

#[test]
fn tar_entries() {
    let long = format!(
        "{}/file.txt",
        "d".repeat(60).repeat(3).replace("ddd", "dd/")
    );
    let ustar_long = format!("{}/{}", "p".repeat(120), "n".repeat(90));
    let mut tar = Tar::default();
    let bytes = tar
        .dir("top/")
        .file("top/a.txt", 0o644, b"hello")
        .file("top/bin/tool", 0o755, &[7u8; 1300])
        .symlink("top/link", "a.txt")
        .hardlink("top/hard", "top/a.txt")
        .gnu_long(&long, b"long")
        .pax("top/päx name", b"pax")
        .file(&ustar_long, 0o600, b"prefixed")
        .file("top/empty", 0o644, b"")
        .finish();
    let mut archive = Archive::new(&bytes[..]);
    let mut seen = Vec::new();
    while let Some(entry) = archive.next_entry().unwrap() {
        let mut data = Vec::new();
        archive.read_to_end(&mut data).unwrap();
        assert_eq!(data.len() as u64, entry.size);
        seen.push((entry.path, entry.kind, entry.mode, data));
    }
    let expect: Vec<(String, Kind, u32, Vec<u8>)> = vec![
        ("top/".into(), Kind::Dir, 0o755, vec![]),
        ("top/a.txt".into(), Kind::File, 0o644, b"hello".to_vec()),
        ("top/bin/tool".into(), Kind::File, 0o755, vec![7u8; 1300]),
        (
            "top/link".into(),
            Kind::Symlink("a.txt".into()),
            0o777,
            vec![],
        ),
        (
            "top/hard".into(),
            Kind::Hardlink("top/a.txt".into()),
            0o644,
            vec![],
        ),
        (long, Kind::File, 0o644, b"long".to_vec()),
        ("top/päx name".into(), Kind::File, 0o644, b"pax".to_vec()),
        (ustar_long, Kind::File, 0o600, b"prefixed".to_vec()),
        ("top/empty".into(), Kind::File, 0o644, vec![]),
    ];
    assert_eq!(seen, expect);

    // Unread data is skipped.
    let mut archive = Archive::new(&bytes[..]);
    let mut count = 0;
    while archive.next_entry().unwrap().is_some() {
        count += 1;
    }
    assert_eq!(count, 9);

    // Damage is reported, not unpacked.
    let mut damaged = bytes.clone();
    damaged[512 + 3] ^= 1;
    let mut archive = Archive::new(&damaged[..]);
    archive.next_entry().unwrap();
    assert!(archive.next_entry().unwrap_err().contains("checksum"));
    let mut archive = Archive::new(&bytes[..512 * 3 + 100]);
    archive.next_entry().unwrap();
    archive.next_entry().unwrap();
    assert!(archive.next_entry().unwrap_err().contains("truncated"));
}

fn unpack_bytes(bytes: &[u8], dest: &Path) -> Result<Vec<(String, bool)>, String> {
    let dir = unpack::open_dir(dest)?;
    unpack::unpack(bytes, &dir).map(|(entries, _)| entries)
}

#[test]
fn unpack_writes_files() {
    let temp = Temp::new("unpack");
    let dest = temp.0.join("dest");
    fs::create_dir(&dest).unwrap();
    let mut tar = Tar::default();
    let bytes = tar
        .file("./top/a.txt", 0o644, b"hello")
        .file("top/bin/tool", 0o755, b"tool")
        .hardlink("top/hard", "top/a.txt")
        .file("top/a.txt", 0o644, b"again")
        .finish();
    let entries = unpack_bytes(&bytes, &dest).unwrap();
    assert_eq!(entries[0], ("top/a.txt".to_string(), false));
    assert_eq!(read(&dest.join("top/a.txt")), "again");
    assert_eq!(read(&dest.join("top/bin/tool")), "tool");
    assert_eq!(read(&dest.join("top/hard")), "hello");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &str| fs::metadata(dest.join(p)).unwrap().permissions().mode() & 0o111;
        assert_ne!(mode("top/bin/tool"), 0);
        assert_eq!(mode("top/a.txt"), 0);
    }
}

#[cfg(unix)]
#[test]
fn unpack_keeps_symlinks() {
    let temp = Temp::new("symlink");
    let dest = temp.0.join("dest");
    fs::create_dir(&dest).unwrap();
    let mut tar = Tar::default();
    let bytes = tar
        .file("top/lib/real.so", 0o644, b"lib")
        .symlink("top/lib/alias.so", "real.so")
        .symlink("top/bin/up", "../lib/real.so")
        .finish();
    unpack_bytes(&bytes, &dest).unwrap();
    assert_eq!(
        fs::read_link(dest.join("top/lib/alias.so")).unwrap(),
        Path::new("real.so")
    );
    assert_eq!(read(&dest.join("top/bin/up")), "lib");
}

#[test]
fn unpack_refuses_escapes() {
    let temp = Temp::new("escape");
    let dest = temp.0.join("dest");
    let outside = temp.0.join("outside");
    fs::create_dir(&dest).unwrap();
    fs::create_dir(&outside).unwrap();
    let attempt = |build: &dyn Fn(&mut Tar)| {
        let mut tar = Tar::default();
        build(&mut tar);
        let result = unpack_bytes(&tar.finish(), &dest);
        assert_eq!(listing(&outside), Vec::<String>::new(), "something escaped");
        assert!(!temp.0.join("evil").exists(), "something escaped");
        result
    };
    assert!(
        attempt(&|t| {
            t.file("../evil", 0o644, b"x");
        })
        .is_err()
    );
    assert!(
        attempt(&|t| {
            t.file("top/../../evil", 0o644, b"x");
        })
        .is_err()
    );
    assert!(
        attempt(&|t| {
            t.file("/evil", 0o644, b"x");
        })
        .is_err()
    );
    assert!(
        attempt(&|t| {
            t.hardlink("top/h", "../outside/x");
        })
        .is_err()
    );
    assert!(
        attempt(&|t| {
            t.symlink("top/abs", "/etc");
        })
        .is_err()
    );
    assert!(
        attempt(&|t| {
            t.symlink("top/up", "../../outside");
        })
        .is_err()
    );
    assert!(
        attempt(&|t| {
            t.header("top/fifo", 0, 0o644, b'6', "");
        })
        .is_err()
    );
}

/// The names are not what keeps an archive in: a link that is already
/// there, however it came, is not followed.
#[cfg(unix)]
#[test]
fn unpack_does_not_follow_links() {
    let temp = Temp::new("planted");
    let dest = temp.0.join("dest");
    let outside = temp.0.join("outside");
    fs::create_dir(&dest).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("victim"), "untouched").unwrap();
    std::os::unix::fs::symlink(&outside, dest.join("dir")).unwrap();
    std::os::unix::fs::symlink(outside.join("victim"), dest.join("file")).unwrap();

    let mut tar = Tar::default();
    tar.file("dir/evil", 0o644, b"x");
    assert!(unpack_bytes(&tar.finish(), &dest).is_err());
    assert_eq!(listing(&outside), ["victim"]);

    // A link in the last place is replaced, not written through.
    let mut tar = Tar::default();
    tar.file("file", 0o644, b"mine");
    unpack_bytes(&tar.finish(), &dest).unwrap();
    assert_eq!(read(&dest.join("file")), "mine");
    assert_eq!(read(&outside.join("victim")), "untouched");

    // A link the archive itself makes, then tries to go through.
    let mut tar = Tar::default();
    tar.dir("top/real/")
        .symlink("top/inner", "real")
        .file("top/inner/x", 0o644, b"x");
    assert!(unpack_bytes(&tar.finish(), &dest).is_err());
    assert_eq!(listing(&dest.join("top/real")), Vec::<String>::new());
}

// ─── Installing ─────────────────────────────────────────────────────────

#[test]
fn installs_a_toolchain() {
    let temp = Temp::new("install");
    let home = temp.0.join("rustup");
    let dist = dist();
    let manifest_text = dist.manifest.clone();
    let server = dist.serve("/dist/channel-rust-1.95.toml");

    let dir = install_with(&options(&server), "1.95", HOST, &home).unwrap();
    assert_eq!(dir, home.join("toolchains").join(format!("1.95-{HOST}")));

    // The files, where their manifest.in put them.
    assert!(read(&dir.join("bin/rustc")).contains("rustc 1.95.0"));
    assert!(!dir.join("bin/cargo").exists());
    assert_eq!(read(&dir.join("bin/cargo-clippy")), "clippy");
    assert_eq!(read(&dir.join("lib/librustc_driver.so")), "driver");
    assert_eq!(
        read(&dir.join(format!("lib/rustlib/{HOST}/bin/rust-lld"))),
        "lld"
    );
    // rust-std merged into the lib/rustlib that rustc brought.
    assert_eq!(
        read(&dir.join(format!("lib/rustlib/{HOST}/lib/libstd.rlib"))),
        "std"
    );
    assert_eq!(read(&dir.join("share/doc/rust/README.md")), "readme");
    // No documentation, nothing of the installer itself.
    assert!(!dir.join("share/doc/rust/html").exists());
    assert!(!dir.join("install.sh").exists());
    assert!(!dir.join("components").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &str| fs::metadata(dir.join(p)).unwrap().permissions().mode() & 0o111;
        assert_ne!(mode("bin/rustc"), 0);
        assert_ne!(mode("bin/cargo-clippy"), 0);
        assert_eq!(mode("lib/librustc_driver.so"), 0);
        assert_eq!(
            fs::read_link(dir.join("lib/librustc.so")).unwrap(),
            Path::new("librustc_driver.so")
        );
    }

    // rustup's bookkeeping.
    let rustlib = dir.join("lib/rustlib");
    assert_eq!(
        read(&rustlib.join("components")),
        format!("rustc-{HOST}\nrust-std-{HOST}\nclippy-preview-{HOST}\n")
    );
    assert_eq!(
        read(&rustlib.join(format!("manifest-rustc-{HOST}"))),
        "file:bin/rustc\nfile:lib/librustc_driver.so\nfile:lib/librustc.so\ndir:lib/rustlib\ndir:share/doc/rust\n"
    );
    assert_eq!(
        read(&rustlib.join(format!("manifest-clippy-preview-{HOST}"))),
        "file:bin/cargo-clippy\n"
    );
    assert_eq!(read(&rustlib.join("rust-installer-version")), "3\n");
    assert_eq!(
        read(&rustlib.join("multirust-channel-manifest.toml")),
        manifest_text
    );
    let config: toml::Table = read(&rustlib.join("multirust-config.toml"))
        .parse()
        .unwrap();
    assert_eq!(config["config_version"].as_str(), Some("1"));
    let components = config["components"].as_array().unwrap();
    assert_eq!(components.len(), 3);
    assert_eq!(components[2]["pkg"].as_str(), Some("clippy-preview"));
    assert_eq!(components[2]["target"].as_str(), Some(HOST));
    assert_eq!(
        read(&home.join("update-hashes").join(format!("1.95-{HOST}"))),
        sha256(manifest_text.as_bytes())
    );

    // Nothing left behind but the lock file.
    assert_eq!(listing(&home.join("toolchains")), [format!("1.95-{HOST}")]);
    assert_eq!(
        listing(&home.join("tmp")),
        [format!("ship-install-1.95-{HOST}.lock")]
    );

    // The requests say nothing about who asks.
    let requests = server.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 5, "{requests:#?}");
    for request in &requests {
        let mut headers: Vec<String> = request
            .lines()
            .skip(1)
            .filter(|l| !l.is_empty())
            .map(|l| l.split(':').next().unwrap().to_ascii_lowercase())
            .collect();
        headers.sort();
        assert_eq!(
            headers,
            ["accept", "accept-encoding", "host", "user-agent"],
            "{request}"
        );
        assert!(request.contains(&format!(
            "User-Agent: ship/{}\r\n",
            env!("CARGO_PKG_VERSION")
        )));
    }

    // Installed: asked again, nothing is downloaded.
    let again = install_with(&options(&server), "1.95", HOST, &home).unwrap();
    assert_eq!(again, dir);
    assert_eq!(server.requests.lock().unwrap().len(), 5);
}

#[test]
fn installs_what_is_asked() {
    let temp = Temp::new("options");
    let home = temp.0.join("rustup");
    let server = dist().serve("/dist/2026-04-17/channel-rust-nightly.toml");
    let options = Options {
        profile: Profile::Minimal,
        components: vec!["rust-src".into(), "rust-docs".into()],
        targets: vec!["wasm32-unknown-unknown".into()],
        ..options(&server)
    };
    // The host can be part of the spec.
    let spec = format!("nightly-2026-04-17-{HOST}");
    let dir = install_with(&options, &spec, "aarch64-apple-darwin", &home).unwrap();
    assert_eq!(
        dir,
        home.join("toolchains")
            .join(format!("nightly-2026-04-17-{HOST}"))
    );
    assert!(!dir.join("bin/cargo-clippy").exists());
    assert_eq!(
        read(&dir.join("lib/rustlib/src/rust/library/core/src/lib.rs")),
        "core"
    );
    assert_eq!(
        read(&dir.join("lib/rustlib/wasm32-unknown-unknown/lib/libstd.rlib")),
        "wasm std"
    );
    // rust-docs' `dir:share/doc/rust/html` lands inside rustc's share/doc/rust.
    assert_eq!(read(&dir.join("share/doc/rust/html/index.html")), "docs");
    assert_eq!(read(&dir.join("share/doc/rust/README.md")), "readme");
    assert_eq!(
        read(&dir.join("lib/rustlib/components")),
        format!(
            "rustc-{HOST}\nrust-std-{HOST}\nrust-src\nrust-docs-{HOST}\nrust-std-wasm32-unknown-unknown\n"
        )
    );
    assert!(read(&dir.join("lib/rustlib/multirust-config.toml")).contains("target = \"*\""));
}

/// A failed installation leaves no toolchain and no temporary files.
fn assert_nothing_installed(home: &Path) {
    assert_eq!(listing(&home.join("toolchains")), Vec::<String>::new());
    let left: Vec<String> = listing(&home.join("tmp"))
        .into_iter()
        .filter(|name| !name.ends_with(".lock"))
        .collect();
    assert_eq!(left, Vec::<String>::new());
}

#[test]
fn refuses_a_tarball_with_another_hash() {
    let temp = Temp::new("hash");
    let home = temp.0.join("rustup");
    let mut dist = dist();
    // The last tarball (cargo) is not the one the manifest describes.
    let path = format!("/dist/2026-04-16/cargo-1.95.0-{HOST}.tar.gz");
    let other = gz(&installer_tarball(
        "cargo-evil",
        "cargo",
        &[("bin/cargo", 0o755, "evil")],
        &[],
    ));
    dist.files.insert(path, other);
    let server = dist.serve("/dist/channel-rust-stable.toml");
    let err = install_with(&with_cargo(&server), "stable", HOST, &home).unwrap_err();
    assert!(err.contains("cargo") && err.contains("checksum"), "{err}");
    assert_nothing_installed(&home);
}

#[test]
fn refuses_a_manifest_with_another_hash() {
    let temp = Temp::new("manifest-hash");
    let home = temp.0.join("rustup");
    let mut dist = dist();
    let path = "/dist/channel-rust-stable.toml";
    dist.files.insert(
        format!("{path}.sha256"),
        format!("{}  x\n", "0".repeat(64)).into_bytes(),
    );
    dist.files
        .insert(path.to_string(), dist.manifest.clone().into_bytes());
    let server = serve(dist.files);
    let err = install_with(&options(&server), "stable", HOST, &home).unwrap_err();
    assert!(err.contains("does not match its checksum"), "{err}");
    assert_nothing_installed(&home);
}

#[test]
fn refuses_a_tarball_that_escapes() {
    let temp = Temp::new("evil");
    let home = temp.0.join("rustup");
    let mut dist = dist();
    // A cargo tarball with the right hash, whose manifest.in points out of
    // the toolchain.
    let top = format!("cargo-1.95.0-{HOST}");
    let mut tar = Tar::default();
    let tarball = tar
        .file(&format!("{top}/components"), 0o644, b"cargo\n")
        .file(&format!("{top}/cargo/bin/cargo"), 0o755, b"evil")
        .file(
            &format!("{top}/cargo/manifest.in"),
            0o644,
            b"file:../../../evil\n",
        )
        .finish();
    let body = gz(&tarball);
    let old = dist.manifest.clone();
    let path = format!("/dist/2026-04-16/cargo-1.95.0-{HOST}.tar.gz");
    dist.manifest = old.replace(&sha256(&dist.files[&path]), &sha256(&body));
    assert_ne!(dist.manifest, old);
    dist.files.insert(path, body);
    let server = dist.serve("/dist/channel-rust-stable.toml");
    let err = install_with(&with_cargo(&server), "stable", HOST, &home).unwrap_err();
    assert!(err.contains("unsafe path"), "{err}");
    assert_nothing_installed(&home);
    assert!(!home.join("evil").exists() && !temp.0.join("evil").exists());
}

#[test]
fn reports_what_cannot_be_installed() {
    let temp = Temp::new("errors");
    let home = temp.0.join("rustup");
    let server = dist().serve("/dist/channel-rust-stable.toml");

    let err = install_with(&options(&server), "1.2.3", HOST, &home).unwrap_err();
    assert!(err.contains("toolchain '1.2.3' does not exist"), "{err}");
    let err = install_with(
        &options(&server),
        "stable",
        "riscv64gc-unknown-linux-gnu",
        &home,
    )
    .unwrap_err();
    assert!(
        err.contains("no rustc for riscv64gc-unknown-linux-gnu"),
        "{err}"
    );
    let err = install_with(&options(&server), "../stable", HOST, &home).unwrap_err();
    assert!(err.contains("not a toolchain ship can install"), "{err}");
    assert_nothing_installed(&home);

    // Told not to install.
    let off = Options {
        auto_install: false,
        ..options(&server)
    };
    let before = server.requests.lock().unwrap().len();
    let err = install_with(&off, "stable", HOST, &home).unwrap_err();
    assert!(err.contains("auto-install = true"), "{err}");
    assert_eq!(server.requests.lock().unwrap().len(), before);

    // Plain HTTP is only for a server that is plain HTTP itself.
    assert!(rewrite_url("http://example.com/x.tar.xz", DEFAULT_DIST_SERVER).is_err());
    assert_eq!(
        rewrite_url(
            "https://static.rust-lang.org/dist/x.tar.xz",
            "https://mirror.example/rust"
        )
        .unwrap(),
        "https://mirror.example/rust/dist/x.tar.xz"
    );
}

#[test]
fn concurrent_installs_install_once() {
    let temp = Temp::new("concurrent");
    let home = temp.0.join("rustup");
    let server = dist().serve("/dist/channel-rust-stable.toml");
    let options = options(&server);
    let dirs: Vec<PathBuf> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| scope.spawn(|| install_with(&options, "stable", HOST, &home).unwrap()))
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert!(dirs.iter().all(|d| *d == dirs[0]));
    assert!(read(&dirs[0].join("bin/rustc")).contains("rustc"));
    // One of them downloaded (manifest, checksum, three tarballs); the
    // others waited and found the toolchain.
    assert_eq!(server.requests.lock().unwrap().len(), 5);
}

#[test]
fn options_from_config() {
    let cfg =
        Config::from_toml("[ship]\ntoolchain-profile = 'minimal'\nauto-install = false\n").unwrap();
    // The environment of the test run may override the file.
    if std::env::var_os("SHIP_TOOLCHAIN_PROFILE").is_none()
        && std::env::var_os("SHIP_AUTO_INSTALL").is_none()
    {
        let options = Options::from_config(&cfg).unwrap();
        assert_eq!(options.profile, Profile::Minimal);
        assert!(!options.auto_install);
        let defaults = Options::from_config(&Config::default()).unwrap();
        assert_eq!(defaults.profile, Profile::Default);
        assert!(defaults.auto_install);
        let bad = Config::from_toml("[ship]\ntoolchain-profile = 'everything'\n").unwrap();
        assert!(Options::from_config(&bad).is_err());
    }
}

/// Installs a real toolchain from Rust's distribution server and builds a
/// program with it. Needs the network and some 600 MB of disk:
///
/// ```sh
/// SHIP_TEST_RUSTUP_HOME=/some/scratch/dir cargo test real_install -- --ignored --nocapture
/// ```
#[test]
#[ignore = "downloads a real toolchain"]
fn real_install() {
    let home = PathBuf::from(
        std::env::var_os("SHIP_TEST_RUSTUP_HOME")
            .expect("set SHIP_TEST_RUSTUP_HOME to a scratch directory"),
    );
    let spec = std::env::var("SHIP_TEST_TOOLCHAIN").unwrap_or_else(|_| "1.95.0".to_string());
    let host = env!("SHIP_HOST");
    let options = Options {
        profile: Profile::Minimal,
        components: vec!["cargo".into()],
        ..Options::default()
    };
    let started = std::time::Instant::now();
    let dir = install_with(&options, &spec, host, &home).unwrap();
    eprintln!("installed {} in {:.1?}", dir.display(), started.elapsed());
    let exe = |name: &str| {
        dir.join("bin")
            .join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
    };
    let version = std::process::Command::new(exe("rustc"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(version.status.success());
    let version = String::from_utf8_lossy(&version.stdout).into_owned();
    eprintln!("{version}");
    assert!(version.starts_with("rustc "), "{version}");

    let project = home.join("hello");
    let _ = fs::remove_dir_all(&project);
    fs::create_dir_all(project.join("src")).unwrap();
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"hello\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        project.join("src/main.rs"),
        "fn main() { println!(\"hello from ship\"); }\n",
    )
    .unwrap();
    let run = std::process::Command::new(exe("cargo"))
        .args(["run", "--quiet", "--offline"])
        .current_dir(&project)
        .env("RUSTC", exe("rustc"))
        .env("CARGO_TARGET_DIR", project.join("target"))
        .env_remove("RUSTUP_TOOLCHAIN")
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout), "hello from ship\n");
}

// ─── Components ─────────────────────────────────────────────────────────

#[test]
fn chosen_components_replace_the_profile() {
    let manifest = Manifest::parse(&dist().manifest).unwrap();
    let only = |names: &[&str]| -> Result<Vec<String>, String> {
        let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        let packages = manifest.select(Profile::Default, Some(&names), HOST, &[], &[])?;
        Ok(packages.iter().map(|p| p.component_name()).collect())
    };
    // No cargo: ship does not need it.
    assert_eq!(
        only(&["rustc", "rust-std", "clippy"]).unwrap(),
        [
            format!("rustc-{HOST}"),
            format!("rust-std-{HOST}"),
            format!("clippy-preview-{HOST}")
        ]
    );
    assert!(
        only(&["rustc"])
            .unwrap_err()
            .contains("must include `rust-std`")
    );
    assert!(
        only(&["rustc", "rust-std", "miri"])
            .unwrap_err()
            .contains("miri")
    );

    let cfg = Config::from_toml("[ship]\ntoolchain-components = ['rustc', 'rust-std']\n").unwrap();
    if std::env::var_os("SHIP_TOOLCHAIN_COMPONENTS").is_none() {
        let options = Options::from_config(&cfg).unwrap();
        assert_eq!(options.only, Some(vec!["rustc".into(), "rust-std".into()]));
        let bad = Config::from_toml("[ship]\ntoolchain-components = 3\n").unwrap();
        assert!(Options::from_config(&bad).is_err());
    }
}

#[test]
fn adds_and_removes_components() {
    use super::component::{self, Managed};
    let temp = Temp::new("components");
    let home = temp.0.join("rustup");
    let server = dist().serve("/dist/channel-rust-1.95.toml");
    let options = Options {
        profile: Profile::Minimal,
        ..with_cargo(&server)
    };
    let dir = install_with(&options, "1.95", HOST, &home).unwrap();
    let name = format!("1.95-{HOST}");
    let toolchain = Managed::open(&home, &name).unwrap();
    assert_eq!(toolchain.host, HOST);
    let rustlib = dir.join("lib/rustlib");
    let before = server.requests.lock().unwrap().len();

    // What can be installed, and what is.
    let rows: Vec<(String, bool)> = toolchain
        .offered()
        .iter()
        .map(|(package, installed)| (component::shown(package), *installed))
        .collect();
    assert!(rows.contains(&(format!("rustc-{HOST}"), true)), "{rows:?}");
    assert!(
        rows.contains(&(format!("clippy-{HOST}"), false)),
        "{rows:?}"
    );
    assert!(rows.contains(&("rust-src".to_string(), false)), "{rows:?}");
    assert!(rows.contains(&("rust-std-wasm32-unknown-unknown".to_string(), false)));

    // A component, by rustup's short name; and the standard library of
    // another target, which lands in the lib/rustlib rustc brought.
    let clippy = toolchain.package("clippy", None).unwrap();
    let wasm = toolchain
        .package("rust-std", Some("wasm32-unknown-unknown"))
        .unwrap();
    assert_eq!(
        toolchain
            .package("rust-std-wasm32-unknown-unknown", None)
            .unwrap(),
        wasm
    );
    let added =
        component::add(&options, &toolchain, &[clippy.clone(), wasm.clone()], false).unwrap();
    assert_eq!(added.len(), 2);
    assert_eq!(server.requests.lock().unwrap().len(), before + 2);
    assert_eq!(read(&dir.join("bin/cargo-clippy")), "clippy");
    assert_eq!(
        read(&rustlib.join("wasm32-unknown-unknown/lib/libstd.rlib")),
        "wasm std"
    );
    assert_eq!(
        read(&rustlib.join("components")),
        format!(
            "rustc-{HOST}\nrust-std-{HOST}\ncargo-{HOST}\nclippy-preview-{HOST}\nrust-std-wasm32-unknown-unknown\n"
        )
    );
    assert_eq!(
        read(&rustlib.join(format!("manifest-clippy-preview-{HOST}"))),
        "file:bin/cargo-clippy\n"
    );
    // Merged into a directory of another component: its files are listed.
    assert_eq!(
        read(&rustlib.join("manifest-rust-std-wasm32-unknown-unknown")),
        "file:lib/rustlib/wasm32-unknown-unknown/lib/libstd.rlib\n"
    );
    let config: toml::Table = read(&rustlib.join("multirust-config.toml"))
        .parse()
        .unwrap();
    let components = config["components"].as_array().unwrap();
    assert_eq!(components.len(), 5);
    assert_eq!(components[4]["pkg"].as_str(), Some("rust-std"));
    assert_eq!(
        components[4]["target"].as_str(),
        Some("wasm32-unknown-unknown")
    );

    // There already: nothing is downloaded.
    let again = component::add(&options, &toolchain, std::slice::from_ref(&clippy), false).unwrap();
    assert!(again.is_empty());
    assert_eq!(server.requests.lock().unwrap().len(), before + 2);

    // Removing takes the component's files and nothing else.
    component::remove(true, &toolchain, &[wasm.clone(), clippy.clone()]).unwrap();
    assert!(!dir.join("bin/cargo-clippy").exists());
    assert!(!rustlib.join("wasm32-unknown-unknown").exists());
    assert!(
        !rustlib
            .join("manifest-rust-std-wasm32-unknown-unknown")
            .exists()
    );
    assert_eq!(
        read(&rustlib.join(format!("{HOST}/lib/libstd.rlib"))),
        "std"
    );
    assert_eq!(read(&rustlib.join(format!("{HOST}/bin/rust-lld"))), "lld");
    assert_eq!(
        read(&rustlib.join("components")),
        format!("rustc-{HOST}\nrust-std-{HOST}\ncargo-{HOST}\n")
    );
    let config: toml::Table = read(&rustlib.join("multirust-config.toml"))
        .parse()
        .unwrap();
    assert_eq!(config["components"].as_array().unwrap().len(), 3);

    // What is not there, and what a toolchain cannot do without.
    let err = component::remove(true, &toolchain, &[clippy]).unwrap_err();
    assert!(err.contains("does not have component 'clippy'"), "{err}");
    let rustc = toolchain.package("rustc", None).unwrap();
    let err = component::remove(true, &toolchain, &[rustc]).unwrap_err();
    assert!(err.contains("is required"), "{err}");
    let err = toolchain.package("miri", None).unwrap_err();
    assert!(err.contains("no component 'miri'"), "{err}");
    // cargo is not required: ship never runs it.
    let cargo = toolchain.package("cargo", None).unwrap();
    component::remove(true, &toolchain, &[cargo]).unwrap();
    assert!(!dir.join("bin/cargo").exists());
    assert!(dir.join("bin/rustc").exists());

    // A toolchain that was not installed from a channel is left alone.
    fs::create_dir_all(home.join("toolchains/custom/bin")).unwrap();
    let err = Managed::open(&home, "custom").unwrap_err();
    assert!(err.contains("cannot change the components"), "{err}");
    assert!(
        Managed::open(&home, "nope")
            .unwrap_err()
            .contains("not installed")
    );

    // Uninstalling removes the toolchain and its update hash.
    assert!(component::uninstall(&home, &name, true).unwrap());
    assert!(!component::uninstall(&home, &name, true).unwrap());
    assert_eq!(listing(&home.join("toolchains")), ["custom"]);
    assert_eq!(listing(&home.join("update-hashes")), Vec::<String>::new());
    assert_eq!(
        listing(&home.join("tmp")),
        [format!("ship-install-{name}.lock")]
    );
    assert!(component::uninstall(&home, "../x", true).is_err());
}

// ─── A network in trouble ───────────────────────────────────────────────

/// A server on the loopback interface whose connections `serve` handles,
/// each with the request it sent and its number, from 0.
fn serve_with(
    serve: impl Fn(usize, &str, &mut std::net::TcpStream) + Send + 'static,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    std::thread::spawn(move || {
        for (number, stream) in listener.incoming().enumerate() {
            let Ok(mut stream) = stream else { continue };
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                match stream.read(&mut byte) {
                    Ok(1) => request.push(byte[0]),
                    _ => break,
                }
            }
            let request = String::from_utf8_lossy(&request).into_owned();
            seen.lock().unwrap().push(request.clone());
            serve(number, &request, &mut stream);
        }
    });
    (url, requests)
}

fn short_patience() -> download::Patience {
    download::Patience {
        limits: vec![Duration::from_millis(300), Duration::from_millis(500)],
        pause: Duration::from_millis(10),
    }
}

#[test]
fn a_download_goes_on_from_where_it_stopped() {
    let body: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    let expected = sha256(&body);
    let whole = body.clone();
    let (url, requests) = serve_with(move |number, request, stream| {
        let range = request
            .lines()
            .find_map(|l| l.strip_prefix("Range: bytes="))
            .and_then(|r| r.trim_end_matches('-').parse::<usize>().ok());
        let _ = match (number, range) {
            // The first answer stops half way.
            (0, _) => stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n",
                        whole.len()
                    )
                    .as_bytes(),
                )
                .and_then(|()| stream.write_all(&whole[..70_000])),
            // The second says nothing at all, for longer than is waited.
            (1, _) => {
                std::thread::sleep(Duration::from_millis(600));
                Ok(())
            }
            (_, Some(from)) => stream
                .write_all(
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {from}-{}/{}\r\nConnection: close\r\n\r\n",
                        whole.len() - from,
                        whole.len() - 1,
                        whole.len()
                    )
                    .as_bytes(),
                )
                .and_then(|()| stream.write_all(&whole[from..])),
            (_, None) => stream.write_all(b"HTTP/1.1 500 Oops\r\nContent-Length: 0\r\n\r\n"),
        };
    });
    let mut data = Vec::new();
    let mut resets = 0;
    let patience = download::Patience {
        limits: vec![Duration::from_millis(300), Duration::from_secs(20)],
        pause: Duration::from_millis(10),
    };
    let hash = download::fetch_with(
        &patience,
        &format!("{url}/big"),
        &mut data,
        1 << 20,
        &mut |data: &mut Vec<u8>| {
            resets += 1;
            data.clear();
            Ok(())
        },
        &mut |_, _| {},
    )
    .unwrap();
    assert_eq!(hash, expected);
    assert_eq!(data, body);
    assert_eq!(resets, 0);
    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3, "{requests:#?}");
    assert!(!requests[0].contains("Range:"));
    for request in &requests[1..] {
        assert!(request.contains("Range: bytes=70000-\r\n"), "{request}");
        assert!(request.contains("If-Range: \"v1\"\r\n"), "{request}");
    }
}

#[test]
fn a_download_starts_again_when_the_server_does_not_do_ranges() {
    let body = b"all of it, twice".to_vec();
    let whole = body.clone();
    let (url, requests) = serve_with(move |number, _, stream| {
        let cut = if number == 0 { 5 } else { whole.len() };
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            whole.len()
        );
        let _ = stream
            .write_all(head.as_bytes())
            .and_then(|()| stream.write_all(&whole[..cut]));
    });
    let mut data = Vec::new();
    let mut resets = 0;
    let hash = download::fetch_with(
        &short_patience(),
        &format!("{url}/small"),
        &mut data,
        1 << 20,
        &mut |data: &mut Vec<u8>| {
            resets += 1;
            data.clear();
            Ok(())
        },
        &mut |_, _| {},
    )
    .unwrap();
    assert_eq!((hash, data, resets), (sha256(&body), body, 1));
    assert!(
        requests
            .lock()
            .unwrap()
            .iter()
            .all(|r| !r.contains("Range:"))
    );
}

#[test]
fn a_server_that_says_nothing_is_given_up() {
    // Accepts, reads the request, and never answers.
    let (url, requests) = serve_with(|_, _, _| std::thread::sleep(Duration::from_secs(5)));
    let started = Instant::now();
    let err = download::fetch_with(
        &short_patience(),
        &format!("{url}/x"),
        &mut Vec::new(),
        1 << 20,
        &mut |_| Ok(()),
        &mut |_, _| {},
    )
    .unwrap_err()
    .message("URL");
    // Two attempts, 300 ms then 500 ms; lenient for a loaded machine.
    assert!(err.contains("no answer for 500ms (2 tries)"), "{err}");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    drop(requests);

    // Nothing listens: refused at once (Windows takes some two seconds to
    // say so, each time).
    let free = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}/x", listener.local_addr().unwrap())
    };
    let started = Instant::now();
    let err = download::fetch_with(
        &short_patience(),
        &free,
        &mut Vec::new(),
        1 << 20,
        &mut |_| Ok(()),
        &mut |_, _| {},
    )
    .unwrap_err()
    .message(&free);
    assert!(
        err.contains("cannot download") && err.contains("(2 tries)"),
        "{err}"
    );
    let bound = if cfg!(windows) { 15 } else { 4 };
    assert!(
        started.elapsed() < Duration::from_secs(bound),
        "{:?}",
        started.elapsed()
    );

    // 404 is final, and said as such.
    let (url, requests) = serve_with(|_, _, stream| {
        let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
    });
    let result = download::fetch_with(
        &short_patience(),
        &format!("{url}/x"),
        &mut Vec::new(),
        1 << 20,
        &mut |_| Ok(()),
        &mut |_, _| {},
    );
    assert!(matches!(result, Err(download::Error::NotFound)));
    assert_eq!(requests.lock().unwrap().len(), 1);
}
