//! `ship package`, and the commands that talk to a registry's web API,
//! against a registry served by the test itself on the loopback
//! interface: nothing here reaches any other host.

mod common;

use common::{Sandbox, fails, ok};
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

/// In a git repository: what is tracked, and what git does not ignore, by
/// all of its rules (the user's excludes file, nested `.gitignore` files,
/// patterns for directories). An `include` list asks git nothing.
#[test]
fn package_lists_what_git_does_not_ignore() {
    let sandbox = Sandbox::new("package-git");
    let manifest = "[package]\nname = \"p\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    sandbox.write("repo/p/Cargo.toml", manifest);
    let files = [
        "src/lib.rs",
        ".hidden",
        "x.log",
        "x.mine",
        "a/x.log",
        "a/b/c/f",
        "a/local.txt",
        "local.txt",
        "dir/tracked",
        "dir/other",
        "target/t",
    ];
    for file in files {
        sandbox.write(&format!("repo/p/{file}"), "\n");
    }
    sandbox.write("repo/.gitignore", "*.log\ndir/\n");
    sandbox.write("repo/p/a/.gitignore", "/b/c/\nlocal.txt\n!x.log\n");
    sandbox.write("my-ignore", "*.mine\n");
    let excludes = sandbox.path("my-ignore").display().to_string();
    let excludes = excludes.replace('\\', "/");
    sandbox.write(
        "gitconfig",
        &format!("[core]\n\texcludesFile = \"{excludes}\"\n"),
    );
    let repo = puregit::Repository::init(sandbox.path("repo")).unwrap();
    for file in ["p/Cargo.toml", "p/src/lib.rs", "p/dir/tracked"] {
        repo.add_path(file).unwrap();
    }
    let list = |sandbox: &Sandbox| {
        ok(&mut sandbox.ship("repo/p", &["package", "--list", "--allow-dirty"])).stdout
    };
    let listed = list(&sandbox);
    let expected = ".hidden\nCargo.lock\nCargo.toml\nCargo.toml.orig\na/.gitignore\na/x.log\n\
                    dir/tracked\nlocal.txt\nsrc/lib.rs\n";
    let listed: String = listed
        .lines()
        .filter(|line| *line != ".cargo_vcs_info.json")
        .map(|line| format!("{line}\n"))
        .collect();
    assert_eq!(listed, expected);

    let include = "include = [\"/src\", \"*.log\", \".hidden\", \"dir\", \"!dir/tracked\"]\n";
    sandbox.write("repo/p/Cargo.toml", &format!("{manifest}{include}"));
    let listed = list(&sandbox);
    for (file, there) in [
        (".hidden", true),
        ("a/x.log", true),
        ("x.log", true),
        ("dir/other", true),
        ("dir/tracked", false),
        ("a/.gitignore", false),
    ] {
        assert_eq!(listed.lines().any(|line| line == file), there, "{file}");
    }
    // Which is then not what the last commit has.
    let said = fails(&mut sandbox.ship("repo/p", &["package"]), 101, "x.log");
    assert!(said.stderr.contains("not yet committed"), "{}", said.stderr);
}

