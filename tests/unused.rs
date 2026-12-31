//! The warnings about unused dependencies, as cargo 1.101 gives them (the
//! texts were compared with its own): which dependencies, from which
//! commands, at which level, and again from a build that has nothing to do.

mod common;

use common::{Sandbox, ok, say};

const NOTE: &str = "= note: `cargo::unused_dependencies` is set to `warn` by default\n";

/// The lines of the lint in what `ship` said.
fn lint(stderr: &str) -> String {
    let mut out = String::new();
    let mut on = false;
    for line in stderr.lines() {
        if line.starts_with("warning: ") || line.starts_with("error: ") {
            on = line.contains(": unused ") && line.contains("dependency `");
        } else if ["Compiling", "Checking", "Finished", "Running", "Executable"]
            .contains(&line.split_whitespace().next().unwrap_or(""))
        {
            on = false;
        }
        if on || line.contains(" (manifest) ") {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// The dependencies said to be unused.
fn unused(stderr: &str) -> Vec<String> {
    lint(stderr)
        .lines()
        .filter(|line| line.contains(": unused "))
        .map(|line| line.split('`').nth(1).unwrap().to_string())
        .collect()
}

/// Libraries named `names`, beside the package.
fn libraries(sandbox: &Sandbox, names: &[&str]) {
    for name in names {
        sandbox.package(&format!("deps/{name}"), name, "");
        sandbox.write(&format!("deps/{name}/src/lib.rs"), "pub fn f() {}\n");
    }
}

/// `app`: a library, a program, a build script, a test and an example,
/// with a dependency of every kind.
fn everything(sandbox: &Sandbox) {
    libraries(
        sandbox,
        &[
            "by-lib",
            "by-bin",
            "by-test",
            "named",
            "nobody",
            "renamed",
            "optional",
            "off",
            "here",
            "elsewhere",
            "dev",
            "script",
            "no-script",
        ],
    );
    sandbox.package(
        "app",
        "app",
        r#"
[features]
default = ["optional"]

[dependencies]
by-lib = { path = "../deps/by-lib" }
by-bin = { path = "../deps/by-bin" }
by-test = { path = "../deps/by-test" }
named = { path = "../deps/named" }
nobody = { path = "../deps/nobody" }
other-name = { package = "renamed", path = "../deps/renamed" }
optional = { path = "../deps/optional", optional = true }
off = { path = "../deps/off", optional = true }

[target.'cfg(any(unix, windows))'.dependencies]
here = { path = "../deps/here" }

[target.'cfg(not(any(unix, windows)))'.dependencies]
elsewhere = { path = "../deps/elsewhere" }

[dev-dependencies]
dev = { path = "../deps/dev" }

[build-dependencies]
script = { path = "../deps/script" }
no-script = { path = "../deps/no-script" }
"#,
    );
    sandbox.write(
        "app/src/lib.rs",
        "use named as _;\npub fn a() {\n    by_lib::f()\n}\n",
    );
    sandbox.write("app/src/main.rs", "fn main() {\n    by_bin::f()\n}\n");
    sandbox.write("app/build.rs", "fn main() {\n    script::f()\n}\n");
    sandbox.write(
        "app/tests/it.rs",
        "#[test]\nfn it() {\n    by_test::f()\n}\n",
    );
    sandbox.write("app/examples/ex.rs", "fn main() {}\n");
}

#[test]
fn which_dependencies_from_which_commands() {
    let sandbox = Sandbox::new("unused-which");
    everything(&sandbox);
    let all = [
        "by-test",
        "here",
        "nobody",
        "optional",
        "other-name",
        "no-script",
    ];
    let script = ["no-script"];
    let cases: [(&[&str], &[&str]); 11] = [
        (&["check"], &all),
        (&["build"], &all),
        (&["run"], &all),
        (&["test"], &all),
        (&["check", "--all-targets"], &all),
        (&["check", "--lib", "--bins"], &all),
        // Not about every library and binary: the build script only.
        (&["check", "--lib"], &script),
        (&["check", "--bins"], &script),
        (&["check", "--tests"], &script),
        (&["build", "--example", "ex"], &script),
        (&["doc", "--no-deps"], &[]),
    ];
    for (args, expected) in cases {
        let said = ok(&mut sandbox.ship("app", args));
        assert_eq!(unused(&said.stderr), expected, "{args:?}\n{}", said.stderr);
        assert!(!said.stdout.contains("unused"), "{}", said.stdout);
        // What a test uses is told where to go, once the test was built.
        let moved = said.stderr.contains("move to `dev-dependencies`");
        let tests = args.contains(&"test") || args.contains(&"--all-targets");
        assert_eq!(moved, tests, "{args:?}\n{}", said.stderr);
    }
}

#[test]
fn the_text() {
    let sandbox = Sandbox::new("unused-text");
    libraries(&sandbox, &["one", "two"]);
    let deps = "[dependencies]\none = { path = \"../deps/one\" }\n\
                [dependencies.two]\npath = \"../deps/two\"\n";
    sandbox.package("app", "app", deps);
    sandbox.write("app/src/lib.rs", "");
    let expected = format!(
        "warning: unused dependency `one`\n --> Cargo.toml:6:1\n  |\n\
         6 | one = {{ path = \"../deps/one\" }}\n  | ^^^\n  |\n  {NOTE}\
         help: consider removing the dependency on `one`\n\
         warning: unused dependency `two`\n --> Cargo.toml:7:15\n  |\n\
         7 | [dependencies.two]\n  |               ^^^\n  |\n\
         help: consider removing the dependency on `two`\n\
         warning: `app` (manifest) generated 2 warnings\n"
    );
    let first = ok(&mut sandbox.ship("app", &["check"]));
    assert_eq!(lint(&first.stderr), expected);
    let last = first.stderr.lines().last().unwrap();
    assert!(last.contains("Finished"), "{}", first.stderr);
    // Nothing to compile: the same again.
    let again = ok(&mut sandbox.ship("app", &["check"]));
    assert!(!again.stderr.contains("Checking"), "{}", again.stderr);
    assert_eq!(lint(&again.stderr), expected);
    // For a tool, standard output stays JSON, first time or not.
    for args in [
        ["check", "--message-format", "json"],
        ["build", "--message-format", "json"],
        ["build", "--message-format", "json"],
    ] {
        let json = ok(&mut sandbox.ship("app", &args));
        assert_eq!(lint(&json.stderr), expected);
        assert!(json.stdout.lines().all(|line| line.starts_with('{')));
    }
    // Quiet: the diagnostics without the count, like the compiler's.
    let quiet = ok(&mut sandbox.ship("app", &["check", "-q"]));
    assert_eq!(
        quiet.stderr,
        expected.replace("warning: `app` (manifest) generated 2 warnings\n", "")
    );
}

#[test]
fn levels() {
    let sandbox = Sandbox::new("unused-levels");
    libraries(&sandbox, &["one"]);
    sandbox.write(
        "app/src/main.rs",
        "fn main() {\n    println!(\"ran\");\n}\n",
    );
    let run = |lints: &str, args: &[&str]| {
        let deps = "[dependencies]\none = { path = \"../deps/one\" }\n";
        sandbox.package("app", "app", &format!("{deps}{lints}"));
        say(&mut sandbox.ship("app", args))
    };
    for lints in [
        "[lints.cargo]\nunused_dependencies = \"allow\"\n",
        "[lints.cargo]\nstyle = \"allow\"\n",
        "[lints.cargo]\nunused_dependencies = \"deny\"\n\
         default = { level = \"allow\", priority = 1 }\n",
    ] {
        let said = run(lints, &["check"]);
        assert_eq!((said.code, lint(&said.stderr).as_str()), (Some(0), ""));
    }
    let said = run(
        "[lints.cargo]\nunused_dependencies = \"warn\"\n",
        &["check"],
    );
    assert_eq!(said.code, Some(0));
    assert!(said.stderr.contains("is set to `warn` in `[lints]`"));
    // The level is no part of what was built: another compiles nothing.
    assert!(!said.stderr.contains("Checking"), "{}", said.stderr);
    // The compiler's own lint of that name is another matter.
    let said = run(
        "[lints.rust]\nunused_crate_dependencies = \"deny\"\n",
        &["check"],
    );
    assert_eq!(said.code, Some(0));
    assert!(lint(&said.stderr).contains(NOTE), "{}", said.stderr);
    let deny = "[lints.cargo]\nunused_dependencies = \"deny\"\n";
    for args in [
        &["check"][..],
        &["check"],
        &["build", "--message-format", "json"],
        &["run"],
    ] {
        let said = run(deny, args);
        assert_eq!(said.code, Some(101), "{}", said.stderr);
        let text = lint(&said.stderr);
        assert!(text.starts_with("error: unused dependency `one`\n"));
        assert!(text.contains("is set to `deny` in `[lints]`"));
        assert!(
            text.ends_with("error: could not finalize `app` (manifest) due to 1 previous error\n")
        );
        assert!(!said.stderr.contains("Finished") && !said.stdout.contains("ran"));
        if args.contains(&"json") {
            let last = said.stdout.lines().last().unwrap();
            assert_eq!(last, r#"{"reason":"build-finished","success":false}"#);
        }
    }
}

/// The members that were selected, each with its own lints; not what they
/// depend on, nor what another dependency brings anyway.
#[test]
fn workspaces() {
    let sandbox = Sandbox::new("unused-ws");
    libraries(&sandbox, &["one", "two"]);
    sandbox.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n\
         [workspace.dependencies]\none = { path = \"deps/one\" }\n\
         [workspace.lints.cargo]\nunused_dependencies = \"deny\"\n",
    );
    sandbox.package(
        "a",
        "a",
        "[dependencies]\nb = { path = \"../b\" }\none.workspace = true\n\
         two = { path = \"../deps/two\" }\n",
    );
    sandbox.write("a/src/lib.rs", "pub use b::*;\n");
    sandbox.package(
        "b",
        "b",
        "[dependencies]\none.workspace = true\n[lints]\nworkspace = true\n",
    );
    sandbox.write("b/src/lib.rs", "");
    // `a` names `one`, which `b` uses, maybe for its features.
    let said = say(&mut sandbox.ship(".", &["check", "-p", "a"]));
    assert_eq!(said.code, Some(0), "{}", said.stderr);
    assert_eq!(unused(&said.stderr), ["two"]);
    assert!(
        said.stderr
            .replace('\\', "/")
            .contains(" --> a/Cargo.toml:8:1\n")
    );
    let said = say(&mut sandbox.ship(".", &["check", "--workspace"]));
    assert_eq!(said.code, Some(101));
    assert_eq!(unused(&said.stderr), ["two", "one"]);
    assert!(said.stderr.contains("could not finalize `b` (manifest)"));
}

/// No build script to use a build-dependency: said before anything is
/// built, of the whole entry.
#[test]
fn build_dependencies_without_a_build_script() {
    let sandbox = Sandbox::new("unused-noscript");
    libraries(&sandbox, &["one"]);
    let manifest = "[build-dependencies]\none = { path = \"../deps/one\", features = [\n] }\n";
    sandbox.package("app", "app", manifest);
    sandbox.write("app/src/lib.rs", "");
    let said = ok(&mut sandbox.ship("app", &["check"]));
    let expected = format!(
        "warning: unused build dependency `one`\n --> Cargo.toml:6:1\n  |\n\
         6 | / one = {{ path = \"../deps/one\", features = [\n7 | | ] }}\n  | |___^\n  |\n  {NOTE}\
         help: consider removing the dependency on `one`\n\
         warning: `app` (manifest) generated 1 warning\n"
    );
    assert_eq!(lint(&said.stderr), expected);
    assert!(
        said.stderr.starts_with("warning: unused"),
        "{}",
        said.stderr
    );
    sandbox.package(
        "app",
        "app",
        &format!("{manifest}[lints.cargo]\nunused_dependencies = \"deny\"\n"),
    );
    let said = say(&mut sandbox.ship("app", &["check"]));
    assert_eq!(said.code, Some(101));
    assert!(
        said.stderr
            .ends_with("error: could not parse `app` (manifest) due to 1 previous error\n")
    );
}

/// Never said of what is used, where `cargo test` can be wrong: a program
/// the tests leave out, an example.
#[test]
fn tests_do_not_accuse_what_is_used() {
    let sandbox = Sandbox::new("unused-tests");
    libraries(&sandbox, &["one", "two"]);
    sandbox.package(
        "app",
        "app",
        "[dependencies]\none = { path = \"../deps/one\" }\n\
         [dev-dependencies]\ntwo = { path = \"../deps/two\" }\n\
         [[bin]]\nname = \"app\"\npath = \"src/main.rs\"\ntest = false\n",
    );
    sandbox.write("app/src/lib.rs", "");
    sandbox.write("app/src/main.rs", "fn main() {\n    one::f()\n}\n");
    sandbox.write("app/examples/ex.rs", "fn main() {\n    two::f()\n}\n");
    for args in [&["test"][..], &["test", "--no-run"], &["build"]] {
        let said = ok(&mut sandbox.ship("app", args));
        assert_eq!(lint(&said.stderr), "", "{args:?}");
    }
}

/// The question put to the compiler is the same for every command: none
/// makes another compile again, and each says the same as before.
#[test]
fn nothing_is_compiled_again() {
    let sandbox = Sandbox::new("unused-fresh");
    everything(&sandbox);
    let mut kinds: Vec<&[&str]> = vec![
        &["build"],
        &["check"],
        &["check", "--all-targets"],
        &["test"],
        &["doc", "--no-deps"],
        &["check", "--lib"],
    ];
    let clippy = format!("clippy-driver{}", std::env::consts::EXE_SUFFIX);
    if common::rustc().with_file_name(clippy).is_file() {
        kinds.push(&["clippy"]);
    }
    let first: Vec<String> = kinds
        .iter()
        .map(|args| lint(&ok(&mut sandbox.ship("app", args)).stderr))
        .collect();
    let compiled = |stderr: &str| {
        ["Compiling", "Checking", "Documenting"]
            .iter()
            .any(|word| stderr.contains(word))
    };
    for index in (0..kinds.len()).chain((0..kinds.len()).rev()) {
        let said = ok(&mut sandbox.ship("app", kinds[index]));
        assert!(
            !compiled(&said.stderr),
            "{:?}\n{}",
            kinds[index],
            said.stderr
        );
        assert_eq!(lint(&said.stderr), first[index], "{:?}", kinds[index]);
    }
}
