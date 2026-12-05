use windows::Win32::UI::Accessibility::*;
use windows::core::Interface;
use super::element::UiaElement;
use crate::error::CoreError;

/// `UIA_E_ELEMENTNOTAVAILABLE`: the provider no longer has this element.
pub const UIA_E_ELEMENTNOTAVAILABLE: u32 = 0x8004_0201;

/// True for control types an action can be dispatched to (button, edit, link,
/// checkbox, ...). Mirrored on the Linux engine.
pub fn is_interactive_control(control_type: u32) -> bool {
    super::element::INTERACTIVE_ROLES.contains(&super::element::role_id_to_name(control_type))
}

/// The role name for a control type ("button", "text", "pane", ...). Mirrored
/// on the Linux engine.
pub fn role_name(control_type: u32) -> &'static str {
    super::element::role_id_to_name(control_type)
}

/// Invoke `el` through InvokePattern. `Ok(false)` = the element exposes no
/// InvokePattern (the provider answered with a null pattern); `Err` for a
/// stale element or a failed Invoke.
///
/// # Safety
/// COM call on a live element; the caller holds the reference.
unsafe fn try_invoke(el: &IUIAutomationElement) -> Result<bool, CoreError> {
    match el.GetCurrentPattern(UIA_InvokePatternId) {
        Ok(pattern) => {
            let invoke: IUIAutomationInvokePattern = pattern.cast()
                .map_err(|e| CoreError::Win32 { code: e.code().0 as u32, context: "InvokePattern cast" })?;
            invoke.Invoke()
                .map_err(|e| CoreError::Win32 { code: e.code().0 as u32, context: "InvokePattern.Invoke" })?;
            Ok(true)
        }
        // The element itself is gone (the tree was rebuilt under us - Chromium
        // does this after every DOM change). That is not "no InvokePattern";
        // the caller can resolve the element again.
        Err(e) if e.code().0 as u32 == UIA_E_ELEMENTNOTAVAILABLE => Err(CoreError::Win32 {
            code: UIA_E_ELEMENTNOTAVAILABLE,
            context: "InvokePattern (element no longer available)",
        }),
        // A null pattern comes back as an error with code 0: unsupported.
        Err(_) => Ok(false),
    }
}

/// How a background click was delivered. The ladder in
/// [`click_background_chain`] tries these top to bottom; the keyboard rungs are
/// [`focus_and_activate`]. Reported to the caller so an agent can see which
/// route a control needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundClickMethod {
    /// InvokePattern on the matched element.
    Invoke,
    /// InvokePattern on the parent of a matched text node.
    InvokeParent,
    /// TogglePattern (checkboxes, switches, toggle buttons).
    Toggle,
    /// SelectionItemPattern.Select (tabs, list items, radio buttons).
    SelectionItem,
    /// ExpandCollapsePattern (menu buttons, comboboxes, tree items). Chromium
    /// drops InvokePattern from a button that carries aria-haspopup or
    /// aria-expanded, so a "Menu" button is only reachable this way.
    ExpandCollapse,
    /// LegacyIAccessible DoDefaultAction (MSAA's "click"/"press"/"jump").
    /// Chromium answers this for any element with a click handler, including
    /// the generic divs and spans many web apps use as buttons.
    DefaultAction,
    /// UIA keyboard focus, then a posted Enter.
    FocusEnter,
    /// UIA keyboard focus, then a posted Space (checkbox and radio roles).
    FocusSpace,
    /// UIA keyboard focus only: clicking a text field means focusing it.
    Focus,
}

impl BackgroundClickMethod {
    /// Stable name for the tool result (`click_method`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Invoke => "invoke",
            Self::InvokeParent => "invoke_parent",
            Self::Toggle => "toggle",
            Self::SelectionItem => "selection_item",
            Self::ExpandCollapse => "expand_collapse",
            Self::DefaultAction => "default_action",
            Self::FocusEnter => "focus_enter",
            Self::FocusSpace => "focus_space",
            Self::Focus => "focus",
        }
    }
}

/// The pattern a lookup returned, or `None` when the element does not support
/// it. A vanished element is an error, not "unsupported", so the caller can
/// resolve it again instead of reporting the control as unclickable.
///
/// # Safety
/// COM call on a live element.
unsafe fn pattern_of<T: Interface>(el: &IUIAutomationElement, id: UIA_PATTERN_ID, what: &'static str) -> Result<Option<T>, CoreError> {
    match el.GetCurrentPattern(id) {
        Ok(p) => Ok(p.cast::<T>().ok()),
        Err(e) if e.code().0 as u32 == UIA_E_ELEMENTNOTAVAILABLE => Err(CoreError::Win32 {
            code: UIA_E_ELEMENTNOTAVAILABLE,
            context: what,
        }),
        Err(_) => Ok(None),
    }
}

