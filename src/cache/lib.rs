use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use itertools::Itertools;

use crate::cache::fingerprint::generate_fingerprint;
use crate::cache::metadata::{CacheMeta, Metadata, MetadataContents};
use crate::core::APP_NAME;
use crate::errors::Error;
use crate::registry::to_state_dir;
use crate::utils::path::to_absolute_path;
use crate::utils::{
  fs,
  hash::{Hash, Hashable},
  lock::FileLock,
};

/// The number of node_modules directories to keep per project, including the one in use
const MAX_CACHES: usize = 5;

struct ProjectId<'a>(&'a Path);

impl Hashable for ProjectId<'_> {
  fn to_hash_target(&self) -> Result<impl AsRef<[u8]>> {
    Ok(self.0.to_string_lossy().to_string())
  }
}

/// Manage node_modules of a project.
/// The one in use stays in the project, and the others are moved to the cache directory.
#[derive(Debug, PartialEq, Clone)]
pub struct Cache {
  base_dir: PathBuf,
  target_dir: PathBuf,
  cache_dir: PathBuf,
  /// Distinguishes projects in directories shared by all projects
  id: Hash,
}

impl Cache {
  pub fn new(
    base_dir: impl AsRef<Path>,
    target_dir: impl AsRef<Path>,
    cache_dir: Option<impl AsRef<Path>>,
  ) -> Result<Self> {
    let base_dir = to_absolute_path(base_dir)?;
    let id = ProjectId(&base_dir).generate_hash()?;
    let target_dir = to_absolute_path(target_dir)?;
    let cache_dir = Self::resolve_cache_dir(cache_dir)?;
    let cache_dir = fs::exists_dir(&cache_dir).or(fs::make_dir_if_not_exists(&cache_dir))?;
    Ok(Self {
      base_dir,
      target_dir,
      cache_dir,
      id,
    })
  }

  fn resolve_cache_dir(cache_dir: Option<impl AsRef<Path>>) -> Result<PathBuf> {
    cache_dir
      .map(|c| c.as_ref().to_path_buf())
      .or(dirs::cache_dir().map(|c| c.join(APP_NAME)))
      .ok_or(Error::NotAccessible(PathBuf::from("Cache directory in your environment")).into())
  }

  fn to_cache_path(&self, key: &Hash) -> PathBuf {
    self
      .cache_dir
      .join(self.id.to_string())
      .join(key.to_string())
  }

  /// It isn't in the cache directory, because another one can be specified for the same project
  fn to_lock_path(&self) -> Result<PathBuf> {
    let dir = fs::make_dir_if_not_exists(to_state_dir()?)?;
    Ok(dir.join(format!("{}.lock", self.id)))
  }

  /// Wait until other processes finish syncing the project
  pub fn lock(&self) -> Result<FileLock> {
    FileLock::wait(self.to_lock_path()?)
  }

  /// Return `None` if another process is syncing the project
  pub fn try_lock(&self) -> Result<Option<FileLock>> {
    FileLock::try_acquire(self.to_lock_path()?)
  }

  pub fn state(&self) -> Result<MetadataContents> {
    Ok(Metadata::new(&self.cache_dir)?.get(&self.base_dir))
  }

  /// Convert `key` to that of node_modules which was installed from it, if any
  pub fn resolve_alias(&self, key: Hash) -> Result<Hash> {
    Ok(self.state()?.aliases.remove(&key).unwrap_or(key))
  }

  pub fn add_alias(&self, key: Hash, installed: Hash) -> Result<()> {
    self.update(|state| {
      state.aliases.insert(key, installed);
    })
  }

  fn update<T>(&self, f: impl FnOnce(&mut MetadataContents) -> T) -> Result<T> {
    Metadata::update(&self.cache_dir, &self.base_dir, f)
  }

  /// Whether the dependencies of `key` are installed in node_modules
  pub fn is_current(&self, state: &MetadataContents, key: &Hash) -> bool {
    if state.current_hash_key.as_ref() != Some(key) {
      return false;
    }
    // An error left here means that dependencies were different from `key` or unknown after the last
    // sync. If node_modules was changed as well, it may have been installed for them by hand.
    if state.has_errors() && generate_fingerprint(&self.target_dir) != state.fingerprint {
      return false;
    }
    self.target_dir.is_dir() || state.fingerprint.is_none()
  }

