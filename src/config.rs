use std::{
  env,
  path::{Path, PathBuf},
  time::Duration,
};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::{core::APP_NAME, errors::Error, utils::fs};

const FILE_NAME: &str = "config.toml";
const SECS_PER_DAY: u64 = 24 * 60 * 60;

/// Settings of the user, which are the defaults for all projects
#[derive(Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
  pub cache: CacheConfig,
  pub install: InstallConfig,
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct InstallConfig {
  /// Whether the shell hook asks before installing
  pub confirm: bool,
}

impl Default for InstallConfig {
  fn default() -> Self {
    Self { confirm: true }
  }
}

/// Settings of a project, which take precedence over those of the user
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct ProjectSettings {
  pub cache: Option<bool>,
  pub max_generations: Option<usize>,
  pub max_age_days: Option<u64>,
  pub confirm: Option<bool>,
}

impl ProjectSettings {
  /// Use settings of `previous` unless specified
  pub fn or(self, previous: Self) -> Self {
    Self {
      cache: self.cache.or(previous.cache),
      max_generations: self.max_generations.or(previous.max_generations),
      max_age_days: self.max_age_days.or(previous.max_age_days),
      confirm: self.confirm.or(previous.confirm),
    }
  }
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct CacheConfig {
  /// Depends on the package manager if omitted
  enabled: Option<bool>,
  /// The number of node_modules directories to keep per project, excluding the one in use
  pub max_generations: usize,
  /// Days to keep node_modules directories since they were last used
  max_age_days: u64,
}

impl Default for CacheConfig {
  fn default() -> Self {
    Self {
      enabled: None,
      max_generations: 5,
      max_age_days: 30,
    }
  }
}

impl CacheConfig {
  pub fn is_enabled(&self, default: impl FnOnce() -> bool) -> bool {
    self.max_generations > 0 && self.max_age_days > 0 && self.enabled.unwrap_or_else(default)
  }

  pub fn max_age(&self) -> Duration {
    Duration::from_secs(self.max_age_days.saturating_mul(SECS_PER_DAY))
  }
}

impl Config {
  /// Return the default if the file doesn't exist
  pub fn load() -> Result<Self> {
    match to_config_path() {
      Some(file_path) if file_path.exists() => Self::read(&file_path),
      _ => Ok(Self::default()),
    }
  }

  pub fn with(&self, project: &ProjectSettings) -> Self {
    Self {
      cache: CacheConfig {
        enabled: project.cache.or(self.cache.enabled),
        max_generations: project
          .max_generations
          .unwrap_or(self.cache.max_generations),
        max_age_days: project.max_age_days.unwrap_or(self.cache.max_age_days),
      },
      install: InstallConfig {
        confirm: project.confirm.unwrap_or(self.install.confirm),
      },
    }
  }

  fn read(file_path: &Path) -> Result<Self> {
    toml::from_str(&fs::read_to_string(file_path)?).map_err(|error| {
      Error::Parse(
        vec![file_path.to_path_buf()],
        error.to_string().trim_end().to_string(),
      )
      .into()
    })
  }
}

fn to_config_path() -> Option<PathBuf> {
  // `dirs::config_dir` is ~/Library/Application Support on macOS, which isn't common for CLI tools
  let config_dir = if cfg!(windows) {
    dirs::config_dir()
  } else {
    env::var_os("XDG_CONFIG_HOME")
      .map(PathBuf::from)
      .filter(|dir| dir.is_absolute())
      .or(dirs::home_dir().map(|home| home.join(".config")))
  };
  config_dir.map(|dir| dir.join(APP_NAME).join(FILE_NAME))
}

#[cfg(test)]
mod tests {
  use super::*;
  use tempfile::TempDir;

  fn read(contents: &str) -> Result<Config> {
    let temp_dir = TempDir::new().unwrap();
    let file_path = temp_dir.path().join(FILE_NAME);
    fs::write_atomic(&file_path, contents)?;
    Config::read(&file_path)
  }

  #[test]
  fn test_read() {
    assert_eq!(read("").unwrap(), Config::default());
    assert_eq!(
      read("[cache]\nmax_generations = 2").unwrap().cache,
      CacheConfig {
        max_generations: 2,
        ..CacheConfig::default()
      }
    );
    assert_eq!(
      read("[cache]\nenabled = true\nmax_generations = 1\nmax_age_days = 7")
        .unwrap()
        .cache,
      CacheConfig {
        enabled: Some(true),
        max_generations: 1,
        max_age_days: 7,
      }
    );
    for invalid in ["[cache]\nmax_age = 1", "[cache]\nmax_age_days = -1", "["] {
      assert!(matches!(
        read(invalid).unwrap_err().downcast_ref(),
        Some(Error::Parse(..))
      ));
    }
  }

  #[test]
  fn test_with_project_settings() {
    let config =
      read("[cache]\nenabled = false\nmax_age_days = 7\n[install]\nconfirm = false").unwrap();
    assert_eq!(config.with(&ProjectSettings::default()), config);
    let settings = ProjectSettings {
      max_generations: Some(1),
      confirm: Some(true),
      ..ProjectSettings::default()
    }
    .or(ProjectSettings {
      cache: Some(true),
      max_generations: Some(2),
      ..ProjectSettings::default()
    });
    assert_eq!(
      config.with(&settings),
      Config {
        cache: CacheConfig {
          enabled: Some(true),
          max_generations: 1,
          max_age_days: 7,
        },
        install: InstallConfig { confirm: true },
      }
    );
  }

  #[test]
  fn test_is_enabled() {
    let is_enabled = |contents: &str, default| read(contents).unwrap().cache.is_enabled(|| default);
    assert!(is_enabled("", true));
    assert!(!is_enabled("", false));
    assert!(is_enabled("[cache]\nenabled = true", false));
    assert!(!is_enabled("[cache]\nenabled = false", true));
    assert!(!is_enabled(
      "[cache]\nenabled = true\nmax_generations = 0",
      true
    ));
    assert!(!is_enabled(
      "[cache]\nenabled = true\nmax_age_days = 0",
      true
    ));
  }
}
