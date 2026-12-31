//! End to end: the places where `ship` used to differ from cargo in what
//! it says or writes, each checked against what cargo does.

mod common;

use common::{Sandbox, ok};

/// A path dependency that is new to the lock file is said to be added,
/// with its directory, and counts among the packages locked: cargo's
/// lines for a first resolution and for one after a dependency was added.
#[test]
fn local_packages_are_reported_when_the_lock_changes() {
    let sandbox = Sandbox::new("polish-lock");
    sandbox.package(
        "app",
        "app",
        "\n[dependencies]\none = { path = \"../one\" }\n",
    );
    sandbox.write("app/src/lib.rs", "");
    for name in ["one", "two"] {
        sandbox.package(name, name, "");
        sandbox.write(&format!("{name}/src/lib.rs"), "");
    }
    let said = ok(&mut sandbox.ship("app", &["tree"]));
    assert_eq!(
        said.stderr,
        "     Locking 1 package to highest compatible version\n"
    );
    sandbox.package(
        "app",
        "app",
        "\n[dependencies]\none = { path = \"../one\" }\ntwo = { path = \"../two\" }\n",
    );
    let said = ok(&mut sandbox.ship("app", &["tree"]));
    assert_eq!(
        said.stderr,
        format!(
            "     Locking 1 package to highest compatible version\n      \
             Adding two v0.1.0 ({})\n",
            shown(&sandbox.path("two"))
        )
    );
    let said = ok(&mut sandbox.ship("app", &["tree"]));
    assert_eq!(said.stderr, "");
}

/// `ship add` and `ship remove` write what cargo writes: LF for a CRLF
/// manifest, a one-key `[dependencies.x]` table as an inline one, an entry
/// for a table written with dotted keys; and removing a dependency takes
/// the profile overrides that name no dependency anymore, without a word
/// about the lock file.
#[test]
fn add_and_remove_write_what_cargo_writes() {
    let sandbox = Sandbox::new("polish-edit");
    for name in ["dep", "other"] {
        sandbox.package(name, name, "\n[features]\na = []\n");
        sandbox.write(&format!("{name}/src/lib.rs"), "");
    }
    let head = "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    let manifest = || std::fs::read_to_string(sandbox.path("app/Cargo.toml")).unwrap();
    sandbox.write("app/src/lib.rs", "");

    // CRLF in, LF out.
    let crlf = format!("{head}\n[dependencies]\ndep = {{ path = \"../dep\" }}\n");
    sandbox.write("app/Cargo.toml", &crlf.replace('\n', "\r\n"));
    ok(&mut sandbox.ship("app", &["add", "--path", "../other"]));
    assert_eq!(
        manifest(),
        format!("{crlf}other = {{ version = \"0.1.0\", path = \"../other\" }}\n")
    );

    // A table with a header and one key, and a comment that goes with it.
    sandbox.write(
        "app/Cargo.toml",
        &format!(
            "{head}\n# about dep\n[dependencies.dep]\npath = \"../dep\"\n\n[features]\nx = []\n"
        ),
    );
    ok(&mut sandbox.ship("app", &["add", "dep", "-F", "a"]));
    assert_eq!(
        manifest(),
        format!(
            "{head}\n[dependencies]\ndep= {{ path = \"../dep\", features = [\"a\"] }}\n\n\
             [features]\nx = []\n"
        )
    );

    // Dotted keys before any header.
    let dotted = "dependencies.dep = { path = \"../dep\" }\n";
    sandbox.write("app/Cargo.toml", &format!("{dotted}\n{head}"));
    ok(&mut sandbox.ship("app", &["add", "--path", "../other"]));
    assert_eq!(
        manifest(),
        format!(
            "{dotted}dependencies.other = {{ version = \"0.1.0\", path = \"../other\" }}\n\n{head}"
        )
    );

    // Removing: the overrides of what is gone go, the patch stays.
    let rest = "\n[profile.dev]\nopt-level = 1\n\n[profile.dev.package.dep]\nopt-level = 3\n\n\
                [profile.release]\n\n[profile.release.package.\"*\"]\nopt-level = 3\n\n\
                [profile.release.package.other]\nopt-level = 3\n\n\
                [patch.crates-io]\nother = { path = \"../other\" }\n";
    sandbox.write(
        "app/Cargo.toml",
        &format!(
            "{head}\n[dependencies]\ndep = {{ path = \"../dep\" }}\n\
             other = {{ path = \"../other\" }}\n{rest}"
        ),
    );
    let said = ok(&mut sandbox.ship("app", &["remove", "other"]));
    assert_eq!(said.stderr, "    Removing other from dependencies\n");
    assert_eq!(
        manifest(),
        format!(
            "{head}\n[dependencies]\ndep = {{ path = \"../dep\" }}\n\n[profile.dev]\nopt-level = 1\n\n\
             [profile.dev.package.dep]\nopt-level = 3\n\n[profile.release.package.\"*\"]\n\
             opt-level = 3\n\n[patch.crates-io]\nother = {{ path = \"../other\" }}\n"
        )
    );
}

