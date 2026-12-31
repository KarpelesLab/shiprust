//! Tests of the build as a whole: plans made for a canned compiler, and
//! scratch workspaces built with the `rustc` on `PATH`, whose results are
//! run.

use super::fingerprint;
use super::invoke::{Invocation, Invoker};
use super::script::BuildOutput;
use super::unit::LtoMode;
use super::*;
use crate::manifest::{Package, Profiles, TargetKind, Workspace};
use crate::rustc::target::TargetInfo;
use crate::rustc::testutil::TempDir;
use crate::rustc::version::Version;
use crate::sched;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

// ---------------------------------------------------------------------------
// Scratch workspaces
// ---------------------------------------------------------------------------

struct Scratch {
    _tmp: TempDir,
    root: PathBuf,
    target_dir: PathBuf,
}

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let tmp = TempDir::new(tag);
        // The real path: on macOS the temporary directory is behind a
        // symbolic link, and the compiler reports real paths.
        let base = fs::canonicalize(tmp.path()).unwrap();
        // No `\\?\` prefix on Windows: the compiler is given these paths.
        let base = PathBuf::from(base.to_string_lossy().trim_start_matches(r"\\?\"));
        let root = base.join("ws");
        fs::create_dir_all(&root).unwrap();
        Scratch {
            _tmp: tmp,
            target_dir: base.join("target"),
            root,
        }
    }

    fn write(&self, path: &str, text: &str) {
        let file = self.root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }

    fn package(&self, dir: &str) -> Package {
        Package::load(&self.root.join(dir).join("Cargo.toml")).unwrap()
    }

    fn profiles(&self) -> Profiles {
        Workspace::load(&self.root, None).unwrap().profiles
    }

    /// A member of the workspace with one activation for both sides.
    fn member(&self, dir: &str, features: &[&str], deps: &[(&str, DepKind)]) -> PackageInput {
        let manifest = self.package(dir);
        PackageInput {
            id: self.id(dir),
            kind: PackageKind::Member,
            registry: None,
            target: Some(Activation {
                features: features.iter().map(|f| f.to_string()).collect(),
                deps: deps
                    .iter()
                    .map(|(dep, kind)| Dep {
                        extern_name: dep.replace('-', "_"),
                        package: self.id(dep),
                        kind: *kind,
                    })
                    .collect(),
            }),
            host: None,
            manifest,
        }
    }

    fn id(&self, dir: &str) -> PackageId {
        let manifest = self.package(dir);
        PackageId::new(
            manifest.name,
            manifest.version,
            format!("path+{}", self.root.join(dir).display()),
        )
    }

    fn request(&self, packages: Vec<PackageInput>, roots: Vec<Root>) -> Request {
        Request {
            packages,
            roots,
            profile: "dev".to_string(),
            profiles: self.profiles(),
            target: None,
            target_dir: self.target_dir.clone(),
            build_dir: self.target_dir.clone(),
            workspace_root: self.root.clone(),
            sched: sched::Options {
                jobs: 4,
                signals: false,
                mem_per_job: None,
                ..sched::Options::default()
            },
            verbosity: Verbosity::Verbose,
            color: false,
            short_messages: false,
            json: None,
            rustflags: Vec::new(),
            rustdocflags: Vec::new(),
            doc: DocOptions::default(),
            doctest: DoctestOptions::default(),
            linker: None,
            host_linker: None,
            incremental: Some(false),
            extra_args: Vec::new(),
            primary_args: Default::default(),
            exhaustive: true,
            toolchain: Toolchain::from_path(),
            cargo_exe: Some(PathBuf::from("/opt/ship/bin/ship")),
            priority: crate::prio::Priority::unchanged(),
        }
    }

    fn root(&self, dir: &str, targets: &[(TargetKind, &str, Mode)]) -> Root {
        Root {
            package: self.id(dir),
            targets: targets
                .iter()
                .map(|(kind, name, mode)| Selected::new(*kind, *name, *mode))
                .collect(),
        }
    }
}

const WORKSPACE_TOML: &str = "[workspace]\nmembers = [\"*\"]\nresolver = \"2\"\n\
[profile.dev]\ndebug = 0\n[profile.release]\ndebug = 0\n";

fn manifest(name: &str, version: &str, rest: &str) -> String {
    format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2021\"\n{rest}")
}

/// A workspace with a bit of everything: `app` (library, binary, build
/// script generating code and setting a cfg and a variable, an integration
/// test, an example, a feature) depending on `util` (which depends on
/// `deep`), on the procedural macro `mac` (which depends on `util`) and on
/// `sys`, whose build script hands metadata to `app`'s; `util` is also a
/// build dependency of `app`.
fn workspace(tag: &str) -> Scratch {
    let s = Scratch::new(tag);
    s.write("Cargo.toml", WORKSPACE_TOML);
    s.write("deep/Cargo.toml", &manifest("deep", "0.5.0", ""));
    s.write("deep/src/lib.rs", "pub fn d() -> u32 { 40 }\n");
    s.write(
        "util/Cargo.toml",
        &manifest(
            "util",
            "0.2.0",
            "[dependencies]\ndeep = { path = \"../deep\" }\n",
        ),
    );
    s.write(
        "util/src/lib.rs",
        "pub fn answer() -> u32 { deep::d() + 2 }\n",
    );
    s.write(
        "mac/Cargo.toml",
        &manifest(
            "mac",
            "0.3.0",
            "[lib]\nproc-macro = true\n[dependencies]\nutil = { path = \"../util\" }\n",
        ),
    );
    s.write(
        "mac/src/lib.rs",
        "extern crate proc_macro;\nuse proc_macro::TokenStream;\n\
         #[proc_macro_derive(Hello)]\n\
         pub fn hello(_input: TokenStream) -> TokenStream {\n    \
         format!(\"impl S {{ pub fn hello() -> u32 {{ {} }} }}\", util::answer()).parse().unwrap()\n}\n",
    );
    s.write(
        "sys/Cargo.toml",
        &manifest(
            "sys",
            "0.4.0",
            "links = \"sysnative\"\nbuild = \"build.rs\"\n",
        ),
    );
    s.write(
        "sys/build.rs",
        "fn main() {\n    println!(\"cargo::metadata=include=/some/include\");\n    \
         println!(\"cargo:root=/legacy/root\");\n    \
         println!(\"cargo::warning=a warning from sys\");\n    \
         println!(\"cargo::rerun-if-changed=build.rs\");\n}\n",
    );
    s.write("sys/src/lib.rs", "pub fn native() -> u32 { 7 }\n");
    s.write(
        "app/Cargo.toml",
        &manifest(
            "app",
            "0.1.0",
            "description = \"An app\"\n[features]\ndefault = [\"fast\"]\nfast = []\n\
             [dependencies]\nutil = { path = \"../util\" }\nmac = { path = \"../mac\" }\n\
             sys = { path = \"../sys\" }\n[build-dependencies]\nutil = { path = \"../util\" }\n",
        ),
    );
    s.write(
        "app/build.rs",
        "fn main() {\n    let out = std::env::var(\"OUT_DIR\").unwrap();\n    \
         let inc = std::env::var(\"DEP_SYSNATIVE_INCLUDE\").unwrap();\n    \
         let root = std::env::var(\"DEP_SYSNATIVE_ROOT\").unwrap();\n    \
         let input = std::fs::read_to_string(\"input.txt\").unwrap();\n    \
         assert!(std::env::var(\"CARGO_MAKEFLAGS\").is_ok() || cfg!(windows));\n    \
         assert_eq!(std::env::var(\"CARGO_MANIFEST_LINKS\").ok(), None);\n    \
         assert_eq!(std::env::var(\"TARGET\").unwrap(), std::env::var(\"HOST\").unwrap());\n    \
         std::fs::write(format!(\"{out}/gen.rs\"), format!(\"pub const GEN: u32 = {}; \
         pub const INC: &str = {inc:?}; pub const ROOT: &str = {root:?}; \
         pub const INPUT: &str = {:?};\", util::answer(), input.trim())).unwrap();\n    \
         println!(\"cargo::rustc-cfg=has_gen\");\n    \
         println!(\"cargo::rustc-check-cfg=cfg(has_gen)\");\n    \
         println!(\"cargo::rustc-env=APP_ENV=hello\");\n    \
         println!(\"cargo::rerun-if-changed=input.txt\");\n    \
         println!(\"cargo::rerun-if-env-changed=SHIP_TEST_NEVER_SET\");\n}\n",
    );
    s.write("app/input.txt", "first\n");
    s.write(
        "app/src/lib.rs",
        "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\n\
         #[derive(mac::Hello)]\npub struct S;\n\
         #[cfg(feature = \"fast\")]\npub const SPEED: &str = \"fast\";\n\
         #[cfg(not(feature = \"fast\"))]\npub const SPEED: &str = \"slow\";\n\
         #[cfg(has_gen)]\npub fn run() -> String {\n    \
         format!(\"{} {} {} {} {INC} {ROOT} {INPUT} {SPEED} {}\", GEN, env!(\"APP_ENV\"), \
         S::hello(), sys::native(), env!(\"CARGO_PKG_DESCRIPTION\"))\n}\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn gen() {\n        \
         assert_eq!(super::GEN, 42);\n    }\n}\n",
    );
    s.write(
        "app/src/main.rs",
        "fn main() {\n    println!(\"{} {}\", app::run(), env!(\"CARGO_BIN_NAME\"));\n}\n",
    );
    s.write(
        "app/tests/it.rs",
        "#[test]\nfn runs() {\n    \
         let out = std::process::Command::new(env!(\"CARGO_BIN_EXE_app\")).output().unwrap();\n    \
         let text = String::from_utf8_lossy(&out.stdout);\n    \
         assert!(text.starts_with(\"42 hello 42 7\"), \"{text}\");\n    \
         assert!(std::path::Path::new(env!(\"CARGO_MANIFEST_DIR\")).join(\"tests\").is_dir());\n    \
         assert!(!env!(\"CARGO_TARGET_TMPDIR\").is_empty());\n}\n",
    );
    s.write(
        "app/examples/ex.rs",
        "fn main() {\n    println!(\"ex {}\", app::run());\n}\n",
    );
    s
}

fn workspace_packages(s: &Scratch, app_features: &[&str]) -> Vec<PackageInput> {
    use DepKind::{Build, Normal};
    vec![
        s.member("deep", &[], &[]),
        s.member("util", &[], &[("deep", Normal)]),
        s.member("mac", &[], &[("util", Normal)]),
        s.member("sys", &[], &[]),
        s.member(
            "app",
            app_features,
            &[
                ("util", Normal),
                ("mac", Normal),
                ("sys", Normal),
                ("util", Build),
            ],
        ),
    ]
}

fn app_bin(s: &Scratch) -> Vec<Root> {
    vec![s.root("app", &[(TargetKind::Bin, "app", Mode::Build)])]
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| name.to_string()).collect()
}

fn rebuilt(outcome: &Outcome) -> BTreeSet<String> {
    outcome.rebuilt.iter().cloned().collect()
}

fn run_build(req: &Request) -> (Outcome, Collector) {
    let mut events = Collector::default();
    let outcome = build(req, &mut events).unwrap();
    (outcome, events)
}

fn ok_build(req: &Request) -> (Outcome, Collector) {
    let (outcome, events) = run_build(req);
    assert_eq!(outcome.status, Status::Success, "{}", events.text());
    assert_eq!(outcome.exit_code, 0);
    (outcome, events)
}

