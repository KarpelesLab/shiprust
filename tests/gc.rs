//! `ship gc` and the automatic cleanup, through the `ship` binary, on target
//! directories `ship` built into: whatever is removed, the next build must
//! work.

mod common;

use common::Sandbox;
use std::fs::{self, File, FileTimes};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

const MONTH: Duration = Duration::from_secs(30 * 86400);

/// Builds the workspace of `sandbox` into `target` and runs the program.
fn build(sandbox: &Sandbox, target: &Path) -> String {
    let dir = target.to_str().unwrap();
    let out = run(&mut sandbox.ship("ws", &["run", "-q", "-p", "app", "--target-dir", dir]));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A project directory under the root, for `project`, with one artifact.
fn project_dir(sandbox: &Sandbox, name: &str, project: &Path) -> PathBuf {
    let dir = sandbox.root().join(name);
    fs::create_dir_all(dir.join("debug")).unwrap();
    fs::write(dir.join("debug/artifact"), [0u8; 4096]).unwrap();
    let mut marker = project.as_os_str().as_encoded_bytes().to_vec();
    marker.push(b'\n');
    fs::write(dir.join(".ship-project"), marker).unwrap();
    dir
}

fn run(cmd: &mut Command) -> Output {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{cmd:?} failed:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// Every file under `dir` (not following links).
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                dirs.push(entry.path());
            } else if kind.is_file() {
                found.push(entry.path());
            }
        }
    }
    found
}

/// Makes `file` look last used a month ago.
fn age(file: &Path) {
    let time = SystemTime::now() - MONTH;
    let times = FileTimes::new().set_accessed(time).set_modified(time);
    if let Ok(f) = File::options().write(true).open(file) {
        f.set_times(times).unwrap();
    }
}

/// Whether a path is the fingerprint of a unit, in either layout.
fn is_fingerprint(file: &Path) -> bool {
    file.components().any(|c| {
        let name = c.as_os_str();
        name == "fingerprint" || name == ".fingerprint"
    })
}

#[test]
fn build_works_after_gc() {
    let sandbox = Sandbox::new("gc-build");
    sandbox.workspace();
    let target = sandbox.0.join("target");
    assert_eq!(build(&sandbox, &target), "42");
    let target_arg = target.to_str().unwrap();
    let before = files(&target).len();

    // Nothing is old: nothing goes.
    run(&mut sandbox.ship("ws", &["gc", "--target-dir", target_arg]));
    assert_eq!(files(&target).len(), before);

    // What is read on every build (the fingerprints) is recent, what is
    // only read when compiling (the outputs, among them the file the build
    // script generated) is old. Removing the outputs alone would leave
    // units taken for up to date without their files, so they stay.
    for file in files(&target) {
        if !is_fingerprint(&file) {
            age(&file);
        }
    }
    run(&mut sandbox.ship("ws", &["gc", "--target-dir", target_arg]));
    // `num` is compiled again, with the generated file of the build
    // script, which is not run again.
    let sep = if cfg!(windows) { "\\\\" } else { "/" };
    sandbox.write(
        "ws/num/src/lib.rs",
        &format!(
            "pub fn n() -> u32 {{\n    include!(concat!(env!(\"OUT_DIR\"), \"{sep}n.rs\")) + 1\n}}\n"
        ),
    );
    assert_eq!(build(&sandbox, &target), "43");

    // The other way round: only the fingerprints are old.
    for file in files(&target) {
        if is_fingerprint(&file) {
            age(&file);
        }
    }
    run(&mut sandbox.ship("ws", &["gc", "--target-dir", target_arg]));
    assert_eq!(build(&sandbox, &target), "43");

    // Every other file is old.
    for file in files(&target).iter().step_by(2) {
        age(file);
    }
    run(&mut sandbox.ship("ws", &["gc", "--target-dir", target_arg]));
    assert_eq!(build(&sandbox, &target), "43");

    // Everything is old: all of it goes but the lock files and markers, and
    // the directories holding them.
    for file in files(&target) {
        age(&file);
    }
    let out = run(&mut sandbox.ship("ws", &["gc", "--target-dir", target_arg]));
    let report = String::from_utf8(out.stdout).unwrap();
    assert!(report.contains("freed"), "{report}");
    for file in files(&target) {
        let name = file.file_name().unwrap().to_str().unwrap();
        assert!(
            name.starts_with('.') || name == "CACHEDIR.TAG",
            "{} should be gone",
            file.display()
        );
    }
    assert_eq!(build(&sandbox, &target), "43");
}

