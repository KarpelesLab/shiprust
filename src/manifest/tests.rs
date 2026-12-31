//! Tests of the manifest reader, on fixtures written under the temporary
//! directory.

use super::*;
use std::fs;
use std::path::{Path, PathBuf};

/// A directory of its own for a test, removed when dropped.
struct Fixture(PathBuf);

impl Fixture {
    fn new(tag: &str) -> Fixture {
        let dir =
            std::env::temp_dir().join(format!("ship-test-manifest-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Fixture(dir)
    }

    /// The path of `rel` (written with `/`) in the fixture.
    fn path(&self, rel: &str) -> PathBuf {
        let mut path = self.0.clone();
        path.extend(rel.split('/').filter(|part| !part.is_empty()));
        path
    }

    fn write(&self, rel: &str, text: &str) {
        let file = self.path(rel);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }

    /// Creates empty files.
    fn touch(&self, rels: &[&str]) {
        for rel in rels {
            self.write(rel, "");
        }
    }

    /// A package manifest named `name` (edition 2021) in `dir`, with `extra`
    /// appended after the `[package]` keys, and an empty `src/lib.rs`.
    fn package(&self, dir: &str, name: &str, extra: &str) {
        self.write(
            &format!("{dir}/Cargo.toml"),
            &format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{extra}"
            ),
        );
        self.touch(&[&format!("{dir}/src/lib.rs")]);
    }

    fn load(&self) -> Result<Workspace, Error> {
        Workspace::load(&self.0, None)
    }

    /// The only package of a fixture that is a single package.
    fn single(&self) -> Package {
        let ws = self.load().unwrap();
        assert_eq!(ws.members.len(), 1);
        ws.members.into_iter().next().unwrap()
    }

    /// The message of the error loading the fixture gives.
    fn error(&self) -> String {
        match self.load() {
            Ok(_) => panic!("the fixture loaded"),
            Err(e) => e.to_string(),
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A fixture holding one package with `extra` in its manifest.
fn package(tag: &str, extra: &str) -> Fixture {
    let fx = Fixture::new(tag);
    fx.package("", "p", extra);
    fx
}

/// `(kind, name, path relative to the package)` of every target.
fn targets(package: &Package) -> Vec<(TargetKind, String, String)> {
    package
        .targets
        .iter()
        .map(|t| {
            let rel = relative_to(&t.path, &package.dir);
            let rel: Vec<String> = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect();
            (t.kind, t.name.clone(), rel.join("/"))
        })
        .collect()
}

fn target<'a>(package: &'a Package, kind: TargetKind, name: &str) -> &'a Target {
    package
        .targets
        .iter()
        .find(|t| t.kind == kind && t.name == name)
        .unwrap_or_else(|| panic!("no {kind:?} target named {name}"))
}

fn dep<'a>(package: &'a Package, name: &str) -> &'a Dependency {
    package
        .dependencies
        .iter()
        .find(|d| d.name == name)
        .unwrap_or_else(|| panic!("no dependency named {name}"))
}

fn messages(warnings: &[Warning]) -> Vec<&str> {
    warnings.iter().map(|w| w.message.as_str()).collect()
}

fn names(packages: &[Package]) -> Vec<&str> {
    packages.iter().map(|p| p.name.as_str()).collect()
}

fn t(kind: TargetKind, name: &str, path: &str) -> (TargetKind, String, String) {
    (kind, name.to_string(), path.to_string())
}

use TargetKind::{Bench, Bin, CustomBuild, Example, Lib, Test};

// ---------------------------------------------------------------- this repo

#[test]
fn this_repository_loads_as_cargo_sees_it() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let ws = Workspace::load(dir, None).unwrap();
    assert_eq!(ws.root_dir, dir);
    assert_eq!(ws.members.len(), 1);
    assert_eq!(ws.current, Some(0));
    assert_eq!(ws.resolver, Resolver::V3);
    assert!(ws.unsupported().is_empty(), "{:?}", ws.unsupported());
    assert!(ws.warnings().is_empty(), "{:?}", ws.warnings());

    let package = &ws.members[0];
    assert_eq!(package.name, "shiprust");
    assert_eq!(package.edition, Edition::E2024);
    assert_eq!(package.readme.as_deref(), Some("README.md"));
    let found = targets(package);
    assert!(found.contains(&t(Bin, "ship", "src/main.rs")), "{found:?}");
    assert!(found.contains(&t(CustomBuild, "build-script-build", "build.rs")));
    for test in ["gc", "target", "toolchain"] {
        assert!(found.contains(&t(Test, test, &format!("tests/{test}.rs"))));
    }
    // `src/main.rs` belongs to the declared `ship`, not to a `shiprust` bin.
    assert_eq!(package.targets_of(Bin).count(), 1);
    assert!(package.lib().is_none());

    let toml = dep(package, "toml");
    assert_eq!(toml.kind, DepKind::Normal);
    assert!(toml.version_req.is_some());
    let libc = dep(package, "libc");
    assert!(libc.target.as_deref().unwrap().starts_with("cfg("));
}

// ------------------------------------------------------------ package table

#[test]
fn package_defaults() {
    let fx = Fixture::new("defaults");
    fx.write("Cargo.toml", "[package]\nname = \"bare\"\n");
    fx.touch(&["src/lib.rs", "README.txt"]);
    let p = fx.single();
    assert_eq!(p.version, "0.0.0");
    assert_eq!(p.edition, Edition::E2015);
    assert_eq!(p.readme.as_deref(), Some("README.txt"));
    assert_eq!(p.publish, Publish::Anywhere);
    assert!(p.authors.is_empty() && p.rust_version.is_none() && p.links.is_none());
    assert_eq!(p.manifest_path, fx.path("Cargo.toml"));
    assert_eq!(p.dir, fx.0);
}

#[test]
fn package_fields() {
    let fx = Fixture::new("fields");
    fx.write(
        "Cargo.toml",
        r#"
[package]
name = "full"
version = "1.2.3-rc.1+build5"
edition = "2018"
rust-version = "1.70"
authors = ["A <a@example.com>", "B"]
description = "d"
homepage = "h"
documentation = "doc"
repository = "r"
license = "MIT"
license-file = "LICENSE"
readme = "docs/R.md"
links = "z"
build = "tools/build.rs"
default-run = "full"
publish = ["internal"]
resolver = "2"
keywords = ["k"]
exclude = ["x"]

[package.metadata.anything]
goes = true
"#,
    );
    fx.touch(&["src/main.rs", "README.md"]);
    let p = fx.single();
    assert_eq!(p.version, "1.2.3-rc.1+build5");
    assert_eq!(p.edition, Edition::E2018);
    assert_eq!(p.rust_version.as_deref(), Some("1.70"));
    assert_eq!(p.authors, ["A <a@example.com>", "B"]);
    assert_eq!(p.description.as_deref(), Some("d"));
    assert_eq!(p.homepage.as_deref(), Some("h"));
    assert_eq!(p.documentation.as_deref(), Some("doc"));
    assert_eq!(p.repository.as_deref(), Some("r"));
    assert_eq!(p.license.as_deref(), Some("MIT"));
    assert_eq!(p.license_file.as_deref(), Some("LICENSE"));
    assert_eq!(p.readme.as_deref(), Some("docs/R.md"));
    assert_eq!(p.links.as_deref(), Some("z"));
    assert_eq!(p.default_run.as_deref(), Some("full"));
    assert_eq!(p.publish, Publish::Registries(vec!["internal".into()]));
    assert_eq!(p.build_script().unwrap().path, fx.path("tools/build.rs"));
    assert_eq!(p.build_script().unwrap().name, "build-script-build");
    assert!(p.warnings.is_empty(), "{:?}", p.warnings);
}

#[test]
fn readme_and_publish_booleans() {
    let fx = package("readme-false", "readme = false\npublish = false\n");
    fx.touch(&["README.md"]);
    let p = fx.single();
    assert_eq!(p.readme, None);
    assert_eq!(p.publish, Publish::Never);

    let fx = package("readme-true", "readme = true\npublish = []\n");
    let p = fx.single();
    assert_eq!(p.readme.as_deref(), Some("README.md"));
    assert_eq!(p.publish, Publish::Never);
}

#[test]
fn package_errors_name_the_file_and_the_key() {
    let fx = package("bad-edition", "");
    fx.write(
        "Cargo.toml",
        "[package]\nname = \"p\"\nedition = \"2022\"\n",
    );
    let err = fx.load().unwrap_err();
    assert_eq!(err.file, fx.path("Cargo.toml"));
    assert_eq!(err.key.as_deref(), Some("package.edition"));
    let text = err.to_string();
    assert!(
        text.contains("Cargo.toml") && text.contains("`package.edition`"),
        "{text}"
    );
    assert!(text.contains("2022"), "{text}");

    for (tag, manifest, wanted) in [
        (
            "bad-name",
            "[package]\nname = \"a b\"\n",
            "invalid character ` `",
        ),
        (
            "digit-name",
            "[package]\nname = \"1p\"\n",
            "cannot start with a digit",
        ),
        (
            "no-name",
            "[package]\nversion = \"1.0.0\"\n",
            "missing field `name`",
        ),
        (
            "bad-version",
            "[package]\nname = \"p\"\nversion = \"1.0\"\n",
            "not a version",
        ),
        (
            "bad-type",
            "[package]\nname = \"p\"\nversion = 1\n",
            "expected a string",
        ),
        (
            "bad-rust",
            "[package]\nname = \"p\"\nrust-version = \"1.70-beta\"\n",
            "not a Rust version",
        ),
        (
            "no-table",
            "[features]\na = []\n",
            "virtual manifest specifies a `features`",
        ),
        (
            "nothing",
            "",
            "missing either a `[package]` or a `[workspace]`",
        ),
        ("not-toml", "[package\n", "failed to parse the manifest"),
    ] {
        let fx = Fixture::new(tag);
        fx.write("Cargo.toml", manifest);
        fx.touch(&["src/lib.rs"]);
        let text = fx.error();
        assert!(text.contains(wanted), "{tag}: {text}");
    }

    let text = package("links", "links = \"z\"\n").error();
    assert!(
        text.contains("does not have a custom build script"),
        "{text}"
    );
    let text = package("default-run", "default-run = \"nope\"\n").error();
    assert!(
        text.contains("default-run target `nope` not found"),
        "{text}"
    );
}

#[test]
fn unused_keys_are_warnings() {
    let fx = package(
        "unused",
        r#"wat = 1
[lib]
bar = 2
[[bin]]
name = "b"
path = "src/b.rs"
filename = "x"
[dependencies]
d = { version = "1", nope = true, public = true }
[target.'cfg(unix)']
oops = 1
[profile.dev]
frobnicate = 1
[top]
x = 1
[badges]
maintenance = { status = "none" }
"#,
    );
    let ws = fx.load().unwrap();
    let all = ws.warnings();
    let found: Vec<&str> = all.iter().map(|w| w.message.as_str()).collect();
    for wanted in [
        "unused manifest key: package.wat",
        "unused manifest key: lib.bar",
        "unused manifest key: bin.0.filename",
        "unused manifest key: dependencies.d.nope",
        "unused manifest key: target.cfg(unix).oops",
        "unused manifest key: profile.dev.frobnicate",
        "unused manifest key: top",
    ] {
        assert!(found.contains(&wanted), "{wanted} not in {found:?}");
    }
    assert!(
        found
            .iter()
            .any(|m| m.starts_with("ignoring `public` on dependency d"))
    );
    assert_eq!(found.len(), 8, "{found:?}");
    assert!(ws.unsupported().is_empty());
    assert_eq!(all[0].file, fx.path("Cargo.toml"));
}