fn output_of(exe: &Path) -> String {
    let out = Command::new(exe).output().unwrap();
    assert!(out.status.success(), "{}: {:?}", exe.display(), out);
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Makes a file look modified: another time, well in the past so that it
/// is not taken for a change made during a build.
fn touch(file: &Path) {
    let then = SystemTime::now() - Duration::from_secs(3600);
    let handle = fs::File::options().write(true).open(file).unwrap();
    handle.set_modified(then).unwrap();
}

// ---------------------------------------------------------------------------
// Real builds
// ---------------------------------------------------------------------------

const ALL_OF_APP_BIN: [&str; 10] = [
    "deep lib",
    "util lib",
    "mac lib",
    "sys build script",
    "sys build script run",
    "sys lib",
    "app build script",
    "app build script run",
    "app lib",
    "app bin \"app\"",
];

#[test]
fn builds_runs_and_rebuilds_only_what_changed() {
    let s = workspace("build-app");
    let req = s.request(workspace_packages(&s, &["default", "fast"]), app_bin(&s));

    let (outcome, events) = ok_build(&req);
    assert_eq!(rebuilt(&outcome), set(&ALL_OF_APP_BIN));
    assert_eq!((outcome.units, outcome.fresh), (10, 0));
    let text = events.text();
    assert!(text.contains("   Compiling app v0.1.0 ("), "{text}");
    assert!(
        text.contains("warning: sys@0.4.0: a warning from sys"),
        "{text}"
    );
    assert!(
        text.contains("    Finished `dev` profile [unoptimized] target(s) in "),
        "{text}"
    );
    assert!(
        text.contains("     Running `rustc --crate-name app "),
        "{text}"
    );
    let [artifact] = &outcome.artifacts[..] else {
        panic!("{:?}", outcome.artifacts);
    };
    let exe = artifact.executable.clone().unwrap();
    // Copied into the profile directory under the target's name.
    assert_eq!(exe.parent().unwrap(), s.target_dir.join("debug"));
    assert_eq!(exe.file_stem().unwrap(), "app");
    assert!(!artifact.fresh && !artifact.test);
    assert_eq!(
        output_of(&exe),
        "42 hello 42 7 /some/include /legacy/root first fast An app app"
    );
    assert!(s.target_dir.join("CACHEDIR.TAG").is_file());

    // Nothing to do the second time; the build script's warning is shown
    // again.
    let (outcome, events) = ok_build(&req);
    assert_eq!(outcome.rebuilt, Vec::<String>::new(), "{}", events.text());
    assert_eq!(outcome.fresh, 10);
    assert!(outcome.artifacts[0].fresh);
    let text = events.text();
    assert!(text.contains("       Fresh util v0.2.0 ("), "{text}");
    assert!(
        text.contains("warning: sys@0.4.0: a warning from sys"),
        "{text}"
    );
    assert!(!text.contains("Compiling"), "{text}");

    // A source file of `util` changed: `util` and everything that links
    // it, at build time or at run time; not `deep`, not `sys`.
    touch(&s.root.join("util/src/lib.rs"));
    let (outcome, events) = ok_build(&req);
    assert_eq!(
        rebuilt(&outcome),
        set(&[
            "util lib",
            "mac lib",
            "app build script",
            "app build script run",
            "app lib",
            "app bin \"app\"",
        ]),
        "{}",
        events.text()
    );
    let text = events.text();
    assert!(text.contains("Dirty util v0.2.0 ("), "{text}");
    assert!(text.contains("src/lib.rs` has changed") || text.contains("lib.rs` has changed"));
    assert!(text.contains("the dependency `util` was rebuilt"), "{text}");
    assert!(text.contains("       Fresh deep v0.5.0 ("), "{text}");

    // The input of the build script changed: it runs again, and what
    // includes its output is compiled again.
    s.write("app/input.txt", "second\n");
    let (outcome, _) = ok_build(&req);
    assert_eq!(
        rebuilt(&outcome),
        set(&["app build script run", "app lib", "app bin \"app\""])
    );
    assert!(output_of(&exe).contains(" second fast "));

    // A unit's directory removed, as `ship gc` would: the unit and what
    // depends on it are built again, nothing breaks.
    let plan = Plan::new(&req, &query_compiler(&req).unwrap()).unwrap();
    let sys_lib = plan
        .units
        .iter()
        .find(|unit| {
            req.packages[unit.pkg].id.name == "sys"
                && unit.mode == UnitMode::Build
                && req.packages[unit.pkg].manifest.targets[unit.target].kind == TargetKind::Lib
        })
        .unwrap();
    fs::remove_dir_all(&sys_lib.dir).unwrap();
    let (outcome, _) = ok_build(&req);
    assert_eq!(
        rebuilt(&outcome),
        set(&["sys lib", "app lib", "app bin \"app\""])
    );

    // Half removed: the `OUT_DIR` of the build script's run is gone, its
    // record is not.
    let app_run = plan
        .units
        .iter()
        .find(|unit| {
            req.packages[unit.pkg].id.name == "app" && unit.mode == UnitMode::RunBuildScript
        })
        .unwrap();
    assert!(app_run.dir.join("fingerprint/record.json").is_file());
    fs::remove_dir_all(app_run.dir.join("out")).unwrap();
    let (outcome, _) = ok_build(&req);
    assert_eq!(
        rebuilt(&outcome),
        set(&["app build script run", "app lib", "app bin \"app\""])
    );

    // The copy in the profile directory removed: only made again.
    fs::remove_file(&exe).unwrap();
    let (outcome, _) = ok_build(&req);
    assert_eq!(outcome.rebuilt, Vec::<String>::new());
    assert!(output_of(&exe).starts_with("42 hello"));

    // Other features are other units: both stay, and going back is free.
    let slow = s.request(workspace_packages(&s, &[]), app_bin(&s));
    let (outcome, _) = ok_build(&slow);
    assert_eq!(
        rebuilt(&outcome),
        set(&[
            "app build script",
            "app build script run",
            "app lib",
            "app bin \"app\"",
        ])
    );
    assert!(output_of(&exe).contains(" second slow "));
    let (outcome, _) = ok_build(&req);
    assert_eq!(outcome.rebuilt, Vec::<String>::new());
    assert!(output_of(&exe).contains(" second fast "));
}

#[test]
fn tests_examples_and_bin_exe() {
    let s = workspace("build-test");
    let mut req = s.request(
        workspace_packages(&s, &["default", "fast"]),
        vec![s.root(
            "app",
            &[
                (TargetKind::Lib, "app", Mode::Test),
                (TargetKind::Test, "it", Mode::Test),
                (TargetKind::Example, "ex", Mode::Build),
            ],
        )],
    );
    req.profile = "test".to_string();
    req.verbosity = Verbosity::Normal;
    let (outcome, events) = ok_build(&req);
    assert!(
        events
            .text()
            .contains("    Finished `test` profile [unoptimized] target(s) in "),
        "{}",
        events.text()
    );
    assert!(!events.text().contains("Running"), "{}", events.text());
    assert_eq!(outcome.artifacts.len(), 3);
    let by_name = |name: &str, test: bool| {
        outcome
            .artifacts
            .iter()
            .find(|a| a.target == name && a.test == test)
            .unwrap()
    };
    for (name, expect) in [
        ("app", "test tests::gen ... ok"),
        ("it", "test runs ... ok"),
    ] {
        let artifact = by_name(name, true);
        let exe = artifact.executable.as_ref().unwrap();
        // Tests stay in their unit's directory.
        assert!(exe.starts_with(s.target_dir.join("debug").join("build").join("app")));
        let out = Command::new(exe)
            .current_dir(&artifact.package_dir)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && text.contains(expect), "{text}");
    }
    let example = by_name("ex", false).executable.clone().unwrap();
    assert_eq!(
        example.parent().unwrap(),
        s.target_dir.join("debug").join("examples")
    );
    assert!(output_of(&example).starts_with("ex 42 hello 42 7"));
    // The binary the integration test runs was built and put in place.
    assert!(rebuilt(&outcome).contains("app bin \"app\""));
    assert!(rebuilt(&outcome).contains("app lib test"));

    let (outcome, _) = ok_build(&req);
    assert_eq!(outcome.rebuilt, Vec::<String>::new());

    // Only the test changed: only the test is built.
    touch(&s.root.join("app/tests/it.rs"));
    let (outcome, _) = ok_build(&req);
    assert_eq!(rebuilt(&outcome), set(&["app test \"it\""]));
}

#[test]
fn check_writes_metadata_only() {
    let s = workspace("build-check");
    let req = s.request(
        workspace_packages(&s, &["default", "fast"]),
        vec![s.root(
            "app",
            &[
                (TargetKind::Lib, "app", Mode::Check),
                (TargetKind::Bin, "app", Mode::Check),
                (TargetKind::Lib, "app", Mode::CheckTest),
            ],
        )],
    );
    let (outcome, events) = ok_build(&req);
    let text = events.text();
    assert!(text.contains("   Compiling mac v0.3.0 ("), "{text}");
    for artifact in &outcome.artifacts {
        assert_eq!(artifact.executable, None);
        let [file] = &artifact.files[..] else {
            panic!("{artifact:?}");
        };
        assert_eq!(file.extension().unwrap(), "rmeta");
        assert!(file.is_file());
    }
    // The procedural macro and what it needs are really built, the rest
    // only checked.
    let names = rebuilt(&outcome);
    assert!(names.contains("mac lib") && names.contains("app lib test"));
    assert!(!s.target_dir.join("debug").join("app").exists());
    let (outcome, _) = ok_build(&req);
    assert_eq!(outcome.rebuilt, Vec::<String>::new());
}

#[test]
fn explicit_target_keeps_host_and_target_apart() {
    let s = Scratch::new("build-target");
    s.write("Cargo.toml", WORKSPACE_TOML);
    s.write("util/Cargo.toml", &manifest("util", "0.2.0", ""));
    s.write("util/src/lib.rs", "pub fn answer() -> u32 { 42 }\n");
    s.write(
        "app/Cargo.toml",
        &manifest(
            "app",
            "0.1.0",
            "[dependencies]\nutil = { path = \"../util\" }\n\
             [build-dependencies]\nutil = { path = \"../util\" }\n",
        ),
    );
    s.write(
        "app/build.rs",
        "fn main() {\n    assert!(std::env::var(\"CARGO_ENCODED_RUSTFLAGS\").unwrap().contains(\"on_target\"));\n    \
         println!(\"cargo::rustc-env=ANSWER={}\", util::answer());\n}\n",
    );
    s.write(
        "app/src/main.rs",
        "fn main() {\n    println!(\"{} {} {}\", env!(\"ANSWER\"), util::answer(), cfg!(on_target));\n}\n",
    );
    let packages = vec![
        s.member("util", &[], &[]),
        s.member(
            "app",
            &[],
            &[("util", DepKind::Normal), ("util", DepKind::Build)],
        ),
    ];
    let mut req = s.request(packages, app_bin(&s));
    let host = query_compiler(&req).unwrap().version.host;
    req.target = Some(host.clone());
    req.rustflags = vec!["--cfg".to_string(), "on_target".to_string()];
    let (outcome, events) = ok_build(&req);
    // `util` twice: for the build script and for the binary.
    assert_eq!(outcome.units, 5, "{}", events.text());
    let exe = outcome.artifacts[0].executable.clone().unwrap();
    assert_eq!(
        exe.parent().unwrap(),
        s.target_dir.join(&host).join("debug")
    );
    assert_eq!(output_of(&exe), "42 42 true");
    assert!(
        s.target_dir
            .join("debug")
            .join("build")
            .join("util")
            .is_dir()
    );
    assert!(
        s.target_dir
            .join(&host)
            .join("debug")
            .join("build")
            .join("util")
            .is_dir()
    );
    let (outcome, _) = ok_build(&req);
    assert_eq!(outcome.rebuilt, Vec::<String>::new());
}

