use std::{
  io::{self, IsTerminal, Write},
  sync::mpsc,
  thread,
};

use anyhow::Result;

use crate::errors::to_error;

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Answer {
  Yes,
  No,
  /// The terminal was closed before answering
  Closed,
}

pub fn is_available() -> bool {
  io::stdin().is_terminal() && io::stderr().is_terminal()
}

/// Ask the question until it's answered. Ctrl-C and Ctrl-D mean no.
pub fn confirm(question: &str) -> Result<Answer> {
  let (sender, receiver) = mpsc::channel();
  let interrupted = sender.clone();
  // the receiver is dropped once answered, and the handler does nothing after that
  ctrlc::set_handler(move || {
    let _ = interrupted.send(None);
  })
  .map_err(to_error)?;
  #[cfg(unix)]
  let _line_input = crate::utils::terminal::LineInput::new()?;
  let prompt = format!("{question} [Y/n] ");
  // reading can't be interrupted, so leave it to another thread
  thread::spawn(move || {
    let _ = sender.send(read_answer(&prompt));
  });
  Ok(match receiver.recv().map_err(to_error)? {
    Some(true) => Answer::Yes,
    Some(false) => Answer::No,
    // start a new line after the prompt, which fails if the terminal no longer exists
    None if writeln!(io::stderr()).is_ok() => Answer::No,
    None => Answer::Closed,
  })
}

/// Return `None` at the end of the input
fn read_answer(prompt: &str) -> Option<bool> {
  loop {
    write!(io::stderr(), "{prompt}").ok()?;
    let mut line = String::new();
    if io::stdin().read_line(&mut line).ok()? == 0 {
      return None;
    }
    if let Some(answer) = parse_answer(&line) {
      return Some(answer);
    }
  }
}

fn parse_answer(line: &str) -> Option<bool> {
  match line.trim().to_lowercase().as_str() {
    "" | "y" | "yes" => Some(true),
    "n" | "no" => Some(false),
    _ => None,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn test_parse_answer() {
    for yes in ["\n", "y\n", "Y\r\n", " yes \n"] {
      assert_eq!(parse_answer(yes), Some(true));
    }
    for no in ["n\n", "No\n"] {
      assert_eq!(parse_answer(no), Some(false));
    }
    assert_eq!(parse_answer("git status\n"), None);
  }
}
