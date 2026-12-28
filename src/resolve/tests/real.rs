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
        ..ResolveOptions::default()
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

fn rustc(args: &[&str]) -> String {
    let output = std::process::Command::new("rustc")
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "rustc {args:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// Resolves the features of a build of the workspace in `$SHIP_RESOLVE_WS`
/// and prints one line per unit, in the format of the script that reads
/// `cargo check -v`:
///
/// - `$SHIP_PACKAGES`: the selected members, by name (default: the default
///   members);
/// - `$SHIP_FEATURES`, `$SHIP_ALL_FEATURES`, `$SHIP_NO_DEFAULT`, `$SHIP_DEV`;
/// - `$SHIP_TARGET`: the `--target` (default: none, the host);
/// - `$SHIP_UNITS`: the file to write to.
#[test]
#[ignore = "talks to crates.io"]
fn real_features() {
    let dir = PathBuf::from(env("SHIP_RESOLVE_WS").expect("SHIP_RESOLVE_WS"));
    let start = match env("SHIP_CWD") {
        Some(sub) => dir.join(sub),
        None => dir.clone(),
    };
    let ws = Workspace::load(&start, None).unwrap();
    let cfg = crate::config::Config::load(&dir);
    let registry = Registry::new(&cfg).unwrap();
    let previous = fs::read_to_string(dir.join("Cargo.lock")).ok();
    let mut sources = Sources::with_registry(&registry);
    let options = ResolveOptions::default();
    let resolved = resolve(
        &ws,
        previous.as_deref(),
        &mut sources,
        &options,
        &mut |_| {},
    )
    .unwrap_or_else(|e| panic!("{e}"));

    let host_triple = rustc(&["-vV"])
        .lines()
        .find_map(|l| l.strip_prefix("host: ").map(str::to_string))
        .unwrap();
    let host_cfg = CfgSet::from_rustc(&rustc(&["--print", "cfg"])).unwrap();
    let target_triple = env("SHIP_TARGET").unwrap_or_else(|| host_triple.clone());
    let target_cfg =
        CfgSet::from_rustc(&rustc(&["--print", "cfg", "--target", &target_triple])).unwrap();
    let cross = env("SHIP_TARGET").is_some();
    let host = TargetCfg {
        triple: &host_triple,
        cfg: &host_cfg,
    };
    let target = TargetCfg {
        triple: &target_triple,
        cfg: &target_cfg,
    };

    let members: Vec<PackageId> = match env("SHIP_PACKAGES") {
        Some(names) => names
            .split(',')
            .map(|name| resolved.member(name).expect("a member").id.clone())
            .collect(),
        None => resolved.default_members(),
    };
    let dev = env("SHIP_DEV").is_some();
    let cli = CliFeatures::parse(
        &env("SHIP_FEATURES").into_iter().collect::<Vec<_>>(),
        env("SHIP_ALL_FEATURES").is_some(),
        env("SHIP_NO_DEFAULT").is_some(),
    )
    .unwrap();
    let start = Instant::now();
    let needed = resolved.reachable(&members, dev, &[target, host]);
    let packages = load_packages(&resolved, &needed, &mut sources, &mut |_| {})
        .unwrap_or_else(|e| panic!("{e}"));
    eprintln!(
        "loaded {} packages in {:?}",
        packages.len(),
        start.elapsed()
    );
    let request = FeatureRequest {
        members: &members,
        cli: &cli,
        dev,
        target,
        host,
    };
    let start = Instant::now();
    let build = match resolve_features(&resolved, &packages, &request) {
        Ok(build) => build,
        Err(error) => {
            fs::write(env("SHIP_UNITS").unwrap(), format!("error: {error}\n")).unwrap();
            return;
        }
    };
    eprintln!("features of {} units in {:?}", build.len(), start.elapsed());

    if let Some(tree) = env("SHIP_TREE") {
        // As `cargo tree --prefix none -f '{p}|{f}'` shows packages.
        let lines: BTreeSet<String> = build
            .packages()
            .map(|unit| {
                format!(
                    "{} v{}|{}\n",
                    unit.id.name,
                    unit.id.version,
                    unit.features.join(",")
                )
            })
            .collect();
        fs::write(tree, lines.into_iter().collect::<String>()).unwrap();
    }

    // What a build of the libraries (and, with `dev`, of their tests)
    // compiles: a procedural macro only for the host.
    let mut lines = BTreeSet::new();
    let ctx = |context: Context| match (cross, context) {
        (false, _) | (true, Context::Host) => "host",
        (true, Context::Target) => "target",
    };
    let mut todo: Vec<(PackageId, Context)> = build
        .roots
        .iter()
        .filter(|(id, context)| {
            !(packages.get(id).unwrap().is_proc_macro() && *context == Context::Target)
        })
        .cloned()
        .collect();
    let mut seen = BTreeSet::new();
    while let Some((id, context)) = todo.pop() {
        if !seen.insert((id.clone(), context)) {
            continue;
        }
        let unit = build.get(&id, context).expect("an active package");
        let manifest = packages.get(&unit.id).expect("a loaded package");
        let root = build.roots.contains(&(id.clone(), context));
        let externs = |kinds: &[DepKind]| {
            let mut names: Vec<&str> = unit
                .deps
                .iter()
                .filter(|d| kinds.contains(&d.kind))
                .map(|d| d.extern_name.as_str())
                .collect();
            names.sort_unstable();
            names.dedup();
            names.join(",")
        };
        let features = unit.features.join(",");
        let name = &unit.id.name;
        lines.insert(format!(
            "lib {name} {} [{features}] [{}]",
            ctx(unit.context),
            externs(&[DepKind::Normal])
        ));
        if manifest.build_script().is_some() {
            lines.insert(format!(
                "build {name} host [{features}] [{}]",
                externs(&[DepKind::Build])
            ));
        }
        if dev && root {
            lines.insert(format!(
                "test {name} {} [{features}] [{}]",
                ctx(unit.context),
                externs(&[DepKind::Normal, DepKind::Dev])
            ));
        }
        for dep in &unit.deps {
            if dep.kind != DepKind::Dev || (dev && root) {
                todo.push((dep.id.clone(), dep.context));
            }
        }
    }
    let text: String = lines.into_iter().map(|l| l + "\n").collect();
    fs::write(env("SHIP_UNITS").unwrap(), text).unwrap();
}
