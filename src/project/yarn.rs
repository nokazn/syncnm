use std::{
  fs::File,
  io::{BufRead, BufReader},
  path::Path,
};

use crate::utils::glob::NegateSemantics;

use super::package_manager::PackageManagerKind;

/// `None` if negate patterns are ignored as Yarn 1 does, or the version is unknown
pub fn find_negate_semantics(
  base_dir: &Path,
  package_manager: Option<&str>,
) -> Option<NegateSemantics> {
  match package_manager.and_then(parse_major_version) {
    Some(0 | 1) => None,
    Some(2 | 3) => Some(NegateSemantics::Globby),
    Some(4 | 5) => Some(NegateSemantics::FastGlob),
    Some(_) => Some(NegateSemantics::GlobSet),
    None => PackageManagerKind::Yarn
      .to_lockfile_names()
      .iter()
      .find_map(|name| read_lockfile(&base_dir.join(name))),
  }
}

/// `yarn@<major>.<minor>.<patch>`
fn parse_major_version(package_manager: &str) -> Option<u64> {
  package_manager
    .strip_prefix("yarn@")?
    .split('.')
    .next()?
    .parse()
    .ok()
}

/// Yarn 6 generates JSON, and Yarn 2 to 5 generate YAML which starts with `__metadata`
fn read_lockfile(path: &Path) -> Option<NegateSemantics> {
  const YARN_4_LOCKFILE_VERSION: u64 = 8;
  let mut lines = BufReader::new(File::open(path).ok()?)
    .lines()
    .map_while(Result::ok)
    .filter(|line| !line.is_empty() && !line.starts_with('#'));
  match lines.next()?.as_str() {
    "__metadata:" => {
      let version = lines
        .next()?
        .trim()
        .strip_prefix("version: ")?
        .parse::<u64>();
      Some(if version.ok()? < YARN_4_LOCKFILE_VERSION {
        NegateSemantics::Globby
      } else {
        NegateSemantics::FastGlob
      })
    }
    line if line.starts_with('{') => Some(NegateSemantics::GlobSet),
    _ => None,
  }
}

#[cfg(test)]
mod tests {
  use std::fs;

  use tempfile::TempDir;

  use super::*;
  use crate::test_each;

  const YARN_1: &str = "# yarn lockfile v1\n\n\nfoo@^1.0.0:\n  version \"1.0.0\"\n";
  const YARN_3: &str = "# Manual changes might be lost\n\n__metadata:\n  version: 6\n";
  const YARN_4: &str =
    "# Manual changes might be lost\n\n__metadata:\n  version: 8\n  cacheKey: 10c0\n";
  const YARN_6: &str = "{\n  \"__metadata\": {\n    \"version\": 13\n  }\n}\n";

  struct TestCase {
    input: (Option<&'static str>, Option<&'static str>),
    expected: Option<NegateSemantics>,
  }

  fn test_find_negate_semantics_each(case: TestCase) {
    let temp_dir = TempDir::new().unwrap();
    let (package_manager, lockfile) = case.input;
    if let Some(contents) = lockfile {
      fs::write(temp_dir.path().join("yarn.lock"), contents).unwrap();
    }
    assert_eq!(
      find_negate_semantics(temp_dir.path(), package_manager),
      case.expected
    );
  }

  test_each!(
    test_find_negate_semantics,
    test_find_negate_semantics_each,
    "field_1" => TestCase { input: (Some("yarn@1.22.22"), None), expected: None },
    "field_2" => TestCase { input: (Some("yarn@2.4.3"), None), expected: Some(NegateSemantics::Globby) },
    "field_3" => TestCase { input: (Some("yarn@3.8.7"), None), expected: Some(NegateSemantics::Globby) },
    "field_4" => TestCase { input: (Some("yarn@4.19.0+sha224.0"), None), expected: Some(NegateSemantics::FastGlob) },
    "field_6" => TestCase { input: (Some("yarn@6.0.0-rc.25"), None), expected: Some(NegateSemantics::GlobSet) },
    "field_precedes_lockfile" => TestCase { input: (Some("yarn@4.0.0"), Some(YARN_1)), expected: Some(NegateSemantics::FastGlob) },
    "field_1_precedes_lockfile" => TestCase { input: (Some("yarn@1.22.22"), Some(YARN_4)), expected: None },
    "unknown_field" => TestCase { input: (Some("yarn@stable"), Some(YARN_4)), expected: Some(NegateSemantics::FastGlob) },
    "lockfile_1" => TestCase { input: (None, Some(YARN_1)), expected: None },
    "lockfile_3" => TestCase { input: (None, Some(YARN_3)), expected: Some(NegateSemantics::Globby) },
    "lockfile_4" => TestCase { input: (None, Some(YARN_4)), expected: Some(NegateSemantics::FastGlob) },
    "lockfile_6" => TestCase { input: (None, Some(YARN_6)), expected: Some(NegateSemantics::GlobSet) },
    "empty_lockfile" => TestCase { input: (None, Some("")), expected: None },
    "none" => TestCase { input: (None, None), expected: None },
  );
}
