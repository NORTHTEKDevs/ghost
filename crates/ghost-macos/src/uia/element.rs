//! Element shapes and the role vocabulary.
//!
//! `role_id_to_name` and `INTERACTIVE_ROLES` are pure lookup tables, in the same
//! UIA control-type-id numeric space Windows uses (`ghost-linux` makes the
//! identical choice for AT-SPI roles): an agent's `role="button"` must mean the
//! same thing on every platform. `UiaElement` wraps a live `AXUIElementRef`
//! (see `ax.rs`); `ax_role_to_id` maps AX roles into that shared id space.

use super::ax::Ax;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundingRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl BoundingRect {
    pub fn center(&self) -> (i32, i32) {
        ((self.left + self.right) / 2, (self.top + self.bottom) / 2)
    }
}

/// A live macOS Accessibility element (`AXUIElementRef`) plus the handle of the
/// window it was found in. `UiaElement::default()` holds no element: every query
/// answers "nothing" and every action answers `Unsupported`.
#[derive(Debug, Clone, Default)]
pub struct UiaElement {
    ax: Option<Ax>,
    window: isize,
}

/// The AX subrole of a password field. Its role is a plain `AXTextField`, so
/// the role table cannot tell it from any other text field; only the subrole can.
const SECURE_SUBROLE: &str = "AXSecureTextField";

/// Whether an AX subrole marks a secure (password) text field.
pub fn is_secure_subrole(subrole: Option<&str>) -> bool {
    subrole == Some(SECURE_SUBROLE)
}

/// Character count from `AXNumberOfCharacters`, otherwise from `AXValue`.
///
/// An empty `AXValue` is zero characters. On an `NSSecureTextField` that is
/// the empty field: a holding one reads as bullets (one per character), not
/// as `""`. `None` only when both attributes are absent. A reported count
/// wins over the string, so `AXValue == ""` with a non-zero count is not zero.
pub fn ax_reported_len(char_count: Option<i64>, value: Option<&str>) -> Option<i64> {
    if let Some(n) = char_count {
        return Some(n);
    }
    value.map(|s| i64::try_from(s.chars().count()).unwrap_or(i64::MAX))
}

/// AX role (and subrole) to the UIA control-type id every engine shares.
pub fn ax_role_to_id(role: &str, subrole: Option<&str>) -> u32 {
    match role {
        "AXButton" => 50000,
        "AXCheckBox" => 50002,
        "AXComboBox" | "AXPopUpButton" => 50003,
        "AXTextField" | "AXTextArea" | "AXSearchField" | "AXSecureTextField" => 50004,
        "AXLink" => 50005,
        "AXImage" => 50006,
        "AXList" => 50008,
        "AXMenu" => 50009,
        "AXMenuBar" => 50010,
        "AXMenuItem" | "AXMenuBarItem" => 50011,
        "AXProgressIndicator" | "AXBusyIndicator" => 50012,
        "AXRadioButton" => 50013,
        "AXScrollBar" => 50014,
        "AXSlider" => 50015,
        "AXIncrementor" => 50016,
        "AXTabGroup" => 50018,
        "AXStaticText" => 50020,
        "AXToolbar" => 50021,
        "AXOutline" => 50023,
        "AXGroup" | "AXRadioGroup" => 50026,
        "AXTable" => 50036,
        "AXRow" => 50029,
        "AXWebArea" => 50030,
        "AXMenuButton" => 50031,
        "AXWindow" => 50032,
        "AXScrollArea" | "AXSplitGroup" | "AXSheet" | "AXDrawer" => 50033,
        "AXColumn" => 50034,
        "AXSplitter" => 50038,
        _ => match subrole {
            Some("AXTabButton") => 50019,
            _ => 50025,
        },
    }
}

impl UiaElement {
    pub fn from_ax(ax: Ax, window: isize) -> Self {
        Self { ax: Some(ax), window }
    }

    pub fn ax(&self) -> Option<&Ax> {
        self.ax.as_ref()
    }

