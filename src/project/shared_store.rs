use std::{env, fs, path::Path};

use serde::Deserialize;

use super::package_manager::PackageManagerKind;

const YARN_RC_NAME: &str = ".yarnrc.yml";
const YARN_NODE_LINKER_ENV: &str = "YARN_NODE_LINKER";
const YARN_PNPM_LINKER: &str = "pnpm";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct YarnRc {
  node_linker: Option<String>,
}

/// Whether files in node_modules are links to (or clones of) those in a store shared by all projects.
/// If so, installing again is fast and hardly uses the disk.
pub fn uses_shared_store(kind: PackageManagerKind, base_dir: &Path) -> bool {
  match kind {
    // `install-strategy=linked` of npm also copies files into each project
    PackageManagerKind::Npm => false,
    PackageManagerKind::Yarn => {
      find_yarn_linker(base_dir, env::var(YARN_NODE_LINKER_ENV).ok()).as_deref()
        == Some(YARN_PNPM_LINKER)
    }
    PackageManagerKind::Pnpm => true,
    // regardless of `linker`
    PackageManagerKind::Bun => true,
  }
}

/// The nearest setting takes precedence, and the one in the home directory is the last
fn find_yarn_linker(base_dir: &Path, env: Option<String>) -> Option<String> {
  env.or_else(|| {
    base_dir
      .ancestors()
      .map(Path::to_path_buf)
      .chain(dirs::home_dir())
      .find_map(|dir| {
        let contents = fs::read_to_string(dir.join(YARN_RC_NAME)).ok()?;
        serde_yaml::from_str::<YarnRc>(&contents).ok()?.node_linker
      })
  })
}

#[cfg(test)]
mod tests {
  use super::*;
  use tempfile::TempDir;

  #[test]
  fn test_find_yarn_linker() {
    let temp_dir = TempDir::new().unwrap();
    let parent = temp_dir.path();
    let base_dir = parent.join("project");
    fs::create_dir(&base_dir).unwrap();
    let find = |env: Option<&str>| find_yarn_linker(&base_dir, env.map(String::from));

    fs::write(parent.join(YARN_RC_NAME), "nodeLinker: pnpm\n").unwrap();
    assert_eq!(find(None).as_deref(), Some("pnpm"));

    // the setting of the parent is inherited
    fs::write(base_dir.join(YARN_RC_NAME), "enableTelemetry: false\n").unwrap();
    assert_eq!(find(None).as_deref(), Some("pnpm"));

    fs::write(base_dir.join(YARN_RC_NAME), "nodeLinker: node-modules\n").unwrap();
    assert_eq!(find(None).as_deref(), Some("node-modules"));
    assert_eq!(find(Some("pnpm")).as_deref(), Some("pnpm"));
  }
}