/// Every warning of a build, as cargo 1.101 prints them for this manifest.
#[test]
fn warnings_are_in_cargos_words_and_order() {
    let fx = Fixture::new("cargo-warnings");
    fx.write(
        "Cargo.toml",
        r#"zork = 1
[project]
name = "x"
version = "0.1.0"
zz = 1
license = { workspace = true, foo = 1 }
[lib]
crate_type = ["lib"]
aa = 1
[[test]]
name = "t"
path = "src/lib.rs"
proc_macro = false
edition = "2018"
[dependencies]
l = { path = "l", default_features = false, k = 1 }
w = { workspace = true, default-features = false }
[dev_dependencies]
l = { path = "l", default_features = false, default-features = false, public = true, "a b" = 1 }
[target."cfg(unix)".build_dependencies]
l = { path = "l" }
[target."cfg(any(test,feature=\"a\"))".dependencies]
l = { path = "l", version = "0.1.0+m", k = 1 }
[lints.rust]
unused = { level = "warn", foo = 1 }
[lints.zz]
[profile.dev]
foo = 1
[profile.test]
panic = "abort"
[workspace]
q = 1
[workspace.package]
license = "MIT"
q = 1
[workspace.dependencies]
w = { path = "l", package = "l", default_features = true, k = 1 }
[workspace.lints.yy]
"#,
    );
    fx.package("l", "l", "");
    fx.touch(&["src/lib.rs"]);
    let ws = fx.load().unwrap();
    let found = ws.manifest_warnings();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].file, Path::new("Cargo.toml"));
    assert_eq!(found[0].package.as_deref(), Some("x"));
    let old = |old: &str, new: &str, place: &str| {
        format!(
            "`{old}` is deprecated in favor of `{new}` and will not work in the 2024 \
             edition\n(in the {place})"
        )
    };
    let tool = |name: &str| {
        format!(
            "unrecognized lint tool `lints.{name}`, specifying unrecognized tools may break in \
             the future.\nsupported tools: cargo, clippy, rust, rustdoc"
        )
    };
    let unused = |key: &str| format!("unused manifest key: {key}");
    let lib = fx.path("src/lib.rs");
    let wanted = [
        tool("yy"),
        unused("workspace.dependencies.w.k"),
        old("crate_type", "crate-type", "`x` library target"),
        old("proc_macro", "proc-macro", "`t` test target"),
        old("default_features", "default-features", "`l` dependency"),
        "`default-features` is ignored for w, since `default-features` was true for \
         `workspace.dependencies.w`; overriding workspace `default-features` to false requires \
         Rust 1.99+ and the 2024 edition"
            .to_string(),
        old("default_features", "default-features", "`w` dependency"),
        old("dev_dependencies", "dev-dependencies", "`x` package"),
        "`default_features` is redundant with `default-features`, preferring \
         `default-features` in the `l` dependency"
            .to_string(),
        "'public' specifier can only be used on regular dependencies, not dev-dependencies"
            .to_string(),
        old(
            "build_dependencies",
            "build-dependencies",
            "`cfg(unix)` platform target",
        ),
        "`package.edition` is unspecified, defaulting to `2015` while the latest is `2024`"
            .to_string(),
        "`[project]` is deprecated in favor of `[package]`".to_string(),
        "`edition` is set on test `t` which is deprecated".to_string(),
        format!(
            "file `{}` found to be present in multiple build targets:\n  * `lib` target \
             `x`\n  * `integration-test` target `t`",
            lib.display()
        ),
        unused("dependencies.l.k"),
        unused("dev-dependencies.l.a b"),
        "Found `test` in `target.'cfg(...)'.dependencies`. This value is not supported for \
         selecting dependencies and will not work as expected. To learn more visit \
         https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html\
         #platform-specific-dependencies"
            .to_string(),
        "Found `feature = ...` in `target.'cfg(...)'.dependencies`. This key is not supported \
         for selecting dependencies and will not work as expected. Use the [features] section \
         instead: https://doc.rust-lang.org/cargo/reference/features.html"
            .to_string(),
        unused("target.cfg(any(test, feature = \"a\")).dependencies.l.k"),
        "version requirement `0.1.0+m` for dependency `l` includes semver metadata which will \
         be ignored, removing the metadata is recommended to avoid confusion"
            .to_string(),
        unused("`lints.rust.unused.foo`"),
        tool("zz"),
        "`panic` setting is ignored for `test` profile".to_string(),
        unused("lib.aa"),
        unused("profile.dev.foo"),
        unused("project.license.foo"),
        unused("project.zz"),
        unused("workspace.package.q"),
        unused("workspace.q"),
        unused("zork"),
    ];
    for (found, wanted) in found[0].messages.iter().zip(&wanted) {
        assert_eq!(found, wanted);
    }
    assert_eq!(found[0].messages.len(), wanted.len());
    assert_eq!(ws.notices().count(), 0);
}

#[test]
fn underscore_keys_are_errors_in_the_2024_edition() {
    for (extra, key, place) in [
        (
            "[lib]\ncrate_type = [\"lib\"]",
            "crate_type",
            "`p` library target",
        ),
        (
            "[lib]\nproc_macro = false\nproc-macro = false",
            "proc_macro",
            "`p` library target",
        ),
        ("[dev_dependencies]", "dev_dependencies", "`p` package"),
        (
            "[target.'cfg(unix)'.build_dependencies]",
            "build_dependencies",
            "`cfg(unix)` platform target",
        ),
        (
            "[dependencies]\nl = { version = \"1\", default_features = false }",
            "default_features",
            "`l` dependency",
        ),
        (
            "[dependencies]\nl.workspace = true\n[workspace.dependencies]\nl = { version = \"1\", \
             default_features = false }",
            "default_features",
            "`l` dependency",
        ),
    ] {
        let fx = Fixture::new("underscore-2024");
        fx.write(
            "Cargo.toml",
            &format!("[package]\nname = \"p\"\nedition = \"2024\"\n{extra}\n"),
        );
        fx.touch(&["src/lib.rs"]);
        let said = fx.error();
        let wanted = format!(
            "`{key}` is unsupported as of the 2024 edition; instead use `{}`\n(in the {place})",
            key.replace('_', "-")
        );
        assert!(said.ends_with(&wanted), "{extra}: {said}");
    }
}

#[test]
fn a_package_of_the_2024_edition_turns_inherited_default_features_off() {
    let fx = Fixture::new("override-2024");
    let manifest = "[dependencies]\nl = { workspace = true, default-features = false }\n\
                    [workspace.dependencies]\nl = \"1\"\n";
    fx.package("", "p", manifest);
    assert!(dep(&fx.single(), "l").default_features);
    fx.write(
        "Cargo.toml",
        &format!("[package]\nname = \"p\"\nedition = \"2024\"\n{manifest}"),
    );
    let p = fx.single();
    assert!(!dep(&p, "l").default_features);
    assert!(p.warnings.is_empty(), "{:?}", p.warnings);
}

#[test]
fn an_unspecified_edition_goes_by_the_rust_version() {
    for (rust_version, wanted) in [
        (None, Some("the latest is `2024`")),
        (Some("1.99"), Some("the latest is `2024`")),
        (Some("1.84"), Some("2021 is compatible with `rust-version`")),
        (
            Some("1.55.0"),
            Some("2018 is compatible with `rust-version`"),
        ),
        (Some("1.30"), None),
    ] {
        let found = super::package::unspecified_edition(rust_version);
        assert_eq!(found.as_deref(), wanted, "{rust_version:?}");
    }
}

#[test]
fn fields_of_a_patch_that_mean_nothing() {
    let fx = package(
        "patch-fields",
        "[patch.crates-io]\na = { path = \"a\", features = [\"f\"], default_features = false }\n\
         b = { path = \"b\", default-features = true, foo = 1 }\n",
    );
    let ws = fx.load().unwrap();
    let found: Vec<&str> = ws.patch_warnings().collect();
    assert_eq!(
        found,
        [
            "unused field in patch for `a`: `features`, `default-features`\n  |\n  = help: \
             configure `features`, `default-features` in the `dependencies` entry"
        ]
    );
    assert_eq!(
        ws.manifest_warnings()[0].messages,
        ["unused manifest key: patch.crates-io.b.foo"]
    );
}