#[test]
fn errors_warnings_and_keep_going() {
    let s = Scratch::new("build-errors");
    s.write("Cargo.toml", WORKSPACE_TOML);
    s.write("bad/Cargo.toml", &manifest("bad", "1.0.0", ""));
    s.write("bad/src/lib.rs", "pub fn f() -> u32 {\n    \"x\"\n}\n");
    s.write(
        "user/Cargo.toml",
        &manifest(
            "user",
            "1.0.0",
            "[dependencies]\nbad = { path = \"../bad\" }\n",
        ),
    );
    s.write("user/src/lib.rs", "pub fn g() -> u32 { bad::f() }\n");
    s.write("good/Cargo.toml", &manifest("good", "1.0.0", ""));
    s.write(
        "good/src/lib.rs",
        "pub fn f() -> u32 {\n    let unused = 1;\n    2\n}\n",
    );
    let packages = vec![
        s.member("bad", &[], &[]),
        s.member("user", &[], &[("bad", DepKind::Normal)]),
        s.member("good", &[], &[]),
    ];
    let lib = |name: &str| s.root(name, &[(TargetKind::Lib, name, Mode::Build)]);
    let mut req = s.request(packages, vec![lib("user"), lib("good")]);
    req.sched.jobs = 1;
    req.sched.keep_going = true;
    let (outcome, events) = run_build(&req);
    assert_eq!(outcome.status, Status::Failed);
    assert_eq!(outcome.exit_code, 101);
    assert_eq!(rebuilt(&outcome), set(&["good lib"]));
    let text = events.text();
    assert!(text.contains("error[E0308]: mismatched types"), "{text}");
    assert!(
        text.contains("error: could not compile `bad` (lib) due to 1 previous error\n"),
        "{text}"
    );
    assert!(
        text.contains("warning: unused variable: `unused`"),
        "{text}"
    );
    assert!(
        text.contains("warning: `good` (lib) generated 1 warning"),
        "{text}"
    );
    assert!(!text.contains("Finished"), "{text}");
    assert!(outcome.artifacts.is_empty());
    assert!(s.target_dir.join("debug").join("libgood.rlib").is_file());

    // Without `--keep-going` the build stops at the first failure.
    req.roots = vec![lib("user")];
    req.sched.keep_going = false;
    let (outcome, _) = run_build(&req);
    assert_eq!(outcome.status, Status::Failed);
    assert_eq!(outcome.rebuilt, Vec::<String>::new());

    // A fresh unit shows its warnings again, and they are counted.
    req.roots = vec![lib("good")];
    let (outcome, events) = ok_build(&req);
    assert_eq!(outcome.rebuilt, Vec::<String>::new());
    assert_eq!(outcome.warnings, 1);
    let text = events.text();
    assert!(
        text.contains("warning: unused variable: `unused`"),
        "{text}"
    );
    assert!(
        text.contains("warning: `good` (lib) generated 1 warning"),
        "{text}"
    );

    // Fixed: it builds, and so does what was waiting for it.
    s.write("bad/src/lib.rs", "pub fn f() -> u32 { 3 }\n");
    req.roots = vec![lib("user")];
    let (outcome, _) = ok_build(&req);
    assert_eq!(rebuilt(&outcome), set(&["bad lib", "user lib"]));
}

#[test]
fn build_script_failures_and_whole_package_watch() {
    let s = Scratch::new("build-script");
    s.write("Cargo.toml", WORKSPACE_TOML);
    s.write("maker/Cargo.toml", &manifest("maker", "1.0.0", ""));
    s.write(
        "maker/build.rs",
        "fn main() {\n    println!(\"out line\");\n    eprintln!(\"err line\");\n    \
         let data = std::fs::read_to_string(\"data.txt\").unwrap();\n    \
         if data.trim() == \"fail\" {\n        std::process::exit(3);\n    }\n    \
         if data.trim() == \"error\" {\n        println!(\"cargo::error=no good\");\n    }\n    \
         println!(\"cargo::rustc-env=DATA={}\", data.trim());\n}\n",
    );
    s.write("maker/data.txt", "one\n");
    s.write(
        "maker/src/main.rs",
        "fn main() {\n    println!(\"{}\", env!(\"DATA\"));\n}\n",
    );
    let packages = vec![s.member("maker", &[], &[])];
    let req = s.request(
        packages,
        vec![s.root("maker", &[(TargetKind::Bin, "maker", Mode::Build)])],
    );
    let (outcome, _) = ok_build(&req);
    let exe = outcome.artifacts[0].executable.clone().unwrap();
    assert_eq!(output_of(&exe), "one");
    let (outcome, _) = ok_build(&req);
    assert_eq!(outcome.rebuilt, Vec::<String>::new());

    // The script names no input: any file of the package runs it again.
    s.write("maker/data.txt", "second\n");
    let (outcome, _) = ok_build(&req);
    assert_eq!(
        rebuilt(&outcome),
        set(&["maker build script run", "maker bin \"maker\""])
    );
    assert_eq!(output_of(&exe), "second");

    s.write("maker/data.txt", "fail\n");
    let (outcome, events) = run_build(&req);
    assert_eq!((outcome.status, outcome.exit_code), (Status::Failed, 101));
    let text = events.text();
    assert!(
        text.contains("error: failed to run custom build command for `maker v1.0.0 ("),
        "{text}"
    );
    assert!(text.contains("Caused by:\n  process didn't exit successfully: `"));
    assert!(text.contains("  --- stdout\n  out line\n\n  --- stderr\n  err line"));

    s.write("maker/data.txt", "error\n");
    let (outcome, events) = run_build(&req);
    assert_eq!(outcome.status, Status::Failed);
    assert!(
        events.text().contains("maker@1.0.0: no good"),
        "{}",
        events.text()
    );

    s.write("maker/data.txt", "three\n");
    let (outcome, _) = ok_build(&req);
    assert_eq!(
        rebuilt(&outcome),
        set(&["maker build script run", "maker bin \"maker\""])
    );
    assert_eq!(output_of(&exe), "three");
}

#[test]
fn request_errors() {
    let s = workspace("build-request");
    let packages = workspace_packages(&s, &[]);
    let error = |req: &Request| {
        let mut events = Collector::default();
        build(req, &mut events).unwrap_err().to_string()
    };
    let req = s.request(
        packages.clone(),
        vec![s.root("app", &[(TargetKind::Bin, "nope", Mode::Build)])],
    );
    assert!(error(&req).contains("no Bin target named `nope`"));
    let mut req = s.request(packages.clone(), app_bin(&s));
    req.packages.retain(|p| p.id.name != "deep");
    assert!(error(&req).contains("depends on `deep v0.5.0`"));
    let mut req = s.request(packages, app_bin(&s));
    req.profile = "nope".to_string();
    assert!(error(&req).contains("profile `nope` is not defined"));
}

// ---------------------------------------------------------------------------
// Pipelining
// ---------------------------------------------------------------------------

/// A chain of libraries, `base` below `mid` below `top`, and the binary
/// `app` on `top` alone. `base` has enough code for its compiler to be
/// busy a while after its metadata is written; the others have next to
/// none, so that they are done long before `base` is.
fn chain(tag: &str) -> Scratch {
    let s = Scratch::new(tag);
    s.write("Cargo.toml", WORKSPACE_TOML);
    s.write("base/Cargo.toml", &manifest("base", "1.0.0", ""));
    let mut code = String::new();
    for i in 0..400 {
        code.push_str(&format!(
            "pub fn f{i}(n: u64) -> u64 {{\n    let mut all = Vec::new();\n    \
             for k in 0..n {{ all.push(format!(\"{{k}}-{i}\")); }}\n    \
             all.iter().map(|text| text.len() as u64).sum::<u64>() + {i}\n}}\n"
        ));
    }
    code.push_str("pub fn base() -> u64 { f7(3) }\n");
    s.write("base/src/lib.rs", &code);
    let on = |dep: &str| format!("[dependencies]\n{dep} = {{ path = \"../{dep}\" }}\n");
    s.write("mid/Cargo.toml", &manifest("mid", "1.0.0", &on("base")));
    s.write(
        "mid/src/lib.rs",
        "pub fn mid() -> u64 { base::base() + 1 }\n",
    );
    s.write("top/Cargo.toml", &manifest("top", "1.0.0", &on("mid")));
    s.write("top/src/lib.rs", "pub fn top() -> u64 { mid::mid() + 1 }\n");
    s.write("app/Cargo.toml", &manifest("app", "1.0.0", &on("top")));
    s.write(
        "app/src/main.rs",
        "fn main() {\n    println!(\"{}\", top::top());\n}\n",
    );
    s
}

fn chain_request(s: &Scratch) -> Request {
    use DepKind::Normal;
    let packages = vec![
        s.member("base", &[], &[]),
        s.member("mid", &[], &[("base", Normal)]),
        s.member("top", &[], &[("mid", Normal)]),
        s.member("app", &[], &[("top", Normal)]),
    ];
    s.request(packages, app_bin(s))
}

/// The sets of units that were running at once, as the progress reports
/// have them.
fn overlaps(events: &Collector) -> Vec<Vec<String>> {
    events
        .events
        .iter()
        .filter_map(|event| match event {
            Event::Progress { active, .. } => Some(active.clone()),
            _ => None,
        })
        .collect()
}

/// The libraries and metadata files below `dir`, by name.
fn libraries(dir: &Path, found: &mut Vec<(String, Vec<u8>)>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            libraries(&path, found);
        } else if name.ends_with(".rlib") || name.ends_with(".rmeta") {
            found.push((name, fs::read(&path).unwrap()));
        }
    }
    found.sort();
}

const ALL_OF_CHAIN: [&str; 4] = ["base lib", "mid lib", "top lib", "app bin \"app\""];

#[test]
fn dependents_start_on_the_metadata() {
    let s = chain("build-pipelining");
    let req = chain_request(&s);
    assert!(req.sched.pipelining);

    let (outcome, events) = ok_build(&req);
    assert_eq!(rebuilt(&outcome), set(&ALL_OF_CHAIN));
    let together = overlaps(&events);
    let libs = ["base", "mid", "top"];
    let has = |active: &[String], name: &str| active.iter().any(|unit| unit == name);
    // `mid` was started while the compiler of `base` was still running:
    // nothing but the metadata of `base` can have let it.
    assert!(
        together
            .iter()
            .any(|active| has(active, "base") && has(active, "mid")),
        "{together:?}"
    );
    // The binary links: it waited for all three libraries to be done,
    // `base` included, which it does not name and which outlasts `top`.
    let alone = |active: &[String]| !libs.iter().any(|lib| has(active, lib));
    assert!(
        together
            .iter()
            .filter(|active| has(active, "app(bin)"))
            .all(|active| alone(active)),
        "{together:?}"
    );
    let text = events.text();
    let rmeta = Running::extern_of(&text, "mid", "base");
    assert!(rmeta.ends_with(".rmeta"), "{rmeta}");
    let rlib = Running::extern_of(&text, "app", "top");
    assert!(rlib.ends_with(".rlib"), "{rlib}");
    let exe = outcome.artifacts[0].executable.clone().unwrap();
    let said = output_of(&exe);
    assert_eq!(said, "18");
    let mut pipelined = Vec::new();
    libraries(&s.target_dir, &mut pipelined);
    assert_eq!(pipelined.len(), 6, "three libraries and their metadata");
    let commands = |events: &Collector| -> Vec<String> {
        let mut commands: Vec<String> = events
            .events
            .iter()
            .filter_map(|event| match event {
                Event::Running { command } => Some(command.clone()),
                _ => None,
            })
            .collect();
        commands.sort();
        commands
    };
    let pipelined_commands = commands(&events);

    // Built again at once: everything is fresh.
    let (outcome, _) = ok_build(&req);
    assert_eq!(outcome.rebuilt, Vec::<String>::new());
    assert_eq!((outcome.units, outcome.fresh), (4, 4));

    // A change at the bottom rebuilds everything above it, one in the
    // middle only what is above.
    touch(&s.root.join("base/src/lib.rs"));
    let (outcome, _) = ok_build(&req);
    assert_eq!(rebuilt(&outcome), set(&ALL_OF_CHAIN));
    touch(&s.root.join("top/src/lib.rs"));
    let (outcome, _) = ok_build(&req);
    assert_eq!(rebuilt(&outcome), set(&["top lib", "app bin \"app\""]));
    touch(&s.root.join("mid/src/lib.rs"));
    let (outcome, _) = ok_build(&req);
    assert_eq!(
        rebuilt(&outcome),
        set(&["mid lib", "top lib", "app bin \"app\""])
    );
    let (outcome, _) = ok_build(&req);
    assert_eq!(outcome.fresh, 4);

    // Switching it off is not a reason to build anything again.
    let mut strict = req.clone();
    strict.sched.pipelining = false;
    let (outcome, _) = ok_build(&strict);
    assert_eq!(outcome.fresh, 4);

    // From nothing and without pipelining: one library at a time, the
    // same commands, and the same files to the byte.
    fs::remove_dir_all(&s.target_dir).unwrap();
    let (outcome, events) = ok_build(&strict);
    assert_eq!(rebuilt(&outcome), set(&ALL_OF_CHAIN));
    for active in overlaps(&events) {
        let together = libs.iter().filter(|lib| has(&active, lib)).count();
        assert!(together <= 1, "{active:?}");
        assert!(!has(&active, "app(bin)") || active.len() == 1, "{active:?}");
    }
    assert_eq!(commands(&events), pipelined_commands);
    let mut one_by_one = Vec::new();
    libraries(&s.target_dir, &mut one_by_one);
    assert_eq!(one_by_one.len(), pipelined.len());
    for ((name, bytes), (other, pipelined)) in one_by_one.iter().zip(&pipelined) {
        assert_eq!(name, other);
        assert!(bytes == pipelined, "{name} differs");
    }
    assert_eq!(
        output_of(&outcome.artifacts[0].executable.clone().unwrap()),
        said
    );
}

