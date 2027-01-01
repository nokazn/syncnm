use std::{io, mem::MaybeUninit};

use anyhow::Result;

use crate::errors::to_error;

/// While this exists, a line can be read from stdin as usual, and closing the terminal ends the process
pub struct LineInput {
  terminal: libc::termios,
  hangup: libc::sigaction,
}

impl LineInput {
  pub fn new() -> Result<Self> {
    // SAFETY: both of the structs are initialized by the calls which succeeded
    unsafe {
      let mut terminal = MaybeUninit::uninit();
      check(libc::tcgetattr(libc::STDIN_FILENO, terminal.as_mut_ptr()))?;
      let terminal: libc::termios = terminal.assume_init();
      // fish leaves the terminal in its own mode for editing when it calls event handlers
      let mut line = terminal;
      line.c_iflag |= libc::ICRNL;
      line.c_oflag |= libc::OPOST | libc::ONLCR;
      line.c_lflag |= libc::ICANON | libc::ECHO | libc::ECHOE | libc::ISIG;
      // discard what was typed before the question, so that it isn't taken as the answer
      check(libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &line))?;

      let mut default: libc::sigaction = std::mem::zeroed();
      default.sa_sigaction = libc::SIG_DFL;
      let mut hangup = MaybeUninit::uninit();
      check(libc::sigaction(libc::SIGHUP, &default, hangup.as_mut_ptr()))?;
      Ok(Self {
        terminal,
        hangup: hangup.assume_init(),
      })
    }
  }
}

impl Drop for LineInput {
  fn drop(&mut self) {
    // SAFETY: both of the structs were returned from the system
    unsafe {
      libc::sigaction(libc::SIGHUP, &self.hangup, std::ptr::null_mut());
      libc::tcsetattr(libc::STDIN_FILENO, libc::TCSADRAIN, &self.terminal);
    }
  }
}

fn check(result: libc::c_int) -> Result<()> {
  if result == 0 {
    Ok(())
  } else {
    Err(to_error(io::Error::last_os_error()))
  }
}