#[test]
fn project_table_is_a_deprecated_package_table() {
    let fx = Fixture::new("project");
    fx.write(
        "Cargo.toml",
        "[project]\nname = \"old\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    fx.touch(&["src/lib.rs"]);
    let p = fx.single();
    assert_eq!(p.name, "old");
    assert_eq!(
        messages(&p.warnings),
        ["`[project]` is deprecated in favor of `[package]`"]
    );
    fx.write(
        "Cargo.toml",
        "[project]\nname = \"old\"\nedition = \"2024\"\n",
    );
    assert!(
        fx.error()
            .contains("`[project]` is not supported as of the 2024 Edition")
    );
}

// ------------------------------------------------------------------ targets

#[test]
fn targets_are_discovered() {
    let fx = Fixture::new("discover");
    fx.package("", "my-pkg", "");
    fx.touch(&[
        "src/main.rs",
        "src/bin/a.rs",
        "src/bin/multi/main.rs",
        "src/bin/multi/helper.rs",
        "src/bin/.hidden.rs",
        "src/bin/nomain/lib.rs",
        "examples/e1.rs",
        "examples/e2/main.rs",
        "examples/notes.txt",
        "tests/t1.rs",
        "tests/common/mod.rs",
        "tests/t2/main.rs",
        "benches/b1.rs",
        "build.rs",
    ]);
    let p = fx.single();
    assert_eq!(
        targets(&p),
        [
            t(Lib, "my_pkg", "src/lib.rs"),
            t(Bin, "my-pkg", "src/main.rs"),
            t(Bin, "a", "src/bin/a.rs"),
            t(Bin, "multi", "src/bin/multi/main.rs"),
            t(Example, "e1", "examples/e1.rs"),
            t(Example, "e2", "examples/e2/main.rs"),
            t(Test, "t1", "tests/t1.rs"),
            t(Test, "t2", "tests/t2/main.rs"),
            t(Bench, "b1", "benches/b1.rs"),
            t(CustomBuild, "build-script-build", "build.rs"),
        ]
    );
    // Names keep their hyphens; crate names do not.
    assert_eq!(target(&p, Bin, "my-pkg").crate_name(), "my_pkg");

    let lib = p.lib().unwrap();
    assert_eq!(lib.crate_types, ["lib"]);
    assert!(lib.test && lib.doctest && lib.bench && lib.doc && lib.harness);
    assert!(lib.is_linkable() && lib.doctestable() && !lib.proc_macro);
    let bin = target(&p, Bin, "a");
    assert_eq!(bin.crate_types, ["bin"]);
    assert!(bin.test && bin.bench && bin.doc && !bin.doctest);
    let example = target(&p, Example, "e1");
    assert!(!example.test && !example.bench && !example.doc);
    let test = target(&p, Test, "t1");
    assert!(test.test && !test.bench && !test.doc && test.harness);
    let bench = target(&p, Bench, "b1");
    assert!(!bench.test && bench.bench && !bench.doc);
    let build = p.build_script().unwrap();
    assert!(!build.test && !build.doc && build.edition == Edition::E2021);
}

#[test]
fn declared_targets_mix_with_discovered_ones() {
    let fx = Fixture::new("declared");
    fx.package(
        "",
        "pkg",
        r#"
[[bin]]
name = "a"
required-features = ["f"]
edition = "2018"
test = false

[[bin]]
name = "other"
path = "src/main.rs"

[[example]]
name = "e1"
crate-type = ["staticlib"]

[[test]]
name = "renamed"
path = "tests/t1.rs"
harness = false

[[bench]]
name = "b1"
bench = false

[features]
f = []
"#,
    );
    fx.touch(&[
        "src/main.rs",
        "src/bin/a.rs",
        "src/bin/b.rs",
        "examples/e1.rs",
        "examples/e2.rs",
        "tests/t1.rs",
        "tests/t2.rs",
        "benches/b1.rs",
    ]);
    let p = fx.single();
    assert_eq!(
        targets(&p),
        [
            t(Lib, "pkg", "src/lib.rs"),
            // Declared first, then what discovery adds: `b`, but not a
            // second target for `src/main.rs` or for the name `a`.
            t(Bin, "a", "src/bin/a.rs"),
            t(Bin, "other", "src/main.rs"),
            t(Bin, "b", "src/bin/b.rs"),
            t(Example, "e1", "examples/e1.rs"),
            t(Example, "e2", "examples/e2.rs"),
            t(Test, "renamed", "tests/t1.rs"),
            t(Test, "t2", "tests/t2.rs"),
            t(Bench, "b1", "benches/b1.rs"),
        ]
    );
    let a = target(&p, Bin, "a");
    assert_eq!(a.required_features, ["f"]);
    assert_eq!(a.edition, Edition::E2018);
    assert!(!a.test);
    assert_eq!(target(&p, Bin, "b").edition, Edition::E2021);
    assert_eq!(target(&p, Example, "e1").crate_types, ["staticlib"]);
    assert!(!target(&p, Test, "renamed").harness);
    assert!(!target(&p, Bench, "b1").bench);
}

#[test]
fn auto_flags_turn_discovery_off() {
    let fx = Fixture::new("auto-off");
    fx.package(
        "",
        "pkg",
        r#"autobins = false
autoexamples = false
autotests = false
autobenches = false
build = false

[[bin]]
name = "only"
path = "src/bin/x.rs"
"#,
    );
    fx.touch(&[
        "src/main.rs",
        "src/bin/x.rs",
        "src/bin/y.rs",
        "examples/e.rs",
        "tests/t.rs",
        "benches/b.rs",
        "build.rs",
    ]);
    assert_eq!(
        targets(&fx.single()),
        [t(Lib, "pkg", "src/lib.rs"), t(Bin, "only", "src/bin/x.rs")]
    );

    let fx = Fixture::new("autolib-off");
    fx.package("", "pkg", "autolib = false\n");
    fx.touch(&["src/main.rs"]);
    assert_eq!(targets(&fx.single()), [t(Bin, "pkg", "src/main.rs")]);
}

#[test]
fn edition_2015_stops_discovering_a_kind_with_a_declared_target() {
    let fx = Fixture::new("e2015");
    fx.write(
        "Cargo.toml",
        "[package]\nname = \"old\"\nversion = \"0.1.0\"\n\n[[bin]]\nname = \"tool\"\n",
    );
    fx.touch(&[
        "src/lib.rs",
        "src/bin/tool.rs",
        "src/bin/extra.rs",
        "tests/t.rs",
    ]);
    let p = fx.single();
    assert_eq!(
        targets(&p),
        [
            t(Lib, "old", "src/lib.rs"),
            t(Bin, "tool", "src/bin/tool.rs"),
            // Only binaries are affected.
            t(Test, "t", "tests/t.rs"),
        ]
    );
    assert_eq!(p.warnings.len(), 2);
    assert!(
        p.warnings[1]
            .message
            .starts_with("`package.edition` is unspecified")
    );
    assert!(
        p.warnings[0].message.contains("src/bin/extra.rs")
            || p.warnings[0].message.contains("extra.rs")
    );

    // `autobins = true` brings discovery back.
    fx.write(
        "Cargo.toml",
        "[package]\nname = \"old\"\nversion = \"0.1.0\"\nautobins = true\n\n[[bin]]\nname = \"tool\"\n",
    );
    assert_eq!(fx.single().targets_of(Bin).count(), 2);

    // The 2015 edition also finds a binary at `src/<name>.rs`.
    let fx = Fixture::new("e2015-legacy");
    fx.write(
        "Cargo.toml",
        "[package]\nname = \"old\"\nversion = \"0.1.0\"\n\n[[bin]]\nname = \"tool\"\n",
    );
    fx.touch(&["src/tool.rs"]);
    assert_eq!(targets(&fx.single()), [t(Bin, "tool", "src/tool.rs")]);
}

#[test]
fn library_table() {
    let fx = package(
        "lib-table",
        "[lib]\nname = \"other_name\"\npath = \"src/the_lib.rs\"\ndoctest = false\ntest = false\ncrate-type = [\"cdylib\", \"rlib\"]\n",
    );
    let p = fx.single();
    let lib = p.lib().unwrap();
    assert_eq!(lib.name, "other_name");
    assert_eq!(lib.path, fx.path("src/the_lib.rs"));
    assert_eq!(lib.crate_types, ["cdylib", "rlib"]);
    assert!(!lib.doctest && !lib.test && lib.bench && lib.is_linkable());

    // A library that is only a `cdylib` cannot be linked to or doc-tested.
    let p = package("lib-cdylib", "[lib]\ncrate-type = [\"cdylib\"]\n").single();
    assert!(!p.lib().unwrap().is_linkable() && !p.lib().unwrap().doctestable());

    for (tag, table) in [
        ("pm-dash", "[lib]\nproc-macro = true\n"),
        ("pm-underscore", "[lib]\nproc_macro = true\n"),
        ("pm-type", "[lib]\ncrate-type = [\"proc-macro\"]\n"),
    ] {
        let p = package(tag, table).single();
        let lib = p.lib().unwrap();
        assert!(lib.proc_macro && p.is_proc_macro(), "{tag}");
        assert_eq!(lib.crate_types, ["proc-macro"], "{tag}");
        assert!(lib.is_linkable() && lib.doctestable(), "{tag}");
    }
    // Declared crate types win over `proc-macro = true`, with a warning.
    let p = package(
        "pm-conflict",
        "[lib]\nproc-macro = true\ncrate-type = [\"rlib\"]\n",
    )
    .single();
    assert!(!p.is_proc_macro());
    assert_eq!(p.lib().unwrap().crate_types, ["rlib"]);
    assert!(p.warnings[0].message.contains("conflicting"));

    for (tag, table, wanted) in [
        (
            "lib-hyphen",
            "[lib]\nname = \"a-b\"\n",
            "cannot contain hyphens",
        ),
        (
            "lib-mixed",
            "[lib]\ncrate-type = [\"proc-macro\", \"lib\"]\n",
            "cannot mix `proc-macro`",
        ),
        (
            "lib-both",
            "[lib]\ncrate-type = [\"dylib\", \"cdylib\"]\n",
            "both `dylib` and `cdylib`",
        ),
    ] {
        let text = package(tag, table).error();
        assert!(text.contains(wanted), "{tag}: {text}");
    }

    // A `[lib]` without a file to point at.
    let fx = Fixture::new("lib-missing");
    fx.write(
        "Cargo.toml",
        "[package]\nname = \"p\"\nedition = \"2021\"\n\n[lib]\n",
    );
    let text = fx.error();
    assert!(
        text.contains("can't find library `p`") && text.contains("`lib`"),
        "{text}"
    );
}

#[test]
fn target_errors() {
    let fx = package(
        "dup-bin",
        "[[bin]]\nname = \"x\"\npath = \"src/a.rs\"\n[[bin]]\nname = \"x\"\npath = \"src/b.rs\"\n",
    );
    assert!(fx.error().contains("found duplicate binary name x"));

    let fx = package("ghost-bin", "[[bin]]\nname = \"ghost\"\n");
    let text = fx.error();
    assert!(
        text.contains("can't find `ghost` bin at `src/bin/ghost.rs` or `src/bin/ghost/main.rs`"),
        "{text}"
    );
    assert!(text.contains("`bin.0`"), "{text}");

    // Two files for one discovered name.
    let fx = package("ambiguous", "");
    fx.touch(&["src/bin/x.rs", "src/bin/x/main.rs"]);
    assert!(fx.error().contains("found duplicate binary name x"));
    let fx = package("ambiguous-declared", "[[bin]]\nname = \"x\"\n");
    fx.touch(&["src/bin/x.rs", "src/bin/x/main.rs"]);
    assert!(fx.error().contains("cannot infer path for `x` bin"));

    let fx = package("bin-noname", "[[bin]]\npath = \"src/a.rs\"\n");
    assert!(fx.error().contains("bin.name is required"));
    let fx = package(
        "bin-crate-type",
        "[[bin]]\nname = \"x\"\npath = \"src/x.rs\"\ncrate-type = [\"cdylib\"]\n",
    );
    assert!(
        fx.error()
            .contains("is a binary and can't have any crate-types set")
    );
    let fx = package(
        "bin-proc-macro",
        "[[bin]]\nname = \"x\"\npath = \"src/x.rs\"\nproc-macro = true\n",
    );
    assert!(fx.error().contains("can't have `proc-macro` set `true`"));
    let fx = package(
        "target-edition",
        "[[test]]\nname = \"x\"\npath = \"src/x.rs\"\nedition = \"1999\"\n",
    );
    assert!(fx.error().contains("unknown edition `1999`"));
}

#[test]
fn build_script_forms() {
    let fx = package("build-default", "");
    assert!(fx.single().build_script().is_none());
    fx.touch(&["build.rs"]);
    assert_eq!(
        fx.single().build_script().unwrap().path,
        fx.path("build.rs")
    );

    let fx = package("build-false", "build = false\n");
    fx.touch(&["build.rs"]);
    assert!(fx.single().build_script().is_none());

    let fx = package(
        "build-path",
        "build = \"scripts/gen.rs\"\nlinks = \"foo\"\n",
    );
    let p = fx.single();
    assert_eq!(p.build_script().unwrap().path, fx.path("scripts/gen.rs"));
    assert_eq!(p.build_script().unwrap().name, "build-script-gen");

    let fx = package("build-many", "build = [\"a.rs\", \"b.rs\"]\n");
    let p = fx.single();
    assert_eq!(p.unsupported.len(), 1);
    assert_eq!(p.unsupported[0].key, "package.build");
}

// ------------------------------------------------------------- dependencies

#[test]
fn dependency_forms() {
    let fx = package(
        "deps",
        r#"
[dependencies]
plain = "2.0"
renamed = { package = "real-name", version = ">=1.2, <2", default-features = false, features = ["x", "y", "x"] }
local = { path = "../sibling/./local", version = "0.1" }
opt = { version = "1", optional = true }
legacy = { version = "1", default_features = false }
io = { version = "1", registry = "crates-io" }

[dev-dependencies]
devonly = "1"

[build-dependencies]
cc = "1.0"
plain = "2"

[target.'cfg(windows)'.dependencies]
winapi = { version = "0.3", features = ["winuser"] }

[target.x86_64-unknown-linux-gnu.build-dependencies]
linuxonly = "0.1"

[target."cfg(unix)".dev-dependencies]
nix = "0.29"
"#,
    );
    let p = fx.single();
    assert_eq!(p.dependencies.len(), 12);
    assert!(p.unsupported.is_empty(), "{:?}", p.unsupported);

    let plain = dep(&p, "plain");
    assert_eq!(plain.package, "plain");
    assert_eq!(plain.version_req.as_deref(), Some("2.0"));
    assert_eq!(plain.kind, DepKind::Normal);
    assert_eq!(
        plain.source,
        DepSource::Registry {
            registry: None,
            index: None
        }
    );
    assert!(plain.default_features && !plain.optional && plain.target.is_none());
    assert!(plain.features.is_empty() && !plain.inherited);

    let renamed = dep(&p, "renamed");
    assert_eq!(renamed.package, "real-name");
    assert_eq!(renamed.version_req.as_deref(), Some(">=1.2, <2"));
    assert_eq!(renamed.features, ["x", "y"]);
    assert!(!renamed.default_features);
    assert_eq!(renamed.crate_name(), "renamed");

    let local = dep(&p, "local");
    let sibling = fx.0.parent().unwrap().join("sibling").join("local");
    assert_eq!(local.path(), Some(sibling.as_path()));
    assert_eq!(local.version_req.as_deref(), Some("0.1"));

    assert!(dep(&p, "opt").optional);
    assert!(!dep(&p, "legacy").default_features);
    assert_eq!(
        dep(&p, "io").source,
        DepSource::Registry {
            registry: None,
            index: None
        }
    );
    assert_eq!(dep(&p, "devonly").kind, DepKind::Dev);
    assert_eq!(dep(&p, "cc").kind, DepKind::Build);
    // The same name in two tables is two dependencies.
    let plains: Vec<DepKind> = p
        .dependencies
        .iter()
        .filter(|d| d.name == "plain")
        .map(|d| d.kind)
        .collect();
    assert_eq!(plains, [DepKind::Normal, DepKind::Build]);

    let winapi = dep(&p, "winapi");
    assert_eq!(winapi.target.as_deref(), Some("cfg(windows)"));
    assert_eq!(winapi.kind, DepKind::Normal);
    let linuxonly = dep(&p, "linuxonly");
    assert_eq!(
        linuxonly.target.as_deref(),
        Some("x86_64-unknown-linux-gnu")
    );
    assert_eq!(linuxonly.kind, DepKind::Build);
    let nix = dep(&p, "nix");
    assert_eq!(nix.target.as_deref(), Some("cfg(unix)"));
    assert_eq!(nix.kind, DepKind::Dev);

    assert_eq!(messages(&p.warnings).len(), 1, "{:?}", p.warnings);
    assert!(
        p.warnings[0]
            .message
            .contains("default_features` is deprecated")
    );
}

#[test]
fn legacy_section_names() {
    let p = package(
        "legacy-sections",
        "[dev_dependencies]\na = \"1\"\n[build_dependencies]\nb = \"1\"\n",
    )
    .single();
    assert_eq!(dep(&p, "a").kind, DepKind::Dev);
    assert_eq!(dep(&p, "b").kind, DepKind::Build);
    assert_eq!(p.warnings.len(), 2);
    assert!(
        p.warnings[0]
            .message
            .contains("`dev_dependencies` is deprecated in favor of `dev-dependencies`")
    );
}

#[test]
fn git_is_modelled_and_other_registries_are_flagged() {
    let p = package(
        "unsupported-deps",
        r#"
[dependencies]
g1 = { git = "https://example.com/g1" }
g2 = { git = "https://example.com/g2", branch = "next", version = "1" }
g3 = { git = "https://example.com/g3", tag = "v1" }
g4 = { git = "https://example.com/g4", rev = "abc123" }
alt = { version = "1", registry = "internal" }
idx = { version = "1", registry-index = "https://example.com/index" }
art = { version = "1", artifact = "bin" }
"#,
    )
    .single();
    let git = |name: &str| match &dep(&p, name).source {
        DepSource::Git { url, reference } => (url.clone(), reference.clone()),
        other => panic!("{name}: {other:?}"),
    };
    assert_eq!(
        git("g1"),
        ("https://example.com/g1".into(), GitRef::Default)
    );
    assert_eq!(git("g2").1, GitRef::Branch("next".into()));
    assert_eq!(dep(&p, "g2").version_req.as_deref(), Some("1"));
    assert_eq!(git("g3").1, GitRef::Tag("v1".into()));
    assert_eq!(git("g4").1, GitRef::Rev("abc123".into()));
    assert_eq!(
        dep(&p, "alt").source,
        DepSource::Registry {
            registry: Some("internal".into()),
            index: None
        }
    );
    assert_eq!(
        dep(&p, "idx").source,
        DepSource::Registry {
            registry: None,
            index: Some("https://example.com/index".into())
        }
    );

    let found: Vec<(String, String)> = p
        .unsupported
        .iter()
        .map(|u| (u.key.clone(), u.what.clone()))
        .collect();
    let artifact = (
        "dependencies.art.artifact".to_string(),
        "artifact dependencies".to_string(),
    );
    assert!(found.contains(&artifact), "{found:?}");
    // Git dependencies and other registries are not among them.
    assert_eq!(found.len(), 1);
    let shown = p.unsupported[0].to_string();
    assert!(
        shown.contains("Cargo.toml") && shown.contains("are not supported yet"),
        "{shown}"
    );
}

#[test]
fn dependency_errors() {
    for (tag, deps, wanted) in [
        (
            "dep-empty",
            "[dependencies]\nd = { features = [\"x\"] }\n",
            "specified without providing a local path",
        ),
        (
            "dep-git-path",
            "[dependencies]\nd = { git = \"https://x/y\", path = \"z\" }\n",
            "Only one of `git` or `path` is allowed",
        ),
        (
            "dep-branch",
            "[dependencies]\nd = { version = \"1\", branch = \"x\" }\n",
            "key `branch` is ignored for dependency (d)",
        ),
        (
            "dep-refs",
            "[dependencies]\nd = { git = \"https://x/y\", branch = \"x\", tag = \"y\" }\n",
            "Only one of `branch`, `tag` or `rev` is allowed",
        ),
        (
            "dep-git-reg",
            "[dependencies]\nd = { git = \"https://x/y\", registry = \"r\" }\n",
            "Only one of `git` or `registry` is allowed",
        ),
        (
            "dep-dev-opt",
            "[dev-dependencies]\nd = { version = \"1\", optional = true }\n",
            "dev-dependencies are not allowed to be optional: `d`",
        ),
        (
            "dep-ws-false",
            "[dependencies]\nd = { workspace = false }\n",
            "`workspace` cannot be false",
        ),
        (
            "dep-type",
            "[dependencies]\nd = 1\n",
            "expected a version string or a table",
        ),
        (
            "dep-version-type",
            "[dependencies]\nd = { version = 1 }\n",
            "expected a string",
        ),
        (
            "dep-name",
            "[dependencies]\n\"a b\" = \"1\"\n",
            "invalid character ` ` in dependency name",
        ),
        (
            "dep-target",
            "[target.'cfg(unix'.dependencies]\nd = \"1\"\n",
            "expected a target triple or a `cfg(...)` expression",
        ),
    ] {
        let text = package(tag, deps).error();
        assert!(text.contains(wanted), "{tag}: {text}");
    }
    let err = package("dep-key", "[dependencies]\nd = { version = 1 }\n")
        .load()
        .unwrap_err();
    assert_eq!(err.key.as_deref(), Some("dependencies.d.version"));
}

// ----------------------------------------------------------------- features

#[test]
fn feature_values_parse() {
    assert_eq!(
        FeatureValue::parse("std"),
        FeatureValue::Feature("std".into())
    );
    assert_eq!(
        FeatureValue::parse("dep:serde"),
        FeatureValue::Dep {
            dep_name: "serde".into()
        }
    );
    assert_eq!(
        FeatureValue::parse("serde/derive"),
        FeatureValue::DepFeature {
            dep_name: "serde".into(),
            dep_feature: "derive".into(),
            weak: false
        }
    );
    assert_eq!(
        FeatureValue::parse("serde?/derive"),
        FeatureValue::DepFeature {
            dep_name: "serde".into(),
            dep_feature: "derive".into(),
            weak: true
        }
    );
    for text in ["std", "dep:serde", "serde/derive", "serde?/derive"] {
        assert_eq!(FeatureValue::parse(text).to_string(), text);
    }
}

#[test]
fn features_with_implicit_ones() {
    let p = package(
        "features",
        r#"
[dependencies]
opt-a = { version = "1", optional = true }
opt-b = { version = "1", optional = true }
opt-c = { version = "1", optional = true }
plain = "2.0"
renamed = { package = "real-name", version = "1" }

[dev-dependencies]
devonly = "1"

[target.'cfg(windows)'.dependencies]
winapi = { version = "0.3", optional = true }

[features]
default = ["std", "opt-a"]
std = ["plain/std", "opt-b?/std"]
b = ["dep:opt-b"]
full = ["std", "b", "opt-c", "renamed/z", "devonly/q", "winapi"]
"a+.-_1" = []
1x = []
"#,
    )
    .single();
    let keys: Vec<&str> = p.features.keys().map(String::as_str).collect();
    // `opt-b` is named with `dep:` and so has no feature of its own.
    assert_eq!(
        keys,
        [
            "1x", "a+.-_1", "b", "default", "full", "opt-a", "opt-c", "std", "winapi"
        ]
    );
    assert_eq!(
        p.features["opt-a"],
        [FeatureValue::Dep {
            dep_name: "opt-a".into()
        }]
    );
    assert_eq!(
        p.features["winapi"],
        [FeatureValue::Dep {
            dep_name: "winapi".into()
        }]
    );
    assert_eq!(
        p.features["default"],
        [
            FeatureValue::Feature("std".into()),
            FeatureValue::Feature("opt-a".into())
        ]
    );
    assert_eq!(
        p.features["std"],
        [
            FeatureValue::DepFeature {
                dep_name: "plain".into(),
                dep_feature: "std".into(),
                weak: false
            },
            FeatureValue::DepFeature {
                dep_name: "opt-b".into(),
                dep_feature: "std".into(),
                weak: true
            },
        ]
    );

    // Without a `[features]` table, optional dependencies still are features.
    let p = package(
        "features-implicit",
        "[dependencies]\no = { version = \"1\", optional = true }\n",
    )
    .single();
    assert_eq!(p.features.len(), 1);
    assert_eq!(
        p.features["o"],
        [FeatureValue::Dep {
            dep_name: "o".into()
        }]
    );
}

#[test]
fn feature_errors() {
    let optional = "[dependencies]\nd = { version = \"1\", optional = true }\n";
    let plain = "[dependencies]\nd = \"1\"\n";
    for (tag, deps, features, wanted) in [
        (
            "f-unknown",
            "",
            "a = [\"nope\"]",
            "feature `a` includes `nope` which is neither a dependency nor another feature",
        ),
        (
            "f-nonopt",
            plain,
            "a = [\"d\"]",
            "feature `a` includes `d`, but `d` is not an optional dependency",
        ),
        (
            "f-dep-nonopt",
            plain,
            "a = [\"dep:d\"]",
            "feature `a` includes `dep:d`, but `d` is not an optional dependency",
        ),
        (
            "f-dep-missing",
            "",
            "a = [\"dep:d\"]",
            "feature `a` includes `dep:d`, but `d` is not listed as a dependency",
        ),
        (
            "f-weak-nonopt",
            plain,
            "a = [\"d?/x\"]",
            "feature `a` includes `d?/x` with a `?`, but `d` is not an optional dependency",
        ),
        (
            "f-shadow",
            optional,
            "d = []",
            "optional dependency `d` is not included in any feature",
        ),
        (
            "f-suppressed",
            optional,
            "a = [\"dep:d\"]\nb = [\"d\"]",
            "feature `b` includes `d`, but `d` is an optional dependency without an implicit feature",
        ),
        (
            "f-dep-slash",
            optional,
            "a = [\"dep:d/x\"]",
            "feature `a` includes `dep:d/x` with both `dep:` and `/`",
        ),
        (
            "f-no-dep",
            "",
            "a = [\"zz/x\"]",
            "feature `a` includes `zz/x`, but `zz` is not a dependency",
        ),
        (
            "f-slashes",
            plain,
            "a = [\"d/x/y\"]",
            "with multiple slashes",
        ),
        (
            "f-name-slash",
            "",
            "\"a/b\" = []",
            "feature named `a/b` is not allowed to contain slashes",
        ),
        (
            "f-name-dep",
            "",
            "\"dep:a\" = []",
            "feature named `dep:a` is not allowed to start with `dep:`",
        ),
        (
            "f-name-plus",
            "",
            "\"+a\" = []",
            "invalid character `+` in feature `+a`, the first character",
        ),
        (
            "f-name-char",
            "",
            "\"a b\" = []",
            "invalid character ` ` in feature `a b`",
        ),
        ("f-type", "", "a = \"b\"", "expected an array of strings"),
    ] {
        let text = package(tag, &format!("{deps}[features]\n{features}\n")).error();
        assert!(text.contains(wanted), "{tag}: {text}");
    }
    // A feature that shadows an optional dependency may enable it weakly.
    let p = package(
        "f-weak-only",
        &format!("{optional}[features]\nd = []\na = [\"d?/x\"]\n"),
    )
    .single();
    assert_eq!(p.features["d"], []);
    let err = package("f-key", "[features]\na = [\"nope\"]\n")
        .load()
        .unwrap_err();
    assert_eq!(err.key.as_deref(), Some("features.a"));
}

// ---------------------------------------------------------------- workspace

/// A virtual workspace with globbed members, an excluded directory, a path
/// dependency outside `members`, and things to inherit.
fn virtual_workspace(tag: &str) -> Fixture {
    let fx = Fixture::new(tag);
    fx.write(
        "Cargo.toml",
        r#"
[workspace]
members = ["crates/*", "tools/x", "odd/[ab]?"]
exclude = ["crates/skip"]
default-members = ["crates/core", "tools/*"]
resolver = "2"

[workspace.package]
version = "3.1.4"
edition = "2021"
authors = ["Ws Author"]
license-file = "LICENSE-WS"
readme = "docs/README-ws.md"
rust-version = "1.70"
description = "from ws"
license = "MIT"
repository = "https://example.com/r"
homepage = "https://example.com"
documentation = "https://example.com/doc"
publish = false
keywords = ["k"]

[workspace.dependencies]
core = { path = "crates/core", version = "3" }
serde = { version = "1.0", default-features = false, features = ["derive"] }
rand = "0.8"
log = { version = "0.4", default-features = true }
extra = { path = "extra" }

[workspace.lints.rust]
unsafe_code = "forbid"

[workspace.metadata.anything]
goes = true
"#,
    );
    fx.write(
        "crates/core/Cargo.toml",
        r#"
[package]
name = "core"
version.workspace = true
edition.workspace = true
authors.workspace = true
license-file.workspace = true
readme.workspace = true
rust-version.workspace = true
description.workspace = true
license.workspace = true
repository.workspace = true
homepage.workspace = true
documentation.workspace = true
publish.workspace = true
keywords.workspace = true

[dependencies]
serde = { workspace = true, features = ["rc", "derive"], optional = true }
rand = { workspace = true, default-features = false }
log = { workspace = true, default-features = false }
extra.workspace = true

[lints]
workspace = true
"#,
    );
    fx.write(
        "crates/app/Cargo.toml",
        r#"
[package]
name = "app"
version = "0.5.0"
edition = "2018"
readme = { workspace = true }

[dependencies]
core = { workspace = true }
serde = { workspace = true, default-features = true }

[dev-dependencies]
rand.workspace = true

[build-dependencies]
log = { workspace = true, features = ["std"] }
"#,
    );
    fx.write(
        "crates/skip/Cargo.toml",
        "[package]\nname = \"skip\"\nversion = \"0.1.0\"\n",
    );
    fx.write(
        "tools/x/Cargo.toml",
        "[package]\nname = \"x\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    fx.write(
        "extra/Cargo.toml",
        "[package]\nname = \"extra\"\nversion = \"0.0.1\"\n[dependencies]\ndeeper = { path = \"../deeper\" }\n",
    );
    fx.write(
        "deeper/Cargo.toml",
        "[package]\nname = \"deeper\"\nversion = \"0.0.1\"\n",
    );
    for name in ["a1", "b2", "c3", "abc"] {
        fx.write(
            &format!("odd/{name}/Cargo.toml"),
            &format!("[package]\nname = \"odd-{name}\"\nversion = \"0.0.1\"\n"),
        );
        fx.touch(&[&format!("odd/{name}/src/lib.rs")]);
    }
    fx.touch(&[
        "crates/core/src/lib.rs",
        "crates/app/src/main.rs",
        "crates/app/build.rs",
        "crates/skip/src/lib.rs",
        "crates/stray-file",
        "tools/x/src/main.rs",
        "extra/src/lib.rs",
        "deeper/src/lib.rs",
        "LICENSE-WS",
        "docs/README-ws.md",
    ]);
    fx
}

#[test]
fn virtual_workspace_members() {
    let fx = virtual_workspace("ws-members");
    let ws = fx.load().unwrap();
    assert!(ws.is_virtual());
    assert_eq!(ws.root_dir, fx.0);
    assert_eq!(ws.root_manifest, fx.path("Cargo.toml"));
    assert_eq!(ws.root_package, None);
    assert_eq!(ws.current, None);
    assert_eq!(ws.resolver, Resolver::V2);
    // Globs in order, sorted within one; a path dependency follows the
    // member that brought it in; `crates/skip` and `odd/c3`, `odd/abc` stay
    // out.
    assert_eq!(
        names(&ws.members),
        ["app", "core", "extra", "deeper", "x", "odd-a1", "odd-b2"]
    );
    let defaults: Vec<&str> = ws
        .default_packages()
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(defaults, ["core", "x"]);
    assert_eq!(
        ws.member("x").unwrap().manifest_path,
        fx.path("tools/x/Cargo.toml")
    );
    assert!(ws.member_at(&fx.path("deeper/Cargo.toml")).is_some());
    assert!(ws.member("skip").is_none());
    assert!(ws.unsupported().is_empty());
}

#[test]
fn workspace_from_a_member_directory() {
    let fx = virtual_workspace("ws-from-member");
    let ws = Workspace::load(&fx.path("crates/app/src"), None).unwrap();
    assert_eq!(ws.root_dir, fx.0);
    assert_eq!(ws.members.len(), 7);
    assert_eq!(ws.members[ws.current.unwrap()].name, "app");
    let defaults: Vec<&str> = ws
        .default_packages()
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(defaults, ["app"]);

    // The same through `--manifest-path`, relative to the start directory.
    let by_path = Workspace::load(&fx.0, Some(Path::new("crates/app/Cargo.toml"))).unwrap();
    assert_eq!(by_path, ws);

    // An excluded package is a workspace of its own.
    let skip = Workspace::load(&fx.path("crates/skip"), None).unwrap();
    assert_eq!(skip.root_dir, fx.path("crates/skip"));
    assert_eq!(names(&skip.members), ["skip"]);
    assert_eq!(skip.root_package, Some(0));
}

#[test]
fn package_fields_are_inherited() {
    let fx = virtual_workspace("ws-inherit");
    let ws = fx.load().unwrap();
    let core = ws.member("core").unwrap();
    assert_eq!(core.version, "3.1.4");
    assert_eq!(core.edition, Edition::E2021);
    assert_eq!(core.authors, ["Ws Author"]);
    assert_eq!(core.rust_version.as_deref(), Some("1.70"));
    assert_eq!(core.description.as_deref(), Some("from ws"));
    assert_eq!(core.license.as_deref(), Some("MIT"));
    assert_eq!(core.repository.as_deref(), Some("https://example.com/r"));
    assert_eq!(core.homepage.as_deref(), Some("https://example.com"));
    assert_eq!(
        core.documentation.as_deref(),
        Some("https://example.com/doc")
    );
    assert_eq!(core.publish, Publish::Never);
    // Paths are relative to the workspace root there, to the package here.
    let up = |file: &str| {
        Path::new("..")
            .join("..")
            .join(file)
            .to_string_lossy()
            .into_owned()
    };
    assert_eq!(core.license_file, Some(up("LICENSE-WS")));
    assert_eq!(
        core.readme,
        Some(
            Path::new("..")
                .join("..")
                .join("docs")
                .join("README-ws.md")
                .to_string_lossy()
                .into_owned()
        )
    );
    // The targets take the inherited edition.
    assert_eq!(core.lib().unwrap().edition, Edition::E2021);

    let app = ws.member("app").unwrap();
    assert_eq!(app.version, "0.5.0");
    assert_eq!(app.edition, Edition::E2018);
    assert!(app.readme.as_deref().unwrap().ends_with("README-ws.md"));
    assert_eq!(app.description, None);
}

#[test]
fn dependencies_are_inherited() {
    let fx = virtual_workspace("ws-deps");
    let ws = fx.load().unwrap();
    let core = ws.member("core").unwrap();

    let serde = dep(core, "serde");
    assert!(serde.inherited && serde.optional);
    assert_eq!(serde.version_req.as_deref(), Some("1.0"));
    // The member's features are added to the workspace's.
    assert_eq!(serde.features, ["derive", "rc"]);
    assert!(!serde.default_features);
    assert_eq!(
        core.features["serde"],
        [FeatureValue::Dep {
            dep_name: "serde".into()
        }]
    );

    // `default-features = false` in a member cannot turn off what the
    // workspace leaves on.
    assert!(dep(core, "rand").default_features);
    assert!(dep(core, "log").default_features);
    let found = messages(&core.warnings);
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found.iter().any(|m| m.contains(
        "`default-features` is ignored for rand, since `default-features` was not specified"
    )));
    assert!(found.iter().any(|m| {
        m.contains("`default-features` is ignored for log, since `default-features` was true")
    }));

    // A path is relative to the workspace root.
    assert_eq!(dep(core, "extra").path(), Some(fx.path("extra").as_path()));
    assert_eq!(dep(core, "extra").version_req, None);

    let app = ws.member("app").unwrap();
    let core_dep = dep(app, "core");
    assert_eq!(core_dep.path(), Some(fx.path("crates/core").as_path()));
    assert_eq!(core_dep.version_req.as_deref(), Some("3"));
    // `default-features = true` in a member does turn them back on.
    assert!(dep(app, "serde").default_features);
    assert_eq!(dep(app, "serde").features, ["derive"]);
    assert_eq!(dep(app, "rand").kind, DepKind::Dev);
    let log = dep(app, "log");
    assert_eq!(
        (log.kind, log.features.as_slice()),
        (DepKind::Build, &["std".to_string()][..])
    );
    assert!(app.warnings.is_empty());
}