  /// Move the current node_modules to the cache directory, and return its key.
  /// Do nothing if it was changed after the last sync (e.g. by `npm install foo`),
  /// because it no longer corresponds to the key.
  pub fn shelve(&self) -> Result<Option<Hash>> {
    let state = self.state()?;
    let key = match state.current_hash_key {
      Some(key) => key,
      None => return Ok(None),
    };
    if state.fingerprint.is_none()
      || self.target_dir.is_symlink()
      || generate_fingerprint(&self.target_dir) != state.fingerprint
    {
      return Ok(None);
    }
    fs::rename(&self.target_dir, self.to_cache_path(&key))?;
    Ok(Some(key))
  }

  /// Move node_modules back from the cache directory, and return whether it's done.
  pub fn restore(&self, key: &Hash) -> Result<bool> {
    let cache = self.to_cache_path(key);
    if self.target_dir.exists() || self.target_dir.is_symlink() || !cache.is_dir() {
      return Ok(false);
    }
    fs::rename(cache, &self.target_dir)?;
    self.save(key)?;
    Ok(true)
  }

  /// Mark that node_modules is going to be changed.
  /// The key is left as a failed one if the installation is interrupted.
  pub fn begin_install(&self, key: &Hash) -> Result<()> {
    self.update(|state| {
      state.current_hash_key = None;
      state.fingerprint = None;
      state.failed_hash_key = Some(key.clone());
      // the next error is of another installation even if the message is the same
      state.last_error = None;
    })
  }

  /// Clean up after a failed installation, putting the shelved node_modules back if any
  pub fn abort_install(&self, key: &Hash, shelved: Option<&Hash>) -> Result<()> {
    if let Some(shelved) = shelved {
      // what's left here was created by the failed installation
      if self.target_dir.exists() {
        fs::remove_dir_all(&self.target_dir)?;
      }
      self.restore(shelved)?;
    }
    self.update(|state| state.failed_hash_key = Some(key.clone()))
  }

  /// Record that the dependencies of `key` are installed in node_modules
  pub fn save(&self, key: &Hash) -> Result<()> {
    let now = SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .map(|d| d.as_secs())
      .unwrap_or_default();
    let fingerprint = generate_fingerprint(&self.target_dir);
    let expired = self.update(|state| {
      if let Some(previous) = &state.current_hash_key {
        if let Some(meta) = state.caches.get_mut(previous) {
          meta.last_used_at = now;
        }
      }
      state.current_hash_key = Some(key.clone());
      state.fingerprint = fingerprint;
      state.failed_hash_key = None;
      state.last_error = None;
      state
        .caches
        .insert(key.clone(), CacheMeta { last_used_at: now });
      let expired = state
        .caches
        .iter()
        .filter(|(k, _)| *k != key)
        .sorted_by_key(|(_, meta)| std::cmp::Reverse(meta.last_used_at))
        .skip(MAX_CACHES - 1)
        .map(|(k, _)| k.clone())
        .collect_vec();
      state.caches.retain(|k, _| !expired.contains(k));
      state
        .aliases
        .retain(|k, installed| k != key && !expired.contains(installed));
      expired
    })?;
    // `key` is in use now, so the cache for it is outdated if exists
    self.remove_caches(expired.iter().chain([key]))
  }

  pub fn set_last_error(&self, message: String) -> Result<()> {
    self.update(|state| state.last_error = Some(message))
  }

  pub fn clear_errors(&self) -> Result<()> {
    self.update(|state| {
      state.failed_hash_key = None;
      state.last_error = None;
    })
  }

  /// Remove all caches of the project. node_modules in the project is left as is.
  pub fn clear(&self) -> Result<()> {
    let caches = self.cache_dir.join(self.id.to_string());
    if caches.is_dir() {
      fs::remove_dir_all(caches)?;
    }
    self.update(|state| *state = MetadataContents::default())
  }