/// Finds things in the `Running` lines of a build.
struct Running;

impl Running {
    /// The file given as `--extern dep=` to the compiler of `krate`.
    fn extern_of(text: &str, krate: &str, dep: &str) -> String {
        let line = text
            .lines()
            .find(|line| line.contains(&format!("`rustc --crate-name {krate} ")))
            .unwrap_or_else(|| panic!("no compiler run of {krate} in {text}"));
        // An argument with a backslash in it is shown in quotes.
        let (at, flag) = [format!("--extern {dep}="), format!("--extern '{dep}=")]
            .into_iter()
            .find_map(|flag| Some((line.find(&flag)?, flag)))
            .unwrap_or_else(|| panic!("{line}"));
        let rest = &line[at + flag.len()..];
        rest.split([' ', '`', '\'']).next().unwrap().to_string()
    }
}

#[test]
fn a_library_that_fails_after_its_metadata() {
    let s = Scratch::new("build-late-failure");
    s.write("Cargo.toml", WORKSPACE_TOML);
    s.write("late/Cargo.toml", &manifest("late", "1.0.0", ""));
    // An error only found when the code is generated, by the assembler:
    // the metadata is written, and announced, by then. (An error of the
    // compiler proper comes before the metadata, whatever it is about.)
    let broken = "core::arch::global_asm!(\"this is not an instruction\");\n\
         pub fn late() -> u32 {\n    1\n}\n";
    s.write("late/src/lib.rs", broken);
    let on = |dep: &str| format!("[dependencies]\n{dep} = {{ path = \"../{dep}\" }}\n");
    s.write("user/Cargo.toml", &manifest("user", "1.0.0", &on("late")));
    s.write(
        "user/src/lib.rs",
        "pub fn user() -> u32 { late::late() + 1 }\n",
    );
    s.write("app/Cargo.toml", &manifest("app", "1.0.0", &on("user")));
    s.write(
        "app/src/main.rs",
        "fn main() {\n    println!(\"{}\", user::user());\n}\n",
    );
    let packages = vec![
        s.member("late", &[], &[]),
        s.member("user", &[], &[("late", DepKind::Normal)]),
        s.member("app", &[], &[("user", DepKind::Normal)]),
    ];
    let mut req = s.request(packages, app_bin(&s));
    req.sched.keep_going = true;

    // `user` only needs the metadata of `late`, which is good: it is
    // compiled, and recorded as built. The binary needs the code.
    let (outcome, events) = run_build(&req);
    let text = events.text();
    assert_eq!(outcome.status, Status::Failed, "{text}");
    assert_eq!(outcome.exit_code, 101);
    assert!(
        text.contains("error: could not compile `late` (lib) due to "),
        "{text}"
    );
    assert_eq!(rebuilt(&outcome), set(&["user lib"]), "{text}");
    assert!(!text.contains("--crate-name app "), "{text}");
    let records = |package: &str| -> usize {
        let mut found = 0;
        let dir = s.target_dir.join("debug").join("build").join(package);
        for unit in fs::read_dir(dir).unwrap() {
            let record = unit.unwrap().path().join("fingerprint/record.json");
            found += usize::from(record.is_file());
        }
        found
    };
    assert_eq!((records("late"), records("user")), (0, 1));

    // Nothing changed: `late` is tried again, and `user` is not taken for
    // up to date on the strength of its record, the library it was built
    // against never having been.
    let (outcome, events) = run_build(&req);
    assert_eq!(outcome.status, Status::Failed);
    assert_eq!((outcome.units, outcome.fresh), (3, 0));
    assert_eq!(rebuilt(&outcome), set(&["user lib"]));
    assert!(events.text().contains("Dirty user v1.0.0 ("));

    // The same without `--keep-going`: whether `user` gets to start
    // before `late` fails is a race, but it never makes a binary.
    req.sched.keep_going = false;
    let (outcome, events) = run_build(&req);
    assert_eq!(outcome.status, Status::Failed);
    assert!(!events.text().contains("--crate-name app "));
    assert!(rebuilt(&outcome).is_subset(&set(&["user lib"])));

    // Mended, with the very same interface: `user` is built again
    // against the library that now exists.
    s.write("late/src/lib.rs", "pub fn late() -> u32 {\n    1\n}\n");
    let (outcome, _) = ok_build(&req);
    assert_eq!(
        rebuilt(&outcome),
        set(&["late lib", "user lib", "app bin \"app\""])
    );
    assert_eq!(
        output_of(&outcome.artifacts[0].executable.clone().unwrap()),
        "2"
    );
    let (outcome, _) = ok_build(&req);
    assert_eq!(outcome.fresh, 3);
}

/// The processes of the build raise their `oom_score_adj`; the process
/// that builds, which is the one `ship run` and `ship test` start the
/// user's programs from, keeps its own.
#[cfg(target_os = "linux")]
#[test]
fn build_processes_raise_their_oom_score() {
    const FILE: &str = "/proc/self/oom_score_adj";
    let own = || fs::read_to_string(FILE).unwrap().trim().to_string();
    let before = own();
    if std::env::var_os("SHIP_OOM_SCORE_ADJ").is_some() || before.parse::<i64>().unwrap() >= 700 {
        return;
    }
    let s = Scratch::new("build-oom");
    s.write("Cargo.toml", WORKSPACE_TOML);
    s.write(
        "app/Cargo.toml",
        &manifest("app", "1.0.0", "build = \"build.rs\"\n"),
    );
    s.write(
        "app/build.rs",
        "fn main() {\n    \
         let score = std::fs::read_to_string(\"/proc/self/oom_score_adj\").unwrap();\n    \
         println!(\"cargo::warning=oom score {}\", score.trim());\n}\n",
    );
    s.write("app/src/lib.rs", "pub fn f() {}\n");
    let roots = vec![s.root("app", &[(TargetKind::Lib, "app", Mode::Build)])];
    let mut req = s.request(vec![s.member("app", &[], &[])], roots);
    let cfg = "[ship]\nnice = false\nionice = false\noom-score-adj = 700\n";
    req.priority =
        crate::prio::Priority::from_config(&crate::config::Config::from_toml(cfg).unwrap());
    let (_, events) = ok_build(&req);
    let text = events.text();
    assert!(
        text.contains("warning: app@1.0.0: oom score 700\n"),
        "{text}"
    );
    assert_eq!(own(), before);

    // Turned off, the processes are started as they always were.
    fs::remove_dir_all(&s.target_dir).unwrap();
    req.priority = crate::prio::Priority::unchanged();
    let (_, events) = ok_build(&req);
    let text = events.text();
    assert!(
        text.contains(&format!("warning: app@1.0.0: oom score {before}\n")),
        "{text}"
    );
}

// ---------------------------------------------------------------------------
// Plans for a canned compiler
// ---------------------------------------------------------------------------

const VERSION: &str = "rustc 1.101.0 (4fe83d837 2026-12-22)\nbinary: rustc\n\
commit-hash: 4fe83d837d4fb63f0c49e9bf5c74ea07cb8ced25\ncommit-date: 2026-12-22\n\
host: x86_64-unknown-linux-gnu\nrelease: 1.101.0\nLLVM version: 23.1.8\n";

const LINUX: &str = "___\nlib___.rlib\nlib___.so\nlib___.so\nlib___.a\nlib___.so\n\
/sysroot\noff\npacked\nunpacked\n___\n\
debug_assertions\npanic=\"unwind\"\ntarget_arch=\"x86_64\"\ntarget_feature=\"sse\"\n\
target_feature=\"sse2\"\ntarget_os=\"linux\"\nunix\n";

const MACOS: &str = "___\nlib___.rlib\nlib___.dylib\nlib___.dylib\nlib___.a\nlib___.dylib\n\
/sysroot\noff\npacked\nunpacked\n___\n\
debug_assertions\npanic=\"unwind\"\ntarget_arch=\"aarch64\"\ntarget_os=\"macos\"\nunix\n";

fn linux() -> Compiler {
    let host = TargetInfo::parse("x86_64-unknown-linux-gnu", LINUX, "").unwrap();
    Compiler {
        version: Version::parse(VERSION).unwrap(),
        target: host.clone(),
        host,
    }
}

fn cross_to_macos() -> Compiler {
    Compiler {
        target: TargetInfo::parse("aarch64-apple-darwin", MACOS, "").unwrap(),
        ..linux()
    }
}

/// Finds the unit of a package's target in a mode; `nth` tells apart the
/// units that only differ in settings.
fn find(plan: &Plan, req: &Request, package: &str, what: &str) -> Vec<usize> {
    (0..plan.units.len())
        .filter(|&unit| {
            let of = &plan.units[unit];
            let run = if of.mode == UnitMode::RunBuildScript {
                " run"
            } else {
                ""
            };
            req.packages[of.pkg].id.name == package
                && format!("{}{run}", plan.describe(req, unit)) == what
        })
        .collect()
}

fn one(plan: &Plan, req: &Request, package: &str, what: &str) -> usize {
    let found = find(plan, req, package, what);
    assert_eq!(found.len(), 1, "{package} {what}: {found:?}");
    found[0]
}

/// The compiler's arguments for a unit, with the scratch directories
/// replaced by `$WS` and `$T` and the unit hashes by `$H`, separators as
/// `/`.
fn args(s: &Scratch, req: &Request, plan: &Plan, compiler: &Compiler, unit: usize) -> String {
    let invoker = Invoker::new(req, plan, compiler);
    let none = |_: usize| Some(Arc::new(BuildOutput::default()));
    let invocation = invoker.compile(unit, &none).unwrap();
    normalize(s, plan, &invocation.args_lossy().join(" "))
}

fn normalize(s: &Scratch, plan: &Plan, text: &str) -> String {
    let mut text = text
        .replace(&s.target_dir.display().to_string(), "$T")
        .replace(&s.root.display().to_string(), "$WS")
        .replace('\\', "/");
    for unit in &plan.units {
        text = text.replace(&unit.hash, "$H").replace(&unit.metadata, "$M");
    }
    text
}

/// The formats of the compiler's messages, and of `rustdoc`'s.
const COMMON: &str = "--error-format=json \
--json=diagnostic-rendered-ansi,artifacts,future-incompat,unused-externs-silent";
const DOC_COMMON: &str =
    "--error-format=json --json=diagnostic-rendered-ansi,artifacts,future-incompat";
/// What asks for the crates that were not used.
const UNUSED: &str = "--force-warn=unused_crate_dependencies";
const CHECK_CFG: &str = "--check-cfg cfg(docsrs,test) --check-cfg cfg(feature, values())";
const APP_CFG: &str = "--cfg feature=\"default\" --cfg feature=\"fast\" \
--check-cfg cfg(docsrs,test) --check-cfg cfg(feature, values(\"default\", \"fast\"))";