#[test]
fn inheritance_errors() {
    let fx = virtual_workspace("ws-inherit-errors");
    fx.write(
        "tools/x/Cargo.toml",
        "[package]\nname = \"x\"\ncategories.workspace = true\n",
    );
    let err = fx.load().unwrap_err();
    assert_eq!(err.file, fx.path("tools/x/Cargo.toml"));
    assert_eq!(err.key.as_deref(), Some("package.categories"));
    assert!(
        err.message
            .contains("`workspace.package.categories` was not defined"),
        "{err}"
    );

    fx.write(
        "tools/x/Cargo.toml",
        "[package]\nname = \"x\"\n[dependencies]\nnope.workspace = true\n",
    );
    let err = fx.load().unwrap_err();
    assert_eq!(err.key.as_deref(), Some("dependencies.nope"));
    assert!(
        err.message
            .contains("`dependency.nope` was not found in `workspace.dependencies`"),
        "{err}"
    );

    fx.write(
        "tools/x/Cargo.toml",
        "[package]\nname = \"x\"\nversion = { workspace = false }\n",
    );
    assert!(fx.error().contains("`workspace` cannot be false"));

    // Outside any workspace there is nothing to inherit from.
    let text = package("inherit-nowhere", "description.workspace = true\n").error();
    assert!(text.contains("error inheriting `description`"), "{text}");
    let text = package("lints-nowhere", "[lints]\nworkspace = true\n").error();
    assert!(text.contains("error inheriting `lints`"), "{text}");
    let text = package(
        "ws-dep-optional",
        "[workspace.dependencies]\nd = { version = \"1\", optional = true }\n",
    )
    .error();
    assert!(
        text.contains("d is optional, but workspace dependencies cannot be optional"),
        "{text}"
    );
}

