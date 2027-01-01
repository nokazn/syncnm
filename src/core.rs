use std::{
  env::current_dir,
  io::ErrorKind,
  path::{Path, PathBuf},
};

use anyhow::Result;

use crate::{
  cache::Cache,
  config::Config,
  errors::Error,
  project::{uses_shared_store, Lockfile, PackageManager, ProjectRoot},
  registry::{ProjectConfig, Registry},
  utils::{
    hash::{Hash, Hashable},
    path::{normalize_dir, normalize_removed_dir, to_dir_key},
  },
};

pub const APP_NAME: &str = "syncnm";

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Outcome {
  UpToDate,
  /// node_modules was moved back from the cache
  Restored,
  Installed,
  /// Skipped because the installation of the same dependencies already failed
  Skipped,
  /// Skipped because another process is syncing the project
  Busy,
}

/// Enable the shell hook in the project, and return whether the registration was changed
pub fn enable(base_dir: impl AsRef<Path>, cache_dir: Option<PathBuf>) -> Result<(PathBuf, bool)> {
  let base_dir = normalize_dir(base_dir)?;
  let cache_dir = cache_dir
    .map(crate::utils::path::to_absolute_path)
    .transpose()?;
  let registry = Registry::new()?;
  let previous = registry.find_exact(&base_dir)?;
  if let Some(previous) = &previous {
    if cache_dir.is_none() || previous.cache_dir == cache_dir {
      return Ok((base_dir, false));
    }
  }
  // make sure it's a valid project
  resolve_project(&base_dir)?;
  if let Some(previous) = previous {
    clear_cache(&base_dir, previous);
  }
  registry.add(base_dir.clone(), ProjectConfig { cache_dir })?;
  Ok((base_dir, true))
}

/// Disable the shell hook in the enabled project which contains `dir`, and remove its caches.
/// Return `None` if it's not enabled.
pub fn disable(dir: impl AsRef<Path>) -> Result<Option<PathBuf>> {
  let dir = normalize_removed_dir(dir)?;
  let registry = Registry::new()?;
  let project = if dir.is_dir() {
    registry.find(&dir)?
  } else {
    // a mistyped path must not disable the project around it
    registry.find_exact(&dir)?.map(|config| (dir, config))
  };
  let (base_dir, config) = match project {
    Some(project) => project,
    None => return Ok(None),
  };
  clear_cache(&base_dir, config);
  // the last, so that this can be retried if interrupted
  registry.remove(&base_dir)?;
  Ok(Some(base_dir))
}

/// Failures are only reported, so that the project can be disabled even if the directory is unavailable
fn clear_cache(base_dir: &Path, config: ProjectConfig) {
  let result = Cache::new(base_dir, to_node_modules_dir(base_dir), config.cache_dir)
    .and_then(|cache| cache.lock().and_then(|_lock| cache.clear()));
  if let Err(error) = result {
    log::error!("Failed to remove caches: {error}");
  }
}

/// Sync node_modules of the project
pub fn run(base_dir: impl AsRef<Path>, cache_dir: Option<PathBuf>) -> Result<Outcome> {
  let base_dir = normalize_dir(base_dir)?;
  let cache_dir = match cache_dir {
    Some(cache_dir) => Some(cache_dir),
    None => Registry::new()?
      .find_exact(&base_dir)?
      .and_then(|config| config.cache_dir),
  };
  let cache = Cache::new(&base_dir, to_node_modules_dir(&base_dir), cache_dir)?;
  sync(&base_dir, &cache, false)
}

/// Sync node_modules of the enabled project which contains `dir`.
/// This is called every time the prompt is displayed, so the same error is returned only once.
pub fn run_auto(dir: impl AsRef<Path>) -> Result<Outcome> {
  let dir = dir.as_ref();
  // the current directory of the shell may have been removed by another process
  if dir.is_relative() && current_dir().is_err_and(|error| error.kind() == ErrorKind::NotFound) {
    return Ok(Outcome::UpToDate);
  }
  let dir = normalize_dir(dir)?;
  let (base_dir, config) = match Registry::new()?.find(&dir)? {
    Some(project) => project,
    None => return Ok(Outcome::UpToDate),
  };
  let cache = Cache::new(&base_dir, to_node_modules_dir(&base_dir), config.cache_dir)?;
  sync(&base_dir, &cache, true).or_else(|error| {
    let message = error.to_string();
    if cache.state()?.last_error.as_ref() == Some(&message) {
      return Ok(Outcome::Skipped);
    }
    cache.set_last_error(message)?;
    Err(error)
  })
}

