//! The commands that do not build a workspace, through the `ship` binary:
//! toolchains and their components (against a rustup home made here and a
//! distribution server on the loopback interface), and installing a
//! package's binaries.

mod common;

use common::Sandbox;
use std::process::Command;

/// `ship` with everything it may write to inside the sandbox.
fn ship(sandbox: &Sandbox, cwd: &str, args: &[&str]) -> Command {
    std::fs::create_dir_all(sandbox.path("tmp")).unwrap();
    let mut cmd = sandbox.ship(cwd, args);
    cmd.env("RUSTUP_HOME", sandbox.path("rustup"))
        .env("TMPDIR", sandbox.path("tmp"))
        .env_remove("CARGO_INSTALL_ROOT")
        .env_remove("RUSTUP_DIST_SERVER");
    cmd
}

/// A package is installed from a directory, recorded as cargo records it,
/// replaced, refused where a file is in the way, and removed.
#[test]
fn installs_and_uninstalls_a_package() {
    use common::{fails, ok};
    use std::env::consts::EXE_SUFFIX;
    use std::fs;

    let sandbox = Sandbox::new("install");
    sandbox.package("tiny", "tiny", "[features]\nloud = []\n");
    sandbox.write(
        "tiny/src/main.rs",
        "fn main() {\n    println!(\"tiny\");\n}\n",
    );
    sandbox.write("tiny/src/bin/second.rs", "fn main() {}\n");
    let root = sandbox.path("dest");
    let root_arg = root.to_str().unwrap();
    let bin = |name: &str| root.join("bin").join(format!("{name}{EXE_SUFFIX}"));
    let install = ["install", "--path", ".", "--root", root_arg];

    let said = ok(&mut ship(&sandbox, "tiny", &install));
    assert!(
        said.stderr.contains("  Installing tiny v0.1.0 (")
            && said
                .stderr
                .contains("Finished `release` profile [optimized]")
            && said
                .stderr
                .contains(&format!("  Installing {}", bin("second").display()))
            && said.stderr.contains(")` (executables `second`, `tiny`)")
            && said.stderr.contains("warning: be sure to add `"),
        "{}",
        said.stderr
    );
    let run = Command::new(bin("tiny")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "tiny");

    // The record is cargo's, in cargo's two files.
    let v1 = fs::read_to_string(root.join(".crates.toml")).unwrap();
    assert!(
        v1.starts_with("[v1]\n\"tiny 0.1.0 (path+file://")
            && v1.ends_with(&format!(
                ")\" = [\n    \"second{EXE_SUFFIX}\",\n    \"tiny{EXE_SUFFIX}\",\n]\n"
            )),
        "{v1}"
    );
    let v2 = fs::read_to_string(root.join(".crates2.json")).unwrap();
    assert!(
        v2.starts_with("{\"installs\":{\"tiny 0.1.0 (path+file://")
            && v2.contains(&format!(
                "\":{{\"version_req\":null,\"bins\":[\"second{EXE_SUFFIX}\",\"tiny{EXE_SUFFIX}\"],\
                 \"features\":[],\"all_features\":false,\"no_default_features\":false,\
                 \"profile\":\"release\",\"target\":\""
            ))
            && v2.contains("\"rustc\":\"rustc ")
            && v2.ends_with("\"}}}"),
        "{v2}"
    );
    let said = ok(&mut ship(
        &sandbox,
        "",
        &["install", "--list", "--root", root_arg],
    ));
    assert!(
        said.stdout.starts_with("tiny v0.1.0 (")
            && said.stdout.ends_with(&format!(
                "):\n    second{EXE_SUFFIX}\n    tiny{EXE_SUFFIX}\n"
            )),
        "{}",
        said.stdout
    );

    // Again: its own binaries are replaced.
    let said = ok(&mut ship(&sandbox, "tiny", &install));
    assert!(
        said.stderr
            .contains(&format!("   Replacing {}", bin("tiny").display()))
            && said.stderr.contains("    Replaced package `tiny v0.1.0 ("),
        "{}",
        said.stderr
    );

    // A file nobody recorded is in the way, unless forced.
    let other = sandbox.path("other");
    let other_arg = other.to_str().unwrap();
    sandbox.write(&format!("other/bin/tiny{EXE_SUFFIX}"), "not a program");
    let blocked = [
        "install", "--path", ".", "--root", other_arg, "--bin", "tiny",
    ];
    fails(
        &mut ship(&sandbox, "tiny", &blocked),
        101,
        "error: binary `tiny` already exists in destination\nAdd --force to overwrite",
    );
    let mut forced = blocked.to_vec();
    forced.extend(["--force", "--debug", "--features", "loud"]);
    ok(&mut ship(&sandbox, "tiny", &forced));
    let v2 = fs::read_to_string(other.join(".crates2.json")).unwrap();
    assert!(
        v2.contains("\"features\":[\"loud\"]") && v2.contains("\"profile\":\"debug\""),
        "{v2}"
    );

    // Out again: one binary, then the package of the current directory.
    fails(
        &mut ship(&sandbox, "", &["uninstall", "nope", "--root", root_arg]),
        101,
        "error: package ID specification `nope` did not match any packages",
    );
    let said = ok(&mut ship(
        &sandbox,
        "",
        &["uninstall", "tiny", "--bin", "second", "--root", root_arg],
    ));
    assert!(
        said.stderr
            .contains(&format!("    Removing {}", bin("second").display())),
        "{}",
        said.stderr
    );
    assert!(!bin("second").exists() && bin("tiny").exists());
    ok(&mut ship(
        &sandbox,
        "tiny",
        &["uninstall", "--root", root_arg],
    ));
    assert!(!bin("tiny").exists());
    assert_eq!(
        fs::read_to_string(root.join(".crates.toml")).unwrap(),
        "[v1]\n"
    );
    assert_eq!(
        fs::read_to_string(root.join(".crates2.json")).unwrap(),
        "{\"installs\":{}}"
    );
    fails(
        &mut ship(&sandbox, "tiny", &["install"]),
        101,
        "use `ship install --path .` instead",
    );
}