#[test]
fn root_package_with_members_and_a_pointer_from_outside() {
    let fx = Fixture::new("ws-root-package");
    fx.package(
        "root",
        "rootpkg",
        "[workspace]\nmembers = [\"sub\", \"../outside\"]\n[dependencies]\nsub = { path = \"sub\" }\nsib = { path = \"../sibling\" }\ninner = { path = \"inner\" }\n",
    );
    fx.package("root/sub", "sub", "");
    fx.package("root/inner", "inner", "");
    fx.package("outside", "outside", "workspace = \"../root\"\n");
    fx.package("sibling", "sib", "");

    let ws = Workspace::load(&fx.path("root"), None).unwrap();
    assert!(!ws.is_virtual());
    // The root package first, followed by its path dependencies inside the
    // root (`inner` is a member for being one); `sibling` is outside and is
    // not a member.
    assert_eq!(names(&ws.members), ["rootpkg", "inner", "sub", "outside"]);
    assert_eq!(ws.root_package, Some(0));
    assert_eq!(ws.current, Some(0));
    assert_eq!(names(&ws.members[..1]), ["rootpkg"]);
    let defaults: Vec<&str> = ws
        .default_packages()
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(defaults, ["rootpkg"]);
    assert_eq!(ws.resolver, Resolver::V2);

    // From the package outside, `package.workspace` leads to the same root.
    let from_outside = Workspace::load(&fx.path("outside"), None).unwrap();
    assert_eq!(from_outside.root_dir, fx.path("root"));
    assert_eq!(
        from_outside.members[from_outside.current.unwrap()].name,
        "outside"
    );

    // The sibling is a workspace of its own, without `[workspace]`.
    let sibling = Workspace::load(&fx.path("sibling"), None).unwrap();
    assert_eq!(names(&sibling.members), ["sib"]);
}

