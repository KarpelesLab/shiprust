//! Resolving with an existing lock file.

use super::*;

/// `root` depends on `a` (which depends on `c`) and on `b`.
fn abc(tag: &str) -> World {
    let mut world = World::with_root(tag, "a = \"1\"\nb = \"1\"");
    world
        .publish(krate("a", "1.0.0").dep(dep("c", "1")))
        .publish(krate("b", "1.0.0"))
        .publish(krate("c", "1.0.0"));
    world
}

#[test]
fn locked_versions_are_kept() {
    let mut world = abc("keep");
    let first = world.ok();
    assert_eq!(first.lock_status(), LockStatus::Created);
    assert_eq!(world.queried(), ["a", "b", "c"]);

    // Newer versions appear: nothing moves, and nobody is asked.
    world
        .publish(krate("a", "1.1.0").dep(dep("c", "1")).dep(dep("d", "1")))
        .publish(krate("b", "1.0.1"))
        .publish(krate("c", "1.5.0"))
        .publish(krate("d", "1.0.0"));
    let second = world.ok();
    assert_eq!(second.lock_status(), LockStatus::Unchanged);
    assert_eq!(
        registry_versions(&second),
        ["a 1.0.0", "b 1.0.0", "c 1.0.0"]
    );
    assert_eq!(second.lock_text(), first.lock_text());
    assert_eq!(world.queried(), Vec::<String>::new());
    assert_eq!(second.lock_changes(), (&[][..], &[][..]));
    assert!(!second.write_lock().unwrap());

    // Without the lock file, the newest ones.
    world.lock = None;
    assert_eq!(
        registry_versions(&world.ok()),
        ["a 1.1.0", "b 1.0.1", "c 1.5.0", "d 1.0.0"]
    );
}

#[test]
fn a_complete_lock_needs_the_index_only_without_a_cache() {
    let mut world = abc("nocache");
    world.ok();
    world.queried();
    // Another machine: the lock file, but nothing remembered.
    world.shared.cache.borrow_mut().clear();
    world
        .publish(krate("a", "1.1.0"))
        .publish(krate("c", "1.5.0"));
    let resolved = world.ok();
    assert_eq!(resolved.lock_status(), LockStatus::Unchanged);
    assert_eq!(
        registry_versions(&resolved),
        ["a 1.0.0", "b 1.0.0", "c 1.0.0"]
    );
    assert_eq!(world.queried(), ["a", "b", "c"]);
    // And that is remembered.
    world.ok();
    assert_eq!(world.queried(), Vec::<String>::new());
}

#[test]
fn new_dependencies_are_added_and_the_rest_stays() {
    let mut world = abc("add");
    world.ok();
    world
        .publish(krate("a", "1.1.0"))
        .publish(krate("c", "1.5.0"))
        .publish(krate("n", "1.0.0").dep(dep("c", "1")).dep(dep("m", "0.2")))
        .publish(krate("m", "0.2.0"))
        .publish(krate("m", "0.2.1"));
    world.root("a = \"1\"\nb = \"1\"\nn = \"1\"");
    let resolved = world.ok();
    assert_eq!(resolved.lock_status(), LockStatus::Updated);
    // `n` uses the `c` that is there.
    assert_eq!(
        registry_versions(&resolved),
        ["a 1.0.0", "b 1.0.0", "c 1.0.0", "m 0.2.1", "n 1.0.0"]
    );
    let (added, removed) = resolved.lock_changes();
    let added: Vec<String> = added.iter().map(|id| id.name.clone()).collect();
    assert_eq!(added, ["m", "n"]);
    assert!(removed.is_empty());

    // A dependency on something the lock file already has takes that
    // version, and asks nobody.
    world.queried();
    world.root("a = \"1\"\nb = \"1\"\nn = \"1\"\nc = \"1\"\nm = \"0.2\"");
    world.publish(krate("m", "0.2.2"));
    let resolved = world.ok();
    assert_eq!(
        registry_versions(&resolved),
        ["a 1.0.0", "b 1.0.0", "c 1.0.0", "m 0.2.1", "n 1.0.0"]
    );
    assert_eq!(deps_of(&resolved, "root").len(), 5);
    assert_eq!(world.queried(), Vec::<String>::new());
}

