//! What `ship fix --edition` changes in the manifests, as `cargo fix
//! --edition` 1.101 does: the keys the 2024 edition no longer reads, for a
//! package that is on the 2021 edition.
//!
//! - `[project]` becomes `[package]`;
//! - `dev_dependencies` and `build_dependencies`, also under `[target.*]`,
//!   `default_features` of a dependency, `crate_type` and `proc_macro` of a
//!   target get their hyphen;
//! - a key that is there under both names is removed under the old one, as
//!   it was already ignored;
//! - so is a `default-features = false` next to `workspace = true` that had
//!   no effect, since the workspace leaves them on: the 2024 edition would
//!   honour it.
//!
//! Each is a fix in the count of the `Fixed Cargo.toml` line. Everything
//! else is left as it is written, comments included. A key is renamed where
//! it is; cargo moves some to the end of their table.

use super::tomledit::{Document, EditError};
use std::cell::Cell;
use toml::{Table, Value};

/// The dependency tables.
const DEPENDENCIES: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];

/// The keys of the table at `path`; the indexes of an array of tables.
fn keys(doc: &Document, path: &[&str]) -> Vec<String> {
    let mut value = &Value::Table(doc.value());
    for key in path {
        let next = match value {
            Value::Table(table) => table.get(*key),
            Value::Array(items) => key.parse::<usize>().ok().and_then(|i| items.get(i)),
            _ => None,
        };
        match next {
            Some(next) => value = next,
            None => return Vec::new(),
        }
    }
    match value {
        Value::Table(table) => table.keys().cloned().collect(),
        Value::Array(items) => (0..items.len()).map(|i| i.to_string()).collect(),
        _ => Vec::new(),
    }
}

/// Whether the dependency `name` of `[workspace.dependencies]` (`inherited`)
/// has its default features.
fn inherits_defaults(inherited: &Table, name: &str) -> bool {
    match inherited.get(name) {
        Some(Value::Table(entry)) => {
            let set = entry
                .get("default-features")
                .or_else(|| entry.get("default_features"));
            set != Some(&Value::Boolean(false))
        }
        Some(_) => true,
        None => false,
    }
}