#[test]
fn excluded_path_dependencies_are_not_members() {
    let fx = Fixture::new("ws-exclude");
    fx.package(
        "",
        "root",
        "[workspace]\nexclude = [\"vendor\"]\n[dependencies]\nvend = { path = \"vendor/vend\" }\n",
    );
    fx.package("vendor/vend", "vend", "");
    assert_eq!(names(&fx.load().unwrap().members), ["root"]);
    let vend = Workspace::load(&fx.path("vendor/vend"), None).unwrap();
    assert_eq!(vend.root_dir, fx.path("vendor/vend"));

    // `exclude` holds paths, not patterns, exactly as in cargo.
    let fx = Fixture::new("ws-exclude-glob");
    fx.package(
        "",
        "root",
        "[workspace]\nmembers = [\"c/*\"]\nexclude = [\"c/x*\"]\n",
    );
    fx.package("c/xa", "xa", "");
    fx.package("c/yb", "yb", "");
    assert_eq!(names(&fx.load().unwrap().members), ["root", "xa", "yb"]);
}

#[test]
fn workspace_errors() {
    let fx = Fixture::new("ws-missing-member");
    fx.package("", "root", "[workspace]\nmembers = [\"nothere\"]\n");
    let err = fx.load().unwrap_err();
    assert_eq!(err.file, fx.path("nothere/Cargo.toml"));
    assert!(err.message.contains("failed to read the manifest"), "{err}");

    // What a wildcard matches must be a package.
    let fx = Fixture::new("ws-glob-no-manifest");
    fx.package("", "root", "[workspace]\nmembers = [\"c/*\"]\n");
    fx.package("c/a", "a", "");
    fx.touch(&["c/notes/readme.txt", "c/file"]);
    let err = fx.load().unwrap_err();
    assert_eq!(err.file, fx.path("c/notes/Cargo.toml"));
    assert!(err.message.contains("member matching `c/*`"), "{err}");

    let fx = Fixture::new("ws-dup-names");
    fx.package("", "p", "[workspace]\nmembers = [\"m\"]\n");
    fx.package("m", "p", "");
    assert!(
        fx.error()
            .contains("two packages named `p` in this workspace")
    );

    let fx = Fixture::new("ws-nested-root");
    fx.package(
        "",
        "root",
        "[workspace]\n[dependencies]\nn = { path = \"n\" }\n",
    );
    fx.package("n", "n", "[workspace]\n");
    assert!(
        fx.error()
            .contains("multiple workspace roots found in the same workspace")
    );

    let fx = Fixture::new("ws-not-member");
    fx.package("", "root", "[workspace]\nmembers = []\n");
    fx.package("m", "m", "");
    assert_eq!(names(&fx.load().unwrap().members), ["root"]);
    let err = Workspace::load(&fx.path("m"), None).unwrap_err();
    assert!(
        err.message
            .contains("current package believes it's in a workspace when it's not"),
        "{err}"
    );
    assert!(
        err.message
            .contains("adding `m` to the `workspace.members` array"),
        "{err}"
    );

    let fx = Fixture::new("ws-default-not-member");
    fx.package(
        "",
        "root",
        "[workspace]\nmembers = [\"m\"]\ndefault-members = [\"q\"]\n",
    );
    fx.package("m", "m", "");
    fx.package("q", "q", "");
    let err = fx.load().unwrap_err();
    assert_eq!(err.key.as_deref(), Some("workspace.default-members"));
    assert!(
        err.message
            .contains("is listed in default-members but is not a member"),
        "{err}"
    );

    let fx = Fixture::new("ws-wrong");
    fx.package("", "root", "[workspace]\nmembers = [\"m\"]\n");
    fx.package("m", "m", "workspace = \"../other\"\n");
    fx.write("other/Cargo.toml", "[workspace]\n");
    assert!(fx.error().contains("is a member of the wrong workspace"));

    let fx = Fixture::new("ws-virtual-deps");
    fx.write(
        "Cargo.toml",
        "[workspace]\nmembers = []\n[dependencies]\nx = \"1\"\n",
    );
    assert!(
        fx.error()
            .contains("this virtual manifest specifies a `dependencies` section")
    );

    let fx = Fixture::new("ws-virtual-package");
    fx.write("Cargo.toml", "[workspace]\nmembers = []\n");
    let err = Package::load(&fx.path("Cargo.toml")).unwrap_err();
    assert!(err.message.contains("virtual manifest"), "{err}");
}

#[test]
fn manifest_lookup() {
    let fx = package("lookup", "");
    assert_eq!(find_manifest(&fx.path("src")), Some(fx.path("Cargo.toml")));

    let err = Workspace::load(&fx.0, Some(Path::new("src/lib.rs"))).unwrap_err();
    assert!(
        err.message.contains("must be a path to a Cargo.toml file"),
        "{err}"
    );
    let err = Workspace::load(&fx.0, Some(Path::new("nope/Cargo.toml"))).unwrap_err();
    assert!(err.message.contains("does not exist"), "{err}");
    // `..` in a manifest path is resolved without touching the disk.
    let ws = Workspace::load(&fx.path("src"), Some(Path::new("../Cargo.toml"))).unwrap();
    assert_eq!(ws.root_manifest, fx.path("Cargo.toml"));
}

#[test]
fn resolver_versions() {
    let edition = |tag: &str, edition: &str, extra: &str| {
        let fx = Fixture::new(tag);
        fx.write(
            "Cargo.toml",
            &format!("[package]\nname = \"p\"\nedition = \"{edition}\"\n{extra}"),
        );
        fx.touch(&["src/lib.rs"]);
        fx.load()
    };
    assert_eq!(
        edition("res-2015", "2015", "").unwrap().resolver,
        Resolver::V1
    );
    assert_eq!(
        edition("res-2018", "2018", "").unwrap().resolver,
        Resolver::V1
    );
    assert_eq!(
        edition("res-2021", "2021", "").unwrap().resolver,
        Resolver::V2
    );
    assert_eq!(
        edition("res-2024", "2024", "").unwrap().resolver,
        Resolver::V3
    );
    assert_eq!(
        edition("res-pkg", "2015", "resolver = \"2\"\n")
            .unwrap()
            .resolver,
        Resolver::V2
    );
    assert_eq!(
        edition("res-ws", "2024", "[workspace]\nresolver = \"1\"\n")
            .unwrap()
            .resolver,
        Resolver::V1
    );
    let err = edition("res-bad", "2021", "resolver = \"4\"\n").unwrap_err();
    assert_eq!(err.key.as_deref(), Some("package.resolver"));

    // A virtual workspace has no edition: version 1 unless it says.
    let fx = Fixture::new("res-virtual");
    fx.write("Cargo.toml", "[workspace]\nmembers = [\"m\"]\n");
    fx.write(
        "m/Cargo.toml",
        "[package]\nname = \"m\"\nedition = \"2024\"\nresolver = \"2\"\n",
    );
    fx.touch(&["m/src/lib.rs"]);
    let ws = fx.load().unwrap();
    assert_eq!(ws.resolver, Resolver::V1);
    let found = messages(&ws.root_warnings);
    assert!(
        found
            .iter()
            .any(|m| m.contains("virtual workspace defaulting to `resolver = \"1\"`")),
        "{found:?}"
    );
    assert!(
        found
            .iter()
            .any(|m| m.contains("resolver for the non root package will be ignored")),
        "{found:?}"
    );
}

// ---------------------------------------------------------- Package::load

#[test]
fn package_load_on_its_own() {
    // A registry crate: a normalized manifest, discovery still applies.
    let fx = Fixture::new("registry-crate");
    fx.write(
        "serde-1.0.0/Cargo.toml",
        r#"
[package]
edition = "2018"
rust-version = "1.56"
name = "serde"
version = "1.0.0"
build = "build.rs"
autolib = false
autobins = false
autoexamples = false
autotests = false
autobenches = false
readme = "crates-io.md"

[lib]
name = "serde"
path = "src/lib.rs"

[dependencies.serde_derive]
version = "1"
optional = true

[features]
default = ["std"]
derive = ["serde_derive"]
std = []
"#,
    );
    fx.touch(&[
        "serde-1.0.0/src/lib.rs",
        "serde-1.0.0/build.rs",
        "serde-1.0.0/tests/x.rs",
    ]);
    let p = Package::load(&fx.path("serde-1.0.0/Cargo.toml")).unwrap();
    assert_eq!((p.name.as_str(), p.version.as_str()), ("serde", "1.0.0"));
    assert_eq!(
        targets(&p),
        [
            t(Lib, "serde", "src/lib.rs"),
            t(CustomBuild, "build-script-build", "build.rs")
        ]
    );
    assert!(dep(&p, "serde_derive").optional);
    assert_eq!(p.features.len(), 4);
    assert!(p.warnings.is_empty() && p.unsupported.is_empty());

    // A member loaded on its own finds its workspace to inherit from.
    let fx = virtual_workspace("load-member");
    let core = Package::load(&fx.path("crates/core/Cargo.toml")).unwrap();
    assert_eq!(core.version, "3.1.4");
    assert_eq!(dep(&core, "serde").features, ["derive", "rc"]);
    assert_eq!(core.lints.rustflags(), ["--forbid=unsafe_code"]);
    assert_eq!(&core, fx.load().unwrap().member("core").unwrap());
}

// ----------------------------------------------------------------- profiles

