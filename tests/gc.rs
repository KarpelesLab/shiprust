//! `ship gc` and the automatic cleanup, through the `ship` binary, on target
//! directories the real cargo made: whatever is removed, the next build must
//! work.

use std::fs::{self, File, FileTimes};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

const MONTH: Duration = Duration::from_secs(30 * 86400);

/// A scratch directory with a workspace, a target root and an empty cargo
/// home (so the configuration of whoever runs the tests stays out of it).
struct Sandbox(PathBuf);

impl Sandbox {
    fn new(tag: &str) -> Sandbox {
        let dir = std::env::temp_dir().join(format!("ship-it-gc-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("cargo-home")).unwrap();
        let sandbox = Sandbox(fs::canonicalize(dir).unwrap());
        let root = sandbox.root();
        fs::create_dir(&root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        }
        sandbox
    }

    fn root(&self) -> PathBuf {
        self.0.join("root")
    }

    fn write(&self, path: &str, text: &str) {
        let file = self.0.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }

    /// A workspace of two crates: `b`, a program, uses `a`, a library whose
    /// build script generates the number the program prints.
    fn workspace(&self) {
        self.write(
            "ws/Cargo.toml",
            "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n",
        );
        self.write(
            "ws/a/Cargo.toml",
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        self.write(
            "ws/a/build.rs",
            "fn main() {\n    let out = std::env::var_os(\"OUT_DIR\").unwrap();\n    \
             std::fs::write(std::path::Path::new(&out).join(\"n.rs\"), \"42\").unwrap();\n    \
             println!(\"cargo:rerun-if-changed=build.rs\");\n}\n",
        );
        // OUT_DIR can be a verbatim path on Windows, where `/` is not a
        // separator: join with the platform's own.
        let sep = if cfg!(windows) { "\\\\" } else { "/" };
        self.write(
            "ws/a/src/lib.rs",
            &format!(
                "pub fn n() -> u32 {{\n    include!(concat!(env!(\"OUT_DIR\"), \"{sep}n.rs\"))\n}}\n"
            ),
        );
        self.write(
            "ws/b/Cargo.toml",
            "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\na = { path = \"../a\" }\n",
        );
        self.write(
            "ws/b/src/main.rs",
            "fn main() {\n    println!(\"{}\", a::n());\n}\n",
        );
    }

    /// `ship <args>` run in `cwd`, with no automatic cleanup unless asked.
    fn ship(&self, cwd: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ship"));
        cmd.args(args)
            .current_dir(self.0.join(cwd))
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_TARGET_DIR")
            .env_remove("SHIP_GC_MAX_AGE")
            .env_remove("SHIP_GC_MAX_SIZE")
            .env_remove("SHIP_GC_INTERVAL")
            .env("SHIP_GC", "false")
            .env("CARGO_HOME", self.0.join("cargo-home"))
            .env("SHIP_TARGET_ROOT", self.root());
        cmd
    }

    /// Builds the workspace into `target` with the real cargo, and runs the
    /// program.
    fn build(&self, target: &Path) -> String {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let out = Command::new(cargo)
            .args(["build", "--offline"])
            .current_dir(self.0.join("ws"))
            .env("CARGO_TARGET_DIR", target)
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "cargo build failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let exe = target
            .join("debug")
            .join(format!("b{}", std::env::consts::EXE_SUFFIX));
        let out = Command::new(exe).output().unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// A project directory under the root, for `project`, with one artifact.
    fn project_dir(&self, name: &str, project: &Path) -> PathBuf {
        let dir = self.root().join(name);
        fs::create_dir_all(dir.join("debug")).unwrap();
        fs::write(dir.join("debug/artifact"), [0u8; 4096]).unwrap();
        let mut marker = project.as_os_str().as_encoded_bytes().to_vec();
        marker.push(b'\n');
        fs::write(dir.join(".ship-project"), marker).unwrap();
        dir
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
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

/// Whether a path is the fingerprint of a unit, in either cargo layout.
fn is_fingerprint(file: &Path) -> bool {
    file.components().any(|c| {
        let name = c.as_os_str();
        name == "fingerprint" || name == ".fingerprint"
    })
}

#[test]
fn build_works_after_gc() {
    let sandbox = Sandbox::new("build");
    sandbox.workspace();
    let target = sandbox.0.join("target");
    assert_eq!(sandbox.build(&target), "42");
    let target_arg = target.to_str().unwrap();
    let before = files(&target).len();

    // Nothing is old: nothing goes.
    run(&mut sandbox.ship("ws", &["gc", "--target-dir", target_arg]));
    assert_eq!(files(&target).len(), before);

    // What cargo reads on every build (the fingerprints) is recent, what it
    // only reads when it compiles (the outputs, among them the file the
    // build script generated) is old. Removing the outputs alone would leave
    // units cargo believes are up to date without their files, so they stay.
    for file in files(&target) {
        if !is_fingerprint(&file) {
            age(&file);
        }
    }
    run(&mut sandbox.ship("ws", &["gc", "--target-dir", target_arg]));
    // `a` is compiled again, with the generated file of the build script,
    // which cargo does not run again.
    sandbox.write(
        "ws/a/src/lib.rs",
        "pub fn n() -> u32 {\n    include!(concat!(env!(\"OUT_DIR\"), \"/n.rs\")) + 1\n}\n",
    );
    assert_eq!(sandbox.build(&target), "43");

    // The other way round: only the fingerprints are old.
    for file in files(&target) {
        if is_fingerprint(&file) {
            age(&file);
        }
    }
    run(&mut sandbox.ship("ws", &["gc", "--target-dir", target_arg]));
    assert_eq!(sandbox.build(&target), "43");

    // Every other file is old.
    for file in files(&target).iter().step_by(2) {
        age(file);
    }
    run(&mut sandbox.ship("ws", &["gc", "--target-dir", target_arg]));
    assert_eq!(sandbox.build(&target), "43");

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
    assert_eq!(sandbox.build(&target), "43");
}

#[test]
fn gc_finds_the_project_of_the_current_directory() {
    let sandbox = Sandbox::new("current");
    sandbox.workspace();
    let dir = sandbox.project_dir("ws-dir", &sandbox.0.join("ws"));
    let other = sandbox.project_dir("other-dir", &sandbox.0);

    age(&dir.join("debug/artifact"));
    age(&other.join("debug/artifact"));

    // A dry run says what would go and removes nothing.
    let out = run(&mut sandbox.ship("ws/a/src", &["gc", "--dry-run"]));
    let report = String::from_utf8(out.stdout).unwrap();
    assert!(report.contains("would free"), "{report}");
    assert!(report.contains("ws-dir"), "{report}");
    assert!(dir.join("debug/artifact").exists());

    // The directory was made a moment ago: it stays, to be filled.
    run(&mut sandbox.ship("ws/a/src", &["gc", "-q"]));
    assert!(!dir.join("debug").exists());
    assert!(dir.join(".ship-project").exists());
    assert!(other.join("debug/artifact").exists());

    // With no age to respect, it goes too.
    run(&mut sandbox.ship("ws/a/src", &["gc", "--max-age", "0s"]));
    assert!(!dir.exists());
    assert!(other.join("debug/artifact").exists());
}

#[test]
fn gc_all_cleans_every_project() {
    let sandbox = Sandbox::new("all");
    sandbox.workspace();
    let live = sandbox.project_dir("live", &sandbox.0.join("ws"));
    let dead = sandbox.project_dir("dead", &sandbox.0.join("no-such-project"));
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
    let sandbox = Sandbox::new("refuse");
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
        &["gc", "--target-dir", "a", "--max-age", "0s"],
        &["gc", "--max-age", "0s"],
        &["gc", "--max-age", "never"],
        &["gc", "--frobnicate"],
    ] {
        let out = sandbox.ship("ws", args).output().unwrap();
        assert!(!out.status.success(), "{args:?} should fail");
    }
    assert!(ws.join("a/src/lib.rs").exists());
    assert!(ws.join("b/src/main.rs").exists());

    let out = run(&mut sandbox.ship("ws", &["gc", "--help"]));
    assert!(String::from_utf8(out.stdout).unwrap().contains("--max-age"));
}

#[test]
fn cleanup_starts_by_itself() {
    let sandbox = Sandbox::new("auto");
    let stamp = sandbox.root().join(".ship-gc-stamp");
    let dead = sandbox.project_dir("dead", &sandbox.0.join("no-such-project"));

    // Turned off: nothing happens.
    run(&mut sandbox.ship("", &["--version"]));
    assert!(!stamp.exists());

    // Any command starts it, without waiting for it.
    let out = run(sandbox.ship("", &["--version"]).env_remove("SHIP_GC"));
    assert!(String::from_utf8(out.stdout).unwrap().contains("cargo"));
    let started = fs::metadata(&stamp).unwrap().modified().unwrap();

    // Once per interval: the next command leaves the stamp alone.
    run(sandbox.ship("", &["--version"]).env_remove("SHIP_GC"));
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
    let sandbox = Sandbox::new("noroot");
    fs::remove_dir(sandbox.root()).unwrap();
    run(sandbox.ship("", &["--version"]).env_remove("SHIP_GC"));
    assert!(!sandbox.root().exists());
}
