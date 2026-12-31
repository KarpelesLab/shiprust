//! The build engine from end to end: what one command builds stays built
//! for the others, and the commands that drive the compiler themselves
//! (`ship rustc`, `ship fix`, `--timings`).

mod common;

use common::{Sandbox, fails, ok};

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

/// `ship rustc` and `ship rustdoc` hand their arguments to the one target
/// they are about, and `--timings` writes its report.
#[test]
fn rustc_rustdoc_and_timings() {
    let sandbox = Sandbox::new("rustc");
    sandbox.package("p", "p", "");
    sandbox.write(
        "p/src/lib.rs",
        "#[cfg(special)]\ncompile_error!(\"special seen\");\n\n/// One.\npub fn one() -> u32 {\n    1\n}\n",
    );
    sandbox.write(
        "p/src/main.rs",
        "fn main() {\n    println!(\"{}\", p::one());\n}\n",
    );

    let said = ok(&mut sandbox.ship("p", &["build", "--timings", "--target-dir", "t"]));
    assert!(
        said.stderr.contains("Timing report saved to"),
        "{}",
        said.stderr
    );
    let report =
        std::fs::read_to_string(sandbox.path("p/t/cargo-timings/ship-timing.html")).unwrap();
    assert!(
        report.contains("<svg") && report.contains("p v0.1.0 (lib)"),
        "{report}"
    );

    // Arguments need one target; with one, they reach its compiler and no
    // other, and what `ship build` made is left alone.
    fails(
        &mut sandbox.ship(
            "p",
            &["rustc", "--target-dir", "t", "--", "--cfg", "special"],
        ),
        101,
        "extra arguments to `rustc` can only be passed to one target",
    );
    fails(
        &mut sandbox.ship(
            "p",
            &[
                "rustc",
                "--target-dir",
                "t",
                "--lib",
                "--",
                "--cfg",
                "special",
            ],
        ),
        101,
        "special seen",
    );
    let said = ok(&mut sandbox.ship(
        "p",
        &[
            "rustc",
            "--target-dir",
            "t",
            "--bin",
            "p",
            "--",
            "--cfg",
            "special",
        ],
    ));
    assert_eq!(built(&said.stderr).len(), 1, "{}", said.stderr);
    let said = ok(&mut sandbox.ship("p", &["build", "--target-dir", "t"]));
    assert!(built(&said.stderr).is_empty(), "{}", said.stderr);
    fails(
        &mut sandbox.ship("p", &["rustc", "--bin", "p", "--crate-type", "cdylib"]),
        101,
        "crate types can only be specified for libraries and example libraries",
    );

    fails(
        &mut sandbox.ship(
            "p",
            &[
                "rustdoc",
                "--target-dir",
                "t",
                "--lib",
                "--",
                "--cfg",
                "special",
            ],
        ),
        101,
        "special seen",
    );
    let said = ok(&mut sandbox.ship("p", &["rustdoc", "--target-dir", "t", "--lib"]));
    assert!(said.stderr.contains("Generated"), "{}", said.stderr);

    // At the root of a virtual workspace the commands want `-p`, even
    // when the default members are one package: as cargo.
    sandbox.write(
        "v/Cargo.toml",
        "[workspace]\nmembers = [\"one\"]\ndefault-members = [\"one\"]\nresolver = \"2\"\n",
    );
    sandbox.package("v/one", "one", "");
    sandbox.write("v/one/src/lib.rs", "");
    for command in ["rustc", "rustdoc"] {
        fails(
            &mut sandbox.ship("v", &[command]),
            101,
            "is a virtual manifest, but this command requires running against an actual package",
        );
    }
    ok(&mut sandbox.ship("v/one", &["rustc", "--target-dir", "t"]));
    ok(&mut sandbox.ship("v", &["rustc", "--target-dir", "t", "-p", "one"]));
}