#[test]
fn a_new_requirement_can_move_a_locked_version() {
    let mut world = abc("move");
    world.ok();
    // `n` needs a newer `c` than the locked one, which `a` accepts too.
    world
        .publish(krate("a", "1.1.0").dep(dep("c", "1")))
        .publish(krate("c", "1.1.0"))
        .publish(krate("c", "1.2.0"))
        .publish(krate("n", "1.0.0").dep(dep("c", "1.1")));
    world.root("a = \"1\"\nb = \"1\"\nn = \"1\"");
    let resolved = world.ok();
    // `a` stays where it was; `c` moves, to the newest.
    assert_eq!(
        registry_versions(&resolved),
        ["a 1.0.0", "b 1.0.0", "c 1.2.0", "n 1.0.0"]
    );
    let (added, removed) = resolved.lock_changes();
    assert_eq!(added.len(), 2);
    assert_eq!(removed.len(), 1);
    assert_eq!(
        removed[0].to_string(),
        format!("c 1.0.0 ({})", SourceId::crates_io())
    );
}

#[test]
fn a_changed_requirement_moves_what_it_must() {
    let mut world = abc("changed");
    world.ok();
    world
        .publish(krate("a", "1.1.0").dep(dep("c", "1")))
        .publish(krate("a", "1.2.0").dep(dep("c", "1")))
        .publish(krate("b", "1.1.0"))
        .publish(krate("c", "1.1.0"));
    world.root("a = \"1.1\"\nb = \"1\"");
    let resolved = world.ok();
    assert_eq!(
        registry_versions(&resolved),
        ["a 1.2.0", "b 1.0.0", "c 1.0.0"]
    );
    assert_eq!(resolved.lock_status(), LockStatus::Updated);
}

#[test]
fn what_is_not_reachable_anymore_is_dropped() {
    let mut world = abc("drop");
    world.ok();
    world.queried();
    world.root("b = \"1\"");
    let resolved = world.ok();
    assert_eq!(registry_versions(&resolved), ["b 1.0.0"]);
    assert_eq!(resolved.lock_status(), LockStatus::Updated);
    let (added, removed) = resolved.lock_changes();
    assert!(added.is_empty());
    let removed: Vec<&str> = removed.iter().map(|id| id.name.as_str()).collect();
    assert_eq!(removed, ["a", "c"]);
    assert_eq!(world.queried(), Vec::<String>::new());

    // A feature that is no longer asked for drops what only it needed.
    let mut world = World::with_root(
        "drop-feature",
        "a = { version = \"1\", features = [\"x\"] }",
    );
    world
        .publish(krate("a", "1.0.0").dep(dep("x", "1").optional()))
        .publish(krate("x", "1.0.0"));
    assert_eq!(registry_versions(&world.ok()), ["a 1.0.0", "x 1.0.0"]);
    world.root("a = \"1\"");
    let resolved = world.ok();
    assert_eq!(registry_versions(&resolved), ["a 1.0.0"]);
    assert_eq!(resolved.lock_status(), LockStatus::Updated);
    // And one that is newly asked for adds it.
    world.root("a = { version = \"1\", features = [\"x\"] }");
    assert_eq!(registry_versions(&world.ok()), ["a 1.0.0", "x 1.0.0"]);
}

#[test]
fn locked_refuses_to_change_the_lock_file() {
    let mut world = abc("locked");
    world.options.locked = true;
    let path = world.temp.dir("Cargo.lock");
    match world.resolve() {
        Err(ResolveError::Locked { path: at, missing }) => {
            assert_eq!(at, path);
            assert!(missing);
        }
        other => panic!("{:?}", other.map(|r| versions(&r))),
    }
    assert!(world.err().starts_with(&format!(
        "cannot create the lock file {} because --locked was passed to prevent this",
        path.display()
    )));

    world.options.locked = false;
    world.ok();
    world.options.locked = true;
    assert_eq!(world.ok().lock_status(), LockStatus::Unchanged);

    // The same graph written another way is no change.
    let text = world.lock.clone().unwrap();
    world.lock = Some(format!(
        "# hand made\n\n{}",
        text.replace("\n\n[[package]]", "\n[[package]]")
    ));
    assert_eq!(world.ok().lock_status(), LockStatus::Unchanged);
    world.lock = Some(text);

    world.root("a = \"1\"");
    match world.resolve() {
        Err(ResolveError::Locked { missing, .. }) => assert!(!missing),
        other => panic!("{:?}", other.map(|r| versions(&r))),
    }
    assert!(world.err().starts_with(&format!(
        "cannot update the lock file {} because --locked was passed to prevent this",
        path.display()
    )));
}