/// `ship new` and `ship init` make cargo's files, and tell the workspace.
#[test]
fn makes_new_packages() {
    use common::{fails, ok};
    use std::fs;

    let sandbox = Sandbox::new("new");
    sandbox.write(
        "ws/Cargo.toml",
        "[workspace]\nresolver = \"3\"\nmembers = [\"crates/*\"]\n\n[workspace.package]\nlicense = \"MIT\"\n",
    );
    let read = |path: &str| fs::read_to_string(sandbox.path(path)).unwrap();

    // A program, in a repository of its own, added to the workspace.
    let said = ok(&mut ship(&sandbox, "ws", &["new", "app", "--vcs", "git"]));
    assert!(
        said.stderr.starts_with("    Creating binary (application) `app` package\n      Adding `app` as member of workspace at `")
            && said.stderr.ends_with("note: see more `Cargo.toml` keys and their definitions at https://doc.rust-lang.org/cargo/reference/manifest.html\n"),
        "{}",
        said.stderr
    );
    assert_eq!(
        read("ws/app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\nlicense.workspace = true\n\n[dependencies]\n"
    );
    assert_eq!(
        read("ws/app/src/main.rs"),
        "fn main() {\n    println!(\"Hello, world!\");\n}\n"
    );
    assert_eq!(read("ws/app/.gitignore"), "/target\n");
    // With no git configuration, git's own branch; what `git init` leaves.
    assert_eq!(read("ws/app/.git/HEAD"), "ref: refs/heads/master\n");
    assert!(read("ws/app/.git/description").starts_with("Unnamed repository"));
    assert!(read("ws/app/.git/config").contains("logallrefupdates = true"));
    assert!(sandbox.path("ws/app/.git/info/exclude").is_file());
    assert!(sandbox.path("ws/app/.git/hooks").is_dir());
    assert!(read("ws/Cargo.toml").contains("members = [\"crates/*\", \"app\"]\n"));

    // A library the workspace has already, with no repository.
    let new_lib = [
        "new",
        "crates/util",
        "--lib",
        "--vcs",
        "none",
        "--edition",
        "2021",
    ];
    let said = ok(&mut ship(&sandbox, "ws", &new_lib));
    assert!(
        said.stderr
            .starts_with("    Creating library `util` package\nnote: "),
        "{}",
        said.stderr
    );
    assert!(read("ws/crates/util/Cargo.toml").contains("edition = \"2021\"\n"));
    assert!(
        read("ws/crates/util/src/lib.rs")
            .starts_with("pub fn add(left: u64, right: u64) -> u64 {\n")
    );
    assert!(!sandbox.path("ws/crates/util/.gitignore").exists());
    assert!(read("ws/Cargo.toml").contains("members = [\"crates/*\", \"app\"]\n"));
    fails(
        &mut ship(&sandbox, "ws", &new_lib),
        101,
        "already exists\n\nUse `ship init` to initialize the directory",
    );
    fails(
        &mut ship(&sandbox, "", &["new", "fn", "--vcs", "none"]),
        101,
        "error: invalid package name `fn`: it is a Rust keyword",
    );

    // `init` keeps the sources that are there.
    sandbox.write("old/main.rs", "fn main() {}\n");
    ok(&mut ship(&sandbox, "old", &["init", "--vcs", "none"]));
    assert_eq!(
        read("old/Cargo.toml"),
        "[package]\nname = \"old\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\n\n[[bin]]\nname = \"old\"\npath = \"main.rs\"\n"
    );
    assert!(!sandbox.path("old/src").exists());
    fails(
        &mut ship(&sandbox, "old", &["init"]),
        101,
        "error: `ship init` cannot be run on existing Cargo packages",
    );
}

/// `ship run` goes through the runner of the target: one of a file is
/// from the directory of that file's `.cargo`, wherever `ship` is started.
#[cfg(unix)]
#[test]
fn runs_through_a_runner() {
    use common::{fails, ok};
    use std::os::unix::fs::PermissionsExt;

    let sandbox = Sandbox::new("runner");
    sandbox.package("app", "app", "");
    sandbox.write(
        "app/src/main.rs",
        "fn main() {\n    println!(\"app {:?}\", std::env::args().skip(1).collect::<Vec<_>>());\n}\n",
    );
    sandbox.write("app/sub/.keep", "");
    sandbox.write(
        "app/tools/run.sh",
        "#!/bin/sh\necho \"runner $1\"\nshift\nexec \"$@\"\n",
    );
    let script = sandbox.path("app/tools/run.sh");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    sandbox.write(
        "app/.cargo/config.toml",
        "[target.'cfg(unix)']\nrunner = \"tools/run.sh file\"\n",
    );
    let said = ok(&mut ship(&sandbox, "app/sub", &["run", "--", "a", "b c"]));
    assert_eq!(said.stdout, "runner file\napp [\"a\", \"b c\"]\n");
    let running = format!("     Running `{} file ", script.display());
    assert!(said.stderr.contains(&running), "{}", said.stderr);

    // One of the command line is from the current directory, and a list.
    let config = "target.'cfg(all())'.runner=['tools/run.sh', 'cli']";
    let said = ok(&mut ship(
        &sandbox,
        "app",
        &["run", "-q", "--config", config],
    ));
    assert_eq!(said.stdout, "runner cli\napp []\n");
    fails(
        &mut ship(&sandbox, "app/sub", &["run", "--config", config]),
        101,
        "could not execute process `",
    );
}

#[cfg(unix)]
mod toolchains {
    use super::common::{Sandbox, fails, ok};
    use super::ship;
    use std::collections::HashMap;
    use std::fs;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;

    /// The triple the toolchain of the test says it runs on.
    const HOST: &str = "x86_64-unknown-linux-gnu";

    /// A rust-installer tarball (gzip) of one component with one file.
    fn tarball(top: &str, component: &str, path: &str, mode: u32, content: &str) -> Vec<u8> {
        let mut tar = Vec::new();
        let mut file = |name: String, mode: u32, data: &[u8]| {
            let mut block = [0u8; 512];
            assert!(name.len() <= 100, "{name}");
            block[..name.len()].copy_from_slice(name.as_bytes());
            block[100..108].copy_from_slice(format!("{mode:07o}\0").as_bytes());
            block[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
            block[156] = b'0';
            block[257..263].copy_from_slice(b"ustar\0");
            block[263..265].copy_from_slice(b"00");
            block[148..156].fill(b' ');
            let sum: u32 = block.iter().map(|&b| b as u32).sum();
            block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            tar.extend_from_slice(&block);
            tar.extend_from_slice(data);
            tar.resize(tar.len().next_multiple_of(512), 0);
        };
        file(
            format!("{top}/components"),
            0o644,
            format!("{component}\n").as_bytes(),
        );
        file(format!("{top}/rust-installer-version"), 0o644, b"3\n");
        file(
            format!("{top}/{component}/{path}"),
            mode,
            content.as_bytes(),
        );
        file(
            format!("{top}/{component}/manifest.in"),
            0o644,
            format!("file:{path}\n").as_bytes(),
        );
        tar.extend_from_slice(&[0u8; 1024]);
        let mut writer = compcol::io::EncoderWriter::new(Vec::new(), compcol::gzip::Encoder::new());
        writer.write_all(&tar).unwrap();
        writer.finish().unwrap()
    }

    /// Serves `files` on the loopback interface; the URL of the server.
    fn serve(files: HashMap<String, Vec<u8>>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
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
                let path = request.split(' ').nth(1).unwrap_or("");
                let _ = match files.get(path) {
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
        url
    }

    /// A toolchain `stub` installed "from a channel": a compiler that is a
    /// script, and the channel manifest it came from, which offers rustfmt
    /// and the standard library of another target. Returns the files of
    /// the distribution server.
    fn stub_toolchain(sandbox: &Sandbox) -> HashMap<String, Vec<u8>> {
        let hex = |bytes: &[u8]| -> String {
            purecrypto::hash::sha256(bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect()
        };
        let mut files = HashMap::new();
        let mut manifest = String::from(
            "manifest-version = \"2\"\ndate = \"2026-04-16\"\n\n[pkg.rust]\nversion = \"1.95.0 (59807616e 2026-04-14)\"\n",
        );
        let mut offer = |pkg: &str, target: &str, body: Vec<u8>| {
            let path = format!("/dist/2026-04-16/{pkg}-1.95.0-{target}.tar.gz");
            manifest.push_str(&format!(
                "\n[pkg.{pkg}.target.{target}]\navailable = true\nurl = \"https://static.rust-lang.org{path}\"\nhash = \"{}\"\n",
                hex(&body)
            ));
            files.insert(path, body);
        };
        offer("rustc", HOST, Vec::new());
        offer(
            "rustfmt-preview",
            HOST,
            tarball(
                &format!("rustfmt-1.95.0-{HOST}"),
                "rustfmt-preview",
                "bin/rustfmt",
                0o755,
                "#!/bin/sh\necho rustfmt 9.9.9-stub\n",
            ),
        );
        offer(
            "rust-std",
            "wasm32-unknown-unknown",
            tarball(
                "std",
                "rust-std-wasm32-unknown-unknown",
                "lib/rustlib/wasm32-unknown-unknown/lib/libstd.rlib",
                0o644,
                "std",
            ),
        );
        manifest.push_str("\n[renames.rustfmt]\nto = \"rustfmt-preview\"\n");

        let toolchain = "rustup/toolchains/stub";
        sandbox.write(&format!("{toolchain}/bin/rustc"), "#!/bin/sh\necho stub\n");
        let rustc = sandbox.path(&format!("{toolchain}/bin/rustc"));
        fs::set_permissions(rustc, fs::Permissions::from_mode(0o755)).unwrap();
        let rustlib = format!("{toolchain}/lib/rustlib");
        sandbox.write(&format!("{rustlib}/components"), &format!("rustc-{HOST}\n"));
        sandbox.write(
            &format!("{rustlib}/manifest-rustc-{HOST}"),
            "file:bin/rustc\n",
        );
        sandbox.write(
            &format!("{rustlib}/multirust-channel-manifest.toml"),
            &manifest,
        );
        sandbox.write(
            &format!("{rustlib}/multirust-config.toml"),
            &format!(
                "config_version = \"1\"\n\n[[components]]\npkg = \"rustc\"\ntarget = \"{HOST}\"\n"
            ),
        );
        files
    }

    /// `ship fmt` installs rustfmt into a toolchain that lacks it, when it
    /// may; `component`, `target` and `toolchain` list and change what a
    /// toolchain holds, and leave it as rustup records it.
    #[test]
    fn components_are_added_on_demand_and_on_request() {
        let sandbox = Sandbox::new("components");
        let server = serve(stub_toolchain(&sandbox));
        sandbox.package("p", "p", "");
        sandbox.write("p/src/lib.rs", "");
        let toolchain = sandbox.path("rustup/toolchains/stub");
        let run = |args: &[&str]| {
            let mut cmd = ship(&sandbox, "p", args);
            cmd.env_remove("SHIP_RUSTC")
                .env("RUSTUP_DIST_SERVER", &server);
            cmd
        };

        // Not allowed to install: what is missing, and how to get it.
        let said = fails(&mut run(&["+stub", "fmt", "--version"]), 101, "rustfmt");
        assert!(
            said.stderr
                .contains("its `rustfmt` component is not installed")
                && said.stderr.contains("auto-install")
                && said.stderr.contains("ship component add rustfmt"),
            "{}",
            said.stderr
        );
        let said = fails(
            &mut run(&["+stub", "check", "--target", "wasm32-unknown-unknown"]),
            101,
            "has no standard library for the target `wasm32-unknown-unknown`",
        );
        assert!(said.stderr.contains("ship target add"), "{}", said.stderr);
        assert!(!toolchain.join("bin/rustfmt").exists());

        // Allowed: installed, then run.
        let said = ok(run(&["+stub", "fmt", "--version"]).env("SHIP_AUTO_INSTALL", "true"));
        assert_eq!(said.stdout, "rustfmt 9.9.9-stub\n");
        assert!(
            said.stderr
                .contains("ship: installing rustfmt into toolchain stub"),
            "{}",
            said.stderr
        );
        let rustlib = toolchain.join("lib/rustlib");
        let read = |name: &str| fs::read_to_string(rustlib.join(name)).unwrap();
        assert_eq!(
            read("components"),
            format!("rustc-{HOST}\nrustfmt-preview-{HOST}\n")
        );
        assert_eq!(
            read(&format!("manifest-rustfmt-preview-{HOST}")),
            "file:bin/rustfmt\n"
        );
        assert!(read("multirust-config.toml").contains("pkg = \"rustfmt-preview\""));

        // The lists, as rustup prints them.
        let said = ok(&mut run(&["+stub", "component", "list"]));
        assert_eq!(
            said.stdout,
            format!(
                "rust-std-wasm32-unknown-unknown\nrustc-{HOST} (installed)\nrustfmt-{HOST} (installed)\n"
            )
        );
        let said = ok(&mut run(&["target", "list", "--toolchain", "stub"]));
        assert_eq!(said.stdout, "wasm32-unknown-unknown\n");
        let said = ok(&mut run(&["toolchain", "list"]));
        assert_eq!(said.stdout, "stub\n");
        let said = ok(&mut run(&["+stub", "toolchain", "list"]));
        assert_eq!(said.stdout, "stub (active)\n");

        // On request, whatever auto-install says.
        let said = ok(&mut run(&[
            "target",
            "add",
            "wasm32-unknown-unknown",
            "--toolchain",
            "stub",
        ]));
        assert!(
            said.stderr
                .contains("info: installing component 'rust-std' for 'wasm32-unknown-unknown'"),
            "{}",
            said.stderr
        );
        assert!(
            rustlib
                .join("wasm32-unknown-unknown/lib/libstd.rlib")
                .is_file()
        );
        let said = ok(&mut run(&["+stub", "target", "list", "--installed"]));
        assert_eq!(said.stdout, "wasm32-unknown-unknown\n");
        let said = ok(&mut run(&["+stub", "component", "add", "rustfmt"]));
        assert!(
            said.stderr.contains(&format!(
                "info: component 'rustfmt' for target '{HOST}' is up to date"
            )),
            "{}",
            said.stderr
        );
        fails(
            &mut run(&["+stub", "target", "add", "mips-unknown-none"]),
            101,
            "toolchain 'stub' does not support target 'mips-unknown-none'",
        );

        // Removing.
        let said = ok(&mut run(&["+stub", "component", "remove", "rustfmt"]));
        assert!(
            said.stderr.contains("info: removing component 'rustfmt'"),
            "{}",
            said.stderr
        );
        ok(&mut run(&[
            "+stub",
            "target",
            "remove",
            "wasm32-unknown-unknown",
        ]));
        assert!(!toolchain.join("bin/rustfmt").exists());
        assert!(!rustlib.join("wasm32-unknown-unknown").exists());
        assert_eq!(read("components"), format!("rustc-{HOST}\n"));
        fails(
            &mut run(&["+stub", "component", "remove", "rustc"]),
            101,
            "is required for toolchain 'stub' and cannot be removed",
        );

        // And the toolchain itself.
        let said = ok(&mut run(&["toolchain", "uninstall", "stub", "nope"]));
        assert!(
            said.stderr.contains("info: toolchain 'stub' uninstalled")
                && said
                    .stderr
                    .contains("info: no toolchain installed for 'nope'"),
            "{}",
            said.stderr
        );
        assert!(!toolchain.exists());
        let said = ok(&mut run(&["toolchain", "list"]));
        assert_eq!(said.stdout, "no installed toolchains\n");
    }
}
