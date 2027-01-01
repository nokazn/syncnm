use std::{
  env::current_dir,
  io::ErrorKind,
  path::{Path, PathBuf},
};

use anyhow::Result;

use crate::{
  cache::Cache,
  config::{Config, ProjectSettings},
  confirm::{self, Answer},
  errors::Error,
  project::{uses_shared_store, Lockfile, PackageManager, ProjectRoot},
  registry::{ProjectConfig, Registry},
  utils::{
    hash::{Hash, Hashable},
    path::{normalize_dir, normalize_removed_dir, to_dir_key},
  },
};

pub const APP_NAME: &str = "syncnm";

#[derive(Debug, PartialEq, Clone)]
pub enum Outcome {
  UpToDate,
  /// node_modules was moved back from the cache
  Restored,
  Installed,
  /// Skipped because the installation of the same dependencies already failed or was declined
  Skipped,
  /// The user answered not to install in the directory
  Declined(PathBuf),
  /// Skipped because another process is syncing the project
  Busy,
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Registration {
  Added,
  Updated,
  Unchanged,
}

/// Enable the shell hook in the project. What's not specified in `config` is left as is.
pub fn enable(
  base_dir: impl AsRef<Path>,
  config: ProjectConfig,
) -> Result<(PathBuf, Registration)> {
  let base_dir = normalize_dir(base_dir)?;
  let cache_dir = config
    .cache_dir
    .map(crate::utils::path::to_absolute_path)
    .transpose()?;
  let registry = Registry::new()?;
  let previous = match registry.find_exact(&base_dir)? {
    Some(previous) => previous,
    None => {
      // make sure it's a valid project
      resolve_project(&base_dir)?;
      let settings = config.settings;
      registry.add(
        base_dir.clone(),
        ProjectConfig {
          cache_dir,
          settings,
        },
      )?;
      return Ok((base_dir, Registration::Added));
    }
  };
  let config = ProjectConfig {
    cache_dir: cache_dir.or(previous.cache_dir.clone()),
    settings: config.settings.or(previous.settings.clone()),
  };
  if config == previous {
    return Ok((base_dir, Registration::Unchanged));
  }
  if config.cache_dir != previous.cache_dir {
    clear_cache(&base_dir, previous);
  }
  registry.add(base_dir.clone(), config)?;
  Ok((base_dir, Registration::Updated))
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

#[derive(Debug, PartialEq, Clone, Copy)]
enum Mode {
  Manual,
  /// By the shell hook
  Auto {
    confirmed: bool,
  },
}

#[derive(Debug)]
enum SyncResult {
  Done(Outcome),
  /// The user has to confirm the installation for the key
  Unconfirmed(Hash, PackageManager),
}

/// Sync node_modules of the project
pub fn run(base_dir: impl AsRef<Path>, cache_dir: Option<PathBuf>) -> Result<Outcome> {
  let base_dir = normalize_dir(base_dir)?;
  let config = Registry::new()?.find_exact(&base_dir)?.unwrap_or_default();
  let cache = Cache::new(
    &base_dir,
    to_node_modules_dir(&base_dir),
    cache_dir.or(config.cache_dir),
  )?;
  match sync(&base_dir, &cache, &config.settings, Mode::Manual)? {
    SyncResult::Done(outcome) => Ok(outcome),
    SyncResult::Unconfirmed(..) => unreachable!(),
  }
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
  sync_with_confirmation(&base_dir, &cache, &config.settings).or_else(|error| {
    let message = match error.downcast_ref() {
      // the message is the same for other dependencies, which should be reported again
      Some(Error::NotConfirmable(_, key)) => format!("{error} ({key})"),
      _ => error.to_string(),
    };
    if cache.state()?.last_error.as_ref() == Some(&message) {
      return Ok(Outcome::Skipped);
    }
    cache.set_last_error(message)?;
    Err(error)
  })
}

fn sync_with_confirmation(
  base_dir: &Path,
  cache: &Cache,
  settings: &ProjectSettings,
) -> Result<Outcome> {
  let run = |confirmed| sync(base_dir, cache, settings, Mode::Auto { confirmed });
  let (key, package_manager) = match run(false)? {
    SyncResult::Done(outcome) => return Ok(outcome),
    SyncResult::Unconfirmed(key, package_manager) => (key, package_manager),
  };
  if !confirm::is_available() {
    return Err(Error::NotConfirmable(base_dir.to_path_buf(), key).into());
  }
  // the project isn't locked here, so that other processes don't have to wait for the answer
  let answer = confirm::confirm(&format!(
    "{APP_NAME}: dependencies have changed. Run `{} {}` in {}?",
    package_manager.executable_name,
    package_manager.install_sub_command,
    base_dir.display()
  ))?;
  match answer {
    // dependencies may have changed again or may have been synced by another process
    Answer::Yes => match run(true)? {
      SyncResult::Done(outcome) => Ok(outcome),
      SyncResult::Unconfirmed(..) => unreachable!(),
    },
    Answer::No => {
      cache.decline(&key)?;
      Ok(Outcome::Declined(base_dir.to_path_buf()))
    }
    Answer::Closed => Ok(Outcome::Skipped),
  }
}

fn sync(
  base_dir: &Path,
  cache: &Cache,
  settings: &ProjectSettings,
  mode: Mode,
) -> Result<SyncResult> {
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
    } else if mode == (Mode::Auto { confirmed: false })
      && state.failed_hash_key.as_ref() == Some(&key)
    {
      Ok(Some(Outcome::Skipped))
    } else {
      Ok(None)
    }
  };

