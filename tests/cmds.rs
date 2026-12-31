//! `ship clean`, `update`, `bench`, `clippy` and `fmt`, the profiles of
//! the configuration and `-p` for a package that is not a member, from end
//! to end: the `ship` binary on small projects made here, with path
//! dependencies only, so that nothing is downloaded.

mod common;

use common::{Sandbox, fails, ok, rustc, say};

/// A package `app` that depends on `dep`, a package outside its workspace.
fn app_and_dep(sandbox: &Sandbox) {
    sandbox.package(
        "app",
        "app",
        "\n[dependencies]\ndep = { path = \"../dep\" }\n",
    );
    sandbox.write(
        "app/src/lib.rs",
        "pub fn two() -> u32 {\n    dep::one() + 1\n}\n",
    );
    sandbox.package("dep", "dep", "");
    sandbox.write("dep/src/lib.rs", "pub fn one() -> u32 {\n    1\n}\n");
}

#[test]
fn config_profiles_package_specs_update_and_clean() {
    let sandbox = Sandbox::new("cmds");
    app_and_dep(&sandbox);

    // `update` without a lock file makes one; a dry run does not.
    let said = ok(&mut sandbox.ship("app", &["update", "--dry-run"]));
    assert!(
        said.stderr.contains("not updating lockfile due to dry run"),
        "{}",
        said.stderr
    );
    assert!(!sandbox.path("app/Cargo.lock").exists());
    ok(&mut sandbox.ship("app", &["update"]));
    assert!(sandbox.path("app/Cargo.lock").is_file());
    fails(
        &mut sandbox.ship("app", &["update", "dpe"]),
        101,
        "package ID specification `dpe` did not match any packages",
    );

    // A profile of the configuration reaches the compiler, and the
    // environment goes over it.
    sandbox.write(
        "app/.cargo/config.toml",
        "[profile.dev]\nopt-level = 1\n\n[profile.dev.package.\"*\"]\ndebug = false\n",
    );
    let said = ok(&mut sandbox.ship("app", &["build", "-v"]));
    assert!(said.stderr.contains("-C opt-level=1"), "{}", said.stderr);
    assert!(
        !said.stderr.contains("not supported yet"),
        "{}",
        said.stderr
    );
    let said = ok(sandbox
        .ship("app", &["build", "-v"])
        .env("CARGO_PROFILE_DEV_OPT_LEVEL", "2"));
    assert!(said.stderr.contains("-C opt-level=2"), "{}", said.stderr);

    // `-p` names a dependency, in cargo's forms, and what is not there
    // is refused with the nearest name.
    let said = ok(&mut sandbox.ship("app", &["check", "-p", "dep@0.1"]));
    assert!(
        said.stderr.contains("Checking dep v0.1.0"),
        "{}",
        said.stderr
    );
    let said = fails(
        &mut sandbox.ship("app", &["build", "-p", "dpe"]),
        101,
        "package ID specification `dpe` did not match any packages",
    );
    assert!(
        said.stderr
            .contains("a package with a similar name exists: `dep`"),
        "{}",
        said.stderr
    );

    // `clean -p` removes what was built of a package: it is built again.
    let said = ok(&mut sandbox.ship("app", &["clean", "-p", "dep"]));
    assert!(said.stderr.contains("Removed "), "{}", said.stderr);
    assert!(!said.stderr.contains("Removed 0 files"), "{}", said.stderr);
    let said = ok(&mut sandbox.ship("app", &["build"]));
    assert!(
        said.stderr.contains("Compiling dep v0.1.0"),
        "{}",
        said.stderr
    );

    // A dry run removes nothing; then everything goes.
    let said = ok(&mut sandbox.ship("app", &["clean", "--dry-run"]));
    assert!(said.stderr.contains("Summary "), "{}", said.stderr);
    assert!(
        said.stderr.contains("no files deleted due to --dry-run"),
        "{}",
        said.stderr
    );
    let said = ok(&mut sandbox.ship("app", &["build"]));
    assert!(!said.stderr.contains("Compiling"), "{}", said.stderr);
    let said = ok(&mut sandbox.ship("app", &["clean"]));
    assert!(said.stderr.contains("Removed "), "{}", said.stderr);
    let left: Vec<_> = std::fs::read_dir(sandbox.root())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().is_dir())
        .collect();
    assert!(left.is_empty(), "{left:?}");
    let said = ok(&mut sandbox.ship("app", &["clean"]));
    assert!(said.stderr.contains("Removed 0 files"), "{}", said.stderr);

    // What is not a target directory is left alone.
    sandbox.write("precious/file.txt", "keep");
    let precious = sandbox.path("precious");
    let said = say(sandbox
        .ship("app", &["clean", "--target-dir"])
        .arg(&precious));
    assert_eq!(said.code, Some(101), "{}", said.stderr);
    assert!(said.stderr.contains("not cleaning"), "{}", said.stderr);
    assert!(precious.join("file.txt").is_file());
    #[cfg(unix)]
    {
        // A link in a target directory is removed, not followed.
        let target = sandbox.path("linked-target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(
            target.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(&precious, target.join("debug")).unwrap();
        ok(sandbox.ship("app", &["clean", "--target-dir"]).arg(&target));
        assert!(!target.exists());
        assert!(precious.join("file.txt").is_file());
    }
}