fn sync(base_dir: &Path, cache: &Cache, auto: bool) -> Result<Outcome> {
  let (project_root, lockfile) = resolve_project(base_dir)?;
  let key = cache.resolve_alias(generate_cache_key(
    base_dir,
    lockfile.as_ref(),
    &project_root,
  )?)?;

  let skip = || -> Result<Option<Outcome>> {
    let state = cache.state()?;
    if cache.is_current(&state, &key) {
      if state.has_errors() {
        cache.clear_errors()?;
      }
      Ok(Some(Outcome::UpToDate))
    } else if auto && state.failed_hash_key.as_ref() == Some(&key) {
      Ok(Some(Outcome::Skipped))
    } else {
      Ok(None)
    }
  };

  if let Some(outcome) = skip()? {
    return Ok(outcome);
  }
  let _lock = if auto {
    match cache.try_lock()? {
      Some(lock) => lock,
      None => return Ok(Outcome::Busy),
    }
  } else {
    cache.lock()?
  };
  // another process may have synced before the lock is acquired
  if let Some(outcome) = skip()? {
    return Ok(outcome);
  }

  let config = Config::load()?.cache;
  // node_modules in each workspace isn't cached, so just let the package manager update them
  let use_cache = !project_root.has_workspaces()
    && config.is_enabled(|| !uses_shared_store(project_root.kind, base_dir));
  // called after syncing, because what's going to be restored may be expired
  let prune = || {
    // Caches are kept unless disabled by the settings, because this may be just a temporary state
    // such as a branch with workspaces or another package manager
    let max_generations = if config.is_enabled(|| true) {
      config.max_generations
    } else {
      0
    };
    if let Err(error) = cache.prune(max_generations, config.max_age()) {
      log::warn!("Failed to remove old caches: {error}");
    }
  };
  let shelved = if use_cache {
    // this fails if the cache directory is on another file system
    cache.shelve().unwrap_or_else(|error| {
      log::warn!("Failed to save the current node_modules: {error}");
      None
    })
  } else {
    None
  };
  let restored = use_cache
    && cache.restore(&key).unwrap_or_else(|error| {
      log::warn!("Failed to restore node_modules from the cache: {error}");
      false
    });
  if restored {
    prune();
    return Ok(Outcome::Restored);
  }

  let package_manager: PackageManager = project_root.kind.into();
  eprintln!(
    "{APP_NAME}: running `{} {}` in {}",
    package_manager.executable_name,
    package_manager.install_sub_command,
    base_dir.display()
  );
  // Ctrl-C is also sent to the package manager. Wait for it to exit in order to clean up.
  let _ = ctrlc::set_handler(|| {});
  let result = cache
    .begin_install(&key)
    .and_then(|_| package_manager.execute_install(base_dir));

  // a lockfile may updated after executing install
  let had_lockfile = lockfile.is_some();
  let lockfile = Lockfile::find(base_dir, project_root.kind);
  let key_before = key;
  let key = generate_cache_key(base_dir, lockfile.as_ref(), &project_root)
    // the next check also sees the alias
    .and_then(|key| cache.resolve_alias(key))
    .unwrap_or_else(|_| key_before.clone());
  match result {
    Ok(()) => {
      cache.save(&key)?;
      // Without this, discarding changes of the lockfile would run the installation again.
      // A removed lockfile is an exception, because it should be generated.
      if had_lockfile && key_before != key {
        cache.add_alias(key_before, key)?;
      }
      prune();
      Ok(Outcome::Installed)
    }
    Err(error) => {
      if let Err(error) = cache.abort_install(&key, shelved.as_ref()) {
        log::error!("Failed to clean up after the installation: {error}");
      }
      Err(error)
    }
  }
}

fn resolve_project(base_dir: &Path) -> Result<(ProjectRoot, Option<Lockfile>)> {
  let lockfile = Lockfile::new(base_dir);
  let kind = lockfile.as_ref().map(|l| l.kind).ok();
  let project_root = ProjectRoot::new(base_dir, kind).map_err(|error| {
    // tell the reason why the package manager can't be determined
    match (error.downcast_ref::<Error>(), lockfile) {
      (Some(Error::NoLockfile(_)), Err(lockfile_error)) => lockfile_error,
      _ => error,
    }
  })?;
  let lockfile = Lockfile::find(base_dir, project_root.kind);
  Ok((project_root, lockfile))
}

fn generate_cache_key(
  base_dir: &Path,
  lockfile: Option<&Lockfile>,
  project: &ProjectRoot,
) -> Result<Hash> {
  let lockfile_hash = match lockfile {
    Some(lockfile) => lockfile.generate_hash()?.to_string(),
    None => format!("none_{:?}", project.kind).to_lowercase(),
  };
  let project_hash = project.generate_hash()?;
  let base_dir = to_dir_key(base_dir);
  Ok(Hash(format!(
    "{}-{}-{}",
    lockfile_hash, project_hash, base_dir
  )))
}

fn to_node_modules_dir(base_dir: impl AsRef<Path>) -> PathBuf {
  base_dir.as_ref().join("node_modules")
}

#[cfg(test)]
mod tests {
  use regex::Regex;
  use serial_test::serial;

  use super::*;

  #[serial]
  #[test]
  fn test_generate_cache_key() -> Result<()> {
    let base_dir = PathBuf::from("tests/fixtures/core");
    let (project, lockfile) = resolve_project(&base_dir)?;
    let result = generate_cache_key(&base_dir, lockfile.as_ref(), &project)?;
    let r = Regex::new(
      r"^l3cuczxmteircrzf6dw52asj6vt6opt2-ilchfsie572gsieon7up5cbljysxda5p-[a-z_]+tests_fixtures_core$",
    );
    assert!(r.unwrap().is_match(&result.to_string()));
    Ok(())
  }

  #[serial]
  #[test]
  fn test_resolve_project_multiple_lockfiles() {
    let error = resolve_project(Path::new("tests/fixtures/lockfile/multiple")).unwrap_err();
    assert!(matches!(
      error.downcast::<Error>().unwrap(),
      Error::MultipleLockfiles(_, _)
    ));
  }
}
