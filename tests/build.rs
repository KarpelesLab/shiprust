//! `ship build`, `check`, `run` and `test` from end to end: the `ship`
//! binary on small workspaces made here, with path dependencies only, so
//! that nothing is downloaded.

mod common;

use common::{Sandbox, fails, ok, say};

#[test]
fn builds_runs_checks_and_tests_a_workspace() {
    let sandbox = Sandbox::new("e2e");
    sandbox.workspace();

    // A first build compiles both packages, the build script included.
    let said = ok(&mut sandbox.ship("ws", &["build"]));
    assert!(
        said.stderr.contains("Compiling num v0.1.0"),
        "{}",
        said.stderr
    );
    assert!(
        said.stderr.contains("Compiling app v0.1.0"),
        "{}",
        said.stderr
    );
    assert!(
        said.stderr
            .contains("Finished `dev` profile [unoptimized + debuginfo] target(s) in"),
        "{}",
        said.stderr
    );
    assert!(sandbox.path("ws/Cargo.lock").is_file());

    // A second one has nothing to do.
    let said = ok(&mut sandbox.ship("ws", &["build"]));
    assert!(!said.stderr.contains("Compiling"), "{}", said.stderr);
    assert!(said.stderr.contains("Finished"), "{}", said.stderr);

    // The program gets its arguments and its output is its own.
    let said = ok(&mut sandbox.ship("ws/app", &["run", "--", "a", "b"]));
    assert_eq!(said.stdout.trim(), "42 a,b");
    assert!(said.stderr.contains("Running `"), "{}", said.stderr);
    let said = ok(&mut sandbox.ship("ws/app", &["run", "-q"]));
    assert_eq!(said.stdout.trim(), "42");
    assert_eq!(said.stderr, "");

    let said = ok(&mut sandbox.ship("ws", &["check", "--workspace"]));
    assert!(
        said.stderr.contains("Checking app v0.1.0"),
        "{}",
        said.stderr
    );

    // Tests: the unit tests of the library and of the binary, then the
    // integration test, which runs the binary.
    let said = ok(&mut sandbox.ship("ws", &["test", "-p", "app"]));
    assert!(
        said.stderr.contains("Finished `test` profile"),
        "{}",
        said.stderr
    );
    assert!(
        said.stderr.contains("Running unittests src"),
        "{}",
        said.stderr
    );
    assert!(said.stderr.contains("Running tests"), "{}", said.stderr);
    assert!(
        said.stdout.contains("test tests::unit ... ok"),
        "{}",
        said.stdout
    );
    assert!(
        said.stdout.contains("test runs_the_binary ... ok"),
        "{}",
        said.stdout
    );
    // A filter and arguments for the test binaries.
    let said = ok(&mut sandbox.ship(
        "ws",
        &[
            "test",
            "-p",
            "app",
            "--test",
            "it",
            "integration",
            "--",
            "--exact",
        ],
    ));
    assert!(said.stdout.contains("1 passed"), "{}", said.stdout);
    assert!(said.stdout.contains("1 filtered out"), "{}", said.stdout);
    // `--no-run` builds and names them.
    let said = ok(&mut sandbox.ship("ws", &["test", "--no-run"]));
    assert!(said.stderr.contains("Executable tests"), "{}", said.stderr);
    assert_eq!(said.stdout, "");

    // A failing test: cargo's last line and status, and nothing after the
    // first executable that fails.
    sandbox.write(
        "ws/app/src/lib.rs",
        "pub fn answer() -> u32 {\n    num::n() + 1\n}\n\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn unit() {\n        \
         assert_eq!(super::answer(), 42);\n    }\n}\n",
    );
    let said = fails(
        &mut sandbox.ship("ws", &["test"]),
        101,
        "error: test failed, to rerun pass `-p app --lib`",
    );
    assert!(!said.stderr.contains("Running tests"), "{}", said.stderr);
    let said = fails(
        &mut sandbox.ship("ws", &["test", "--no-fail-fast"]),
        101,
        "error: 2 targets failed:",
    );
    assert!(
        said.stderr.contains("`-p app --test it`"),
        "{}",
        said.stderr
    );

    // A program that does not compile: the compiler's error, status 101.
    sandbox.write("ws/app/src/main.rs", "fn main() {\n    nothing();\n}\n");
    let said = fails(&mut sandbox.ship("ws", &["build"]), 101, "E0425");
    assert!(
        said.stderr.contains("could not compile `app`"),
        "{}",
        said.stderr
    );
}