/// Checks that `page` is well-formed: every tag is closed by its own
/// closing tag, in order (the void elements of HTML aside), attributes
/// are `name="value"` with nothing unescaped inside, text has no bare
/// `<` or `&`, and the sizes and places of the drawing are numbers that
/// make sense (no `NaN`, nothing negative). Returns how many elements it
/// saw.
fn well_formed(page: &str) -> usize {
    const VOID: [&str; 2] = ["meta", "br"];
    const NUMBERS: [&str; 10] = [
        "x", "y", "x1", "y1", "x2", "y2", "width", "height", "rx", "ry",
    ];
    let entity = |text: &str, at: usize| {
        let rest = &text[at..];
        ["&amp;", "&lt;", "&gt;", "&quot;"]
            .iter()
            .any(|known| rest.starts_with(known))
    };
    let escaped = |text: &str, what: &str| {
        for (at, c) in text.char_indices() {
            assert!(c != '<' && c != '>', "bare {c:?} in {what}: {text:?}");
            assert!(c != '&' || entity(text, at), "bare & in {what}: {text:?}");
        }
    };
    let body = page
        .strip_prefix("<!DOCTYPE html>\n")
        .expect("the page starts with its doctype");
    let mut open: Vec<String> = Vec::new();
    let mut seen = 0;
    let mut rest = body;
    while let Some(start) = rest.find('<') {
        // The style sheet is not markup: `>` is a combinator there.
        if open.last().is_none_or(|tag| tag != "style") {
            escaped(&rest[..start], "text");
        }
        let end = start + rest[start..].find('>').expect("a tag is closed by >");
        let tag = &rest[start + 1..end];
        rest = &rest[end + 1..];
        if let Some(name) = tag.strip_prefix('/') {
            assert_eq!(
                open.pop().as_deref(),
                Some(name),
                "</{name}> closes another"
            );
            continue;
        }
        seen += 1;
        let (tag, closed) = match tag.strip_suffix('/') {
            Some(tag) => (tag, true),
            None => (tag, false),
        };
        let (name, mut attributes) = tag.split_once(' ').unwrap_or((tag, ""));
        assert!(
            !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric()),
            "tag name {name:?}"
        );
        let mut names = Vec::new();
        while !attributes.trim_start().is_empty() {
            let (key, after) = attributes
                .trim_start()
                .split_once("=\"")
                .unwrap_or_else(|| panic!("attribute without a quoted value: {attributes:?}"));
            let (value, after) = after.split_once('"').expect("a closed value");
            assert!(
                !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
                "attribute name {key:?}"
            );
            assert!(!names.contains(&key), "<{name}> has {key} twice");
            names.push(key);
            escaped(value, key);
            assert!(
                !value.contains("NaN") && !value.contains("inf"),
                "{key}={value}"
            );
            let svg = !matches!(name, "meta" | "html" | "div" | "i");
            if svg && NUMBERS.contains(&key) {
                let number: f64 = value
                    .parse()
                    .unwrap_or_else(|_| panic!("<{name} {key}={value:?}> is not a number"));
                assert!(
                    number.is_finite() && number >= 0.0,
                    "<{name} {key}={value}>"
                );
            }
            if key == "d" {
                for part in value.split(' ') {
                    let number = part.trim_start_matches(['M', 'L']);
                    let number: f64 = number.parse().expect("a number in a path");
                    assert!(number.is_finite() && number >= 0.0, "path {value}");
                }
            }
            if key == "viewBox" {
                assert_eq!(value.split(' ').count(), 4, "viewBox {value}");
            }
            attributes = after;
        }
        if !closed && !VOID.contains(&name) {
            open.push(name.to_string());
        }
    }
    assert_eq!(rest, "\n", "text after the last tag");
    assert!(open.is_empty(), "left open: {open:?}");
    seen
}

/// The page of `--timings`, from a real build of more than six units
/// with build scripts, a procedural macro and a unit that fails, is one
/// well-formed document that says in words what its colours say.
#[test]
fn timings_page_is_well_formed() {
    let sandbox = Sandbox::new("timings");
    freshness_workspace(&sandbox);
    // A name that would break markup written without care.
    sandbox.write(
        "ws/app/examples/a&b.rs",
        "fn main() { let x: u32 = \"\"; }\n",
    );
    sandbox.write("ws/app/examples/fine.rs", "fn main() {}\n");
    let said = fails(
        &mut sandbox.ship(
            "ws",
            &[
                "build",
                "--all-targets",
                "--keep-going",
                "--timings",
                "--target-dir",
                "t",
            ],
        ),
        101,
        "Timing report saved to",
    );
    let page =
        std::fs::read_to_string(sandbox.path("ws/t/cargo-timings/ship-timing.html")).unwrap();
    let elements = well_formed(&page);
    assert!(elements > 60, "{elements} elements\n{}", said.stderr);
    // One row of the chart per unit that ran.
    let rows = page.matches("<g class=\"u\">").count();
    assert!(rows >= 8, "{rows} rows\n{page}");
    for needle in [
        "(build script)",
        "(build script run)",
        "(example &quot;a&amp;b&quot;)",
        "\u{2715} failed</text>",
        "<td>\u{2715} failed</td>",
        "<td>ok</td>",
        "@media (prefers-color-scheme:dark)",
        "role=\"img\"",
    ] {
        assert!(page.contains(needle), "{needle:?} is missing\n{page}");
    }
    assert!(!page.contains("http"), "the page loads nothing");
}