#[test]
fn a_yanked_version_stays_when_locked() {
    let mut world = World::with_root("yanked-locked", "a = \"1\"");
    world
        .publish(krate("a", "1.0.0"))
        .publish(krate("a", "1.1.0"));
    assert_eq!(registry_versions(&world.ok()), ["a 1.1.0"]);
    // Yanked since, and nothing remembered: the index still has it.
    world.crates[1].yanked = true;
    world.shared.cache.borrow_mut().clear();
    let resolved = world.ok();
    assert_eq!(registry_versions(&resolved), ["a 1.1.0"]);
    assert_eq!(resolved.lock_status(), LockStatus::Unchanged);
    world.lock = None;
    assert_eq!(registry_versions(&world.ok()), ["a 1.0.0"]);
}

#[test]
fn a_locked_version_that_is_gone_is_an_error() {
    let mut world = abc("gone");
    world.ok();
    world.shared.cache.borrow_mut().clear();
    // `c 1.0.0` is no longer in the index.
    world.crates.retain(|c| c.name != "c");
    world.publish(krate("c", "1.0.1"));
    let error = world.err();
    assert!(
        error.starts_with(
            "failed to select a version for the requirement `c = \"^1\"` (locked to 1.0.0)\n\
             candidate versions found which didn't match: 1.0.1\n"
        ),
        "{error}"
    );
}

#[test]
fn a_checksum_must_not_change() {
    let mut world = abc("checksum");
    world.ok();
    world.shared.cache.borrow_mut().clear();
    world.crates[1].checksum = "0123456789abcdef".repeat(4);
    let error = world.err();
    assert!(
        error.starts_with("checksum for `b v1.0.0` changed between lock files"),
        "{error}"
    );
}

#[test]
fn the_lock_file_keeps_its_encoding_and_its_extras() {
    let mut world = abc("encoding");
    let first = world.ok();
    assert_eq!(first.lock().version, LockVersion::V4);
    let v3 = first
        .lock_text()
        .replace("version = 4\n", "version = 3\n")
        .replace(
            "# It is not intended for manual editing.\n",
            "# It is not intended for manual editing.\n# Kept.\n",
        )
        + "\n[metadata]\nkey = \"value\"\n";
    world.lock = Some(v3.clone());
    let second = world.ok();
    assert_eq!(second.lock().version, LockVersion::V3);
    assert_eq!(second.lock_status(), LockStatus::Unchanged);
    assert_eq!(second.lock_text(), v3);

    // A new lock file is written for the oldest cargo that may read it.
    let mut world = World::new("encoding-msrv");
    world.temp.package(
        ".",
        "[package]\nname = \"root\"\nversion = \"0.1.0\"\nedition = \"2021\"\nrust-version = \"1.60\"\n",
    );
    let resolved = world.ok();
    assert_eq!(resolved.lock().version, LockVersion::V3);
    assert!(resolved.lock_text().contains("version = 3\n"));
}

#[test]
fn an_unreadable_lock_file_is_an_error() {
    let mut world = abc("badlock");
    world.lock = Some("[[package]]\nname = 3\n".to_string());
    let error = world.err();
    assert!(
        error.starts_with(&format!(
            "failed to parse lock file at: {}",
            world.temp.dir("Cargo.lock").display()
        )),
        "{error}"
    );
}