#[test]
fn bench_builds_and_runs_the_benchmarks() {
    let sandbox = Sandbox::new("bench");
    sandbox.package(
        "b",
        "b",
        "\n[lib]\nbench = false\n\n[[bench]]\nname = \"plain\"\nharness = false\n",
    );
    sandbox.write("b/src/lib.rs", "pub fn one() -> u32 {\n    1\n}\n");
    sandbox.write(
        "b/benches/plain.rs",
        "fn main() {\n    let args: Vec<String> = std::env::args().skip(1).collect();\n    \
         println!(\"{} {} {}\", b::one(), args.join(\",\"), cfg!(debug_assertions));\n}\n",
    );
    let said = ok(&mut sandbox.ship("b", &["bench", "name", "--", "extra"]));
    assert!(
        said.stderr.contains("Finished `bench` profile [optimized]"),
        "{}",
        said.stderr
    );
    assert!(said.stderr.contains("Running benches"), "{}", said.stderr);
    assert_eq!(said.stdout.trim(), "1 name,extra,--bench false");
    let said = ok(&mut sandbox.ship("b", &["bench", "--no-run"]));
    assert!(
        said.stderr.contains("Executable benches"),
        "{}",
        said.stderr
    );
    assert_eq!(said.stdout, "");
}

#[test]
fn clippy_and_fmt_use_the_toolchains_tools() {
    let tool = |name: &str| {
        let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
        rustc().with_file_name(file).is_file()
    };
    let sandbox = Sandbox::new("lint");
    sandbox.package("l", "l", "");
    sandbox.write(
        "l/src/lib.rs",
        "pub fn empty(v: &[u8]) -> bool {\n        v.len() == 0\n}\n",
    );

    if tool("rustfmt") {
        let said = say(&mut sandbox.ship("l", &["fmt", "--check"]));
        assert_eq!(said.code, Some(1), "{}{}", said.stdout, said.stderr);
        ok(&mut sandbox.ship("l", &["fmt"]));
        ok(&mut sandbox.ship("l", &["fmt", "--check"]));
        let text = std::fs::read_to_string(sandbox.path("l/src/lib.rs")).unwrap();
        assert!(text.contains("\n    v.len() == 0\n"), "{text}");

        // `--all`: the members and what they depend on by path, outside
        // the workspace too; `-p` knows the members alone.
        sandbox.package("l", "l", "\n[dependencies]\nout = { path = \"../out\" }\n");
        sandbox.package(
            "out",
            "out",
            "\n[dependencies]\nfar = { path = \"../far\" }\n",
        );
        sandbox.package("far", "far", "");
        sandbox.write("out/src/lib.rs", "pub fn  out( ) { }\n");
        sandbox.write("far/src/lib.rs", "pub fn  far( ) { }\n");
        ok(&mut sandbox.ship("l", &["fmt", "--check"]));
        let said = say(&mut sandbox.ship("l", &["fmt", "--all", "--", "--check", "-l"]));
        assert_eq!(said.code, Some(1), "{}{}", said.stdout, said.stderr);
        let listed: Vec<&str> = said.stdout.lines().collect();
        assert_eq!(listed.len(), 2, "{}", said.stdout);
        assert!(
            listed[0].contains("far") && listed[1].contains("out"),
            "{}",
            said.stdout
        );
        fails(
            &mut sandbox.ship("l", &["fmt", "-p", "out"]),
            101,
            "package `out` is not a member of the workspace",
        );
    } else {
        eprintln!("skipped: the toolchain has no rustfmt");
    }

    if tool("clippy-driver") {
        // What `check` built is not what clippy wants, nor the reverse.
        ok(&mut sandbox.ship("l", &["check"]));
        let said = ok(&mut sandbox.ship("l", &["clippy"]));
        assert!(
            said.stderr.contains("length comparison to zero"),
            "{}",
            said.stderr
        );
        let said = say(&mut sandbox.ship("l", &["clippy", "--", "-D", "warnings"]));
        assert_eq!(said.code, Some(101), "{}", said.stderr);
        assert!(said.stderr.contains("error: length comparison to zero"));
        let said = ok(&mut sandbox.ship("l", &["clippy", "--", "-A", "clippy::len_zero"]));
        assert!(
            !said.stderr.contains("length comparison"),
            "{}",
            said.stderr
        );
        let said = ok(&mut sandbox.ship("l", &["check"]));
        assert!(!said.stderr.contains("Checking"), "{}", said.stderr);
    } else {
        eprintln!("skipped: the toolchain has no clippy-driver");
    }
}

