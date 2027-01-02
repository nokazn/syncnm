use std::{
  fs,
  path::{is_separator, Component, Path, PathBuf},
};

use glob::{glob, MatchOptions, Pattern, PatternError};
use itertools::Itertools;

use crate::errors::Error;
use crate::utils::path::{run_in_base_dir, to_absolute_path};

const NEGATE: char = '!';

const MATCH_OPTIONS: MatchOptions = MatchOptions {
  case_sensitive: true,
  require_literal_separator: true,
  require_literal_leading_dot: false,
};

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

/// Negate patterns apply to entries matched by any other glob regardless of the order, but never to ones listed by the exact path.
/// - [NegatedWorkspaces | bun](https://github.com/oven-sh/bun/blob/bun-v1.4.5/src/install/PackageManager/workspace_selection.rs)
pub fn collect_with_unordered_negate(
  base_dir: &PathBuf,
  patterns: Option<Vec<String>>,
) -> Vec<PathBuf> {
  let (negated, included): (Vec<_>, Vec<_>) = patterns
    .into_iter()
    .flatten()
    .map(|raw| {
      let is_glob = raw.starts_with(NEGATE) || raw.contains(['*', '?', '[', '{']);
      let (pattern, negate) = parse_negate(raw, true);
      (pattern, negate, is_glob)
    })
    .partition(|(_, negate, _)| *negate);
  let exclusions = negated
    .iter()
    .flat_map(|(pattern, ..)| to_exclusions(pattern, true))
    .collect::<Vec<_>>();
  let is_excluded = |entry: &Path| {
    let entry = normalize(entry);
    exclusions
      .iter()
      .any(|exclusion| exclusion.matches_path_with(&entry, MATCH_OPTIONS))
  };

  let collect = || {
    included
      .iter()
      .flat_map(|(pattern, _, is_glob)| {
        expand_braces(pattern)
          .into_iter()
          .filter_map(|pattern| resolve_glob(pattern, false).0)
          .flatten()
          .filter(move |entry| !is_glob || !is_excluded(entry))
      })
      .filter_map(|entry| to_absolute_path(entry).ok())
      .unique()
      .collect::<Vec<_>>()
  };

  run_in_base_dir(base_dir, collect, None)
}

/// How negate patterns work, which differs by the library used by each version of Yarn
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NegateSemantics {
  /// Yarn 2 and 3: apply only to patterns written before them
  /// - [generateGlobTasks | globby](https://github.com/sindresorhus/globby/blob/v11.0.1/index.js)
  Globby,
  /// Yarn 4: apply regardless of the order
  /// - [getNegativePatternsAsPositive | fast-glob](https://github.com/mrmlnc/fast-glob/blob/3.3.2/src/managers/tasks.ts)
  FastGlob,
  /// Yarn 6: apply regardless of the order, and never to descendants of matched directories
  /// - [WorkspacePatterns | yarn](https://github.com/yarnpkg/zpm/blob/v6.0.0-rc.25/packages/zpm/src/project.rs)
  GlobSet,
}

pub fn collect_with_semantics(
  base_dir: &PathBuf,
  patterns: Option<Vec<String>>,
  semantics: NegateSemantics,
) -> Vec<PathBuf> {
  let prunes = semantics != NegateSemantics::GlobSet;
  let patterns = patterns.unwrap_or_default();
  let exclusions = patterns
    .iter()
    .enumerate()
    .filter_map(|(i, pattern)| Some((i, pattern.strip_prefix(NEGATE)?)))
    .filter(|(_, pattern)| {
      semantics == NegateSemantics::FastGlob || !pattern.ends_with(is_separator)
    })
    .flat_map(|(i, pattern)| {
      to_exclusions(pattern, prunes)
        .into_iter()
        .map(move |exclusion| (i, exclusion))
    })
    .collect::<Vec<_>>();
  let is_excluded = |index: usize, path: &Path| {
    exclusions
      .iter()
      .filter(|(i, _)| semantics != NegateSemantics::Globby || *i > index)
      .any(|(_, exclusion)| exclusion.matches_path_with(path, MATCH_OPTIONS))
  };

  let collect = || {
    patterns
      .iter()
      .enumerate()
      .filter(|(_, pattern)| !pattern.starts_with(NEGATE))
      .flat_map(|(i, pattern)| {
        expand_braces(pattern)
          .into_iter()
          .filter_map(|pattern| {
            let root = to_search_root(&pattern);
            Some((root, resolve_glob(pattern, false).0?))
          })
          .flat_map(|(root, entries)| entries.into_iter().map(move |entry| (root.clone(), entry)))
          .filter(|(root, entry)| {
            let entry = normalize(entry);
            let excluded = entry
              .ancestors()
              .take_while(|path| path != root)
              .take(if prunes { usize::MAX } else { 1 })
              .any(|path| is_excluded(i, path));
            !excluded
          })
          .map(|(_, entry)| entry)
          .collect::<Vec<_>>()
      })
      .filter_map(|entry| to_absolute_path(entry).ok())
      .unique()
      .collect::<Vec<_>>()
  };

  run_in_base_dir(base_dir, collect, None)
}

