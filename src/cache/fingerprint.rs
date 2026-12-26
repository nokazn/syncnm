use std::{fs, path::Path, time::UNIX_EPOCH};

use anyhow::Result;
use itertools::Itertools;

use crate::utils::hash::{Hash, Hashable};

/// Files which package managers update whenever they change node_modules
const INSTALL_STATES: [&str; 5] = [
  ".package-lock.json", // npm
  ".yarn-integrity",    // yarn (classic)
  ".yarn-state.yml",    // yarn (berry)
  ".modules.yaml",      // pnpm
  ".pnpm/lock.yaml",    // pnpm
];

struct Fingerprint(String);

impl Hashable for Fingerprint {
  fn to_hash_target(&self) -> Result<impl AsRef<[u8]>> {
    Ok(&self.0)
  }
}

/// Identify the state of node_modules to know whether someone other than syncnm changed it.
/// Return `None` if it doesn't exist.
pub fn generate_fingerprint(node_modules_dir: impl AsRef<Path>) -> Option<Hash> {
  let dir = node_modules_dir.as_ref();
  if !dir.is_dir() {
    return None;
  }
  let states = INSTALL_STATES
    .iter()
    .filter_map(|name| describe(dir, name))
    .collect_vec();
  let entries = if states.is_empty() {
    // Bun doesn't leave any install states, so see installed packages instead
    fs::read_dir(dir)
      .ok()?
      .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
      .filter(|name| !name.starts_with('.'))
      .sorted()
      .filter_map(|name| describe(dir, &name))
      .collect_vec()
  } else {
    states
  };
  Fingerprint(entries.join("\n")).generate_hash().ok()
}

fn describe(dir: &Path, name: &str) -> Option<String> {
  let metadata = fs::symlink_metadata(dir.join(name)).ok()?;
  let modified_at = metadata
    .modified()
    .ok()?
    .duration_since(UNIX_EPOCH)
    .ok()?
    .as_nanos();
  Some(format!("{}:{}:{}", name, modified_at, metadata.len()))
}

#[cfg(test)]
mod tests {
  use super::*;
  use tempfile::TempDir;

  #[test]
  fn test_generate_fingerprint() {
    let temp_dir = TempDir::new().unwrap();
    let dir = temp_dir.path().join("node_modules");
    assert_eq!(generate_fingerprint(&dir), None);

    // without install states
    fs::create_dir_all(dir.join("a")).unwrap();
    let only_a = generate_fingerprint(&dir);
    assert!(only_a.is_some());
    fs::create_dir_all(dir.join(".cache")).unwrap();
    assert_eq!(generate_fingerprint(&dir), only_a);
    fs::create_dir_all(dir.join("b")).unwrap();
    assert_ne!(generate_fingerprint(&dir), only_a);

    // with install states
    fs::write(dir.join(".package-lock.json"), "{}").unwrap();
    let npm = generate_fingerprint(&dir);
    fs::create_dir_all(dir.join("c")).unwrap();
    assert_eq!(generate_fingerprint(&dir), npm);
    fs::write(dir.join(".package-lock.json"), "{ }").unwrap();
    assert_ne!(generate_fingerprint(&dir), npm);
  }
}
