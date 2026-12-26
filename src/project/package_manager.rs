use std::{
  io::{self, IsTerminal},
  path::Path,
  process::{Command, Stdio},
  vec,
};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use strum_macros::EnumIter;

use crate::errors::Error;

#[derive(Debug, PartialEq, Clone)]
pub struct PackageManager {
  pub executable_name: String,
  pub install_sub_command: String,
  pub lockfile_names: Vec<&'static str>,
  pub corepack_name: Option<&'static str>,
}

impl From<PackageManagerKind> for PackageManager {
  fn from(value: PackageManagerKind) -> Self {
    match value {
      PackageManagerKind::Npm => PackageManager::new(
        "npm",
        "install",
        vec!["npm-shrinkwrap.json", "package-lock.json"],
        Some("npm"),
      ),
      PackageManagerKind::Yarn => {
        PackageManager::new("yarn", "install", vec!["yarn.lock"], Some("yarn"))
      }
      PackageManagerKind::Pnpm => {
        PackageManager::new("pnpm", "install", vec!["pnpm-lock.yaml"], Some("pnpm"))
      }
      PackageManagerKind::Bun => {
        PackageManager::new("bun", "install", vec!["bun.lock", "bun.lockb"], None)
      }
    }
  }
}

impl PackageManager {
  pub fn new(
    executable_name: impl Into<String>,
    install_sub_command: impl Into<String>,
    lockfile_names: Vec<&'static str>,
    corepack_name: Option<&'static str>,
  ) -> Self {
    let executable_name = executable_name.into();
    let install_sub_command = install_sub_command.into();
    Self {
      executable_name,
      install_sub_command,
      lockfile_names,
      corepack_name,
    }
  }

  fn to_install_command(&self) -> Command {
    #[cfg(not(windows))]
    let mut command = Command::new(&self.executable_name);
    // package managers are batch files on Windows except for Bun
    #[cfg(windows)]
    let mut command = {
      let mut command = Command::new("cmd");
      command.arg("/C").arg(&self.executable_name);
      command
    };
    command.arg(&self.install_sub_command);
    command
  }

  /// Run the install command, whose output is displayed as is
  pub fn execute_install(self, base_dir: impl AsRef<Path>) -> Result<()> {
    let base_dir = base_dir.as_ref().to_path_buf();
    // don't let the command consume the input for a shell when it's not a terminal
    let stdin = if io::stdin().is_terminal() {
      Stdio::inherit()
    } else {
      Stdio::null()
    };
    let message = match self
      .to_install_command()
      .current_dir(&base_dir)
      .stdin(stdin)
      .status()
    {
      Ok(status) if status.success() => return Ok(()),
      Ok(status) => status.to_string(),
      Err(error) => error.to_string(),
    };
    Err(Error::FailedToInstallDependencies(self, base_dir, message).into())
  }
}

#[derive(EnumIter, Serialize, Deserialize, Hash, Clone, Copy, Debug, Eq, PartialEq, Default)]
pub enum PackageManagerKind {
  #[default]
  Npm,
  Yarn,
  Pnpm,
  Bun,
}

impl PackageManagerKind {
  pub fn to_lockfile_names(self) -> Vec<&'static str> {
    let package_manager: PackageManager = self.into();
    package_manager.lockfile_names
  }

  pub fn to_corepack_name(self) -> Option<&'static str> {
    let package_manager: PackageManager = self.into();
    package_manager.corepack_name
  }
}