/// The archive is unpacked and built: what is unpacked is what cargo
/// would have packaged.
#[test]
fn package_writes_and_verifies_the_archive() {
    let sandbox = Sandbox::new("package");
    let manifest = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
                    description = \"a demo\"\nlicense = \"MIT\"\nexclude = [\"notes/*\"]\n";
    sandbox.write("demo/Cargo.toml", manifest);
    sandbox.write("demo/src/main.rs", "fn main() {}\n");
    sandbox.write("demo/notes/todo.txt", "later\n");
    sandbox.write("demo/.hidden", "not packaged without git\n");

    let listed = ok(&mut sandbox.ship("demo", &["package", "--list"]));
    assert_eq!(
        listed.stdout,
        "Cargo.lock\nCargo.toml\nCargo.toml.orig\nsrc/main.rs\n"
    );

    let target = sandbox.path("out");
    let said = ok(&mut sandbox.ship(
        "demo",
        &["package", "--target-dir", target.to_str().unwrap()],
    ));
    for line in [
        "warning: manifest has no documentation, homepage or repository",
        "Packaging demo v0.1.0",
        "Packaged 4 files, ",
        "Verifying demo v0.1.0",
    ] {
        assert!(said.stderr.contains(line), "{line}:\n{}", said.stderr);
    }
    let krate = fs::read(target.join("package/demo-0.1.0.crate")).unwrap();
    // gzip, with the name of the file in its header, as cargo's.
    assert_eq!(krate[..4], [0x1f, 0x8b, 8, 8]);
    assert_eq!(&krate[10..27], b"demo-0.1.0.crate\0");

    // What the verification unpacked from it.
    let unpacked = target.join("package/demo-0.1.0");
    let read = |name: &str| fs::read_to_string(unpacked.join(name)).unwrap();
    assert_eq!(read("Cargo.toml.orig"), manifest);
    let rewritten = read("Cargo.toml");
    assert!(
        rewritten.ends_with(
            "[package]\nedition = \"2021\"\nname = \"demo\"\nversion = \"0.1.0\"\n\
             build = false\nexclude = [\"notes/*\"]\nautolib = false\nautobins = false\n\
             autoexamples = false\nautotests = false\nautobenches = false\n\
             description = \"a demo\"\nreadme = false\nlicense = \"MIT\"\n\n\
             [[bin]]\nname = \"demo\"\npath = \"src/main.rs\"\n"
        ),
        "{rewritten}"
    );
    assert!(read("Cargo.lock").contains("name = \"demo\""));
    assert!(!unpacked.join("notes").exists());
    assert!(!unpacked.join(".hidden").exists());

    // A package that does not build is not a package.
    sandbox.write("demo/src/main.rs", "fn main() { nothing() }\n");
    fails(
        &mut sandbox.ship(
            "demo",
            &["package", "--target-dir", target.to_str().unwrap()],
        ),
        101,
        "failed to verify package tarball",
    );
}

/// One request a [`Registry`] received.
struct Request {
    method: String,
    path: String,
    /// The header lines, in lower case.
    headers: Vec<String>,
    body: Vec<u8>,
}

/// A registry on the loopback interface: a sparse index that has what was
/// published to it, and a web API that agrees to everything.
struct Registry {
    url: String,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl Registry {
    fn start() -> Registry {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (shared, base) = (requests.clone(), url.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (shared, base) = (shared.clone(), base.clone());
                std::thread::spawn(move || serve(stream, &shared, &base));
            }
        });
        Registry { url, requests }
    }

    /// The requests for the web API, as `METHOD path`.
    fn api_calls(&self) -> Vec<String> {
        let requests = self.requests.lock().unwrap();
        requests
            .iter()
            .filter(|request| request.path.starts_with("/api/"))
            .map(|request| format!("{} {}", request.method, request.path))
            .collect()
    }
}

fn serve(mut stream: TcpStream, requests: &Mutex<Vec<Request>>, base: &str) {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => return,
        }
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let mut lines = head.lines();
    let mut first = lines.next().unwrap_or("").split(' ');
    let method = first.next().unwrap_or("").to_string();
    let path = first.next().unwrap_or("").to_string();
    let headers: Vec<String> = lines
        .filter(|line| !line.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    let length = headers
        .iter()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    if stream.read_exact(&mut body).is_err() {
        return;
    }
    let (status, answer) = {
        let mut requests = requests.lock().unwrap();
        let published = requests
            .iter()
            .any(|request| request.path == "/api/v1/crates/new");
        let answer = match (method.as_str(), path.as_str()) {
            ("GET", "/config.json") => {
                (200, format!("{{\"dl\":\"{base}/dl\",\"api\":\"{base}\"}}"))
            }
            ("GET", "/de/mo/demo") if published => (
                200,
                format!(
                    "{{\"name\":\"demo\",\"vers\":\"0.1.0\",\"deps\":[],\"cksum\":\"{}\",\
                     \"features\":{{}},\"yanked\":false}}\n",
                    "0".repeat(64)
                ),
            ),
            ("PUT", "/api/v1/crates/new") => (200, "{\"warnings\":{}}".to_string()),
            ("DELETE", "/api/v1/crates/demo/0.1.0/yank") => (200, "{\"ok\":true}".to_string()),
            ("GET", "/api/v1/crates/demo/owners") => (
                200,
                "{\"users\":[{\"id\":1,\"login\":\"alice\",\"name\":\"Alice A\"}]}".to_string(),
            ),
            ("PUT", "/api/v1/crates/demo/owners") => {
                (403, "{\"errors\":[{\"detail\":\"not yours\"}]}".to_string())
            }
            ("GET", path) if path.starts_with("/api/v1/crates?") => (
                200,
                "{\"crates\":[{\"name\":\"demo\",\"max_version\":\"0.1.0\",\
                 \"description\":\"a\\ndemo\"},{\"name\":\"demonstration\",\
                 \"max_version\":\"2.0.0\",\"description\":null}],\"meta\":{\"total\":12}}"
                    .to_string(),
            ),
            _ => (404, String::new()),
        };
        requests.push(Request {
            method,
            path,
            headers,
            body,
        });
        answer
    };
    let _ = stream.write_all(
        format!(
            "HTTP/1.1 {status} Whatever\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
            answer.len()
        )
        .as_bytes(),
    );
}

