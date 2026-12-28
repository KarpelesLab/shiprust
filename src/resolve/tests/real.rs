//! Checks against crates.io, run by hand:
//!
//! ```text
//! SHIP_RESOLVE_WS=<dir> CARGO_HOME=<scratch> cargo test --bin ship resolve::tests::real -- --ignored --nocapture
//! ```

use super::*;

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Resolves the workspace in `$SHIP_RESOLVE_WS` and writes the lock file to
/// `$SHIP_RESOLVE_OUT` (default: `Cargo.lock.ship` in the workspace), for a
/// diff with what cargo writes. `$SHIP_RESOLVE_KEEP=1` starts from the
/// existing `Cargo.lock`.
#[test]
#[ignore = "talks to crates.io"]
fn real_lock() {
    let dir = PathBuf::from(env("SHIP_RESOLVE_WS").expect("SHIP_RESOLVE_WS"));
    let ws = Workspace::load(&dir, None).unwrap();
    let cfg = crate::config::Config::load(&dir);
    let registry = Registry::new(&cfg).unwrap();
    let options = ResolveOptions {
        locked: env("SHIP_RESOLVE_LOCKED").is_some(),
        rust_version_policy: None,
        toolchain: env("SHIP_RESOLVE_RUSTC").and_then(|v| RustVersion::parse(&v)),
    };
    let previous = match env("SHIP_RESOLVE_KEEP") {
        Some(_) => fs::read_to_string(dir.join("Cargo.lock")).ok(),
        None => None,
    };
    let start = Instant::now();
    let mut sources = Sources::with_registry(&registry);
    let resolved = match resolve(
        &ws,
        previous.as_deref(),
        &mut sources,
        &options,
        &mut |_| {},
    ) {
        Ok(resolved) => resolved,
        Err(error) => panic!("{error}"),
    };
    let stats = registry.stats();
    eprintln!(
        "resolved {} packages in {:?}: {} index requests ({} not modified), {} bytes; lock {:?}",
        resolved.packages().len(),
        start.elapsed(),
        stats.index_requests,
        stats.index_not_modified,
        stats.index_bytes,
        resolved.lock_status(),
    );
    let out = env("SHIP_RESOLVE_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|| dir.join("Cargo.lock.ship"));
    fs::write(out, resolved.lock_text()).unwrap();
}
