//! The feature resolver. The expectations of the `cargo_*` tests are what
//! `cargo check -v` compiles for the same workspace (cargo 1.101), read
//! off its rustc command lines: `kind package context [features]
//! [externs]`.

use super::*;
use crate::manifest::FeatureValue;

const LINUX: &str = "x86_64-unknown-linux-gnu";
const WINDOWS: &str = "x86_64-pc-windows-gnu";

fn cfg(triple: &str) -> CfgSet {
    let text = if triple.contains("windows") {
        "windows\ntarget_os=\"windows\"\ntarget_family=\"windows\"\ntarget_arch=\"x86_64\"\n"
    } else {
        "unix\ntarget_os=\"linux\"\ntarget_family=\"unix\"\ntarget_arch=\"x86_64\"\n"
    };
    CfgSet::from_rustc(text).unwrap()
}

/// The workspace the feature resolver was compared with cargo on: members
/// `a` (with a build script), `b` and the procedural macro `pm`, and path
/// dependencies outside the workspace.
fn feat_workspace(tag: &str, resolver: &str) -> World {
    let mut world = World::new(tag);
    let t = &world.temp;
    t.file(
        "ws/Cargo.toml",
        &format!("[workspace]\nmembers = [\"a\", \"b\", \"pm\"]\nresolver = \"{resolver}\"\n"),
    );
    t.package(
        "ws/a",
        &manifest(
            "a",
            "0.1.0",
            r#"
[features]
default = ["x"]
x = ["opt?/fancy"]
y = ["dep:opt"]
z = ["opt/fancy2"]
w = ["shared/alloc"]
u = ["unixopt"]

[dependencies]
shared = { path = "../../deps/shared", features = ["tgt_only"] }
sh2 = { package = "shared2", path = "../../deps/shared2" }
opt = { path = "../../deps/opt", optional = true }
pm = { path = "../pm" }

[build-dependencies]
bd = { path = "../../deps/bd" }
shared = { path = "../../deps/shared", features = ["host_only"] }

[dev-dependencies]
shared = { path = "../../deps/shared", features = ["dev_only"] }
devonly = { path = "../../deps/devonly" }

[target.'cfg(windows)'.dependencies]
shared = { path = "../../deps/shared", features = ["win"] }
winonly = { path = "../../deps/winonly" }

[target.'cfg(unix)'.dependencies]
unixopt = { path = "../../deps/unixopt", optional = true }
deep = { path = "../../deps/deep", features = ["unixy"] }
"#,
        ),
    );
    t.file("ws/a/build.rs", "fn main() {}\n");
    t.package(
        "ws/b",
        &manifest(
            "b",
            "0.1.0",
            r#"
[features]
default = []
bf = ["shared/bfeat"]

[dependencies]
shared = { path = "../../deps/shared", default-features = false }
a = { path = "../a", default-features = false }

[dev-dependencies]
deep = { path = "../../deps/deep", features = ["bdev"] }
"#,
        ),
    );
    t.package(
        "ws/pm",
        &manifest(
            "pm",
            "0.1.0",
            "[lib]\nproc-macro = true\n\n[dependencies]\n\
             shared = { path = \"../../deps/shared\", features = [\"pm_feat\"] }\n",
        ),
    );
    t.package(
        "deps/shared",
        &manifest(
            "shared",
            "0.1.0",
            r#"
[features]
default = ["std"]
std = ["alloc"]
alloc = []
tgt_only = []
host_only = ["deep/hosty"]
dev_only = []
win = []
pm_feat = []
bfeat = []
from_bd = []

[dependencies]
deep = { path = "../deep" }
"#,
        ),
    );
    t.package(
        "deps/shared2",
        &manifest("shared2", "0.1.0", "[lib]\nname = \"otherlib\"\n"),
    );
    t.package(
        "deps/bd",
        &manifest(
            "bd",
            "0.1.0",
            "[dependencies]\nshared = { path = \"../shared\", default-features = false, \
             features = [\"from_bd\"] }\n",
        ),
    );
    t.package(
        "deps/opt",
        &manifest(
            "opt",
            "0.1.0",
            "[features]\nfancy = []\nfancy2 = [\"deep/via_opt\"]\n\n\
             [dependencies]\ndeep = { path = \"../deep\" }\n",
        ),
    );
    for name in ["devonly", "winonly", "unixopt"] {
        t.package(
            &format!("deps/{name}"),
            &manifest(
                name,
                "0.1.0",
                &format!(
                    "[dependencies]\ndeep = {{ path = \"../deep\", features = [\"via_{name}\"] }}\n"
                ),
            ),
        );
    }
    t.package(
        "deps/deep",
        &manifest(
            "deep",
            "0.1.0",
            "[features]\nhosty = []\nunixy = []\nbdev = []\nvia_opt = []\nvia_devonly = []\n\
             via_winonly = []\nvia_unixopt = []\n",
        ),
    );
    world.start = "ws".to_string();
    world
}