/// Whether `stderr` says that `src/lib.rs` got `count` (`2 fixes`), with
/// the separator of the platform, as the compiler names the file.
fn fixed(stderr: &str, count: &str) -> bool {
    // The path is the one the compiler names: with the platform's
    // separator from rustc, as written from the stand-in of one test.
    ['/', std::path::MAIN_SEPARATOR]
        .iter()
        .any(|sep| stderr.contains(&format!("Fixed src{sep}lib.rs ({count})")))
}

/// `ship fix` writes the compiler's suggestions into the sources, as
/// `cargo fix` does, and only where version control allows.
#[test]
fn fix_applies_suggestions() {
    let sandbox = Sandbox::new("fix");
    sandbox.package("p", "p", "");
    let before = "use std::collections::{HashMap, HashSet};\nuse std::fmt;\n\n\
                  pub fn count(items: &[u32]) -> usize {\n    \
                  let mut set = HashSet::new();\n    \
                  for item in items {\n        set.insert(item);\n    };\n    \
                  return set.len();\n}\n\n\
                  pub fn twice(x: u32) -> u32 {\n    let mut y = (x * 2);\n    y\n}\n";
    sandbox.write("p/src/lib.rs", before);

    // Not without version control, unless told.
    fails(
        &mut sandbox.ship("p", &["fix"]),
        101,
        "pass `--allow-no-vcs`",
    );
    assert_eq!(
        std::fs::read_to_string(sandbox.path("p/src/lib.rs")).unwrap(),
        before
    );

    let said = ok(&mut sandbox.ship("p", &["fix", "--allow-no-vcs"]));
    assert!(fixed(&said.stderr, "4 fixes"), "{}", said.stderr);
    // What `cargo fix` 1.101 leaves of the same file.
    let rustc_fixed = "use std::collections::HashSet;\n\n\
                       pub fn count(items: &[u32]) -> usize {\n    \
                       let mut set = HashSet::new();\n    \
                       for item in items {\n        set.insert(item);\n    };\n    \
                       return set.len();\n}\n\n\
                       pub fn twice(x: u32) -> u32 {\n    let y = x * 2;\n    y\n}\n";
    assert_eq!(
        std::fs::read_to_string(sandbox.path("p/src/lib.rs")).unwrap(),
        rustc_fixed
    );
    let said = ok(&mut sandbox.ship("p", &["fix", "--allow-no-vcs"]));
    assert!(!said.stderr.contains("Fixed"), "{}", said.stderr);

    // In a repository, uncommitted changes stop it.
    ok(&mut sandbox.ship("", &["new", "--lib", "q"]));
    sandbox.write("q/src/lib.rs", "use std::fmt;\n");
    let said = fails(
        &mut sandbox.ship("q", &["fix"]),
        101,
        "pass `--allow-dirty`",
    );
    assert!(
        said.stderr.contains("  * src/lib.rs (dirty)"),
        "{}",
        said.stderr
    );
    let said = ok(&mut sandbox.ship("q", &["fix", "--allow-dirty"]));
    assert!(fixed(&said.stderr, "1 fix"), "{}", said.stderr);

    if !tool("clippy-driver") {
        eprintln!("skipped: the toolchain has no clippy-driver");
        return;
    }
    let said = ok(&mut sandbox.ship("p", &["clippy", "--fix", "--allow-no-vcs"]));
    assert!(fixed(&said.stderr, "2 fixes"), "{}", said.stderr);
    let clippy_fixed = "use std::collections::HashSet;\n\n\
                        pub fn count(items: &[u32]) -> usize {\n    \
                        let mut set = HashSet::new();\n    \
                        for item in items {\n        set.insert(item);\n    };\n    \
                        set.len()\n}\n\n\
                        pub fn twice(x: u32) -> u32 {\n    \n    x * 2\n}\n";
    assert_eq!(
        std::fs::read_to_string(sandbox.path("p/src/lib.rs")).unwrap(),
        clippy_fixed
    );

    // Clippy does not lint the members that are not selected: `--fix`
    // would leave them alone. The compiler's own warnings are shown.
    sandbox.write(
        "ws/Cargo.toml",
        "[package]\nname = \"p\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\nm = { path = \"m\" }\n\n[workspace]\n",
    );
    sandbox.write("ws/src/lib.rs", "pub fn a() -> u8 {\n    return 1;\n}\n");
    sandbox.write(
        "ws/m/Cargo.toml",
        "[package]\nname = \"m\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    let member = "use std::fmt;\npub fn b() -> u8 {\n    return 1;\n}\n";
    sandbox.write("ws/m/src/lib.rs", member);
    let said = ok(&mut sandbox.ship("ws", &["clippy", "--fix", "--allow-no-vcs"]));
    assert!(fixed(&said.stderr, "1 fix"), "{}", said.stderr);
    assert!(said.stderr.contains("unused import"), "{}", said.stderr);
    assert!(
        !said.stderr.contains("unneeded `return`"),
        "{}",
        said.stderr
    );
    assert_eq!(
        std::fs::read_to_string(sandbox.path("ws/m/src/lib.rs")).unwrap(),
        member
    );
}

/// `ship fix --edition`: the manifests and the sources, each package from
/// its own edition.
#[test]
fn fix_migrates_to_the_next_edition() {
    let sandbox = Sandbox::new("migrate");
    sandbox.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"new\", \"old\", \"last\"]\nresolver = \"2\"\n\n\
         # shared\n[workspace.dependencies]\n\
         old = { path = \"old\", default_features = false } # why\n",
    );
    sandbox.write(
        "new/Cargo.toml",
        "[package]\nname = \"new\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         # for tests\n[dev_dependencies] # here\nold.workspace = true\n\n\
         [lib]\ncrate_type = [\"lib\"]\n",
    );
    // `gen` is a keyword of the 2024 edition; the unused import is no
    // matter of the edition.
    sandbox.write("new/src/lib.rs", "use std::fmt;\npub fn gen() {}\n");
    sandbox.write("new/tests/t.rs", "#[test]\nfn gen() {}\n");
    sandbox.write(
        "old/Cargo.toml",
        "[package]\nname = \"old\"\nversion = \"0.1.0\"\nedition = \"2018\"\n\n\
         [lib]\ncrate_type = [\"lib\"]\n",
    );
    sandbox.write(
        "old/src/lib.rs",
        "pub fn call(f: &Fn()) {\n    f()\n}\npub fn gen() {}\n",
    );
    sandbox.write(
        "last/Cargo.toml",
        "[package]\nname = \"last\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    sandbox.write("last/src/lib.rs", "use std::fmt;\n");
    let read = |file: &str| std::fs::read_to_string(sandbox.path(file)).unwrap();
    let fix = |args: &[&str]| {
        let said = ok(&mut sandbox.ship("", args)).stderr;
        let said: Vec<String> = said
            .replace('\\', "/")
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("Migrating") || line.starts_with("Fixed"))
            .map(str::to_string)
            .collect();
        said
    };

    let said = fix(&[
        "fix",
        "--edition",
        "--allow-no-vcs",
        "-p",
        "new",
        "-p",
        "old",
    ]);
    assert_eq!(
        said,
        [
            "Migrating Cargo.toml from 2021 edition to 2024",
            "Fixed Cargo.toml (1 fix)",
            "Migrating new/Cargo.toml from 2021 edition to 2024",
            "Fixed new/Cargo.toml (2 fixes)",
            "Migrating old/Cargo.toml from 2018 edition to 2021",
            "Migrating new/src/lib.rs from 2021 edition to 2024",
            "Migrating new/tests/t.rs from 2021 edition to 2024",
            "Migrating old/src/lib.rs from 2018 edition to 2021",
            "Fixed new/src/lib.rs (1 fix)",
            "Fixed new/tests/t.rs (1 fix)",
            "Fixed old/src/lib.rs (1 fix)",
        ]
    );
    assert_eq!(
        read("Cargo.toml"),
        "[workspace]\nmembers = [\"new\", \"old\", \"last\"]\nresolver = \"2\"\n\n\
         # shared\n[workspace.dependencies]\n\
         old = { path = \"old\", default-features = false } # why\n"
    );
    assert_eq!(
        read("new/Cargo.toml"),
        "[package]\nname = \"new\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         # for tests\n[dev-dependencies] # here\nold.workspace = true\n\n\
         [lib]\ncrate-type = [\"lib\"]\n"
    );
    assert_eq!(read("new/src/lib.rs"), "use std::fmt;\npub fn r#gen() {}\n");
    assert_eq!(read("new/tests/t.rs"), "#[test]\nfn r#gen() {}\n");
    // From 2018 no manifest key changes.
    assert!(read("old/Cargo.toml").contains("crate_type"));
    assert_eq!(
        read("old/src/lib.rs"),
        "pub fn call(f: &dyn Fn()) {\n    f()\n}\npub fn gen() {}\n"
    );

    // Nothing is after the last edition, and nothing is fixed.
    let said = ok(&mut sandbox.ship("last", &["fix", "--edition", "--allow-no-vcs"]));
    assert!(
        said.stderr.replace('\\', "/").contains(
            "warning: `last/src/lib.rs` is already on the latest edition (2024), unable to \
             migrate further\n\nIf you are"
        ),
        "{}",
        said.stderr
    );
    assert!(!said.stderr.contains("Migrating"), "{}", said.stderr);
    assert_eq!(read("last/src/lib.rs"), "use std::fmt;\n");
    fails(
        &mut sandbox.ship("", &["fix", "--edition", "--allow-no-vcs", "-p", "nope"]),
        101,
        "package(s) `nope` not found in workspace",
    );
}