#[test]
fn command_lines_match_cargo() {
    let s = workspace("plan-args");
    let mut req = s.request(workspace_packages(&s, &["default", "fast"]), app_bin(&s));
    req.incremental = None;
    let compiler = linux();
    let plan = Plan::new(&req, &compiler).unwrap();
    assert_eq!(plan.units.len(), 10);
    let line = |package: &str, what: &str| {
        args(&s, &req, &plan, &compiler, one(&plan, &req, package, what))
    };

    // As `cargo build -v` of cargo 1.101 prints them for the same
    // workspace, but for the documented difference (the incremental
    // directory).
    assert_eq!(
        line("deep", "lib"),
        format!(
            "--crate-name deep --edition=2021 deep/src/lib.rs {COMMON} --crate-type lib \
             --emit=dep-info,metadata,link -C embed-bitcode=no {CHECK_CFG} -C metadata=$M \
             -C extra-filename=-$H --out-dir $T/debug/build/deep/$H/out \
             -C incremental=$T/debug/build/deep/$H/incremental -C strip=debuginfo {UNUSED}"
        )
    );
    assert_eq!(
        line("util", "lib"),
        format!(
            "--crate-name util --edition=2021 util/src/lib.rs {COMMON} --crate-type lib \
             --emit=dep-info,metadata,link -C embed-bitcode=no {CHECK_CFG} -C metadata=$M \
             -C extra-filename=-$H --out-dir $T/debug/build/util/$H/out \
             -C incremental=$T/debug/build/util/$H/incremental -C strip=debuginfo \
             --extern deep=$T/debug/build/deep/$H/out/libdeep-$H.rmeta {UNUSED}"
        )
    );
    assert_eq!(
        line("mac", "lib"),
        format!(
            "--crate-name mac --edition=2021 mac/src/lib.rs {COMMON} --crate-type proc-macro \
             --emit=dep-info,link -C prefer-dynamic -C embed-bitcode=no {CHECK_CFG} \
             -C metadata=$M -C extra-filename=-$H --out-dir $T/debug/build/mac/$H/out \
             -C incremental=$T/debug/build/mac/$H/incremental -C strip=debuginfo \
             -L dependency=$T/debug/build/deep/$H/out \
             --extern util=$T/debug/build/util/$H/out/libutil-$H.rlib --extern proc_macro {UNUSED}"
        )
    );
    assert_eq!(
        line("app", "build script"),
        format!(
            "--crate-name build_script_build --edition=2021 app/build.rs {COMMON} \
             --crate-type bin --emit=dep-info,link -C embed-bitcode=no {APP_CFG} -C metadata=$M \
             --out-dir $T/debug/build/app/$H/out \
             -C incremental=$T/debug/build/app/$H/incremental -C strip=debuginfo \
             -L dependency=$T/debug/build/deep/$H/out \
             --extern util=$T/debug/build/util/$H/out/libutil-$H.rlib {UNUSED}"
        )
    );
    assert_eq!(
        line("app", "lib"),
        format!(
            "--crate-name app --edition=2021 app/src/lib.rs {COMMON} --crate-type lib \
             --emit=dep-info,metadata,link -C embed-bitcode=no {APP_CFG} -C metadata=$M \
             -C extra-filename=-$H --out-dir $T/debug/build/app/$H/out \
             -C incremental=$T/debug/build/app/$H/incremental -C strip=debuginfo \
             -L dependency=$T/debug/build/deep/$H/out \
             --extern mac=$T/debug/build/mac/$H/out/libmac-$H.so \
             --extern sys=$T/debug/build/sys/$H/out/libsys-$H.rmeta \
             --extern util=$T/debug/build/util/$H/out/libutil-$H.rmeta {UNUSED}"
        )
    );
    assert_eq!(
        line("app", "bin \"app\""),
        format!(
            "--crate-name app --edition=2021 app/src/main.rs {COMMON} --crate-type bin \
             --emit=dep-info,link -C embed-bitcode=no {APP_CFG} -C metadata=$M \
             --out-dir $T/debug/build/app/$H/out \
             -C incremental=$T/debug/build/app/$H/incremental -C strip=debuginfo \
             -L dependency=$T/debug/build/deep/$H/out -L dependency=$T/debug/build/mac/$H/out \
             -L dependency=$T/debug/build/sys/$H/out -L dependency=$T/debug/build/util/$H/out \
             --extern app=$T/debug/build/app/$H/out/libapp-$H.rlib \
             --extern mac=$T/debug/build/mac/$H/out/libmac-$H.so \
             --extern sys=$T/debug/build/sys/$H/out/libsys-$H.rlib \
             --extern util=$T/debug/build/util/$H/out/libutil-$H.rlib {UNUSED}"
        )
    );

    // A compiler that would refuse the question is not asked.
    let mut old = linux();
    (old.version.major, old.version.minor) = (1, 80);
    let old_plan = Plan::new(&req, &old).unwrap();
    for unit in 0..old_plan.units.len() {
        if old_plan.units[unit].mode == UnitMode::Build {
            let line = args(&s, &req, &old_plan, &old, unit);
            assert!(!line.contains("unused"), "{line}");
        }
    }

    // What the build scripts said comes last, each kind where it belongs.
    let invoker = Invoker::new(&req, &plan, &compiler);
    let app_run = one(&plan, &req, "app", "build script run");
    let sys_run = one(&plan, &req, "sys", "build script run");
    let said = |run: usize| {
        let text = if run == app_run {
            "cargo::rustc-cfg=has_gen\ncargo::rustc-check-cfg=cfg(has_gen)\n\
             cargo::rustc-env=APP_ENV=hello\ncargo::rustc-link-lib=m\n\
             cargo::rustc-link-search=native=/opt/lib\ncargo::rustc-link-arg-bins=-Wl,-s\n\
             cargo::rustc-link-arg-tests=-Wl,-t\n"
        } else {
            assert_eq!(run, sys_run);
            "cargo::rustc-link-search=/sys/lib\ncargo::rustc-link-lib=sysnative\n\
             cargo::rustc-cdylib-link-arg=-Wl,-c\ncargo::rustc-cfg=sys_cfg\n"
        };
        Some(Arc::new(BuildOutput::parse(text, "x").unwrap()))
    };
    let tail = |what: &str| {
        let unit = one(&plan, &req, "app", what);
        let invocation = invoker.compile(unit, &said).unwrap();
        let all = invocation.args_lossy().join(" ");
        let at = all.find(" -L native").unwrap();
        (all[at + 1..].to_string(), invocation)
    };
    let (lib_tail, lib) = tail("lib");
    assert_eq!(
        lib_tail,
        "-L native=/opt/lib -L /sys/lib -l m --cfg has_gen --check-cfg cfg(has_gen)"
    );
    assert_eq!(lib.env_value("APP_ENV").unwrap(), "hello");
    assert_eq!(
        normalize(
            &s,
            &plan,
            &lib.env_value("OUT_DIR").unwrap().to_string_lossy()
        ),
        "$T/debug/build/app/$H/out"
    );
    let (bin_tail, bin) = tail("bin \"app\"");
    assert_eq!(
        bin_tail,
        "-L native=/opt/lib -L /sys/lib -C link-arg=-Wl,-s --cfg has_gen --check-cfg cfg(has_gen)"
    );

    // The environment of the compiler.
    let env = |name: &str| {
        bin.env_value(name)
            .map(|v| v.to_string_lossy().into_owned())
    };
    assert_eq!(env("CARGO").unwrap(), "/opt/ship/bin/ship");
    assert_eq!(env("CARGO_PKG_NAME").unwrap(), "app");
    assert_eq!(env("CARGO_PKG_VERSION").unwrap(), "0.1.0");
    assert_eq!(env("CARGO_PKG_VERSION_MINOR").unwrap(), "1");
    assert_eq!(env("CARGO_PKG_VERSION_PRE").unwrap(), "");
    assert_eq!(env("CARGO_PKG_DESCRIPTION").unwrap(), "An app");
    assert_eq!(env("CARGO_PKG_AUTHORS").unwrap(), "");
    assert_eq!(env("CARGO_CRATE_NAME").unwrap(), "app");
    assert_eq!(env("CARGO_BIN_NAME").unwrap(), "app");
    assert_eq!(env("CARGO_PRIMARY_PACKAGE").unwrap(), "1");
    assert_eq!(
        PathBuf::from(env("CARGO_MANIFEST_DIR").unwrap()),
        s.root.join("app")
    );
    assert_eq!(
        PathBuf::from(env("CARGO_MANIFEST_PATH").unwrap()),
        s.root.join("app").join("Cargo.toml")
    );
    assert!(env("LD_LIBRARY_PATH").unwrap().contains("sysroot"));
    assert_eq!(env("CARGO_TARGET_TMPDIR"), None);
    assert_eq!(bin.cwd, s.root);
    assert_eq!(lib.env_value("CARGO_BIN_NAME"), None);
    let util = invoker
        .compile(one(&plan, &req, "util", "lib"), &said)
        .unwrap();
    assert_eq!(util.env_value("CARGO_PRIMARY_PACKAGE"), None);
    assert_eq!(util.env_value("OUT_DIR"), None);

    // The environment of a build script.
    let run = invoker.run_script(app_run, &said).unwrap();
    let env = |name: &str| {
        run.env_value(name)
            .map(|v| v.to_string_lossy().into_owned())
    };
    assert_eq!(run.cwd, s.root.join("app"));
    assert!(run.args.is_empty());
    assert_eq!(
        normalize(&s, &plan, &run.program.display().to_string()),
        "$T/debug/build/app/$H/out/build_script_build"
    );
    assert_eq!(
        normalize(&s, &plan, &env("OUT_DIR").unwrap()),
        "$T/debug/build/app/$H/out"
    );
    for (name, value) in [
        ("TARGET", "x86_64-unknown-linux-gnu"),
        ("HOST", "x86_64-unknown-linux-gnu"),
        ("NUM_JOBS", "4"),
        ("OPT_LEVEL", "0"),
        ("DEBUG", "false"),
        ("PROFILE", "debug"),
        ("RUSTDOC", "rustdoc"),
        ("CARGO_ENCODED_RUSTFLAGS", ""),
        ("CARGO_FEATURE_DEFAULT", "1"),
        ("CARGO_FEATURE_FAST", "1"),
        ("CARGO_CFG_FEATURE", "default,fast"),
        ("CARGO_CFG_TARGET_OS", "linux"),
        ("CARGO_CFG_TARGET_FEATURE", "sse,sse2"),
        ("CARGO_CFG_UNIX", ""),
        ("CARGO_CFG_PANIC", "unwind"),
        ("CARGO_CFG_DEBUG_ASSERTIONS", ""),
        ("CARGO_PKG_NAME", "app"),
        ("CARGO", "/opt/ship/bin/ship"),
    ] {
        assert_eq!(env(name).as_deref(), Some(value), "{name}");
    }
    assert_eq!(env("CARGO_MANIFEST_LINKS"), None);
    assert_eq!(env("RUSTC_LINKER"), None);
    assert_eq!(env("RUSTC_WRAPPER"), None);
    // `sys` said nothing under `metadata` here, but its run is what the
    // variables would come from.
    let sys = invoker.run_script(sys_run, &said).unwrap();
    assert_eq!(sys.env_value("CARGO_MANIFEST_LINKS").unwrap(), "sysnative");
    let with_metadata = |run: usize| {
        assert_eq!(run, sys_run);
        Some(Arc::new(
            BuildOutput::parse("cargo::metadata=include-dir=/inc\ncargo:root=/r\n", "x").unwrap(),
        ))
    };
    let run = invoker.run_script(app_run, &with_metadata).unwrap();
    assert_eq!(run.env_value("DEP_SYSNATIVE_INCLUDE_DIR").unwrap(), "/inc");
    assert_eq!(run.env_value("DEP_SYSNATIVE_ROOT").unwrap(), "/r");
}

