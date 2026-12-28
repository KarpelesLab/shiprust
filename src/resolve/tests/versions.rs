//! The version resolver, without a lock file.

use super::*;

#[test]
fn picks_the_highest_version_that_matches() {
    let mut world = World::with_root("highest", "a = \"1.1\"\nb = \"0.2\"\nc = \"=1.0.1\"");
    for version in ["1.0.0", "1.1.0", "1.2.3", "2.0.0"] {
        world.publish(krate("a", version));
    }
    for version in ["0.1.9", "0.2.0", "0.2.7", "0.3.0"] {
        world.publish(krate("b", version));
    }
    for version in ["1.0.0", "1.0.1", "1.0.2"] {
        world.publish(krate("c", version));
    }
    let resolved = world.ok();
    assert_eq!(
        registry_versions(&resolved),
        ["a 1.2.3", "b 0.2.7", "c 1.0.1"]
    );
    assert_eq!(
        deps_of(&resolved, "root"),
        ["a 1.2.3", "b 0.2.7", "c 1.0.1"]
    );
    assert_eq!(resolved.lock_status(), LockStatus::Created);
    let a = resolved
        .packages()
        .iter()
        .find(|p| p.id.name == "a")
        .unwrap();
    assert_eq!(a.id.source, Some(SourceId::crates_io()));
    assert_eq!(a.summary.checksum, Some(krate("a", "1.2.3").checksum));
    assert!(!a.member);
    assert!(resolved.member("root").unwrap().member);
}

#[test]
fn one_version_per_compatible_range() {
    // `a` takes any 1.x of `c`, `b` only 1.1.0: there is one `c`.
    let mut world = World::with_root("onever", "a = \"1\"\nb = \"1\"");
    world
        .publish(krate("a", "1.0.0").dep(dep("c", "^1.0")))
        .publish(krate("b", "1.0.0").dep(dep("c", "=1.1.0")));
    for version in ["1.0.0", "1.1.0", "1.2.0"] {
        world.publish(krate("c", version));
    }
    let resolved = world.ok();
    assert_eq!(
        registry_versions(&resolved),
        ["a 1.0.0", "b 1.0.0", "c 1.1.0"]
    );
    assert_eq!(deps_of(&resolved, "a"), ["c 1.1.0"]);
    assert_eq!(deps_of(&resolved, "b"), ["c 1.1.0"]);
}

#[test]
fn incompatible_ranges_coexist() {
    let mut world = World::with_root("coexist", "a = \"1\"\nb = \"1\"\nc = \"0.1\"");
    world
        .publish(krate("a", "1.0.0").dep(dep("c", "1")))
        .publish(krate("b", "1.0.0").dep(dep("c", "2")));
    for version in [
        "0.1.0", "0.1.5", "0.2.0", "1.0.0", "1.4.0", "2.0.0", "2.1.0",
    ] {
        world.publish(krate("c", version));
    }
    let resolved = world.ok();
    assert_eq!(
        registry_versions(&resolved),
        ["a 1.0.0", "b 1.0.0", "c 0.1.5", "c 1.4.0", "c 2.1.0"]
    );
    assert_eq!(deps_of(&resolved, "a"), ["c 1.4.0"]);
    assert_eq!(deps_of(&resolved, "b"), ["c 2.1.0"]);
    assert_eq!(
        deps_of(&resolved, "root"),
        ["a 1.0.0", "b 1.0.0", "c 0.1.5"]
    );
}

#[test]
fn a_range_over_two_majors_can_take_both() {
    // What cargo does too: `>=1` is satisfied by the newest version even
    // when an older one is in the graph already.
    let mut world = World::with_root("twomajors", "a = \"1\"\nc = \"=1.0.0\"");
    world
        .publish(krate("a", "1.0.0").dep(dep("c", ">=1")))
        .publish(krate("c", "1.0.0"))
        .publish(krate("c", "2.0.0"));
    let resolved = world.ok();
    assert_eq!(
        registry_versions(&resolved),
        ["a 1.0.0", "c 1.0.0", "c 2.0.0"]
    );
}

#[test]
fn goes_back_on_a_choice_that_leads_nowhere() {
    // `c` is chosen first (fewer candidates than `b`), as 1.2.0; every `b`
    // wants 1.1.0.
    let mut world = World::with_root("backtrack", "b = \"1\"\nc = \"1\"");
    for version in ["1.0.0", "1.0.1", "1.0.2", "1.0.3"] {
        world.publish(krate("b", version).dep(dep("c", "=1.1.0")));
    }
    for version in ["1.0.0", "1.1.0", "1.2.0"] {
        world.publish(krate("c", version));
    }
    let resolved = world.ok();
    assert_eq!(registry_versions(&resolved), ["b 1.0.3", "c 1.1.0"]);
}

