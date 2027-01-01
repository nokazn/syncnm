use std::process::ExitCode;

mod cache;
mod cli;
mod config;
mod confirm;
mod core;
mod errors;
mod project;
mod registry;
mod shell;
mod utils;

fn main() -> ExitCode {
  env_logger::init();

  cli::run()
}
