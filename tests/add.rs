//! `ship add` and `ship remove` on scratch packages: the manifest is
//! edited in place and the lock file follows. Offline: the dependencies
//! are local packages.

mod common;

use common::{Sandbox, fails, ok};
use std::fs;

const APP: &str =
    "\n# What the program needs.\n[dependencies] # none yet\n\n[features]\nfast = []\n";

fn read(sandbox: &Sandbox, path: &str) -> String {
    fs::read_to_string(sandbox.path(path)).unwrap()
}

#[test]
fn add_and_remove_a_path_dependency() {
    let sandbox = Sandbox::new("add-path");
    sandbox.package("app", "app", APP);
    sandbox.write("app/src/main.rs", "fn main() {}\n");
    sandbox.package(
        "dep",
        "dep",
        "\n[features]\ndefault = [\"a\"]\na = []\nb = []\n",
    );
    sandbox.write("dep/src/lib.rs", "");
    let before = read(&sandbox, "app/Cargo.toml");

    // Nothing is written by a dry run.
    let said = ok(&mut sandbox.ship("app", &["add", "--path", "../dep", "-n"]));
    assert!(
        said.stderr.contains(
            "      Adding dep (local) to dependencies\n             Features:\n             + \
             a\n             - b\n"
        ),
        "{}",
        said.stderr
    );
    assert!(
        said.stderr.contains("warning: aborting add due to dry run"),
        "{}",
        said.stderr
    );
    assert_eq!(read(&sandbox, "app/Cargo.toml"), before);

    // A feature the package does not have is refused, with what it has.
    let said = fails(
        &mut sandbox.ship("app", &["add", "--path", "../dep", "-F", "nope"]),
        101,
        "unrecognized feature for crate dep: nope",
    );
    assert!(
        said.stderr.contains("disabled features:\n    b\n"),
        "{}",
        said.stderr
    );
    assert_eq!(read(&sandbox, "app/Cargo.toml"), before);

    ok(&mut sandbox.ship("app", &["add", "--path", "../dep", "-F", "b"]));
    let added = before.replace(
        "[dependencies] # none yet\n",
        "[dependencies] # none yet\ndep = { version = \"0.1.0\", path = \"../dep\", features = \
         [\"b\"] }\n",
    );
    assert_eq!(read(&sandbox, "app/Cargo.toml"), added);
    let lock = read(&sandbox, "app/Cargo.lock");
    assert!(lock.contains("name = \"dep\""), "{lock}");

    // The entry that is there keeps what it has; `--optional` brings its
    // feature; a dev-dependency on a path has no version.
    let said = ok(&mut sandbox.ship(
        "app",
        &["add", "dep", "--optional", "--no-default-features"],
    ));
    assert!(
        said.stderr
            .contains("Adding dep (local) to optional dependencies")
            && said.stderr.contains("Adding feature `dep`"),
        "{}",
        said.stderr
    );
    ok(&mut sandbox.ship("app", &["add", "dep", "--dev"]));
    assert_eq!(
        read(&sandbox, "app/Cargo.toml"),
        before
            .replace(
                "[dependencies] # none yet\n",
                "[dependencies] # none yet\ndep = { version = \"0.1.0\", path = \"../dep\", \
             features = [\"b\"], default-features = false, optional = true }\n",
            )
            .replace("fast = []\n", "fast = []\ndep = [\"dep:dep\"]\n")
            + "\n[dev-dependencies]\ndep = { path = \"../dep\" }\n"
    );

    // Removing says where else the dependency is, and takes the emptied
    // table and the feature's mention with it.
    fails(
        &mut sandbox.ship("app", &["remove", "dep", "--build"]),
        101,
        "the dependency `dep` could not be found in `build-dependencies`",
    );
    ok(&mut sandbox.ship("app", &["rm", "dep", "--dev"]));
    let said = ok(&mut sandbox.ship("app", &["remove", "dep"]));
    assert!(
        said.stderr.contains("Removing dep from dependencies"),
        "{}",
        said.stderr
    );
    assert_eq!(
        read(&sandbox, "app/Cargo.toml"),
        before
            .replace(
                "\n# What the program needs.\n[dependencies] # none yet\n",
                ""
            )
            .replace("fast = []\n", "fast = []\ndep = []\n")
    );
    let lock = read(&sandbox, "app/Cargo.lock");
    assert!(!lock.contains("name = \"dep\""), "{lock}");
}

#[test]
fn workspace_dependencies_are_inherited_and_cleaned_up() {
    let sandbox = Sandbox::new("add-ws");
    let root = "[workspace]\nmembers = [\"app\", \"dep\"]\nresolver = \"2\"\n\n\
                [workspace.dependencies]\ndep = { path = \"dep\" }\n";
    sandbox.write("ws/Cargo.toml", root);
    sandbox.package("ws/app", "app", "");
    sandbox.write("ws/app/src/lib.rs", "");
    sandbox.package("ws/dep", "dep", "");
    sandbox.write("ws/dep/src/lib.rs", "");
    let before = read(&sandbox, "ws/app/Cargo.toml");

    // From the root of a virtual workspace the package has to be named.
    fails(
        &mut sandbox.ship("ws", &["add", "dep"]),
        101,
        "`ship add` could not determine which package to modify",
    );
    let said = ok(&mut sandbox.ship("ws", &["add", "dep", "-p", "app"]));
    assert!(
        said.stderr
            .contains("Adding dep (workspace) to dependencies"),
        "{}",
        said.stderr
    );
    assert_eq!(
        read(&sandbox, "ws/app/Cargo.toml"),
        format!("{before}\n[dependencies]\ndep.workspace = true\n")
    );
    assert_eq!(read(&sandbox, "ws/Cargo.toml"), root);
    fails(
        &mut sandbox.ship("ws", &["add", "dep", "-p", "app", "--no-default-features"]),
        101,
        "cannot override workspace dependency with `--default-features`",
    );

    // What no member inherits anymore leaves the workspace's table.
    ok(&mut sandbox.ship("ws/app", &["remove", "dep"]));
    assert_eq!(read(&sandbox, "ws/app/Cargo.toml"), before);
    assert_eq!(
        read(&sandbox, "ws/Cargo.toml"),
        "[workspace]\nmembers = [\"app\", \"dep\"]\nresolver = \"2\"\n"
    );
}