/// A build request, as command-line arguments would make it.
#[derive(Default, Clone)]
struct Ask<'a> {
    packages: &'a [&'a str],
    features: &'a str,
    all_features: bool,
    no_default: bool,
    dev: bool,
    /// `--target`; none builds for the host.
    target: Option<&'a str>,
}

/// Whether packages are procedural macros and have a build script: from
/// the manifests of the local ones, by name for the others.
struct Info<'a> {
    resolved: &'a Resolve,
    proc_macros: &'a [&'a str],
}

impl PackageInfo for Info<'_> {
    fn is_proc_macro(&self, id: &PackageId) -> bool {
        match self.resolved.get(id).and_then(|p| p.manifest.as_ref()) {
            Some(manifest) => manifest.is_proc_macro(),
            None => self.proc_macros.contains(&id.name.as_str()),
        }
    }

    fn lib_name(&self, id: &PackageId) -> Option<String> {
        let manifest = self.resolved.get(id)?.manifest.as_ref()?;
        manifest.lib().map(|lib| lib.crate_name())
    }
}

fn activate(resolved: &Resolve, ask: &Ask<'_>, proc_macros: &[&str]) -> Result<Activation, String> {
    let members: Vec<PackageId> = if ask.packages.is_empty() {
        resolved.default_members()
    } else {
        ask.packages
            .iter()
            .map(|name| resolved.member(name).expect("a member").id.clone())
            .collect()
    };
    let cli = CliFeatures::parse(
        &[ask.features.to_string()],
        ask.all_features,
        ask.no_default,
    )
    .map_err(|e| e.to_string())?;
    let host_cfg = cfg(LINUX);
    let target_triple = ask.target.unwrap_or(LINUX);
    let target_cfg = cfg(target_triple);
    let request = FeatureRequest {
        members: &members,
        cli: &cli,
        dev: ask.dev,
        target: TargetCfg {
            triple: target_triple,
            cfg: &target_cfg,
        },
        host: TargetCfg {
            triple: LINUX,
            cfg: &host_cfg,
        },
    };
    let info = Info {
        resolved,
        proc_macros,
    };
    resolve_features(resolved, &info, &request).map_err(|e| e.to_string())
}

/// What a build of the libraries (and, with `dev`, of their unit tests)
/// compiles, one line per rustc invocation as cargo makes them.
fn units(resolved: &Resolve, ask: &Ask<'_>) -> Vec<String> {
    let build = activate(resolved, ask, &[]).unwrap_or_else(|e| panic!("{e}"));
    let info = Info {
        resolved,
        proc_macros: &[],
    };
    let cross = ask.target.is_some();
    let ctx = |context: Context| match (cross, context) {
        (false, _) | (true, Context::Host) => "host",
        (true, Context::Target) => "target",
    };
    let mut lines = BTreeSet::new();
    // A procedural macro is built for the host only.
    let mut todo: Vec<(PackageId, Context)> = build
        .roots
        .iter()
        .filter(|(id, context)| !(info.is_proc_macro(id) && *context == Context::Target))
        .cloned()
        .collect();
    let mut seen = BTreeSet::new();
    while let Some((id, context)) = todo.pop() {
        if !seen.insert((id.clone(), context)) {
            continue;
        }
        let unit = build.get(&id, context).expect("an active package");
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
            ctx(context),
            externs(&[DepKind::Normal])
        ));
        let manifest = resolved.get(&id).unwrap().manifest.clone().unwrap();
        if manifest.build_script().is_some() {
            lines.insert(format!(
                "build {name} host [{features}] [{}]",
                externs(&[DepKind::Build])
            ));
        }
        if ask.dev && root {
            lines.insert(format!(
                "test {name} {} [{features}] [{}]",
                ctx(context),
                externs(&[DepKind::Normal, DepKind::Dev])
            ));
        }
        for dep in &unit.deps {
            if dep.kind != DepKind::Dev || (ask.dev && root) {
                todo.push((dep.id.clone(), dep.context));
            }
        }
    }
    lines.into_iter().collect()
}