#[test]
fn goes_back_to_an_older_version_of_the_dependent() {
    // The newest `a` needs a `c` that `b` rules out; the one before fits.
    let mut world = World::with_root("older", "a = \"1\"\nb = \"1\"");
    world
        .publish(krate("a", "1.0.0").dep(dep("c", "^1.0")))
        .publish(krate("a", "1.1.0").dep(dep("c", "^1.2")))
        .publish(krate("b", "1.0.0").dep(dep("c", ">=1.0, <1.2")))
        .publish(krate("b", "0.9.0"));
    for version in ["1.0.0", "1.1.0", "1.2.0", "1.3.0"] {
        world.publish(krate("c", version));
    }
    let resolved = world.ok();
    assert_eq!(
        registry_versions(&resolved),
        ["a 1.0.0", "b 1.0.0", "c 1.1.0"]
    );
}

#[test]
fn a_conflict_names_the_packages_and_the_requirements() {
    let mut world = World::with_root("conflict", "a = \"1\"\nc = \"=1.0.0\"");
    world
        .publish(krate("a", "1.0.0").dep(dep("c", "^1.1")))
        .publish(krate("c", "1.0.0"))
        .publish(krate("c", "1.1.0"))
        .publish(krate("c", "1.2.0"));
    let error = world.err();
    let root = world.temp.0.display().to_string();
    assert_eq!(
        error,
        format!(
            "failed to select a version for `c`.\n    \
             ... required by package `a v1.0.0`\n    \
             ... which satisfies dependency `a = \"^1\"` of package `root v0.1.0 ({root})`\n\
             versions that meet the requirements `^1.1` are: 1.2.0, 1.1.0\n\n\
             all possible versions conflict with previously selected packages.\n\n  \
             previously selected package `c v1.0.0`\n    \
             ... which satisfies dependency `c = \"=1.0.0\"` of package `root v0.1.0 ({root})`\n\n\
             failed to select a version for `c` which could resolve this conflict"
        )
    );
}

#[test]
fn no_version_or_no_package() {
    let mut world = World::with_root("nomatch", "a = \"2\"");
    world
        .publish(krate("a", "1.0.0"))
        .publish(krate("a", "1.1.0"));
    let root = world.temp.0.display().to_string();
    assert_eq!(
        world.err(),
        format!(
            "failed to select a version for the requirement `a = \"^2\"`\n\
             candidate versions found which didn't match: 1.1.0, 1.0.0\n\
             location searched: crates.io index\n\
             required by package `root v0.1.0 ({root})`"
        )
    );

    world.root("nothere = \"1\"");
    assert_eq!(
        world.err(),
        format!(
            "no matching package named `nothere` found\n\
             location searched: crates.io index\n\
             required by package `root v0.1.0 ({root})`"
        )
    );

    // The index tells `-` from `_` and upper from lower case.
    world.root("A = \"1\"");
    assert!(
        world
            .err()
            .starts_with("no matching package named `A` found")
    );
}

#[test]
fn yanked_versions_are_not_picked() {
    let mut world = World::with_root("yanked", "a = \"1\"");
    world
        .publish(krate("a", "1.0.0"))
        .publish(krate("a", "1.1.0").yanked());
    assert_eq!(registry_versions(&world.ok()), ["a 1.0.0"]);

    let mut world = World::with_root("yanked-all", "a = \"1\"");
    world
        .publish(krate("a", "1.0.0").yanked())
        .publish(krate("a", "0.9.0"));
    let error = world.err();
    assert!(
        error.starts_with(
            "failed to select a version for the requirement `a = \"^1\"`\n\
             the versions that match are yanked: 1.0.0\n"
        ),
        "{error}"
    );
}

#[test]
fn links_must_be_unique() {
    // The newest `b` links to what `a` links to: the one before does not.
    let mut world = World::with_root("links", "a = \"1\"\nb = \"1\"");
    world
        .publish(krate("a", "1.0.0").links("z"))
        .publish(krate("b", "1.0.0"))
        .publish(krate("b", "1.1.0").links("z"));
    assert_eq!(registry_versions(&world.ok()), ["a 1.0.0", "b 1.0.0"]);

    let mut world = World::with_root("links-conflict", "a = \"1\"\nb = \"1\"");
    world
        .publish(krate("a", "1.0.0").links("z"))
        .publish(krate("b", "1.1.0").links("z"));
    let error = world.err();
    assert!(
        error.contains(
            "package `b` links to the native library `z`, but it conflicts with a previous \
             package which links to `z` as well:\npackage `a v1.0.0`"
        ),
        "{error}"
    );

    // Two versions of one package cannot both link to it either.
    let mut world = World::with_root("links-self", "a = \"1\"\nb = \"1\"");
    world
        .publish(krate("a", "1.0.0").dep(dep("s", "1")))
        .publish(krate("b", "1.0.0").dep(dep("s", "2")))
        .publish(krate("s", "1.0.0").links("s"))
        .publish(krate("s", "2.0.0").links("s"));
    assert!(world.err().contains("links to the native library `s`"));
}