#[test]
fn gc_finds_the_project_of_the_current_directory() {
    let sandbox = Sandbox::new("gc-current");
    sandbox.workspace();
    let dir = project_dir(&sandbox, "ws-dir", &sandbox.0.join("ws"));
    let other = project_dir(&sandbox, "other-dir", &sandbox.0);

    age(&dir.join("debug/artifact"));
    age(&other.join("debug/artifact"));

    // A dry run says what would go and removes nothing.
    let out = run(&mut sandbox.ship("ws/num/src", &["gc", "--dry-run"]));
    let report = String::from_utf8(out.stdout).unwrap();
    assert!(report.contains("would free"), "{report}");
    assert!(report.contains("ws-dir"), "{report}");
    assert!(dir.join("debug/artifact").exists());

    // The directory was made a moment ago: it stays, to be filled.
    run(&mut sandbox.ship("ws/num/src", &["gc", "-q"]));
    assert!(!dir.join("debug").exists());
    assert!(dir.join(".ship-project").exists());
    assert!(other.join("debug/artifact").exists());

    // With no age to respect, it goes too.
    run(&mut sandbox.ship("ws/num/src", &["gc", "--max-age", "0s"]));
    assert!(!dir.exists());
    assert!(other.join("debug/artifact").exists());
}

#[test]
fn gc_all_cleans_every_project() {
    let sandbox = Sandbox::new("gc-all");
    sandbox.workspace();
    let live = project_dir(&sandbox, "live", &sandbox.0.join("ws"));
    let dead = project_dir(&sandbox, "dead", &sandbox.0.join("no-such-project"));
    // Not project directories: left alone.
    fs::create_dir_all(sandbox.root().join("stray/debug")).unwrap();
    fs::write(sandbox.root().join("stray/debug/artifact"), "").unwrap();
    fs::write(sandbox.root().join("file"), "").unwrap();
    age(&live.join("debug/artifact"));

    let out = run(&mut sandbox.ship("", &["gc", "--all"]));
    let report = String::from_utf8(out.stdout).unwrap();
    assert!(report.contains("no longer exists"), "{report}");
    assert!(report.contains("2 projects"), "{report}");
    assert!(!dead.exists());
    assert!(live.join(".ship-project").exists());
    assert!(!live.join("debug").exists());
    assert!(sandbox.root().join("stray/debug/artifact").exists());
    assert!(sandbox.root().join("file").exists());
}

#[test]
fn gc_refuses_what_is_not_a_target_directory() {
    let sandbox = Sandbox::new("gc-refuse");
    sandbox.workspace();
    let ws = sandbox.0.join("ws");
    for args in [
        &[
            "gc",
            "--target-dir",
            ws.to_str().unwrap(),
            "--max-age",
            "0s",
        ][..],
        &["gc", "--target-dir", "num", "--max-age", "0s"],
        &["gc", "--max-age", "0s"],
        &["gc", "--max-age", "never"],
        &["gc", "--frobnicate"],
    ] {
        let out = sandbox.ship("ws", args).output().unwrap();
        assert!(!out.status.success(), "{args:?} should fail");
    }
    assert!(ws.join("num/src/lib.rs").exists());
    assert!(ws.join("app/src/main.rs").exists());

    let out = run(&mut sandbox.ship("ws", &["gc", "--help"]));
    assert!(String::from_utf8(out.stdout).unwrap().contains("--max-age"));
}

#[test]
fn cleanup_starts_by_itself() {
    let sandbox = Sandbox::new("gc-auto");
    sandbox.package("p", "p", "");
    sandbox.write("p/src/lib.rs", "");
    let stamp = sandbox.root().join(".ship-gc-stamp");
    let dead = project_dir(&sandbox, "dead", &sandbox.0.join("no-such-project"));

    // Turned off: nothing happens.
    run(&mut sandbox.ship("p", &["build"]));
    assert!(!stamp.exists());
    // A command that does not build starts nothing either.
    run(sandbox.ship("p", &["--version"]).env_remove("SHIP_GC"));
    assert!(!stamp.exists());

    // A build starts it, without waiting for it.
    run(sandbox.ship("p", &["build"]).env_remove("SHIP_GC"));
    let started = fs::metadata(&stamp).unwrap().modified().unwrap();

    // Once per interval: the next build leaves the stamp alone.
    run(sandbox.ship("p", &["build"]).env_remove("SHIP_GC"));
    assert_eq!(fs::metadata(&stamp).unwrap().modified().unwrap(), started);

    // The helper outlives the command that started it, and does the work.
    #[cfg(unix)]
    {
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        while dead.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the background cleanup did not run"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(stamp.exists());
    }
    #[cfg(not(unix))]
    let _ = dead;
}

#[test]
fn no_cleanup_without_a_root() {
    let sandbox = Sandbox::new("gc-noroot");
    sandbox.package("p", "p", "");
    sandbox.write("p/src/lib.rs", "");
    fs::remove_dir(sandbox.root()).unwrap();
    // Built in the source tree: the root is not made for the cleanup.
    run(sandbox
        .ship("p", &["build"])
        .env_remove("SHIP_GC")
        .env("SHIP_TARGET_DIR", "false"));
    assert!(!sandbox.root().exists());
}