fn check(resolved: &Resolve, ask: Ask<'_>, expected: &str) {
    let expected: Vec<&str> = expected
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    assert_eq!(units(resolved, &ask), expected);
}

#[test]
fn cargo_resolver_2_host_and_target_are_apart() {
    let resolved = feat_workspace("feat2-split", "2").ok();
    // `shared` and `deep` are built twice: for the build script and the
    // procedural macro with one set of features, for `a` with another.
    // The dev-dependency's `dev_only` and the Windows-only `win` are not
    // there; the weak `opt?/fancy` of `x` enables nothing.
    check(
        &resolved,
        Ask {
            packages: &["a"],
            target: Some(LINUX),
            ..Ask::default()
        },
        "build a host [default,x] [bd,shared]
         lib a target [default,x] [deep,pm,sh2,shared]
         lib bd host [] [shared]
         lib deep host [hosty] []
         lib deep target [unixy] []
         lib pm host [] [shared]
         lib shared host [alloc,default,from_bd,host_only,pm_feat,std] [deep]
         lib shared target [alloc,default,std,tgt_only] [deep]
         lib shared2 target [] []",
    );
    // Without `--target` the two contexts are the same platform, and
    // still two sets of features.
    check(
        &resolved,
        Ask {
            packages: &["a"],
            ..Ask::default()
        },
        "build a host [default,x] [bd,shared]
         lib a host [default,x] [deep,pm,sh2,shared]
         lib bd host [] [shared]
         lib deep host [hosty] []
         lib deep host [unixy] []
         lib pm host [] [shared]
         lib shared host [alloc,default,from_bd,host_only,pm_feat,std] [deep]
         lib shared host [alloc,default,std,tgt_only] [deep]
         lib shared2 host [] []",
    );
}

#[test]
fn cargo_resolver_2_features_from_the_command_line() {
    let resolved = feat_workspace("feat2-cli", "2").ok();
    check(
        &resolved,
        Ask {
            packages: &["a"],
            all_features: true,
            target: Some(LINUX),
            ..Ask::default()
        },
        "build a host [default,u,unixopt,w,x,y,z] [bd,shared]
         lib a target [default,u,unixopt,w,x,y,z] [deep,opt,pm,sh2,shared,unixopt]
         lib bd host [] [shared]
         lib deep host [hosty] []
         lib deep target [unixy,via_opt,via_unixopt] []
         lib opt target [fancy,fancy2] [deep]
         lib pm host [] [shared]
         lib shared host [alloc,default,from_bd,host_only,pm_feat,std] [deep]
         lib shared target [alloc,default,std,tgt_only] [deep]
         lib shared2 target [] []
         lib unixopt target [] [deep]",
    );
    // `z` is `opt/fancy2`: it enables `opt`, which has no feature of its
    // own name. Without `x`, `fancy` stays off.
    check(
        &resolved,
        Ask {
            packages: &["a"],
            features: "z,w",
            no_default: true,
            target: Some(LINUX),
            ..Ask::default()
        },
        "build a host [w,z] [bd,shared]
         lib a target [w,z] [deep,opt,pm,sh2,shared]
         lib bd host [] [shared]
         lib deep host [hosty] []
         lib deep target [unixy,via_opt] []
         lib opt target [fancy2] [deep]
         lib pm host [] [shared]
         lib shared host [alloc,default,from_bd,host_only,pm_feat,std] [deep]
         lib shared target [alloc,default,std,tgt_only] [deep]
         lib shared2 target [] []",
    );
    // The weak `opt?/fancy` of the default `x` applies once `y` enables
    // `opt`, whichever comes first.
    for features in ["y", "y x", "x,y"] {
        let build = activate(
            &resolved,
            &Ask {
                packages: &["a"],
                features,
                target: Some(LINUX),
                ..Ask::default()
            },
            &[],
        )
        .unwrap();
        let opt = resolved
            .packages()
            .iter()
            .find(|p| p.id.name == "opt")
            .unwrap();
        assert_eq!(
            build.get(&opt.id, Context::Target).unwrap().features,
            ["fancy"]
        );
        assert!(build.get(&opt.id, Context::Host).is_none());
    }
}