#[test]
fn pre_releases_need_to_be_asked_for() {
    let mut world = World::with_root("prerelease", "a = \"1\"\nb = \"1.1.0-beta.1\"\nc = \"*\"");
    for name in ["a", "b", "c"] {
        world
            .publish(krate(name, "1.0.0"))
            .publish(krate(name, "1.1.0-beta.1"))
            .publish(krate(name, "1.1.0-beta.2"));
    }
    assert_eq!(
        registry_versions(&world.ok()),
        ["a 1.0.0", "b 1.1.0-beta.2", "c 1.0.0"]
    );

    let mut world = World::with_root("prerelease-only", "a = \"1\"");
    world.publish(krate("a", "1.0.0-rc.1"));
    assert!(
        world
            .err()
            .contains("candidate versions found which didn't match: 1.0.0-rc.1")
    );
}

#[test]
fn members_get_all_features_and_dependencies_what_is_asked() {
    let mut world = World::new("allfeatures");
    world.temp.package(
        ".",
        &manifest(
            "root",
            "0.1.0",
            "[features]\nextra = [\"dep:opt\"]\n\
             [dependencies]\n\
             opt = { version = \"1\", optional = true }\n\
             implicit = { version = \"1\", optional = true }\n\
             a = { version = \"1\", features = [\"fx\", \"fw\"] }\n\
             [build-dependencies]\nbuilder = \"1\"\n\
             [dev-dependencies]\ntester = \"1\"\n\
             [target.'cfg(windows)'.dependencies]\nwin = \"1\"\n\
             [target.wasm32-unknown-unknown.dependencies]\nwasm = \"1\"\n",
        ),
    );
    world
        .publish(krate("opt", "1.0.0"))
        .publish(krate("implicit", "1.0.0"))
        .publish(
            krate("a", "1.0.0")
                .dep(dep("x", "1").optional())
                .dep(dep("y", "1").optional())
                .dep(dep("z", "1").optional())
                .dep(dep("v", "1").optional())
                .dep(dep("always", "1"))
                .dep(dep("a-dev", "1").kind("dev"))
                .dep(dep("a-build", "1").kind("build"))
                .dep(dep("a-win", "1").target("cfg(windows)"))
                .feature("fx", &["dep:x"])
                .feature("fy", &["dep:y"])
                .feature("fw", &["z?/zf", "always/af"])
                .feature("fv", &["v/vf"]),
        )
        .publish(krate("x", "1.0.0"))
        .publish(krate("y", "1.0.0"))
        .publish(krate("z", "1.0.0").feature("zf", &[]))
        .publish(krate("v", "1.0.0").feature("vf", &[]))
        .publish(
            krate("always", "1.0.0")
                .feature("af", &["dep:deep"])
                .dep(dep("deep", "1").optional()),
        )
        .publish(krate("deep", "1.0.0"))
        .publish(krate("a-build", "1.0.0"))
        .publish(krate("a-win", "1.0.0"))
        .publish(krate("builder", "1.0.0"))
        .publish(krate("tester", "1.0.0").dep(dep("tester-dev", "1").kind("dev")))
        .publish(krate("win", "1.0.0"))
        .publish(krate("wasm", "1.0.0"));
    let resolved = world.ok();
    // Not there: `y` and `v` (no feature asks for them), the
    // dev-dependencies of registry packages. There: the member's optional
    // dependencies, `z` although only a weak feature names it, every
    // platform, build and dev dependencies of the member.
    assert_eq!(
        registry_versions(&resolved),
        [
            "a 1.0.0",
            "a-build 1.0.0",
            "a-win 1.0.0",
            "always 1.0.0",
            "builder 1.0.0",
            "deep 1.0.0",
            "implicit 1.0.0",
            "opt 1.0.0",
            "tester 1.0.0",
            "wasm 1.0.0",
            "win 1.0.0",
            "x 1.0.0",
            "z 1.0.0",
        ]
    );
    assert_eq!(
        deps_of(&resolved, "a"),
        [
            "a-build 1.0.0",
            "a-win 1.0.0",
            "always 1.0.0",
            "x 1.0.0",
            "z 1.0.0"
        ]
    );
    let features = |name: &str| -> Vec<String> {
        let package = resolved
            .packages()
            .iter()
            .find(|p| p.id.name == name)
            .unwrap();
        package.features.iter().cloned().collect()
    };
    assert_eq!(features("a"), ["fw", "fx"]);
    assert_eq!(features("z"), ["zf"]);
    assert_eq!(features("always"), ["af"]);
    assert_eq!(features("root"), ["extra", "implicit"]);
    // The queries: nothing about what is not needed.
    let queried = world.queried();
    assert!(!queried.contains(&"y".to_string()), "{queried:?}");
    assert!(!queried.contains(&"a-dev".to_string()), "{queried:?}");
    assert!(!queried.contains(&"tester-dev".to_string()), "{queried:?}");
}