/// A stand-in compiler: the real one (`REAL_RUSTC`), which also says,
/// while `src/lib.rs` is the one line `pub fn marker() {}`, that the
/// function is to get a body that does not compile, as a fix to apply
/// without looking.
const LYING_COMPILER: &str = r##"
use std::process::{Command, exit};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let json = args.iter().any(|a| a.starts_with("--error-format=json"));
    let ours = args.windows(2).any(|w| w[0] == "--crate-name" && w[1] == "p");
    let text = std::fs::read_to_string("src/lib.rs").unwrap_or_default();
    if json && ours && text.trim_end() == "pub fn marker() {}" {
        eprintln!("{}", r#"{"$message_type":"diagnostic","message":"fake lint","code":{"code":"fake","explanation":null},"level":"warning","spans":[],"children":[{"message":"break it","code":null,"level":"help","spans":[{"file_name":"src/lib.rs","byte_start":17,"byte_end":17,"line_start":1,"line_end":1,"column_start":18,"column_end":18,"is_primary":true,"text":[],"label":null,"suggested_replacement":" let x: u32 = \"\"; ","suggestion_applicability":"MachineApplicable","expansion":null}],"children":[],"rendered":null}],"rendered":"warning: fake lint\n\n"}"#);
    }
    let status = Command::new(std::env::var_os("REAL_RUSTC").unwrap())
        .args(&args)
        .status()
        .unwrap();
    exit(status.code().unwrap_or(1));
}
"##;