#[test]
fn the_lock_file_is_what_cargo_writes() {
    let mut world = World::with_root("locktext", "a = \"1\"\nb = \"1\"");
    world
        .publish(krate("a", "1.0.0").dep(dep("c", "1")))
        .publish(krate("b", "1.0.0").dep(dep("c", "2")).dep(dep("a", "1")))
        .publish(krate("c", "1.0.0"))
        .publish(krate("c", "2.0.0"));
    let resolved = world.ok();
    let source = "source = \"registry+https://github.com/rust-lang/crates.io-index\"";
    let entry = |name: &str, version: &str, deps: &[&str]| {
        let mut out = format!(
            "[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n{source}\nchecksum = \"{}\"\n",
            krate(name, version).checksum
        );
        if !deps.is_empty() {
            out.push_str("dependencies = [\n");
            for dep in deps {
                out.push_str(&format!(" \"{dep}\",\n"));
            }
            out.push_str("]\n");
        }
        out
    };
    let expected = [
        "# This file is automatically @generated by Cargo.\n\
         # It is not intended for manual editing.\nversion = 4\n"
            .to_string(),
        entry("a", "1.0.0", &["c 1.0.0"]),
        entry("b", "1.0.0", &["a", "c 2.0.0"]),
        entry("c", "1.0.0", &[]),
        entry("c", "2.0.0", &[]),
        "[[package]]\nname = \"root\"\nversion = \"0.1.0\"\ndependencies = [\n \"a\",\n \"b\",\n]\n"
            .to_string(),
    ]
    .join("\n");
    assert_eq!(resolved.lock_text(), expected);

    // Written to disk when asked, once.
    assert!(resolved.write_lock().unwrap());
    assert_eq!(fs::read_to_string(resolved.lock_path()).unwrap(), expected);
    assert_eq!(resolved.lock_path(), world.temp.dir("Cargo.lock"));
}

/// The package `name` as the lock file of `resolved` has it.
fn locked_id(resolved: &Resolve, name: &str) -> PackageId {
    let package = resolved.packages().iter().find(|p| p.id.name == name);
    package.unwrap_or_else(|| panic!("no {name}")).id.clone()
}

#[test]
fn update_unlocks_what_it_is_told_to() {
    let mut world = abc("unlock");
    let first = world.ok();
    world
        .publish(krate("a", "1.1.0").dep(dep("c", "1")))
        .publish(krate("a", "1.2.0").dep(dep("c", "1.4")))
        .publish(krate("b", "1.0.1"))
        .publish(krate("c", "1.5.0"));
    let lock = world.lock.clone();
    let packages = |ids: Vec<PackageId>, recursive, precise: Option<&str>| Unlock::Packages {
        ids,
        recursive,
        precise: precise.map(str::to_string),
    };

    // One package, to a precise version: its dependency stays.
    world.options.unlock = packages(vec![locked_id(&first, "a")], false, Some("1.1.0"));
    let resolved = world.ok();
    assert_eq!(
        registry_versions(&resolved),
        ["a 1.1.0", "b 1.0.0", "c 1.0.0"]
    );
    assert_eq!(resolved.lock_status(), LockStatus::Updated);

    // One package, as far as it goes: its dependency follows only because
    // the new version needs a newer one.
    world.lock = lock.clone();
    world.options.unlock = packages(vec![locked_id(&first, "a")], false, None);
    assert_eq!(
        registry_versions(&world.ok()),
        ["a 1.2.0", "b 1.0.0", "c 1.5.0"]
    );

    // A leaf alone.
    world.lock = lock.clone();
    world.options.unlock = packages(vec![locked_id(&first, "c")], false, None);
    assert_eq!(
        registry_versions(&world.ok()),
        ["a 1.0.0", "b 1.0.0", "c 1.5.0"]
    );

    // `--recursive`: the package and what it depends on.
    world.lock = lock.clone();
    world.crates.retain(|c| !c.line().contains("\"1.2.0\""));
    world.options.unlock = packages(vec![locked_id(&first, "a")], true, None);
    assert_eq!(
        registry_versions(&world.ok()),
        ["a 1.1.0", "b 1.0.0", "c 1.5.0"]
    );

    // Everything, and what is newer still.
    world.lock = lock.clone();
    world.publish(krate("b", "2.0.0"));
    world.options.unlock = Unlock::Everything;
    world.options.find_latest = true;
    let resolved = world.ok();
    assert_eq!(
        registry_versions(&resolved),
        ["a 1.1.0", "b 1.0.1", "c 1.5.0"]
    );
    let b = locked_id(&resolved, "b");
    assert_eq!(
        resolved.latest(&b).map(|v| v.to_string()).as_deref(),
        Some("2.0.0")
    );
    assert_eq!(resolved.latest(&locked_id(&resolved, "a")), None);

    // Nothing: the lock file holds, and still knows what is behind.
    world.lock = lock;
    world.options.unlock = Unlock::Nothing;
    let resolved = world.ok();
    assert_eq!(resolved.lock_status(), LockStatus::Unchanged);
    let a = locked_id(&resolved, "a");
    assert_eq!(
        resolved.latest(&a).map(|v| v.to_string()).as_deref(),
        Some("1.1.0")
    );
}
