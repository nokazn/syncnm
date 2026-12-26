use std::{
  fs,
  path::{Path, PathBuf},
};

use glob::{glob, MatchOptions, Pattern, PatternError};
use itertools::Itertools;

use crate::errors::Error;
use crate::utils::path::{run_in_base_dir, to_absolute_path};

const NEGATE: char = '!';

pub fn collect(
  base_dir: &PathBuf,
  patterns: Option<Vec<String>>,
  enable_negate: bool,
) -> Vec<PathBuf> {
  let collect = || {
    let mut entries = Vec::<PathBuf>::new();
    for pattern in patterns.iter().flatten().flat_map(|p| expand_braces(p)) {
      if let (Some(matched), negate) = resolve_glob(pattern, enable_negate) {
        if negate {
          entries = entries
            .iter()
            .filter(|entry| !matched.iter().any(|p| entry.starts_with(p)))
            .cloned()
            .collect::<Vec<_>>();
        } else {
          entries.extend(matched);
        }
      }
    }
    let result = entries
      .iter()
      .unique()
      .filter_map(|entry| to_absolute_path(entry).ok())
      .collect::<Vec<_>>();
    result
  };

  run_in_base_dir(base_dir, collect, None)
}

fn resolve_glob(pattern: String, enable_negate: bool) -> (Option<Vec<PathBuf>>, bool) {
  let (pattern, negate) = parse_negate(pattern, enable_negate);
  if pattern.contains("**") {
    return match walk(&pattern) {
      Ok(entries) => (Some(entries), negate),
      Err(error) => {
        Error::InvalidGlobPattern(error.msg).log_warn(None);
        (None, negate)
      }
    };
  }
  match glob(&pattern) {
    Ok(entries) => {
      let entries = entries
        .filter_map(|entry| {
          if let Err(error) = &entry {
            Error::NotAccessible(error.path().to_path_buf())
              .log_debug(error)
              .log_warn(None);
          }
          entry.ok()
        })
        .collect::<Vec<_>>();
      (Some(entries), negate)
    }
    Err(error) => {
      Error::InvalidGlobPattern(error.msg).log_warn(None);
      (None, negate)
    }
  }
}

/// Expand `{a,b}`, which isn't supported by the glob crate
fn expand_braces(pattern: &str) -> Vec<String> {
  let mut depth = 0;
  let mut start = 0;
  let mut separators = Vec::<usize>::new();
  for (i, char) in pattern.char_indices() {
    match char {
      '{' => {
        if depth == 0 {
          start = i;
          separators = vec![i];
        }
        depth += 1;
      }
      ',' if depth == 1 => separators.push(i),
      '}' if depth == 1 && separators.len() > 1 => {
        separators.push(i);
        return separators
          .windows(2)
          .flat_map(|range| {
            let alternative = &pattern[range[0] + 1..range[1]];
            expand_braces(&format!(
              "{}{}{}",
              &pattern[..start],
              alternative,
              &pattern[i + 1..]
            ))
          })
          .collect();
      }
      '}' if depth > 0 => depth -= 1,
      _ => {}
    }
  }
  vec![pattern.to_string()]
}

/// Same as `glob` except that this doesn't enter node_modules, which can have a huge number of directories
fn walk(pattern: &str) -> Result<Vec<PathBuf>, PatternError> {
  let pattern = pattern.trim_start_matches("./").trim_end_matches('/');
  // the parent directory of the first component which has a special character
  let base = pattern
    .find(['*', '?', '['])
    .and_then(|i| pattern[..i].rfind('/'))
    .map(|i| &pattern[..=i])
    .unwrap_or_default();
  let pattern = Pattern::new(pattern)?;
  let options = MatchOptions {
    require_literal_separator: true,
    ..MatchOptions::new()
  };

  let mut matched = Vec::<PathBuf>::new();
  let mut dirs = vec![PathBuf::from(base)];
  while let Some(dir) = dirs.pop() {
    let target = if dir.as_os_str().is_empty() {
      Path::new(".")
    } else {
      &dir
    };
    for entry in fs::read_dir(target).into_iter().flatten().flatten() {
      let path = dir.join(entry.file_name());
      if pattern.matches_path_with(&path, options) {
        matched.push(path.clone());
      }
      if entry.file_type().is_ok_and(|t| t.is_dir()) && entry.file_name() != "node_modules" {
        dirs.push(path);
      }
    }
  }
  matched.sort();
  Ok(matched)
}