/// A fix that breaks the crate is taken back, with cargo's message, and
/// the command succeeds as `cargo fix` 1.101 does; `--broken-code` keeps
/// it.
#[test]
fn fix_takes_back_what_breaks() {
    let sandbox = Sandbox::new("fixbroken");
    sandbox.write("liar.rs", LYING_COMPILER);
    let liar = sandbox.path(&format!("liar{}", std::env::consts::EXE_SUFFIX));
    let built = std::process::Command::new(common::rustc())
        .arg(sandbox.path("liar.rs"))
        .arg("-o")
        .arg(&liar)
        .current_dir(&sandbox.0)
        .status()
        .unwrap();
    assert!(built.success());
    sandbox.package("p", "p", "");
    let before = "pub fn marker() {}\n";
    sandbox.write("p/src/lib.rs", before);
    let fix = |args: &[&str]| {
        let mut cmd = sandbox.ship("p", args);
        cmd.env("SHIP_RUSTC", &liar)
            .env("REAL_RUSTC", common::rustc());
        cmd
    };

    let said = ok(&mut fix(&["fix", "--allow-no-vcs"]));
    assert_eq!(
        std::fs::read_to_string(sandbox.path("p/src/lib.rs")).unwrap(),
        before
    );
    let sep = std::path::MAIN_SEPARATOR;
    for needle in [
        format!(
            "error: errors present after applying fixes to crate `p`\n --> src{sep}lib.rs\n  \
             = cause: error[E0308]: mismatched types\n            --> src{sep}lib.rs:1:32\n"
        ),
        "\n           error: aborting due to 1 previous error\n".to_string(),
        "\nhelp: to report this as a bug, open an issue at \
         https://github.com/rust-lang/rust/issues, quoting the full output of this command\n\
         help: to possibly apply more fixes, pass in the `--broken-code` flag\n\
         note: original diagnostics will follow:\nwarning: fake lint\n"
            .to_string(),
        "warning: `p` (lib) generated 1 warning".to_string(),
    ] {
        assert!(said.stderr.contains(&needle), "{needle:?}\n{}", said.stderr);
    }
    assert!(!said.stderr.contains("Fixed"), "{}", said.stderr);

    let said = fails(
        &mut fix(&["fix", "--allow-no-vcs", "--broken-code"]),
        101,
        "error[E0308]",
    );
    assert!(fixed(&said.stderr, "1 fix"), "{}", said.stderr);
    assert_eq!(
        std::fs::read_to_string(sandbox.path("p/src/lib.rs")).unwrap(),
        "pub fn marker() { let x: u32 = \"\"; }\n"
    );
}