/// The directory from which entries are searched. Excluding it doesn't affect its descendants.
fn to_search_root(pattern: &str) -> PathBuf {
  let pattern = pattern.trim_end_matches(is_separator);
  let end = pattern.find(['*', '?', '[']).unwrap_or(pattern.len());
  let root = pattern[..end]
    .rfind(is_separator)
    .map(|i| &pattern[..i])
    .unwrap_or_default();
  normalize(Path::new(root))
}

/// With `includes_parent`, `dir/**` excludes `dir` itself as well, but `{dir/**,other}` doesn't
fn to_exclusions(pattern: &str, includes_parent: bool) -> Vec<Pattern> {
  let pattern = pattern
    .trim_start_matches("./")
    .trim_end_matches(is_separator)
    // the glob crate regards `^` as a literal
    .replace("[^", "[!");
  let parent = pattern
    .strip_suffix("**")
    .and_then(|p| p.strip_suffix(is_separator))
    .filter(|_| includes_parent);
  [Some(pattern.as_str()), parent]
    .into_iter()
    .flatten()
    .flat_map(expand_braces)
    .filter_map(|pattern| {
      Pattern::new(&pattern)
        .map_err(|error| Error::InvalidGlobPattern(error.msg).log_warn(None))
        .ok()
    })
    .collect()
}

