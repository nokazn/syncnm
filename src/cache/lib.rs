use std::cmp::Reverse;
use std::path::{Path, PathBuf};
use std::time::Duration;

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
    let key = match self.find_shelvable()? {
      Some(key) => key,
      None => return Ok(None),
    };
    self.update(|state| {
      state.caches.insert(key.clone(), CacheMeta::now());
    })?;
    fs::rename(&self.target_dir, self.to_cache_path(&key))?;
    Ok(Some(key))
  }

  fn find_shelvable(&self) -> Result<Option<Hash>> {
    let state = self.state()?;
    let is_shelvable = state.fingerprint.is_some()
      && !self.target_dir.is_symlink()
      && generate_fingerprint(&self.target_dir) == state.fingerprint;
    Ok(state.current_hash_key.filter(|_| is_shelvable))
  }

  /// Whether `restore` is expected to succeed after `shelve`
  pub fn is_restorable(&self, key: &Hash) -> Result<bool> {
    let exists = self.target_dir.exists() || self.target_dir.is_symlink();
    Ok(self.to_cache_path(key).is_dir() && (!exists || self.find_shelvable()?.is_some()))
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
    let fingerprint = generate_fingerprint(&self.target_dir);
    self.update(|state| {
      state.current_hash_key = Some(key.clone());
      state.fingerprint = fingerprint;
      state.failed_hash_key = None;
      state.last_error = None;
      state.caches.insert(key.clone(), CacheMeta::now());
      state.aliases.remove(key);
    })?;
    // `key` is in use now, so the cache for it is outdated if exists
    self.remove_cache(key)
  }

  /// Remove caches of the project except for the latest `max_generations`,
  /// and those of all projects which haven't been used for the time returned from `to_max_age`
  pub fn prune(
    &self,
    max_generations: usize,
    to_max_age: impl Fn(&Path) -> Duration,
  ) -> Result<()> {
    // a failure in a project shouldn't prevent the others from being pruned
    let mut result = self.remove_old_caches(max_generations, to_max_age(&self.base_dir));
    for other in self.find_others_with_old_caches(&to_max_age)? {
      result = result.and(other.try_remove_expired_caches(to_max_age(&other.base_dir)));
    }
    result
  }

  fn try_remove_expired_caches(&self, max_age: Duration) -> Result<()> {
    // the project may be restoring one of them now
    match self.try_lock()? {
      Some(_lock) => self.remove_old_caches(usize::MAX, max_age),
      None => Ok(()),
    }
  }

  fn find_others_with_old_caches(
    &self,
    to_max_age: impl Fn(&Path) -> Duration,
  ) -> Result<Vec<Self>> {
    Metadata::new(&self.cache_dir)?
      .contents
      .into_iter()
      .map(|(base_dir, state)| (PathBuf::from(base_dir), state))
      .filter(|(base_dir, state)| {
        let max_age = to_max_age(base_dir);
        *base_dir != self.base_dir
          && state.caches.iter().any(|(key, meta)| {
            state.current_hash_key.as_ref() != Some(key) && meta.is_older_than(max_age)
          })
      })
      .map(|(base_dir, _)| {
        Ok(Self {
          id: ProjectId(&base_dir).generate_hash()?,
          target_dir: self.target_dir.clone(),
          cache_dir: self.cache_dir.clone(),
          base_dir,
        })
      })
      .collect()
  }

  fn remove_old_caches(&self, max_generations: usize, max_age: Duration) -> Result<()> {
    let state = self.state()?;
    let is_current = |key: &Hash| state.current_hash_key.as_ref() == Some(key);
    let kept = state
      .caches
      .iter()
      .filter(|(key, _)| !is_current(key))
      // node_modules isn't moved here if it was changed by hand
      .filter(|(key, meta)| !meta.is_older_than(max_age) && self.to_cache_path(key).is_dir())
      .sorted_by_key(|(_, meta)| Reverse(meta.last_used_at))
      .take(max_generations)
      .map(|(key, _)| key)
      .collect_vec();
    let is_kept = |key: &Hash| is_current(key) || kept.contains(&key);
    if state.caches.keys().all(is_kept) {
      return Ok(());
    }
    // Directories are removed first. Otherwise nothing would refer to those left by an interruption.
    for key in state.caches.keys().filter(|key| !is_kept(key)) {
      self.remove_cache(key)?;
    }
    self.update(|new_state| {
      new_state.caches.retain(|key, _| is_kept(key));
      new_state.aliases.retain(|_, installed| is_kept(installed));
    })
  }

  /// Don't install the dependencies of `key` automatically
  pub fn decline(&self, key: &Hash) -> Result<()> {
    self.update(|state| state.failed_hash_key = Some(key.clone()))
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
    Self::remove_dir(&self.cache_dir.join(self.id.to_string()))?;
    self.update(|state| *state = MetadataContents::default())
  }

  fn remove_cache(&self, key: &Hash) -> Result<()> {
    Self::remove_dir(&self.to_cache_path(key))
  }

  /// Rename the directory before removing it, so that a partially removed one is never restored
  /// even if this is interrupted. What's left then is removed by the next call.
  fn remove_dir(dir: &Path) -> Result<()> {
    let removing = Self::to_removing_path(dir);
    // renaming fails if the destination isn't empty
    if removing.is_dir() {
      fs::remove_dir_all(&removing)?;
    }
    if dir.is_dir() {
      fs::rename(dir, &removing)?;
      fs::remove_dir_all(removing)?;
    }
    Ok(())
  }

  fn to_removing_path(dir: &Path) -> PathBuf {
    let mut path = dir.as_os_str().to_os_string();
    path.push("~");
    path.into()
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

    assert!(p.cache.is_restorable(&key("b")).unwrap());
    assert!(!p.cache.is_restorable(&key("c")).unwrap());
    fs::create_dir_all(p.node_modules.join("foo")).unwrap();
    assert!(!p.cache.is_restorable(&key("b")).unwrap());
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

  const DAY: Duration = Duration::from_secs(24 * 60 * 60);

  impl Project {
    fn switch(&self, name: &str) {
      self.cache.shelve().unwrap();
      self.install(name);
    }

    /// Names of caches, excluding the one in use
    fn caches(&self) -> Vec<String> {
      let dir = self.cache.cache_dir.join(self.cache.id.to_string());
      fs::read_dir(dir)
        .map(|caches| {
          caches
            .map(|cache| cache.unwrap().file_name().into_string().unwrap())
            .sorted()
            .collect_vec()
        })
        .unwrap_or_default()
    }

    fn set_age(&self, name: &str, age: Duration) {
      self
        .cache
        .update(|state| {
          state.caches.get_mut(&key(name)).unwrap().last_used_at =
            CacheMeta::now().last_used_at - age.as_secs();
        })
        .unwrap();
    }
  }

  #[test]
  fn test_prune_by_generations() {
    let p = Project::new();
    for (i, name) in ["a", "b", "c", "d"].iter().enumerate() {
      p.switch(name);
      if i > 0 {
        let previous = ["a", "b", "c"][i - 1];
        p.set_age(previous, DAY * (10 - i as u32));
      }
    }
    // the one in use isn't counted
    p.cache.prune(3, |_| DAY * 30).unwrap();
    assert_eq!(p.caches(), ["a", "b", "c"]);
    p.cache.prune(2, |_| DAY * 30).unwrap();
    assert_eq!(p.caches(), ["b", "c"]);
    assert_eq!(p.cache.state().unwrap().caches.len(), 3);
    p.cache.prune(0, |_| DAY * 30).unwrap();
    assert!(p.caches().is_empty());
    assert!(p.is_current("d"));
  }

  #[test]
  fn test_prune_ignores_generations_without_caches() {
    let p = Project::new();
    p.switch("a");
    p.switch("b");
    // changed by hand, so "b" isn't moved to the cache
    fs::create_dir_all(p.node_modules.join("foo")).unwrap();
    p.switch("c");
    p.cache.prune(1, |_| DAY * 30).unwrap();
    assert_eq!(p.caches(), ["a"]);
  }

  #[test]
  fn test_prune_by_age() {
    let p = Project::new();
    p.switch("a");
    // the age is counted from when it was last used, not from when it was installed
    p.set_age("a", DAY * 31);
    p.switch("b");
    p.cache.prune(5, |_| DAY * 30).unwrap();
    assert_eq!(p.caches(), ["a"]);

    p.set_age("a", DAY * 29);
    p.set_age("b", DAY * 31);
    p.cache.prune(5, |_| DAY * 30).unwrap();
    assert_eq!(p.caches(), ["a"]);
    p.set_age("a", DAY * 31);
    p.cache.prune(5, |_| DAY * 30).unwrap();
    assert!(p.caches().is_empty());
    assert!(p.is_current("b"));
  }

  #[test]
  fn test_prune_other_projects() {
    let p = Project::new();
    let other = Project {
      _temp_dir: TempDir::new().unwrap(),
      node_modules: p.node_modules.with_file_name("other_node_modules"),
      cache: Cache::new(
        p.cache.base_dir.with_file_name("other"),
        p.node_modules.with_file_name("other_node_modules"),
        Some(&p.cache.cache_dir),
      )
      .unwrap(),
    };
    for name in ["a", "b", "c"] {
      other.switch(name);
    }
    other.set_age("a", DAY * 31);
    p.install("a");
    // the limit for the other project is used
    let other_dir = other.cache.base_dir.clone();
    p.cache
      .prune(0, |dir| DAY * if dir == other_dir { 60 } else { 30 })
      .unwrap();
    assert_eq!(other.caches(), ["a", "b"]);
    // the limit of generations isn't applied to others
    p.cache.prune(0, |_| DAY * 30).unwrap();
    assert_eq!(other.caches(), ["b"]);
    assert!(other.is_current("c"));
  }

  #[test]
  fn test_prune_after_interrupted_removal() {
    let p = Project::new();
    p.switch("a");
    p.switch("b");
    let cache = p.cache.to_cache_path(&key("a"));
    fs::rename(&cache, Cache::to_removing_path(&cache)).unwrap();

    fs::rename(&p.node_modules, p.node_modules.with_file_name("moved")).unwrap();
    assert!(!p.cache.restore(&key("a")).unwrap());
    p.cache.prune(5, |_| DAY * 30).unwrap();
    assert!(p.caches().is_empty());

    // what's left doesn't prevent a new cache of the same key from being removed
    let removing = Cache::to_removing_path(&cache);
    for dir in [&cache, &removing] {
      fs::create_dir_all(dir.join("foo")).unwrap();
    }
    p.cache.remove_cache(&key("a")).unwrap();
    assert!(p.caches().is_empty());
  }

  #[test]
  fn test_prune_others_after_failure() {
    let p = Project::new();
    let other = Cache::new(
      p.cache.base_dir.with_file_name("other"),
      p.node_modules.with_file_name("other_node_modules"),
      Some(&p.cache.cache_dir),
    )
    .unwrap();
    let old = CacheMeta { last_used_at: 0 };
    fs::create_dir_all(other.to_cache_path(&key("a"))).unwrap();
    other
      .update(|state| state.caches.insert(key("a"), old.clone()))
      .unwrap();

    let cache = p.cache.to_cache_path(&key("a"));
    fs::create_dir_all(&cache).unwrap();
    // a file at the destination makes the removal fail
    #[cfg(not(windows))]
    fs::write(Cache::to_removing_path(&cache), "").unwrap();
    // Windows replaces the file, but never moves a directory which has a file in use
    #[cfg(windows)]
    let _file = {
      use std::os::windows::fs::OpenOptionsExt;
      fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(cache.join("in_use"))
        .unwrap()
    };
    p.cache
      .update(|state| state.caches.insert(key("a"), old))
      .unwrap();

    assert!(p.cache.prune(5, |_| DAY * 30).is_err());
    assert!(!other.to_cache_path(&key("a")).exists());
  }

  #[test]
  fn test_clear() {
    let p = Project::new();
    p.switch("a");
    p.switch("b");
    assert_eq!(p.caches(), ["a"]);
    p.cache.clear().unwrap();
    assert!(p.caches().is_empty());
    assert!(p.node_modules.is_dir());
    assert_eq!(p.cache.state().unwrap(), MetadataContents::default());
  }
}
