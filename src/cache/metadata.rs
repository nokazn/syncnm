use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::errors::{to_error, Error};
use crate::utils::{fs, hash::Hash, lock::FileLock};

const FILE_NAME: &str = "metadata.json";
const LOCK_FILE_NAME: &str = "metadata.lock";

#[derive(Deserialize, Serialize, Clone, PartialEq, Debug, Default)]
pub struct CacheMeta {
  /// UNIX time in seconds
  #[serde(default)]
  pub last_used_at: u64,
}

impl CacheMeta {
  pub fn now() -> Self {
    Self {
      last_used_at: SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default(),
    }
  }

  pub fn is_older_than(&self, age: Duration) -> bool {
    Self::now().last_used_at.saturating_sub(self.last_used_at) > age.as_secs()
  }
}

#[derive(Deserialize, Serialize, Clone, PartialEq, Debug, Default)]
pub struct MetadataContents {
  /// The key of dependencies which are installed in node_modules now
  pub current_hash_key: Option<Hash>,
  /// The key of dependencies whose installation failed, was declined, or is not completed yet
  #[serde(default)]
  pub failed_hash_key: Option<Hash>,
  /// The last error reported by the shell hook
  #[serde(default)]
  pub last_error: Option<String>,
  /// The state of node_modules at the last sync. `None` if the package manager didn't create it.
  #[serde(default)]
  pub fingerprint: Option<Hash>,
  #[serde(default)]
  pub caches: HashMap<Hash, CacheMeta>,
  /// Keys before installations which updated the lockfile, and those after them.
  /// Both of them are satisfied by the same node_modules.
  #[serde(default)]
  pub aliases: HashMap<Hash, Hash>,
}

fn to_project_key(base_dir: impl AsRef<Path>) -> String {
  base_dir.as_ref().to_string_lossy().to_string()
}

impl MetadataContents {
  pub fn has_errors(&self) -> bool {
    self.failed_hash_key.is_some() || self.last_error.is_some()
  }
}

#[derive(PartialEq, Clone, Debug, Default)]
pub struct Metadata {
  /// Keyed by the absolute path of a project
  pub contents: HashMap<String, MetadataContents>,
  pub file_path: PathBuf,
}

impl Metadata {
  pub fn new(cache_dir: impl AsRef<Path>) -> Result<Self> {
    let file_path = cache_dir.as_ref().join(FILE_NAME);
    if !file_path.exists() {
      return Ok(Self {
        file_path,
        ..Self::default()
      });
    }
    let contents = fs::read_to_string(&file_path)?;
    serde_json::from_str::<HashMap<String, MetadataContents>>(&contents)
      .map(|contents| Self {
        contents,
        file_path: file_path.clone(),
      })
      .map_err(|error| Error::Parse(vec![file_path], error.to_string()).into())
  }

  pub fn get(&self, base_dir: impl AsRef<Path>) -> MetadataContents {
    self
      .contents
      .get(&to_project_key(base_dir))
      .cloned()
      .unwrap_or_default()
  }

  /// Update the entry for `base_dir`.
  /// The file is shared by all projects, so it's always read again under the lock.
  pub fn update<T>(
    cache_dir: impl AsRef<Path>,
    base_dir: impl AsRef<Path>,
    f: impl FnOnce(&mut MetadataContents) -> T,
  ) -> Result<T> {
    let _lock = FileLock::wait(cache_dir.as_ref().join(LOCK_FILE_NAME))?;
    let mut metadata = Self::new(cache_dir)?;
    let result = f(metadata
      .contents
      .entry(to_project_key(base_dir))
      .or_default());
    let json = serde_json::to_string(&metadata.contents).map_err(to_error)?;
    fs::write_atomic(&metadata.file_path, json)?;
    Ok(result)
  }
}
