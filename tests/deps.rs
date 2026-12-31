//! The commands about the dependency graph (`tree`, `metadata`, `pkgid`,
//! `locate-project`, `generate-lockfile`, `fetch`) and `[patch]`, from end
//! to end: the `ship` binary on small projects made here, offline.

mod common;

use common::{Sandbox, fails, ok};

/// `text` without the ` (directory)` after a package, which depends on
/// where the sandbox is.
fn without_paths(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let mut line = line.to_string();
        while let Some(start) = line.find(" (") {
            let Some(len) = line[start..].find(')') else {
                break;
            };
            let inside = &line[start + 2..start + len];
            if !inside.contains(['/', '\\']) {
                break;
            }
            line.replace_range(start..start + len + 1, "");
        }
        out.push_str(&line);
        out.push('\n');
    }
    out
}

/// A workspace of `app` (with features, a build dependency and a
/// dev-dependency) and `util`, and two packages named `gen` outside of it.
fn workspace(sandbox: &Sandbox) {
    sandbox.write(
        "ws/Cargo.toml",
        "[workspace]\nmembers = [\"app\", \"util\"]\nresolver = \"2\"\n\n\
         [workspace.metadata]\nanswer = 42\n",
    );
    sandbox.package(
        "ws/app",
        "app",
        "license = \"MIT\"\n\n[features]\ndefault = [\"fast\"]\nfast = [\"util/turbo\"]\n\n\
         [dependencies]\nutil = { path = \"../util\" }\n\n\
         [build-dependencies]\ngen = { path = \"../../gen\" }\n\n\
         [dev-dependencies]\nhelper = { path = \"../../helper\", package = \"gen\" }\n",
    );
    sandbox.write("ws/app/src/main.rs", "fn main() {}\n");
    sandbox.write("ws/app/build.rs", "fn main() {}\n");
    sandbox.package("ws/util", "util", "\n[features]\nturbo = []\n");
    sandbox.write("ws/util/src/lib.rs", "");
    sandbox.package("gen", "gen", "");
    sandbox.write("gen/src/lib.rs", "");
    sandbox.write(
        "helper/Cargo.toml",
        "[package]\nname = \"gen\"\nversion = \"0.2.0\"\nedition = \"2021\"\n",
    );
    sandbox.write("helper/src/lib.rs", "");
}

