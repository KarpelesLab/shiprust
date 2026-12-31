//! What the end-to-end tests share: a scratch directory of projects, and
//! the `ship` binary run on them, offline and away from the files of
//! whoever runs the tests.

// Each test file uses its part of this.
#![allow(dead_code)]

pub mod registry;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

/// The compiler `ship` is told to use (`SHIP_RUSTC`): the real `rustc`
/// behind the one on `PATH`, which under rustup is a proxy that `ship`
/// never runs. Asking that one for its sysroot is how to find the real one
/// whatever selected it (a default, an override, `RUSTUP_TOOLCHAIN`).
pub fn rustc() -> &'static Path {
    static RUSTC: OnceLock<PathBuf> = OnceLock::new();
    RUSTC.get_or_init(|| {
        let out = Command::new("rustc")
            .args(["--print", "sysroot"])
            .output()
            .expect("rustc on PATH");
        assert!(out.status.success(), "rustc --print sysroot failed");
        let sysroot = PathBuf::from(String::from_utf8(out.stdout).unwrap().trim());
        let rustc = sysroot
            .join("bin")
            .join(format!("rustc{}", std::env::consts::EXE_SUFFIX));
        assert!(rustc.is_file(), "no compiler at {}", rustc.display());
        rustc
    })
}

/// A scratch directory holding projects, a target root and an empty cargo
/// home (so that nobody's configuration or caches take part).
pub struct Sandbox(pub PathBuf);

impl Sandbox {
    pub fn new(tag: &str) -> Sandbox {
        let dir = std::env::temp_dir().join(format!("ship-it-{tag}-{}", std::process::id()));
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

    /// The target root: `SHIP_TARGET_ROOT`.
    pub fn root(&self) -> PathBuf {
        self.0.join("root")
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }

    pub fn write(&self, path: &str, text: &str) {
        let file = self.0.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }

    /// A package named `name` in the directory `dir`, with `extra` added
    /// to its manifest. Its sources are for the caller to write.
    pub fn package(&self, dir: &str, name: &str, extra: &str) {
        self.write(
            &format!("{dir}/Cargo.toml"),
            &format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{extra}"
            ),
        );
    }

    /// A workspace `ws` of two crates: `app`, a program with a library, a
    /// unit test and an integration test, uses `num`, a library whose
    /// build script generates the number the program prints.
    pub fn workspace(&self) {
        self.write(
            "ws/Cargo.toml",
            "[workspace]\nmembers = [\"num\", \"app\"]\nresolver = \"2\"\n",
        );
        self.package("ws/num", "num", "");
        self.write(
            "ws/num/build.rs",
            "fn main() {\n    let out = std::env::var_os(\"OUT_DIR\").unwrap();\n    \
             std::fs::write(std::path::Path::new(&out).join(\"n.rs\"), \"42\").unwrap();\n    \
             println!(\"cargo:rerun-if-changed=build.rs\");\n}\n",
        );
        // OUT_DIR can be a verbatim path on Windows, where `/` is not a
        // separator: join with the platform's own.
        let sep = if cfg!(windows) { "\\\\" } else { "/" };
        self.write(
            "ws/num/src/lib.rs",
            &format!(
                "pub fn n() -> u32 {{\n    include!(concat!(env!(\"OUT_DIR\"), \"{sep}n.rs\"))\n}}\n"
            ),
        );
        self.package(
            "ws/app",
            "app",
            "\n[dependencies]\nnum = { path = \"../num\" }\n",
        );
        self.write(
            "ws/app/src/lib.rs",
            "pub fn answer() -> u32 {\n    num::n()\n}\n\n\
             #[cfg(test)]\nmod tests {\n    #[test]\n    fn unit() {\n        \
             assert_eq!(super::answer(), 42);\n    }\n}\n",
        );
        self.write(
            "ws/app/src/main.rs",
            "fn main() {\n    let args: Vec<String> = std::env::args().skip(1).collect();\n    \
             println!(\"{} {}\", app::answer(), args.join(\",\"));\n}\n",
        );
        self.write(
            "ws/app/tests/it.rs",
            "#[test]\nfn integration() {\n    assert_eq!(app::answer(), 42);\n}\n\n\
             #[test]\nfn runs_the_binary() {\n    \
             let out = std::process::Command::new(env!(\"CARGO_BIN_EXE_app\")).arg(\"x\").output().unwrap();\n    \
             assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), \"42 x\");\n}\n",
        );
    }

    /// `ship <args>` run in `cwd` (relative to the sandbox): offline, with
    /// the compiler pinned, no cleanup, no toolchain download, and nothing
    /// in the environment choosing a target directory or flags.
    pub fn ship(&self, cwd: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ship"));
        cmd.args(args).current_dir(self.0.join(cwd));
        for var in [
            "CARGO_TARGET_DIR",
            "CARGO_BUILD_TARGET_DIR",
            "CARGO_BUILD_TARGET",
            "CARGO_BUILD_JOBS",
            "CARGO_INCREMENTAL",
            "CARGO_ENCODED_RUSTFLAGS",
            "RUSTFLAGS",
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "RUSTUP_TOOLCHAIN",
            "SHIP_TARGET_DIR",
            "SHIP_GC_MAX_AGE",
            "SHIP_GC_MAX_SIZE",
            "SHIP_GC_INTERVAL",
            "CARGO_TERM_COLOR",
            "CLICOLOR_FORCE",
            "GIT_SSH",
            "GIT_SSH_COMMAND",
        ] {
            cmd.env_remove(var);
        }
        cmd.env("CARGO_HOME", self.0.join("cargo-home"))
            .env("CARGO_NET_OFFLINE", "true")
            // Not the git configuration of whoever runs the tests.
            .env("GIT_CONFIG_GLOBAL", self.0.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("XDG_CONFIG_HOME", self.0.join("xdg"))
            .env("SHIP_TARGET_ROOT", self.root())
            .env("SHIP_RUSTC", rustc())
            .env("SHIP_GC", "false")
            .env("SHIP_AUTO_INSTALL", "false")
            .env("SHIP_NICE", "false")
            .env("SHIP_IONICE", "false");
        cmd
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// What a finished `ship` said.
pub struct Said {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Runs `cmd` to its end.
pub fn say(cmd: &mut Command) -> Said {
    let Output {
        status,
        stdout,
        stderr,
    } = cmd.output().unwrap();
    Said {
        code: status.code(),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    }
}

/// Runs `cmd`, which must succeed.
pub fn ok(cmd: &mut Command) -> Said {
    let said = say(cmd);
    assert_eq!(
        said.code,
        Some(0),
        "{cmd:?} failed:\n{}{}",
        said.stdout,
        said.stderr
    );
    said
}

/// Runs `cmd`, which must fail with status `code` and say `needle` on
/// stderr.
pub fn fails(cmd: &mut Command, code: i32, needle: &str) -> Said {
    let said = say(cmd);
    assert_eq!(
        said.code,
        Some(code),
        "{cmd:?}:\n{}{}",
        said.stdout,
        said.stderr
    );
    assert!(
        said.stderr.contains(needle),
        "{cmd:?} should say {needle:?}:\n{}",
        said.stderr
    );
    said
}

/// A path as `ship` prints it: the sandbox is a canonical path, which on
/// Windows carries the verbatim prefix (`\\?\`) that `ship`, like cargo,
/// leaves out of what it shows.
pub fn shown(path: &std::path::Path) -> String {
    let text = path.display().to_string();
    match text.strip_prefix(r"\\?\") {
        Some(rest) => rest.to_string(),
        None => text,
    }
}
