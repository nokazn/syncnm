//! Tests written from the spec alone: a real shell on a pseudo terminal with the
//! hook loaded as described in README.md, and fake package managers on `PATH`.
//! The number in the name of a test is the one of the spec item.
#![cfg(unix)]

use std::{
  ffi::{c_char, c_int, c_ulong, CStr},
  fs,
  fs::File,
  io::{Read, Write},
  os::unix::{
    fs::{symlink, OpenOptionsExt, PermissionsExt},
    io::{AsRawFd, FromRawFd},
    process::CommandExt,
  },
  path::PathBuf,
  process::{Child, Command, Output, Stdio},
  sync::{Arc, Mutex},
  thread,
  time::{Duration, Instant},
};

use itertools::Itertools;
use regex::Regex;
use serde_json::{json, Value};
use tempfile::TempDir;

/// Every waiting in this file is bounded by this
const TIMEOUT: Duration = Duration::from_secs(15);

/// Installed as npm, yarn, pnpm and bun. Behaves like them as far as it matters here:
/// - installs what package.json (and those of child packages) and the lockfile say when it starts,
///   and removes the others
/// - updates the lockfile if it doesn't match package.json, or fails when it must be frozen
/// - `install foo` / `add foo` saves it to package.json and the lockfile
///
/// Files in `$HOME` change the behavior:
/// - fail:    exit with 1 leaving a broken node_modules
/// - slow:    create `started`, and wait for `go` with a broken node_modules
/// - cleanup: like `slow`, but it takes a while to exit after SIGINT
/// - next/:   files replaced once while the install is running
const FAKE_PACKAGE_MANAGER: &str = r#"#!/bin/sh
LC_ALL=C; export LC_ALL
pm=${0##*/}
printf '%s\t%s\t%s\n' "$pm" "$(pwd -P)" "$*" >> "$HOME/calls"
id=$$-$(wc -l < "$HOME/calls" | tr -d ' ')

frozen= save=1 add=
command=install
[ $# -gt 0 ] && case $1 in -*) ;; *) command=$1; shift ;; esac
for arg in "$@"; do
  case $arg in
    --version|-v) echo 10.0.0; exit ;;
    --*frozen*|--immutable) frozen=1 ;;
    --no-save) save= ;;
    -*) ;;
    *) add=$arg ;;
  esac
done
case $command in
  install|i|add) ;;
  ci) frozen=1 ;;
  *) exit 0 ;;
esac

case $pm in
  npm) lock=package-lock.json; [ -e npm-shrinkwrap.json ] && lock=npm-shrinkwrap.json ;;
  yarn) lock=yarn.lock ;;
  pnpm) lock=pnpm-lock.yaml ;;
  bun) lock=bun.lock; [ -e bun.lockb ] && lock=bun.lockb ;;
esac

if [ -n "$add" ]; then
  name=${add%@*}
  version=1.0.0
  case $add in *@*) version=${add#*@} ;; esac
  if [ -n "$save" ]; then
    grep -v "\"$name\": " package.json | awk -v line="    \"$name\": \"$version\"," \
      '{ print } /"dependencies": \{/ { print line }' > "$HOME/package.json.$$"
    cat "$HOME/package.json.$$" > package.json
  fi
fi

wanted=$(cat package.json packages/*/package.json apps/*/package.json packages/*/*/package.json 2>/dev/null |
  sed -n '/[dD]ependencies"/,/}/s/^ *"\([^"]*\)": "\([^"]*\)".*/\1 \2/p' | sort -u |
  while read -r name range; do
    version=$(sed -n "s/.*\"node_modules\/$name\": { \"range\": \"$range\", \"version\": \"\([^\"]*\)\" }.*/\1/p" "$lock" 2>/dev/null)
    [ -n "$version" ] || version=${range#^}
    echo "$name $range $version"
  done)
new_lock=$(
  printf '{\n  "packages": {\n'
  echo "$wanted" | while read -r name range version; do
    [ -n "$name" ] && printf '    "node_modules/%s": { "range": "%s", "version": "%s" },\n' "$name" "$range" "$version"
  done
  printf '    "": {}\n  }\n}\n'
)
stale=
[ "$new_lock" = "$(cat "$lock" 2>/dev/null)" ] || stale=1

if [ -d "$HOME/next" ]; then
  mv "$HOME/next" "$HOME/next.$$"
  cp "$HOME/next.$$"/* .
fi
if [ -n "$frozen$stale" ] && [ "$frozen" = "$stale" ]; then
  echo 'the lockfile is out of date' >&2
  exit 1
fi
if [ -e "$HOME/fail" ]; then
  mkdir -p node_modules/partial
  echo 'network error' >&2
  exit 1
fi
if [ -e "$HOME/slow" ] || [ -e "$HOME/cleanup" ]; then
  # bash, which is /bin/sh on macOS, ignores SIGINT without a trap if the running child isn't killed by it
  trap 'trap - INT; kill -INT $$' INT
  [ -e "$HOME/cleanup" ] && trap 'sleep 0.3; mkdir -p node_modules/partial; exit 130' INT
  mkdir -p node_modules/partial
  touch "$HOME/started"
  i=0
  while [ ! -e "$HOME/go" ] && [ $i -lt 200 ]; do sleep 0.05; i=$((i + 1)); done
fi

mkdir -p node_modules
if [ -n "$save" ]; then
  for dir in node_modules/*/; do
    name=$(basename "$dir")
    echo "$wanted" | grep -q "^$name " || rm -rf "node_modules/$name"
  done
else
  wanted="$wanted
$name $version $version"
fi
echo "$wanted" | while read -r name range version; do
  [ -n "$name" ] || continue
  [ "$(cat "node_modules/$name/version" 2>/dev/null)" = "$version" ] && continue
  rm -rf "node_modules/$name"
  mkdir -p "node_modules/$name"
  echo "$version" > "node_modules/$name/version"
  echo "$id" > "node_modules/$name/built"
done
case $pm in
  npm) echo "$wanted" > node_modules/.package-lock.json ;;
  yarn) echo "$wanted" > node_modules/.yarn-integrity ;;
  pnpm) echo "$wanted" > node_modules/.modules.yaml ;;
esac
[ -z "$stale" ] || [ -z "$save" ] || echo "$new_lock" > "$lock"
echo 'added some packages'
"#;

type Deps<'a> = &'a [(&'a str, &'a str)];

const A: Deps = &[("foo", "1.0.0")];
const B: Deps = &[("foo", "2.0.0")];
const C: Deps = &[("foo", "3.0.0")];

const CONFIG: &str = ".config/syncnm/config.toml";

struct Env {
  temp_dir: TempDir,
}

