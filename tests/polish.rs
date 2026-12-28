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
            sandbox.path("two").display()
        )
    );
    let said = ok(&mut sandbox.ship("app", &["tree"]));
    assert_eq!(said.stderr, "");
}