#[test]
fn cargo_resolver_2_dev_dependencies_when_tests_are_built() {
    let resolved = feat_workspace("feat2-dev", "2").ok();
    check(
        &resolved,
        Ask {
            packages: &["a"],
            dev: true,
            target: Some(LINUX),
            ..Ask::default()
        },
        "build a host [default,x] [bd,shared]
         lib a target [default,x] [deep,pm,sh2,shared]
         lib bd host [] [shared]
         lib deep host [hosty] []
         lib deep target [unixy,via_devonly] []
         lib devonly target [] [deep]
         lib pm host [] [shared]
         lib shared host [alloc,default,from_bd,host_only,pm_feat,std] [deep]
         lib shared target [alloc,default,dev_only,std,tgt_only] [deep]
         lib shared2 target [] []
         test a target [default,x] [deep,devonly,pm,sh2,shared]",
    );
    // The dev-dependencies of `a` do not count when `b` is tested: `a` is
    // a dependency there.
    check(
        &resolved,
        Ask {
            packages: &["b"],
            dev: true,
            target: Some(LINUX),
            ..Ask::default()
        },
        "build a host [] [bd,shared]
         lib a target [] [deep,pm,sh2,shared]
         lib b target [default] [a,shared]
         lib bd host [] [shared]
         lib deep host [hosty] []
         lib deep target [bdev,unixy] []
         lib pm host [] [shared]
         lib shared host [alloc,default,from_bd,host_only,pm_feat,std] [deep]
         lib shared target [alloc,default,std,tgt_only] [deep]
         lib shared2 target [] []
         test b target [default] [a,deep,shared]",
    );
}

#[test]
fn cargo_resolver_2_other_platforms_and_macros() {
    let resolved = feat_workspace("feat2-platform", "2").ok();
    check(
        &resolved,
        Ask {
            packages: &["a"],
            target: Some(WINDOWS),
            ..Ask::default()
        },
        "build a host [default,x] [bd,shared]
         lib a target [default,x] [pm,sh2,shared,winonly]
         lib bd host [] [shared]
         lib deep host [hosty] []
         lib deep target [via_winonly] []
         lib pm host [] [shared]
         lib shared host [alloc,default,from_bd,host_only,pm_feat,std] [deep]
         lib shared target [alloc,default,std,tgt_only,win] [deep]
         lib shared2 target [] []
         lib winonly target [] [deep]",
    );
    // A procedural macro that is a member is built for the host, with its
    // dependencies.
    check(
        &resolved,
        Ask {
            packages: &["pm"],
            target: Some(LINUX),
            ..Ask::default()
        },
        "lib deep host [] []
         lib pm host [] [shared]
         lib shared host [alloc,default,pm_feat,std] [deep]",
    );
}