/// A git repository at `dir` holding one program, `tiny`, in two commits:
/// version 0.1.0 (the tag `v1`), then 0.2.0 (the branch `main`). Returns
/// its `file://` URL and the id of the second commit.
fn tiny_repository(dir: &std::path::Path) -> (String, String) {
    use puregit::object::{Commit, FileMode, ObjectType, Signature, Tree, TreeEntry};
    use puregit::refs::Reference;

    std::fs::create_dir_all(dir).unwrap();
    let repo = puregit::Repository::init(dir).unwrap();
    let blob = |text: &str| {
        repo.write_object(ObjectType::Blob, text.as_bytes())
            .unwrap()
    };
    let tree = |entries: Vec<(FileMode, &str, puregit::oid::ObjectId)>| {
        let entries = entries.into_iter().map(|(mode, name, id)| TreeEntry {
            mode,
            name: name.as_bytes().to_vec(),
            id,
        });
        let payload = Tree {
            entries: entries.collect(),
        }
        .serialize();
        repo.write_object(ObjectType::Tree, &payload).unwrap()
    };
    let mut parents = Vec::new();
    for (version, says) in [("0.1.0", "one"), ("0.2.0", "two")] {
        let manifest = format!(
            "[package]\nname = \"tiny\"\nversion = \"{version}\"\nedition = \"2021\"\n\n\
             [features]\nloud = []\n"
        );
        let main = format!("fn main() {{\n    println!(\"{says}\");\n}}\n");
        let src = tree(vec![(FileMode::Regular, "main.rs", blob(&main))]);
        let root = tree(vec![
            (FileMode::Regular, "Cargo.toml", blob(&manifest)),
            (FileMode::Tree, "src", src),
        ]);
        let who = Signature {
            name: b"A Tester".to_vec(),
            email: b"tester@example.com".to_vec(),
            time: 1_700_000_000 + parents.len() as i64,
            tz: b"+0000".to_vec(),
        };
        let commit = Commit {
            tree: root,
            parents: parents.clone(),
            author: who.clone(),
            committer: who,
            extra_headers: Vec::new(),
            message: b"a commit\n".to_vec(),
        };
        let id = repo
            .write_object(ObjectType::Commit, &commit.serialize())
            .unwrap();
        let name = if parents.is_empty() {
            "refs/tags/v1"
        } else {
            "refs/heads/main"
        };
        repo.refs().update(name, &Reference::Direct(id)).unwrap();
        parents = vec![id];
    }
    // `file:///path`, and `file:///C:/path` on Windows.
    let path = dir.to_str().unwrap().replace('\\', "/");
    let path = path.strip_prefix("//?/").unwrap_or(&path).to_string();
    let url = format!(
        "file://{}{path}",
        if path.starts_with('/') { "" } else { "/" }
    );
    (url, parents[0].to_string())
}