  if let Some(outcome) = skip()? {
    return Ok(SyncResult::Done(outcome));
  }
  let _lock = if mode == Mode::Manual {
    cache.lock()?
  } else {
    match cache.try_lock()? {
      Some(lock) => lock,
      None => return Ok(SyncResult::Done(Outcome::Busy)),
    }
  };
  // another process may have synced before the lock is acquired
  if let Some(outcome) = skip()? {
    return Ok(SyncResult::Done(outcome));
  }

  let user_config = Config::load()?;
  let config = user_config.with(settings);
  let package_manager: PackageManager = project_root.kind.into();
  // node_modules in each workspace isn't cached, so just let the package manager update them
  let use_cache = !project_root.has_workspaces()
    && config
      .cache
      .is_enabled(|| !uses_shared_store(project_root.kind, base_dir));
  let needs_confirmation = config.install.confirm && mode == (Mode::Auto { confirmed: false });
  if needs_confirmation && !(use_cache && cache.is_restorable(&key)?) {
    return Ok(SyncResult::Unconfirmed(key, package_manager));
  }
  // called after syncing, because what's going to be restored may be expired
  let prune = || {
    // Caches are kept unless disabled by the settings, because this may be just a temporary state
    // such as a branch with workspaces or another package manager
    let max_generations = if config.cache.is_enabled(|| true) {
      config.cache.max_generations
    } else {
      0
    };
    let result = Registry::new()
      .and_then(|registry| registry.read())
      .and_then(|projects| {
        cache.prune(max_generations, |dir| match projects.get(dir) {
          Some(project) => user_config.with(&project.settings).cache.max_age(),
          None => user_config.cache.max_age(),
        })
      });
    if let Err(error) = result {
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
    return Ok(SyncResult::Done(Outcome::Restored));
  }
  // it was expected to be restored without installing, but that failed
  if needs_confirmation {
    if let Some(shelved) = &shelved {
      if let Err(error) = cache.restore(shelved) {
        log::error!("Failed to put node_modules back: {error}");
      }
    }
    return Ok(SyncResult::Unconfirmed(key, package_manager));
  }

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
      Ok(SyncResult::Done(Outcome::Installed))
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