#[test]
fn a_version_without_the_feature_is_not_a_candidate() {
    let mut world = World::with_root("feature", "a = { version = \"1\", features = [\"old\"] }");
    world
        .publish(krate("a", "1.0.0").feature("old", &[]))
        .publish(krate("a", "1.1.0").feature("new", &[]));
    assert_eq!(registry_versions(&world.ok()), ["a 1.0.0"]);

    world.root("a = { version = \"1\", features = [\"nope\"] }");
    world.lock = None;
    let error = world.err();
    assert!(
        error.contains(
            "versions that meet the requirements `^1` are: 1.1.0, 1.0.0\n\n\
             package `root` depends on `a` with feature `nope` but `a` does not have that \
             feature.\nhelp: available features: new\n"
        ),
        "{error}"
    );

    // A dependency that is not optional is not a feature.
    world.root("b = { version = \"1\", features = [\"inner\"] }");
    world.publish(krate("b", "1.0.0").dep(dep("inner", "1")));
    world.publish(krate("inner", "1.0.0"));
    let error = world.err();
    assert!(error.contains("it is required dependency"), "{error}");
}

#[test]
fn features_added_later_bring_their_dependencies() {
    // `shared` is first met without features, then `b` asks for `more`.
    let mut world = World::with_root("later", "shared = \"1\"\nb = \"1\"");
    world
        .publish(
            krate("shared", "1.0.0")
                .dep(dep("extra", "1").optional())
                .feature("more", &["dep:extra"]),
        )
        .publish(krate("b", "1.0.0").dep(dep("shared", "1").features(&["more"])))
        .publish(krate("b", "1.0.1").dep(dep("shared", "1").features(&["more"])))
        .publish(krate("extra", "1.0.0"));
    let resolved = world.ok();
    assert_eq!(
        registry_versions(&resolved),
        ["b 1.0.1", "extra 1.0.0", "shared 1.0.0"]
    );
    assert_eq!(deps_of(&resolved, "shared"), ["extra 1.0.0"]);
}

#[test]
fn default_features_follow_the_declarations() {
    let mut world = World::with_root(
        "defaults",
        "a = { version = \"1\", default-features = false }\nb = \"1\"",
    );
    world
        .publish(
            krate("a", "1.0.0")
                .dep(dep("std-only", "1").optional())
                .feature("default", &["std"])
                .feature("std", &["dep:std-only"]),
        )
        .publish(krate("b", "1.0.0"))
        .publish(krate("std-only", "1.0.0"));
    assert_eq!(registry_versions(&world.ok()), ["a 1.0.0", "b 1.0.0"]);

    // Another dependent that does not opt out turns them on.
    world.publish(krate("b", "1.1.0").dep(dep("a", "1")));
    world.lock = None;
    assert_eq!(
        registry_versions(&world.ok()),
        ["a 1.0.0", "b 1.1.0", "std-only 1.0.0"]
    );
}

#[test]
fn renamed_dependencies_resolve_to_their_package() {
    let mut world = World::with_root(
        "renamed",
        "old = { package = \"thing\", version = \"1\" }\nthing = \"2\"",
    );
    world
        .publish(krate("thing", "1.5.0"))
        .publish(krate("thing", "2.5.0").dep(dep("alias", "0.3").package("real")))
        .publish(krate("real", "0.3.1"));
    let resolved = world.ok();
    assert_eq!(
        registry_versions(&resolved),
        ["real 0.3.1", "thing 1.5.0", "thing 2.5.0"]
    );
    let root = resolved.member("root").unwrap();
    let names: Vec<(&str, String)> = root
        .deps
        .iter()
        .flat_map(|edge| {
            edge.decls.iter().map(|&decl| {
                (
                    root.summary.deps[decl].name.as_str(),
                    resolved.packages()[edge.pkg].id.version.to_string(),
                )
            })
        })
        .collect();
    assert_eq!(
        names,
        [("old", "1.5.0".to_string()), ("thing", "2.5.0".to_string())]
    );
}