#[test]
fn the_graph_commands() {
    let sandbox = Sandbox::new("deps-graph");
    workspace(&sandbox);

    // `generate-lockfile` makes the lock file, and nothing else does more.
    assert!(!sandbox.path("ws/Cargo.lock").exists());
    ok(&mut sandbox.ship("ws", &["generate-lockfile"]));
    let lock = std::fs::read_to_string(sandbox.path("ws/Cargo.lock")).unwrap();
    assert!(
        lock.contains("name = \"gen\"\nversion = \"0.2.0\""),
        "{lock}"
    );
    ok(&mut sandbox.ship("ws", &["fetch", "--locked"]));

    let said = ok(&mut sandbox.ship("ws/app", &["tree"]));
    assert_eq!(
        without_paths(&said.stdout),
        "app v0.1.0\n\
         └── util v0.1.0\n\
         [build-dependencies]\n\
         └── gen v0.1.0\n\
         [dev-dependencies]\n\
         └── gen v0.2.0\n"
    );
    let said = ok(&mut sandbox.ship(
        "ws/app",
        &[
            "tree",
            "-e",
            "features,normal",
            "--charset",
            "ascii",
            "-f",
            "{p} [{f}]",
        ],
    ));
    assert_eq!(
        without_paths(&said.stdout),
        "app v0.1.0 [default,fast]\n\
         `-- util feature \"default\"\n    \
             `-- util v0.1.0 [turbo]\n"
    );
    let said = ok(&mut sandbox.ship(
        "ws",
        &[
            "tree",
            "--workspace",
            "-i",
            "gen@0.1.0",
            "--prefix",
            "depth",
        ],
    ));
    assert_eq!(without_paths(&said.stdout), "0gen v0.1.0\n1app v0.1.0\n");
    let said = ok(&mut sandbox.ship("ws", &["tree", "-d", "-e", "no-dev"]));
    assert!(said.stderr.contains("nothing to print"), "{}", said.stderr);
    fails(
        &mut sandbox.ship("ws", &["tree", "-p", "nope"]),
        101,
        "package ID specification `nope` did not match any packages",
    );
    fails(
        &mut sandbox.ship("ws", &["tree", "--target", "a", "--target", "b"]),
        101,
        "not supported yet",
    );

    // `metadata`: one JSON document, the workspace's own with `--no-deps`.
    let said = ok(&mut sandbox.ship("ws/app", &["metadata", "--format-version", "1"]));
    let json = &said.stdout;
    assert!(json.starts_with(
        "{\"packages\":[{\"name\":\"app\",\"version\":\"0.1.0\",\"id\":\"path+file://"
    ));
    for needle in [
        "\"license\":\"MIT\"",
        "\"features\":{\"default\":[\"fast\"],\"fast\":[\"util/turbo\"]}",
        "{\"name\":\"gen\",\"source\":null,\"req\":\"*\",\"kind\":\"dev\",\"rename\":\"helper\",",
        "\"kind\":[\"custom-build\"],\"crate_types\":[\"bin\"],\"name\":\"build-script-build\"",
        "{\"name\":\"util\",\"pkg\":\"path+file://",
        "\"dep_kinds\":[{\"kind\":\"build\",\"target\":null}]",
        "\"features\":[\"default\",\"fast\"]",
        "\"version\":1,",
        "\"metadata\":{\"answer\":42}}\n",
    ] {
        assert!(json.contains(needle), "{needle} is not in {json}");
    }
    assert_eq!(json.matches("\"manifest_path\"").count(), 4);
    let said = ok(&mut sandbox.ship("ws", &["metadata", "--format-version=1", "--no-deps"]));
    assert!(said.stdout.contains("\"resolve\":null,"), "{}", said.stdout);
    assert_eq!(said.stdout.matches("\"manifest_path\"").count(), 2);
    fails(
        &mut sandbox.ship("ws", &["metadata", "--format-version", "2"]),
        101,
        "invalid value '2' for '--format-version <VERSION>'",
    );

    // `pkgid` and `locate-project`.
    let said = ok(&mut sandbox.ship("ws/app", &["pkgid"]));
    assert!(said.stdout.starts_with("path+file://"), "{}", said.stdout);
    assert!(said.stdout.ends_with("/ws/app#0.1.0\n"), "{}", said.stdout);
    let said = ok(&mut sandbox.ship("ws/app", &["pkgid", "gen@0.2.0"]));
    assert!(
        said.stdout.ends_with("/helper#gen@0.2.0\n"),
        "{}",
        said.stdout
    );
    fails(
        &mut sandbox.ship("ws/app", &["pkgid", "gen"]),
        101,
        "specification `gen` is ambiguous",
    );
    let said = ok(&mut sandbox.ship(
        "ws/app",
        &["locate-project", "--workspace", "--message-format", "plain"],
    ));
    assert_eq!(
        said.stdout.trim_end(),
        common::shown(&sandbox.path("ws").join("Cargo.toml"))
    );
    let said = ok(&mut sandbox.ship("ws/app", &["locate-project"]));
    assert!(said.stdout.starts_with("{\"root\":\""), "{}", said.stdout);
    assert!(
        said.stdout.trim_end().ends_with("Cargo.toml\"}"),
        "{}",
        said.stdout
    );
}

