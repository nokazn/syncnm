use std::{
  collections::BTreeMap,
  path::{Path, PathBuf},
};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::{
  config::ProjectSettings,
  core::APP_NAME,
  errors::{to_error, Error},
  utils::{fs, lock::FileLock},
};

const FILE_NAME: &str = "projects.json";
const LOCK_FILE_NAME: &str = "projects.lock";

pub fn to_state_dir() -> Result<PathBuf> {
  dirs::state_dir()
    .or(dirs::data_local_dir())
    .map(|dir| dir.join(APP_NAME))
    .ok_or(Error::NotAccessible(PathBuf::from("State directory in your environment")).into())
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct ProjectConfig {
  pub cache_dir: Option<PathBuf>,
  #[serde(default)]
  pub settings: ProjectSettings,
}

pub type Projects = BTreeMap<PathBuf, ProjectConfig>;

/// Projects in which the shell hook is allowed to install dependencies.
/// Installing runs arbitrary scripts of the project, so it must be enabled explicitly.
#[derive(Debug)]
pub struct Registry {
  dir: PathBuf,
}

impl Registry {
  pub fn new() -> Result<Self> {
    Ok(Self {
      dir: to_state_dir()?,
    })
  }

  pub fn read(&self) -> Result<Projects> {
    let file_path = self.dir.join(FILE_NAME);
    if !file_path.exists() {
      return Ok(Projects::default());
    }
    serde_json::from_str(&fs::read_to_string(&file_path)?)
      .map_err(|error| Error::Parse(vec![file_path], error.to_string()).into())
  }

  fn update<T>(&self, f: impl FnOnce(&mut Projects) -> T) -> Result<T> {
    fs::make_dir_if_not_exists(&self.dir)?;
    let _lock = FileLock::wait(self.dir.join(LOCK_FILE_NAME))?;
    let mut projects = self.read()?;
    let result = f(&mut projects);
    let json = serde_json::to_string_pretty(&projects).map_err(to_error)?;
    fs::write_atomic(self.dir.join(FILE_NAME), json)?;
    Ok(result)
  }

  pub fn add(&self, base_dir: PathBuf, config: ProjectConfig) -> Result<()> {
    self.update(|projects| projects.insert(base_dir, config))?;
    Ok(())
  }

  pub fn remove(&self, base_dir: &Path) -> Result<Option<ProjectConfig>> {
    self.update(|projects| projects.remove(base_dir))
  }

  pub fn find_exact(&self, base_dir: &Path) -> Result<Option<ProjectConfig>> {
    Ok(self.read()?.remove(base_dir))
  }

  /// Find the nearest enabled project which contains `dir`
  pub fn find(&self, dir: &Path) -> Result<Option<(PathBuf, ProjectConfig)>> {
    let projects = self.read()?;
    Ok(
      dir
        .ancestors()
        .find_map(|dir| projects.get_key_value(dir))
        .map(|(dir, config)| (dir.clone(), config.clone())),
    )
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use tempfile::TempDir;

  #[test]
  fn test_registry() {
    let temp_dir = TempDir::new().unwrap();
    let registry = Registry {
      dir: temp_dir.path().join("state"),
    };
    let find = |dir: &str| {
      registry
        .find(Path::new(dir))
        .unwrap()
        .map(|(dir, _)| dir.to_string_lossy().to_string())
    };
    assert_eq!(find("/a"), None);

    for dir in ["/a", "/a/b/c"] {
      registry
        .add(PathBuf::from(dir), ProjectConfig::default())
        .unwrap();
    }
    assert_eq!(find("/a").as_deref(), Some("/a"));
    assert_eq!(find("/a/b").as_deref(), Some("/a"));
    assert_eq!(find("/a/b/c/d").as_deref(), Some("/a/b/c"));
    assert_eq!(find("/ab"), None);

    assert!(registry.remove(Path::new("/a")).unwrap().is_some());
    assert!(registry.remove(Path::new("/a")).unwrap().is_none());
    assert_eq!(find("/a/b"), None);
  }
}