/// Every file under `dir`, as `path: text`, sorted.
fn snapshot(dir: &std::path::Path) -> Vec<String> {
    fn walk(root: &std::path::Path, dir: &std::path::Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let rel = path.strip_prefix(root).unwrap().to_str().unwrap();
                let text = std::fs::read_to_string(&path).unwrap();
                out.push(format!("{}: {text}", rel.replace('\\', "/")));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// `ship vendor` copies a package of a git repository as `cargo vendor`
/// 1.101 does (the files of the package, its manifest rewritten, a
/// checksum file without a package checksum), says how to replace the
/// repository, and `ship` then builds from the directory: with the lock
/// file, which is what says which commit was vendored.
#[test]
fn vendors_and_builds_a_git_dependency() {
    let sandbox = Sandbox::new("vendorgit");
    let (url, _) = tiny_repository(&sandbox.path("origin"));
    sandbox.package(
        "app",
        "app",
        &format!("\n[dependencies]\ntiny = {{ git = \"{url}\", tag = \"v1\" }}\n"),
    );
    sandbox.write("app/src/lib.rs", "");
    // The repository is a directory of this machine.
    let online = |args: &[&str]| {
        let mut cmd = sandbox.ship("app", args);
        cmd.env("CARGO_NET_OFFLINE", "false");
        cmd
    };

    let said = ok(&mut online(&["vendor"]));
    assert!(
        said.stderr
            .contains(&format!("   Vendoring tiny v0.1.0 ({url}?tag=v1#")),
        "{}",
        said.stderr
    );
    let config = format!(
        "[source.\"git+{url}?tag=v1\"]\ngit = \"{url}\"\ntag = \"v1\"\n\
         replace-with = \"vendored-sources\"\n\n\
         [source.vendored-sources]\ndirectory = \"vendor\"\n"
    );
    assert_eq!(said.stdout, config);
    let vendored = snapshot(&sandbox.path("app/vendor"));
    let names: Vec<&str> = vendored
        .iter()
        .map(|file| file.split(": ").next().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "tiny/.cargo-checksum.json",
            "tiny/Cargo.toml",
            "tiny/src/main.rs"
        ]
    );
    assert!(
        vendored[0].ends_with("\"package\":null}"),
        "{}",
        vendored[0]
    );
    // The manifest as cargo rewrites it for a vendored git package.
    assert!(
        vendored[1].ends_with(
            "[package]\nedition = \"2021\"\nname = \"tiny\"\nversion = \"0.1.0\"\n\
             build = false\nautolib = false\nautobins = false\nautoexamples = false\n\
             autotests = false\nautobenches = false\nreadme = false\n\n\
             [features]\nloud = []\n\n[[bin]]\nname = \"tiny\"\npath = \"src/main.rs\"\n"
        ),
        "{}",
        vendored[1]
    );

    // With the configuration in place nothing is fetched: the directory
    // answers for the repository, under the commit of the lock file.
    sandbox.write("app/.cargo/config.toml", &config);
    let lock = std::fs::read_to_string(sandbox.path("app/Cargo.lock")).unwrap();
    let tree = ok(&mut sandbox.ship("app", &["tree"]));
    assert!(
        tree.stdout.contains(&format!("tiny v0.1.0 ({url}?tag=v1#")),
        "{}",
        tree.stdout
    );
    ok(&mut sandbox.ship("app", &["check", "--locked"]));
    assert_eq!(
        std::fs::read_to_string(sandbox.path("app/Cargo.lock")).unwrap(),
        lock
    );
    // Vendoring again, from the repository or from the directory itself,
    // leaves the same files.
    ok(&mut online(&["vendor"]));
    assert_eq!(snapshot(&sandbox.path("app/vendor")), vendored);
    ok(&mut sandbox.ship("app", &["vendor", "--respect-source-config"]));
    assert_eq!(snapshot(&sandbox.path("app/vendor")), vendored);

    // Without the lock file, which commit the directory holds is unknown.
    std::fs::remove_file(sandbox.path("app/Cargo.lock")).unwrap();
    fails(
        &mut sandbox.ship("app", &["check"]),
        101,
        "requires a lock file to be present first before it can be\nused against vendored \
         source code",
    );
}

/// Every `Cargo.lock` and `target` under `dir`.
fn written(dir: &std::path::Path, found: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        if name == "Cargo.lock" || name == "target" {
            found.push(entry.path());
        } else if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            written(&entry.path(), found);
        }
    }
}