#[test]
fn a_patch_of_the_lock_file_needs_no_registry() {
    let sandbox = Sandbox::new("deps-patch");
    sandbox.package(
        "app",
        "app",
        "\n[dependencies]\nfoo = \"1\"\n\n[patch.crates-io]\nfoo = { path = \"../foo\" }\n",
    );
    sandbox.write(
        "app/src/lib.rs",
        "pub fn two() -> u32 {\n    foo::one() + 1\n}\n",
    );
    sandbox.write(
        "foo/Cargo.toml",
        "[package]\nname = \"foo\"\nversion = \"1.0.3\"\nedition = \"2021\"\n",
    );
    sandbox.write("foo/src/lib.rs", "pub fn one() -> u32 {\n    1\n}\n");
    // The lock file a resolution with the registry at hand would write.
    let lock = "# This file is automatically @generated by Cargo.\n\
                # It is not intended for manual editing.\n\
                version = 4\n\n\
                [[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\n \"foo\",\n]\n\n\
                [[package]]\nname = \"foo\"\nversion = \"1.0.3\"\n";
    sandbox.write("app/Cargo.lock", lock);

    let said = ok(&mut sandbox.ship("app", &["tree", "--locked"]));
    assert_eq!(without_paths(&said.stdout), "app v0.1.0\n└── foo v1.0.3\n");
    ok(&mut sandbox.ship("app", &["build", "--locked"]));
    assert_eq!(
        std::fs::read_to_string(sandbox.path("app/Cargo.lock")).unwrap(),
        lock
    );

    // A patch nothing uses is warned about and recorded.
    sandbox.package(
        "app",
        "app",
        "\n[dependencies]\nfoo = \"1\"\n\n[patch.crates-io]\nfoo = { path = \"../foo\" }\n\
         bar = { path = \"../bar\" }\n",
    );
    sandbox.package("bar", "bar", "");
    sandbox.write("bar/src/lib.rs", "");
    let said = ok(&mut sandbox.ship("app", &["tree"]));
    assert!(
        said.stderr.contains("warning: patch `bar v0.1.0 (")
            && said.stderr.contains("was not used in the crate graph"),
        "{}",
        said.stderr
    );
    let now = std::fs::read_to_string(sandbox.path("app/Cargo.lock")).unwrap();
    assert_eq!(
        now,
        format!("{lock}\n[[patch.unused]]\nname = \"bar\"\nversion = \"0.1.0\"\n")
    );
    // `[replace]` is refused by name.
    sandbox.package(
        "app",
        "app",
        "\n[dependencies]\nfoo = \"1\"\n\n[replace]\n\"foo:1.0.3\" = { path = \"../foo\" }\n",
    );
    fails(
        &mut sandbox.ship("app", &["tree"]),
        101,
        "`[replace]` sections are not supported yet",
    );
}

#[test]
fn aliases_of_the_configuration() {
    let sandbox = Sandbox::new("deps-alias");
    sandbox.package("app", "app", "");
    sandbox.write("app/src/lib.rs", "");
    sandbox.write(
        "app/.cargo/config.toml",
        "[alias]\nwhere = \"locate-project --message-format plain\"\n\
         ids = [\"pkgid\", \"--offline\"]\nmine = \"where --workspace\"\n\
         build = \"nonsense\"\nround = \"about\"\nabout = \"round\"\n",
    );
    let manifest = common::shown(&sandbox.path("app").join("Cargo.toml"));
    let said = ok(&mut sandbox.ship("app", &["where"]));
    assert_eq!(said.stdout.trim_end(), manifest);
    // An alias of an alias, with the arguments that follow.
    let said = ok(&mut sandbox.ship("app", &["-q", "mine", "--offline"]));
    assert_eq!(said.stdout.trim_end(), manifest);
    let said = ok(&mut sandbox.ship("app", &["ids"]));
    assert!(said.stdout.ends_with("/app#0.1.0\n"), "{}", said.stdout);
    // A command is not replaced by an alias of its name.
    ok(&mut sandbox.ship("app", &["build", "--offline"]));
    fails(
        &mut sandbox.ship("app", &["round"]),
        101,
        "alias round has unresolvable recursive definition: round -> about -> round",
    );
    fails(
        &mut sandbox.ship("app", &["nope"]),
        101,
        "no such command: `nope`",
    );
}