#[test]
fn refuses_what_it_cannot_do() {
    let sandbox = Sandbox::new("refuse");
    sandbox.workspace();
    let ship = |cwd: &str, args: &[&str]| sandbox.ship(cwd, args);

    // No lock file yet, and `--locked` forbids writing one.
    fails(
        &mut ship("ws", &["build", "--locked"]),
        101,
        "because --locked was passed",
    );
    assert!(!sandbox.path("ws/Cargo.lock").exists());
    fails(
        &mut ship("ws", &["build", "-p", "nope"]),
        101,
        "error: package ID specification `nope` did not match any packages",
    );
    let said = fails(
        &mut ship("ws", &["build", "--bin", "nope"]),
        101,
        "error: no bin target named `nope` in default-run packages",
    );
    assert!(said.stderr.contains("app"), "{}", said.stderr);
    fails(
        &mut ship("ws", &["build", "-p", "num", "--bin", "app"]),
        101,
        "error: no bin target named `app` in `num` package",
    );
    fails(
        &mut ship("ws/num", &["run"]),
        101,
        "error: a bin target must be available for `ship run`",
    );
    fails(
        &mut ship("ws", &["build", "--profile", "nope"]),
        101,
        "error: profile `nope` is not defined",
    );
    // A cargo command ship does not have yet, and one nobody has.
    fails(
        &mut ship("ws", &["report"]),
        101,
        "ship: `report` is not supported yet",
    );
    fails(&mut ship("ws", &["frobnicate"]), 101, "no such command");
    fails(
        &mut ship("ws", &["build", "--frobnicate"]),
        1,
        "--frobnicate",
    );
    // Nothing to build from.
    fails(&mut ship("", &["build"]), 101, "Cargo.toml");
}

#[test]
fn version_and_help() {
    let sandbox = Sandbox::new("version");
    let said = ok(&mut sandbox.ship("", &["--version"]));
    assert_eq!(said.stdout, format!("ship {}\n", env!("CARGO_PKG_VERSION")));
    let said = ok(&mut sandbox.ship("", &["-vV"]));
    assert!(said.stdout.starts_with("ship "), "{}", said.stdout);
    assert!(said.stdout.contains("\nrustc: rustc "), "{}", said.stdout);

    let said = ok(&mut sandbox.ship("", &["--help"]));
    assert!(said.stdout.contains("Usage:"), "{}", said.stdout);
    assert!(said.stdout.contains("build"), "{}", said.stdout);
    let said = ok(&mut sandbox.ship("", &["build", "--help"]));
    assert!(said.stdout.contains("--release"), "{}", said.stdout);
    let said = ok(&mut sandbox.ship("", &["--list"]));
    assert!(said.stdout.contains("test"), "{}", said.stdout);
    // Without a command: the help, as cargo.
    let said = say(&mut sandbox.ship("", &[]));
    assert!(
        said.stdout.contains("Usage:") || said.stderr.contains("Usage:"),
        "{}{}",
        said.stdout,
        said.stderr
    );
}

/// `build.build-dir`: the units are built there (outputs, fingerprints,
/// build script output), and what was asked for is in the target
/// directory, as cargo 1.101 lays them out. `ship clean` empties both.
#[test]
fn build_dir_holds_the_intermediate_files() {
    let sandbox = Sandbox::new("builddir");
    sandbox.workspace();
    let (target, build) = (sandbox.path("t"), sandbox.path("b"));
    let ship = |args: &[&str]| {
        let mut cmd = sandbox.ship("ws", args);
        cmd.env("CARGO_BUILD_BUILD_DIR", &build)
            .env("CARGO_TARGET_DIR", &target);
        cmd
    };
    let said = ok(&mut ship(&["run", "-p", "app"]));
    assert_eq!(said.stdout.trim(), "42");
    let exe = format!("app{}", std::env::consts::EXE_SUFFIX);
    assert!(target.join("debug").join(&exe).is_file());
    assert!(!target.join("debug/build").exists());
    assert!(target.join("CACHEDIR.TAG").is_file() && build.join("CACHEDIR.TAG").is_file());
    for package in ["app", "num"] {
        let units = build.join("debug/build").join(package);
        assert!(units.is_dir(), "{}", units.display());
    }
    // Nothing is built again, and the tests find the binary.
    let said = ok(&mut ship(&["test", "-p", "app"]));
    assert!(!said.stderr.contains("Compiling num"), "{}", said.stderr);

    ok(&mut ship(&["clean", "-p", "num"]));
    assert!(!build.join("debug/build/num").exists());
    assert!(build.join("debug/build/app").exists());
    ok(&mut ship(&["clean"]));
    assert!(!target.join("debug").exists() && !build.join("debug").exists());
}
