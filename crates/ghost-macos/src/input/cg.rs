//! CGEvent plumbing shared by keyboard and mouse input: the event source,
//! the permission gate, and posting at the HID level.
//!
//! macOS drops a synthetic event silently when the app that launched Ghost is
//! not trusted for Accessibility: `CGEventPost` returns nothing either way.
//! So every post checks the grant first and fails with an error naming it,
//! rather than report input that never arrived. The first post in a process
//! also asks once, via [`crate::permissions::prompt_for_accessibility`].

use std::time::Duration;

use core_graphics::event::{CGEvent, CGEventTapLocation};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

use crate::error::CoreError;

/// Pause after each posted event, so the target app sees a down before its
/// up and a pointer move before the press.
const GAP: Duration = Duration::from_millis(4);

/// `Ok` only with the Accessibility grant.
pub(crate) fn require_trust(trusted: bool) -> Result<(), CoreError> {
    if trusted {
        return Ok(());
    }
    Err(CoreError::Desktop(
        crate::permissions::accessibility_denied(
            "synthetic keyboard and mouse input would be dropped silently",
        ),
    ))
}

/// A source whose events carry the combined hardware state, as real input does.
pub(crate) fn source() -> Result<CGEventSource, CoreError> {
    CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|()| CoreError::Desktop("CGEventSourceCreate returned null".into()))
}

/// Post `events` in order at the HID tap, after the Accessibility check.
pub(crate) fn post_all(events: &[CGEvent]) -> Result<(), CoreError> {
    crate::permissions::prompt_for_accessibility();
    require_trust(crate::uia::ax::is_trusted())?;
    for e in events {
        e.post(CGEventTapLocation::HID);
        std::thread::sleep(GAP);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_accessibility_input_fails_instead_of_vanishing() {
        let e = require_trust(false).expect_err("a dropped event must not read as sent");
        let CoreError::Desktop(m) = &e else {
            panic!("{e}")
        };
        assert!(m.contains("Accessibility"), "{m}");
        assert!(
            m.contains("System Settings → Privacy & Security → Accessibility"),
            "{m}"
        );
        assert!(m.contains("restart"), "{m}");
        assert!(m.contains("iTerm2"), "{m}");
        assert!(m.contains("VS Code"), "{m}");
        assert!(require_trust(true).is_ok());
    }

    /// On this machine, whatever its grants: without Accessibility nothing is
    /// posted and the call errors.
    #[test]
    fn post_all_checks_the_grant_first() {
        if !crate::uia::ax::is_trusted() {
            assert!(
                matches!(post_all(&[]), Err(CoreError::Desktop(m)) if m.contains("Accessibility"))
            );
        }
    }
}
