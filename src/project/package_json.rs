use std::{
  collections::BTreeMap,
  fs,
  hash::Hash,
  path::{Path, PathBuf},
};

use anyhow::Result;
use itertools::Itertools;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::errors::Error;
use crate::project::lib::Dependencies;

pub fn to_package_json_path(base_dir: impl AsRef<Path>) -> PathBuf {
  const PACKAGE_JSON: &str = "package.json";
  base_dir.as_ref().join(PACKAGE_JSON)
}

/// Values can be nested objects, e.g. `overrides` of npm
fn deserialize_nested_dependencies<'de, D: Deserializer<'de>>(
  deserializer: D,
) -> Result<Option<Dependencies>, D::Error> {
  let raw = Option::<BTreeMap<String, Value>>::deserialize(deserializer)?;
  Ok(raw.map(|raw| {
    raw
      .into_iter()
      .map(|(key, value)| match value {
        Value::String(value) => (key, value),
        value => (key, value.to_string()),
      })
      .collect()
  }))
}

/// Both of Yarn and Bun support the object format as well as an array
fn deserialize_workspaces<'de, D: Deserializer<'de>>(
  deserializer: D,
) -> Result<Option<Vec<String>>, D::Error> {
  #[derive(Deserialize)]
  #[serde(untagged)]
  enum Workspaces {
    Array(Vec<String>),
    Object { packages: Option<Vec<String>> },
  }
  Ok(
    Option::<Workspaces>::deserialize(deserializer)?.and_then(|workspaces| match workspaces {
      Workspaces::Array(packages) => Some(packages),
      Workspaces::Object { packages } => packages,
    }),
  )
}

#[allow(non_snake_case)]
#[derive(Serialize, Deserialize, Hash, Debug, Clone, PartialEq, Default)]
pub struct PackageJson {
  pub name: Option<String>,
  pub version: Option<String>,
  pub private: Option<bool>,
  pub packageManager: Option<String>,
  pub dependencies: Option<Dependencies>,
  pub devDependencies: Option<Dependencies>,
  pub peerDependencies: Option<Dependencies>,
  #[serde(default, deserialize_with = "deserialize_nested_dependencies")]
  pub overrides: Option<Dependencies>,
  #[serde(default, deserialize_with = "deserialize_nested_dependencies")]
  pub resolutions: Option<Dependencies>,
  /// Settings for pnpm such as `overrides` and `patchedDependencies`
  #[serde(default, deserialize_with = "deserialize_nested_dependencies")]
  pub pnpm: Option<Dependencies>,
  pub optionalDependencies: Option<Dependencies>,
  #[serde(default, deserialize_with = "deserialize_workspaces")]
  pub workspaces: Option<Vec<String>>,
  /// Catalogs of Bun, which can be at the top level or in `workspaces`
  #[serde(skip)]
  pub catalogs: Option<String>,
}

impl PackageJson {
  pub fn new(base_dir: impl AsRef<Path>) -> Result<Self> {
    let file_path = to_package_json_path(base_dir);
    let contents = fs::read_to_string(&file_path);
    match contents {
      Ok(contents) => serde_json::from_str::<Value>(&contents)
        .and_then(|value| {
          Ok(Self {
            catalogs: Self::extract_catalogs(&value),
            ..serde_json::from_value(value)?
          })
        })
        .map_err(|error| Error::Parse(vec![file_path], error.to_string()).into()),
      Err(_) => Err(Error::NoEntry(vec![file_path]).into()),
    }
  }

  fn extract_catalogs(value: &Value) -> Option<String> {
    let catalogs = [
      "/catalog",
      "/catalogs",
      "/workspaces/catalog",
      "/workspaces/catalogs",
    ]
    .iter()
    .filter_map(|pointer| Some(format!("{pointer}: {}", value.pointer(pointer)?)))
    .join("\n");
    (!catalogs.is_empty()).then_some(catalogs)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::{btree_map, test_each};

  struct DeserializeTestCase {
    input: &'static str,
    expected: PackageJson,
  }

  test_each!(
    test_deserialize,
    |case: DeserializeTestCase| {
      assert_eq!(serde_json::from_str::<PackageJson>(case.input).unwrap(), case.expected);
    },
    "empty" => DeserializeTestCase {
      input: "{}",
      expected: PackageJson::default(),
    },
    "nested_overrides" => DeserializeTestCase {
      input: r#"{ "overrides": { "a": "1.0.0", "b": { "c": "2.0.0" } } }"#,
      expected: PackageJson {
        overrides: Some(btree_map!(
          String::from("a") => String::from("1.0.0"),
          String::from("b") => String::from(r#"{"c":"2.0.0"}"#),
        )),
        ..Default::default()
      },
    },
    "workspaces_array" => DeserializeTestCase {
      input: r#"{ "workspaces": ["packages/*"] }"#,
      expected: PackageJson {
        workspaces: Some(vec![String::from("packages/*")]),
        ..Default::default()
      },
    },
    "workspaces_object" => DeserializeTestCase {
      input: r#"{ "workspaces": { "packages": ["packages/*"], "nohoist": ["**/a"] } }"#,
      expected: PackageJson {
        workspaces: Some(vec![String::from("packages/*")]),
        ..Default::default()
      },
    },
  );
}