/// A git dependency from the network, by tag: resolved, checked out, built
/// and run, then built again from the lock file and the cache alone.
///
/// Ignored: it needs github.com. Run it with
/// `cargo test --test cmds -- --ignored git_dependency`.
#[test]
#[ignore = "needs the network"]
fn git_dependency_by_tag() {
    let sandbox = Sandbox::new("git-dep");
    sandbox.package(
        "app",
        "app",
        "\n[dependencies]\ncfg-if = { git = \"https://github.com/rust-lang/cfg-if\", tag = \"v1.0.4\" }\n",
    );
    sandbox.write(
        "app/src/main.rs",
        "cfg_if::cfg_if! {\n    if #[cfg(debug_assertions)] {\n        const KIND: &str = \"debug\";\n    } \
         else {\n        const KIND: &str = \"release\";\n    }\n}\n\nfn main() {\n    println!(\"{KIND}\");\n}\n",
    );
    let said = ok(sandbox
        .ship("app", &["run"])
        .env("CARGO_NET_OFFLINE", "false"));
    assert!(
        said.stderr
            .contains("Updating git repository `https://github.com/rust-lang/cfg-if`"),
        "{}",
        said.stderr
    );
    assert!(
        said.stderr.contains("Compiling cfg-if v1.0.4"),
        "{}",
        said.stderr
    );
    assert_eq!(said.stdout.trim(), "debug");
    let lock = std::fs::read_to_string(sandbox.path("app/Cargo.lock")).unwrap();
    assert!(
        lock.contains(
            "source = \"git+https://github.com/rust-lang/cfg-if?tag=v1.0.4#3510ca6abea34cbbc702509a4e50ea9709925eda\""
        ),
        "{lock}"
    );

    // Again from nothing built, without the network.
    ok(&mut sandbox.ship("app", &["clean"]));
    let said = ok(&mut sandbox.ship("app", &["run", "--offline", "--locked"]));
    assert!(!said.stderr.contains("Updating"), "{}", said.stderr);
    assert!(
        said.stderr.contains("Compiling cfg-if v1.0.4"),
        "{}",
        said.stderr
    );
    assert_eq!(said.stdout.trim(), "debug");
}

/// What a manifest holds that means nothing is said by the commands that
/// build, manifest by manifest and in cargo's words; what is wrong with
/// the workspace as a whole by the others too. What a crate of a registry
/// says is not repeated when it is installed.
#[test]
fn manifest_warnings() {
    let sandbox = Sandbox::new("manifest-warnings");
    sandbox.write(
        "ws/Cargo.toml",
        "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\nzoo = 1\n",
    );
    sandbox.package("ws/a", "a", "[lib]\ncrate_type = [\"lib\"]\n");
    sandbox.package("ws/b", "b", "foo = 1\n[profile.dev]\nopt-level = 1\n");
    sandbox.write("ws/a/src/lib.rs", "");
    sandbox.write("ws/b/src/lib.rs", "");
    let slashes = |text: &str| text.replace('\\', "/");
    let path = |rel: &str| slashes(&sandbox.path(rel).display().to_string());
    let notice = format!(
        "warning: profiles for the non root package will be ignored, specify profiles at the \
         workspace root:\npackage:   {}\nworkspace: {}\n",
        path("ws/b/Cargo.toml"),
        path("ws/Cargo.toml")
    );
    let manifests = "warning: Cargo.toml: unused manifest key: workspace.zoo\n\
        warning: workspace (manifest) generated 1 warning\n\
        warning: a/Cargo.toml: `crate_type` is deprecated in favor of `crate-type` and will not \
        work in the 2024 edition\n(in the `a` library target)\n\
        warning: `a` (manifest) generated 1 warning\n\
        warning: b/Cargo.toml: unused manifest key: package.foo\n\
        warning: `b` (manifest) generated 1 warning\n";
    // The paths are relative to the workspace, wherever it is run from.
    let said = ok(&mut sandbox.ship("ws/a/src", &["check"]));
    let said = slashes(&said.stderr);
    assert!(said.starts_with(&format!("{notice}{manifests}")), "{said}");
    let said = ok(&mut sandbox.ship("ws", &["tree"]));
    assert_eq!(slashes(&said.stderr), notice);
    let said = ok(&mut sandbox.ship("ws", &["check", "-q"]));
    assert_eq!(said.stderr, "");

    let registry = common::registry::Loopback::start();
    sandbox.package("tool", "tool", "foo = 1\n");
    sandbox.write("tool/src/main.rs", "fn main() {}\n");
    registry.publish(&sandbox, "tool", "tool", "0.1.0", "");
    sandbox.write(
        "cargo-home/config.toml",
        &format!(
            "[source.crates-io]\nreplace-with = \"loop\"\n[source.loop]\nregistry = \"{}\"\n",
            registry.index()
        ),
    );
    let root = path("installed");
    let install = |extra: &[&str]| {
        let mut args = vec!["install", "--root", &root, "--force"];
        args.extend(extra);
        ok(sandbox.ship("", &args).env("CARGO_NET_OFFLINE", "false")).stderr
    };
    let said = install(&["tool"]);
    assert!(!said.contains("(manifest)"), "{said}");
    let said = install(&["--path", "tool"]);
    assert!(
        said.contains(
            "warning: Cargo.toml: unused manifest key: package.foo\n\
             warning: `tool` (manifest) generated 1 warning\n"
        ),
        "{said}"
    );
}
