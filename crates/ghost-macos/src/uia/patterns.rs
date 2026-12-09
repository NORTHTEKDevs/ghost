//! Element actions (invoke/set-value/selection).
//!
//! On Windows these call UIA patterns (`IUIAutomationInvokePattern`, etc.). On
//! macOS the analogues are `AXPress` (invoke) and a settable `AXValue`
//! (set-value); both are background-safe. Anything an element does not expose
//! is an explicit `Unsupported`, never a pretend success.

use super::element::UiaElement;
use crate::error::CoreError;

/// Mirrors `ghost_core::uia::patterns::UIA_E_ELEMENTNOTAVAILABLE`. The shared
/// session layer matches on it to detect a stale element; AX reports that as
/// `kAXErrorInvalidUIElement`, so this value is never produced here, it only
/// has to exist.
pub const UIA_E_ELEMENTNOTAVAILABLE: u32 = 0x8004_0201;

/// Identical to `ghost_core::uia::patterns::is_interactive_control`.
pub fn is_interactive_control(control_type: u32) -> bool {
    super::element::INTERACTIVE_ROLES.contains(&super::element::role_id_to_name(control_type))
}

/// Identical to `ghost_core::uia::patterns::role_name`.
pub fn role_name(control_type: u32) -> &'static str {
    super::element::role_id_to_name(control_type)
}

pub fn invoke(element: &UiaElement) -> Result<(), CoreError> {
    invoke_ex(element, true)
}

/// `AXPress`. If the element has no press action there is no honest background
/// substitute here (a synthesized CGEvent click would move the user's real
/// pointer), so that is an explicit `Unsupported`, whatever `allow_fallback`.
pub fn invoke_ex(element: &UiaElement, _allow_fallback: bool) -> Result<(), CoreError> {
    let ax = live(element, "invoke")?;
    match ax.perform("AXPress") {
        Ok(()) => Ok(()),
        Err(super::ax::AX_ACTION_UNSUPPORTED) => Err(CoreError::Unsupported {
            op: "invoke",
            needs: "an element exposing AXPress (this one does not; CGEvent click fallback is not implemented)",
        }),
        Err(e) => Err(super::ax::ax_error(e, "AXUIElementPerformAction(AXPress)")),
    }
}

pub fn get_selection(element: &UiaElement) -> Result<String, CoreError> {
    let ax = live(element, "get_selection")?;
    Ok(ax.string_attr("AXSelectedText").unwrap_or_default())
}

pub fn set_value(element: &UiaElement, value: &str) -> Result<(), CoreError> {
    set_value_ex(element, value, true)
}

/// `AXUIElementSetAttributeValue(kAXValueAttribute)`: background-safe (no focus
/// change, no real keystrokes). `Ok` means the OS accepted the write -- NOT that
/// the control now shows it; the caller must re-read (`value_text`) to verify,
/// which is exactly what ghost-session's act-then-verify does.
pub fn set_value_ex(element: &UiaElement, value: &str, _allow_fallback: bool) -> Result<(), CoreError> {
    let ax = live(element, "set_value")?;
    if !ax.is_settable("AXValue") {
        return Err(CoreError::Unsupported {
            op: "set_value",
            needs: "an element whose AXValue is settable (this one is read-only; CGEvent typing fallback is not implemented)",
        });
    }
    ax.set_string("AXValue", value).map_err(|e| super::ax::ax_error(e, "AXUIElementSetAttributeValue(AXValue)"))
}

fn live<'a>(element: &'a UiaElement, op: &'static str) -> Result<&'a super::ax::Ax, CoreError> {
    element.ax().ok_or(CoreError::Unsupported { op, needs: "a live AXUIElement (this handle holds none)" })
}

/// True for roles that accept typed text. Pure data -- see the module docs.
pub fn is_editable_role(control_type: u32) -> bool {
    matches!(
        super::element::role_id_to_name(control_type),
        "edit" | "document" | "combobox"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_editable_role_matches_edit_document_combobox() {
        assert!(is_editable_role(50004)); // edit
        assert!(is_editable_role(50030)); // document
        assert!(is_editable_role(50003)); // combobox
        assert!(!is_editable_role(50000)); // button
    }
}
