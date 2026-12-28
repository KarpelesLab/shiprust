//! The build engine from end to end: what one command builds stays built
//! for the others, and the commands that drive the compiler themselves
//! (`ship rustc`, `ship fix`, `--timings`).

mod common;

use common::{Sandbox, ok};

/// Whether the toolchain of the tests has `name` beside its compiler.
fn tool(name: &str) -> bool {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    common::rustc().with_file_name(file).is_file()
}

/// A workspace `ws` with one member, `app` (a library, a program, an
/// integration test that names the program, a build script), which uses
/// `dep`, outside the workspace, with a build script and a procedural
/// macro of its own.
fn freshness_workspace(sandbox: &Sandbox) {
    sandbox.write(
        "ws/Cargo.toml",
        "[workspace]\nmembers = [\"app\"]\nresolver = \"2\"\n",
    );
    sandbox.package(
        "ws/app",
        "app",
        "\n[dependencies]\ndep = { path = \"../../ext/dep\" }\n",
    );
    sandbox.write(
        "ws/app/build.rs",
        "fn main() {\n    println!(\"cargo:rustc-env=APP_N=42\");\n    \
         println!(\"cargo:rerun-if-changed=build.rs\");\n}\n",
    );
    sandbox.write(
        "ws/app/src/lib.rs",
        "/// The answer.\npub fn answer() -> u32 {\n    \
         env!(\"APP_N\").parse::<u32>().unwrap() + dep::n()\n}\n",
    );
    sandbox.write(
        "ws/app/src/main.rs",
        "fn main() {\n    println!(\"{}\", app::answer());\n}\n",
    );
    sandbox.write(
        "ws/app/tests/it.rs",
        "#[test]\nfn it() {\n    assert_eq!(app::answer(), 49);\n    \
         assert!(!env!(\"CARGO_BIN_EXE_app\").is_empty());\n}\n",
    );
    sandbox.package(
        "ext/dep",
        "dep",
        "\n[dependencies]\nmac = { path = \"../mac\" }\n\n[lints.rust]\n\
         unexpected_cfgs = { level = \"warn\", check-cfg = ['cfg(seven)'] }\n",
    );
    sandbox.write(
        "ext/dep/build.rs",
        "fn main() {\n    println!(\"cargo:rustc-cfg=seven\");\n}\n",
    );
    sandbox.write(
        "ext/dep/src/lib.rs",
        "/// Seven.\npub fn n() -> u32 {\n    if cfg!(seven) { mac::seven!() } else { 0 }\n}\n",
    );
    sandbox.package("ext/mac", "mac", "\n[lib]\nproc-macro = true\n");
    sandbox.write(
        "ext/mac/src/lib.rs",
        "use proc_macro::TokenStream;\n\n/// Seven.\n#[proc_macro]\n\
         pub fn seven(_: TokenStream) -> TokenStream {\n    \"7\".parse().unwrap()\n}\n",
    );
}

/// The units a command compiled, checked or documented, as its status
/// lines tell.
fn built(stderr: &str) -> Vec<&str> {
    stderr
        .lines()
        .filter(|line| {
            let line = line.trim_start();
            ["Compiling ", "Checking ", "Documenting "]
                .iter()
                .any(|word| line.starts_with(word))
        })
        .collect()
}

/// No command makes another build again what it had built: each kind of
/// command, repeated after any of the others, compiles nothing.
#[test]
fn commands_do_not_invalidate_each_other() {
    let sandbox = Sandbox::new("fresh");
    freshness_workspace(&sandbox);
    let mut kinds: Vec<(&str, Vec<&str>)> = vec![
        ("ws", vec!["build"]),
        // Checking an integration test needs `CARGO_BIN_EXE_<name>`
        // without the program being built.
        ("ws", vec!["check", "--all-targets"]),
        ("ws", vec!["test", "--no-run"]),
        ("ws", vec!["doc"]),
        ("ws", vec!["build", "-p", "dep"]),
        (
            "ws/app/src",
            vec!["build", "-j2", "--message-format", "json"],
        ),
        ("ws", vec!["doc", "--no-deps", "--message-format", "short"]),
    ];
    if tool("clippy-driver") {
        kinds.push(("ws", vec!["clippy"]));
    } else {
        eprintln!("skipped: the toolchain has no clippy-driver");
    }
    for (cwd, args) in &kinds {
        ok(&mut sandbox.ship(cwd, args));
    }
    // Forwards, then backwards: every kind comes after every other.
    let order: Vec<usize> = (0..kinds.len()).chain((0..kinds.len()).rev()).collect();
    for index in order {
        let (cwd, args) = &kinds[index];
        let said = ok(&mut sandbox.ship(cwd, args));
        assert!(
            built(&said.stderr).is_empty(),
            "`ship {}` built again:\n{}",
            args.join(" "),
            said.stderr
        );
    }

    // `--document-private-items` is about the packages asked for: the
    // documentation of the dependencies is not made again, either way.
    let said = ok(&mut sandbox.ship("ws", &["doc", "--document-private-items"]));
    assert_eq!(built(&said.stderr).len(), 1, "{}", said.stderr);
    assert!(said.stderr.contains("Documenting app "), "{}", said.stderr);
    let said = ok(&mut sandbox.ship("ws", &["doc"]));
    assert_eq!(built(&said.stderr).len(), 1, "{}", said.stderr);
}
