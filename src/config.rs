use std::{
  env,
  path::{Path, PathBuf},
  time::Duration,
};

use anyhow::Result;
use serde::Deserialize;

use crate::{core::APP_NAME, errors::Error, utils::fs};

const FILE_NAME: &str = "config.toml";
const SECS_PER_DAY: u64 = 24 * 60 * 60;

/// Settings of the user, shared by all projects
#[derive(Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
  pub cache: CacheConfig,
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