fn win32(what: &'static str) -> impl Fn(windows::core::Error) -> CoreError {
    move |e| CoreError::Win32 { code: e.code().0 as u32, context: what }
}

/// # Safety
/// COM call on a live element.
unsafe fn try_toggle(el: &IUIAutomationElement) -> Result<bool, CoreError> {
    let Some(p) = pattern_of::<IUIAutomationTogglePattern>(el, UIA_TogglePatternId, "TogglePattern (element no longer available)")? else {
        return Ok(false);
    };
    p.Toggle().map_err(win32("TogglePattern.Toggle"))?;
    Ok(true)
}

/// # Safety
/// COM call on a live element.
unsafe fn try_select(el: &IUIAutomationElement) -> Result<bool, CoreError> {
    let Some(p) = pattern_of::<IUIAutomationSelectionItemPattern>(el, UIA_SelectionItemPatternId, "SelectionItemPattern (element no longer available)")? else {
        return Ok(false);
    };
    p.Select().map_err(win32("SelectionItemPattern.Select"))?;
    Ok(true)
}

/// Expand a collapsed control, collapse an expanded one - what a click on it
/// does. A leaf node has nothing to expand, so it is "unsupported".
///
/// # Safety
/// COM call on a live element.
unsafe fn try_expand_collapse(el: &IUIAutomationElement) -> Result<bool, CoreError> {
    let Some(p) = pattern_of::<IUIAutomationExpandCollapsePattern>(el, UIA_ExpandCollapsePatternId, "ExpandCollapsePattern (element no longer available)")? else {
        return Ok(false);
    };
    let state = p.CurrentExpandCollapseState().map_err(win32("ExpandCollapsePattern.State"))?;
    if state == ExpandCollapseState_LeafNode {
        return Ok(false);
    }
    if state == ExpandCollapseState_Expanded || state == ExpandCollapseState_PartiallyExpanded {
        p.Collapse().map_err(win32("ExpandCollapsePattern.Collapse"))?;
    } else {
        p.Expand().map_err(win32("ExpandCollapsePattern.Expand"))?;
    }
    Ok(true)
}

/// MSAA default action through LegacyIAccessiblePattern. Only taken when the
/// provider names a default action; an empty one means "nothing to do".
///
/// # Safety
/// COM call on a live element.
unsafe fn try_default_action(el: &IUIAutomationElement) -> Result<bool, CoreError> {
    let Some(p) = pattern_of::<IUIAutomationLegacyIAccessiblePattern>(el, UIA_LegacyIAccessiblePatternId, "LegacyIAccessiblePattern (element no longer available)")? else {
        return Ok(false);
    };
    let action = p.CurrentDefaultAction().map(|b| b.to_string()).unwrap_or_default();
    if action.trim().is_empty() {
        return Ok(false);
    }
    p.DoDefaultAction().map_err(win32("LegacyIAccessiblePattern.DoDefaultAction"))?;
    Ok(true)
}

/// Background click ladder: every rung is a UIA/MSAA pattern call, so none of
/// them moves the real cursor or asks for the foreground. Tried in order:
/// Invoke (the element, then a text node's parent), Toggle, SelectionItem,
/// ExpandCollapse, and the MSAA default action (the element, then a text
/// node's parent). Returns the rung that took, or `NotActionableInBackground`
/// when none applies - the keyboard rungs in [`focus_and_activate`] are next.
pub fn click_background_chain(element: &UiaElement) -> Result<BackgroundClickMethod, CoreError> {
    crate::stop::ensure_not_stopped()?;
    unsafe {
        if try_invoke(&element.0)? {
            return Ok(BackgroundClickMethod::Invoke);
        }
        let parent = if element.control_type() == UIA_TextControlTypeId.0 as u32 {
            parent_of(&element.0)
        } else {
            None
        };
        if let Some(p) = &parent {
            if try_invoke(p)? {
                return Ok(BackgroundClickMethod::InvokeParent);
            }
        }
        if try_toggle(&element.0)? {
            return Ok(BackgroundClickMethod::Toggle);
        }
        if try_select(&element.0)? {
            return Ok(BackgroundClickMethod::SelectionItem);
        }
        if try_expand_collapse(&element.0)? {
            return Ok(BackgroundClickMethod::ExpandCollapse);
        }
        if try_default_action(&element.0)? {
            return Ok(BackgroundClickMethod::DefaultAction);
        }
        if let Some(p) = &parent {
            if try_default_action(p)? {
                return Ok(BackgroundClickMethod::DefaultAction);
            }
        }
    }
    Err(CoreError::NotActionableInBackground {
        what: "click (no Invoke, Toggle, SelectionItem, ExpandCollapse or default action)",
    })
}

