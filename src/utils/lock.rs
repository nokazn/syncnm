use std::{
  fs::{File, OpenOptions},
  path::Path,
};

use anyhow::Result;
use fs2::FileExt;

use crate::errors::to_error;

/// An advisory lock between processes, which is released on drop (or when the process dies)
#[derive(Debug)]
pub struct FileLock {
  _file: File,
}

impl FileLock {
  fn open(path: impl AsRef<Path>) -> Result<File> {
    OpenOptions::new()
      .create(true)
      .truncate(false)
      .write(true)
      .open(path)
      .map_err(to_error)
  }

  pub fn wait(path: impl AsRef<Path>) -> Result<Self> {
    let file = Self::open(path)?;
    file.lock_exclusive().map_err(to_error)?;
    Ok(Self { _file: file })
  }

  /// Return `None` if another process has the lock
  pub fn try_acquire(path: impl AsRef<Path>) -> Result<Option<Self>> {
    let file = Self::open(path)?;
    match file.try_lock_exclusive() {
      Ok(()) => Ok(Some(Self { _file: file })),
      Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => Ok(None),
      Err(error) => Err(to_error(error)),
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use tempfile::TempDir;

  #[test]
  fn test_try_acquire() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("lock");
    let lock = FileLock::wait(&path).unwrap();
    assert!(FileLock::try_acquire(&path).unwrap().is_none());
    drop(lock);
    assert!(FileLock::try_acquire(&path).unwrap().is_some());
  }
}