/// `ship <args>` for the registry `loop`, which the environment names.
fn ship(sandbox: &Sandbox, registry: &Registry, args: &[&str]) -> Command {
    let mut cmd = sandbox.ship("demo", args);
    cmd.env("CARGO_NET_OFFLINE", "false")
        .env(
            "CARGO_REGISTRIES_LOOP_INDEX",
            format!("sparse+{}/", registry.url),
        )
        .env_remove("CARGO_REGISTRIES_LOOP_TOKEN")
        .env_remove("CARGO_REGISTRY_TOKEN");
    cmd
}

#[test]
fn login_publish_yank_owner_and_search() {
    const TOKEN: &str = "a-token-for-the-test";
    let sandbox = Sandbox::new("publish");
    let registry = Registry::start();
    sandbox.package(
        "demo",
        "demo",
        "description = \"a demo\"\nlicense = \"MIT\"\nrepository = \"https://example.com/demo\"\n",
    );
    sandbox.write("demo/src/lib.rs", "");
    let target = sandbox.path("out");
    let target = target.to_str().unwrap();
    let publish = [
        "publish",
        "--registry",
        "loop",
        "--no-verify",
        "--target-dir",
        target,
    ];

    // Without a token nothing is uploaded; a dry run needs none.
    fails(
        &mut ship(&sandbox, &registry, &publish),
        101,
        "no token found for `loop`",
    );
    let said = ok(ship(&sandbox, &registry, &publish).arg("--dry-run"));
    assert!(
        said.stderr.contains("aborting upload due to dry run"),
        "{}",
        said.stderr
    );
    assert!(registry.api_calls().is_empty());

    // The token goes from standard input into the credentials file, and
    // is not shown.
    let mut login = ship(&sandbox, &registry, &["login", "--registry", "loop"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = login.stdin.take().unwrap();
    stdin.write_all(format!("{TOKEN}\n").as_bytes()).unwrap();
    drop(stdin);
    let output = login.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{said}");
    assert!(said.contains("Login token for `loop` saved"), "{said}");
    assert!(said.contains("/me below"), "{said}");
    assert!(!said.contains(TOKEN), "{said}");
    let credentials = sandbox.path("cargo-home/credentials.toml");
    assert_eq!(
        fs::read_to_string(&credentials).unwrap(),
        format!("[registries.loop]\ntoken = \"{TOKEN}\"\n")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&credentials).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // The upload, in cargo's framing, and the wait for the index.
    let said = ok(&mut ship(&sandbox, &registry, &publish));
    for line in [
        "Uploading demo v0.1.0",
        "Uploaded demo v0.1.0 to registry `loop`",
        "Published demo v0.1.0 at registry `loop`",
    ] {
        assert!(said.stderr.contains(line), "{line}:\n{}", said.stderr);
    }
    assert!(!said.stderr.contains(TOKEN));
    {
        let requests = registry.requests.lock().unwrap();
        let put = requests
            .iter()
            .find(|request| request.path == "/api/v1/crates/new")
            .unwrap();
        assert_eq!(put.method, "PUT");
        for header in [
            format!("authorization: {TOKEN}"),
            "accept: application/json".to_string(),
            "content-type: application/octet-stream".to_string(),
        ] {
            assert!(put.headers.contains(&header), "{header}: {:?}", put.headers);
        }
        let agent = put
            .headers
            .iter()
            .find(|line| line.starts_with("user-agent:"));
        assert!(agent.is_some_and(|line| line.starts_with("user-agent: ship/")));
        let length =
            |at: usize| u32::from_le_bytes(put.body[at..at + 4].try_into().unwrap()) as usize;
        let json = length(0);
        assert_eq!(
            String::from_utf8_lossy(&put.body[4..4 + json]),
            "{\"name\":\"demo\",\"vers\":\"0.1.0\",\"deps\":[],\"features\":{},\"authors\":[],\
             \"description\":\"a demo\",\"documentation\":null,\"homepage\":null,\
             \"readme\":null,\"readme_file\":null,\"keywords\":[],\"categories\":[],\
             \"license\":\"MIT\",\"license_file\":null,\
             \"repository\":\"https://example.com/demo\",\"badges\":{},\"links\":null,\
             \"rust_version\":null}"
        );
        let krate = &put.body[8 + json..];
        assert_eq!(length(4 + json), krate.len());
        let written = fs::read(sandbox.path("out/package/demo-0.1.0.crate")).unwrap();
        assert_eq!(krate, written);
        // Only the API is given the token.
        for request in requests.iter() {
            let sent = request
                .headers
                .iter()
                .any(|line| line.starts_with("authorization:"));
            assert_eq!(sent, request.path.starts_with("/api/"), "{}", request.path);
        }
    }

    // It is there now.
    fails(
        &mut ship(&sandbox, &registry, &publish),
        101,
        "crate demo@0.1.0 already exists on `loop` index",
    );

    let said = ok(&mut ship(
        &sandbox,
        &registry,
        &["yank", "--registry", "loop", "--version", "0.1.0"],
    ));
    assert!(said.stderr.contains("Yank demo@0.1.0"), "{}", said.stderr);
    let said = ok(&mut ship(
        &sandbox,
        &registry,
        &["owner", "--registry", "loop", "--list"],
    ));
    assert_eq!(said.stdout, "alice (Alice A)\n");
    // What the registry refuses is said as the registry says it.
    fails(
        &mut ship(
            &sandbox,
            &registry,
            &["owner", "--registry", "loop", "--add", "bob"],
        ),
        101,
        "the remote server responded with an error (status 403 Forbidden): not yours",
    );
    let said = ok(&mut ship(
        &sandbox,
        &registry,
        &["search", "--registry", "loop", "de", "mo", "--limit", "2"],
    ));
    assert_eq!(
        said.stdout,
        "demo = \"0.1.0\"             # a demo\ndemonstration = \"2.0.0\"\n\
         ... and 10 crates more (use --limit N to see more)\n"
    );
    assert!(
        said.stderr
            .contains("note: to learn more about a package, run `ship info <name>`\n"),
        "{}",
        said.stderr
    );
    let calls = registry.api_calls();
    assert_eq!(
        calls[1..],
        [
            "DELETE /api/v1/crates/demo/0.1.0/yank",
            "GET /api/v1/crates/demo/owners",
            "PUT /api/v1/crates/demo/owners",
            "GET /api/v1/crates?q=de%2Bmo&per_page=2",
        ],
        "{calls:?}"
    );

    // Logged out, the token is gone.
    let said = ok(&mut ship(
        &sandbox,
        &registry,
        &["logout", "--registry", "loop"],
    ));
    assert!(
        said.stderr
            .contains("token for `loop` has been removed from local storage"),
        "{}",
        said.stderr
    );
    assert!(!fs::read_to_string(&credentials).unwrap().contains(TOKEN));
    fails(
        &mut ship(
            &sandbox,
            &registry,
            &["yank", "--registry", "loop", "--version", "0.1.0"],
        ),
        101,
        "no token found for `loop`",
    );
}

/// `ship info` prints what `cargo info` 1.101 printed of the same
/// packages; `ship config get` what `cargo config get` did; and the
/// commands cargo deprecated are refused with what to use.
#[test]
fn info_and_config_get() {
    let sandbox = Sandbox::new("info");
    let registry = common::registry::Loopback::start();
    for version in ["0.1.0", "0.2.0"] {
        let manifest = format!(
            "[package]\nname = \"featy\"\nversion = \"{version}\"\nedition = \"2021\"\n\
             description = \"a crate with features\\n\"\nlicense = \"MIT OR Apache-2.0\"\n\
             keywords = [\"one\", \"two\"]\nrust-version = \"1.70\"\n\
             repository = \"https://example.invalid/repo\"\n\n\
             [features]\ndefault = [\"std\"]\nstd = [\"alloc\"]\nalloc = []\nzeta = [\"std\"]\n"
        );
        sandbox.write("featy/Cargo.toml", &manifest);
        sandbox.write("featy/src/lib.rs", "");
        registry.publish(&sandbox, "featy", "featy", version, "");
    }
    sandbox.package("app", "app", "");
    sandbox.write("app/src/lib.rs", "");
    sandbox.write(
        "app/.cargo/config.toml",
        &format!(
            "[registries.loop]\nindex = \"{}\"\n\n[build]\njobs = 2\n",
            registry.index()
        ),
    );
    let ship = |args: &[&str]| {
        let mut cmd = sandbox.ship("app", args);
        cmd.env("CARGO_NET_OFFLINE", "false");
        cmd
    };

    let said = ok(&mut ship(&["info", "featy", "--registry", "loop"]));
    assert_eq!(
        said.stdout,
        "featy #one #two\na crate with features\nversion: 0.2.0 (from registry `loop`)\n\
         license: MIT OR Apache-2.0\nrust-version: 1.70\n\
         repository: https://example.invalid/repo\nfeatures:\n \
         +default = [std]\n  alloc   = []\n  std     = [alloc]\n  zeta    = [std]\n"
    );
    for line in [
        "    Updating `loop` index\n",
        "  Downloaded featy v0.2.0 (registry `loop`)\n",
    ] {
        assert!(said.stderr.contains(line), "{line:?}\n{}", said.stderr);
    }
    let said = ok(&mut ship(&["info", "featy@0.1", "--registry", "loop"]));
    assert!(
        said.stdout
            .contains("\nversion: 0.1.0 (latest 0.2.0 from registry `loop`)\n"),
        "{}",
        said.stdout
    );
    // A package of the workspace is read where it is.
    let said = ok(&mut ship(&["info", "app"]));
    assert_eq!(
        said.stdout,
        "app\nversion: 0.1.0 (from ./)\nlicense: unknown\nrust-version: unknown\n"
    );
    // So is a dependency that comes from a directory, once the lock file
    // has it. `-v` lists the dependencies: `+` for the ones always there,
    // then what `default` turns on (as cargo sees it: `dep?/feature`
    // counts and `dep/feature` does not), then the rest.
    sandbox.write(
        "outside/Cargo.toml",
        "[package]\nname = \"outside\"\nversion = \"0.3.0\"\nedition = \"2021\"\n\
         [dependencies]\nzed = \"1\"\nren = { package = \"base\", version = \">=1,<2\" }\n\
         on = { version = \"1\", optional = true }\nweak = { version = \"1\", optional = true }\n\
         strong = { version = \"1\", optional = true }\n[dev-dependencies]\nx = \"1\"\n\
         [build-dependencies]\nhelper = \"=1.0.0\"\n[features]\n\
         default = [\"dep:on\", \"weak?/f\", \"strong/f\"]\n",
    );
    sandbox.write("outside/src/lib.rs", "");
    sandbox.package(
        "uses",
        "uses",
        "[dependencies]\nouter = { path = \"../outer\" }\n",
    );
    sandbox.write("uses/src/lib.rs", "");
    sandbox.package("outer", "outer", "[features]\ndefault = []\nextra = []\n");
    sandbox.write("outer/src/lib.rs", "");
    ok(&mut sandbox.ship("uses", &["generate-lockfile"]));
    let said = ok(&mut sandbox.ship("uses", &["info", "outer"]));
    assert_eq!(
        said.stdout,
        "outer\nversion: 0.1.0 (from ./../outer)\nlicense: unknown\nrust-version: unknown\n\
         features:\n +default = []\n  extra   = []\n"
    );
    assert_eq!(
        said.stderr,
        "note: to see how you depend on outer, run `ship tree --invert outer@0.1.0`\n"
    );
    let said = ok(&mut sandbox.ship("outside", &["info", "outside", "-v"]));
    assert!(
        said.stdout.ends_with(
            "dependencies:\n +base@>=1, <2\n +zed@1\n  on@1\n  weak@1\n  strong@1\n\
             build-dependencies:\n +helper@=1.0.0\n"
        ),
        "{}",
        said.stdout
    );
    fails(
        &mut ship(&["info", "nosuch", "--registry", "loop"]),
        101,
        &format!("could not find `nosuch` in registry `{}`", registry.index()),
    );

    let said = ok(&mut ship(&["config", "get", "registries"]));
    assert_eq!(
        said.stdout,
        format!("registries.loop.index = \"{}\"\n", registry.index())
    );
    let said = ok(&mut ship(&["config", "get", "--format", "json", "build"]));
    assert_eq!(said.stdout, "{\"build\":{\"jobs\":2}}\n");
    let said = ok(&mut ship(&["config", "get", "--merged", "no", "build"]));
    assert!(
        said.stdout.starts_with("# ") && said.stdout.ends_with("config.toml\nbuild.jobs = 2\n\n"),
        "{}",
        said.stdout
    );
    let said =
        ok(ship(&["config", "get", "--show-origin", "build.jobs"]).env("CARGO_BUILD_JOBS", "9"));
    assert_eq!(
        said.stdout,
        "build.jobs = 9 # environment variable `CARGO_BUILD_JOBS`\n"
    );
    fails(
        &mut ship(&["config", "get", "nosuch"]),
        101,
        "error: config value `nosuch` is not set",
    );

    // A registry that stands for crates.io is named, as cargo names it.
    sandbox.package("mir", "mir", "\n[dependencies]\nfeaty = \"0.2\"\n");
    sandbox.write("mir/src/lib.rs", "");
    sandbox.write(
        "mir/.cargo/config.toml",
        &format!(
            "[source.crates-io]\nreplace-with = \"mirror\"\n\n\
             [source.mirror]\nregistry = \"{}\"\n",
            registry.index()
        ),
    );
    let said = ok(sandbox
        .ship("mir", &["generate-lockfile"])
        .env("CARGO_NET_OFFLINE", "false"));
    assert!(
        said.stderr.contains("    Updating `mirror` index\n"),
        "{}",
        said.stderr
    );

    for (command, instead) in [
        ("read-manifest", "ship metadata --no-deps"),
        ("verify-project", "ship metadata --no-deps"),
        ("miri", "`miri` component"),
    ] {
        fails(&mut ship(&[command]), 101, instead);
    }
}

/// What stands for crates.io is not taken for it: every command that talks
/// to a registry's API wants to be told which one, in cargo's words.
#[test]
fn crates_io_replaced_must_be_named() {
    let sandbox = Sandbox::new("publish-replaced");
    sandbox.write(
        "p/Cargo.toml",
        "[package]\nname = \"p\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    sandbox.write("p/src/lib.rs", "");
    let dir = sandbox.path("vendor");
    fs::create_dir_all(dir.join("index")).unwrap();
    let shown = dir.display();
    let source = |kind: &str| format!("[source.other]\n{kind} = '{shown}'\n");
    let index = "\"sparse+http://127.0.0.1:9/\"\n";
    let not_remote = |source: String| {
        format!(
            "crates-io is replaced with non-remote-registry source {source};\n\
             include `--registry crates-io` to use crates.io"
        )
    };
    for (config, message) in [
        (source("directory"), not_remote(format!("dir {shown}"))),
        (
            source("local-registry"),
            not_remote(format!("registry `{shown}`")),
        ),
        (
            format!("[source.other]\nregistry = {index}"),
            not_remote("registry `other`".to_string()),
        ),
        (
            format!("[registries.other]\nindex = {index}"),
            "crates-io is replaced with remote registry other;\n\
             include `--registry other` or `--registry crates-io`"
                .to_string(),
        ),
    ] {
        let config = format!("[source.crates-io]\nreplace-with = \"other\"\n{config}");
        sandbox.write("p/.cargo/config.toml", &config);
        for args in [
            &["publish", "--dry-run", "--no-verify", "--allow-dirty"][..],
            &["login"],
            &["logout"],
            &["owner", "--list", "p"],
            &["yank", "--version", "0.1.0", "p"],
            &["search", "p"],
        ] {
            fails(&mut sandbox.ship("p", args), 101, &message);
        }
    }
}
