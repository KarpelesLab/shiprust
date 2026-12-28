//! `ship doc`, the documentation tests of `ship test` and
//! `--message-format json`, from end to end on a small workspace.

mod common;

use std::path::PathBuf;

use common::{Sandbox, fails, ok, rustc};

/// Whether the toolchain of the tests has a `rustdoc`.
fn rustdoc() -> bool {
    let file = format!("rustdoc{}", std::env::consts::EXE_SUFFIX);
    let there = rustc().with_file_name(file).is_file();
    if !there {
        eprintln!("skipped: the toolchain has no rustdoc");
    }
    there
}

/// The workspace of the other tests, with examples in the documentation
/// of `app`'s library.
fn workspace(tag: &str) -> Sandbox {
    let sandbox = Sandbox::new(tag);
    sandbox.workspace();
    sandbox.write(
        "ws/app/src/lib.rs",
        "//! An answer.\n\n/// The answer.\n///\n/// ```\n/// assert_eq!(app::answer(), 42);\n/// ```\n\
         pub fn answer() -> u32 {\n    num::n()\n}\n\n\
         /// Twice the answer.\n///\n/// ```\n/// assert_eq!(app::twice(), 84);\n/// ```\n\
         pub fn twice() -> u32 {\n    answer() * 2\n}\n",
    );
    sandbox
}

#[test]
fn documentation_tests_run_after_the_tests() {
    if !rustdoc() {
        return;
    }
    let sandbox = workspace("doctest");
    let ship = |args: &[&str]| {
        let mut cmd = sandbox.ship("ws", args);
        cmd.env_remove("RUSTDOCFLAGS")
            .env_remove("CARGO_ENCODED_RUSTDOCFLAGS");
        cmd
    };

    // After the tests, and of the libraries only.
    let said = ok(&mut ship(&["test"]));
    let tests = said.stderr.find("Running tests").expect("the tests");
    let docs = said.stderr.find("Doc-tests app").expect("the doc-tests");
    assert!(tests < docs, "{}", said.stderr);
    assert!(said.stderr.contains("Doc-tests num"), "{}", said.stderr);
    assert!(
        said.stdout.contains(" - answer (line 5) ... ok")
            && said.stdout.contains(" - twice (line "),
        "{}",
        said.stdout
    );

    // Alone, with a filter and arguments for the tests.
    let said = ok(&mut ship(&[
        "test",
        "--doc",
        "-p",
        "app",
        "twice",
        "--",
        "--test-threads",
        "1",
    ]));
    assert!(!said.stderr.contains("Running"), "{}", said.stderr);
    assert!(
        said.stdout
            .contains("test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out"),
        "{}",
        said.stdout
    );

    // Building only is not for them.
    let said = ok(&mut ship(&["test", "--no-run"]));
    assert!(!said.stderr.contains("Doc-tests"), "{}", said.stderr);
    fails(
        &mut ship(&["test", "--doc", "--no-run"]),
        101,
        "can't skip running doc tests with --no-run",
    );

    // A failure says how to see it again.
    let text = std::fs::read_to_string(sandbox.path("ws/app/src/lib.rs")).unwrap();
    sandbox.write("ws/app/src/lib.rs", &text.replace("84", "85"));
    let said = fails(
        &mut ship(&["test", "-p", "app"]),
        101,
        "error: doctest failed, to rerun pass `-p app --doc`",
    );
    assert!(said.stdout.contains(" - twice (line "), "{}", said.stdout);
}

