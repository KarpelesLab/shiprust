//! The `[features]` table.

use super::Error;
use super::dependency::Dependency;
use super::table::{Tbl, string_array};
use std::collections::{BTreeMap, BTreeSet};

/// One entry of a feature's list: what enabling the feature enables.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FeatureValue {
    /// `"name"`: another feature of the same package.
    Feature(String),
    /// `"dep:name"`: the optional dependency `name`.
    Dep {
        /// The dependency, by its manifest key.
        dep_name: String,
    },
    /// `"name/feature"` or `"name?/feature"`: a feature of a dependency.
    DepFeature {
        /// The dependency, by its manifest key.
        dep_name: String,
        /// The feature of the dependency.
        dep_feature: String,
        /// With `?`: the feature is only enabled if something else enables
        /// the (optional) dependency. Without, an optional dependency gets
        /// enabled too.
        weak: bool,
    },
}

impl FeatureValue {
    /// Parses one string of a feature's list. Never fails: what is wrong
    /// with a value is found when the whole table is checked.
    pub fn parse(value: &str) -> FeatureValue {
        match value.split_once('/') {
            Some((dep, dep_feature)) => {
                let (dep_name, weak) = match dep.strip_suffix('?') {
                    Some(dep) => (dep, true),
                    None => (dep, false),
                };
                FeatureValue::DepFeature {
                    dep_name: dep_name.to_string(),
                    dep_feature: dep_feature.to_string(),
                    weak,
                }
            }
            None => match value.strip_prefix("dep:") {
                Some(dep_name) => FeatureValue::Dep {
                    dep_name: dep_name.to_string(),
                },
                None => FeatureValue::Feature(value.to_string()),
            },
        }
    }
}

impl std::fmt::Display for FeatureValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FeatureValue::Feature(name) => f.write_str(name),
            FeatureValue::Dep { dep_name } => write!(f, "dep:{dep_name}"),
            FeatureValue::DepFeature {
                dep_name,
                dep_feature,
                weak,
            } => write!(
                f,
                "{dep_name}{}/{dep_feature}",
                if *weak { "?" } else { "" }
            ),
        }
    }
}

/// The message for a feature name cargo refuses.
fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("feature name cannot be empty".into());
    }
    if name.starts_with("dep:") {
        return Err(format!(
            "feature named `{name}` is not allowed to start with `dep:`"
        ));
    }
    if name.contains('/') {
        return Err(format!(
            "feature named `{name}` is not allowed to contain slashes"
        ));
    }
    let mut chars = name.chars();
    let first = chars.next().unwrap_or('_');
    if !(first.is_alphanumeric() || first == '_') {
        return Err(format!(
            "invalid character `{first}` in feature `{name}`, the first character must be a \
             Unicode XID start character or digit (most letters or `_` or `0` to `9`)"
        ));
    }
    if let Some(bad) = chars.find(|c| !(c.is_alphanumeric() || matches!(c, '_' | '-' | '+' | '.')))
    {
        return Err(format!(
            "invalid character `{bad}` in feature `{name}`, characters must be Unicode XID \
             characters, `-`, `+`, or `.` (numbers, `+`, `-`, `_`, `.`, or most letters)"
        ));
    }
    Ok(())
}

