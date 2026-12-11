//! Clipboard text through the system's `/usr/bin/pbcopy` and `/usr/bin/pbpaste`.
//!
//! They are the general pasteboard's own command-line front ends, so this
//! needs no Objective-C runtime and no new dependency. They are run by
//! absolute path with no shell, the text travels over stdin/stdout (never on a
//! command line), and the locale is pinned to UTF-8 so non-ASCII text
//! round-trips. The pasteboard needs no permission on macOS.

use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::error::CoreError;

const PBCOPY: &str = "/usr/bin/pbcopy";
const PBPASTE: &str = "/usr/bin/pbpaste";

/// A pasteboard tool that has not exited this long after its text was
/// written or read has hung; it is killed.
const DEADLINE: Duration = Duration::from_secs(5);

fn tool(path: &str) -> Command {
    let mut c = Command::new(path);
    c.env("LC_ALL", "en_US.UTF-8").env("LANG", "en_US.UTF-8").stderr(Stdio::null());
    c
}

fn failed(what: &str, e: impl std::fmt::Display) -> CoreError {
    CoreError::Desktop(format!("clipboard {what} failed: {e}"))
}

/// Wait for `child` up to [`DEADLINE`], killing it past that.
fn wait_bounded(child: &mut Child, what: &str) -> Result<(), CoreError> {
    let until = Instant::now() + DEADLINE;
    loop {
        match child.try_wait().map_err(|e| failed(what, e))? {
            Some(st) if st.success() => return Ok(()),
            Some(st) => return Err(failed(what, format!("{st}"))),
            None if Instant::now() >= until => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(failed(what, "timed out"));
            }
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

/// The clipboard's text. An empty or non-text clipboard reads as empty, as
/// on the other engines.
pub fn get_clipboard() -> Result<String, CoreError> {
    let mut child = tool(PBPASTE).stdout(Stdio::piped()).spawn().map_err(|e| failed("read (pbpaste)", e))?;
    let mut out = Vec::new();
    let read = child.stdout.take().map(|mut s| s.read_to_end(&mut out));
    wait_bounded(&mut child, "read (pbpaste)")?;
    if let Some(Err(e)) = read {
        return Err(failed("read (pbpaste)", e));
    }
    String::from_utf8(out).map_err(|e| failed("read (pbpaste)", e))
}

pub fn set_clipboard(text: &str) -> Result<(), CoreError> {
    let mut child = tool(PBCOPY).stdin(Stdio::piped()).spawn().map_err(|e| failed("write (pbcopy)", e))?;
    let wrote = child.stdin.take().map(|mut s| s.write_all(text.as_bytes()));
    // stdin is dropped (closed) here, which tells pbcopy the text is complete.
    wait_bounded(&mut child, "write (pbcopy)")?;
    if let Some(Err(e)) = wrote {
        return Err(failed("write (pbcopy)", e));
    }
    Ok(())
}

/// Put back the clipboard text saved before a paste.
pub fn restore_clipboard(saved: &str) -> Result<(), CoreError> {
    set_clipboard(saved)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes the real pasteboard, so it runs only where that is expected: in
    /// CI (`CI` is set on GitHub runners) or when asked with
    /// `GHOST_TEST_CLIPBOARD=1`. Elsewhere it would clobber the developer's
    /// clipboard during `cargo test`. The previous text is put back.
    #[test]
    fn text_round_trips_through_the_pasteboard() {
        if std::env::var_os("CI").is_none() && std::env::var_os("GHOST_TEST_CLIPBOARD").is_none() {
            eprintln!("skipped: set GHOST_TEST_CLIPBOARD=1 to let this test overwrite the clipboard");
            return;
        }
        let saved = get_clipboard().unwrap_or_default();
        for text in ["ghost clipboard 1", "é ü 日本 😀\nsecond line\ttab", ""] {
            set_clipboard(text).expect("pbcopy");
            assert_eq!(get_clipboard().expect("pbpaste"), text);
        }
        restore_clipboard(&saved).expect("restore");
        assert_eq!(get_clipboard().unwrap(), saved);
    }

    #[test]
    fn the_tools_are_the_system_ones_by_absolute_path() {
        assert_eq!(tool(PBCOPY).get_program(), "/usr/bin/pbcopy");
        assert_eq!(tool(PBPASTE).get_program(), "/usr/bin/pbpaste");
        let utf8 = tool(PBPASTE).get_envs().any(|(k, v)| k == "LC_ALL" && v == Some("en_US.UTF-8".as_ref()));
        assert!(utf8, "the locale must be pinned to UTF-8");
    }
}