#[test]
fn test_units_and_modes() {
    let s = workspace("plan-test");
    let mut req = s.request(
        workspace_packages(&s, &["default", "fast"]),
        vec![s.root(
            "app",
            &[
                (TargetKind::Lib, "app", Mode::Test),
                (TargetKind::Bin, "app", Mode::Test),
                (TargetKind::Test, "it", Mode::Test),
                (TargetKind::Lib, "app", Mode::CheckTest),
            ],
        )],
    );
    req.profile = "test".to_string();
    let compiler = linux();
    let plan = Plan::new(&req, &compiler).unwrap();
    let line = |what: &str| args(&s, &req, &plan, &compiler, one(&plan, &req, "app", what));

    let lib_test = find(&plan, &req, "app", "lib test");
    assert_eq!(lib_test.len(), 2);
    let (check, test): (Vec<usize>, Vec<usize>) = lib_test
        .into_iter()
        .partition(|&unit| plan.units[unit].mode.is_check());
    let test_line = args(&s, &req, &plan, &compiler, test[0]);
    assert_eq!(
        test_line,
        format!(
            "--crate-name app --edition=2021 app/src/lib.rs {COMMON} --emit=dep-info,link \
             -C embed-bitcode=no --test {APP_CFG} -C metadata=$M -C extra-filename=-$H \
             --out-dir $T/debug/build/app/$H/out -C strip=debuginfo \
             -L dependency=$T/debug/build/deep/$H/out \
             --extern mac=$T/debug/build/mac/$H/out/libmac-$H.so \
             --extern sys=$T/debug/build/sys/$H/out/libsys-$H.rlib \
             --extern util=$T/debug/build/util/$H/out/libutil-$H.rlib -Adead_code_pub_in_binary {UNUSED}"
        )
    );
    let check_line = args(&s, &req, &plan, &compiler, check[0]);
    assert!(
        check_line.contains("--emit=dep-info,metadata -C embed-bitcode=no --test "),
        "{check_line}"
    );
    // A check is given checked dependencies, but a built procedural macro.
    assert!(check_line.contains("/libutil-$H.rmeta"), "{check_line}");
    assert!(check_line.contains("/libmac-$H.so"), "{check_line}");
    assert_eq!(find(&plan, &req, "util", "lib").len(), 2);

    assert_eq!(
        line("test \"it\""),
        format!(
            "--crate-name it --edition=2021 app/tests/it.rs {COMMON} --emit=dep-info,link \
             -C embed-bitcode=no --test {APP_CFG} -C metadata=$M -C extra-filename=-$H \
             --out-dir $T/debug/build/app/$H/out -C strip=debuginfo \
             -L dependency=$T/debug/build/app/$H/out -L dependency=$T/debug/build/deep/$H/out \
             -L dependency=$T/debug/build/mac/$H/out -L dependency=$T/debug/build/sys/$H/out \
             -L dependency=$T/debug/build/util/$H/out \
             --extern app=$T/debug/build/app/$H/out/libapp-$H.rlib \
             --extern mac=$T/debug/build/mac/$H/out/libmac-$H.so \
             --extern sys=$T/debug/build/sys/$H/out/libsys-$H.rlib \
             --extern util=$T/debug/build/util/$H/out/libutil-$H.rlib {UNUSED}"
        )
    );
    let bin_test = line("bin \"app\" test");
    assert!(bin_test.contains(" --test ") && !bin_test.contains("--crate-type"));
    assert!(!bin_test.contains("dead_code_pub_in_binary"), "{bin_test}");

    // The integration test is told where the binary is, and may write to
    // the temporary directory.
    let invoker = Invoker::new(&req, &plan, &compiler);
    let none = |_: usize| Some(Arc::new(BuildOutput::default()));
    let it = invoker
        .compile(one(&plan, &req, "app", "test \"it\""), &none)
        .unwrap();
    assert_eq!(
        PathBuf::from(it.env_value("CARGO_BIN_EXE_app").unwrap()),
        s.target_dir.join("debug").join("app")
    );
    assert_eq!(
        PathBuf::from(it.env_value("CARGO_TARGET_TMPDIR").unwrap()),
        s.target_dir.join("tmp")
    );
    let bin = &plan.units[one(&plan, &req, "app", "bin \"app\"")];
    assert!(bin.uplift && !bin.requested);

    // Executables: tests carry the hash, binaries do not.
    let exe = |what: &str| {
        let unit = one(&plan, &req, "app", what);
        let exe = invoker.executable(unit).unwrap().unwrap();
        normalize(&s, &plan, &exe.display().to_string())
    };
    assert_eq!(exe("test \"it\""), "$T/debug/build/app/$H/out/it-$H");
    assert_eq!(exe("bin \"app\""), "$T/debug/build/app/$H/out/app");
    assert_eq!(
        exe("build script"),
        "$T/debug/build/app/$H/out/build_script_build"
    );
}

/// A workspace for the settings that only show on the command line: a
/// library with several crate types, a benchmark without the harness, a
/// profile with LTO and `panic = "abort"`, lints, `required-features`.
fn settings_workspace(tag: &str) -> Scratch {
    let s = Scratch::new(tag);
    s.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"*\"]\nresolver = \"2\"\n\
         [profile.release]\nlto = \"thin\"\npanic = \"abort\"\ncodegen-units = 4\n\
         overflow-checks = true\n",
    );
    s.write(
        "e-pkg/Cargo.toml",
        "[package]\nname = \"e-pkg\"\nversion = \"1.2.3-beta.1\"\nedition = \"2024\"\n\
         authors = [\"A <a@b>\", \"C\"]\nrust-version = \"1.85\"\n\
         [lib]\ncrate-type = [\"cdylib\", \"rlib\", \"staticlib\"]\n\
         [[bench]]\nname = \"bb\"\nharness = false\n\
         [[bin]]\nname = \"extra\"\npath = \"src/extra.rs\"\nrequired-features = [\"extra\"]\n\
         [features]\nextra = []\n\
         [dependencies]\nplain = { path = \"../plain\" }\n\
         [lints.rust]\nunused_variables = \"allow\"\n",
    );
    s.write("e-pkg/build.rs", "fn main() {}\n");
    s.write("e-pkg/src/lib.rs", "");
    s.write("e-pkg/src/main.rs", "fn main() {}\n");
    s.write("e-pkg/src/extra.rs", "fn main() {}\n");
    s.write("e-pkg/benches/bb.rs", "fn main() {}\n");
    s.write("plain/Cargo.toml", &manifest("plain", "1.0.0", ""));
    s.write("plain/src/lib.rs", "");
    s
}

#[test]
fn profiles_lto_and_crate_types() {
    let s = settings_workspace("plan-settings");
    let packages = vec![
        s.member("plain", &[], &[]),
        s.member("e-pkg", &[], &[("plain", DepKind::Normal)]),
    ];
    let mut req = s.request(
        packages,
        vec![s.root(
            "e-pkg",
            &[
                (TargetKind::Lib, "e_pkg", Mode::Build),
                (TargetKind::Bin, "e-pkg", Mode::Build),
                (TargetKind::Bin, "extra", Mode::Build),
                (TargetKind::Bench, "bb", Mode::Test),
            ],
        )],
    );
    req.profile = "release".to_string();
    req.incremental = None;
    let compiler = linux();
    let plan = Plan::new(&req, &compiler).unwrap();
    // The binary whose features are off is left out, silently.
    let pkg = req
        .packages
        .iter()
        .position(|p| p.id.name == "e-pkg")
        .unwrap();
    assert_eq!(plan.skipped, [(pkg, "extra".to_string())]);

    const E_CFG: &str = "--check-cfg cfg(docsrs,test) --check-cfg cfg(feature, values(\"extra\"))";
    // The script: no optimization, and what follows from that.
    assert_eq!(
        args(
            &s,
            &req,
            &plan,
            &compiler,
            one(&plan, &req, "e-pkg", "build script")
        ),
        format!(
            "--crate-name build_script_build --edition=2024 e-pkg/build.rs {COMMON} \
             --crate-type bin --emit=dep-info,link -C embed-bitcode=no --allow=unused_variables \
             -C debug-assertions=off -C overflow-checks=on {E_CFG} -C metadata=$M \
             --out-dir $T/release/build/e-pkg/$H/out -C strip=debuginfo {UNUSED}"
        )
    );
    // The library twice: aborting for the binary, unwinding for the
    // benchmark. Other languages link it: no hash in its file names, and
    // both object code and bitcode since something does LTO with it.
    let libs = find(&plan, &req, "e-pkg", "lib");
    assert_eq!(libs.len(), 2);
    let mut lib_lines: Vec<String> = libs
        .iter()
        .map(|&unit| args(&s, &req, &plan, &compiler, unit))
        .collect();
    lib_lines.sort();
    let lib_line = |panic: &str| {
        format!(
            "--crate-name e_pkg --edition=2024 e-pkg/src/lib.rs {COMMON} --crate-type cdylib \
             --crate-type rlib --crate-type staticlib --emit=dep-info,link -C opt-level=3 \
             {panic}-C codegen-units=4 --allow=unused_variables -C overflow-checks=on {E_CFG} \
             -C metadata=$M --out-dir $T/release/build/e-pkg/$H/out -C strip=debuginfo \
             --extern plain=$T/release/build/plain/$H/out/libplain-$H.rlib {UNUSED}"
        )
    };
    assert_eq!(lib_lines, [lib_line(""), lib_line("-C panic=abort ")]);
    for &lib in &libs {
        assert_eq!(plan.units[lib].lto, LtoMode::ObjectAndBitcode);
    }
    // The plain library below: bitcode only for the LTO side, and both
    // for the side that also feeds a `cdylib`... which is the same unit
    // kind here, so both get what their dependents need.
    let plains = find(&plan, &req, "plain", "lib");
    assert_eq!(plains.len(), 2);
    for &plain in &plains {
        assert_eq!(plan.units[plain].lto, LtoMode::ObjectAndBitcode);
    }
    assert_eq!(
        args(
            &s,
            &req,
            &plan,
            &compiler,
            one(&plan, &req, "e-pkg", "bin \"e-pkg\"")
        ),
        format!(
            "--crate-name e_pkg --edition=2024 e-pkg/src/main.rs {COMMON} --crate-type bin \
             --emit=dep-info,link -C opt-level=3 -C panic=abort -C lto=thin -C codegen-units=4 \
             --allow=unused_variables -C overflow-checks=on {E_CFG} -C metadata=$M \
             --out-dir $T/release/build/e-pkg/$H/out -C strip=debuginfo \
             -L dependency=$T/release/build/plain/$H/out \
             --extern e_pkg=$T/release/build/e-pkg/$H/out/libe_pkg.rlib \
             --extern plain=$T/release/build/plain/$H/out/libplain-$H.rlib {UNUSED}"
        )
    );
    // Without the harness: `--cfg test`, and no `panic=abort` in a test.
    // The binary it may run brings the aborting library and what that
    // was compiled against onto the search path.
    assert_eq!(
        args(
            &s,
            &req,
            &plan,
            &compiler,
            one(&plan, &req, "e-pkg", "bench \"bb\"")
        ),
        format!(
            "--crate-name bb --edition=2024 e-pkg/benches/bb.rs {COMMON} --emit=dep-info,link \
             -C opt-level=3 -C lto=thin -C codegen-units=4 --allow=unused_variables \
             -C overflow-checks=on --cfg test {E_CFG} -C metadata=$M -C extra-filename=-$H \
             --out-dir $T/release/build/e-pkg/$H/out -C strip=debuginfo \
             -L dependency=$T/release/build/e-pkg/$H/out \
             -L dependency=$T/release/build/plain/$H/out \
             -L dependency=$T/release/build/plain/$H/out \
             --extern e_pkg=$T/release/build/e-pkg/$H/out/libe_pkg.rlib \
             --extern plain=$T/release/build/plain/$H/out/libplain-$H.rlib {UNUSED}"
        )
    );

    // Names in the profile directory: the target's name for a binary, the
    // crate's for libraries.
    let invoker = Invoker::new(&req, &plan, &compiler);
    let uplifted = |unit: usize| -> Vec<String> {
        invoker
            .outputs(unit)
            .unwrap()
            .into_iter()
            .filter(|f| f.kind == crate::rustc::target::FileKind::Primary)
            .filter_map(|f| f.uplift)
            .collect()
    };
    assert_eq!(
        uplifted(one(&plan, &req, "e-pkg", "bin \"e-pkg\"")),
        ["e-pkg"]
    );
    assert_eq!(
        uplifted(libs[0]),
        ["libe_pkg.so", "libe_pkg.rlib", "libe_pkg.a"]
    );

    // Version parts and the other package variables.
    let none = |_: usize| Some(Arc::new(BuildOutput::default()));
    let bin = invoker
        .compile(one(&plan, &req, "e-pkg", "bin \"e-pkg\""), &none)
        .unwrap();
    let env = |name: &str| bin.env_value(name).unwrap().to_string_lossy().into_owned();
    assert_eq!(env("CARGO_PKG_VERSION"), "1.2.3-beta.1");
    assert_eq!(env("CARGO_PKG_VERSION_MAJOR"), "1");
    assert_eq!(env("CARGO_PKG_VERSION_PATCH"), "3");
    assert_eq!(env("CARGO_PKG_VERSION_PRE"), "beta.1");
    assert_eq!(env("CARGO_PKG_AUTHORS"), "A <a@b>:C");
    assert_eq!(env("CARGO_PKG_RUST_VERSION"), "1.85");
    assert_eq!(env("CARGO_BIN_NAME"), "e-pkg");
    assert_eq!(env("CARGO_CRATE_NAME"), "e_pkg");
    let run = invoker
        .run_script(one(&plan, &req, "e-pkg", "build script run"), &none)
        .unwrap();
    assert_eq!(run.env_value("PROFILE").unwrap(), "release");
    assert_eq!(run.env_value("OPT_LEVEL").unwrap(), "3");
    assert_eq!(run.env_value("DEBUG").unwrap(), "false");
    assert_eq!(run.env_value("CARGO_CFG_DEBUG_ASSERTIONS"), None);

    // Naming the binary makes its missing feature an error.
    req.roots[0].targets[2].explicit = true;
    let err = Plan::new(&req, &compiler).unwrap_err().to_string();
    assert!(
        err.contains("target `extra` in package `e-pkg` requires the features: `extra`"),
        "{err}"
    );
}