/// An alias is looked up in the configuration the command runs with: the
/// directory of `-C`, `--config` and `CARGO_ALIAS_<NAME>`. As in cargo, it
/// wins over a short name (`b`) and loses to a command, with a warning.
#[test]
fn aliases_use_the_configuration_of_the_command() {
    let sandbox = Sandbox::new("polish-alias");
    sandbox.package("app", "app", "");
    sandbox.write("app/src/lib.rs", "");
    sandbox.write(
        "app/.cargo/config.toml",
        "[alias]\nwhere = \"locate-project --message-format plain\"\nb = \"where\"\n\
         tree = \"nonsense\"\n",
    );
    sandbox.write("elsewhere/x", "");
    let manifest = shown(&sandbox.path("app").join("Cargo.toml"));
    let found = |args: &[&str], cwd: &str| {
        let said = ok(&mut sandbox.ship(cwd, args));
        assert_eq!(said.stdout.trim_end(), manifest, "{args:?}");
    };
    found(&["-C", "../app", "where"], "elsewhere");
    found(&["b"], "app");
    let from_cli = "alias.there=\"locate-project --message-format plain\"";
    found(&["--config", from_cli, "there"], "app");
    found(
        &["-C", "../app", "--config", "alias.there=['where']", "there"],
        "elsewhere",
    );
    let said = ok(sandbox
        .ship("app", &["zz"])
        .env("CARGO_ALIAS_ZZ", "locate-project --message-format plain"));
    assert_eq!(said.stdout.trim_end(), manifest);
    // Not from where the command does not run.
    common::fails(
        &mut sandbox.ship("elsewhere", &["where"]),
        101,
        "no such command: `where`",
    );
    let said = ok(&mut sandbox.ship("app", &["tree"]));
    assert_eq!(
        said.stderr,
        "warning: user-defined alias `tree` is ignored, because it is shadowed by a built-in \
         command\n"
    );
}

/// `ship metadata` writes the `metadata` tables as cargo does, keys in
/// the order of the manifest, and `build_directory` from
/// `build.build-dir`.
#[test]
fn metadata_keeps_the_order_of_the_manifest() {
    let sandbox = Sandbox::new("polish-metadata");
    sandbox.write(
        "ws/Cargo.toml",
        "[workspace]\nmembers = [\"app\"]\nresolver = \"2\"\n\n[workspace.metadata]\nzeta = 1\n\
         alpha = { y = 1, x = [ { b = 1, a = 2 } ] }\n\n[workspace.metadata.mid]\nk = \"v\"\n",
    );
    sandbox.package(
        "ws/app",
        "app",
        "\n[package.metadata]\nzz = true\naa = 1.5\n\n[package.metadata.docs.rs]\n\
         features = [\"x\"]\nall = true\n\n[package.metadata.b]\nd = 2020-01-01\nc = 0x10\n",
    );
    sandbox.write("ws/app/src/lib.rs", "");
    let args = ["metadata", "--format-version", "1", "--no-deps"];
    let said = ok(&mut sandbox.ship("ws", &args));
    for expected in [
        "\"metadata\":{\"zz\":true,\"aa\":1.5,\"docs\":{\"rs\":{\"features\":[\"x\"],\"all\":true}},\
         \"b\":{\"d\":{\"$__toml_private_datetime\":\"2020-01-01\"},\"c\":16}}",
        "\"metadata\":{\"zeta\":1,\"alpha\":{\"y\":1,\"x\":[{\"b\":1,\"a\":2}]},\"mid\":{\"k\":\"v\"}}",
    ] {
        assert!(said.stdout.contains(expected), "{}", said.stdout);
    }
    // The value of `build_directory`, as JSON writes it.
    let built_in = |stdout: &str| {
        let key = "\"build_directory\":\"";
        let from = stdout.find(key).expect("no build_directory") + key.len();
        let value = &stdout[from..];
        value[..value.find('"').unwrap()].replace("\\\\", "\\")
    };
    sandbox.write("ws/.cargo/config.toml", "[build]\nbuild-dir = \"bd\"\n");
    let said = ok(&mut sandbox.ship("ws/app", &args));
    let expected = shown(&sandbox.path("ws").join("bd"));
    assert!(
        built_in(&said.stdout).ends_with(&expected),
        "{}",
        said.stdout
    );
    let said = ok(sandbox
        .ship("ws/app", &args)
        .env("CARGO_BUILD_BUILD_DIR", "{workspace-root}/out"));
    let expected = format!("{}/out", shown(&sandbox.path("ws")));
    assert!(
        built_in(&said.stdout).ends_with(&expected),
        "{}",
        said.stdout
    );
}

/// A path as `ship` prints it: the sandbox is a canonical path, which on
/// Windows carries the verbatim prefix (`\\?\`) that `ship`, like cargo,
/// leaves out of what it shows.
fn shown(path: &std::path::Path) -> String {
    let text = path.display().to_string();
    match text.strip_prefix(r"\\?\") {
        Some(rest) => rest.to_string(),
        None => text,
    }
}