    pub fn name(&self) -> String {
        let Some(ax) = &self.ax else { return String::new() };
        for attr in ["AXTitle", "AXDescription"] {
            if let Some(s) = ax.string_attr(attr).filter(|s| !s.is_empty()) {
                return s;
            }
        }
        // Static text is named by what it says.
        if ax.string_attr("AXRole").as_deref() == Some("AXStaticText") {
            if let Some(s) = ax.string_attr("AXValue").filter(|s| !s.is_empty()) {
                return s;
            }
        }
        if let Some(s) = ax.element_attr("AXTitleUIElement").and_then(|t| t.string_attr("AXValue")).filter(|s| !s.is_empty()) {
            return s;
        }
        // Unlabeled window chrome: name the traffic lights by their subrole.
        match ax.string_attr("AXSubrole").as_deref() {
            Some("AXCloseButton") => "Close".into(),
            Some("AXMinimizeButton") => "Minimize".into(),
            Some("AXZoomButton") => "Zoom".into(),
            _ => String::new(),
        }
    }

    pub fn control_type(&self) -> u32 {
        let Some(ax) = &self.ax else { return 0 };
        let role = ax.string_attr("AXRole").unwrap_or_default();
        ax_role_to_id(&role, ax.string_attr("AXSubrole").as_deref())
    }

    pub fn role_name(&self) -> &'static str {
        role_id_to_name(self.control_type())
    }

    /// True for a secure (password) text field. It keeps the `edit` role every
    /// text field has; macOS hides its value (`AXValue` reads one bullet per
    /// character, or `""` when the field is empty; see [`ax_reported_len`]),
    /// so a caller that reads it back must not take the bullets for the typed
    /// text.
    pub fn is_secure(&self) -> bool {
        is_secure_subrole(self.ax.as_ref().and_then(|ax| ax.string_attr("AXSubrole")).as_deref())
    }

    /// True for a text area inside a web page; see [`super::ax::Ax::is_web_text_area`].
    pub fn is_web_text_area(&self) -> bool {
        self.ax.as_ref().is_some_and(|ax| ax.is_web_text_area())
    }

    pub fn bounding_rect(&self) -> Option<BoundingRect> {
        let (left, top, right, bottom) = self.ax.as_ref()?.frame()?;
        Some(BoundingRect { left, top, right, bottom })
    }

    pub fn is_enabled(&self) -> bool {
        self.is_enabled_checked().unwrap_or(false)
    }

    /// `Some(false)` only when AX says `AXEnabled` is false; an element that does
    /// not report it is enabled, as on the other engines. `None`: no element.
    pub fn is_enabled_checked(&self) -> Option<bool> {
        let ax = self.ax.as_ref()?;
        Some(ax.bool_attr("AXEnabled").unwrap_or(true))
    }

    pub fn is_offscreen(&self) -> bool {
        false
    }

    /// No-op success, mirroring the Windows implementation's own
    /// "unsupported pattern -> Ok, caller proceeds regardless" contract.
    pub fn scroll_into_view(&self) -> Result<(), crate::error::CoreError> {
        Ok(())
    }

    pub fn set_focus(&self) -> Result<(), crate::error::CoreError> {
        let Some(ax) = &self.ax else {
            return Err(crate::error::CoreError::Unsupported { op: "set_focus", needs: "a live AXUIElement" });
        };
        ax.set_bool("AXFocused", true).map_err(|e| super::ax::ax_error(e, "set_focus (AXFocused)"))
    }

    /// Whether the app reports this element as the one with keyboard focus.
    pub fn has_focus(&self) -> bool {
        self.ax.as_ref().and_then(|ax| ax.bool_attr("AXFocused")) == Some(true)
    }

    pub fn native_window_handle(&self) -> isize {
        self.window
    }

    pub fn get_text(&self) -> String {
        self.value_text().unwrap_or_else(|| self.name())
    }

    /// The element's `AXValue` as text (text fields, checkbox and slider state).
    pub fn value_text(&self) -> Option<String> {
        let v = self.ax.as_ref()?.attr("AXValue").ok().flatten()?;
        super::ax::cf_to_string(&v)
    }

    pub fn descriptor(&self) -> ElementDescriptor {
        let r = self.bounding_rect().unwrap_or(BoundingRect { left: 0, top: 0, right: 0, bottom: 0 });
        ElementDescriptor {
            name: self.name(),
            role: self.role_name().to_string(),
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
            enabled: self.is_enabled(),
        }
    }
}