#[test]
fn cargo_resolver_1_unifies_everything() {
    let resolved = feat_workspace("feat1", "1").ok();
    // One set of features for the host and the target, with what the
    // dev-dependencies and the other platforms ask for.
    check(
        &resolved,
        Ask {
            packages: &["a"],
            target: Some(LINUX),
            ..Ask::default()
        },
        "build a host [default,x] [bd,shared]
         lib a target [default,x] [deep,pm,sh2,shared]
         lib bd host [] [shared]
         lib deep host [hosty,unixy,via_devonly,via_winonly] []
         lib deep target [hosty,unixy,via_devonly,via_winonly] []
         lib pm host [] [shared]
         lib shared host [alloc,default,dev_only,from_bd,host_only,pm_feat,std,tgt_only,win] [deep]
         lib shared target [alloc,default,dev_only,from_bd,host_only,pm_feat,std,tgt_only,win] [deep]
         lib shared2 target [] []",
    );
    check(
        &resolved,
        Ask {
            packages: &["a"],
            ..Ask::default()
        },
        "build a host [default,x] [bd,shared]
         lib a host [default,x] [deep,pm,sh2,shared]
         lib bd host [] [shared]
         lib deep host [hosty,unixy,via_devonly,via_winonly] []
         lib pm host [] [shared]
         lib shared host [alloc,default,dev_only,from_bd,host_only,pm_feat,std,tgt_only,win] [deep]
         lib shared2 host [] []",
    );
    // The dev-dependencies of the selected member count even when no test
    // is built; those of `a`, a dependency here, do not.
    check(
        &resolved,
        Ask {
            packages: &["b"],
            features: "b/bf",
            target: Some(LINUX),
            ..Ask::default()
        },
        "build a host [] [bd,shared]
         lib a target [] [deep,pm,sh2,shared]
         lib b target [bf,default] [a,shared]
         lib bd host [] [shared]
         lib deep host [bdev,hosty,unixy,via_winonly] []
         lib deep target [bdev,hosty,unixy,via_winonly] []
         lib pm host [] [shared]
         lib shared host [alloc,bfeat,default,from_bd,host_only,pm_feat,std,tgt_only,win] [deep]
         lib shared target [alloc,bfeat,default,from_bd,host_only,pm_feat,std,tgt_only,win] [deep]
         lib shared2 target [] []",
    );
    check(
        &resolved,
        Ask {
            packages: &["a"],
            dev: true,
            target: Some(LINUX),
            ..Ask::default()
        },
        "build a host [default,x] [bd,shared]
         lib a target [default,x] [deep,pm,sh2,shared]
         lib bd host [] [shared]
         lib deep host [hosty,unixy,via_devonly,via_winonly] []
         lib deep target [hosty,unixy,via_devonly,via_winonly] []
         lib devonly target [] [deep]
         lib pm host [] [shared]
         lib shared host [alloc,default,dev_only,from_bd,host_only,pm_feat,std,tgt_only,win] [deep]
         lib shared target [alloc,default,dev_only,from_bd,host_only,pm_feat,std,tgt_only,win] [deep]
         lib shared2 target [] []
         test a target [default,x] [deep,devonly,pm,sh2,shared]",
    );
}

#[test]
fn extern_names() {
    let resolved = feat_workspace("feat-extern", "2").ok();
    let build = activate(
        &resolved,
        &Ask {
            packages: &["a"],
            dev: true,
            ..Ask::default()
        },
        &[],
    )
    .unwrap();
    let a = build
        .get(&resolved.member("a").unwrap().id, Context::Target)
        .unwrap();
    let mut deps: Vec<String> = a
        .deps
        .iter()
        .map(|d| {
            format!(
                "{} as {} {:?} {:?}",
                d.id.name, d.extern_name, d.kind, d.context
            )
        })
        .collect();
    deps.sort();
    assert_eq!(
        deps,
        [
            "bd as bd Build Host",
            "deep as deep Normal Target",
            "devonly as devonly Dev Target",
            "pm as pm Normal Host",
            "shared as shared Build Host",
            "shared as shared Dev Target",
            "shared as shared Normal Target",
            // Renamed: the manifest key, not the library's own name.
            "shared2 as sh2 Normal Target",
        ]
    );
    assert_eq!(build.roots.len(), 1);

    // Not renamed: the name of the library, which need not be the
    // package's.
    let mut world = World::new("feat-libname");
    world.temp.package(
        ".",
        &manifest(
            "root",
            "0.1.0",
            "[dependencies]\nsome-thing = { path = \"st\" }\nplain-dash = { path = \"pd\" }\n",
        ),
    );
    world.temp.package(
        "st",
        &manifest("some-thing", "0.1.0", "[lib]\nname = \"other\"\n"),
    );
    world
        .temp
        .package("pd", &manifest("plain-dash", "0.1.0", ""));
    let resolved = world.ok();
    let build = activate(&resolved, &Ask::default(), &[]).unwrap();
    let root = build
        .get(&resolved.member("root").unwrap().id, Context::Target)
        .unwrap();
    let names: Vec<&str> = root.deps.iter().map(|d| d.extern_name.as_str()).collect();
    assert_eq!(names, ["plain_dash", "other"]);
}

