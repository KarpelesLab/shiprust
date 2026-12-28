//! Where a build goes: the per-project target directory under the target
//! root, and each way of choosing another one.

mod common;

use common::{Sandbox, ok};
use std::fs;
use std::path::{Path, PathBuf};

/// A workspace `ws` with one member `ws/x`, a library.
fn project(sandbox: &Sandbox) {
    sandbox.write(
        "ws/Cargo.toml",
        "[workspace]\nmembers = [\"x\"]\nresolver = \"2\"\n",
    );
    sandbox.package("ws/x", "x", "");
    sandbox.write("ws/x/src/lib.rs", "");
}

/// The projects named by the markers of the directories under the root.
fn projects(sandbox: &Sandbox) -> Vec<PathBuf> {
    fs::read_dir(sandbox.root())
        .unwrap()
        .map(|entry| {
            let marker = entry.unwrap().path().join(".ship-project");
            let text =
                fs::read_to_string(&marker).unwrap_or_else(|e| panic!("{}: {e}", marker.display()));
            PathBuf::from(text.strip_suffix('\n').expect("marker ends with a newline"))
        })
        .collect()
}

fn same(a: &Path, b: &Path) -> bool {
    fs::canonicalize(a).unwrap() == fs::canonicalize(b).unwrap()
}

/// Whether `dir` holds a build of the library.
fn built(dir: &Path) -> bool {
    dir.join("debug").join("libx.rlib").is_file()
}

#[test]
fn builds_go_to_the_directory_of_the_workspace() {
    let sandbox = Sandbox::new("target-default");
    project(&sandbox);
    // From a member: the project is the workspace root, not the member.
    ok(&mut sandbox.ship("ws/x", &["build"]));
    let found = projects(&sandbox);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(same(&found[0], &sandbox.path("ws")), "{found:?}");
    let dir = fs::read_dir(sandbox.root())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(built(&dir), "{}", dir.display());
    assert!(dir.join("CACHEDIR.TAG").is_file());
    assert!(!sandbox.path("ws/target").exists());
    assert!(!sandbox.path("ws/x/target").exists());

    // From the root, and with `--manifest-path` from elsewhere: the same.
    ok(&mut sandbox.ship("ws", &["build"]));
    let manifest = sandbox.path("ws/x/Cargo.toml");
    ok(&mut sandbox.ship(
        "",
        &["build", "--manifest-path", manifest.to_str().unwrap()],
    ));
    assert_eq!(projects(&sandbox).len(), 1);
}

#[test]
fn explicit_choices_win() {
    let sandbox = Sandbox::new("target-explicit");
    project(&sandbox);

    // `--target-dir`, relative to the current directory.
    ok(&mut sandbox.ship("ws/x", &["build", "--target-dir", "out"]));
    assert!(built(&sandbox.path("ws/x/out")));

    // `CARGO_TARGET_DIR`.
    let dir = sandbox.path("by-env");
    ok(sandbox.ship("ws", &["build"]).env("CARGO_TARGET_DIR", &dir));
    assert!(built(&dir));

    // `build.target-dir`: in a configuration file, and as `--config`.
    sandbox.write(
        "ws/.cargo/config.toml",
        "[build]\ntarget-dir = \"by-config\"\n",
    );
    ok(&mut sandbox.ship("ws", &["build"]));
    assert!(built(&sandbox.path("ws/by-config")));
    ok(&mut sandbox.ship("ws", &["build", "--config", "build.target-dir='by-flag'"]));
    assert!(built(&sandbox.path("ws/by-flag")));
    fs::remove_dir_all(sandbox.path("ws/.cargo")).unwrap();

    // `[ship] target-dir = false`: in the source tree, as cargo.
    ok(sandbox
        .ship("ws/x", &["build"])
        .env("SHIP_TARGET_DIR", "false"));
    assert!(built(&sandbox.path("ws/target")));

    // None of these used the target root.
    assert_eq!(fs::read_dir(sandbox.root()).unwrap().count(), 0);
}
