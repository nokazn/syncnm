mod dependencies;
mod lib;
mod lockfile;
mod package_json;
mod package_manager;
mod shared_store;
mod workspaces;
mod yarn;

pub use crate::project::lib::ProjectRoot;
pub use crate::project::lockfile::Lockfile;
pub use crate::project::package_manager::PackageManager;
pub use crate::project::shared_store::uses_shared_store;
