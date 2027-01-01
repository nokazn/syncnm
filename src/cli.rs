use std::{
  env,
  path::{Path, PathBuf},
  process::ExitCode,
  str::FromStr,
};

use anyhow::Result;
use clap::{builder::PossibleValuesParser, value_parser, Arg, ArgAction, ArgMatches, Command};
use strum::IntoEnumIterator;

use crate::{
  core::{self, Outcome, APP_NAME},
  errors::{to_error, Error},
  shell::{quote_path, Shell, SHELL_ENV},
};

const INSTALL_CMD: &str = "install";
const RUN_CMD: &str = "run";
const UNINSTALL_CMD: &str = "uninstall";
const HOOK_CMD: &str = "hook";

const BASE_DIR_ARG: &str = "base_dir";
const CACHE_DIR_ARG: &str = "cache_dir";
const AUTO_ARG: &str = "auto";
const QUIET_ARG: &str = "quiet";
const SHELL_ARG: &str = "shell";

fn path_buf_arg(id: &'static str) -> Arg {
  Arg::new(id).value_parser(value_parser!(PathBuf))
}

pub fn run() -> ExitCode {
  let base_dir_arg =
    path_buf_arg(BASE_DIR_ARG).help("A path to a local project (the current directory by default)");
  let cache_dir_arg = path_buf_arg(CACHE_DIR_ARG)
    .long("cache-dir")
    .short('c')
    .help(
      #[cfg(target_os = "linux")]
      format!("A path to a cache store directory ($XDG_CACHE_HOME/{APP_NAME} or ~/.cache/{APP_NAME} by default) ",),
      #[cfg(target_os = "macos")]
      format!("A path to a cache store directory (~/Library/Caches/{APP_NAME} by default) ",),
      #[cfg(target_os = "windows")]
      format!("A path to a cache store directory (%LOCALAPPDATA%/{APP_NAME} or ~\\AppData\\Local\\{APP_NAME} by default) ",),
    );

  let cli = Command::new(APP_NAME)
    .about("Sync node_modules when your local dependency list changes")
    .subcommand_required(true)
    .arg_required_else_help(true)
    .subcommand(
      Command::new(INSTALL_CMD)
        .about("Allow the shell hook to sync your local project, and sync it now")
        .arg(base_dir_arg.clone())
        .arg(cache_dir_arg.clone())
        .arg(
          Arg::new(QUIET_ARG)
            .long("quiet")
            .short('q')
            .action(ArgAction::SetTrue)
            .help("Only allow the shell hook without syncing now, and print nothing if it's already allowed (for .envrc)"),
        ),
    )
    .subcommand(
      Command::new(RUN_CMD)
        .about("Sync node_modules once")
        .arg(base_dir_arg.clone())
        .arg(cache_dir_arg.clone())
        .arg(
          Arg::new(AUTO_ARG)
            .long("auto")
            .action(ArgAction::SetTrue)
            .conflicts_with(CACHE_DIR_ARG)
            .help(format!("Sync the project containing the directory only if it's allowed by `{APP_NAME} {INSTALL_CMD}` (used by the shell hook)")),
        ),
    )
    .subcommand(
      Command::new(UNINSTALL_CMD)
        .about("Stop syncing the project containing the directory by the shell hook, and remove its caches")
        .arg(base_dir_arg.clone()),
    )
    .subcommand(
      Command::new(HOOK_CMD)
        .about("Print a script to sync every time the shell prompt is displayed")
        .arg(
          Arg::new(SHELL_ARG)
            .required(true)
            .value_parser(PossibleValuesParser::new(
              Shell::iter().map(<&str>::from),
            )),
        ),
    );

  let matches = cli.get_matches();
  let result = match matches.subcommand() {
    Some((INSTALL_CMD, args)) => install(args),
    Some((RUN_CMD, args)) if args.get_flag(AUTO_ARG) => run_auto(args),
    Some((RUN_CMD, args)) => run_once(&to_base_dir(args), to_cache_dir(args)),
    Some((UNINSTALL_CMD, args)) => uninstall(args),
    Some((HOOK_CMD, args)) => hook(args),
    // clap requires one of the subcommands above
    _ => unreachable!(),
  };
  match result {
    Ok(()) => ExitCode::SUCCESS,
    Err(error) => {
      eprintln!("{APP_NAME}: {error}");
      ExitCode::FAILURE
    }
  }
}

fn to_base_dir(args: &ArgMatches) -> PathBuf {
  args
    .get_one::<PathBuf>(BASE_DIR_ARG)
    .cloned()
    .unwrap_or_default()
}

fn to_cache_dir(args: &ArgMatches) -> Option<PathBuf> {
  args.get_one::<PathBuf>(CACHE_DIR_ARG).cloned()
}

fn install(args: &ArgMatches) -> Result<()> {
  let quiet = args.get_flag(QUIET_ARG);
  let (base_dir, changed) = core::enable(to_base_dir(args), to_cache_dir(args))?;
  if quiet && !changed {
    return Ok(());
  }
  eprintln!("{APP_NAME}: enabled in {}", base_dir.display());
  if env::var_os(SHELL_ENV).is_none() {
    eprintln!(
      "{APP_NAME}: the shell hook is not loaded. Add `eval \"$({APP_NAME} {HOOK_CMD} zsh)\"` to ~/.zshrc (see `{APP_NAME} {HOOK_CMD} --help` for other shells)"
    );
  }
  if quiet {
    return Ok(());
  }
  run_once(&base_dir, None)
}

fn run_once(base_dir: &Path, cache_dir: Option<PathBuf>) -> Result<()> {
  if core::run(base_dir, cache_dir)? == Outcome::UpToDate {
    eprintln!("{APP_NAME}: already up to date");
  } else {
    eprintln!("{APP_NAME}: node_modules is synced");
  }
  Ok(())
}

fn run_auto(args: &ArgMatches) -> Result<()> {
  let outcome = core::run_auto(to_base_dir(args)).inspect_err(|error| {
    if let Some(Error::FailedToInstallDependencies(_, base_dir, _)) = error.downcast_ref() {
      eprintln!("{APP_NAME}: not retried automatically until dependencies change. Run `{APP_NAME} {RUN_CMD} {}` to retry", quote_path(base_dir));
    }
  })?;
  match outcome {
    Outcome::Restored => eprintln!("{APP_NAME}: restored node_modules from the cache"),
    Outcome::Busy => eprintln!("{APP_NAME}: another process is syncing this project"),
    Outcome::Installed | Outcome::UpToDate | Outcome::Skipped => {}
  }
  Ok(())
}

fn uninstall(args: &ArgMatches) -> Result<()> {
  match core::disable(to_base_dir(args))? {
    Some(base_dir) => eprintln!("{APP_NAME}: disabled in {}", base_dir.display()),
    None => eprintln!("{APP_NAME}: not enabled in this project"),
  }
  Ok(())
}

fn hook(args: &ArgMatches) -> Result<()> {
  let shell = args
    .get_one::<String>(SHELL_ARG)
    .map(|shell| Shell::from_str(shell))
    .transpose()?;
  if let Some(shell) = shell {
    print!("{}", shell.to_hook(env::current_exe().map_err(to_error)?));
  }
  Ok(())
}