/// A registry graph: `root` uses `common` for itself, through a build
/// dependency and through a procedural macro.
fn registry_world(tag: &str, resolver: &str) -> World {
    let mut world = World::new(tag);
    world.temp.package(
        ".",
        &format!(
            "[package]\nname = \"root\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             resolver = \"{resolver}\"\n\n\
             [features]\ndefault = [\"std\"]\nstd = [\"common/std\"]\nserde = [\"dep:serde\", \"common/serde\"]\n\
             weak = [\"serde?/derive\"]\n\n\
             [dependencies]\ncommon = {{ version = \"1\", default-features = false }}\n\
             derive = \"1\"\nserde = {{ version = \"1\", optional = true }}\n\n\
             [build-dependencies]\ngen = \"1\"\n\n\
             [target.'cfg(windows)'.dependencies]\ncommon = {{ version = \"1\", features = [\"win\"] }}\n"
        ),
    );
    world.temp.file("build.rs", "fn main() {}\n");
    world
        .publish(
            krate("common", "1.0.0")
                .feature("default", &["std"])
                .feature("std", &[])
                .feature("serde", &[])
                .feature("win", &[])
                .feature("gen", &[])
                .feature("macros", &[]),
        )
        .publish(krate("derive", "1.0.0").dep(dep("common", "1").features(&["macros"])))
        .publish(krate("gen", "1.0.0").dep(dep("common", "1").no_default().features(&["gen"])))
        .publish(
            krate("serde", "1.0.0")
                .dep(dep("serde_derive", "1").optional())
                .feature("derive", &["serde_derive"]),
        )
        .publish(krate("serde_derive", "1.0.0"));
    world
}

fn features_of(build: &Activation, name: &str, context: Context) -> Option<String> {
    build
        .packages()
        .find(|p| p.id.name == name && p.context == context)
        .map(|p| p.features.join(","))
}

#[test]
fn registry_packages_split_between_host_and_target() {
    let resolved = registry_world("reg2", "2").ok();
    let ask = Ask {
        target: Some(LINUX),
        ..Ask::default()
    };
    let build = activate(&resolved, &ask, &["derive", "serde_derive"]).unwrap();
    assert_eq!(
        features_of(&build, "common", Context::Target).unwrap(),
        "std"
    );
    assert_eq!(
        features_of(&build, "common", Context::Host).unwrap(),
        "default,gen,macros,std"
    );
    assert!(features_of(&build, "derive", Context::Target).is_none());
    assert_eq!(features_of(&build, "derive", Context::Host).unwrap(), "");
    assert_eq!(features_of(&build, "gen", Context::Host).unwrap(), "");
    assert!(features_of(&build, "serde", Context::Target).is_none());
    assert_eq!(build.len(), 5);

    // Resolver 1: one `common` for all, Windows included.
    let resolved = registry_world("reg1", "1").ok();
    let build = activate(&resolved, &ask, &["derive", "serde_derive"]).unwrap();
    assert_eq!(
        features_of(&build, "common", Context::Target).unwrap(),
        "default,gen,macros,std,win"
    );
    assert_eq!(
        features_of(&build, "common", Context::Host),
        features_of(&build, "common", Context::Target)
    );
}

#[test]
fn weak_features_wait_for_their_dependency() {
    let resolved = registry_world("weak", "2").ok();
    let ask = |features: &'static str| Ask {
        features,
        target: Some(LINUX),
        ..Ask::default()
    };
    // `weak` alone: `serde` is not built, so neither is its derive.
    let build = activate(&resolved, &ask("weak"), &["derive", "serde_derive"]).unwrap();
    assert!(features_of(&build, "serde", Context::Target).is_none());
    assert!(features_of(&build, "serde_derive", Context::Host).is_none());
    let root = build
        .get(&resolved.member("root").unwrap().id, Context::Target)
        .unwrap();
    assert_eq!(root.features, ["default", "std", "weak"]);

    // With `serde`, in either order.
    for features in ["weak,serde", "serde,weak"] {
        let build = activate(&resolved, &ask(features), &["derive", "serde_derive"]).unwrap();
        assert_eq!(
            features_of(&build, "serde", Context::Target).unwrap(),
            "derive,serde_derive"
        );
        assert_eq!(
            features_of(&build, "serde_derive", Context::Host).unwrap(),
            ""
        );
        assert_eq!(
            features_of(&build, "common", Context::Target).unwrap(),
            "serde,std"
        );
    }
    // The lock file has `serde_derive` either way: it is feature independent.
    assert!(registry_versions(&resolved).contains(&"serde_derive 1.0.0".to_string()));
}

