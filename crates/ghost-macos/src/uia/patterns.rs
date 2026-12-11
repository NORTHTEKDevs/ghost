//! Element actions (invoke/set-value/selection).
//!
//! On Windows these call UIA patterns (`IUIAutomationInvokePattern`, etc.). On
//! macOS the analogues are `AXPress` (invoke) and a settable `AXValue`
//! (set-value); both are background-safe. Anything an element does not expose
//! is an explicit `Unsupported`.

use super::element::UiaElement;
use crate::error::CoreError;

/// Mirrors `ghost_core::uia::patterns::UIA_E_ELEMENTNOTAVAILABLE`, which the
/// session layer matches on. AX reports a stale element as
/// `kAXErrorInvalidUIElement`, so nothing here produces this value.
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

/// `AXPress`. An element without it is `Unsupported`, whatever `allow_fallback`:
/// the only substitute, a CGEvent click, would move the user's real pointer.
pub fn invoke_ex(element: &UiaElement, _allow_fallback: bool) -> Result<(), CoreError> {
    let ax = live(element, "invoke")?;
    match ax.perform("AXPress") {
        Ok(()) => Ok(()),
        Err(super::ax::AX_ACTION_UNSUPPORTED) => Err(CoreError::Unsupported {
            op: "invoke",
            needs: "AXPress on this element, or the CGEvent click fallback",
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

/// `AXUIElementSetAttributeValue(kAXValueAttribute)`: no focus change, no real
/// keystrokes. `Ok` means the OS accepted the write, not that the control shows
/// it; the caller re-reads (`value_text`) to verify, as ghost-session does.
pub fn set_value_ex(element: &UiaElement, value: &str, _allow_fallback: bool) -> Result<(), CoreError> {
    let ax = live(element, "set_value")?;
    if !ax.is_settable("AXValue") {
        return Err(CoreError::Unsupported {
            op: "set_value",
            needs: "a settable AXValue, or the CGEvent typing fallback",
        });
    }
    ax.set_string("AXValue", value).map_err(|e| super::ax::ax_error(e, "AXUIElementSetAttributeValue(AXValue)"))
}

fn live<'a>(element: &'a UiaElement, op: &'static str) -> Result<&'a super::ax::Ax, CoreError> {
    element.ax().ok_or(CoreError::Unsupported { op, needs: "a live AXUIElement" })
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