/// npm CLI [uses mimimatch](https://github.com/npm/cli/blob/latest/lib/workspaces/get-workspaces.js) for glob pattern matching, and supports "negates" patterns.
/// See minimatch"s [docs](https://github.com/isaacs/minimatch?tab=readme-ov-file#nonegate) and [implementation](https://github.com/isaacs/minimatch/blob/ef8f2672bdbbf6a632ea815636659fb31b5169aa/src/index.ts#L736-L750) for details.
fn parse_negate(pattern: String, enable_negate: bool) -> (String, bool) {
  if !enable_negate {
    return (pattern, false);
  }
  let (mut negate, mut counts) = (false, 0);
  for char in pattern.chars() {
    if char != NEGATE {
      break;
    }
    negate = !negate;
    counts += 1;
  }
  (pattern[counts..].to_string(), negate)
}

#[cfg(test)]
mod tests {
  use crate::{test_each, test_each_serial};

  use super::*;
  use std::fs::File;
  use std::path::PathBuf;
  use std::{fs, vec};
  use tempfile::TempDir;

  struct CollectTestCase {
    input: (Vec<&'static str>, bool),
    file_system: Vec<PathBuf>,
    expected: Vec<PathBuf>,
  }

  fn test_collect_each(case: &CollectTestCase) {
    let tmp_dir = TempDir::new().unwrap();
    case.file_system.iter().for_each(|path| {
      fs::create_dir_all(&tmp_dir.path().join(path.parent().unwrap())).unwrap();
      File::create(&tmp_dir.path().join(path)).unwrap();
    });

    assert_eq!(
      collect(
        &tmp_dir.as_ref().to_path_buf(),
        Some(
          case
            .input
            .clone()
            .0
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
        ),
        case.input.1
      )
      .iter()
      .map(|p| p.canonicalize().unwrap())
      .collect::<Vec<_>>(),
      case
        .expected
        .iter()
        .map(|path| tmp_dir.path().join(path).canonicalize().unwrap())
        .collect::<Vec<_>>()
    );
    tmp_dir.close().unwrap();
  }