#[test]
fn path_dependencies_in_and_out_of_the_workspace() {
    let mut world = World::new("paths");
    world.temp.file(
        "ws/Cargo.toml",
        "[workspace]\nmembers = [\"a\"]\nresolver = \"2\"\n",
    );
    world.temp.package(
        "ws/a",
        &manifest(
            "a",
            "0.1.0",
            "[dependencies]\n\
             inside = { path = \"../inside\" }\n\
             outside = { path = \"../../outside\", version = \"0.3\" }\n",
        ),
    );
    world.temp.package(
        "ws/inside",
        &manifest(
            "inside",
            "0.2.0",
            "[dev-dependencies]\ninside-dev = \"1\"\n",
        ),
    );
    world.temp.package(
        "outside",
        &manifest(
            "outside",
            "0.3.4",
            "[features]\nfancy = [\"dep:skipped\"]\n\
             [dependencies]\nreg = \"1\"\nnested = { path = \"nested\" }\n\
             skipped = { version = \"1\", optional = true }\n\
             [dev-dependencies]\noutside-dev = \"1\"\n",
        ),
    );
    world
        .temp
        .package("outside/nested", &manifest("nested", "1.0.0", ""));
    world.start = "ws".to_string();
    world
        .publish(krate("reg", "1.0.0"))
        .publish(krate("inside-dev", "1.0.0"))
        .publish(krate("outside-dev", "1.0.0"))
        .publish(krate("skipped", "1.0.0"));
    let resolved = world.ok();
    // `inside` is in the workspace directory, so it is a member and its
    // dev-dependencies count; `outside` is not.
    assert_eq!(
        versions(&resolved),
        [
            "a 0.1.0",
            "inside 0.2.0",
            "inside-dev 1.0.0",
            "nested 1.0.0",
            "outside 0.3.4",
            "reg 1.0.0",
        ]
    );
    let members: Vec<&str> = resolved.members().map(|p| p.id.name.as_str()).collect();
    assert_eq!(members, ["a", "inside"]);
    for package in resolved.packages() {
        assert_eq!(package.manifest.is_some(), package.id.source.is_none());
        assert_eq!(package.id.source.is_none(), package.summary.is_local());
    }
    let outside = resolved
        .packages()
        .iter()
        .find(|p| p.id.name == "outside")
        .unwrap();
    assert_eq!(
        outside.manifest.as_ref().unwrap().dir,
        world.temp.dir("outside")
    );
    assert_eq!(
        resolved.lock_text(),
        "# This file is automatically @generated by Cargo.\n\
         # It is not intended for manual editing.\n\
         version = 4\n\n\
         [[package]]\nname = \"a\"\nversion = \"0.1.0\"\ndependencies = [\n \"inside\",\n \"outside\",\n]\n\n\
         [[package]]\nname = \"inside\"\nversion = \"0.2.0\"\ndependencies = [\n \"inside-dev\",\n]\n\n\
         [[package]]\nname = \"inside-dev\"\nversion = \"1.0.0\"\n\
         source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
         checksum = \"e5c8e0a1b5ef9bb7e5c8e0a1b5ef9bb7e5c8e0a1b5ef9bb7e5c8e0a1b5ef9bb7\"\n\n\
         [[package]]\nname = \"nested\"\nversion = \"1.0.0\"\n\n\
         [[package]]\nname = \"outside\"\nversion = \"0.3.4\"\ndependencies = [\n \"nested\",\n \"reg\",\n]\n\n\
         [[package]]\nname = \"reg\"\nversion = \"1.0.0\"\n\
         source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
         checksum = \"e30b9b08a1a9a4f6e30b9b08a1a9a4f6e30b9b08a1a9a4f6e30b9b08a1a9a4f6\"\n"
            .replace(
                "e5c8e0a1b5ef9bb7e5c8e0a1b5ef9bb7e5c8e0a1b5ef9bb7e5c8e0a1b5ef9bb7",
                &krate("inside-dev", "1.0.0").checksum
            )
            .replace(
                "e30b9b08a1a9a4f6e30b9b08a1a9a4f6e30b9b08a1a9a4f6e30b9b08a1a9a4f6",
                &krate("reg", "1.0.0").checksum
            )
    );
}

#[test]
fn a_path_dependency_must_be_what_is_asked_for() {
    let mut world = World::new("pathreq");
    world.temp.package(
        "a",
        &manifest(
            "a",
            "0.1.0",
            "[dependencies]\nb = { path = \"../b\", version = \"2\" }\n",
        ),
    );
    world.temp.package("b", &manifest("b", "1.4.0", ""));
    world.start = "a".to_string();
    let b = world.temp.dir("b").display().to_string();
    let a = world.temp.dir("a").display().to_string();
    assert_eq!(
        world.err(),
        format!(
            "failed to select a version for the requirement `b = \"^2\"`\n\
             candidate versions found which didn't match: 1.4.0\n\
             location searched: {b}\n\
             required by package `a v0.1.0 ({a})`"
        )
    );

    // Another package than the one named.
    world.temp.package(
        "a",
        &manifest("a", "0.1.0", "[dependencies]\nc = { path = \"../b\" }\n"),
    );
    assert_eq!(
        world.err(),
        format!(
            "no matching package named `c` found\nlocation searched: {b}\n\
             required by package `a v0.1.0 ({a})`"
        )
    );

    // No package at all.
    world.temp.package(
        "a",
        &manifest(
            "a",
            "0.1.0",
            "[dependencies]\nc = { path = \"../nowhere\" }\n",
        ),
    );
    let error = world.err();
    assert!(
        error.starts_with(&format!(
            "failed to get `c` as a dependency of package `a v0.1.0 ({a})`\n\nCaused by:\n"
        )),
        "{error}"
    );
    assert!(error.contains("nowhere"), "{error}");
}