/// The feature map of a package: the `[features]` table (`features`) plus
/// one implicit feature per optional dependency that no feature names with
/// `dep:`. Checked as cargo checks it.
pub(super) fn build(
    features: Option<&Tbl<'_>>,
    deps: &[Dependency],
) -> Result<BTreeMap<String, Vec<FeatureValue>>, Error> {
    let mut map: BTreeMap<String, Vec<FeatureValue>> = BTreeMap::new();
    if let Some(tbl) = features {
        for (name, value) in tbl.entries() {
            check_name(name).map_err(|message| tbl.err(name, message))?;
            let values = string_array(value).map_err(|message| tbl.err(name, message))?;
            map.insert(
                name.to_string(),
                values.iter().map(|v| FeatureValue::parse(v)).collect(),
            );
        }
    }

    let all_deps: BTreeSet<&str> = deps.iter().map(|d| d.name.as_str()).collect();
    let optional: BTreeSet<&str> = deps
        .iter()
        .filter(|d| d.optional)
        .map(|d| d.name.as_str())
        .collect();

    // An optional dependency is a feature of its own name, unless that
    // feature is declared or some feature uses `dep:name`.
    let named_with_dep: BTreeSet<String> = map
        .values()
        .flatten()
        .filter_map(|value| match value {
            FeatureValue::Dep { dep_name } => Some(dep_name.clone()),
            _ => None,
        })
        .collect();
    for dep in &optional {
        if !map.contains_key(*dep) && !named_with_dep.contains(*dep) {
            map.insert(
                (*dep).to_string(),
                vec![FeatureValue::Dep {
                    dep_name: (*dep).to_string(),
                }],
            );
        }
    }

    // Errors are about the `[features]` table when there is one; implicit
    // features cannot be wrong.
    let Some(tbl) = features else {
        return Ok(map);
    };
    let not_optional = "A non-optional dependency of the same name is defined; consider";
    for (feature, values) in &map {
        for value in values {
            let problem = match value {
                FeatureValue::Feature(name) => {
                    if map.contains_key(name) {
                        None
                    } else if optional.contains(name.as_str()) {
                        Some(format!(
                            "but `{name}` is an optional dependency without an implicit \
                             feature\nUse `dep:{name}` to enable the dependency."
                        ))
                    } else if all_deps.contains(name.as_str()) {
                        Some(format!(
                            "but `{name}` is not an optional dependency\n{not_optional} adding \
                             `optional = true` to its definition."
                        ))
                    } else {
                        Some("which is neither a dependency nor another feature".to_string())
                    }
                }
                FeatureValue::Dep { dep_name } => {
                    if !all_deps.contains(dep_name.as_str()) {
                        Some(format!("but `{dep_name}` is not listed as a dependency"))
                    } else if !optional.contains(dep_name.as_str()) {
                        Some(format!(
                            "but `{dep_name}` is not an optional dependency\n{not_optional} \
                             adding `optional = true` to its definition."
                        ))
                    } else {
                        None
                    }
                }
                FeatureValue::DepFeature {
                    dep_name,
                    dep_feature,
                    weak,
                } => {
                    if dep_name.starts_with("dep:") {
                        Some(
                            "with both `dep:` and `/`\nTo fix this, remove the `dep:` prefix."
                                .to_string(),
                        )
                    } else if dep_feature.contains('/') {
                        Some("with multiple slashes".to_string())
                    } else if !all_deps.contains(dep_name.as_str()) {
                        Some(format!("but `{dep_name}` is not a dependency"))
                    } else if *weak && !optional.contains(dep_name.as_str()) {
                        Some(format!(
                            "with a `?`, but `{dep_name}` is not an optional \
                             dependency\n{not_optional} removing the `?` or changing the \
                             dependency to be optional"
                        ))
                    } else {
                        None
                    }
                }
            };
            if let Some(problem) = problem {
                let joiner = if problem.starts_with("which") || problem.starts_with("with") {
                    " "
                } else {
                    ", "
                };
                return Err(tbl.err(
                    feature,
                    format!("feature `{feature}` includes `{value}`{joiner}{problem}"),
                ));
            }
        }
    }

    // A feature that shadows an optional dependency must enable it, or
    // something else must.
    let used: BTreeSet<&str> = map
        .values()
        .flatten()
        .filter_map(|value| match value {
            FeatureValue::Dep { dep_name } | FeatureValue::DepFeature { dep_name, .. } => {
                Some(dep_name.as_str())
            }
            FeatureValue::Feature(_) => None,
        })
        .collect();
    if let Some(dep) = optional.iter().find(|dep| !used.contains(*dep)) {
        return Err(tbl.err_here(format!(
            "optional dependency `{dep}` is not included in any feature\nMake sure that \
             `dep:{dep}` is included in one of features in the [features] table."
        )));
    }
    Ok(map)
}