fn query(name: &'static str) -> ProfileQuery<'static> {
    ProfileQuery {
        package_name: name,
        package_version: "1.2.3",
        is_member: true,
        for_host: false,
        is_local: true,
    }
}

#[test]
fn builtin_profiles() {
    let profiles = package("profiles-builtin", "").load().unwrap().profiles;
    let dev = profiles.resolve("dev", &query("p")).unwrap();
    assert_eq!(
        dev,
        ProfileSettings {
            name: "dev".into(),
            release: false,
            opt_level: "0".into(),
            debug: DebugInfo::Full,
            debug_deferred: false,
            split_debuginfo: None,
            strip: Strip::None,
            strip_deferred: true,
            debug_assertions: true,
            overflow_checks: true,
            lto: Lto::ThinLocal,
            panic: Panic::Unwind,
            incremental: true,
            codegen_units: None,
            rpath: false,
        }
    );
    let release = profiles.resolve("release", &query("p")).unwrap();
    assert_eq!(release.opt_level, "3");
    assert_eq!(release.debug, DebugInfo::None);
    assert!(!release.debug_assertions && !release.overflow_checks && !release.incremental);
    assert!(release.strip_deferred);

    let test = profiles.resolve("test", &query("p")).unwrap();
    assert_eq!(
        ProfileSettings {
            name: "dev".into(),
            ..test
        },
        dev
    );
    let bench = profiles.resolve("bench", &query("p")).unwrap();
    assert!(bench.release && !test.release);
    assert_eq!(
        ProfileSettings {
            name: "release".into(),
            ..bench
        },
        release
    );

    // Build scripts, proc macros and what they need: fast to compile.
    let host = ProfileQuery {
        for_host: true,
        ..query("p")
    };
    let host_release = profiles.resolve("release", &host).unwrap();
    assert_eq!(host_release.opt_level, "0");
    assert!(host_release.debug_deferred);
    assert!(!host_release.debug_assertions);
    let host_dev = profiles.resolve("dev", &host).unwrap();
    assert_eq!(
        (
            host_dev.opt_level.as_str(),
            host_dev.debug,
            host_dev.debug_deferred
        ),
        ("0", DebugInfo::Full, true)
    );

    // Registry sources are never compiled incrementally.
    let registry = ProfileQuery {
        is_local: false,
        is_member: false,
        ..query("dep")
    };
    assert!(!profiles.resolve("dev", &registry).unwrap().incremental);

    assert_eq!(profiles.dir_name("dev"), "debug");
    assert_eq!(profiles.dir_name("test"), "debug");
    assert_eq!(profiles.dir_name("release"), "release");
    assert_eq!(profiles.dir_name("bench"), "release");
    assert_eq!(profiles.dir_name("fast"), "fast");
    assert!(profiles.contains("bench") && !profiles.contains("fast"));
    assert!(
        profiles
            .resolve("fast", &query("p"))
            .unwrap_err()
            .contains("profile `fast` is not defined")
    );
}

#[test]
fn profile_tables() {
    let fx = package(
        "profiles",
        r#"
[profile.dev]
opt-level = 1
debug = "line-tables-only"
split-debuginfo = "unpacked"
panic = "abort"
codegen-units = 4

[profile.dev.package."*"]
opt-level = 2

[profile.dev.package.special]
opt-level = 3
debug-assertions = false

[profile.dev.package."pinned@1.2"]
overflow-checks = false

[profile.dev.build-override]
opt-level = "s"
debug = true

[profile.release]
lto = "thin"
strip = true
debug = 1
incremental = true
rpath = true
overflow-checks = true

[profile.release.package.special]
codegen-units = 1

[profile.test]
opt-level = 2

[profile.fast]
inherits = "release"
lto = "off"
opt-level = "z"

[profile.faster]
inherits = "fast"
strip = "debuginfo"

[profile.faster.package.special]
opt-level = 3
"#,
    );
    let ws = fx.load().unwrap();
    assert!(ws.warnings().is_empty(), "{:?}", ws.warnings());
    let profiles = &ws.profiles;

    let dev = profiles.resolve("dev", &query("p")).unwrap();
    assert_eq!(dev.opt_level, "1");
    assert_eq!(dev.debug, DebugInfo::LineTablesOnly);
    assert_eq!(dev.split_debuginfo.as_deref(), Some("unpacked"));
    assert_eq!(dev.panic, Panic::Abort);
    assert_eq!(dev.codegen_units, Some(4));

    // `"*"` is for packages outside the workspace; a named spec wins.
    let outside = ProfileQuery {
        is_member: false,
        is_local: false,
        ..query("other")
    };
    assert_eq!(profiles.resolve("dev", &outside).unwrap().opt_level, "2");
    let special = profiles
        .resolve(
            "dev",
            &ProfileQuery {
                is_member: false,
                ..query("special")
            },
        )
        .unwrap();
    assert_eq!(special.opt_level, "3");
    assert!(!special.debug_assertions && special.overflow_checks);
    // Version specs.
    assert!(
        !profiles
            .resolve("dev", &query("pinned"))
            .unwrap()
            .overflow_checks
    );
    let other_version = ProfileQuery {
        package_version: "1.3.0",
        ..query("pinned")
    };
    assert!(
        profiles
            .resolve("dev", &other_version)
            .unwrap()
            .overflow_checks
    );

    // Host units: build-override over cargo's defaults for them, and never
    // `panic = "abort"`.
    let host = profiles
        .resolve(
            "dev",
            &ProfileQuery {
                for_host: true,
                ..query("p")
            },
        )
        .unwrap();
    assert_eq!(host.opt_level, "s");
    assert_eq!((host.debug, host.debug_deferred), (DebugInfo::Full, false));
    assert_eq!(host.panic, Panic::Unwind);
    assert_eq!(host.codegen_units, None);

    // `test` inherits `dev`.
    let test = profiles.resolve("test", &query("p")).unwrap();
    assert_eq!(test.opt_level, "2");
    assert_eq!(test.debug, DebugInfo::LineTablesOnly);

    let release = profiles.resolve("release", &query("p")).unwrap();
    assert_eq!(release.lto, Lto::Thin);
    assert_eq!(
        (release.strip, release.strip_deferred),
        (Strip::Symbols, false)
    );
    assert_eq!(release.debug, DebugInfo::Limited);
    assert!(release.incremental && release.rpath && release.overflow_checks);
    assert_eq!(
        profiles.resolve("bench", &query("p")).unwrap().lto,
        Lto::Thin
    );

    // Custom profiles, two levels deep; package overrides are inherited
    // and merged per spec.
    let fast = profiles.resolve("fast", &query("p")).unwrap();
    assert_eq!(
        (fast.lto, fast.opt_level.as_str(), fast.strip),
        (Lto::Off, "z", Strip::Symbols)
    );
    assert!(fast.rpath && !fast.debug_assertions);
    let faster = profiles.resolve("faster", &query("p")).unwrap();
    assert_eq!(
        (faster.lto, faster.opt_level.as_str(), faster.strip),
        (Lto::Off, "z", Strip::Debuginfo)
    );
    assert_eq!(faster.name, "faster");
    let faster_special = profiles.resolve("faster", &query("special")).unwrap();
    assert_eq!(faster_special.opt_level, "3");
    assert_eq!(faster_special.codegen_units, Some(1));
    let names: Vec<&str> = profiles.custom_names().collect();
    assert_eq!(names, ["fast", "faster"]);
    assert_eq!(profiles.dir_name("faster"), "faster");
}

#[test]
fn profile_value_forms() {
    let debug = |tag: &str, value: &str| {
        let fx = package(tag, &format!("[profile.dev]\ndebug = {value}\n"));
        fx.load()
            .unwrap()
            .profiles
            .resolve("dev", &query("p"))
            .unwrap()
            .debug
    };
    assert_eq!(debug("debug-false", "false"), DebugInfo::None);
    assert_eq!(debug("debug-0", "0"), DebugInfo::None);
    assert_eq!(debug("debug-none", "\"none\""), DebugInfo::None);
    assert_eq!(debug("debug-1", "1"), DebugInfo::Limited);
    assert_eq!(debug("debug-limited", "\"limited\""), DebugInfo::Limited);
    assert_eq!(debug("debug-true", "true"), DebugInfo::Full);
    assert_eq!(debug("debug-2", "2"), DebugInfo::Full);
    assert_eq!(debug("debug-full", "\"full\""), DebugInfo::Full);
    assert_eq!(
        debug("debug-ldo", "\"line-directives-only\""),
        DebugInfo::LineDirectivesOnly
    );
    assert_eq!(
        debug("debug-lto", "\"line-tables-only\""),
        DebugInfo::LineTablesOnly
    );
    assert_eq!(DebugInfo::Limited.rustc_value(), Some("1"));
    assert_eq!(DebugInfo::None.rustc_value(), None);

    let lto = |tag: &str, value: &str| {
        let fx = package(
            tag,
            &format!("[profile.release]\nlto = {value}\nstrip = \"none\"\n"),
        );
        let release = fx
            .load()
            .unwrap()
            .profiles
            .resolve("release", &query("p"))
            .unwrap();
        assert_eq!(
            (release.strip, release.strip_deferred),
            (Strip::None, false)
        );
        release.lto
    };
    assert_eq!(lto("lto-true", "true"), Lto::Fat);
    assert_eq!(lto("lto-fat", "\"fat\""), Lto::Fat);
    assert_eq!(lto("lto-false", "false"), Lto::ThinLocal);
    assert_eq!(lto("lto-thin", "\"thin\""), Lto::Thin);
    assert_eq!(lto("lto-off", "\"off\""), Lto::Off);
}

#[test]
fn profile_errors_and_warnings() {
    for (tag, profile, wanted) in [
        (
            "prof-inherits",
            "[profile.custom]\nopt-level = 2\n",
            "profile `custom` is missing an `inherits` directive",
        ),
        (
            "prof-root",
            "[profile.dev]\ninherits = \"release\"\n",
            "`inherits` must not be specified in root profile `dev`",
        ),
        (
            "prof-loop",
            "[profile.a]\ninherits = \"b\"\n[profile.b]\ninherits = \"a\"\n",
            "profile inheritance loop detected",
        ),
        (
            "prof-unknown",
            "[profile.a]\ninherits = \"zzz\"\n",
            "profile `a` inherits from `zzz`, but that profile is not defined",
        ),
        (
            "prof-reserved",
            "[profile.build]\ninherits = \"dev\"\n",
            "profile name `build` is reserved",
        ),
        (
            "prof-name",
            "[profile.'a b']\ninherits = \"dev\"\n",
            "invalid character ` ` in profile name",
        ),
        (
            "prof-panic",
            "[profile.dev.package.foo]\npanic = \"abort\"\n",
            "`panic` may not be specified in a `package` profile",
        ),
        (
            "prof-lto-bo",
            "[profile.dev.build-override]\nlto = true\n",
            "`lto` may not be specified in a `build-override` profile",
        ),
        (
            "prof-lto",
            "[profile.release]\nlto = \"true\"\n",
            "`lto` setting of string `\"true\"` is not a valid setting",
        ),
        (
            "prof-opt",
            "[profile.release]\nopt-level = \"3\"\n",
            "must be `0`, `1`, `2`, `3`, `s` or `z`",
        ),
        (
            "prof-opt4",
            "[profile.release]\nopt-level = 4\n",
            "must be `0`, `1`, `2`, `3`, `s` or `z`",
        ),
        (
            "prof-debug",
            "[profile.dev]\ndebug = 3\n",
            "invalid value 3",
        ),
        (
            "prof-strip",
            "[profile.dev]\nstrip = \"all\"\n",
            "invalid value `all`",
        ),
        (
            "prof-panic-value",
            "[profile.dev]\npanic = \"explode\"\n",
            "must be `unwind` or `abort`",
        ),
        (
            "prof-cg",
            "[profile.dev]\ncodegen-units = 0\n",
            "must be a positive integer",
        ),
        (
            "prof-type",
            "[profile.dev]\nrpath = \"yes\"\n",
            "expected a boolean",
        ),
    ] {
        let text = package(tag, profile).error();
        assert!(text.contains(wanted), "{tag}: {text}");
    }
    let err = package("prof-key", "[profile.dev]\nrpath = \"yes\"\n")
        .load()
        .unwrap_err();
    assert_eq!(err.key.as_deref(), Some("profile.dev.rpath"));

    // Two specs for one package.
    let ws = package("prof-two-specs", "[profile.dev.package.foo]\nopt-level = 1\n[profile.dev.package.\"foo@1.2.3\"]\nopt-level = 2\n").load().unwrap();
    let text = ws.profiles.resolve("dev", &query("foo")).unwrap_err();
    assert!(
        text.contains("multiple package overrides in profile `dev` match package `foo v1.2.3`"),
        "{text}"
    );

    let ws = package(
        "prof-warn",
        "[profile.test]\npanic = \"abort\"\n[profile.doc]\nopt-level = 1\n[profile.debug]\nopt-level = 1\n[profile.release]\nrustflags = [\"-C\", \"x\"]\ntrim-paths = \"all\"\nhint-mostly-unused = true\n",
    )
    .load()
    .unwrap();
    assert_eq!(
        messages(&ws.root_warnings),
        [
            "profile `doc` is deprecated and has no effect",
            "ignoring `hint-mostly-unused` profile option",
            "`panic` setting is ignored for `test` profile"
        ]
    );
    assert_eq!(ws.root_unsupported.len(), 1);
    assert_eq!(ws.root_unsupported[0].key, "profile.release.rustflags");
}

#[test]
fn profiles_count_only_in_the_workspace_root() {
    let fx = Fixture::new("prof-non-root");
    fx.package(
        "",
        "root",
        "[workspace]\nmembers = [\"m\"]\n[profile.dev]\nopt-level = 1\n",
    );
    fx.package(
        "m",
        "m",
        "[profile.dev]\nopt-level = 3\n[patch.crates-io]\nx = { path = \"x\" }\n",
    );
    for start in ["", "m"] {
        let ws = Workspace::load(&fx.path(start), None).unwrap();
        assert_eq!(
            ws.profiles.resolve("dev", &query("m")).unwrap().opt_level,
            "1"
        );
        let found = messages(&ws.root_warnings);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].starts_with("profiles for the non root package will be ignored"));
        assert!(found[1].starts_with("patch for the non root package will be ignored"));
        assert_eq!(ws.root_warnings[0].file, fx.path("m/Cargo.toml"));
        // The ignored `[patch]` is not something to refuse the build for.
        assert!(ws.unsupported().is_empty());
    }
}