#[test]
fn two_local_packages_cannot_share_a_lock_entry() {
    let mut world = World::new("collision");
    world.temp.package(
        "a",
        &manifest(
            "a",
            "0.1.0",
            "[dependencies]\nb = { path = \"../b\" }\nc = { path = \"../c\" }\n",
        ),
    );
    world.temp.package(
        "b",
        &manifest("b", "0.1.0", "[dependencies]\nx = { path = \"x\" }\n"),
    );
    world.temp.package(
        "c",
        &manifest("c", "0.1.0", "[dependencies]\nx = { path = \"x\" }\n"),
    );
    world.temp.package("b/x", &manifest("x", "1.0.0", ""));
    world.temp.package("c/x", &manifest("x", "1.0.0", ""));
    world.start = "a".to_string();
    let error = world.err();
    assert!(
        error.starts_with("package collision in the lockfile: packages x v1.0.0"),
        "{error}"
    );
}

#[test]
fn says_what_is_not_supported() {
    // Git dependencies are supported, by sources that were given a cache.
    let mut world = World::with_root(
        "unsupported-git",
        "a = { git = \"https://example.com/a.git\", branch = \"main\" }",
    );
    let error = world.err();
    assert!(
        error.contains("was not given git sources") && error.contains("https://example.com/a.git"),
        "{error}"
    );

    let mut world = World::with_root(
        "unsupported-registry",
        "a = { version = \"1\", registry = \"mine\" }",
    );
    let error = world.err();
    assert!(
        error.contains("registries other than crates.io are not supported yet"),
        "{error}"
    );

    let mut world = World::new("unsupported-patch");
    world.temp.package(
        ".",
        &manifest(
            "root",
            "0.1.0",
            "[dependencies]\na = \"1\"\n[patch.crates-io]\na = { path = \"a\" }\n",
        ),
    );
    world.publish(krate("a", "1.0.0"));
    let error = world.err();
    assert!(
        error.contains("`patch`: `[patch]` sections are not supported yet"),
        "{error}"
    );

    // In a path dependency outside the workspace too; but not for what a
    // build never uses of it.
    let mut world = World::new("unsupported-path");
    world.temp.package(
        "a",
        &manifest("a", "0.1.0", "[dependencies]\nb = { path = \"../b\" }\n"),
    );
    world.temp.package(
        "b",
        &manifest(
            "b",
            "0.1.0",
            "[dev-dependencies]\nc = { version = \"1\", registry = \"mine\" }\n",
        ),
    );
    world.start = "a".to_string();
    assert_eq!(versions(&world.ok()), ["a 0.1.0", "b 0.1.0"]);
    world.temp.package(
        "b",
        &manifest(
            "b",
            "0.1.0",
            "[dependencies]\nc = { version = \"1\", registry = \"mine\" }\n",
        ),
    );
    world.lock = None;
    let error = world.err();
    assert!(
        error.contains(
            "`dependencies.c.registry`: registries other than crates.io are not supported yet"
        ),
        "{error}"
    );
}

#[test]
fn cycles_are_refused_unless_through_dev_dependencies() {
    let mut world = World::with_root("cycle", "a = \"1\"");
    world
        .publish(krate("a", "1.0.0").dep(dep("b", "1")))
        .publish(krate("b", "1.0.0").dep(dep("a", "1")));
    let error = world.err();
    assert!(
        error.starts_with(
            "cyclic package dependency: package `a v1.0.0` depends on itself. Cycle:\n"
        ),
        "{error}"
    );
    assert!(
        error.contains("dependency `a = \"^1\"` of package `b v1.0.0`"),
        "{error}"
    );

    let mut world = World::new("devcycle");
    world
        .temp
        .file("Cargo.toml", "[workspace]\nmembers = [\"a\", \"b\"]\n");
    world.temp.package(
        "a",
        &manifest(
            "a",
            "0.1.0",
            "[dev-dependencies]\nb = { path = \"../b\" }\n",
        ),
    );
    world.temp.package(
        "b",
        &manifest("b", "0.1.0", "[dependencies]\na = { path = \"../a\" }\n"),
    );
    let resolved = world.ok();
    assert_eq!(deps_of(&resolved, "a"), ["b 0.1.0"]);
    assert_eq!(deps_of(&resolved, "b"), ["a 0.1.0"]);
}