/// The branch of a new repository is the `init.defaultBranch` of the
/// user's git configuration: `GIT_CONFIG_GLOBAL`, or the files of the
/// home directory, `~/.gitconfig` over `$XDG_CONFIG_HOME/git/config`.
#[test]
fn new_takes_the_branch_of_the_git_configuration() {
    let sandbox = Sandbox::new("polish-new");
    sandbox.write("gitconfig", "[init]\n\tdefaultBranch = trunk\n");
    sandbox.write(
        "home/.gitconfig",
        "[user]\n\tname = x\n[init]\ndefaultBranch = \"dev\"\n",
    );
    sandbox.write("xdg/git/config", "[init]\ndefaultBranch = other\n");
    sandbox.write("empty/x", "");
    let head = |name: &str| {
        let path = sandbox.path(name).join(".git").join("HEAD");
        std::fs::read_to_string(path).unwrap()
    };
    ok(&mut sandbox.ship("", &["new", "one", "--vcs", "git"]));
    assert_eq!(head("one"), "ref: refs/heads/trunk\n");
    // A file it includes, and one of the system, which comes first.
    sandbox.write("included", "[init]\ndefaultBranch = inner # yes\n");
    let include = "[init]\ndefaultBranch = outer\n[include]\npath = included\n";
    sandbox.write("including", include);
    let mut cmd = sandbox.ship("", &["new", "five", "--vcs", "git"]);
    ok(cmd.env("GIT_CONFIG_GLOBAL", sandbox.path("including")));
    assert_eq!(head("five"), "ref: refs/heads/inner\n");
    let system = |name: &str, global: &str| {
        let mut cmd = sandbox.ship("", &["new", name, "--vcs", "git"]);
        cmd.env_remove("GIT_CONFIG_NOSYSTEM")
            .env("GIT_CONFIG_SYSTEM", sandbox.path("included"))
            .env("GIT_CONFIG_GLOBAL", sandbox.path(global));
        ok(&mut cmd);
    };
    system("six", "missing");
    assert_eq!(head("six"), "ref: refs/heads/inner\n");
    system("seven", "gitconfig");
    assert_eq!(head("seven"), "ref: refs/heads/trunk\n");
    let at_home = |name: &str, home: &str, xdg: bool| {
        let mut cmd = sandbox.ship("", &["new", name, "--vcs", "git"]);
        cmd.env_remove("GIT_CONFIG_GLOBAL")
            .env_remove("XDG_CONFIG_HOME")
            .env("HOME", sandbox.path(home))
            .env("USERPROFILE", sandbox.path(home));
        if xdg {
            cmd.env("XDG_CONFIG_HOME", sandbox.path("xdg"));
        }
        ok(&mut cmd);
    };
    at_home("two", "home", true);
    assert_eq!(head("two"), "ref: refs/heads/dev\n");
    at_home("three", "empty", true);
    assert_eq!(head("three"), "ref: refs/heads/other\n");
    at_home("four", "empty", false);
    assert_eq!(head("four"), "ref: refs/heads/master\n");
}

/// `ship gc --all --max-age` is for the projects and the caches alike.
#[test]
fn gc_all_shares_its_limits_with_the_caches() {
    use std::time::{Duration, SystemTime};
    let sandbox = Sandbox::new("polish-gc");
    let download = "cargo-home/ship/registry/crates.io/crates/old-1.0.0.crate";
    sandbox.write(download, "x");
    let file = sandbox.path(download);
    let then = SystemTime::now() - Duration::from_secs(10 * 86400);
    let times = std::fs::FileTimes::new()
        .set_accessed(then)
        .set_modified(then);
    let open = std::fs::File::options().write(true).open(&file).unwrap();
    open.set_times(times).unwrap();
    drop(open);

    // Ten days are nothing to the default limit of the caches.
    ok(&mut sandbox.ship("", &["gc", "--all", "-q"]));
    assert!(file.exists());
    ok(&mut sandbox.ship("", &["gc", "--all", "-q", "--max-age", "1d"]));
    assert!(!file.exists());
}

/// `ship gc` in a project cleans its `build.build-dir` as well.
#[test]
fn gc_cleans_the_build_directory() {
    let sandbox = Sandbox::new("polish-gc-build-dir");
    sandbox.write(
        "p/Cargo.toml",
        "[package]\nname = \"p\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    sandbox.write("p/src/lib.rs", "");
    sandbox.write("p/.cargo/config.toml", "[build]\nbuild-dir = \"../bd\"\n");
    ok(&mut sandbox.ship("p", &["check"]));
    let units = sandbox.path("bd/debug/build");
    assert!(units.is_dir());
    ok(&mut sandbox.ship("p", &["gc"]));
    assert!(units.is_dir());
    ok(&mut sandbox.ship("p", &["gc", "--max-age", "0s"]));
    assert!(!units.exists());
    // Still a project that builds.
    ok(&mut sandbox.ship("p", &["check"]));
}