/// Identical to `ghost_core::uia::element::role_id_to_name` / the
/// `ghost_linux` mirror of the same table -- see the module docs.
pub fn role_id_to_name(id: u32) -> &'static str {
    match id {
        50000 => "button",
        50001 => "calendar",
        50002 => "checkbox",
        50003 => "combobox",
        50004 => "edit",
        50005 => "hyperlink",
        50006 => "image",
        50007 => "listitem",
        50008 => "list",
        50009 => "menu",
        50010 => "menubar",
        50011 => "menuitem",
        50012 => "progressbar",
        50013 => "radiobutton",
        50014 => "scrollbar",
        50015 => "slider",
        50016 => "spinner",
        50017 => "statusbar",
        50018 => "tab",
        50019 => "tabitem",
        50020 => "text",
        50021 => "toolbar",
        50022 => "tooltip",
        50023 => "tree",
        50024 => "treeitem",
        50025 => "custom",
        50026 => "group",
        50027 => "thumb",
        50028 => "datagrid",
        50029 => "dataitem",
        50030 => "document",
        50031 => "splitbutton",
        50032 => "window",
        50033 => "pane",
        50034 => "header",
        50035 => "headeritem",
        50036 => "table",
        50037 => "titlebar",
        50038 => "separator",
        _ => "unknown",
    }
}

pub const INTERACTIVE_ROLES: &[&str] = &[
    "button", "edit", "checkbox", "combobox", "menu", "menuitem",
    "tab", "tabitem", "list", "listitem", "toolbar", "radiobutton",
    "hyperlink", "treeitem", "document",
    "splitbutton", "dataitem",
];

#[derive(Debug, Clone)]
pub struct ElementDescriptor {
    pub name: String,
    pub role: String,
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub enabled: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_button_is_50000() {
        assert_eq!(role_id_to_name(50000), "button");
    }

    #[test]
    fn unknown_role_returns_unknown() {
        assert_eq!(role_id_to_name(99999), "unknown");
    }

    #[test]
    fn bounding_rect_center_is_correct() {
        let r = BoundingRect { left: 100, top: 200, right: 300, bottom: 400 };
        assert_eq!(r.center(), (200, 300));
    }

    #[test]
    fn ax_roles_map_into_the_shared_role_names() {
        for (role, name) in [
            ("AXButton", "button"),
            ("AXTextField", "edit"),
            ("AXTextArea", "edit"),
            ("AXStaticText", "text"),
            ("AXCheckBox", "checkbox"),
            ("AXWindow", "window"),
            ("AXUnheardOf", "custom"),
        ] {
            assert_eq!(role_id_to_name(ax_role_to_id(role, None)), name, "{role}");
        }
        assert_eq!(role_id_to_name(ax_role_to_id("AXRadioButton", Some("AXTabButton"))), "radiobutton");
        assert_eq!(role_id_to_name(ax_role_to_id("AXUnheardOf", Some("AXTabButton"))), "tabitem");
    }

    #[test]
    fn an_empty_secure_value_counts_as_zero_and_bullets_do_not() {
        // NSSecureTextField: holding text reads as bullets; after a clear,
        // AXValue is "" and AXNumberOfCharacters is absent.
        assert_eq!(ax_reported_len(None, Some("")), Some(0));
        assert_eq!(ax_reported_len(None, Some("••••••")), Some(6));
        assert_eq!(ax_reported_len(Some(6), Some("")), Some(6), "a count overrides an empty string");
        assert_eq!(ax_reported_len(Some(0), None), Some(0));
        assert_eq!(ax_reported_len(None, None), None, "neither attribute is not the same as empty");
    }

    #[test]
    fn only_the_secure_subrole_marks_a_secure_field() {
        // A password field is role AXTextField, subrole AXSecureTextField; it maps to
        // `edit` like every text field, so the subrole is the only signal.
        assert!(is_secure_subrole(Some("AXSecureTextField")));
        assert!(!is_secure_subrole(Some("AXSearchField")));
        assert!(!is_secure_subrole(None));
        assert_eq!(role_id_to_name(ax_role_to_id("AXTextField", Some("AXSecureTextField"))), "edit");
        assert!(!UiaElement::default().is_secure());
    }

    #[test]
    fn interactive_roles_include_button_and_edit() {
        assert!(INTERACTIVE_ROLES.contains(&"button"));
        assert!(INTERACTIVE_ROLES.contains(&"edit"));
    }
}