#[test]
fn host_and_target_units() {
    let s = workspace("plan-sides");
    let packages = workspace_packages(&s, &["default", "fast"]);
    let compiler = linux();
    let count = |plan: &Plan, req: &Request, package: &str| find(plan, req, package, "lib").len();

    // Dev, no `--target`: what the build script and the binary both need
    // is built once.
    let mut req = s.request(packages.clone(), app_bin(&s));
    req.profiles = Profiles::default();
    let plan = Plan::new(&req, &compiler).unwrap();
    assert_eq!(plan.units.len(), 10);
    assert_eq!(count(&plan, &req, "util"), 1);
    let line = |plan: &Plan, req: &Request, unit: usize| args(&s, req, plan, &compiler, unit);
    // Shared with the target side: debug information is kept. Only at
    // build time: it is dropped.
    let util = one(&plan, &req, "util", "lib");
    assert!(line(&plan, &req, util).contains("-C debuginfo=2"));
    assert_eq!(plan.units[util].side, Side::Target);
    let script = one(&plan, &req, "app", "build script");
    assert!(!line(&plan, &req, script).contains("debuginfo"));
    assert!(!line(&plan, &req, script).contains("strip"));
    // A procedural macro that is only a dependency has no twin to share
    // with.
    let mac = one(&plan, &req, "mac", "lib");
    assert!(!line(&plan, &req, mac).contains("debuginfo"));
    let run = Invoker::new(&req, &plan, &compiler)
        .run_script(one(&plan, &req, "app", "build script run"), &|_| {
            Some(Arc::new(BuildOutput::default()))
        })
        .unwrap();
    assert_eq!(run.env_value("DEBUG").unwrap(), "true");

    // Release, no `--target`: the host side is not optimized, so `util`
    // and `deep` are built twice.
    req.profile = "release".to_string();
    let plan = Plan::new(&req, &compiler).unwrap();
    assert_eq!(count(&plan, &req, "util"), 2);
    assert_eq!(count(&plan, &req, "deep"), 2);
    assert_eq!(plan.units.len(), 12);
    let mut lines: Vec<String> = find(&plan, &req, "util", "lib")
        .into_iter()
        .map(|unit| line(&plan, &req, unit))
        .collect();
    lines.sort_by_key(|l| l.contains("opt-level"));
    assert!(lines[0].contains("-C embed-bitcode=no -C debug-assertions=off --check-cfg"));
    assert!(lines[1].contains("-C opt-level=3 -C embed-bitcode=no --check-cfg"));

    // `--target`: the two sides never share; only the target side gets
    // `--target`, the flags and the linker, and goes under the triple.
    req.profile = "dev".to_string();
    req.incremental = None;
    req.target = Some("aarch64-apple-darwin".to_string());
    req.rustflags = vec!["--cfg".to_string(), "flagged".to_string()];
    req.linker = Some(PathBuf::from("/opt/cross/ld"));
    let cross = cross_to_macos();
    let plan = Plan::new(&req, &cross).unwrap();
    assert_eq!(plan.units.len(), 12);
    let utils = find(&plan, &req, "util", "lib");
    let (target, host): (Vec<usize>, Vec<usize>) = utils
        .into_iter()
        .partition(|&unit| plan.units[unit].side == Side::Target);
    let target_line = args(&s, &req, &plan, &cross, target[0]);
    assert!(
        target_line
            .contains("-C debuginfo=2 -C split-debuginfo=unpacked --check-cfg cfg(docsrs,test)"),
        "{target_line}"
    );
    assert!(
        target_line.contains(
            "--out-dir $T/aarch64-apple-darwin/debug/build/util/$H/out \
             --target aarch64-apple-darwin -C linker=/opt/cross/ld -C incremental="
        ),
        "{target_line}"
    );
    assert!(
        target_line.ends_with(&format!(".rmeta --cfg flagged {UNUSED}")),
        "{target_line}"
    );
    let host_line = args(&s, &req, &plan, &cross, host[0]);
    assert!(host_line.contains("--out-dir $T/debug/build/util/$H/out -C incremental="));
    assert!(!host_line.contains("--target") && !host_line.contains("flagged"));
    assert!(!host_line.contains("linker=") && !host_line.contains("split-debuginfo"));
    // With `--target`, cargo leaves a host unit its debug information.
    assert!(host_line.contains("-C debuginfo=2"), "{host_line}");
    let invoker = Invoker::new(&req, &plan, &cross);
    let none = |_: usize| Some(Arc::new(BuildOutput::default()));
    let run = invoker
        .run_script(one(&plan, &req, "app", "build script run"), &none)
        .unwrap();
    assert_eq!(run.env_value("TARGET").unwrap(), "aarch64-apple-darwin");
    assert_eq!(run.env_value("HOST").unwrap(), "x86_64-unknown-linux-gnu");
    assert_eq!(run.env_value("CARGO_CFG_TARGET_OS").unwrap(), "macos");
    assert_eq!(
        run.env_value("CARGO_ENCODED_RUSTFLAGS").unwrap(),
        "--cfg\u{1f}flagged"
    );
    assert_eq!(run.env_value("RUSTC_LINKER").unwrap(), "/opt/cross/ld");
    // The script itself is a host program.
    assert!(
        normalize(&s, &plan, &run.program.display().to_string())
            .starts_with("$T/debug/build/app/$H/out/")
    );
    assert!(
        normalize(
            &s,
            &plan,
            &run.env_value("OUT_DIR").unwrap().to_string_lossy()
        )
        .starts_with("$T/aarch64-apple-darwin/debug/build/app/$H/out")
    );
    let sys_script = invoker
        .run_script(one(&plan, &req, "sys", "build script run"), &none)
        .unwrap();
    assert_eq!(
        sys_script.env_value("TARGET").unwrap(),
        "aarch64-apple-darwin"
    );

    // Different features on the two sides are different units even
    // without `--target`.
    let mut packages = packages;
    let util = packages.iter_mut().find(|p| p.id.name == "util").unwrap();
    util.host = Some(Activation {
        features: vec!["build-only".to_string()],
        deps: util.target.as_ref().unwrap().deps.clone(),
    });
    let mut req = s.request(packages, app_bin(&s));
    req.profiles = Profiles::default();
    let plan = Plan::new(&req, &compiler).unwrap();
    assert_eq!(count(&plan, &req, "util"), 2);
    assert_eq!(count(&plan, &req, "deep"), 1);
}

#[test]
fn unit_hashes_change_when_they_should() {
    let s = workspace("plan-hash");
    let compiler = linux();
    let base = s.request(workspace_packages(&s, &["default", "fast"]), app_bin(&s));
    let hashes = |req: &Request, compiler: &Compiler| -> Vec<(String, String, String)> {
        let plan = Plan::new(req, compiler).unwrap();
        (0..plan.units.len())
            .map(|unit| {
                let of = &plan.units[unit];
                let label = format!(
                    "{} {} {:?}",
                    req.packages[of.pkg].id.name,
                    plan.describe(req, unit),
                    of.mode
                );
                (label, of.hash.clone(), of.metadata.clone())
            })
            .collect()
    };
    let first = hashes(&base, &compiler);
    let changed = |other: &[(String, String, String)]| -> BTreeSet<String> {
        assert_eq!(first.len(), other.len());
        first
            .iter()
            .zip(other)
            .filter(|(a, b)| a.1 != b.1)
            .map(|(a, _)| a.0.split(" Build").next().unwrap().to_string())
            .collect()
    };
    let all: BTreeSet<String> = first
        .iter()
        .map(|unit| unit.0.split(" Build").next().unwrap().to_string())
        .collect();

    // The same request, the same hashes: 16 hexadecimal digits each, all
    // different.
    assert_eq!(hashes(&base, &compiler), first);
    let distinct: BTreeSet<&String> = first.iter().map(|unit| &unit.1).collect();
    assert_eq!(distinct.len(), first.len());
    assert!(
        first
            .iter()
            .all(|unit| { unit.1.len() == 16 && unit.1.bytes().all(|b| b.is_ascii_hexdigit()) })
    );

    // The `test` profile is `dev` unless the manifest sets it apart: what
    // was built for one is used for the other.
    let mut test = base.clone();
    test.profile = "test".to_string();
    assert_eq!(changed(&hashes(&test, &compiler)), set(&[]));

    // What does not change what is built does not change the hashes.
    let mut same = base.clone();
    same.verbosity = Verbosity::Quiet;
    same.color = true;
    same.short_messages = true;
    same.sched.jobs = 1;
    same.cargo_exe = None;
    same.target_dir = s.target_dir.join("elsewhere");
    assert_eq!(hashes(&same, &compiler), first);

    // The features of one package: that package, and what links it.
    let other = s.request(workspace_packages(&s, &["default"]), app_bin(&s));
    assert_eq!(
        changed(&hashes(&other, &compiler)),
        set(&[
            "app build script",
            "app build script RunBuildScript",
            "app lib",
            "app bin \"app\"",
        ])
    );

    // The compiler: everything.
    let mut newer = compiler.clone();
    newer.version.verbose = newer.version.verbose.replace("1.101.0", "1.102.0");
    assert_eq!(changed(&hashes(&base, &newer)), all);

    // The profile: everything it applies to.
    let mut release = base.clone();
    release.profile = "release".to_string();
    assert_eq!(hashes(&release, &compiler).len(), 12);

    // The flags: everything, but the `-C metadata` hashes stay, so that
    // symbol names do.
    let mut flagged = base.clone();
    flagged.rustflags = vec!["-Cdebug-assertions".to_string()];
    let with_flags = hashes(&flagged, &compiler);
    assert_eq!(changed(&with_flags), all);
    assert!(first.iter().zip(&with_flags).all(|(a, b)| a.2 == b.2));

    // A dependency's version: the dependency and its dependents.
    let mut bumped = base.clone();
    let deep_id = s.id("deep");
    let new_id = PackageId::new("deep", "0.5.1", deep_id.source.clone());
    for package in &mut bumped.packages {
        if package.id == deep_id {
            package.id = new_id.clone();
        }
        for dep in &mut package.target.as_mut().unwrap().deps {
            if dep.package == deep_id {
                dep.package = new_id.clone();
            }
        }
    }
    let after = changed(&hashes(&bumped, &compiler));
    assert!(after.contains("deep lib") && after.contains("util lib"));
    assert!(after.contains("app bin \"app\"") && after.contains("mac lib"));
    assert!(!after.contains("sys lib") && !after.contains("sys build script"));
}

