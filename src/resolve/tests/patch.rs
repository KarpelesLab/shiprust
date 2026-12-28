//! `[patch]`: what stands in for what, the lock file, the unused ones.

use super::*;

/// A world whose root depends on `foo = "1"`, with `foo` 1.0.0 and 1.0.9
/// published, and a patch table as `patch`.
fn patched(tag: &str, patch: &str) -> World {
    let mut world = World::new(tag);
    world.publish(krate("foo", "1.0.0"));
    world.publish(krate("foo", "1.0.9"));
    world.publish(krate("bar", "1.0.0"));
    write_root(&world, patch);
    world
}

fn write_root(world: &World, patch: &str) {
    world.temp.package(
        ".",
        &manifest(
            "root",
            "0.1.0",
            &format!("[dependencies]\nfoo = \"1\"\n{patch}"),
        ),
    );
}

#[test]
fn a_patch_is_preferred_and_locked() {
    let mut world = patched(
        "patch-used",
        "[patch.crates-io]\nfoo = { path = \"foo\" }\n",
    );
    world.temp.package(
        "foo",
        &manifest("foo", "1.0.5", "[dependencies]\nbar = \"1\"\n"),
    );
    let resolved = world.ok();
    // The lower, patched version wins over 1.0.9, and brings its own
    // dependencies.
    assert_eq!(
        versions(&resolved),
        ["bar 1.0.0", "foo 1.0.5", "root 0.1.0"]
    );
    assert_eq!(registry_versions(&resolved), ["bar 1.0.0"]);
    assert!(resolved.warnings().is_empty());
    assert!(!resolved.lock_text().contains("patch.unused"));
    world.queried();

    // With the lock file the patch stays and the registry is not asked.
    let again = world.ok();
    assert_eq!(again.lock_status(), LockStatus::Unchanged);
    assert_eq!(world.queried(), [] as [&str; 0]);

    // Without the patch, the registry's version is back.
    write_root(&world, "");
    assert_eq!(versions(&world.ok()), ["foo 1.0.9", "root 0.1.0"]);
}

#[test]
fn a_patch_the_lock_file_does_not_have_is_unused() {
    let mut world = patched("patch-unused", "");
    let resolved = world.ok();
    assert_eq!(versions(&resolved), ["foo 1.0.9", "root 0.1.0"]);

    // Locked to 1.0.9: a patch of another version waits for an update.
    write_root(&world, "[patch.crates-io]\nfoo = { path = \"foo\" }\n");
    world.temp.package("foo", &manifest("foo", "1.0.5", ""));
    let resolved = world.ok();
    assert_eq!(versions(&resolved), ["foo 1.0.9", "root 0.1.0"]);
    assert!(
        resolved
            .lock_text()
            .ends_with("\n[[patch.unused]]\nname = \"foo\"\nversion = \"1.0.5\"\n"),
        "{}",
        resolved.lock_text()
    );
    let [warning] = resolved.warnings() else {
        panic!("{:?}", resolved.warnings());
    };
    assert!(warning.starts_with("patch `foo v1.0.5 ("), "{warning}");
    assert!(warning.contains("was not used in the crate graph\nhelp: Check that"));
    // The lock file with the unused patch is stable.
    assert_eq!(world.ok().lock_status(), LockStatus::Unchanged);

    // A patch of the locked version takes its place at once.
    world.temp.package("foo", &manifest("foo", "1.0.9", ""));
    let resolved = world.ok();
    assert_eq!(versions(&resolved), ["foo 1.0.9", "root 0.1.0"]);
    assert_eq!(registry_versions(&resolved), [] as [&str; 0]);
    assert!(resolved.warnings().is_empty());

    // An update moves to the patch.
    world.temp.package("foo", &manifest("foo", "1.0.5", ""));
    world.options.unlock = Unlock::Everything;
    assert_eq!(versions(&world.ok()), ["foo 1.0.5", "root 0.1.0"]);
}

#[test]
fn patches_that_cannot_be_used_are_errors() {
    // Not the package asked for.
    let mut world = patched(
        "patch-errors",
        "[patch.crates-io]\nfoo = { path = \"foo\" }\n",
    );
    world.temp.package("foo", &manifest("other", "1.0.0", ""));
    assert!(
        world
            .err()
            .contains("does not contain packages matching `foo`"),
        "{}",
        world.err()
    );
    // Not the version asked for.
    world.temp.package("foo", &manifest("foo", "1.0.0", ""));
    write_root(
        &world,
        "[patch.crates-io]\nfoo = { path = \"foo\", version = \"2\" }\n",
    );
    let error = world.err();
    assert!(
        error.starts_with("patch `foo` version mismatch\n"),
        "{error}"
    );
    assert!(error.contains("contains version `1.0.0`, but patch definition requires `^2`"));
    // The source it patches.
    write_root(&world, "[patch.crates-io]\nfoo = \"=1.0.0\"\n");
    assert!(world.err().starts_with(
        "patch for `foo` points to the same source, but patches must point to different sources"
    ));
    write_root(&world, "[patch.crates-io]\nfoo = \"1\"\n");
    let error = world.err();
    assert!(
        error.starts_with(
            "patch for `foo` in `registry `crates-io`` resolved to more than one candidate\n\
             note: found versions: 1.0.0, 1.0.9\n"
        ),
        "{error}"
    );
    assert!(error.ends_with("help: select only one package using `version = \"=1.0.9\"`"));
    // Twice the same version.
    world.temp.package("foo2", &manifest("foo", "1.0.0", ""));
    write_root(
        &world,
        "[patch.crates-io]\nfoo = { path = \"foo\" }\nfoo2 = { path = \"foo2\", package = \"foo\" }\n",
    );
    assert!(
        world
            .err()
            .starts_with("several `[patch]` entries resolving to same version `foo v1.0.0`")
    );
    // Not a source.
    write_root(&world, "[patch.nope]\nfoo = { path = \"foo\" }\n");
    assert_eq!(
        world.err(),
        "[patch] entry `nope` should be a URL or registry name"
    );
}

#[test]
fn two_versions_are_patched_with_package() {
    let mut world = World::new("patch-two");
    world.publish(krate("foo", "1.0.0"));
    world.publish(krate("foo", "2.0.0"));
    world.temp.package(
        ".",
        &manifest(
            "root",
            "0.1.0",
            "[dependencies]\nfoo = \"1\"\nfoo2 = { package = \"foo\", version = \"2\" }\n\
             [patch.crates-io]\nfoo = { path = \"one\" }\nfoo2 = { path = \"two\", package = \"foo\" }\n\
             [patch.'https://example.com/elsewhere']\nfoo = { path = \"one\" }\n",
        ),
    );
    world.temp.package("one", &manifest("foo", "1.0.3", ""));
    world.temp.package("two", &manifest("foo", "2.0.3", ""));
    let resolved = world.ok();
    assert_eq!(
        versions(&resolved),
        ["foo 1.0.3", "foo 2.0.3", "root 0.1.0"]
    );
    assert_eq!(registry_versions(&resolved), [] as [&str; 0]);
    // The same package for a source nothing comes from is used all the
    // same: it is in the graph.
    assert!(resolved.warnings().is_empty(), "{:?}", resolved.warnings());
}
