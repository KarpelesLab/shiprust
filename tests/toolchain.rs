//! Toolchain selection through the `ship` binary: `+toolchain`, a
//! toolchain file and `[ship] rustc`, against a rustup home made here whose
//! toolchains run the real compiler.

#![cfg(unix)]

mod common;

use common::{Sandbox, fails, ok, rustc};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

/// A toolchain `name` in the sandbox's rustup home: its `rustc` hands over
/// to the real one.
fn toolchain(sandbox: &Sandbox, name: &str) {
    let rel = format!("rustup/toolchains/{name}/bin/rustc");
    sandbox.write(
        &rel,
        &format!("#!/bin/sh\nexec '{}' \"$@\"\n", rustc().display()),
    );
    fs::set_permissions(sandbox.path(&rel), fs::Permissions::from_mode(0o755)).unwrap();
}

/// `ship` with the sandbox's rustup home and nothing else choosing a
/// compiler.
fn ship(sandbox: &Sandbox, cwd: &str, args: &[&str]) -> Command {
    let mut cmd = sandbox.ship(cwd, args);
    cmd.env_remove("SHIP_RUSTC")
        .env("RUSTUP_HOME", sandbox.path("rustup"));
    cmd
}

#[test]
fn selects_the_toolchain_asked_for() {
    let sandbox = Sandbox::new("toolchain");
    toolchain(&sandbox, "mine");
    toolchain(&sandbox, "other");
    sandbox.package("p", "p", "");
    sandbox.write(
        "p/src/main.rs",
        "fn main() {\n    println!(\"built\");\n}\n",
    );

    // `+name`, and it builds with it.
    let said = ok(&mut ship(&sandbox, "p", &["+mine", "-vV"]));
    assert!(
        said.stdout.contains("toolchain: mine (+mine)"),
        "{}",
        said.stdout
    );
    let said = ok(&mut ship(&sandbox, "p", &["+mine", "run", "-v"]));
    assert_eq!(said.stdout.trim(), "built");
    let compiler = sandbox.path("rustup/toolchains/mine/bin/rustc");
    assert!(
        said.stderr.contains(compiler.to_str().unwrap()),
        "{}",
        said.stderr
    );

    // A toolchain file, found from a directory below it.
    sandbox.write(
        "p/rust-toolchain.toml",
        "[toolchain]\nchannel = \"other\"\n",
    );
    let said = ok(&mut ship(&sandbox, "p/src", &["-vV"]));
    assert!(
        said.stdout.contains("toolchain: other (from "),
        "{}",
        said.stdout
    );
    // `+name` wins over it, and `RUSTUP_TOOLCHAIN` too.
    let said = ok(&mut ship(&sandbox, "p", &["+mine", "-vV"]));
    assert!(said.stdout.contains("toolchain: mine"), "{}", said.stdout);
    let said = ok(ship(&sandbox, "p", &["-vV"]).env("RUSTUP_TOOLCHAIN", "mine"));
    assert!(
        said.stdout.contains("toolchain: mine (RUSTUP_TOOLCHAIN)"),
        "{}",
        said.stdout
    );
    // `[ship] rustc` wins over the file.
    let said = ok(ship(&sandbox, "p", &["-vV"]).env("SHIP_RUSTC", rustc()));
    assert!(said.stdout.contains("([ship] rustc)"), "{}", said.stdout);

    // A toolchain that is not there is not replaced by another one, and
    // (with the download turned off) the build fails saying what there is.
    let said = fails(
        &mut ship(&sandbox, "p", &["+missing", "build"]),
        101,
        "toolchain 'missing'",
    );
    assert!(said.stderr.contains("mine, other"), "{}", said.stderr);
}
