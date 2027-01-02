//! Run the binary with a fake package manager
#![cfg(unix)]

use std::{
  fs,
  os::unix::{
    fs::{symlink, PermissionsExt},
    process::CommandExt,
  },
  path::PathBuf,
  process::{Command, Output, Stdio},
  thread,
  time::Duration,
};

use tempfile::TempDir;

/// Record the call, and install a directory whose name is written in the lockfile
const FAKE_NPM: &str = r#"#!/bin/sh
echo "$@" >> "$HOME/calls"
if [ -e "$HOME/offline" ]; then
  mkdir -p node_modules/partial
  exit 1
fi
if [ -e "$HOME/slow" ]; then
  mkdir -p node_modules/partial
  touch "$HOME/started"
  sleep 5
fi
mkdir -p "node_modules/$(cat package-lock.json)"
[ ! -e "$HOME/rewrite" ] || printf ' ' >> package-lock.json
date +%N > node_modules/.package-lock.json
"#;

struct Env {
  temp_dir: TempDir,
}

impl Env {
  fn new() -> Self {
    let env = Self {
      temp_dir: TempDir::new().unwrap(),
    };
    fs::create_dir_all(env.path("bin")).unwrap();
    fs::create_dir_all(env.path("project/src")).unwrap();
    fs::write(env.path("bin/npm"), FAKE_NPM).unwrap();
    fs::set_permissions(env.path("bin/npm"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(env.path("project/package.json"), "{}").unwrap();
    env.lock("a");
    env.config("");
    env
  }

  fn path(&self, path: &str) -> PathBuf {
    self.temp_dir.path().join(path)
  }

  fn lock(&self, name: &str) {
    fs::write(self.path("project/package-lock.json"), name).unwrap();
  }

  /// There's no terminal to confirm the installation in these tests
  fn config(&self, contents: &str) {
    let contents = format!("[install]\nconfirm = false\n{contents}");
    fs::create_dir_all(self.path(".config/syncnm")).unwrap();
    fs::write(self.path(".config/syncnm/config.toml"), contents).unwrap();
  }

  fn command(&self, program: &str, dir: &str) -> Command {
    let mut command = Command::new(program);
    command
      .current_dir(self.path(dir))
      .env("HOME", self.temp_dir.path())
      .env(
        "PATH",
        format!(
          "{}:{}",
          self.path("bin").display(),
          std::env::var("PATH").unwrap()
        ),
      )
      .env_remove("XDG_CACHE_HOME")
      .env_remove("XDG_STATE_HOME")
      .env_remove("XDG_CONFIG_HOME")
      .env_remove("YARN_NODE_LINKER")
      .env_remove("XDG_DATA_HOME")
      .env_remove("PROMPT_COMMAND");
    command
  }

  fn syncnm(&self, dir: &str, args: &[&str]) -> Output {
    self
      .command(env!("CARGO_BIN_EXE_syncnm"), dir)
      .args(args)
      .output()
      .unwrap()
  }

  fn auto(&self) -> Output {
    self.syncnm("project", &["run", "--auto"])
  }

  fn calls(&self) -> usize {
    fs::read_to_string(self.path("calls"))
      .map(|calls| calls.lines().count())
      .unwrap_or_default()
  }

  fn installed(&self, name: &str) -> bool {
    self.path("project/node_modules").join(name).is_dir()
  }
}

fn is_silent(output: &Output) -> bool {
  output.stdout.is_empty() && output.stderr.is_empty()
}

#[test]
fn test_auto_only_in_enabled_project() {
  let env = Env::new();
  assert!(is_silent(&env.auto()));
  assert_eq!(env.calls(), 0);

  assert!(env.syncnm("project", &["install"]).status.success());
  assert_eq!(env.calls(), 1);
  assert!(env.installed("a"));
  assert!(is_silent(&env.auto()));
  assert_eq!(env.calls(), 1);

  // from a subdirectory
  env.lock("b");
  env.syncnm("project/src", &["run", "--auto"]);
  assert_eq!(env.calls(), 2);
  assert!(env.installed("b"));

  assert!(env.syncnm("project", &["uninstall"]).status.success());
  env.lock("c");
  assert!(is_silent(&env.auto()));
  assert_eq!(env.calls(), 2);
}

#[test]
fn test_uninstall_from_subdirectory() {
  let env = Env::new();
  env.syncnm("project", &["install"]);

  // the parent directory isn't a part of the project
  let output = env.syncnm(".", &["uninstall"]);
  assert!(String::from_utf8_lossy(&output.stderr).contains("not enabled"));
  // mistyped
  let output = env.syncnm("project", &["uninstall", "scr"]);
  assert!(String::from_utf8_lossy(&output.stderr).contains("not enabled"));

  for (dir, args) in [
    ("project/src", vec!["uninstall"]),
    (".", vec!["uninstall", "project/src"]),
  ] {
    env.syncnm("project", &["install"]);
    let calls = env.calls();
    let output = env.syncnm(dir, &args);
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("disabled in"));
    env.lock(&format!("changed{calls}"));
    assert!(is_silent(&env.auto()));
    assert_eq!(env.calls(), calls);
  }
}

#[test]
fn test_restore_from_cache() {
  let env = Env::new();
  env.syncnm("project", &["install"]);
  env.lock("b");
  env.auto();
  assert_eq!(env.calls(), 2);

  // going back and forth doesn't need the package manager
  for (name, other) in [("a", "b"), ("b", "a"), ("a", "b")] {
    env.lock(name);
    env.auto();
    assert!(env.installed(name));
    assert!(!env.installed(other));
    assert!(is_silent(&env.auto()));
  }
  assert_eq!(env.calls(), 2);

  // reinstall if node_modules is removed
  fs::remove_dir_all(env.path("project/node_modules")).unwrap();
  env.auto();
  assert_eq!(env.calls(), 3);
  assert!(env.installed("a"));
}

#[test]
fn test_installed_by_hand() {
  let env = Env::new();
  env.syncnm("project", &["install"]);
  env.lock("b");
  let npm = env.path("bin/npm");
  env
    .command(npm.to_str().unwrap(), "project")
    .arg("install")
    .status()
    .unwrap();
  env.auto();
  // node_modules isn't moved, and isn't saved as the cache for "a"
  assert_eq!(env.calls(), 3);
  assert!(env.installed("a") && env.installed("b"));
  env.lock("a");
  env.auto();
  assert_eq!(env.calls(), 4);
}

#[test]
fn test_failure() {
  let env = Env::new();
  env.syncnm("project", &["install"]);
  env.lock("b");
  fs::write(env.path("offline"), "").unwrap();

  let output = env.auto();
  assert!(!output.status.success());
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert_eq!(env.calls(), 2);
  assert!(env.installed("a"));
  assert!(!env.installed("partial"));
  // don't retry on every prompt
  assert!(is_silent(&env.auto()));
  assert_eq!(env.calls(), 2);

  // retry explicitly
  fs::remove_file(env.path("offline")).unwrap();
  let project = env.path("project").canonicalize().unwrap();
  let retry = format!("syncnm run {}", project.display());
  assert!(stderr.contains(&retry), "{stderr}");
  assert!(env
    .syncnm("", &["run", project.to_str().unwrap()])
    .status
    .success());
  assert_eq!(env.calls(), 3);
  assert!(env.installed("b"));
}

#[test]
fn test_invalid_package_json_is_reported_once() {
  let env = Env::new();
  env.syncnm("project", &["install"]);
  fs::write(env.path("project/package.json"), "<<<<<<< HEAD").unwrap();
  assert!(!is_silent(&env.auto()));
  assert!(is_silent(&env.auto()));
  fs::write(env.path("project/package.json"), "{}").unwrap();
  assert!(is_silent(&env.auto()));
  assert_eq!(env.calls(), 1);
}

#[test]
fn test_hook_bash() {
  let env = Env::new();
  env.syncnm("project", &["install"]);
  let script = format!(
    r#"
eval "$('{0}' hook bash)"
eval "$('{0}' hook bash)"
prompt() {{
  local status=$? command
  for command in "${{PROMPT_COMMAND[@]}}"; do
    (exit "$status")
    eval "$command"
    status=$?
  done
  return "$status"
}}
(exit 3); prompt; echo "status=$?"
printf b > package-lock.json
(exit 4); prompt; echo "status=$?"
(exit 5); prompt; echo "status=$?"
"#,
    env!("CARGO_BIN_EXE_syncnm")
  );
  let output = env
    .command("bash", "project")
    .args(["-c", &script])
    .output()
    .unwrap();
  let stdout = String::from_utf8_lossy(&output.stdout);
  let statuses: Vec<_> = stdout
    .lines()
    .filter(|line| line.starts_with("status="))
    .collect();
  assert_eq!(statuses, ["status=3", "status=4", "status=5"]);
  assert_eq!(env.calls(), 2);
  assert!(env.installed("b"));
}

#[test]
fn test_terminal_is_closed_while_installing() {
  let env = Env::new();
  env.syncnm("project", &["install"]);
  env.lock("b");
  fs::write(env.path("slow"), "").unwrap();
  let mut child = env
    .command(env!("CARGO_BIN_EXE_syncnm"), "project")
    .args(["run", "--auto"])
    .process_group(0)
    .spawn()
    .unwrap();
  for _ in 0..1000 {
    if env.path("started").exists() {
      break;
    }
    thread::sleep(Duration::from_millis(5));
  }
  Command::new("kill")
    .args(["-HUP", "--", &format!("-{}", child.id())])
    .status()
    .unwrap();
  child.wait().unwrap();
  assert!(env.installed("a"));
  assert!(!env.installed("partial"));
}

#[test]
fn test_uninstall_removed_project() {
  let env = Env::new();
  env.syncnm("project", &["install"]);
  fs::rename(env.path("project"), env.path("moved")).unwrap();
  let project = env.path("project");
  let project = project.to_str().unwrap();
  assert!(env.syncnm("", &["uninstall", project]).status.success());

  // another project at the same path isn't enabled
  fs::rename(env.path("moved"), env.path("project")).unwrap();
  env.lock("b");
  assert!(is_silent(&env.auto()));
  assert_eq!(env.calls(), 1);
}

#[test]
fn test_install_again_keeps_cache_dir() {
  let env = Env::new();
  let cache_dir = env.path("custom");
  env.syncnm("project", &["install", "-c", cache_dir.to_str().unwrap()]);
  env.syncnm("project", &["install"]);
  assert_eq!(env.calls(), 1);
}

#[test]
fn test_projects_with_similar_paths() {
  let env = Env::new();
  for dir in ["my/app", "my_app"] {
    fs::create_dir_all(env.path(dir)).unwrap();
    fs::write(env.path(dir).join("package.json"), "{}").unwrap();
    fs::write(env.path(dir).join("package-lock.json"), "a").unwrap();
    env.syncnm(dir, &["install"]);
    assert!(env.path(dir).join("node_modules/a").is_dir());
  }
  assert_eq!(env.calls(), 2);
}

#[test]
fn test_different_failures_with_the_same_message() {
  let env = Env::new();
  env.syncnm("project", &["install"]);
  fs::create_dir_all(env.path("project/packages/a")).unwrap();
  fs::write(env.path("project/packages/a/package.json"), "{}").unwrap();
  fs::write(
    env.path("project/package.json"),
    r#"{ "workspaces": ["packages/*"] }"#,
  )
  .unwrap();
  fs::write(env.path("offline"), "").unwrap();
  for name in ["b", "c"] {
    env.lock(name);
    assert!(!env.auto().status.success());
    assert!(is_silent(&env.auto()));
  }
}

#[test]
fn test_dependencies_not_in_lockfile() {
  let env = Env::new();
  let write = |path: &str, contents: &str| {
    let path = env.path("project").join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
  };
  fs::copy(env.path("bin/npm"), env.path("bin/yarn")).unwrap();
  let root = r#""private": true, "packageManager": "yarn@4.0.0", "workspaces""#;
  write(
    "package.json",
    &format!(r#"{{ {root}: ["packages/*", "libs/*"] }}"#),
  );
  // neither name nor version
  write("packages/a/package.json", "{}");
  env.syncnm("project", &["install"]);
  assert!(is_silent(&env.auto()));

  write(
    "packages/a/package.json",
    r#"{ "dependencies": { "b": "1.0.0" } }"#,
  );
  env.auto();
  assert_eq!(env.calls(), 2);

  // move a package
  fs::create_dir_all(env.path("project/libs")).unwrap();
  fs::rename(env.path("project/packages/a"), env.path("project/libs/a")).unwrap();
  env.auto();
  assert_eq!(env.calls(), 3);

  write(
    "package.json",
    &format!(r#"{{ {root}: {{ "packages": ["libs/*"], "catalog": {{ "b": "2.0.0" }} }} }}"#),
  );
  env.auto();
  assert_eq!(env.calls(), 4);
  assert!(is_silent(&env.auto()));
}

#[test]
fn test_lockfile_rewritten_by_install() {
  let env = Env::new();
  fs::write(env.path("rewrite"), "").unwrap();
  fs::write(
    env.path("project/package.json"),
    r#"{ "packageManager": "npm@10.0.0" }"#,
  )
  .unwrap();
  env.syncnm("project", &["install"]);
  env.lock("b");
  env.auto();
  assert_eq!(env.calls(), 2);
  // discard the change of the lockfile
  for name in ["b", "a", "b"] {
    env.lock(name);
    env.auto();
    assert!(env.installed(name));
  }
  assert_eq!(env.calls(), 2);

  // a removed lockfile is generated again
  fs::remove_file(env.path("project/package-lock.json")).unwrap();
  env.auto();
  assert_eq!(env.calls(), 3);
}

#[test]
fn test_workspaces_with_braces() {
  let env = Env::new();
  let root = env.path("project");
  fs::create_dir_all(root.join("packages/a")).unwrap();
  fs::write(root.join("packages/a/package.json"), "{}").unwrap();
  fs::write(
    root.join("package.json"),
    r#"{ "workspaces": ["packages/{a,b}"] }"#,
  )
  .unwrap();
  env.syncnm("project", &["install"]);
  fs::write(
    root.join("packages/a/package.json"),
    r#"{ "dependencies": { "b": "1.0.0" } }"#,
  )
  .unwrap();
  env.auto();
  assert_eq!(env.calls(), 2);
}

#[test]
fn test_failure_after_lockfile_was_rewritten() {
  let env = Env::new();
  fs::write(env.path("rewrite"), "").unwrap();
  // node_modules isn't cached with workspaces
  fs::write(
    env.path("project/package.json"),
    r#"{ "workspaces": ["packages/*"] }"#,
  )
  .unwrap();
  env.syncnm("project", &["install"]);
  env.lock("b");
  env.auto();
  env.lock("a");
  fs::write(env.path("offline"), "").unwrap();
  assert!(!env.auto().status.success());
  assert_eq!(env.calls(), 3);
  assert!(is_silent(&env.auto()));
  assert_eq!(env.calls(), 3);
}

#[test]
fn test_change_cache_dir() {
  let env = Env::new();
  let custom = env.path("custom");
  env.syncnm("project", &["install", "-c", custom.to_str().unwrap()]);
  env.lock("b");
  env.auto();
  let caches = || {
    fs::read_dir(&custom)
      .unwrap()
      .filter(|entry| entry.as_ref().unwrap().path().is_dir())
      .count()
  };
  assert_eq!(caches(), 1);
  let another = env.path("another");
  env.syncnm("project", &["install", "-c", another.to_str().unwrap()]);
  assert_eq!(caches(), 0);
}

/// Return whether going back to the previous dependencies doesn't need the package manager
fn is_restored(env: &Env) -> bool {
  env.syncnm("project", &["install"]);
  env.lock("b");
  env.auto();
  let calls = env.calls();
  env.lock("a");
  env.auto();
  assert!(env.installed("a"));
  env.calls() == calls
}

#[test]
fn test_cache_is_disabled_for_shared_stores() {
  let with = |package_manager: &str, yarnrc: &str, config: &str| {
    let env = Env::new();
    let name = package_manager.split('@').next().unwrap();
    let lockfile = match name {
      "npm" => "package-lock.json",
      "yarn" => "yarn.lock",
      "pnpm" => "pnpm-lock.yaml",
      _ => "bun.lock",
    };
    // use package-lock.json through the symlink
    if name != "npm" {
      fs::rename(env.path("bin/npm"), env.path("bin").join(name)).unwrap();
      symlink("package-lock.json", env.path("project").join(lockfile)).unwrap();
    }
    fs::write(
      env.path("project/package.json"),
      format!(r#"{{"packageManager":"{package_manager}"}}"#),
    )
    .unwrap();
    fs::write(env.path("project/.yarnrc.yml"), yarnrc).unwrap();
    env.config(config);
    is_restored(&env)
  };
  assert!(with("npm@11.0.0", "", ""));
  assert!(with("yarn@1.22.22", "", ""));
  assert!(with("yarn@4.0.0", "nodeLinker: node-modules", ""));
  assert!(!with("yarn@4.0.0", "nodeLinker: pnpm", ""));
  assert!(!with("pnpm@10.0.0", "", ""));
  assert!(!with("bun@1.3.0", "", ""));

  assert!(with("pnpm@10.0.0", "", "[cache]\nenabled = true"));
  assert!(!with("npm@11.0.0", "", "[cache]\nenabled = false"));
}

#[test]
fn test_caches_are_kept_after_temporary_workspaces() {
  let env = Env::new();
  let package_json = fs::read_to_string(env.path("project/package.json")).unwrap();
  env.syncnm("project", &["install"]);
  env.lock("b");
  env.auto();

  fs::write(
    env.path("project/package.json"),
    r#"{"workspaces":["packages/*"]}"#,
  )
  .unwrap();
  env.lock("c");
  env.auto();
  assert!(env.installed("c"));
  let calls = env.calls();

  fs::write(env.path("project/package.json"), package_json).unwrap();
  env.lock("a");
  env.auto();
  assert!(env.installed("a"));
  assert_eq!(env.calls(), calls);
}

#[test]
fn test_max_generations() {
  let env = Env::new();
  let caches = || {
    let project = fs::read_dir(env.path("caches"))
      .unwrap()
      .map(|entry| entry.unwrap().path())
      .find(|path| path.is_dir());
    project.map_or(0, |dir| fs::read_dir(dir).unwrap().count())
  };
  let dir = env.path("caches");
  env.syncnm("project", &["install", "-c", dir.to_str().unwrap()]);
  for name in ["b", "c", "d", "e", "f", "g", "h"] {
    env.lock(name);
    env.auto();
  }
  assert_eq!(caches(), 5);

  env.config("[cache]\nmax_generations = 2");
  env.lock("i");
  env.auto();
  assert_eq!(caches(), 2);

  // what's left is removed after it's disabled
  env.config("[cache]\nenabled = false");
  env.lock("j");
  env.auto();
  assert!(env.installed("j"));
  assert_eq!(caches(), 0);
}

#[test]
fn test_invalid_config_is_reported_once() {
  let env = Env::new();
  env.syncnm("project", &["install"]);
  env.config("[cache]\nmax_generation = 2");
  env.lock("b");
  let output = env.auto();
  assert!(String::from_utf8_lossy(&output.stderr).contains("config.toml"));
  assert!(is_silent(&env.auto()));
  assert_eq!(env.calls(), 1);

  env.config("[cache]\nmax_generations = 2");
  env.auto();
  assert!(env.installed("b"));
}

#[test]
fn test_uninstall_without_cache_dir() {
  let env = Env::new();
  let custom = env.path("custom");
  env.syncnm("project", &["install", "-c", custom.to_str().unwrap()]);
  fs::remove_dir_all(&custom).unwrap();
  fs::write(&custom, "").unwrap();
  assert!(env.syncnm("project", &["uninstall"]).status.success());
  env.lock("b");
  assert!(is_silent(&env.auto()));
}

#[test]
fn test_settings_of_project() {
  let env = Env::new();
  let install = |args: &[&str]| {
    let output = env.syncnm("project", &[&["install", "--quiet"], args].concat());
    assert!(output.status.success());
    String::from_utf8_lossy(&output.stderr).into_owned()
  };
  let dir = env.path("caches");
  let options = ["--max-generations", "1", "-c", dir.to_str().unwrap()];
  assert!(install(&options).contains("enabled in"));
  assert_eq!(install(&["--max-generations", "1"]), "");
  // the others are left as they are
  assert!(install(&["--max-age-days", "7"]).contains("updated settings in"));
  assert_eq!(
    install(&["--max-generations", "1", "--max-age-days", "7"]),
    ""
  );
  assert_eq!(install(&[]), "");

  let caches = || {
    let project = fs::read_dir(&dir)
      .unwrap()
      .map(|entry| entry.unwrap().path())
      .find(|path| path.is_dir());
    project.map_or(0, |dir| fs::read_dir(dir).unwrap().count())
  };
  for name in ["a", "b", "c", "d"] {
    env.lock(name);
    env.auto();
  }
  assert_eq!(caches(), 1);
  install(&["--cache", "false"]);
  env.lock("e");
  env.auto();
  assert_eq!(caches(), 0);
}

#[test]
fn test_confirm_without_terminal() {
  let env = Env::new();
  let auto = || {
    env
      .command(env!("CARGO_BIN_EXE_syncnm"), "project")
      .args(["run", "--auto"])
      .stdin(Stdio::null())
      .output()
      .unwrap()
  };
  env.syncnm("project", &["install", "--confirm", "true"]);
  env.lock("b");
  let output = auto();
  assert!(!output.status.success());
  assert!(String::from_utf8_lossy(&output.stderr).contains("no terminal"));
  assert!(is_silent(&auto()));
  assert_eq!(env.calls(), 1);
  assert!(env.installed("a"));

  // reported again for other dependencies
  env.lock("c");
  assert!(!auto().status.success());
  assert!(is_silent(&auto()));
  env.lock("b");

  env.syncnm("project", &["install", "--quiet", "--confirm", "false"]);
  auto();
  assert!(env.installed("b"));

  // nothing is installed to restore it
  env.syncnm("project", &["install", "--quiet", "--confirm", "true"]);
  env.lock("a");
  auto();
  assert!(env.installed("a"));
  assert_eq!(env.calls(), 2);
}

#[test]
fn test_confirm_if_restoring_fails() {
  let env = Env::new();
  // the default one depends on the OS
  let cache_dir = env.path("caches");
  let options = ["--confirm", "true", "-c", cache_dir.to_str().unwrap()];
  env.syncnm("project", &[&["install"], &options[..]].concat());
  env.lock("b");
  env.syncnm("project", &["run"]);
  assert_eq!(env.calls(), 2);

  // the current node_modules can't be moved, because the destination is a file
  let cached = fs::read_dir(&cache_dir)
    .unwrap()
    .map(|entry| entry.unwrap().path())
    .find(|path| path.is_dir())
    .unwrap();
  let metadata = fs::read_to_string(cache_dir.join("metadata.json")).unwrap();
  let current = metadata
    .split_once("\"current_hash_key\":\"")
    .and_then(|(_, rest)| rest.split_once('"'))
    .unwrap()
    .0;
  fs::write(cached.join(current), "").unwrap();

  env.lock("a");
  let output = env
    .command(env!("CARGO_BIN_EXE_syncnm"), "project")
    .args(["run", "--auto"])
    .stdin(Stdio::null())
    .output()
    .unwrap();
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(stderr.contains("no terminal"), "{stderr}");
  assert_eq!(env.calls(), 2);
  assert!(env.installed("b"));
}

#[test]
fn test_install_quietly() {
  let env = Env::new();
  let install = || env.syncnm("project", &["install", "--quiet"]);

  // tell that it's enabled only for the first time, and leave syncing to the hook
  let output = install();
  assert!(output.status.success());
  assert!(String::from_utf8_lossy(&output.stderr).contains("enabled in"));
  assert!(is_silent(&install()));
  assert_eq!(env.calls(), 0);
  env.auto();
  assert_eq!(env.calls(), 1);

  // don't break .envrc even if dependencies can't be resolved for now
  env.lock("b");
  fs::write(env.path("project/package.json"), "{").unwrap();
  let output = install();
  assert!(output.status.success() && is_silent(&output));

  env.syncnm("project", &["uninstall"]);
  assert!(!install().status.success());
}