#[test]
fn registry_packages_and_wrappers() {
    let s = workspace("plan-registry");
    let mut packages = workspace_packages(&s, &["default", "fast"]);
    let deep = packages.iter_mut().find(|p| p.id.name == "deep").unwrap();
    deep.kind = PackageKind::Registry;
    let mut req = s.request(packages, app_bin(&s));
    req.incremental = None;
    req.toolchain.wrapper = Some(PathBuf::from("sccache"));
    req.toolchain.workspace_wrapper = Some(PathBuf::from("clippy-driver"));
    let compiler = linux();
    let plan = Plan::new(&req, &compiler).unwrap();
    let invoker = Invoker::new(&req, &plan, &compiler);
    let none = |_: usize| Some(Arc::new(BuildOutput::default()));

    // Not local: the full path from the package's directory, lints
    // capped, never incremental, only the general wrapper.
    let deep = invoker
        .compile(one(&plan, &req, "deep", "lib"), &none)
        .unwrap();
    assert_eq!(deep.program, PathBuf::from("sccache"));
    assert_eq!(deep.cwd, s.root.join("deep"));
    let line = normalize(&s, &plan, &deep.args_lossy().join(" "));
    assert!(
        line.starts_with("rustc --crate-name deep --edition=2021 $WS/deep/src/lib.rs "),
        "{line}"
    );
    assert!(
        line.ends_with(&format!("-C strip=debuginfo --cap-lints allow {UNUSED}")),
        "{line}"
    );
    assert!(!line.contains("incremental"), "{line}");
    assert_eq!(
        plan.package_label(&req, one(&plan, &req, "deep", "lib")),
        "deep v0.5.0"
    );
    // From git: the repository and the start of the commit.
    let mut git = req.packages.clone();
    let deep = git.iter_mut().find(|p| p.id.name == "deep").unwrap();
    deep.id.source = "git+https://host/repo?tag=v1#0123456789abcdef".to_string();
    assert_eq!(
        super::unit::package_label(deep),
        "deep v0.5.0 (https://host/repo?tag=v1#01234567)"
    );

    let util = invoker
        .compile(one(&plan, &req, "util", "lib"), &none)
        .unwrap();
    let line = util.args_lossy().join(" ");
    assert!(
        line.starts_with("clippy-driver rustc --crate-name util "),
        "{line}"
    );
    assert!(!line.contains("cap-lints") && line.contains("incremental"));
    let run = invoker
        .run_script(one(&plan, &req, "app", "build script run"), &none)
        .unwrap();
    assert_eq!(run.env_value("RUSTC_WRAPPER").unwrap(), "sccache");
    assert_eq!(
        run.env_value("RUSTC_WORKSPACE_WRAPPER").unwrap(),
        "clippy-driver"
    );
    assert!(
        util.display(false)
            .contains(" --check-cfg 'cfg(docsrs,test)' ")
    );
    assert!(
        util.display(true).starts_with("CARGO_PKG_NAME=util ")
            || util.display(true).contains(" CARGO_PKG_NAME=util ")
    );

    // The fingerprint does not see how diagnostics are shown.
    let mut short = req.clone();
    short.short_messages = true;
    let short_plan = Plan::new(&short, &compiler).unwrap();
    let short_util = Invoker::new(&short, &short_plan, &compiler)
        .compile(one(&short_plan, &short, "util", "lib"), &none)
        .unwrap();
    assert_ne!(short_util.args, util.args);
    assert_eq!(
        fingerprint::invocation_hash(&short_util, "v"),
        fingerprint::invocation_hash(&util, "v")
    );
}

#[test]
fn doc_and_doctest_units() {
    let s = workspace("plan-doc");
    let mut packages = workspace_packages(&s, &["default", "fast"]);
    // A path dependency outside the workspace: no wrapper for it.
    let deep = packages.iter_mut().find(|p| p.id.name == "deep").unwrap();
    deep.kind = PackageKind::Path;
    let roots = vec![s.root(
        "app",
        &[
            (TargetKind::Lib, "app", Mode::Doc),
            (TargetKind::Bin, "app", Mode::Doc),
            (TargetKind::Lib, "app", Mode::Doctest),
        ],
    )];
    let mut req = s.request(packages, roots);
    req.incremental = None;
    req.rustdocflags = vec!["--cfg".to_string(), "zed".to_string()];
    req.doctest = DoctestOptions {
        color: "auto".to_string(),
        runner: Some((PathBuf::from("qemu"), vec!["-L".to_string()])),
        test_args: vec!["name".into(), "--nocapture".into()],
    };
    let compiler = linux();
    let plan = Plan::new(&req, &compiler).unwrap();
    let invoker = Invoker::new(&req, &plan, &compiler);
    let none = |_: usize| Some(Arc::new(BuildOutput::default()));
    let line = |invocation: Invocation| normalize(&s, &plan, &invocation.args_lossy().join(" "));

    // The documentation of the library: its dependencies are checked (a
    // procedural macro is built) and documented.
    for package in ["deep", "util", "mac", "sys"] {
        one(&plan, &req, package, "lib doc");
    }
    let lib_doc = one(&plan, &req, "app", "lib doc");
    assert_eq!(plan.short_name(&req, lib_doc), "app(doc)");
    let doc = invoker.doc(lib_doc, &none).unwrap();
    assert_eq!(doc.program, PathBuf::from("rustdoc"));
    assert_eq!(doc.cwd, s.root);
    assert_eq!(doc.env_value("CARGO_CRATE_NAME").unwrap(), "app");
    assert!(doc.env_value("OUT_DIR").is_some());
    assert_eq!(
        line(doc),
        format!(
            "--edition=2021 --crate-type lib --crate-name app app/src/lib.rs -o $T/doc \
             {APP_CFG} {DOC_COMMON} -C metadata=$M -L dependency=$T/debug/build/deep/$H/out \
             --extern mac=$T/debug/build/mac/$H/out/libmac-$H.so \
             --extern sys=$T/debug/build/sys/$H/out/libsys-$H.rmeta \
             --extern util=$T/debug/build/util/$H/out/libutil-$H.rmeta \
             --cfg zed --crate-version 0.1.0"
        )
    );
    // A program: its private items too, and the library by its metadata.
    let bin_doc = one(&plan, &req, "app", "bin \"app\" doc");
    let text = line(invoker.doc(bin_doc, &none).unwrap());
    assert!(
        text.starts_with("--edition=2021 --crate-type bin --crate-name app app/src/main.rs -o "),
        "{text}"
    );
    assert!(
        text.contains(" --extern app=$T/debug/build/app/$H/out/libapp-$H.rmeta "),
        "{text}"
    );
    assert!(
        text.ends_with(
            " --document-private-items -Arustdoc::private-intra-doc-links --cfg zed \
             --crate-version 0.1.0"
        ),
        "{text}"
    );
    assert!(
        plan.units[bin_doc]
            .deps
            .iter()
            .any(|dep| dep.unit == lib_doc)
    );
    assert_eq!(
        invoker.outputs(lib_doc).unwrap()[0].path,
        s.target_dir.join("doc").join("app").join("index.html")
    );

    // The documentation tests: against the library as an rlib.
    let doctest = one(&plan, &req, "app", "lib doctest");
    let test = invoker.doctest(doctest, &none).unwrap();
    assert_eq!(test.cwd, s.root);
    assert_eq!(
        line(test),
        format!(
            "--edition=2021 --crate-type lib --color auto --crate-name app --test app/src/lib.rs \
             --test-run-directory $WS/app --test-runtool qemu --test-runtool-arg -L \
             --test-args name --test-args --nocapture \
             --extern app=$T/debug/build/app/$H/out/libapp-$H.rlib \
             --extern mac=$T/debug/build/mac/$H/out/libmac-$H.so \
             --extern sys=$T/debug/build/sys/$H/out/libsys-$H.rlib \
             --extern util=$T/debug/build/util/$H/out/libutil-$H.rlib \
             -L dependency=$T/debug/build/deep/$H/out \
             -L dependency=$T/debug/build/mac/$H/out \
             -L dependency=$T/debug/build/sys/$H/out \
             -L dependency=$T/debug/build/util/$H/out -C embed-bitcode=no {APP_CFG} \
             --cfg zed --error-format human"
        )
    );

    // Without the dependencies' documentation.
    let mut alone = req.clone();
    alone.doc.no_deps = true;
    alone.doc.private_items = true;
    let alone_plan = Plan::new(&alone, &compiler).unwrap();
    assert!(find(&alone_plan, &alone, "util", "lib doc").is_empty());
    assert!(!find(&alone_plan, &alone, "util", "lib").is_empty());
    let unit = one(&alone_plan, &alone, "app", "lib doc");
    let text = Invoker::new(&alone, &alone_plan, &compiler)
        .doc(unit, &none)
        .unwrap()
        .args_lossy()
        .join(" ");
    assert!(
        text.contains(" --document-private-items --cfg zed "),
        "{text}"
    );

    // With the dependencies' documentation, only the packages the command
    // names show their private items, as in cargo: the documentation of a
    // dependency is the same unit with and without the option.
    let mut private = req.clone();
    private.doc.private_items = true;
    let private_plan = Plan::new(&private, &compiler).unwrap();
    let unit = one(&private_plan, &private, "util", "lib doc");
    let text = Invoker::new(&private, &private_plan, &compiler)
        .doc(unit, &none)
        .unwrap()
        .args_lossy()
        .join(" ");
    assert!(!text.contains("--document-private-items"), "{text}");

    // A workspace wrapper is part of what a member's units are, and of
    // nothing else's: what it does not compile is shared.
    let mut wrapped = req.clone();
    wrapped.toolchain.workspace_wrapper = Some(PathBuf::from("clippy-driver"));
    let wrapped_plan = Plan::new(&wrapped, &compiler).unwrap();
    let hash = |plan: &Plan, req: &Request, package: &str| {
        let units = find(plan, req, package, "lib");
        units
            .iter()
            .map(|&unit| plan.units[unit].hash.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        hash(&plan, &req, "deep"),
        hash(&wrapped_plan, &wrapped, "deep")
    );
    assert_ne!(
        hash(&plan, &req, "util"),
        hash(&wrapped_plan, &wrapped, "util")
    );
}

#[test]
fn default_selection() {
    let s = workspace("plan-defaults");
    s.write(
        "app/Cargo.toml",
        &manifest(
            "app",
            "0.1.0",
            "[lib]\ntest = false\n[[example]]\nname = \"ex\"\n[[example]]\nname = \"tested\"\n\
             path = \"examples/ex.rs\"\ntest = true\n[[bench]]\nname = \"b\"\npath = \"src/main.rs\"\n",
        ),
    );
    let package = s.package("app");
    let names = |intent| -> Vec<String> {
        Selected::defaults(&package, intent)
            .into_iter()
            .map(|sel| {
                assert!(!sel.explicit);
                format!("{:?} {} {:?}", sel.kind, sel.name, sel.mode)
            })
            .collect()
    };
    assert_eq!(names(Intent::Build), ["Lib app Build", "Bin app Build"]);
    assert_eq!(names(Intent::Check), ["Lib app Check", "Bin app Check"]);
    assert_eq!(
        names(Intent::Test),
        [
            "Bin app Test",
            "Example ex Build",
            "Example tested Test",
            "Test it Test",
        ]
    );
    assert_eq!(
        names(Intent::Bench),
        ["Lib app Test", "Bin app Test", "Bench b Test"]
    );
}

/// Not a test: prints what would be run for the workspace `ORACLE_WS`
/// (laid out as `workspace` above), to compare by hand with
/// `cargo build -v`. `ORACLE_MODE` is `build`, `test`, `release` or
/// `release-target`.
#[test]
#[ignore = "a tool for comparing with cargo by hand"]
fn oracle_dump() {
    let Some(root) = std::env::var_os("ORACLE_WS") else {
        return;
    };
    let root = PathBuf::from(root);
    let s = Scratch {
        _tmp: TempDir::new("oracle"),
        target_dir: root.parent().unwrap().join("ship-target"),
        root,
    };
    let packages = workspace_packages(&s, &["default", "fast"]);
    let mode = std::env::var("ORACLE_MODE").unwrap_or_default();
    let intent = if mode == "test" {
        Intent::Test
    } else {
        Intent::Build
    };
    let roots = packages
        .iter()
        .map(|package| Root {
            package: package.id.clone(),
            targets: Selected::defaults(&package.manifest, intent),
        })
        .collect();
    let mut req = s.request(packages, roots);
    req.incremental = None;
    if mode == "test" {
        req.profile = "test".to_string();
    }
    let compiler = query_compiler(&req).unwrap();
    if mode == "release" {
        req.profile = "release".to_string();
    }
    if mode == "release-target" {
        req.profile = "release".to_string();
        req.target = Some(compiler.version.host.clone());
        req.rustflags = vec!["--cfg".to_string(), "foo".to_string()];
    }
    let compiler = query_compiler(&req).unwrap();
    let plan = Plan::new(&req, &compiler).unwrap();
    let invoker = Invoker::new(&req, &plan, &compiler);
    let said = |run: usize| {
        let name = &req.packages[plan.units[run].pkg].id.name;
        let text = if name == "app" {
            "cargo::rustc-cfg=has_gen\ncargo::rustc-check-cfg=cfg(has_gen)\n\
             cargo::rustc-env=APP_ENV=hello\n"
        } else {
            "cargo::metadata=include=/some/include\ncargo:root=/legacy/root\n"
        };
        Some(Arc::new(BuildOutput::parse(text, "x").unwrap()))
    };
    for (unit, of) in plan.units.iter().enumerate() {
        let invocation = if of.mode == UnitMode::RunBuildScript {
            invoker.run_script(unit, &said).unwrap()
        } else {
            invoker.compile(unit, &said).unwrap()
        };
        println!("CWD {}", invocation.cwd.display());
        println!("RUN {}", invocation.display(false));
        let mut env = invocation.env.clone();
        env.sort();
        for (name, value) in env {
            println!("ENV {name}={}", value.to_string_lossy());
        }
    }
}