/// The key that activates a focused control of this role: Space for check and
/// radio boxes (Enter submits a form there), Enter for everything else, and no
/// key at all for a text field - clicking a field means focusing it.
pub fn activation_key_for(control_type: u32) -> Option<(u16, BackgroundClickMethod)> {
    match super::element::role_id_to_name(control_type) {
        "edit" | "document" | "combobox" => None,
        "checkbox" | "radiobutton" => Some((0x20, BackgroundClickMethod::FocusSpace)),
        _ => Some((0x0D, BackgroundClickMethod::FocusEnter)),
    }
}

/// Last background rung: move keyboard focus to the element through UIA (focus
/// inside the app - no SetForegroundWindow, no cursor) and post the activation
/// key to whichever control `window_hwnd`'s thread then reports as focused.
/// Text fields only take the focus. Errors with `NotActionableInBackground`
/// when the element cannot take keyboard focus.
pub fn focus_and_activate(element: &UiaElement, window_hwnd: isize) -> Result<BackgroundClickMethod, CoreError> {
    crate::stop::ensure_not_stopped()?;
    let focusable = unsafe { element.0.CurrentIsKeyboardFocusable() }.map(|b| b.as_bool()).unwrap_or(false);
    if !focusable {
        return Err(CoreError::NotActionableInBackground {
            what: "click (no click pattern, and the element cannot take keyboard focus)",
        });
    }
    unsafe { element.0.SetFocus() }.map_err(win32("SetFocus"))?;
    let Some((vk, method)) = activation_key_for(element.control_type()) else {
        return Ok(BackgroundClickMethod::Focus);
    };
    // The focus change is applied on the target's UI thread; give it a moment
    // so the key lands on the control that now holds focus.
    std::thread::sleep(std::time::Duration::from_millis(40));
    let target = crate::input::BackgroundClicker::focused_control(window_hwnd);
    crate::input::BackgroundClicker::send_key(target, vk)?;
    Ok(method)
}

/// The control-view parent of `el`, if any.
///
/// # Safety
/// COM calls on a live element.
unsafe fn parent_of(el: &IUIAutomationElement) -> Option<IUIAutomationElement> {
    let automation = super::create_automation().ok()?;
    let walker = automation.ControlViewWalker().ok()?;
    walker.GetParentElement(el).ok()
}

/// Invoke an element via InvokePattern (buttons, links).
/// Falls back to clicking center of bounding rect if InvokePattern unavailable.
pub fn invoke(element: &UiaElement) -> Result<(), CoreError> {
    invoke_ex(element, true)
}

/// Invoke via InvokePattern. When `allow_fallback` is false (background mode),
/// this NEVER falls back to a coordinate click - a coordinate click needs the
/// window foreground and moves the real cursor, defeating background dispatch.
/// If the element has no InvokePattern, returns `NotActionableInBackground`.
pub fn invoke_ex(element: &UiaElement, allow_fallback: bool) -> Result<(), CoreError> {
    crate::stop::ensure_not_stopped()?;
    unsafe {
        match try_invoke(&element.0)? {
            true => return Ok(()),
            false => {
                // A name match on a web page is often the button's own TEXT
                // node (Chromium exposes "Same" twice: the <button> and the
                // text inside it, and after the first interaction the text
                // node walks first). Text has no InvokePattern; its parent is
                // the control the caller meant. One step up, never further.
                if element.control_type() == UIA_TextControlTypeId.0 as u32 {
                    if let Some(parent) = parent_of(&element.0) {
                        if try_invoke(&parent)? {
                            return Ok(());
                        }
                    }
                }
            }
        }
    }
    if !allow_fallback {
        return Err(CoreError::NotActionableInBackground {
            what: "click (no InvokePattern; a coordinate click needs foreground)",
        });
    }
    // Coordinate fallback
    if let Some(rect) = element.bounding_rect() {
        let (cx, cy) = rect.center();
        crate::input::mouse::click(cx, cy)?;
    }
    Ok(())
}

/// Read the current text SELECTION of an element via TextPattern
/// (`GetSelection`). Returns the concatenated selected text across all ranges,
/// or an empty string when nothing is selected or the element doesn't expose
/// TextPattern. Lets an agent confirm/read a selection WITHOUT clobbering the
/// clipboard via Ctrl+C. Works well on native edit/RichEdit/document controls;
/// many Chromium/browser controls don't expose TextPattern faithfully.
pub fn get_selection(element: &UiaElement) -> Result<String, CoreError> {
    unsafe {
        let pattern = match element.0.GetCurrentPattern(UIA_TextPatternId) {
            Ok(p) => p,
            Err(_) => return Ok(String::new()),
        };
        let tp: IUIAutomationTextPattern = match pattern.cast() {
            Ok(t) => t,
            Err(_) => return Ok(String::new()),
        };
        let ranges = match tp.GetSelection() {
            Ok(r) => r,
            Err(_) => return Ok(String::new()),
        };
        let count = ranges.Length().unwrap_or(0);
        let mut out = String::new();
        for i in 0..count {
            if let Ok(range) = ranges.GetElement(i) {
                if let Ok(bstr) = range.GetText(-1) {
                    out.push_str(&bstr.to_string());
                }
            }
        }
        Ok(out)
    }
}