/// The credential helpers of the user's git configuration are asked when a
/// server wants a password.
#[cfg(unix)]
#[test]
fn a_git_server_gets_the_password_of_a_credential_helper() {
    use std::io::{Read, Write};
    let sandbox = Sandbox::new("deps-login");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    // It says 404 to who has the password, `me:secret`.
    let server = std::thread::spawn(move || {
        let mut answers = Vec::new();
        for stream in listener.incoming().take(2) {
            let mut stream = stream.unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap() == 1 {
                head.push(byte[0]);
            }
            let known = String::from_utf8(head)
                .unwrap()
                .contains("Basic bWU6c2VjcmV0");
            let status = if known { 404 } else { 401 };
            let answer = format!(
                "HTTP/1.1 {status} No\r\nWWW-Authenticate: Basic realm=\"x\"\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(answer.as_bytes()).unwrap();
            answers.push(status);
        }
        answers
    });
    let helper = "!f() { echo username=me; echo password=secret; }; f";
    sandbox.write(
        "gitconfig",
        &format!("[credential \"{url}\"]\n\thelper = \"{helper}\"\n"),
    );
    let dependency = format!("[dependencies]\nx = {{ git = \"{url}/x\" }}\n");
    sandbox.package("app", "app", &dependency);
    let mut build = sandbox.ship("app", &["build"]);
    build
        .env("CARGO_NET_OFFLINE", "false")
        .env_remove("http_proxy");
    fails(&mut build, 101, "HTTP 404");
    assert_eq!(server.join().unwrap(), [401, 404]);
}

/// Runs git in `dir` for a test that needs a repository made by it.
#[cfg(unix)]
fn git(sandbox: &Sandbox, dir: &str, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(["-c", "init.defaultBranch=main"])
        .args(["-c", "protocol.file.allow=always"])
        .args(args)
        .current_dir(sandbox.path(dir))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A dependency over SSH, with a submodule named in the short form: the
/// user's `ssh` is run, and a stand-in for it runs git's own server.
#[cfg(unix)]
#[test]
fn a_dependency_over_ssh() {
    let sandbox = Sandbox::new("deps-ssh");
    let home = sandbox.path("srv").display().to_string();
    // What the server runs, in the home directory of the user there.
    sandbox.write(
        "ssh.sh",
        &format!(
            "echo \"$*\" >> '{0}/log'\ncase \"$*\" in *refused*) echo denied >&2; exit 255;; esac\n\
             for last; do :; done\ncd '{0}' && eval \"$last\"\n",
            home
        ),
    );
    for repo in ["inner", "it's"] {
        sandbox.package(&format!("srv/{repo}"), "dep", "");
        sandbox.write(
            &format!("srv/{repo}/src/lib.rs"),
            "include!(\"../sub/n.rs\");\n",
        );
        sandbox.write(&format!("srv/{repo}/n.rs"), "pub const N: u32 = 7;\n");
        git(&sandbox, &format!("srv/{repo}"), &["init", "-q"]);
        git(&sandbox, &format!("srv/{repo}"), &["add", "."]);
    }
    git(&sandbox, "srv/inner", &["commit", "-qm", "one"]);
    let repo = "srv/it's";
    git(
        &sandbox,
        repo,
        &["submodule", "add", "-q", "../inner", "sub"],
    );
    git(
        &sandbox,
        repo,
        &[
            "config",
            "-f",
            ".gitmodules",
            "submodule.sub.url",
            "me@host:inner",
        ],
    );
    git(&sandbox, repo, &["add", "."]);
    git(&sandbox, repo, &["commit", "-qm", "two"]);
    let head = git(&sandbox, repo, &["rev-parse", "HEAD"]);

    let url = format!("ssh://me@host:2222{home}/it's");
    sandbox.package(
        "app",
        "app",
        &format!("[dependencies]\ndep = {{ git = \"{url}\" }}\n"),
    );
    sandbox.write(
        "app/src/main.rs",
        "fn main() { println!(\"{}\", dep::N); }\n",
    );
    let ssh = format!("sh '{}'", sandbox.path("ssh.sh").display());
    let run = |args: &[&str], offline: &str| {
        let mut cmd = sandbox.ship("app", args);
        cmd.env("CARGO_NET_OFFLINE", offline)
            .env("GIT_SSH_COMMAND", &ssh);
        cmd
    };
    let said = ok(&mut run(&["run"], "false"));
    assert_eq!(said.stdout, "7\n");
    let lock = std::fs::read_to_string(sandbox.path("app/Cargo.lock")).unwrap();
    assert!(lock.contains(&format!("#{head}\"")), "{lock}");
    let log = std::fs::read_to_string(sandbox.path("srv/log")).unwrap();
    let mut asked: Vec<&str> = log.lines().collect();
    asked.dedup();
    assert_eq!(
        asked,
        [
            format!("-p 2222 me@host git-upload-pack '{home}/it'\\''s'"),
            "me@host git-upload-pack 'inner'".to_string(),
        ]
    );
    // Locked: nothing is asked again.
    ok(&mut run(&["build", "--offline"], "true"));

    // The program of the git configuration; and what ssh refuses.
    sandbox.write("gitconfig", &format!("[core]\n\tsshCommand = {ssh}\n"));
    let refused = |url: &str| {
        let dependency = format!("[dependencies]\nx = {{ git = \"{url}\" }}\n");
        sandbox.package("other", "other", &dependency);
        sandbox.write("other/src/lib.rs", "");
        let mut cmd = sandbox.ship("other", &["check"]);
        cmd.env("CARGO_NET_OFFLINE", "false");
        cmd
    };
    let said = fails(
        &mut refused("ssh://refused/x"),
        101,
        "`ssh refused` gave no repository (exit status: 255): its message is above",
    );
    assert!(said.stderr.contains("denied\n"), "{}", said.stderr);
    fails(
        &mut refused("git@host:a/b.git"),
        101,
        "invalid url `git@host:a/b.git`: relative URL without a base; try using \
         `ssh://git@host/a/b.git` instead",
    );
}