#[test]
fn prefers_versions_the_rust_version_allows() {
    let publish = |world: &mut World| {
        world
            .publish(krate("a", "1.0.0"))
            .publish(krate("a", "1.1.0").rust_version("1.65"))
            .publish(krate("a", "1.2.0").rust_version("1.80"))
            .publish(krate("b", "1.0.0").rust_version("1.90.1"));
    };
    let root = |resolver: &str, rust_version: &str| {
        format!(
            "[package]\nname = \"root\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             resolver = \"{resolver}\"\n{rust_version}\n[dependencies]\na = \"1\"\nb = \"1\"\n"
        )
    };

    // Resolver 3: the newest version the workspace's Rust can build; a
    // newer one only when there is nothing else.
    let mut world = World::new("msrv3");
    world
        .temp
        .package(".", &root("3", "rust-version = \"1.70\""));
    publish(&mut world);
    assert_eq!(registry_versions(&world.ok()), ["a 1.1.0", "b 1.0.0"]);

    // Resolvers 1 and 2 do not look.
    let mut world = World::new("msrv2");
    world
        .temp
        .package(".", &root("2", "rust-version = \"1.70\""));
    publish(&mut world);
    assert_eq!(registry_versions(&world.ok()), ["a 1.2.0", "b 1.0.0"]);

    // Without a `rust-version`, the toolchain's version stands in.
    let mut world = World::new("msrv-toolchain");
    world.temp.package(".", &root("3", ""));
    publish(&mut world);
    world.options.toolchain = RustVersion::parse("1.60.0");
    assert_eq!(registry_versions(&world.ok()), ["a 1.0.0", "b 1.0.0"]);
    world.options.toolchain = RustVersion::parse("1.85.0-nightly");
    world.lock = None;
    assert_eq!(registry_versions(&world.ok()), ["a 1.2.0", "b 1.0.0"]);

    // The policy can be set either way.
    let mut world = World::new("msrv-policy");
    world
        .temp
        .package(".", &root("3", "rust-version = \"1.70\""));
    publish(&mut world);
    world.options.rust_version_policy = Some(RustVersionPolicy::Allow);
    assert_eq!(registry_versions(&world.ok()), ["a 1.2.0", "b 1.0.0"]);
    let mut world = World::new("msrv-policy2");
    world
        .temp
        .package(".", &root("2", "rust-version = \"1.70\""));
    publish(&mut world);
    world.options.rust_version_policy = Some(RustVersionPolicy::Fallback);
    assert_eq!(registry_versions(&world.ok()), ["a 1.1.0", "b 1.0.0"]);
}

#[test]
fn the_index_is_asked_in_batches() {
    // A chain five deep, three wide at each level.
    let mut world = World::with_root("batches", "l0a = \"1\"\nl0b = \"1\"\nl0c = \"1\"");
    for level in 0..5 {
        for name in ["a", "b", "c"] {
            let mut published = krate(&format!("l{level}{name}"), "1.0.0");
            if level < 4 {
                for next in ["a", "b", "c"] {
                    published = published.dep(dep(&format!("l{}{next}", level + 1), "1"));
                }
            }
            world.publish(published);
        }
    }
    let resolved = world.ok();
    assert_eq!(registry_versions(&resolved).len(), 15);
    let batches = world.shared.batches.borrow().clone();
    assert_eq!(batches.len(), 5, "{batches:?}");
    assert!(batches.iter().all(|batch| batch.len() == 3), "{batches:?}");
    let mut all: Vec<&String> = batches.iter().flatten().collect();
    all.sort();
    all.dedup();
    assert_eq!(all.len(), 15);
}

#[test]
fn offline_names_what_is_missing() {
    let mut world = World::with_root("offline", "a = \"1\"\nb = \"1\"");
    world
        .publish(krate("a", "1.0.0").dep(dep("c", "1")))
        .publish(krate("b", "1.0.0"))
        .publish(krate("c", "1.0.0"));
    world
        .shared
        .unreachable
        .borrow_mut()
        .extend(["b".to_string(), "c".to_string()]);
    match world.resolve() {
        Err(ResolveError::Offline(missing)) => {
            assert_eq!(missing, ["the index entry of crate `b`"]);
        }
        other => panic!("{:?}", other.map(|r| versions(&r))),
    }
}