/// Set value via ValuePattern (text inputs).
/// Falls back to clicking + typing if ValuePattern unavailable.
pub fn set_value(element: &UiaElement, value: &str) -> Result<(), CoreError> {
    set_value_ex(element, value, true)
}

/// Set value via ValuePattern. When `allow_fallback` is false (background mode),
/// this NEVER falls back to click+keyboard (which needs foreground and moves the
/// cursor). If the element has no ValuePattern, returns `NotActionableInBackground`.
pub fn set_value_ex(element: &UiaElement, value: &str, allow_fallback: bool) -> Result<(), CoreError> {
    crate::stop::ensure_not_stopped()?;
    unsafe {
        if let Ok(pattern) = element.0.GetCurrentPattern(UIA_ValuePatternId) {
            let vp: IUIAutomationValuePattern = pattern.cast()
                .map_err(|e| CoreError::Win32 { code: e.code().0 as u32, context: "ValuePattern cast" })?;
            let bstr = windows::core::BSTR::from(value);
            vp.SetValue(&bstr)
                .map_err(|e| CoreError::Win32 { code: e.code().0 as u32, context: "ValuePattern.SetValue" })?;
            return Ok(());
        }
    }
    if !allow_fallback {
        return Err(CoreError::NotActionableInBackground {
            what: "type (no ValuePattern; keyboard entry needs foreground)",
        });
    }
    // Fallback: click to focus, clear existing content, then type. Clearing
    // matches ValuePattern.SetValue's replace semantics - without it the
    // keyboard path appends at the cursor instead of replacing the field.
    if let Some(rect) = element.bounding_rect() {
        let (cx, cy) = rect.center();
        crate::input::mouse::click(cx, cy)?;
    }
    // Only clear (Ctrl+A + Delete) when we're confident focus is a text field.
    // On a non-editable control (button, list, or the desktop/Explorer) those
    // keystrokes could select-all + delete files - a destructive mis-fire.
    if is_editable_role(element.control_type()) {
        let _ = crate::input::keyboard::clear_focused_field();
    }
    crate::input::keyboard::type_text(value)
}

/// True for UIA control types that accept typed text (safe to Ctrl+A+Delete).
pub fn is_editable_role(control_type: u32) -> bool {
    matches!(
        super::element::role_id_to_name(control_type),
        "edit" | "document" | "combobox"
    )
}

#[cfg(test)]
mod click_ladder_tests {
    use super::*;

    #[test]
    fn activation_key_follows_the_role() {
        // edit, document, combobox: a click only focuses
        assert_eq!(activation_key_for(50004), None);
        assert_eq!(activation_key_for(50030), None);
        assert_eq!(activation_key_for(50003), None);
        // checkbox and radio: Space (Enter would submit the form)
        assert_eq!(activation_key_for(50002), Some((0x20, BackgroundClickMethod::FocusSpace)));
        assert_eq!(activation_key_for(50013), Some((0x20, BackgroundClickMethod::FocusSpace)));
        // button, tab item, hyperlink: Enter
        assert_eq!(activation_key_for(50000), Some((0x0D, BackgroundClickMethod::FocusEnter)));
        assert_eq!(activation_key_for(50019), Some((0x0D, BackgroundClickMethod::FocusEnter)));
        assert_eq!(activation_key_for(50005), Some((0x0D, BackgroundClickMethod::FocusEnter)));
    }

    #[test]
    fn click_method_names_are_stable() {
        // Agents match on these strings in the ghost_act result.
        let all = [
            (BackgroundClickMethod::Invoke, "invoke"),
            (BackgroundClickMethod::InvokeParent, "invoke_parent"),
            (BackgroundClickMethod::Toggle, "toggle"),
            (BackgroundClickMethod::SelectionItem, "selection_item"),
            (BackgroundClickMethod::ExpandCollapse, "expand_collapse"),
            (BackgroundClickMethod::DefaultAction, "default_action"),
            (BackgroundClickMethod::FocusEnter, "focus_enter"),
            (BackgroundClickMethod::FocusSpace, "focus_space"),
            (BackgroundClickMethod::Focus, "focus"),
        ];
        for (m, s) in all {
            assert_eq!(m.as_str(), s);
        }
    }
}