/// `ship install --git`: the commit asked for is built where the cache
/// keeps it, without a thing written there, and what is installed already
/// is installed again only when it would be built another way.
#[test]
fn installs_from_git() {
    let sandbox = Sandbox::new("install-git");
    let (url, second) = tiny_repository(&sandbox.path("origin"));
    let root = sandbox.path("dest");
    let root_arg = root.to_str().unwrap();
    let run = || {
        let exe = format!("tiny{}", std::env::consts::EXE_SUFFIX);
        let out = std::process::Command::new(root.join("bin").join(exe)).output();
        String::from_utf8_lossy(&out.unwrap().stdout)
            .trim()
            .to_string()
    };
    let install = |more: &[&str]| {
        let mut args = vec!["install", "--git", &url, "--root", root_arg];
        args.extend_from_slice(more);
        // The repository is a directory of this machine: nothing else is
        // fetched.
        ok(sandbox.ship("", &args).env("CARGO_NET_OFFLINE", "false"))
    };

    let said = install(&["--tag", "v1"]);
    let label = format!("tiny v0.1.0 ({url}?tag=v1#");
    assert!(
        said.stderr.contains(&format!("  Installing {label}"))
            && said.stderr.contains(&format!("   Compiling {label}"))
            && said.stderr.contains("Finished `release` profile"),
        "{}",
        said.stderr
    );
    assert_eq!(run(), "one");
    let said = install(&["--tag", "v1"]);
    assert!(
        said.stderr.contains("is already installed"),
        "{}",
        said.stderr
    );

    // Another commit, with `--locked`: it has no lock file to hold to.
    let said = install(&["--rev", &second, "--locked"]);
    assert!(
        said.stderr
            .contains("warning: no Cargo.lock file published in tiny v0.2.0")
            && said.stderr.contains("   Replacing ")
            && said.stderr.contains("    Replaced package `tiny v0.1.0 ("),
        "{}",
        said.stderr
    );
    assert_eq!(run(), "two");

    // The same commit another way is another install; the same way is not.
    let said = install(&["--rev", &second, "--debug"]);
    assert!(
        said.stderr.contains("Finished `dev` profile"),
        "{}",
        said.stderr
    );
    let host = std::process::Command::new(common::rustc())
        .arg("-vV")
        .output()
        .unwrap();
    let host = String::from_utf8_lossy(&host.stdout).into_owned();
    let host = host
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .unwrap();
    let said = install(&[
        "--rev",
        &second,
        "--profile",
        "dev",
        "--target",
        host.trim(),
    ]);
    assert!(
        said.stderr.contains("is already installed"),
        "{}",
        said.stderr
    );
    // The compiler is recorded and not compared, as in cargo 1.101: what
    // another compiler installed is still installed.
    let record = root.join(".crates2.json");
    let text = std::fs::read_to_string(&record).unwrap();
    assert!(text.contains("\"rustc\":\"rustc 1."), "{text}");
    let other = text.replace("\"rustc\":\"rustc 1.", "\"rustc\":\"rustc 0.");
    std::fs::write(&record, &other).unwrap();
    let said = install(&["--rev", &second, "--debug"]);
    assert!(
        said.stderr.contains("is already installed"),
        "{}",
        said.stderr
    );
    assert_eq!(std::fs::read_to_string(&record).unwrap(), other);
    let said = install(&["--rev", &second, "--profile", "dev", "--features", "loud"]);
    assert!(said.stderr.contains("   Replacing "), "{}", said.stderr);

    // Nothing was written beside the sources.
    let mut found = Vec::new();
    written(&sandbox.root(), &mut found);
    assert!(found.is_empty(), "{found:?}");
}