// -------------------------------------------------------------------- lints

#[test]
fn lints_become_flags_in_cargo_order() {
    let p = package(
        "lints",
        r#"
[lints.rust]
unsafe_code = "forbid"
unused = { level = "allow", priority = -1 }
unexpected_cfgs = { level = "warn", check-cfg = ['cfg(foo)', 'cfg(bar, values("a"))'] }

[lints.clippy]
all = { level = "deny", priority = -1 }
pedantic = { level = "warn", priority = -1 }
needless_return = "allow"

[lints.rustdoc]
broken_intra_doc_links = "deny"

[lints.cargo]
something = "warn"
"#,
    )
    .single();
    assert_eq!(
        p.lints.rustflags(),
        [
            // Priority -1 first; within a priority, reverse name order.
            "--allow=unused",
            "--warn=clippy::pedantic",
            "--deny=clippy::all",
            "--forbid=unsafe_code",
            "--warn=unexpected_cfgs",
            "--allow=clippy::needless_return",
            "--deny=rustdoc::broken_intra_doc_links",
            "--check-cfg",
            "cfg(foo)",
            "--check-cfg",
            "cfg(bar, values(\"a\"))",
        ]
    );
    assert_eq!(p.lints.lints.len(), 8);
    let unused = p.lints.lints.iter().find(|l| l.name == "unused").unwrap();
    assert_eq!(
        (unused.tool.as_str(), unused.level, unused.priority),
        ("rust", LintLevel::Allow, -1)
    );
    assert!(p.warnings.is_empty(), "{:?}", p.warnings);
    assert!(
        package("lints-none", "")
            .single()
            .lints
            .rustflags()
            .is_empty()
    );
}

#[test]
fn lints_are_inherited_whole() {
    let fx = virtual_workspace("ws-lints");
    let ws = fx.load().unwrap();
    assert_eq!(
        ws.member("core").unwrap().lints.rustflags(),
        ["--forbid=unsafe_code"]
    );
    assert!(ws.member("app").unwrap().lints.lints.is_empty());

    let text = package("lints-override", "[lints]\nworkspace = true\n[lints.rust]\nx = \"warn\"\n[workspace.lints.rust]\ny = \"warn\"\n").error();
    assert!(
        text.contains("cannot override `workspace.lints` in `lints`"),
        "{text}"
    );
}

#[test]
fn lint_errors_and_warnings() {
    for (tag, lints, wanted) in [
        (
            "lint-name",
            "[lints.rust]\n\"clippy::x\" = \"warn\"\n",
            "`lints.rust.clippy::x` is not a valid lint name; try `lints.clippy.x`",
        ),
        (
            "lint-level",
            "[lints.rust]\nx = \"error\"\n",
            "unknown lint level `error`",
        ),
        (
            "lint-no-level",
            "[lints.rust]\nx = { priority = 1 }\n",
            "missing the lint level",
        ),
        (
            "lint-check-cfg",
            "[lints.rust]\nunexpected_cfgs = { level = \"warn\", check-cfg = \"cfg(foo)\" }\n",
            "must be a list of string",
        ),
    ] {
        let text = package(tag, lints).error();
        assert!(text.contains(wanted), "{tag}: {text}");
    }
    let p = package("lint-tool", "[lints.foo]\nx = \"warn\"\n").single();
    assert!(
        p.warnings[0]
            .message
            .starts_with("unrecognized lint tool `lints.foo`")
    );
    assert_eq!(p.lints.rustflags(), ["--warn=foo::x"]);
}

// -------------------------------------------------------------- unsupported

#[test]
fn unsupported_sections_are_reported() {
    let fx = Fixture::new("unsupported");
    fx.write(
        "Cargo.toml",
        r#"cargo-features = ["edition2027", "other"]

[package]
name = "p"
version = "0.1.0"

[patch.crates-io]
foo = { path = "foo" }

[replace]
"bar:1.0.0" = { path = "bar" }

[badges]
maintenance = { status = "actively-developed" }
"#,
    );
    fx.touch(&["src/lib.rs"]);
    let ws = fx.load().unwrap();
    let found: Vec<(&str, &str)> = ws
        .unsupported()
        .iter()
        .map(|u| (u.key.as_str(), u.what.as_str()))
        .collect();
    assert_eq!(
        found,
        [
            ("replace", "`[replace]` sections"),
            ("cargo-features", "unstable features (`edition2027`)"),
            ("cargo-features", "unstable features (`other`)"),
        ]
    );
    let found: Vec<&str> = ws.warnings().iter().map(|w| w.message.as_str()).collect();
    assert_eq!(
        found,
        ["`package.edition` is unspecified, defaulting to `2015` while the latest is `2024`"]
    );

    // Empty tables ask for nothing.
    let ws = package("unsupported-empty", "[patch]\n[replace]\n")
        .load()
        .unwrap();
    assert!(ws.unsupported().is_empty());

    // In a virtual manifest too.
    let fx = Fixture::new("unsupported-virtual");
    fx.write(
        "Cargo.toml",
        "[workspace]\nmembers = []\n[patch.crates-io]\nfoo = { path = \"foo\" }\n\
         [replace]\n\"bar:1.0.0\" = { path = \"bar\" }\n",
    );
    let ws = fx.load().unwrap();
    assert_eq!(ws.root_unsupported.len(), 1);
    // `[patch]` is read: the source, and each entry as a dependency.
    assert_eq!(ws.patches.len(), 1);
    assert_eq!(ws.patches[0].source, "crates-io");
    assert_eq!(ws.patches[0].deps[0].name, "foo");
    assert_eq!(ws.patches[0].deps[0].path(), Some(fx.path("foo").as_path()));
}

#[test]
fn path_helpers() {
    let base = std::env::temp_dir();
    assert_eq!(
        normalize(&base.join("a").join("..").join(".").join("b")),
        base.join("b")
    );
    assert_eq!(
        relative_to(&base.join("a").join("b"), &base.join("a")),
        Path::new("b")
    );
    assert_eq!(
        relative_to(&base.join("x").join("f"), &base.join("a").join("b")),
        Path::new("..").join("..").join("x").join("f")
    );
}

/// The profiles of `manifest` with the configuration `config` (the
/// `[profile]` table's contents by profile) layered over for a build with
/// `requested`.
fn layered(manifest: &str, config: &str, requested: &str) -> Result<Profiles, String> {
    // One directory per call: the tests run side by side.
    let tag = format!(
        "profiles-config-{}-{requested}-{}",
        manifest.len(),
        config.len()
    );
    let mut profiles = package(&tag, manifest).load().unwrap().profiles;
    let config: toml::Table = config.parse().unwrap();
    let findings = profiles
        .apply_config(requested, Path::new("config"), &mut |name| {
            Ok(config.get(name).and_then(|v| v.as_table()).cloned())
        })
        .map_err(|e| e.to_string())?;
    assert!(findings.warnings.is_empty(), "{:?}", findings.warnings);
    match findings.unsupported.first() {
        Some(unsupported) => Err(unsupported.to_string()),
        None => Ok(profiles),
    }
}

#[test]
fn config_profiles_layer_over_the_manifest() {
    let manifest = r#"
[profile.dev]
opt-level = 1
codegen-units = 4

[profile.dev.package.special]
opt-level = 3
overflow-checks = false

[profile.dev.build-override]
opt-level = 2

[profile.fast]
inherits = "release"
lto = "thin"
"#;
    let config = r#"
[dev]
debug = "line-tables-only"
codegen-units = 8

[dev.package."*"]
debug = false

[dev.package.special]
opt-level = "s"

[dev.build-override]
debug = true

[fast]
inherits = "dev"
strip = true

[unused]
opt-level = "bogus"
"#;
    let outside = ProfileQuery {
        is_member: false,
        is_local: false,
        ..query("other")
    };
    let profiles = layered(manifest, config, "dev").unwrap();
    // Setting by setting: the configuration wins, the manifest stays.
    let dev = profiles.resolve("dev", &query("p")).unwrap();
    assert_eq!(dev.opt_level, "1");
    assert_eq!(dev.debug, DebugInfo::LineTablesOnly);
    assert_eq!(dev.codegen_units, Some(8));
    // `package."*"` from the configuration alone.
    let dep = profiles.resolve("dev", &outside).unwrap();
    assert_eq!(dep.debug, DebugInfo::None);
    // A spec both have: merged.
    let special = profiles.resolve("dev", &query("special")).unwrap();
    assert_eq!(special.opt_level, "s");
    assert!(!special.overflow_checks);
    // `build-override` merged.
    let host = ProfileQuery {
        for_host: true,
        ..query("p")
    };
    let host = profiles.resolve("dev", &host).unwrap();
    assert_eq!(host.opt_level, "2");
    assert_eq!((host.debug, host.debug_deferred), (DebugInfo::Full, false));
    // `test` inherits the layered `dev`.
    let profiles = layered(manifest, config, "test").unwrap();
    let test = profiles.resolve("test", &query("p")).unwrap();
    assert_eq!(test.debug, DebugInfo::LineTablesOnly);
    // `inherits` of the configuration wins.
    let profiles = layered(manifest, config, "fast").unwrap();
    let fast = profiles.resolve("fast", &query("p")).unwrap();
    assert_eq!(fast.lto, Lto::Thin);
    assert_eq!(fast.strip, Strip::Symbols);
    assert_eq!(fast.opt_level, "1");
    assert_eq!(fast.debug, DebugInfo::LineTablesOnly);
}

#[test]
fn config_only_profiles() {
    let config = r#"
[dev]
opt-level = 1

[custom]
inherits = "mid"
opt-level = "z"

[mid]
inherits = "release"
debug = 1

[orphan]
opt-level = 2

[bad]
inherits = "release"
opt-level = 9

[flags]
inherits = "dev"
rustflags = ["-g"]
"#;
    // Built-in profiles the manifest does not mention.
    let profiles = layered("", config, "dev").unwrap();
    assert_eq!(profiles.resolve("dev", &query("p")).unwrap().opt_level, "1");
    assert!(!profiles.contains("custom"));
    // A custom one, through a parent the configuration alone has too.
    let profiles = layered("", config, "custom").unwrap();
    let custom = profiles.resolve("custom", &query("p")).unwrap();
    assert_eq!(custom.opt_level, "z");
    // What its `inherits` chain starts from, whatever its settings.
    assert!(custom.release);
    assert_eq!(custom.debug, DebugInfo::Limited);
    assert!(!custom.debug_assertions);
    assert_eq!(profiles.dir_name("custom"), "custom");
    // cargo's errors.
    let error = layered("", config, "orphan").unwrap_err();
    assert!(error.contains("missing an `inherits` directive"), "{error}");
    let error = layered("", "[release]\ninherits = \"dev\"\n", "release").unwrap_err();
    assert!(
        error.contains("must not be specified in root profile"),
        "{error}"
    );
    let error = layered("", config, "bad").unwrap_err();
    assert!(error.contains("opt-level"), "{error}");
    let error = layered("", config, "flags").unwrap_err();
    assert!(error.contains("not supported yet"), "{error}");
    // What the build does not use is not read.
    assert!(layered("", "[bad]\nopt-level = 9\n", "dev").is_ok());
    assert!(!layered("", "", "nope").unwrap().contains("nope"));
}