  fn remove_caches<'a>(&self, keys: impl Iterator<Item = &'a Hash>) -> Result<()> {
    for key in keys {
      let cache = self.to_cache_path(key);
      if cache.is_dir() {
        fs::remove_dir_all(cache)?;
      }
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::fs;

  use tempfile::TempDir;

  fn key(s: &str) -> Hash {
    Hash(s.to_string())
  }

  struct Project {
    _temp_dir: TempDir,
    node_modules: PathBuf,
    cache: Cache,
  }

  impl Project {
    fn new() -> Self {
      let temp_dir = TempDir::new().unwrap();
      let base_dir = temp_dir.path().join("project");
      fs::create_dir_all(&base_dir).unwrap();
      let node_modules = base_dir.join("node_modules");
      let cache = Cache::new(
        &base_dir,
        &node_modules,
        Some(temp_dir.path().join("cache")),
      )
      .unwrap();
      Self {
        _temp_dir: temp_dir,
        node_modules,
        cache,
      }
    }

    fn install(&self, name: &str) {
      fs::create_dir_all(self.node_modules.join(name)).unwrap();
      self.cache.save(&key(name)).unwrap();
    }

    fn is_current(&self, name: &str) -> bool {
      self
        .cache
        .is_current(&self.cache.state().unwrap(), &key(name))
    }
  }

  #[test]
  fn test_resolve_cache_dir() {
    assert_eq!(
      Cache::resolve_cache_dir(None::<PathBuf>).unwrap(),
      dirs::cache_dir().unwrap().join(APP_NAME)
    );
    assert_eq!(
      Cache::resolve_cache_dir(Some("foo")).unwrap(),
      PathBuf::from("foo")
    );
  }

  #[test]
  fn test_shelve_and_restore() {
    let p = Project::new();
    assert_eq!(p.cache.shelve().unwrap(), None);

    p.install("a");
    assert!(p.is_current("a"));
    assert!(!p.is_current("b"));

    assert_eq!(p.cache.shelve().unwrap(), Some(key("a")));
    assert!(!p.node_modules.exists());
    assert!(!p.is_current("a"));
    assert!(!p.cache.restore(&key("b")).unwrap());
    p.install("b");

    assert_eq!(p.cache.shelve().unwrap(), Some(key("b")));
    assert!(p.cache.restore(&key("a")).unwrap());
    assert!(p.is_current("a"));
    assert!(p.node_modules.join("a").is_dir());
    assert!(!p.node_modules.join("b").exists());
  }

  #[test]
  fn test_shelve_modified_by_others() {
    let p = Project::new();
    p.install("a");
    fs::create_dir_all(p.node_modules.join("foo")).unwrap();
    assert_eq!(p.cache.shelve().unwrap(), None);
    assert!(p.node_modules.join("foo").is_dir());
  }

  #[test]
  fn test_abort_install() {
    let p = Project::new();
    p.install("a");
    let shelved = p.cache.shelve().unwrap();
    p.cache.begin_install(&key("b")).unwrap();
    fs::create_dir_all(p.node_modules.join("partial")).unwrap();
    p.cache.abort_install(&key("b"), shelved.as_ref()).unwrap();
    assert!(p.is_current("a"));
    assert!(p.node_modules.join("a").is_dir());
    assert!(!p.node_modules.join("partial").exists());
    assert_eq!(p.cache.state().unwrap().failed_hash_key, Some(key("b")));
  }

  #[test]
  fn test_without_node_modules() {
    let p = Project::new();
    p.cache.save(&key("a")).unwrap();
    assert!(p.is_current("a"));
  }

  #[test]
  fn test_limit_and_clear() {
    let p = Project::new();
    let count = || {
      fs::read_dir(p.cache.cache_dir.join(p.cache.id.to_string()))
        .map(|caches| caches.count())
        .unwrap_or_default()
    };
    for i in 0..MAX_CACHES + 3 {
      p.cache.shelve().unwrap();
      p.install(&i.to_string());
    }
    assert_eq!(p.cache.state().unwrap().caches.len(), MAX_CACHES);
    assert_eq!(count(), MAX_CACHES - 1);

    p.cache.clear().unwrap();
    assert_eq!(count(), 0);
    assert!(p.node_modules.is_dir());
    assert_eq!(p.cache.state().unwrap(), MetadataContents::default());
  }
}
