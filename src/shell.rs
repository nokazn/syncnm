use std::path::Path;

use strum_macros::{EnumIter, EnumString, IntoStaticStr};

/// Set by the hook to tell that it's loaded
pub const SHELL_ENV: &str = "SYNCNM_SHELL";

const BASH: &str = r#"export SYNCNM_SHELL=bash
_syncnm_hook() {
  local previous_exit_status=$?
  {{bin}} run --auto || true
  return $previous_exit_status
}
if [[ ";${PROMPT_COMMAND[*]:-};" != *_syncnm_hook* ]]; then
  if [[ "$(declare -p PROMPT_COMMAND 2>&1)" == "declare -a"* ]]; then
    PROMPT_COMMAND+=(_syncnm_hook)
  else
    # `;` doesn't work after a comment or another `;`
    PROMPT_COMMAND+=$'\n_syncnm_hook'
  fi
fi
"#;

const ZSH: &str = r#"export SYNCNM_SHELL=zsh
_syncnm_hook() {
  {{bin}} run --auto || true
}
typeset -ag precmd_functions
if (( ! ${precmd_functions[(I)_syncnm_hook]} )); then
  precmd_functions+=(_syncnm_hook)
fi
"#;

const FISH: &str = r#"set -gx SYNCNM_SHELL fish
function _syncnm_hook --on-event fish_prompt
  {{bin}} run --auto
end
"#;

/// Quote a path to be used as an argument of a command
pub fn quote_path(path: impl AsRef<Path>) -> String {
  let path = path.as_ref().to_string_lossy();
  let is_safe = |c: char| c.is_alphanumeric() || "/\\:._-".contains(c);
  if path.chars().all(is_safe) {
    path.to_string()
  } else {
    format!("'{}'", path.replace('\'', r"'\''"))
  }
}

#[derive(EnumIter, EnumString, IntoStaticStr, Clone, Copy, Debug, PartialEq)]
#[strum(serialize_all = "lowercase")]
pub enum Shell {
  Bash,
  Zsh,
  Fish,
}

impl Shell {
  /// Generate a script which checks dependencies every time the prompt is displayed
  pub fn to_hook(self, bin: impl AsRef<Path>) -> String {
    let bin = bin.as_ref().to_string_lossy();
    let (script, bin) = match self {
      Shell::Bash => (BASH, bin.replace('\'', r"'\''")),
      Shell::Zsh => (ZSH, bin.replace('\'', r"'\''")),
      Shell::Fish => (FISH, bin.replace('\\', r"\\").replace('\'', r"\'")),
    };
    script.replace("{{bin}}", &format!("'{}'", bin))
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::test_each;

  struct ToHookTestCase {
    input: Shell,
    expected: &'static str,
  }

  test_each!(
    test_to_hook,
    |case: ToHookTestCase| {
      assert!(case.input.to_hook("/it's/syncnm").contains(case.expected));
    },
    "bash" => ToHookTestCase { input: Shell::Bash, expected: r"  '/it'\''s/syncnm' run --auto", },
    "zsh" => ToHookTestCase { input: Shell::Zsh, expected: r"  '/it'\''s/syncnm' run --auto", },
    "fish" => ToHookTestCase { input: Shell::Fish, expected: r"  '/it\'s/syncnm' run --auto", },
  );
}
