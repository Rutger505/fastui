//! Terminal ownership: alsa-lib and stderr silenced (their prints would corrupt the screen),
//! raw mode + alternate screen, kitty keyboard disambiguation (Ctrl+h/j/k/l, Ctrl+i vs Tab),
//! restore on drop and on panic.

use std::fs::File;
use std::io::{Stdout, stdout};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;

use anyhow::{Context, Result};
use crossterm::event::{KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags};
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tracing::{debug, warn};

pub type Term = Terminal<CrosstermBackend<Stdout>>;

/// alsa-lib's error handler type is variadic; a handler that ignores the varargs is fine with
/// the C calling convention (the caller cleans up).
type AlsaErrorHandler = unsafe extern "C" fn(*const libc::c_char, libc::c_int, *const libc::c_char, libc::c_int, *const libc::c_char);

#[link(name = "asound")]
unsafe extern "C" {
    fn snd_lib_error_set_handler(handler: Option<AlsaErrorHandler>) -> libc::c_int;
}

unsafe extern "C" fn alsa_quiet(_: *const libc::c_char, _: libc::c_int, _: *const libc::c_char, _: libc::c_int, _: *const libc::c_char) {}

/// alsa-lib prints its errors (no device, bad PCM) straight to stderr.
pub fn silence_alsa() {
    // SAFETY: installs a no-op handler; alsa-lib only calls it with its own arguments.
    let r = unsafe { snd_lib_error_set_handler(Some(alsa_quiet)) };
    if r != 0 {
        warn!("silencing alsa-lib errors failed: {r}");
    }
}

/// Saved stderr while it points at a file.
static SAVED_STDERR: std::sync::Mutex<Option<OwnedFd>> = std::sync::Mutex::new(None);

/// Point fd 2 at `file` (anything that still prints to stderr lands there, not on the screen).
fn redirect_stderr(file: &Path) -> Result<()> {
    let f = File::options().create(true).append(true).open(file).with_context(|| format!("opening {}", file.display()))?;
    // SAFETY: plain fd calls; the duplicate is owned by the OwnedFd.
    unsafe {
        let saved = libc::dup(2);
        if saved < 0 {
            anyhow::bail!("dup(stderr) failed: {}", std::io::Error::last_os_error());
        }
        if libc::dup2(f.as_raw_fd(), 2) < 0 {
            let e = std::io::Error::last_os_error();
            libc::close(saved);
            anyhow::bail!("redirecting stderr failed: {e}");
        }
        *SAVED_STDERR.lock().unwrap_or_else(|p| p.into_inner()) = Some(OwnedFd::from_raw_fd(saved));
    }
    Ok(())
}

fn restore_stderr() {
    if let Some(fd) = SAVED_STDERR.lock().unwrap_or_else(|p| p.into_inner()).take() {
        // SAFETY: fd is a valid duplicate of the original stderr.
        unsafe {
            libc::dup2(fd.as_raw_fd(), 2);
        }
    }
}

fn restore_terminal() {
    let mut out = stdout();
    let _ = execute!(out, PopKeyboardEnhancementFlags, LeaveAlternateScreen, crossterm::cursor::Show);
    let _ = disable_raw_mode();
    restore_stderr();
}

pub struct Guard;

impl Drop for Guard {
    fn drop(&mut self) {
        restore_terminal();
        debug!("terminal restored");
    }
}

/// Take the terminal. Keep the guard alive for the TUI's lifetime.
pub fn enter(stderr_file: &Path) -> Result<(Term, Guard)> {
    silence_alsa();
    redirect_stderr(stderr_file)?;
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        tracing::error!("panic: {info}");
        hook(info);
    }));
    enable_raw_mode().context("enabling raw mode")?;
    let guard = Guard;
    let mut out = stdout();
    execute!(out, EnterAlternateScreen, crossterm::cursor::Hide).context("entering the alternate screen")?;
    // Terminals without the kitty keyboard protocol ignore this.
    execute!(out, PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)).context("keyboard flags")?;
    let term = Terminal::new(CrosstermBackend::new(out)).context("creating the terminal")?;
    Ok((term, guard))
}