/// Remove `./` at the beginning and `/` at the end
fn normalize(path: &Path) -> PathBuf {
  path
    .components()
    .filter(|component| *component != Component::CurDir)
    .collect()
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
      if pattern.matches_path_with(&path, MATCH_OPTIONS) {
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

  struct UnorderedNegateTestCase {
    input: Vec<&'static str>,
    expected: Vec<&'static str>,
  }

  /// Expected values are the same as the packages in bun.lock generated by Bun 1.4.5
  fn test_collect_with_unordered_negate_each(case: UnorderedNegateTestCase) {
    let tmp_dir = TempDir::new().unwrap();
    for package in ["a", "b", "c", "c/sub"] {
      let dir = tmp_dir.path().join("packages").join(package);
      fs::create_dir_all(&dir).unwrap();
      File::create(dir.join("package.json")).unwrap();
    }
    let base_dir = tmp_dir.path().canonicalize().unwrap();
    let patterns = case.input.iter().map(|p| p.to_string()).collect();

    assert_eq!(
      collect_with_unordered_negate(&base_dir, Some(patterns))
        .iter()
        .map(|p| p.canonicalize().unwrap())
        .filter(|p| p.join("package.json").exists())
        .collect::<Vec<_>>(),
      case
        .expected
        .iter()
        .map(|p| base_dir.join("packages").join(p))
        .collect::<Vec<_>>()
    );
  }

  test_each_serial! {
    test_collect_with_unordered_negate,
    test_collect_with_unordered_negate_each,
    "after_glob" => UnorderedNegateTestCase {
      input: vec!["packages/*", "!packages/c"],
      expected: vec!["a", "b"],
    },
    "before_glob" => UnorderedNegateTestCase {
      input: vec!["!packages/c", "packages/*"],
      expected: vec!["a", "b"],
    },
    "exact_path" => UnorderedNegateTestCase {
      input: vec!["packages/*", "!packages/c", "packages/c"],
      expected: vec!["a", "b", "c"],
    },
    "exact_path_before_glob" => UnorderedNegateTestCase {
      input: vec!["packages/c", "packages/*", "!packages/*"],
      expected: vec!["c"],
    },
    "braces_are_glob" => UnorderedNegateTestCase {
      input: vec!["packages/{b,c}", "!packages/c"],
      expected: vec!["b"],
    },
    "negated_braces" => UnorderedNegateTestCase {
      input: vec!["packages/*", "!packages/{b,c}"],
      expected: vec!["a"],
    },
    "descendants_in_negated_braces" => UnorderedNegateTestCase {
      input: vec!["packages/*", "!packages/{a,c/**}"],
      expected: vec!["b", "c"],
    },
    "descendants_of_negated_braces" => UnorderedNegateTestCase {
      input: vec!["packages/*", "!packages/{a,c}/**"],
      expected: vec!["b"],
    },
    "caret_in_negated_class" => UnorderedNegateTestCase {
      input: vec!["packages/*", "!packages/[^a]"],
      expected: vec!["a"],
    },
    "repeated_separator_in_negated" => UnorderedNegateTestCase {
      input: vec!["packages/*", "!packages//c"],
      expected: vec!["a", "b", "c"],
    },
    "dot_in_glob" => UnorderedNegateTestCase {
      input: vec!["./packages/*", "!packages/c"],
      expected: vec!["a", "b"],
    },
    "dot_in_negated" => UnorderedNegateTestCase {
      input: vec!["packages/*", "!./packages/c"],
      expected: vec!["a", "b"],
    },
    "trailing_slash" => UnorderedNegateTestCase {
      input: vec!["packages/*/", "!packages/c/"],
      expected: vec!["a", "b"],
    },
    "nested_package_is_kept" => UnorderedNegateTestCase {
      input: vec!["packages/**", "!packages/c"],
      expected: vec!["a", "b", "c/sub"],
    },
    "children" => UnorderedNegateTestCase {
      input: vec!["packages/**", "!packages/c/*"],
      expected: vec!["a", "b", "c"],
    },
    "descendants_and_itself" => UnorderedNegateTestCase {
      input: vec!["packages/**", "!packages/c/**"],
      expected: vec!["a", "b"],
    },
    "parent" => UnorderedNegateTestCase {
      input: vec!["packages/*", "!packages"],
      expected: vec!["a", "b", "c"],
    },
    "double_negation" => UnorderedNegateTestCase {
      input: vec!["!!packages/c"],
      expected: vec!["c"],
    },
    "double_negation_is_glob" => UnorderedNegateTestCase {
      input: vec!["!!packages/c", "!packages/c"],
      expected: vec![],
    },
    "triple_negation" => UnorderedNegateTestCase {
      input: vec!["packages/*", "!!!packages/c"],
      expected: vec!["a", "b"],
    },
    "only_negated" => UnorderedNegateTestCase {
      input: vec!["!packages/c"],
      expected: vec![],
    },
  }

  struct SemanticsTestCase {
    input: Vec<&'static str>,
    globby: Vec<&'static str>,
    fast_glob: Vec<&'static str>,
    glob_set: Vec<&'static str>,
  }

  /// Expected values are the same as `yarn workspaces list` of Yarn 2.4.3, 3.8.7, 4.19.0 and 6.0.0-rc.25
  fn test_collect_with_semantics_each(case: SemanticsTestCase) {
    let tmp_dir = TempDir::new().unwrap();
    for package in ["a", "b", "c", "c/sub"] {
      let dir = tmp_dir.path().join("packages").join(package);
      fs::create_dir_all(&dir).unwrap();
      File::create(dir.join("package.json")).unwrap();
    }
    let base_dir = tmp_dir.path().canonicalize().unwrap();
    let patterns = case.input.iter().map(|p| p.to_string()).collect::<Vec<_>>();

    for (semantics, expected) in [
      (NegateSemantics::Globby, case.globby),
      (NegateSemantics::FastGlob, case.fast_glob),
      (NegateSemantics::GlobSet, case.glob_set),
    ] {
      assert_eq!(
        collect_with_semantics(&base_dir, Some(patterns.clone()), semantics)
          .iter()
          .map(|p| p.canonicalize().unwrap())
          .filter(|p| p.join("package.json").exists())
          .collect::<Vec<_>>(),
        expected
          .iter()
          .map(|p| base_dir.join("packages").join(p))
          .collect::<Vec<_>>(),
        "{semantics:?}"
      );
    }
  }

  test_each_serial! {
    test_collect_with_semantics,
    test_collect_with_semantics_each,
    "after_glob" => SemanticsTestCase {
      input: vec!["packages/*", "!packages/c"],
      globby: vec!["a", "b"],
      fast_glob: vec!["a", "b"],
      glob_set: vec!["a", "b"],
    },
    "before_glob" => SemanticsTestCase {
      input: vec!["!packages/c", "packages/*"],
      globby: vec!["a", "b", "c"],
      fast_glob: vec!["a", "b"],
      glob_set: vec!["a", "b"],
    },
    "between_globs" => SemanticsTestCase {
      input: vec!["packages/a", "!packages/*", "packages/b"],
      globby: vec!["b"],
      fast_glob: vec![],
      glob_set: vec![],
    },
    "exact_path" => SemanticsTestCase {
      input: vec!["packages/c", "!packages/c"],
      globby: vec![],
      fast_glob: vec![],
      glob_set: vec![],
    },
    "exact_path_after_negated" => SemanticsTestCase {
      input: vec!["packages/*", "!packages/c", "packages/c"],
      globby: vec!["a", "b", "c"],
      fast_glob: vec!["a", "b"],
      glob_set: vec!["a", "b"],
    },
    "trailing_slash" => SemanticsTestCase {
      input: vec!["packages/*", "!packages/c/"],
      globby: vec!["a", "b", "c"],
      fast_glob: vec!["a", "b"],
      glob_set: vec!["a", "b", "c"],
    },
    "dot_in_glob" => SemanticsTestCase {
      input: vec!["./packages/*", "!packages/c"],
      globby: vec!["a", "b"],
      fast_glob: vec!["a", "b"],
      glob_set: vec!["a", "b"],
    },
    "dot_in_negated" => SemanticsTestCase {
      input: vec!["packages/*", "!./packages/c"],
      globby: vec!["a", "b"],
      fast_glob: vec!["a", "b"],
      glob_set: vec!["a", "b"],
    },
    "braces" => SemanticsTestCase {
      input: vec!["packages/{b,c}", "!packages/c"],
      globby: vec!["b"],
      fast_glob: vec!["b"],
      glob_set: vec!["b"],
    },
    "negated_braces" => SemanticsTestCase {
      input: vec!["packages/*", "!packages/{b,c}"],
      globby: vec!["a"],
      fast_glob: vec!["a"],
      glob_set: vec!["a"],
    },
    "nested_package" => SemanticsTestCase {
      input: vec!["packages/**", "!packages/c"],
      globby: vec!["a", "b"],
      fast_glob: vec!["a", "b"],
      glob_set: vec!["a", "b", "c/sub"],
    },
    "nested_package_by_exact_path" => SemanticsTestCase {
      input: vec!["packages/c/sub", "!packages/c"],
      globby: vec!["c/sub"],
      fast_glob: vec!["c/sub"],
      glob_set: vec!["c/sub"],
    },
    "nested_package_by_own_glob" => SemanticsTestCase {
      input: vec!["packages/c/*", "!packages/c"],
      globby: vec!["c/sub"],
      fast_glob: vec!["c/sub"],
      glob_set: vec!["c/sub"],
    },
    "parent_of_search_root" => SemanticsTestCase {
      input: vec!["packages/**", "!packages"],
      globby: vec!["a", "b", "c", "c/sub"],
      fast_glob: vec!["a", "b", "c", "c/sub"],
      glob_set: vec!["a", "b", "c", "c/sub"],
    },
    "children" => SemanticsTestCase {
      input: vec!["packages/**", "!packages/c/*"],
      globby: vec!["a", "b", "c"],
      fast_glob: vec!["a", "b", "c"],
      glob_set: vec!["a", "b", "c"],
    },
    "descendants" => SemanticsTestCase {
      input: vec!["packages/**", "!packages/c/**"],
      globby: vec!["a", "b"],
      fast_glob: vec!["a", "b"],
      glob_set: vec!["a", "b", "c"],
    },
    "only_negated" => SemanticsTestCase {
      input: vec!["!packages/c"],
      globby: vec![],
      fast_glob: vec![],
      glob_set: vec![],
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