/// Rewrites the manifest `doc` for the 2024 edition; `inherited` is the
/// `[workspace.dependencies]` of its workspace. Returns how many fixes that
/// took.
pub fn manifest(doc: &mut Document, inherited: &Table) -> Result<usize, EditError> {
    let fixes = Cell::new(0);
    let rename = |doc: &mut Document, path: &[&str], old: &str, new: &str| {
        doc.rename_key(path, old, new)
            .map(|done| fixes.set(fixes.get() + usize::from(done)))
    };
    rename(doc, &[], "project", "package")?;
    let mut targets = vec![vec!["lib".to_string()]];
    for kind in ["bin", "example", "test", "bench"] {
        for index in keys(doc, &[kind]) {
            targets.push(vec![kind.to_string(), index]);
        }
    }
    for target in &targets {
        let target: Vec<&str> = target.iter().map(String::as_str).collect();
        if !keys(doc, &target).is_empty() {
            rename(doc, &target, "crate_type", "crate-type")?;
            rename(doc, &target, "proc_macro", "proc-macro")?;
        }
    }
    let platforms = keys(doc, &["target"]);
    let mut places: Vec<Vec<&str>> = vec![Vec::new()];
    places.extend(platforms.iter().map(|spec| vec!["target", spec.as_str()]));
    let mut entries: Vec<(Vec<&str>, String)> = Vec::new();
    for place in &places {
        rename(doc, place, "dev_dependencies", "dev-dependencies")?;
        rename(doc, place, "build_dependencies", "build-dependencies")?;
        for section in DEPENDENCIES {
            let path: Vec<&str> = place.iter().copied().chain([section]).collect();
            for name in keys(doc, &path) {
                entries.push((path.clone(), name));
            }
        }
    }
    let of_workspace = vec!["workspace", "dependencies"];
    for name in keys(doc, &of_workspace) {
        entries.push((of_workspace.clone(), name));
    }
    for (path, name) in &entries {
        let path: Vec<&str> = path.iter().copied().chain([name.as_str()]).collect();
        if keys(doc, &path).is_empty() {
            continue;
        }
        rename(doc, &path, "default_features", "default-features")?;
        let mut entry = &Value::Table(doc.value());
        for key in &path {
            entry = &entry[*key];
        }
        let is = |key: &str, wanted: bool| entry.get(key) == Some(&Value::Boolean(wanted));
        if is("workspace", true)
            && is("default-features", false)
            && inherits_defaults(inherited, name)
        {
            let key: Vec<&str> = path.iter().copied().chain(["default-features"]).collect();
            doc.remove(&key, false)?;
            fixes.set(fixes.get() + 1);
        }
    }
    Ok(fixes.get())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn migrate(text: &str, inherited: &str) -> (String, usize) {
        let mut doc = Document::parse(text).unwrap();
        let fixes = manifest(&mut doc, &inherited.parse().unwrap()).unwrap();
        (doc.text().to_string(), fixes)
    }

    #[test]
    fn keys_are_renamed_where_they_are() {
        // The manifest and the count are those of a run of cargo 1.101.
        let before = r#"# top
[project] # the project
name = "x"   # nm
edition = "2021"

[lib]
crate_type = ["lib"] # why
proc_macro = false

[[example]]
name = "e"
crate_type = ["bin"]

[[example]]
name = "f"
proc_macro = false

# before dev
[dev_dependencies] # dev
l = { path = "l", default_features = false } # inline

# before build
[build_dependencies.l]
path = "l"
default_features = false # df

[dependencies]
# comment l
l = { path = "l", default_features = false, default-features = true }

[target.'cfg(unix)'.dev_dependencies]
l = { path = "l" }

[target."cfg(windows)".build_dependencies]
l = { default_features = false, path = "l" }

[workspace]
[workspace.dependencies]
l = { path = "l", default_features = false }

[patch.crates-io]
l = { path = "l", default_features = false }

[package.metadata]
crate_type = 1
default_features = 2
"#
        .replace("package.metadata", "project.metadata");
        let (after, fixes) = migrate(&before, "");
        let mut wanted = before
            .replace("[project", "[package")
            .replace("crate_type = [", "crate-type = [")
            .replace("proc_macro = f", "proc-macro = f")
            .replace("dev_dependencies", "dev-dependencies")
            .replace("build_dependencies", "build-dependencies")
            .replace(
                "default_features = false, default-features = true",
                "default-features = true",
            )
            .replace("default_features = false", "default-features = false");
        // cargo leaves `[patch]` alone.
        wanted = wanted.replace(
            "[patch.crates-io]\nl = { path = \"l\", default-f",
            "[patch.crates-io]\nl = { path = \"l\", default_f",
        );
        assert_eq!(after, wanted);
        assert_eq!(fixes, 14);
        assert_eq!(migrate(&after, "").1, 0);
    }

    #[test]
    fn dotted_and_inline_shapes() {
        let (after, fixes) = migrate(
            "dependencies.l.path = \"l\"\ndependencies.l.default_features = false\n\
             lib.crate_type = [\"lib\"]\n\"dev_dependencies\".l.path = \"l\" # zz\n\
             dev_dependencies . \"m\" = \"1\"\n\
             target.'cfg(unix)'.build_dependencies.l = { path = \"l\" }\n",
            "",
        );
        assert_eq!(
            after,
            "dependencies.l.path = \"l\"\ndependencies.l.default-features = false\n\
             lib.crate-type = [\"lib\"]\ndev-dependencies.l.path = \"l\" # zz\n\
             dev-dependencies . \"m\" = \"1\"\n\
             target.'cfg(unix)'.build-dependencies.l = { path = \"l\" }\n"
        );
        assert_eq!(fixes, 4);
        let (after, fixes) = migrate(
            "lib={crate_type=[\"lib\"]}\nbin=[{name=\"a\"},{proc_macro=false,name=\"b\"}]\n\
             dev_dependencies={l={path=\"l\",default_features=false}}\n",
            "",
        );
        assert_eq!(
            after,
            "lib={crate-type=[\"lib\"]}\nbin=[{name=\"a\"},{proc-macro=false,name=\"b\"}]\n\
             dev-dependencies={l={path=\"l\",default-features=false}}\n"
        );
        assert_eq!(fixes, 4);
        // The tables below a section, whatever has a header of its own.
        let (after, fixes) = migrate(
            "[dev_dependencies.a]\nversion = \"1\"\n[ dev_dependencies . b ]\nversion = \"1\"\n",
            "",
        );
        assert_eq!(
            after,
            "[dev-dependencies.a]\nversion = \"1\"\n[ dev-dependencies . b ]\nversion = \"1\"\n"
        );
        assert_eq!(fixes, 1);
    }

    #[test]
    fn what_was_ignored_is_removed() {
        let (after, fixes) = migrate(
            "[package]\nname = \"x\"\n[project]\nname = \"x\"\n[dev-dependencies]\n\
             a = \"1\"\n# gone\n[dev_dependencies]\nb = \"1\"\n[lib]\ncrate-type = [\"lib\"]\n\
             # gone too\ncrate_type = [\"rlib\"] # and this\nname = \"y\"\n",
            "",
        );
        assert_eq!(
            after,
            "[package]\nname = \"x\"\n[dev-dependencies]\na = \"1\"\n[lib]\n\
             crate-type = [\"lib\"]\nname = \"y\"\n"
        );
        assert_eq!(fixes, 3);
        let (after, fixes) = migrate(
            "[dependencies]\na = { workspace = true, default-features = false }\n\
             b = { workspace = true, default_features = false, features = [\"f\"] }\n\
             c = { workspace = true, default-features = false }\n\
             [dev-dependencies]\na = { workspace = true, default-features = true }\n\
             [build-dependencies.a]\nworkspace = true\n# c1\ndefault-features = false # c2\n",
            "a = \"1\"\nb = { version = \"1\" }\nc = { version = \"1\", default_features = false }\n",
        );
        assert_eq!(
            after,
            "[dependencies]\na = { workspace = true}\n\
             b = { workspace = true, features = [\"f\"] }\n\
             c = { workspace = true, default-features = false }\n\
             [dev-dependencies]\na = { workspace = true, default-features = true }\n\
             [build-dependencies.a]\nworkspace = true\n"
        );
        assert_eq!(fixes, 4);
    }
}