  test_each_serial! {
    test_collect,
    test_collect_each,
    0 => &CollectTestCase {
      input: (vec!["foo"], true),
      file_system: vec![PathBuf::from("./foo")],
      expected: vec![PathBuf::from("./foo")],
    },
    1 => &CollectTestCase {
      input: (vec!["bar"], true),
      file_system: vec![PathBuf::from("./foo")],
      expected: vec![],
    },
    2 => &CollectTestCase {
      input: (vec!["f*"], true),
      file_system: vec![PathBuf::from("./foo")],
      expected: vec![PathBuf::from("./foo")],
    },
    3 => &CollectTestCase {
      input: (vec!["*fo*"], true),
      file_system: vec![PathBuf::from("./foo")],
      expected: vec![PathBuf::from("./foo")],
    },
    4 => &CollectTestCase {
      input: (vec!["**/foo"], true),
      file_system: vec![PathBuf::from("./foo")],
      expected: vec![PathBuf::from("./foo")],
    },
    5 => &CollectTestCase {
      input: (vec!["**/baz"], true),
      file_system: vec![PathBuf::from("./foo/bar/baz/qux")],
      expected: vec![PathBuf::from("./foo/bar/baz/")],
    },
    6 => &CollectTestCase {
      input: (vec!["**/bar"], true),
      file_system: vec![PathBuf::from("./foo/bar")],
      expected: vec![PathBuf::from("./foo/bar")],
    },
    7 => &CollectTestCase {
      input: (vec!["foo", "!foo"], true),
      file_system: vec![PathBuf::from("./foo/bar")],
      expected: vec![],
    },
    8 => &CollectTestCase {
      input: (vec!["!foo", "foo"], true),
      file_system: vec![PathBuf::from("./foo/bar")],
      expected: vec![PathBuf::from("./foo/")],
    },
    9 => &CollectTestCase {
      input: (
        vec!["foo", "!foo", "bar"],
        true,
      ),
      file_system: vec![PathBuf::from("./foo"), PathBuf::from("./bar")],
      expected: vec![PathBuf::from("./bar")],
    },
    10 => &CollectTestCase {
      input: (
        vec!["!foo", "foo", "bar"],
        true,
      ),
      file_system: vec![PathBuf::from("./foo"), PathBuf::from("./bar")],
      expected: vec![PathBuf::from("./foo"), PathBuf::from("./bar")],
    },
    "ignore_node_modules" => &CollectTestCase {
      input: (vec!["./packages/**"], true),
      file_system: vec![
        PathBuf::from("./packages/a/b/c"),
        PathBuf::from("./packages/a/node_modules/d/e"),
        PathBuf::from("./other/f"),
      ],
      expected: vec![
        PathBuf::from("./packages/a"),
        PathBuf::from("./packages/a/b"),
        PathBuf::from("./packages/a/b/c"),
        PathBuf::from("./packages/a/node_modules"),
      ],
    },
    11 => &CollectTestCase {
      input: (
        vec![
          "foo",
          "!foo",
          "bar",
          "!bar",
        ],
        true,
      ),
      file_system: vec![PathBuf::from("./foo"),PathBuf::from("./bar")],
      expected: vec![],
    },
  }

  struct ExpandBracesTestCase {
    input: &'static str,
    expected: Vec<&'static str>,
  }

  test_each!(
    test_expand_braces,
    |case: ExpandBracesTestCase| assert_eq!(expand_braces(case.input), case.expected),
    "none" => ExpandBracesTestCase { input: "packages/*", expected: vec!["packages/*"], },
    "single" => ExpandBracesTestCase { input: "!{a,b}/*", expected: vec!["!a/*", "!b/*"], },
    "multiple" => ExpandBracesTestCase {
      input: "{a,b}/{c,d}",
      expected: vec!["a/c", "a/d", "b/c", "b/d"],
    },
    "nested" => ExpandBracesTestCase { input: "a{b,{c,d}}", expected: vec!["ab", "ac", "ad"], },
    "no_alternatives" => ExpandBracesTestCase { input: "{a}/{", expected: vec!["{a}/{"], },
  );

  struct ParseNegateTestCase {
    input: (&'static str, bool),
    expected: (&'static str, bool),
  }

  fn test_parse_negate_each(case: &ParseNegateTestCase) {
    use super::*;

    assert_eq!(
      parse_negate(case.input.0.to_string(), case.input.1),
      (case.expected.0.to_string(), case.expected.1)
    );
  }

  test_each!(
    test_parse_negate,
    test_parse_negate_each,
    0 => &ParseNegateTestCase {
      input: ("foo", true),
      expected: ("foo", false),
    },
    1 => &ParseNegateTestCase {
      input: ("!foo", true),
      expected: ("foo", true),
    },
    2 => &ParseNegateTestCase {
      input: ("!!foo", true),
      expected: ("foo", false),
    },
    3 => &ParseNegateTestCase {
      input: ("!!!foo", true),
      expected: ("foo", true),
    },
    4 => &ParseNegateTestCase {
      input: ("foo!bar", true),
      expected: ("foo!bar", false),
    },
    5 => &ParseNegateTestCase {
      input: ("foo!!!!!!!!!!bar", true),
      expected: ("foo!!!!!!!!!!bar", false),
    },
  );
}