/// Makes `file` look last used `days` ago.
fn age_by(file: &Path, days: u64) {
    let time = SystemTime::now() - Duration::from_secs(days * 86400);
    let times = FileTimes::new().set_accessed(time).set_modified(time);
    if let Ok(f) = File::options().write(true).open(file) {
        f.set_times(times).unwrap();
    }
}

/// `ship gc --cache` on a real cache, filled by a build that downloads a
/// crate from a registry (of this test, on the loopback interface):
/// unpacked sources go first and are unpacked again, without the network,
/// from the crate file that was kept; once that is gone too an offline
/// build says what it lacks.
#[test]
fn cache_gc_then_offline_builds() {
    let sandbox = Sandbox::new("gc-cache");
    let registry = common::registry::Loopback::start();
    sandbox.package("dep", "dep", "description = \"a\"\nlicense = \"MIT\"\n");
    sandbox.write("dep/src/lib.rs", "pub fn one() -> u32 { 1 }\n");
    registry.publish(&sandbox, "dep", "dep", "0.1.0", "");
    sandbox.package(
        "app",
        "app",
        "\n[dependencies]\ndep = { version = \"0.1\", registry = \"loop\" }\n",
    );
    sandbox.write("app/src/lib.rs", "pub fn two() -> u32 { dep::one() + 1 }\n");
    sandbox.write(
        "app/.cargo/config.toml",
        &format!("[registries.loop]\nindex = \"{}\"\n", registry.index()),
    );
    let ship = |args: &[&str], offline: bool| {
        let mut cmd = sandbox.ship("app", args);
        cmd.env("CARGO_NET_OFFLINE", if offline { "true" } else { "false" });
        cmd
    };
    let said = common::ok(&mut ship(&["build"], false));
    // Cargo's lines for a registry that is not crates.io, the one of the
    // compiler included.
    for line in [
        "    Updating `loop` index\n",
        "  Downloaded dep v0.1.0 (registry `loop`)\n",
        "   Compiling dep v0.1.0 (registry `loop`)\n",
    ] {
        assert!(said.stderr.contains(line), "{line:?}\n{}", said.stderr);
    }

    let cache = sandbox.path("cargo-home/ship");
    let named = |name: &str| -> Vec<PathBuf> {
        let all = files(&cache);
        let has = |file: &&PathBuf| file.components().any(|part| part.as_os_str() == name);
        all.iter().filter(has).cloned().collect()
    };
    assert!(!named("dep-0.1.0").is_empty());
    assert_eq!(named("dep-0.1.0.crate").len(), 1);

    // Nothing is old: nothing goes.
    run(&mut ship(&["gc", "--cache"], true));
    assert!(!named("dep-0.1.0").is_empty());

    // The sources were not used for forty days, the downloads were.
    for file in named("dep-0.1.0") {
        age_by(&file, 40);
    }
    let out = run(&mut ship(&["gc", "--cache"], true));
    let report = String::from_utf8(out.stdout).unwrap();
    assert!(report.contains("freed"), "{report}");
    assert!(named("dep-0.1.0").is_empty(), "{:?}", named("dep-0.1.0"));
    assert_eq!(named("dep-0.1.0.crate").len(), 1);
    // They are unpacked again from the crate file: no network, and
    // nothing is said to be downloaded.
    sandbox.write("app/src/lib.rs", "pub fn two() -> u32 { dep::one() * 2 }\n");
    let before = registry.requests().len();
    let said = common::ok(&mut ship(&["build", "--offline"], true));
    assert!(!said.stderr.contains("Download"), "{}", said.stderr);
    assert!(named("dep-0.1.0").iter().any(|f| f.ends_with("src/lib.rs")));
    assert_eq!(registry.requests().len(), before);

    // Nothing was used for a hundred days: the downloads go too, and an
    // offline build says what the cache lacks.
    for file in files(&cache) {
        age_by(&file, 100);
    }
    run(&mut ship(&["gc", "--cache"], true));
    assert!(named("dep-0.1.0").is_empty() && named("dep-0.1.0.crate").is_empty());
    sandbox.write("app/src/lib.rs", "pub fn two() -> u32 { dep::one() + 1 }\n");
    let said = common::fails(
        &mut ship(&["build", "--offline"], true),
        101,
        "its cache does not hold everything this needs",
    );
    assert!(said.stderr.contains("crate `dep`"), "{}", said.stderr);
    // With the network back, so is the crate.
    common::ok(&mut ship(&["build"], false));
    assert_eq!(named("dep-0.1.0.crate").len(), 1);
}
