//! The per-project target directory, through the `ship` binary and the real
//! cargo: the project `ship` picks must be the workspace root cargo finds.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A scratch directory holding projects, a target root and an empty cargo
/// home (so the configuration of whoever runs the tests stays out of it).
struct Sandbox(PathBuf);

impl Sandbox {
    fn new(tag: &str) -> Sandbox {
        let dir = std::env::temp_dir().join(format!("ship-it-target-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("cargo-home")).unwrap();
        Sandbox(dir)
    }

    fn write(&self, path: &str, text: &str) {
        let file = self.0.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }

    /// A package with a library, at `dir`.
    fn package(&self, dir: &str, extra: &str) {
        self.write(
            &format!("{dir}/Cargo.toml"),
            &format!("[package]\nname = \"x\"\nversion = \"0.0.0\"\nedition = \"2021\"\n{extra}"),
        );
        self.write(&format!("{dir}/src/lib.rs"), "");
    }

    fn root(&self) -> PathBuf {
        self.0.join("root")
    }

    /// `ship <args>` run in `cwd`, with nothing in the environment choosing a
    /// target directory.
    fn ship(&self, cwd: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ship"));
        cmd.args(args)
            .current_dir(self.0.join(cwd))
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_TARGET_DIR")
            .env_remove("SHIP_TARGET_DIR")
            .env("CARGO_HOME", self.0.join("cargo-home"))
            .env("SHIP_GC", "false")
            .env("SHIP_TARGET_ROOT", self.root());
        cmd
    }

    /// The projects named by the markers of the target directories created
    /// under the root.
    fn projects(&self) -> Vec<PathBuf> {
        let Ok(entries) = fs::read_dir(self.root()) else {
            return Vec::new();
        };
        entries
            .map(|entry| {
                let marker = entry.unwrap().path().join(".ship-project");
                let text = fs::read_to_string(&marker)
                    .unwrap_or_else(|e| panic!("{}: {e}", marker.display()));
                PathBuf::from(text.strip_suffix('\n').expect("marker ends with a newline"))
            })
            .collect()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn stdout(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn same(a: &Path, b: &Path) -> bool {
    a.canonicalize().unwrap() == b.canonicalize().unwrap()
}

/// Runs `ship locate-project --workspace` in `cwd` and checks that the one
/// target directory created is for the workspace root cargo answered, which
/// must be `expected` (relative to the sandbox).
fn check(sandbox: &Sandbox, cwd: &str, extra: &[&str], expected: &str) {
    let _ = fs::remove_dir_all(sandbox.root());
    let mut args = vec!["locate-project", "--workspace", "--message-format", "plain"];
    args.extend(extra);
    let manifest = stdout(sandbox.ship(cwd, &args).output().unwrap());
    let cargo_root = Path::new(manifest.trim()).parent().unwrap().to_path_buf();
    assert!(
        same(&cargo_root, &sandbox.0.join(expected)),
        "cargo found {} from {cwd}",
        cargo_root.display()
    );
    let projects = sandbox.projects();
    assert_eq!(projects.len(), 1, "{projects:?} from {cwd}");
    assert!(
        same(&projects[0], &cargo_root),
        "ship chose {}, cargo {} from {cwd}",
        projects[0].display(),
        cargo_root.display()
    );
}

#[test]
fn project_is_the_workspace_root_cargo_finds() {
    let sb = Sandbox::new("roots");
    sb.package("single", "");
    sb.write(
        "ws/Cargo.toml",
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\", \"../side\"]\nexclude = [\"out\"]\n",
    );
    sb.package("ws/crates/a", "");
    sb.package("ws/out/b", "");
    sb.package("ws/nested", "[workspace]\n");
    sb.package("side", "workspace = \"../ws\"\n");

    check(&sb, "single", &[], "single");
    check(&sb, "single/src", &[], "single");
    check(&sb, "ws", &[], "ws");
    check(&sb, "ws/crates/a", &[], "ws");
    check(&sb, "ws/crates/a/src", &[], "ws");
    check(&sb, "ws/out/b", &[], "ws/out/b");
    check(&sb, "ws/nested/src", &[], "ws/nested");
    check(&sb, "side", &[], "ws");
    check(
        &sb,
        "single",
        &["--manifest-path", "../ws/crates/a/Cargo.toml"],
        "ws",
    );
    check(&sb, "", &["--manifest-path=side/Cargo.toml"], "ws");
}

#[test]
fn cargo_uses_the_directory() {
    let sb = Sandbox::new("metadata");
    sb.package("app", "");
    let args = [
        "metadata",
        "--format-version",
        "1",
        "--no-deps",
        "--offline",
    ];
    let json = stdout(sb.ship("app/src", &args).output().unwrap());
    let dirs: Vec<_> = fs::read_dir(sb.root())
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(dirs.len(), 1);
    let name = dirs[0].file_name().unwrap().to_str().unwrap();
    assert!(name.ends_with("-app"), "{name}");
    assert!(!name.contains(['/', '\\', ':']), "{name}");
    // The path as JSON: backslashes are escaped.
    let quoted = dirs[0].to_str().unwrap().replace('\\', "\\\\");
    assert!(
        json.contains(&format!("\"target_directory\":\"{quoted}\"")),
        "{quoted} not in {json}"
    );
}

#[test]
fn explicit_choices_are_left_alone() {
    let sb = Sandbox::new("explicit");
    sb.package("app", "");
    sb.package("configured", "");
    sb.write(
        "configured/.cargo/config.toml",
        "[build]\ntarget-dir = \"elsewhere\"\n",
    );
    let locate = ["locate-project", "--message-format", "plain"];
    let metadata = [
        "metadata",
        "--format-version",
        "1",
        "--no-deps",
        "--offline",
    ];

    stdout(
        sb.ship("app", &locate)
            .env("CARGO_TARGET_DIR", sb.0.join("mine"))
            .output()
            .unwrap(),
    );
    stdout(
        sb.ship("app", &locate)
            .env("CARGO_BUILD_TARGET_DIR", sb.0.join("mine"))
            .output()
            .unwrap(),
    );
    stdout(
        sb.ship("app", &locate)
            .env("SHIP_TARGET_DIR", "false")
            .output()
            .unwrap(),
    );
    stdout(sb.ship("configured", &locate).output().unwrap());
    let mut with_arg = metadata.to_vec();
    with_arg.extend(["--config", "build.target-dir='mine'"]);
    stdout(sb.ship("app", &with_arg).output().unwrap());
    // Outside of any project: cargo fails, and nothing is set up.
    assert!(!sb.ship("", &locate).output().unwrap().status.success());
    // `ship new` inside a project does not concern that project.
    stdout(
        sb.ship("app", &["new", "--vcs", "none", "sub"])
            .output()
            .unwrap(),
    );

    assert_eq!(sb.projects(), Vec::<PathBuf>::new());
    assert!(!sb.root().exists());
}