impl Env {
  fn new() -> Self {
    let env = Self {
      temp_dir: TempDir::new().unwrap(),
    };
    fs::create_dir(env.path("bin")).unwrap();
    for name in ["npm", "yarn", "pnpm", "bun"] {
      let path = env.path("bin").join(name);
      fs::write(&path, FAKE_PACKAGE_MANAGER).unwrap();
      fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    symlink(env!("CARGO_BIN_EXE_syncnm"), env.path("bin/syncnm")).unwrap();
    // what's confirmed is tested separately
    env.write(CONFIG, "[install]\nconfirm = false\n");
    env
  }

  /// An npm project "project" whose dependencies are A, enabled and synced
  fn enabled() -> Self {
    let env = Self::new();
    env.deps("project", A);
    env.enable("project");
    env
  }

  fn enable(&self, dir: &str) {
    let output = self.syncnm(dir, &["install"]);
    assert!(output.status.success(), "syncnm install: {:?}", output);
  }

  fn path(&self, path: &str) -> PathBuf {
    self.temp_dir.path().join(path)
  }

  fn write(&self, path: &str, contents: &str) {
    let path = self.path(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
  }

  fn remove(&self, path: &str) {
    fs::remove_file(self.path(path)).unwrap();
  }

  fn json(&self, path: &str, value: &Value) {
    self.write(path, &serde_json::to_string_pretty(value).unwrap());
  }

  /// Write package.json and package-lock.json, like `git switch`
  fn deps(&self, dir: &str, deps: Deps) {
    self.json(&format!("{dir}/package.json"), &package_json(deps));
    self.write(&format!("{dir}/package-lock.json"), &lockfile(deps));
  }

  fn command(&self, program: &str, dir: &str) -> Command {
    let mut command = Command::new(program);
    for (name, _) in std::env::vars_os() {
      if name.to_string_lossy().starts_with("XDG_") {
        command.env_remove(name);
      }
    }
    for name in [
      "SYNCNM_SHELL",
      "PROMPT_COMMAND",
      "ZDOTDIR",
      "BASH_ENV",
      "ENV",
    ] {
      command.env_remove(name);
    }
    command
      .current_dir(self.path(dir))
      .env("HOME", self.temp_dir.path())
      .env("TERM", "xterm")
      .env(
        "PATH",
        format!(
          "{}:{}",
          self.path("bin").display(),
          std::env::var("PATH").unwrap()
        ),
      );
    command
  }

  fn syncnm(&self, dir: &str, args: &[&str]) -> Output {
    self
      .command("syncnm", dir)
      .args(args)
      .stdin(Stdio::null())
      .output()
      .unwrap()
  }

  /// (package manager, directory) of each install
  fn calls(&self) -> Vec<(String, PathBuf)> {
    fs::read_to_string(self.path("calls"))
      .unwrap_or_default()
      .lines()
      .filter_map(|line| {
        let (pm, dir, args) = line.split('\t').collect_tuple().unwrap();
        let command = args.split(' ').next().unwrap();
        (command.is_empty() || ["install", "i", "ci", "add"].contains(&command))
          .then(|| (pm.to_string(), PathBuf::from(dir)))
      })
      .collect()
  }

  fn installs(&self) -> usize {
    self.calls().len()
  }

  /// The last install was run by the package manager in the directory
  fn assert_last_call(&self, pm: &str, dir: &str) {
    let dir = self.path(dir).canonicalize().unwrap();
    assert_eq!(self.calls().last(), Some(&(pm.to_string(), dir)));
  }

  fn read(&self, path: &str) -> Option<String> {
    fs::read_to_string(self.path(path))
      .ok()
      .map(|text| text.trim().to_string())
  }

  /// The directories in node_modules and their versions, such as "bar@1.0.0 foo@1.0.0"
  fn modules(&self, dir: &str) -> String {
    let node_modules = format!("{dir}/node_modules");
    fs::read_dir(self.path(&node_modules))
      .into_iter()
      .flatten()
      .map(|entry| entry.unwrap().file_name().into_string().unwrap())
      .filter(|name| !name.starts_with('.'))
      .sorted()
      .map(|name| {
        let version = self.read(&format!("{node_modules}/{name}/version"));
        format!("{name}@{}", version.unwrap_or_default())
      })
      .join(" ")
  }

  /// Identifies the install by which foo was installed
  fn built(&self, dir: &str) -> String {
    self
      .read(&format!("{dir}/node_modules/foo/built"))
      .expect("foo isn't installed")
  }

  fn wait_for(&self, path: &str) {
    let start = Instant::now();
    while !self.path(path).exists() {
      assert!(start.elapsed() < TIMEOUT, "{path} isn't created");
      thread::sleep(Duration::from_millis(5));
    }
  }

  fn shell(&self, shell: &str, dir: &str) -> Shell {
    self.shell_with(shell, dir, "", &readme_setup(shell))
  }

  /// Open a terminal with the configuration file `{before}{setup}`
  fn shell_with(&self, shell: &str, dir: &str, before: &str, setup: &str) -> Shell {
    let (rc, prompt) = match shell {
      "bash" => (
        ".bashrc",
        r#"PS1='@@P:$?@@'; PS2=
mark() { local s=$?; printf '@@%s@@\n' BEGIN; return $s; }"#,
      ),
      "zsh" => (
        ".zshrc",
        r#"PS1='@@P:%?@@'; PS2=; RPS1=; setopt no_prompt_sp no_prompt_cr no_beep
mark() { local s=$?; printf '@@%s@@\n' BEGIN; return $s; }"#,
      ),
      "fish" => (
        ".config/fish/config.fish",
        r#"set -g fish_greeting
function fish_prompt; printf '@@P:%s@@' $status; end
function fish_right_prompt; end
function fish_title; end
function mark; set -l s $status; printf '@@%s@@\n' BEGIN; return $s; end"#,
      ),
      _ => unreachable!(),
    };
    // replaced at once, because another terminal may be reading it
    let new_rc = format!("{rc}.new");
    self.write(&new_rc, &format!("{prompt}\n{before}\n{setup}\nmark\n"));
    fs::rename(self.path(&new_rc), self.path(rc)).unwrap();
    Shell::spawn(self.command(shell, dir))
  }
}

fn readme_setup(shell: &str) -> String {
  match shell {
    "fish" => "syncnm hook fish | source".to_string(),
    _ => format!(r#"eval "$(syncnm hook {shell})""#),
  }
}

fn package_json(deps: Deps) -> Value {
  let deps: serde_json::Map<_, _> = deps
    .iter()
    .map(|(name, range)| (name.to_string(), json!(range)))
    .collect();
  json!({ "name": "project", "version": "1.0.0", "dependencies": deps })
}

/// In the same format as the fake package manager writes
fn lockfile(deps: Deps) -> String {
  let deps = deps.iter().map(|(name, range)| (*name, *range, *range));
  lockfile_with(&deps.collect_vec())
}

/// [(name, range, version)]
fn lockfile_with(deps: &[(&str, &str, &str)]) -> String {
  let lines = deps
    .iter()
    .map(|(name, range, version)| {
      format!(
        r#"    "node_modules/{name}": {{ "range": "{range}", "version": "{version}" }},{}"#,
        "\n"
      )
    })
    .join("");
  format!("{{\n  \"packages\": {{\n{lines}    \"\": {{}}\n  }}\n}}\n")
}

extern "C" {
  fn posix_openpt(flags: c_int) -> c_int;
  fn grantpt(fd: c_int) -> c_int;
  fn unlockpt(fd: c_int) -> c_int;
  fn ptsname(fd: c_int) -> *const c_char;
  fn setsid() -> c_int;
  fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
  fn fcntl(fd: c_int, command: c_int, ...) -> c_int;
}

const O_RDWR: c_int = 2;
const F_SETFD: c_int = 2;
const FD_CLOEXEC: c_int = 1;
#[cfg(target_os = "linux")]
const PTY: (c_int, c_ulong, c_ulong) = (0x100, 0x540e, 0x5414);
#[cfg(not(target_os = "linux"))]
const PTY: (c_int, c_ulong, c_ulong) = (0x20000, 0x2000_7461, 0x8008_7467);
const O_NOCTTY: c_int = PTY.0;
const TIOCSCTTY: c_ulong = PTY.1;
const TIOCSWINSZ: c_ulong = PTY.2;

/// (master, slave). The name returned from `ptsname` is overwritten by other threads.
fn open_pty() -> (File, File) {
  static LOCK: Mutex<()> = Mutex::new(());
  let _guard = LOCK.lock().unwrap_or_else(|error| error.into_inner());
  unsafe {
    let fd = posix_openpt(O_RDWR | O_NOCTTY);
    assert!(fd >= 0, "posix_openpt");
    let master = File::from_raw_fd(fd);
    fcntl(fd, F_SETFD, FD_CLOEXEC);
    assert!(grantpt(fd) == 0 && unlockpt(fd) == 0, "unlockpt");
    let name = CStr::from_ptr(ptsname(fd)).to_str().unwrap();
    let slave = File::options()
      .read(true)
      .write(true)
      .custom_flags(O_NOCTTY)
      .open(name)
      .unwrap();
    // wide enough not to wrap lines
    let size: [u16; 4] = [50, 500, 0, 0];
    ioctl(slave.as_raw_fd(), TIOCSWINSZ, size.as_ptr());
    (master, slave)
  }
}

/// What happened between the end of a command and the next prompt
#[derive(Debug)]
struct Step {
  /// Displayed by the hook
  text: String,
  /// `$?` in the prompt
  status: i32,
}

impl Step {
  #[track_caller]
  fn assert_silent(&self) {
    assert_eq!(self.text, "", "something is displayed");
  }
}

/// An interactive shell on a terminal
struct Shell {
  child: Child,
  master: File,
  output: Arc<Mutex<Vec<u8>>>,
  /// How much of the output has been consumed
  position: usize,
  /// The end of the last question which was answered
  answered: usize,
  prompt: Regex,
  escape: Regex,
}

impl Shell {
  fn spawn(mut command: Command) -> Self {
    let (master, slave) = open_pty();
    command
      .arg("-i")
      .stdin(slave.try_clone().unwrap())
      .stdout(slave.try_clone().unwrap())
      .stderr(slave);
    unsafe {
      command.pre_exec(|| {
        if setsid() < 0 || ioctl(0, TIOCSCTTY, 0) < 0 {
          return Err(std::io::Error::last_os_error());
        }
        Ok(())
      });
    }
    let child = command.spawn().unwrap();
    let output = Arc::new(Mutex::new(Vec::new()));
    let mut reader = master.try_clone().unwrap();
    let shared = output.clone();
    thread::spawn(move || {
      let mut buffer = [0; 4096];
      while let Ok(length @ 1..) = reader.read(&mut buffer) {
        let chunk = &buffer[..length];
        // fish 4 waits for the answer of the terminal (Primary Device Attribute)
        if chunk.windows(3).any(|bytes| bytes == b"\x1b[c")
          || chunk.windows(4).any(|bytes| bytes == b"\x1b[0c")
        {
          let _ = reader.write_all(b"\x1b[?62c");
        }
        shared.lock().unwrap().extend_from_slice(chunk);
      }
    });
    Self {
      child,
      master,
      output,
      position: 0,
      answered: 0,
      prompt: Regex::new(r"(?s)@@BEGIN@@(.*?)@@P:(\d+)@@").unwrap(),
      escape: Regex::new(
        r"(?x) \x1b\][^\x07\x1b]*(\x07|\x1b\\) | \x1bP[^\x1b]*\x1b\\ | \x1b\[[0-?]*[\ -/]*[@-~]
          | \x1b[\ -/]*[0-~] | [\x00-\x08\x0e-\x1a] | ⏎",
      )
      .unwrap(),
    }
  }

  fn send(&mut self, text: &str) {
    self.master.write_all(text.as_bytes()).unwrap();
  }

  /// Wait for the question of syncnm, and answer it
  #[track_caller]
  fn answer(&mut self, answer: &str) {
    let start = Instant::now();
    loop {
      let output = {
        let output = self.output.lock().unwrap();
        String::from_utf8_lossy(&output[self.position.max(self.answered)..]).into_owned()
      };
      if output.contains("[Y/n] ") {
        break;
      }
      assert!(start.elapsed() < TIMEOUT, "not asked: {output:?}");
      thread::sleep(Duration::from_millis(5));
    }
    // `wait` needs the output before the question
    self.answered = self.output.lock().unwrap().len();
    self.send(answer);
  }

  /// Wait for the prompt after the command
  #[track_caller]
  fn wait(&mut self) -> Step {
    let start = Instant::now();
    loop {
      let output = {
        let output = self.output.lock().unwrap();
        String::from_utf8_lossy(&output[self.position..]).into_owned()
      };
      if let Some(captures) = self.prompt.captures(&output) {
        self.position = self.output.lock().unwrap().len();
        let text = self.escape.replace_all(&captures[1], "");
        return Step {
          text: text.trim().to_string(),
          status: captures[2].parse().unwrap(),
        };
      }
      assert!(
        start.elapsed() < TIMEOUT,
        "the prompt isn't displayed: {output:?}"
      );
      thread::sleep(Duration::from_millis(5));
    }
  }

  /// Type a command without waiting for the prompt
  fn start(&mut self, command: &str) {
    self.send(&format!("{command}; mark\r"));
  }

  #[track_caller]
  fn run(&mut self, command: &str) -> Step {
    self.start(command);
    self.wait()
  }

  /// Go to the next prompt without doing anything
  #[track_caller]
  fn enter(&mut self) -> Step {
    self.send("mark\r");
    self.wait()
  }

  fn interrupt(&mut self) {
    self.send("\x03");
  }
}

impl Drop for Shell {
  fn drop(&mut self) {
    let _ = self.child.kill();
    let _ = self.child.wait();
  }
}

fn is_available(shell: &str) -> bool {
  let result = Command::new(shell)
    .args(["-c", "exit 0"])
    .stdin(Stdio::null())
    .status();
  let available = result.is_ok_and(|status| status.success());
  if !available {
    assert_ne!(shell, "bash", "bash is required");
    println!("skipped: {shell} isn't installed");
  }
  available
}

/// Define a test for each shell
macro_rules! test_in_shells {
  ($name:ident, $test:expr) => {
    mod $name {
      use super::*;
      #[test]
      fn bash() {
        $test("bash");
      }
      #[test]
      fn zsh() {
        if is_available("zsh") {
          $test("zsh");
        }
      }
      #[test]
      fn fish() {
        if is_available("fish") {
          $test("fish");
        }
      }
    }
  };
}

// ---- 1. In a project where `syncnm install` hasn't been run, nothing is executed or displayed

test_in_shells!(spec_01_nothing_happens_until_enabled, |shell: &str| {
  let env = Env::new();
  env.deps("project", A);
  let mut session = env.shell(shell, "project");
  session.wait().assert_silent();
  env.deps("project", B);
  session.enter().assert_silent();
  assert_eq!(env.installs(), 0);
  assert!(!env.path("project/node_modules").exists());

  // it does in the same terminal once enabled
  session.run("syncnm install");
  assert_eq!(env.installs(), 1);
  assert_eq!(env.modules("project"), "foo@2.0.0");
  env.deps("project", C);
  session.enter();
  assert_eq!(env.installs(), 2);
});

/// Errors aren't displayed, either
#[test]
fn spec_01_broken_project_is_silent_until_enabled() {
  let env = Env::new();
  // the package manager can't be determined
  env.json("unknown/package.json", &package_json(A));
  env.write("conflict/package.json", "<<<<<<< HEAD");
  env.write("conflict/package-lock.json", "<<<<<<< HEAD");
  env.write("empty/README.md", "");
  let mut session = env.shell("bash", ".");
  session.wait().assert_silent();
  for dir in ["unknown", "conflict", "empty"] {
    let step = session.run(&format!("cd ~/{dir}"));
    step.assert_silent();
    assert_eq!(step.status, 0);
  }
  assert_eq!(env.installs(), 0);

  // displayed once enabled
  env.write("unknown/package-lock.json", &lockfile(A));
  session.run("cd ~/unknown").assert_silent();
  session.run("syncnm install");
  assert_eq!(env.installs(), 1);
  env.remove("unknown/package-lock.json");
  env.json("unknown/package.json", &package_json(B));
  assert_ne!(session.enter().text, "", "no error is displayed");
}

/// `syncnm run` syncs once "regardless of the hook"
#[test]
fn spec_01_run_does_not_enable() {
  let env = Env::new();
  env.deps("project", A);
  let mut session = env.shell("bash", "project");
  session.wait();
  session.run("syncnm run");
  assert_eq!(env.installs(), 1);
  assert_eq!(env.modules("project"), "foo@1.0.0");
  env.deps("project", B);
  session.enter().assert_silent();
  assert_eq!(env.installs(), 1);
}

/// Neither a directory with the same prefix, a copy, nor a project inside is enabled
#[test]
fn spec_01_enabling_does_not_affect_other_projects() {
  let env = Env::enabled();
  let status = env
    .command("cp", ".")
    .args(["-R", "project", "project-2"])
    .status();
  assert!(status.unwrap().success());
  env.deps("project-2", B);
  env.deps("project/examples/inner", B);

  let mut session = env.shell("bash", "project-2");
  session.wait().assert_silent();
  assert_eq!(env.modules("project-2"), "foo@1.0.0");
  session.run("cd ../project/examples/inner").assert_silent();
  assert_eq!(env.installs(), 1);

  env.deps("project", B);
  session.run("cd ~/project");
  assert_eq!(env.installs(), 2);
  env.assert_last_call("npm", "project");
}

/// `git worktree remove` or `rm -rf` in another terminal
#[test]
fn spec_01_current_directory_is_removed() {
  let env = Env::new();
  env.deps("project", A);
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  fs::remove_dir_all(env.path("project")).unwrap();
  session.enter().assert_silent();
  assert_eq!(env.installs(), 0);
}

// ---- 2. When dependencies change (package.json or the lockfile), install runs exactly once at the
// ---- next prompt. If nothing changed, nothing is displayed

test_in_shells!(spec_02_install_once_at_next_prompt, |shell: &str| {
  let env = Env::new();
  env.deps("project", A);
  let mut session = env.shell(shell, "project");
  session.wait();
  session.run("syncnm install").assert_silent();
  session.enter().assert_silent();
  assert_eq!(env.installs(), 1);

  env.deps("project", B);
  session.enter();
  assert_eq!(env.installs(), 2);
  assert_eq!(env.modules("project"), "foo@2.0.0");
  for _ in 0..3 {
    session.enter().assert_silent();
  }
  assert_eq!(env.installs(), 2);
});

/// The package manager updates the lockfile, which isn't another change
#[test]
fn spec_02_only_package_json_changes() {
  let env = Env::enabled();
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  let before = env.read("project/package-lock.json");
  env.json("project/package.json", &package_json(B));
  session.enter();
  assert_eq!(env.installs(), 2);
  assert_eq!(env.modules("project"), "foo@2.0.0");
  assert_ne!(env.read("project/package-lock.json"), before);
  session.enter().assert_silent();
  assert_eq!(env.installs(), 2);
}

#[test]
fn spec_02_only_lockfile_changes() {
  let env = Env::new();
  env.json("project/package.json", &package_json(&[("foo", "^1.0.0")]));
  env.write(
    "project/package-lock.json",
    &lockfile_with(&[("foo", "^1.0.0", "1.0.0")]),
  );
  env.enable("project");
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  env.write(
    "project/package-lock.json",
    &lockfile_with(&[("foo", "^1.0.0", "1.2.3")]),
  );
  session.enter();
  assert_eq!(env.installs(), 2);
  assert_eq!(env.modules("project"), "foo@1.2.3");
  session.enter().assert_silent();
  assert_eq!(env.installs(), 2);
}

/// The lockfile created by the first install isn't a change
#[test]
fn spec_02_lockfile_is_created_by_install() {
  let env = Env::new();
  let mut package = package_json(A);
  package["packageManager"] = json!("npm@10.0.0");
  env.json("project/package.json", &package);
  env.enable("project");
  assert!(env.path("project/package-lock.json").exists());
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  assert_eq!(env.installs(), 1);
  package["dependencies"]["foo"] = json!("2.0.0");
  env.json("project/package.json", &package);
  session.enter();
  session.enter().assert_silent();
  assert_eq!(env.installs(), 2);
}

#[test]
fn spec_02_edits_unrelated_to_dependencies_are_ignored() {
  let env = Env::enabled();
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();

  let mut package = package_json(A);
  package["version"] = json!("1.1.0");
  package["description"] = json!("foo 2.0.0");
  package["scripts"] = json!({ "test": "jest" });
  env.json("project/package.json", &package);
  session.enter().assert_silent();
  // formatting
  env.write("project/package.json", &format!("{package}\n\n"));
  session.enter().assert_silent();
  // only the modification time
  env.write("project/package-lock.json", &lockfile(A));
  session.enter().assert_silent();
  assert_eq!(env.installs(), 1);

  package["dependencies"]["foo"] = json!("2.0.0");
  env.json("project/package.json", &package);
  session.enter();
  assert_eq!(env.installs(), 2);
}

#[test]
fn spec_02_every_kind_of_dependencies() {
  let env = Env::enabled();
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  let mut package = package_json(A);
  let kinds = [
    "devDependencies",
    "optionalDependencies",
    "peerDependencies",
  ];
  for (index, kind) in kinds.iter().enumerate() {
    let name = kind.to_lowercase();
    package[*kind] = json!({ name.as_str(): "1.0.0" });
    env.json("project/package.json", &package);
    session.enter();
    assert_eq!(env.installs(), index + 2, "{kind} is added");
    assert!(env.modules("project").contains(&name));
    session.enter().assert_silent();
    assert_eq!(env.installs(), index + 2);
  }
}

/// `overrides` of npm changes which versions are installed without touching `dependencies`
#[test]
fn spec_02_overrides_are_dependencies() {
  let env = Env::enabled();
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  let mut package = package_json(A);
  package["overrides"] = json!({ "bar": "1.0.0" });
  env.json("project/package.json", &package);
  session.enter();
  assert_eq!(env.installs(), 2);
  session.enter().assert_silent();
  assert_eq!(env.installs(), 2);
}

/// The first prompt of a new terminal is also "the next prompt"
#[test]
fn spec_02_new_terminal() {
  let env = Env::enabled();
  env.deps("project", B);
  let mut session = env.shell("bash", "project");
  session.wait();
  assert_eq!(env.installs(), 2);
  session.enter().assert_silent();
  assert_eq!(env.installs(), 2);
}

/// `git pull` in another terminal while the install for B is running
#[test]
fn spec_02_change_while_installing() {
  let env = Env::enabled();
  env.write("slow", "");
  env.deps("project", B);
  let mut session = env.shell("bash", "project");
  env.wait_for("started");
  env.deps("project", C);
  env.write("go", "");
  session.wait();
  let step = session.enter();
  assert_eq!(env.modules("project"), "foo@3.0.0", "{step:?}");
  assert_eq!(env.installs(), 3);
  session.enter().assert_silent();
  assert_eq!(env.installs(), 3);

  // node_modules for C isn't taken for the one for B
  env.deps("project", B);
  session.enter();
  assert_eq!(env.modules("project"), "foo@2.0.0");
}

#[test]
fn spec_02_two_terminals_at_the_same_prompt() {
  let env = Env::enabled();
  let mut first = env.shell("bash", "project");
  let mut second = env.shell("bash", "project");
  first.wait().assert_silent();
  second.wait().assert_silent();

  env.write("slow", "");
  env.deps("project", B);
  first.start("true");
  env.wait_for("started");
  second.start("true");
  // enough for the second one to start another install
  thread::sleep(Duration::from_millis(500));
  env.write("go", "");
  first.wait();
  second.wait();
  assert_eq!(env.installs(), 2);
  assert_eq!(env.modules("project"), "foo@2.0.0");
  first.enter().assert_silent();
  second.enter().assert_silent();
  assert_eq!(env.installs(), 2);
}

/// Plug'n'Play of Yarn, or a project without dependencies
#[test]
fn spec_02_node_modules_is_not_created() {
  let env = Env::new();
  env.write(
    "bin/yarn",
    r#"#!/bin/sh
printf 'yarn\t%s\t%s\n' "$(pwd -P)" "$*" >> "$HOME/calls"
touch .pnp.cjs
"#,
  );
  let checkout = |deps: Deps| {
    env.json("project/package.json", &package_json(deps));
    env.write("project/yarn.lock", &lockfile(deps));
  };
  checkout(A);
  env.enable("project");
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  assert_eq!(env.installs(), 1);
  checkout(B);
  session.enter();
  assert_eq!(env.installs(), 2);
  session.enter().assert_silent();
  session.enter().assert_silent();
  assert_eq!(env.installs(), 2);
}

/// `git merge` conflicts, and they're resolved later
#[test]
fn spec_02_conflict_is_resolved() {
  let env = Env::enabled();
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  let conflict = |text: &str| format!("<<<<<<< HEAD\n{text}=======\n{text}>>>>>>> topic\n");
  for (deps, installs) in [(A, 1), (B, 2)] {
    env.write("project/package.json", &conflict("  \"foo\": \"1.0.0\"\n"));
    env.write("project/package-lock.json", &conflict(&lockfile(A)));
    session.enter();
    session.enter().assert_silent();
    env.deps("project", deps);
    session.enter();
    assert_eq!(env.installs(), installs);
    session.enter().assert_silent();
    assert_eq!(env.installs(), installs);
  }
  assert_eq!(env.modules("project"), "foo@2.0.0");
}

// ---- 3. The package manager is determined by the lockfile, and `packageManager` in package.json
// ---- takes precedence if present. If it can't be determined, an error is displayed only once

#[test]
fn spec_03_determined_by_lockfile() {
  for (file, pm) in [
    ("package-lock.json", "npm"),
    ("npm-shrinkwrap.json", "npm"),
    ("yarn.lock", "yarn"),
    ("pnpm-lock.yaml", "pnpm"),
    ("bun.lock", "bun"),
    ("bun.lockb", "bun"),
  ] {
    let env = Env::new();
    env.json("project/package.json", &package_json(A));
    env.write(&format!("project/{file}"), &lockfile(A));
    env.enable("project");
    env.assert_last_call(pm, "project");
    let mut session = env.shell("bash", "project");
    session.wait().assert_silent();
    env.json("project/package.json", &package_json(B));
    env.write(&format!("project/{file}"), &lockfile(B));
    session.enter();
    env.assert_last_call(pm, "project");
    assert_eq!(env.installs(), 2, "{file}");
    assert_eq!(env.modules("project"), "foo@2.0.0", "{file}");
    session.enter().assert_silent();
    assert_eq!(env.installs(), 2, "{file}");
  }
}

#[test]
fn spec_03_package_manager_field_takes_precedence() {
  for (field, pm) in [
    ("npm@10.0.0", "npm"),
    ("yarn@4.1.0", "yarn"),
    ("pnpm@9.0.0+sha512.0123abcd", "pnpm"),
    ("bun@1.1.0", "bun"),
  ] {
    let env = Env::new();
    let file = if pm == "npm" {
      "yarn.lock"
    } else {
      "package-lock.json"
    };
    let mut package = package_json(A);
    package["packageManager"] = json!(field);
    env.json("project/package.json", &package);
    env.write(&format!("project/{file}"), &lockfile(A));
    env.enable("project");
    env.assert_last_call(pm, "project");
    let mut session = env.shell("bash", "project");
    session.wait().assert_silent();
    package["dependencies"]["foo"] = json!("2.0.0");
    env.json("project/package.json", &package);
    session.enter();
    env.assert_last_call(pm, "project");
    assert_eq!(env.installs(), 2, "{field}");
    session.enter().assert_silent();
  }
}

/// The project moves from npm to pnpm
#[test]
fn spec_03_package_manager_is_switched() {
  let env = Env::enabled();
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  env.remove("project/package-lock.json");
  // it's never the same as package-lock.json in practice
  let lock = lockfile(A).replace('{', "{ ");
  env.write("project/pnpm-lock.yaml", &lock);
  session.enter();
  env.assert_last_call("pnpm", "project");
  assert_eq!(env.installs(), 2);
  session.enter().assert_silent();
  assert_eq!(env.installs(), 2);
}

test_in_shells!(spec_03_unknown_is_reported_once, |shell: &str| {
  let env = Env::enabled();
  let mut session = env.shell(shell, "project");
  session.wait().assert_silent();
  env.remove("project/package-lock.json");
  env.json("project/package.json", &package_json(B));
  assert_ne!(session.enter().text, "", "no error is displayed");
  session.enter().assert_silent();
  fs::create_dir(env.path("project/src")).unwrap();
  session.run("cd src").assert_silent();
  session.run("cd ~").assert_silent();
  session.run("cd project").assert_silent();
  assert_eq!(env.installs(), 1);

  // it works again after a lockfile is added
  env.write("project/yarn.lock", &lockfile(B));
  session.enter();
  env.assert_last_call("yarn", "project");
  assert_eq!(env.installs(), 2);
});

/// An unsupported `packageManager` is ignored, so that the lockfile determines it
#[test]
fn spec_03_unsupported_package_manager_with_lockfile() {
  let env = Env::enabled();
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  let mut package = package_json(B);
  package["packageManager"] = json!("cnpm@9.0.0");
  env.deps("project", B);
  env.json("project/package.json", &package);
  session.enter();
  assert_eq!(env.installs(), 2);
  env.assert_last_call("npm", "project");
  assert_eq!(env.modules("project"), "foo@2.0.0");
  session.enter().assert_silent();
  assert_eq!(env.installs(), 2);
}

#[test]
fn spec_03_unsupported_package_manager_without_lockfile_is_reported_once() {
  let env = Env::enabled();
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  let mut package = package_json(B);
  package["packageManager"] = json!("cnpm@9.0.0");
  env.json("project/package.json", &package);
  env.remove("project/package-lock.json");
  assert_ne!(session.enter().text, "", "no error is displayed");
  session.enter().assert_silent();
  assert_eq!(env.installs(), 1);
}

/// package-lock.json was committed by mistake in a project of pnpm
#[test]
fn spec_03_multiple_lockfiles_with_package_manager_field() {
  let env = Env::new();
  let mut package = package_json(&[("foo", "^1.0.0")]);
  package["packageManager"] = json!("pnpm@9.0.0");
  env.json("project/package.json", &package);
  let lock = |version: &str| lockfile_with(&[("foo", "^1.0.0", version)]);
  env.write("project/package-lock.json", &lock("1.0.0"));
  env.write("project/pnpm-lock.yaml", &lock("1.0.0"));
  env.enable("project");
  env.assert_last_call("pnpm", "project");
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();

  env.write("project/pnpm-lock.yaml", &lock("1.2.3"));
  session.enter();
  assert_eq!(env.installs(), 2);
  env.assert_last_call("pnpm", "project");
  assert_eq!(env.modules("project"), "foo@1.2.3");
  session.enter().assert_silent();
  assert_eq!(env.installs(), 2);
}

/// An error doesn't hide another one, which has never been displayed
#[test]
fn spec_03_unknown_is_reported_after_another_error() {
  let env = Env::enabled();
  env.deps("other", A);
  env.enable("other");
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  env.write("fail", "");
  env.deps("project", B);
  assert_ne!(session.enter().text, "", "no error is displayed");
  session.enter().assert_silent();

  // the dependencies are the same as those of the failure
  env.remove("project/package-lock.json");
  assert_ne!(session.enter().text, "", "no error is displayed");
  session.enter().assert_silent();

  // the same error in another project
  env.remove("other/package-lock.json");
  env.json("other/package.json", &package_json(B));
  assert_ne!(session.run("cd ../other").text, "", "no error is displayed");
  session.enter().assert_silent();
  assert_eq!(env.installs(), 3);
}

// ---- 4. It works in subdirectories, and right after moving to another project

test_in_shells!(spec_04_subdirectory_and_another_project, |shell: &str| {
  let env = Env::enabled();
  env.deps("other", A);
  env.enable("other");
  fs::create_dir_all(env.path("project/src/components")).unwrap();
  assert_eq!(env.installs(), 2);

  let mut session = env.shell(shell, "project/src/components");
  session.wait().assert_silent();
  env.deps("project", B);
  session.enter();
  assert_eq!(env.installs(), 3);
  env.assert_last_call("npm", "project");
  assert_eq!(env.modules("project"), "foo@2.0.0");
  assert!(!env.path("project/src/components/node_modules").exists());
  session.run("cd ..").assert_silent();
  session.run("cd ..").assert_silent();

  // changes in a project aren't synced until moving there
  env.deps("other", B);
  session.enter().assert_silent();
  assert_eq!(env.installs(), 3);
  session.run("cd ../other");
  assert_eq!(env.installs(), 4);
  env.assert_last_call("npm", "other");
  session.enter().assert_silent();
  session.run("cd ../project").assert_silent();
  assert_eq!(env.installs(), 4);
});

test_in_shells!(spec_04_path_with_special_characters, |shell: &str| {
  let env = Env::new();
  let dir = "it's my $HOME project (1)";
  env.deps(dir, A);
  env.write(&format!("{dir}/a b/c"), "");
  env.enable(dir);
  let mut session = env.shell(shell, dir);
  session.wait().assert_silent();
  env.deps(dir, B);
  session.run("cd 'a b'");
  assert_eq!(env.installs(), 2);
  env.assert_last_call("npm", dir);
  assert_eq!(env.modules(dir), "foo@2.0.0");
  env.deps(dir, A);
  session.enter();
  assert_eq!(env.modules(dir), "foo@1.0.0");
  session.enter().assert_silent();
  assert_eq!(env.installs(), 2);
});

/// Enabled by a relative path, and visited through a symbolic link
#[test]
fn spec_04_relative_path_and_symlink() {
  let env = Env::new();
  env.deps("work/project", A);
  fs::create_dir(env.path("work/project/src")).unwrap();
  symlink(env.path("work/project"), env.path("link")).unwrap();
  let output = env.syncnm("work", &["install", "project"]);
  assert!(output.status.success(), "{output:?}");
  env.assert_last_call("npm", "work/project");

  let mut session = env.shell("bash", ".");
  session.wait().assert_silent();
  session.run("cd link/src").assert_silent();
  assert_eq!(env.installs(), 1);
  env.deps("work/project", B);
  session.enter();
  assert_eq!(env.installs(), 2);
  env.assert_last_call("npm", "work/project");
  session.run("cd ~/work/project").assert_silent();
  assert_eq!(env.installs(), 2);
}

// ---- 5. Going back to previous dependencies restores node_modules without running install

test_in_shells!(spec_05_restore_without_install, |shell: &str| {
  let env = Env::enabled();
  let mut session = env.shell(shell, "project");
  session.wait().assert_silent();
  let a = env.built("project");
  env.deps("project", B);
  session.enter();
  let b = env.built("project");
  assert_ne!(a, b);
  assert_eq!(env.installs(), 2);

  // back and forth
  for (deps, modules, built) in [
    (A, "foo@1.0.0", &a),
    (B, "foo@2.0.0", &b),
    (A, "foo@1.0.0", &a),
  ] {
    env.deps("project", deps);
    session.enter();
    assert_eq!(env.modules("project"), modules);
    assert_eq!(&env.built("project"), built);
    session.enter().assert_silent();
  }
  assert_eq!(env.installs(), 2);
});

#[test]
fn spec_05_restore_older_than_the_last() {
  let env = Env::enabled();
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  let a = env.built("project");
  for deps in [B, C] {
    env.deps("project", deps);
    session.enter();
  }
  assert_eq!(env.installs(), 3);
  env.deps("project", A);
  session.enter();
  assert_eq!(env.modules("project"), "foo@1.0.0");
  assert_eq!(env.built("project"), a);
  assert_eq!(env.installs(), 3);
}

/// The lockfile updated by the install for B is discarded as well by `git checkout`
#[test]
fn spec_05_restore_after_only_package_json_changed() {
  let env = Env::enabled();
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  let a = env.built("project");
  env.json("project/package.json", &package_json(B));
  session.enter();
  assert_eq!(env.installs(), 2);
  env.deps("project", A);
  session.enter();
  assert_eq!(env.built("project"), a);
  assert_eq!(env.installs(), 2);
}

/// Unrelated edits don't prevent it from being restored
#[test]
fn spec_05_restore_with_unrelated_edits() {
  let env = Env::enabled();
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  let a = env.built("project");
  env.deps("project", B);
  session.enter();
  let mut package = package_json(A);
  package["scripts"] = json!({ "test": "jest" });
  env.deps("project", A);
  env.json("project/package.json", &package);
  session.enter();
  assert_eq!(env.built("project"), a);
  assert_eq!(env.installs(), 2);
}

/// Another project with the same dependencies doesn't take the cache away
#[test]
fn spec_05_restore_is_independent_of_other_projects() {
  let env = Env::enabled();
  env.deps("other", C);
  env.enable("other");
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  let a = env.built("project");
  env.deps("project", B);
  session.enter();
  env.deps("other", A);
  session.run("cd ../other");
  assert_eq!(env.modules("other"), "foo@1.0.0");
  let count = env.installs();

  env.deps("project", A);
  session.run("cd ../project");
  assert_eq!(env.built("project"), a);
  assert_eq!(env.modules("other"), "foo@1.0.0");
  assert_eq!(env.installs(), count);
}

/// `rm -rf node_modules` and `git switch`: nothing is mistaken for node_modules of A
#[test]
fn spec_05_going_back_after_node_modules_is_removed() {
  let env = Env::enabled();
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  fs::remove_dir_all(env.path("project/node_modules")).unwrap();
  env.deps("project", B);
  session.enter();
  assert_eq!(env.installs(), 2);
  assert_eq!(env.modules("project"), "foo@2.0.0");
  env.deps("project", A);
  session.enter();
  assert_eq!(env.modules("project"), "foo@1.0.0");
  session.enter().assert_silent();
}

// ---- 6. After install fails or is interrupted by Ctrl-C, it isn't retried automatically until
// ---- dependencies change. `syncnm run` retries

test_in_shells!(spec_06_failure_is_not_retried, |shell: &str| {
  let env = Env::enabled();
  let mut session = env.shell(shell, "project");
  session.wait().assert_silent();
  env.write("fail", "");
  env.deps("project", B);
  assert_ne!(session.enter().text, "", "no error is displayed");
  assert_eq!(env.installs(), 2);
  // the previous one is put back
  assert_eq!(env.modules("project"), "foo@1.0.0");
  session.enter().assert_silent();
  // even after the network recovered
  env.remove("fail");
  session.enter().assert_silent();
  assert_eq!(env.installs(), 2);

  session.run("syncnm run").assert_silent();
  assert_eq!(env.installs(), 3);
  assert_eq!(env.modules("project"), "foo@2.0.0");
  session.enter().assert_silent();
  assert_eq!(env.installs(), 3);
});

#[test]
fn spec_06_retried_after_dependencies_change() {
  let env = Env::enabled();
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  env.write("fail", "");
  env.deps("project", B);
  session.enter();
  // failed for each of them once
  env.deps("project", C);
  session.enter();
  session.enter().assert_silent();
  assert_eq!(env.installs(), 3);
  // failed again by hand
  session.run("syncnm run; echo $? > ~/status");
  assert_ne!(env.read("status").unwrap(), "0");
  session.enter().assert_silent();
  assert_eq!(env.installs(), 4);

  env.remove("fail");
  env.deps("project", B);
  session.enter();
  assert_eq!(env.installs(), 5);
  assert_eq!(env.modules("project"), "foo@2.0.0");
}

/// A -> B (failed) -> A -> B
#[test]
fn spec_06_going_back_after_failure() {
  let env = Env::enabled();
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  let a = env.built("project");
  env.write("fail", "");
  env.deps("project", B);
  session.enter();
  assert_eq!(env.installs(), 2);
  env.remove("fail");

  env.deps("project", A);
  session.enter();
  assert_eq!(env.modules("project"), "foo@1.0.0");
  assert_eq!(env.built("project"), a);
  session.enter().assert_silent();
  assert_eq!(env.installs(), 2);

  env.deps("project", B);
  session.enter();
  assert_eq!(env.installs(), 3);
  assert_eq!(env.modules("project"), "foo@2.0.0");
}

/// `syncnm install` itself fails, but the project is enabled
#[test]
fn spec_06_first_install_fails() {
  let env = Env::new();
  env.deps("project", A);
  env.write("fail", "");
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  session.run("syncnm install");
  assert_eq!(env.installs(), 1);
  env.remove("fail");
  session.enter().assert_silent();
  assert_eq!(env.installs(), 1);
  env.deps("project", B);
  session.enter();
  assert_eq!(env.installs(), 2);
  assert_eq!(env.modules("project"), "foo@2.0.0");
}

/// Ctrl-C during `syncnm install` itself
#[test]
fn spec_06_first_install_is_interrupted() {
  let env = Env::new();
  env.deps("project", A);
  env.write("slow", "");
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  // `mark` in the same line may not be run after Ctrl-C
  session.send("syncnm install\r");
  env.wait_for("started");
  env.remove("slow");
  session.interrupt();
  session.enter().assert_silent();
  session.enter().assert_silent();
  assert_eq!(env.installs(), 1);
  session.run("syncnm run").assert_silent();
  assert_eq!(env.installs(), 2);
  assert_eq!(env.modules("project"), "foo@1.0.0");
}

/// The package manager isn't installed, or not in the version of Node.js in use
#[test]
fn spec_06_package_manager_is_not_found() {
  let env = Env::enabled();
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  // as if it didn't exist, without falling back to the real one on `PATH`
  env.write("bin/npm", "#!/nonexistent/sh\n");
  env.deps("project", B);
  assert_ne!(session.enter().text, "", "no error is displayed");
  assert_eq!(env.modules("project"), "foo@1.0.0");
  session.enter().assert_silent();
  env.write("bin/npm", FAKE_PACKAGE_MANAGER);
  session.enter().assert_silent();
  assert_eq!(env.installs(), 1);
  session.run("syncnm run").assert_silent();
  assert_eq!(env.installs(), 2);
  assert_eq!(env.modules("project"), "foo@2.0.0");
}

/// The second terminal which was waiting doesn't retry
#[test]
fn spec_06_failure_with_two_terminals() {
  let env = Env::enabled();
  let mut first = env.shell("bash", "project");
  let mut second = env.shell("bash", "project");
  first.wait().assert_silent();
  second.wait().assert_silent();
  // fails after `go`
  env.write(
    "bin/npm",
    r#"#!/bin/sh
printf 'npm\t%s\t%s\n' "$(pwd -P)" "$*" >> "$HOME/calls"
touch "$HOME/started"
i=0
while [ ! -e "$HOME/go" ] && [ $i -lt 200 ]; do sleep 0.05; i=$((i + 1)); done
exit 1
"#,
  );
  env.deps("project", B);
  first.start("true");
  env.wait_for("started");
  second.start("true");
  thread::sleep(Duration::from_millis(500));
  env.write("go", "");
  first.wait();
  second.wait();
  first.enter().assert_silent();
  second.enter().assert_silent();
  assert_eq!(env.installs(), 2);
}

fn assert_interrupted(shell: &str, mode: &str) {
  let env = Env::enabled();
  let mut session = env.shell(shell, "project");
  session.wait().assert_silent();
  let a = env.built("project");
  env.write(mode, "");
  env.deps("project", B);
  session.start("true");
  env.wait_for("started");
  session.interrupt();
  session.wait();
  assert_eq!(env.installs(), 2);
  // the previous one is put back
  assert_eq!(env.modules("project"), "foo@1.0.0");
  assert_eq!(env.built("project"), a);

  env.remove(mode);
  session.enter().assert_silent();
  session.enter().assert_silent();
  assert_eq!(env.installs(), 2);

  session.run("syncnm run").assert_silent();
  assert_eq!(env.installs(), 3);
  assert_eq!(env.modules("project"), "foo@2.0.0");
  // going back still works
  env.deps("project", A);
  session.enter();
  assert_eq!(env.built("project"), a);
  assert_eq!(env.installs(), 3);
}

test_in_shells!(spec_06_interrupted_by_ctrl_c, |shell: &str| {
  assert_interrupted(shell, "slow")
});

// npm takes a while to clean up after Ctrl-C
test_in_shells!(spec_06_interrupted_with_slow_cleanup, |shell: &str| {
  assert_interrupted(shell, "cleanup")
});

#[test]
fn spec_06_dependencies_change_after_interrupted() {
  let env = Env::enabled();
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  env.write("slow", "");
  env.deps("project", B);
  session.start("true");
  env.wait_for("started");
  session.interrupt();
  session.wait();
  env.remove("slow");
  env.deps("project", C);
  session.enter();
  assert_eq!(env.installs(), 3);
  assert_eq!(env.modules("project"), "foo@3.0.0");
  session.enter().assert_silent();
}

/// Dependencies changed to C while the install for B, which failed, was running
#[test]
fn spec_06_dependencies_change_during_failed_install() {
  let env = Env::enabled();
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  env.write("fail", "");
  env.deps("next", C);
  env.deps("project", B);
  session.enter();
  env.remove("fail");
  session.enter();
  assert_eq!(env.installs(), 3);
  assert_eq!(env.modules("project"), "foo@3.0.0");
  session.enter().assert_silent();
}

/// The install which failed may have broken node_modules, since it isn't cached with workspaces
#[test]
fn spec_06_going_back_after_failure_with_workspaces() {
  let env = Env::new();
  let write = |deps: Deps| {
    let mut package = package_json(deps);
    package["workspaces"] = json!(["packages/*"]);
    env.deps("project", deps);
    env.json("project/package.json", &package);
  };
  write(A);
  env.json("project/packages/x/package.json", &json!({ "name": "x" }));
  env.enable("project");
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  env.write("fail", "");
  write(B);
  session.enter();
  session.enter().assert_silent();
  assert_eq!(env.installs(), 2);
  env.remove("fail");
  write(A);
  session.enter();
  assert_eq!(env.modules("project"), "foo@1.0.0");
}

// ---- 7. What the user did by hand with `npm install foo` isn't broken, and isn't mixed into the
// ---- cache for the old dependencies

fn assert_installed_by_hand(pm: &str, lock: &str, command: &str) {
  let env = Env::new();
  let lock = format!("project/{lock}");
  let checkout = |deps: Deps| {
    env.json("project/package.json", &package_json(deps));
    env.write(&lock, &lockfile(deps));
  };
  checkout(A);
  env.enable("project");
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();

  session.run(command);
  let package = env.read("project/package.json").unwrap();
  let locked = env.read(&lock).unwrap();
  assert!(package.contains("\"bar\""), "{pm}: {package}");
  assert!(locked.contains("/bar\""), "{pm}: {locked}");
  assert_eq!(env.modules("project"), "bar@1.0.0 foo@1.0.0", "{pm}");
  session.enter().assert_silent();
  assert_eq!(env.read("project/package.json").unwrap(), package);
  // by hand, and at most once more by the hook
  assert!((2..=3).contains(&env.installs()), "{pm}");

  // `git stash`
  checkout(A);
  session.enter();
  assert_eq!(env.modules("project"), "foo@1.0.0", "{pm}");
  session.enter().assert_silent();

  // `git stash pop`
  env.write("project/package.json", &package);
  env.write(&lock, &locked);
  session.enter();
  assert_eq!(env.modules("project"), "bar@1.0.0 foo@1.0.0", "{pm}");
}

#[test]
fn spec_07_npm_install_by_hand() {
  assert_installed_by_hand("npm", "package-lock.json", "npm install bar");
}

#[test]
fn spec_07_yarn_add_by_hand() {
  assert_installed_by_hand("yarn", "yarn.lock", "yarn add bar");
}

#[test]
fn spec_07_pnpm_add_by_hand() {
  assert_installed_by_hand("pnpm", "pnpm-lock.yaml", "pnpm add bar");
}

#[test]
fn spec_07_bun_add_by_hand() {
  assert_installed_by_hand("bun", "bun.lock", "bun add bar");
}

/// Switched to B and installed by hand before the next prompt
#[test]
fn spec_07_switch_and_install_by_hand_in_a_command() {
  let env = Env::enabled();
  env.json("b/package.json", &package_json(B));
  env.write("b/package-lock.json", &lockfile(B));
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  session.run("cp ../b/* . && npm install");
  assert_eq!(env.modules("project"), "foo@2.0.0");
  session.enter().assert_silent();
  env.deps("project", A);
  session.enter();
  assert_eq!(env.modules("project"), "foo@1.0.0");
}

/// Dependencies aren't changed, but node_modules is
#[test]
fn spec_07_npm_install_no_save() {
  let env = Env::enabled();
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  session.run("npm install --no-save bar");
  session.enter();
  assert_eq!(env.modules("project"), "bar@1.0.0 foo@1.0.0");
  env.deps("project", B);
  session.enter();
  assert!(env.modules("project").contains("foo@2.0.0"));
  env.deps("project", A);
  session.enter();
  assert_eq!(env.modules("project"), "foo@1.0.0");
}

/// By hand after the automatic one failed
#[test]
fn spec_07_npm_install_by_hand_after_failure() {
  let env = Env::enabled();
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  env.write("fail", "");
  env.deps("project", B);
  session.enter();
  env.remove("fail");
  session.run("npm install");
  assert_eq!(env.modules("project"), "foo@2.0.0");
  session.enter().assert_silent();
  env.deps("project", A);
  session.enter();
  assert_eq!(env.modules("project"), "foo@1.0.0");
}

/// The one by the hook fails after the one by hand succeeded
#[test]
fn spec_07_npm_install_by_hand_before_failure() {
  let env = Env::enabled();
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  session.run("npm install bar && touch ~/fail");
  session.enter().assert_silent();
  let modules = env.modules("project");
  assert!(modules.contains("bar@1.0.0 foo@1.0.0"), "{modules}");
  env.remove("fail");
  env.deps("project", A);
  session.enter();
  assert_eq!(env.modules("project"), "foo@1.0.0");
}

// ---- 8. Dependency changes in child packages of workspaces are also detected

/// `child` is a directory of a child package, and `other` is not a child
fn assert_workspaces(env: &Env, pm: &str, child: &str, other: Option<&str>) {
  let bar = |version: &str| json!({ "name": "child", "version": "1.0.0", "dependencies": { "bar": version } });
  let package = format!("project/{child}/package.json");
  env.json(&package, &bar("1.0.0"));
  env.enable("project");
  assert_eq!(env.installs(), 1);

  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  env.json(&package, &bar("2.0.0"));
  session.enter();
  assert_eq!(env.installs(), 2, "a change in {child}");
  env.assert_last_call(pm, "project");
  session.enter().assert_silent();

  // in the directory of the child package
  session.run(&format!("cd {child}")).assert_silent();
  env.json(&package, &bar("3.0.0"));
  session.enter();
  assert_eq!(env.installs(), 3, "a change in {child}");
  env.assert_last_call(pm, "project");
  session.enter().assert_silent();

  let mut edited = bar("3.0.0");
  edited["scripts"] = json!({ "test": "jest" });
  env.json(&package, &edited);
  session.enter().assert_silent();
  if let Some(other) = other {
    env.json(&format!("project/{other}/package.json"), &bar("9.0.0"));
    session.enter().assert_silent();
  }
  assert_eq!(env.installs(), 3);
}

fn workspaces(pm: &str, lock: &str, workspaces: Value) -> Env {
  let env = Env::new();
  let mut package = package_json(A);
  package["workspaces"] = workspaces;
  package["packageManager"] = json!(format!("{pm}@9.0.0"));
  env.json("project/package.json", &package);
  env.write(&format!("project/{lock}"), &lockfile(A));
  env
}

#[test]
fn spec_08_npm_workspaces() {
  let env = workspaces("npm", "package-lock.json", json!(["packages/*"]));
  assert_workspaces(&env, "npm", "packages/x", Some("fixtures/x"));
}

#[test]
fn spec_08_workspaces_by_exact_path() {
  let env = workspaces("npm", "package-lock.json", json!(["./apps/web"]));
  assert_workspaces(&env, "npm", "apps/web", None);
}

#[test]
fn spec_08_yarn_workspaces_object() {
  let env = workspaces("yarn", "yarn.lock", json!({ "packages": ["packages/**"] }));
  // required by Yarn 1
  let mut package = package_json(A);
  package["private"] = json!(true);
  package["workspaces"] = json!({ "packages": ["packages/**"] });
  env.json("project/package.json", &package);
  assert_workspaces(&env, "yarn", "packages/group/x", None);
}

#[test]
fn spec_08_yarn_excluded_workspaces() {
  let env = Env::new();
  let mut package = package_json(A);
  package["private"] = json!(true);
  package["packageManager"] = json!("yarn@4.0.0");
  package["workspaces"] = json!(["packages/*", "!packages/y"]);
  env.json("project/package.json", &package);
  env.write("project/yarn.lock", &lockfile(A));
  assert_workspaces(&env, "yarn", "packages/x", Some("packages/y"));
}

#[test]
fn spec_08_bun_workspaces() {
  let env = workspaces("bun", "bun.lock", json!(["packages/*", "!packages/y"]));
  assert_workspaces(&env, "bun", "packages/x", Some("packages/y"));
}

#[test]
fn spec_08_pnpm_workspace() {
  let env = Env::new();
  env.json("project/package.json", &package_json(A));
  env.write("project/pnpm-lock.yaml", &lockfile(A));
  env.write(
    "project/pnpm-workspace.yaml",
    "# comment\npackages:\n  - 'apps/web'\n  - \"packages/**\"\n  - '!**/test/**'\n",
  );
  assert_workspaces(&env, "pnpm", "packages/x", Some("packages/x/test/y"));
}

#[test]
fn spec_08_child_is_added() {
  let env = workspaces("npm", "package-lock.json", json!(["packages/*"]));
  env.enable("project");
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  env.json(
    "project/packages/x/package.json",
    &package_json(&[("bar", "1.0.0")]),
  );
  session.enter();
  assert_eq!(env.installs(), 2);
  assert_eq!(env.modules("project"), "bar@1.0.0 foo@1.0.0");
  session.enter().assert_silent();

  // whether it's restored or installed again, node_modules is for the current dependencies
  env.write("project/package-lock.json", &lockfile(A));
  fs::remove_dir_all(env.path("project/packages/x")).unwrap();
  session.enter();
  assert_eq!(env.modules("project"), "foo@1.0.0");
}

// ---- 9. In bash / zsh / fish the exit status of the last command is preserved, and even if the
// ---- hook is loaded twice it works only once

test_in_shells!(spec_09_exit_status_is_preserved, |shell: &str| {
  let env = Env::enabled();
  let mut session = env.shell(shell, "project");
  session.wait().assert_silent();
  let variable = if shell == "fish" { "$status" } else { "$?" };
  let mut assert_status = |expected: i32, silent: bool| {
    let step = session.run(&format!("sh -c 'exit {expected}'"));
    assert_eq!(step.status, expected, "{step:?}");
    assert_eq!(step.text.is_empty(), silent, "{step:?}");
    session.run(&format!("echo {variable} > ~/status"));
    assert_eq!(env.read("status").unwrap(), expected.to_string());
  };
  // nothing to do
  assert_status(3, true);
  assert_status(0, true);
  // install
  env.deps("project", B);
  assert_status(4, false);
  assert_eq!(env.installs(), 2);
  // failure
  env.write("fail", "");
  env.deps("project", C);
  assert_status(0, false);
  assert_eq!(env.installs(), 3);
  assert_status(5, true);
});

// Dependencies change again during the install, so that the second hook would install at the same
// prompt
test_in_shells!(spec_09_loaded_twice, |shell: &str| {
  let env = Env::enabled();
  let setup = readme_setup(shell);
  let mut session = env.shell_with(shell, "project", "", &format!("{setup}\n{setup}"));
  session.wait().assert_silent();
  session.run(&setup).assert_silent();

  env.deps("next", C);
  env.deps("project", B);
  session.enter();
  assert_eq!(env.installs(), 2);
  session.enter();
  assert_eq!(env.installs(), 3);
  assert_eq!(env.modules("project"), "foo@3.0.0");
  session.enter().assert_silent();
  assert_eq!(session.run("sh -c 'exit 3'").status, 3);
});

/// Valid in bash, though it's rare
#[test]
fn spec_09_existing_prompt_command_with_comment() {
  let env = Env::enabled();
  let mut session = env.shell_with(
    "bash",
    "project",
    "PROMPT_COMMAND='true # comment'",
    &readme_setup("bash"),
  );
  session.wait().assert_silent();
  env.deps("project", B);
  session.enter();
  assert_eq!(env.installs(), 2);
}

/// The existing one also sees the exit status of the last command
#[test]
fn spec_09_existing_prompt_command() {
  for existing in [
    "PROMPT_COMMAND='user'",
    "PROMPT_COMMAND='user;'",
    "PROMPT_COMMAND='user ; '",
    "PROMPT_COMMAND=$'user\\n'",
    "PROMPT_COMMAND='user; true'",
    // appended after the hook, too
    "",
    // an array, which only the first one of is executed before bash 5.1
    "PROMPT_COMMAND=(user true)",
  ] {
    let env = Env::enabled();
    let setup = readme_setup("bash");
    let after = if existing.is_empty() {
      r#"PROMPT_COMMAND="${PROMPT_COMMAND%;};user""#
    } else {
      ""
    };
    let mut session = env.shell_with(
      "bash",
      "project",
      &format!("user() {{ echo $? >> ~/user; }}\n{existing}"),
      &format!("{setup}\n{setup}\n{after}"),
    );
    session.wait().assert_silent();
    fs::write(env.path("user"), "").unwrap();
    env.deps("project", B);
    assert_eq!(session.run("(exit 3)").status, 3, "{existing}");
    assert_eq!(env.read("user").unwrap(), "3", "{existing}");
    assert_eq!(env.installs(), 2, "{existing}");
    session.enter().assert_silent();
  }
}

#[test]
fn spec_09_existing_precmd_of_zsh() {
  if !is_available("zsh") {
    return;
  }
  let env = Env::enabled();
  let mut session = env.shell_with(
    "zsh",
    "project",
    "precmd() { echo $? >> ~/user; }; other() { echo $? >> ~/user; }; precmd_functions+=(other)",
    &readme_setup("zsh"),
  );
  session.wait().assert_silent();
  env.write("user", "");
  env.deps("project", B);
  assert_eq!(session.run("(exit 3)").status, 3);
  assert_eq!(env.read("user").unwrap(), "3\n3");
  assert_eq!(env.installs(), 2);
}

#[test]
fn spec_09_existing_event_handler_of_fish() {
  if !is_available("fish") {
    return;
  }
  let env = Env::enabled();
  let mut session = env.shell_with(
    "fish",
    "project",
    "function user --on-event fish_prompt; echo $status >> ~/user; end",
    &readme_setup("fish"),
  );
  session.wait().assert_silent();
  env.write("user", "");
  env.deps("project", B);
  assert_eq!(session.run("sh -c 'exit 3'").status, 3);
  assert_eq!(env.read("user").unwrap(), "3");
  assert_eq!(env.installs(), 2);
}

// ---- 10. After `syncnm uninstall` it doesn't run, and node_modules is left

test_in_shells!(spec_10_uninstall, |shell: &str| {
  let env = Env::enabled();
  let mut session = env.shell(shell, "project");
  session.wait().assert_silent();
  // with a cache
  env.deps("project", B);
  session.enter();
  assert_eq!(env.installs(), 2);
  let b = env.built("project");

  session.run("syncnm uninstall").assert_silent();
  assert_eq!(env.modules("project"), "foo@2.0.0");
  assert_eq!(env.built("project"), b);
  for deps in [C, A] {
    env.deps("project", deps);
    session.enter().assert_silent();
  }
  assert_eq!(env.installs(), 2);
  assert_eq!(env.modules("project"), "foo@2.0.0");

  // enabled again
  session.run("syncnm install");
  assert_eq!(env.modules("project"), "foo@1.0.0");
  let count = env.installs();
  env.deps("project", C);
  session.enter();
  assert_eq!(env.installs(), count + 1);
});

/// Only the given project is disabled
#[test]
fn spec_10_uninstall_one_of_projects() {
  let env = Env::enabled();
  env.deps("other", A);
  env.enable("other");
  let mut session = env.shell("bash", ".");
  session.wait().assert_silent();
  session.run("syncnm uninstall project").assert_silent();
  env.deps("project", B);
  env.deps("other", B);
  session.run("cd project").assert_silent();
  assert_eq!(env.installs(), 2);
  assert_eq!(env.modules("project"), "foo@1.0.0");
  session.run("cd ../other");
  assert_eq!(env.installs(), 3);
  env.assert_last_call("npm", "other");
}

// ---- 11. The user is asked before installing by default

test_in_shells!(spec_11_confirm, |shell: &str| {
  let env = Env::enabled();
  env.remove(CONFIG);
  let mut session = env.shell(shell, "project");
  session.wait().assert_silent();

  // yes
  env.deps("project", B);
  session.start("true");
  session.answer("y\r");
  session.wait();
  assert_eq!(env.installs(), 2);
  assert_eq!(env.modules("project"), "foo@2.0.0");
  session.enter().assert_silent();

  // yes by default
  env.deps("project", C);
  session.start("true");
  session.answer("\r");
  session.wait();
  assert_eq!(env.installs(), 3);
  assert_eq!(env.modules("project"), "foo@3.0.0");

  // going back doesn't install anything
  env.deps("project", A);
  session.enter();
  assert_eq!(env.installs(), 3);
  assert_eq!(env.modules("project"), "foo@1.0.0");
});

fn assert_declined(shell: &str, answer: &str) {
  let env = Env::enabled();
  env.remove(CONFIG);
  let mut session = env.shell(shell, "project");
  session.wait().assert_silent();
  env.deps("project", B);
  session.start("true");
  session.answer(answer);
  let step = session.wait();
  assert!(step.text.contains("syncnm run"), "{step:?}");
  assert_eq!(env.modules("project"), "foo@1.0.0");
  // not asked again
  session.enter().assert_silent();
  session.enter().assert_silent();
  assert_eq!(env.installs(), 1);

  // going back to what's installed
  env.deps("project", A);
  session.enter().assert_silent();
  // asked again after dependencies change
  env.deps("project", B);
  session.start("true");
  session.answer("n\r");
  session.wait();
  session.run("syncnm run");
  assert_eq!(env.installs(), 2);
  assert_eq!(env.modules("project"), "foo@2.0.0");
  session.enter().assert_silent();
}

test_in_shells!(spec_11_declined, |shell: &str| {
  assert_declined(shell, "n\r")
});

test_in_shells!(spec_11_declined_by_ctrl_c, |shell: &str| {
  assert_declined(shell, "\x03")
});

test_in_shells!(spec_11_declined_by_ctrl_d, |shell: &str| {
  assert_declined(shell, "\x04")
});

#[test]
fn spec_11_invalid_answer() {
  let env = Env::enabled();
  env.remove(CONFIG);
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  env.deps("project", B);
  session.start("true");
  session.answer("ls\r");
  session.answer("y\r");
  session.wait();
  assert_eq!(env.modules("project"), "foo@2.0.0");
}

test_in_shells!(spec_11_typed_before_question, |shell: &str| {
  let env = Env::enabled();
  env.remove(CONFIG);
  let mut session = env.shell(shell, "project");
  session.wait().assert_silent();
  env.deps("project", B);
  session.start("sleep 1");
  thread::sleep(Duration::from_millis(300));
  session.send("\r");
  session.answer("n\r");
  session.wait();
  assert_eq!(env.installs(), 1);
  assert_eq!(env.modules("project"), "foo@1.0.0");
});

/// The terminal is closed without answering, so it's asked in another one
#[test]
fn spec_11_terminal_is_closed() {
  let env = Env::enabled();
  env.remove(CONFIG);
  let mut first = env.shell("bash", "project");
  first.wait().assert_silent();
  env.deps("project", B);
  first.start("true");
  first.answer("");
  // other terminals don't wait for the answer
  let mut second = env.shell("bash", "project");
  second.answer("");
  drop(first);
  drop(second);
  thread::sleep(Duration::from_millis(300));
  let mut third = env.shell("bash", "project");
  third.answer("y\r");
  third.wait();
  assert_eq!(env.installs(), 2);
  assert_eq!(env.modules("project"), "foo@2.0.0");
}

#[test]
fn spec_11_setting_of_project() {
  let env = Env::enabled();
  env.remove(CONFIG);
  env.syncnm("project", &["install", "--confirm", "false"]);
  let mut session = env.shell("bash", "project");
  session.wait().assert_silent();
  env.deps("project", B);
  session.enter();
  assert_eq!(env.modules("project"), "foo@2.0.0");
}