#[test]
fn documentation_and_json_messages() {
    if !rustdoc() {
        return;
    }
    let sandbox = workspace("doc");
    let ship = |args: &[&str]| {
        let mut cmd = sandbox.ship("ws", args);
        cmd.env_remove("RUSTDOCFLAGS")
            .env_remove("CARGO_ENCODED_RUSTDOCFLAGS");
        cmd
    };

    // The workspace and what it depends on; nothing the second time.
    let said = ok(&mut ship(&["doc"]));
    for line in [" Documenting num v0.1.0 (", " Documenting app v0.1.0 ("] {
        assert!(said.stderr.contains(line), "{}", said.stderr);
    }
    let generated = said
        .stderr
        .lines()
        .find_map(|line| line.trim_start().strip_prefix("Generated "))
        .expect("a Generated line");
    let page = PathBuf::from(
        generated
            .strip_suffix(" and 1 other file")
            .expect(generated),
    );
    assert!(page.ends_with("doc/app/index.html"), "{generated}");
    assert!(page.is_file());
    assert!(page.with_file_name("fn.twice.html").is_file());
    let said = ok(&mut ship(&["doc"]));
    assert!(!said.stderr.contains("Documenting"), "{}", said.stderr);
    assert!(said.stderr.contains("Generated "), "{}", said.stderr);

    // The flags of the environment reach rustdoc, and one package alone
    // has its own page only.
    let said = ok(ship(&[
        "doc",
        "-v",
        "--no-deps",
        "-p",
        "app",
        "--document-private-items",
    ])
    .env("RUSTDOCFLAGS", "--cfg zed"));
    assert!(
        said.stderr
            .contains(" --document-private-items --cfg zed --crate-version 0.1.0"),
        "{}",
        said.stderr
    );
    assert!(!said.stderr.contains("Documenting num"), "{}", said.stderr);

    // What `clean --doc` removes is where the pages are.
    ok(&mut ship(&["clean", "--doc"]));
    assert!(!page.exists());

    // Cargo's messages on standard output, and nothing else there.
    let said = ok(&mut ship(&["build", "--message-format", "json"]));
    let lines: Vec<&str> = said.stdout.lines().collect();
    let count = |reason: &str| {
        let start = format!("{{\"reason\":\"{reason}\",");
        lines.iter().filter(|line| line.starts_with(&start)).count()
    };
    // Two libraries, a program and a build script, compiled and run.
    assert_eq!(count("compiler-artifact"), 4, "{}", said.stdout);
    assert_eq!(count("build-script-executed"), 1, "{}", said.stdout);
    assert_eq!(
        lines.last().copied(),
        Some("{\"reason\":\"build-finished\",\"success\":true}")
    );
    assert_eq!(lines.len(), 6, "{}", said.stdout);
    let program = lines
        .iter()
        .find(|line| line.contains("\"kind\":[\"bin\"]"))
        .expect("the program");
    assert!(
        program.contains("\"name\":\"app\"") && !program.contains("\"executable\":null"),
        "{program}"
    );

    // A diagnostic is a message; a failure ends the messages.
    sandbox.write(
        "ws/num/src/lib.rs",
        "pub fn n() -> u32 {\n    let x = 1;\n    42\n}\n",
    );
    let said = ok(&mut ship(&[
        "check",
        "--message-format",
        "json",
        "-p",
        "num",
    ]));
    let message = said
        .stdout
        .lines()
        .find(|line| line.starts_with("{\"reason\":\"compiler-message\","))
        .expect("a message");
    assert!(
        message.contains("\"message\":{\"rendered\":\"warning: unused variable: `x`"),
        "{message}"
    );
    assert!(!said.stderr.contains("unused variable"), "{}", said.stderr);
    sandbox.write("ws/num/src/lib.rs", "pub fn n() -> u32 {\n    nothing\n}\n");
    let said = fails(
        &mut ship(&[
            "check",
            "--message-format",
            "json-render-diagnostics",
            "-p",
            "num",
        ]),
        101,
        "cannot find value `nothing`",
    );
    assert!(!said.stdout.contains("compiler-message"), "{}", said.stdout);
    assert!(
        said.stdout
            .ends_with("{\"reason\":\"build-finished\",\"success\":false}\n"),
        "{}",
        said.stdout
    );
}

/// A stand-in browser: writes its arguments, one per line, to the file
/// `OPENED` names.
const BROWSER: &str = r#"
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::fs::write(std::env::var_os("OPENED").unwrap(), args.join("\n")).unwrap();
}
"#;

/// `ship doc --open` starts the program of `doc.browser`, else of
/// `BROWSER`, on the page; a program that cannot be started is a warning
/// below the line that says where the page is. Only stand-ins are
/// started: never a real browser.
#[test]
fn open_starts_the_chosen_program() {
    if !rustdoc() {
        return;
    }
    let sandbox = Sandbox::new("docopen");
    sandbox.package("p", "p", "");
    sandbox.write("p/src/lib.rs", "//! A page.\n");
    sandbox.write("browser.rs", BROWSER);
    let browser = sandbox.path(&format!("browser{}", std::env::consts::EXE_SUFFIX));
    let built = std::process::Command::new(rustc())
        .arg(sandbox.path("browser.rs"))
        .arg("-o")
        .arg(&browser)
        .current_dir(&sandbox.0)
        .status()
        .unwrap();
    assert!(built.success());
    let opened = sandbox.path("opened");
    let missing = sandbox.path("no-such-browser");
    let page = PathBuf::from("doc").join("p").join("index.html");
    let args = ["doc", "--open", "--target-dir", "t"];

    let said = ok(sandbox
        .ship("p", &args)
        .env("BROWSER", &browser)
        .env("OPENED", &opened));
    assert!(said.stderr.contains("     Opening "), "{}", said.stderr);
    let got = std::fs::read_to_string(&opened).unwrap();
    assert!(got.ends_with(page.to_str().unwrap()), "{got}");
    assert!(!got.contains('\n'), "{got}");

    // The configuration wins over the variable, and takes arguments.
    let key = format!(
        "doc.browser = ['{}', '--new-window']",
        browser.to_str().unwrap()
    );
    let mut with_config = vec!["--config", &key];
    with_config.extend_from_slice(&args);
    ok(sandbox
        .ship("p", &with_config)
        .env("BROWSER", &missing)
        .env("OPENED", &opened));
    let got = std::fs::read_to_string(&opened).unwrap();
    assert!(got.starts_with("--new-window\n"), "{got}");

    // A program that is not there: a warning, and the build is fine.
    let said = ok(sandbox.ship("p", &args).env("BROWSER", &missing));
    assert!(
        said.stderr.contains("     Opening ")
            && said.stderr.contains("warning: couldn't open docs with "),
        "{}",
        said.stderr
    );

    // No program chosen and none on this system (an empty PATH, so that
    // no real one is ever started).
    #[cfg(unix)]
    {
        std::fs::create_dir(sandbox.path("empty")).unwrap();
        let said = ok(sandbox
            .ship("p", &args)
            .env_remove("BROWSER")
            .env_remove("CARGO_DOC_BROWSER")
            .env("PATH", sandbox.path("empty")));
        assert!(
            said.stderr.contains("warning: couldn't open docs: `")
                && said.stderr.contains("help: open `")
                && said.stderr.contains("index.html` yourself"),
            "{}",
            said.stderr
        );
    }
}