#[test]
fn summaries_survive_the_index_format() {
    let published = krate("a", "1.2.3-rc.1+build.5")
        .dep(dep("plain", "1"))
        .dep(
            dep("alias", ">=0.3, <0.5")
                .package("real")
                .optional()
                .no_default(),
        )
        .dep(dep("tool", "~1.2").kind("build").features(&["x", "y"]))
        .dep(dep("win", "0.1").target("cfg(all(windows, target_env = \"msvc\"))"))
        .dep(dep("test", "*").kind("dev"))
        .dep(dep("hidden", "1").optional())
        .feature("default", &["std"])
        .feature("std", &["alias?/std", "dep:hidden", "plain/std"])
        .links("a")
        .rust_version("1.70");
    let summary = published.summary().unwrap();
    assert_eq!(
        summary.id.to_string(),
        format!("a 1.2.3-rc.1+build.5 ({})", SourceId::crates_io())
    );
    assert_eq!(summary.deps.len(), 6);
    assert_eq!(summary.deps[1].name, "alias");
    assert_eq!(summary.deps[1].package, "real");
    assert!(summary.deps[1].is_renamed() && summary.deps[1].optional);
    assert!(!summary.deps[1].default_features);
    assert_eq!(summary.deps[2].kind, DepKind::Build);
    assert_eq!(summary.deps[2].features, ["x", "y"]);
    // `alias` is optional and no feature says `dep:alias`: it is a feature.
    let features: Vec<&str> = summary.features.keys().map(String::as_str).collect();
    assert_eq!(features, ["alias", "default", "std"]);
    assert_eq!(summary.links.as_deref(), Some("a"));
    assert_eq!(summary.rust_version, RustVersion::parse("1.70"));

    let line = summary.to_index_line();
    let entry = registry::index::parse_line(&line).expect("an index line");
    let again = Summary::from_index(&entry, &SourceId::crates_io()).unwrap();
    assert_eq!(again, summary);

    // What cargo leaves out of an index, the resolver does too.
    for broken in [
        krate("b", "1.0.0").feature("f", &["nothing"]),
        krate("b", "1.0.0").feature("f", &["dep:nothing"]),
        krate("b", "1.0.0")
            .dep(dep("req", "1"))
            .feature("f", &["dep:req"]),
        krate("b", "1.0.0").feature("f", &["nothing/x"]),
        krate("b", "1.0.0")
            .dep(dep("req", "1"))
            .feature("f", &["req?/x"]),
        krate("b", "1.0.0").dep(dep("req", "not a requirement")),
        krate("b", "1.0.0")
            .dep(dep("o", "1").optional())
            .feature("o", &[]),
    ] {
        assert!(broken.summary().is_none(), "{}", broken.line());
    }
}

#[test]
fn rust_versions() {
    let v = |text: &str| RustVersion::parse(text).unwrap();
    assert_eq!(
        v("1.70"),
        RustVersion {
            major: 1,
            minor: 70,
            patch: 0
        }
    );
    assert_eq!(
        v("1.70.2"),
        RustVersion {
            major: 1,
            minor: 70,
            patch: 2
        }
    );
    assert_eq!(v("1.95.0-beta.3").to_string(), "1.95.0");
    assert!(RustVersion::parse("one").is_none());
    assert!(RustVersion::parse("1.2.3.4").is_none());
    assert!(v("1.70").is_compatible_with(&v("1.70.0")));
    assert!(v("1.70").is_compatible_with(&v("1.95.1")));
    assert!(!v("1.70.1").is_compatible_with(&v("1.70.0")));
    assert!(!v("1.96").is_compatible_with(&v("1.95.1")));
}

#[test]
fn reachable_follows_the_platforms() {
    let mut world = World::new("reachable");
    world.temp.package(
        ".",
        &manifest(
            "root",
            "0.1.0",
            "[dependencies]\nboth = \"1\"\n\
             [dev-dependencies]\ntester = \"1\"\n\
             [build-dependencies]\nbuilder = \"1\"\n\
             [target.'cfg(windows)'.dependencies]\nwin = \"1\"\n\
             [target.'cfg(unix)'.dependencies]\nnix = \"1\"\n",
        ),
    );
    world
        .publish(
            krate("both", "1.0.0")
                .dep(dep("win-inner", "1").target("x86_64-pc-windows-msvc"))
                .dep(dep("opt", "1").optional()),
        )
        .publish(krate("tester", "1.0.0"))
        .publish(krate("builder", "1.0.0"))
        .publish(krate("win", "1.0.0"))
        .publish(krate("nix", "1.0.0"))
        .publish(krate("win-inner", "1.0.0"))
        .publish(krate("opt", "1.0.0"));
    let resolved = world.ok();
    let linux = CfgSet::from_rustc("unix\ntarget_os=\"linux\"\n").unwrap();
    let windows = CfgSet::from_rustc("windows\ntarget_os=\"windows\"\n").unwrap();
    let linux = TargetCfg {
        triple: "x86_64-unknown-linux-gnu",
        cfg: &linux,
    };
    let windows = TargetCfg {
        triple: "x86_64-pc-windows-msvc",
        cfg: &windows,
    };
    let names = |dev: bool, platforms: &[TargetCfg<'_>]| -> Vec<String> {
        resolved
            .reachable(&resolved.default_members(), dev, platforms)
            .into_iter()
            .map(|id| id.name)
            .collect()
    };
    assert_eq!(names(false, &[linux]), ["both", "builder", "nix", "root"]);
    assert_eq!(
        names(true, &[linux]),
        ["both", "builder", "nix", "root", "tester"]
    );
    assert_eq!(
        names(false, &[windows, linux]),
        ["both", "builder", "nix", "root", "win", "win-inner"]
    );
}
