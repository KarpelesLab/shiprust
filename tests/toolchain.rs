//! Runs the `ship` binary against fake toolchains: shell scripts standing in
//! for cargo that report who they are and what they were given.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

const HOST: &str = env!("SHIP_HOST");

/// A scratch directory with a fake rustup home, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "shiprust-toolchain-it-{}-{tag}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("proj")).unwrap();
        Scratch(dir.canonicalize().unwrap())
    }

    /// A fake cargo printing `label`, `RUSTUP_TOOLCHAIN`, the first `PATH`
    /// entry and its arguments.
    fn cargo(&self, rel: &str, label: &str) {
        let file = self.0.join(rel);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let script = format!(
            "#!/bin/sh\necho \"cargo={label} toolchain=${{RUSTUP_TOOLCHAIN:-none}} path0=${{PATH%%:*}} args=$*\"\n"
        );
        fs::write(&file, script).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn toolchain(&self, name: &str) {
        self.cargo(&format!("rustup/toolchains/{name}/bin/cargo"), name);
    }

    /// Runs `ship` in `proj/` with `bin/` (then the system directories, for
    /// `sh`) on `PATH`; returns its exit status and output.
    fn ship(&self, ship: &Path, args: &[&str]) -> (bool, String) {
        let out = Command::new(ship)
            .args(args)
            .current_dir(self.0.join("proj"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.0.join("bin").display()),
            )
            .env("HOME", &self.0)
            .env("RUSTUP_HOME", self.0.join("rustup"))
            .env("CARGO_HOME", self.0.join("cargo"))
            .env_remove("RUSTUP_TOOLCHAIN")
            .env("SHIP_GC", "false")
            .env("SHIP_TARGET_DIR", "false")
            .env("SHIP_AUTO_INSTALL", "false")
            .env_remove("SHIP_CARGO")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.success(), text)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn plus_toolchain_runs_that_toolchain() {
    let s = Scratch::new("plus");
    let ship = Path::new(env!("CARGO_BIN_EXE_ship"));
    s.cargo("bin/cargo", "default");
    let stable = format!("stable-{HOST}");
    let old = format!("1.95.0-{HOST}");
    let new = format!("1.95.2-{HOST}");
    for name in [&stable, &old, &new] {
        s.toolchain(name);
    }

    let (ok, out) = s.ship(ship, &["build", "--release"]);
    assert!(ok, "{out}");
    assert!(out.contains("cargo=default toolchain=none"), "{out}");
    assert!(out.contains("build --release"), "{out}");

    let (ok, out) = s.ship(ship, &["+1.95", "check"]);
    assert!(ok, "{out}");
    assert!(
        out.contains(&format!("cargo={new} toolchain={new}")),
        "{out}"
    );
    // No rustc proxy on PATH: the toolchain's bin directory comes first.
    let bin = s.0.join(format!("rustup/toolchains/{new}/bin"));
    assert!(out.contains(&format!("path0={} ", bin.display())), "{out}");
    assert!(out.contains("check"), "{out}");
    assert!(!out.contains("+1.95"), "{out}");

    let (ok, out) = s.ship(ship, &["+stable", "check"]);
    assert!(ok, "{out}");
    assert!(
        out.contains(&format!("cargo={stable} toolchain={stable}")),
        "{out}"
    );

    let (ok, out) = s.ship(ship, &["+nightly", "check"]);
    assert!(!ok, "{out}");
    assert!(
        out.contains("toolchain 'nightly' is not installed"),
        "{out}"
    );
    assert!(out.contains(&stable), "{out}");

    // A toolchain file is honored, since the default cargo is no rustup proxy.
    fs::write(
        s.0.join("proj/rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.95.0\"\n",
    )
    .unwrap();
    let (ok, out) = s.ship(ship, &["check"]);
    assert!(ok, "{out}");
    assert!(
        out.contains(&format!("cargo={old} toolchain={old}")),
        "{out}"
    );
}

#[test]
fn ship_named_cargo_does_not_run_itself() {
    let s = Scratch::new("alias");
    s.cargo("real/cargo", "real");
    fs::create_dir_all(s.0.join("bin")).unwrap();
    symlink(env!("CARGO_BIN_EXE_ship"), s.0.join("bin/cargo")).unwrap();
    symlink(s.0.join("real/cargo"), s.0.join("bin/cargo-real")).unwrap();
    // `bin/cargo` is ship; the real cargo is later on PATH.
    let out = Command::new(s.0.join("bin/cargo"))
        .arg("check")
        .current_dir(s.0.join("proj"))
        .env(
            "PATH",
            format!("{0}/bin:{0}/real:/usr/bin:/bin", s.0.display()),
        )
        .env("HOME", &s.0)
        .env("RUSTUP_HOME", s.0.join("rustup"))
        .env("CARGO_HOME", s.0.join("cargo"))
        .env_remove("RUSTUP_TOOLCHAIN")
        .env("SHIP_GC", "false")
        .env("SHIP_TARGET_DIR", "false")
        .env("SHIP_AUTO_INSTALL", "false")
        .env_remove("SHIP_CARGO")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("cargo=real"), "{text}");
}