#[test]
fn command_line_features() {
    assert_eq!(
        CliFeatures::parse(&["a b,c".into(), "d/e, f?/g".into()], false, true).unwrap(),
        CliFeatures {
            features: ["a", "b", "c", "d/e", "f?/g"]
                .iter()
                .map(|f| FeatureValue::parse(f))
                .collect(),
            all_features: false,
            default_features: false,
        }
    );
    assert_eq!(
        CliFeatures::parse(&[], false, false).unwrap(),
        CliFeatures::default()
    );
    assert_eq!(
        CliFeatures::parse(&[], true, false).unwrap(),
        CliFeatures::all()
    );
    let error = CliFeatures::parse(&["dep:x".into()], false, false).unwrap_err();
    assert_eq!(
        error.to_string(),
        "feature `dep:x` in command-line is not allowed to use explicit `dep:` syntax"
    );
    let error = CliFeatures::parse(&["a/b/c".into()], false, false).unwrap_err();
    assert_eq!(
        error.to_string(),
        "multiple slashes in feature `a/b/c` is not allowed"
    );
}

#[test]
fn features_nobody_has_are_errors() {
    // Resolver 2: a feature must exist in one selected member.
    let resolved = feat_workspace("feat-err2", "2").ok();
    let ask = |packages: &'static [&'static str], features: &'static str| Ask {
        packages,
        features,
        ..Ask::default()
    };
    let error =
        |packages, features| activate(&resolved, &ask(packages, features), &[]).unwrap_err();
    assert_eq!(
        error(&["b"], "y"),
        "the package 'b' does not contain this feature: y"
    );
    assert_eq!(
        error(&["a", "b"], "nope,nada"),
        "none of the selected packages contains these features: nada, nope\n\
         selected packages: a, b"
    );
    assert_eq!(
        error(&["a"], "nodep/x"),
        "the package 'a' does not contain this feature: nodep/x"
    );
    // `y` exists in `a` only: fine when both are selected.
    assert!(activate(&resolved, &ask(&["a", "b"], "y,bf"), &[]).is_ok());
    // `member/feature` reaches a member; `dependency/feature` a
    // dependency, which must have the feature.
    assert!(activate(&resolved, &ask(&["a", "b"], "a/u,b/bf"), &[]).is_ok());
    assert!(activate(&resolved, &ask(&["a"], "shared/bfeat"), &[]).is_ok());
    let message = error(&["a"], "shared/nope");
    assert!(
        message.contains(
            "package `a` depends on `shared` with feature `nope` but `shared` does not have \
             that feature.\nhelp: available features: alloc, bfeat,"
        ),
        "{message}"
    );
    // An optional dependency that `dep:` hides is not a feature.
    let message = error(&["a"], "opt");
    assert!(
        message.contains("does not have feature `opt`\nhelp: an optional dependency"),
        "{message}"
    );

    // Resolver 1 with a root package: the flags are for the package of
    // the current directory.
    let mut world = World::new("feat-err1");
    world.temp.package(
        ".",
        "[package]\nname = \"root\"\nversion = \"0.1.0\"\nedition = \"2018\"\n\n\
         [workspace]\nmembers = [\"m\"]\n\n[features]\nf = []\n\n[dependencies]\nm = { path = \"m\" }\n",
    );
    world
        .temp
        .package("m", &manifest("m", "0.1.0", "[features]\nmf = []\n"));
    let resolved = world.ok();
    assert_eq!(resolved.resolver(), Resolver::V1);
    let root = world.temp.0.display().to_string();
    let error =
        |packages, features| activate(&resolved, &ask(packages, features), &[]).unwrap_err();
    assert_eq!(
        error(&[], "nope"),
        format!("package `root v0.1.0 ({root})` does not have the feature `nope`")
    );
    assert_eq!(
        error(&[], "nodep/x"),
        format!("package `root v0.1.0 ({root})` does not have a dependency named `nodep`")
    );
    // `-p m --features f`: `f` goes to `root`, which is not built but
    // still resolved; `m/mf` goes to `m`.
    let build = activate(&resolved, &ask(&["m"], "f,m/mf"), &[]).unwrap();
    assert_eq!(features_of(&build, "m", Context::Target).unwrap(), "mf");
    assert!(features_of(&build, "root", Context::Target).is_none());
    let build = activate(&resolved, &ask(&["root", "m"], "f,m/mf"), &[]).unwrap();
    assert_eq!(features_of(&build, "root", Context::Target).unwrap(), "f");
    assert_eq!(features_of(&build, "m", Context::Target).unwrap(), "mf");
}
