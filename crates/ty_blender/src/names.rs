//! Name sites of UI classes: the arguments that Blender reads as the idname of a menu, a panel or a
//! UI list. Operator idnames are read at the [`SINKS`](crate::SINKS).

/// A method whose argument names a UI class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiClassSink {
    /// The `bpy.types` class that defines it.
    pub class: &'static str,
    pub method: &'static str,
    /// The name of the parameter that takes the idname.
    pub parameter: &'static str,
    /// The separator of the family the idname names (`_MT_`, `_PT_`, `_UL_`).
    pub separator: &'static str,
}

pub const UI_CLASS_SINKS: [UiClassSink; 4] = [
    UiClassSink::new("UILayout", "menu", "menu", "_MT_"),
    UiClassSink::new("UILayout", "menu_contents", "menu", "_MT_"),
    UiClassSink::new("UILayout", "popover", "panel", "_PT_"),
    UiClassSink::new("UILayout", "template_list", "listtype_name", "_UL_"),
];

impl UiClassSink {
    const fn new(
        class: &'static str,
        method: &'static str,
        parameter: &'static str,
        separator: &'static str,
    ) -> Self {
        UiClassSink {
            class,
            method,
            parameter,
            separator,
        }
    }
}

/// The operators whose `name` keyword names a UI class, with the separator of its family:
/// `bpy.ops.wm.call_menu(name="MY_MT_menu")`.
pub const UI_CLASS_OPERATORS: [(&str, &str); 3] = [
    ("wm.call_menu", "_MT_"),
    ("wm.call_menu_pie", "_MT_"),
    ("wm.call_panel", "_PT_"),
];

/// The keyword of the [`UI_CLASS_OPERATORS`] that names the UI class.
pub const UI_CLASS_OPERATOR_KEYWORD: &str = "name";

/// The class attribute that names a parent panel, with the separator of the panel family.
pub const PARENT_PANEL_ATTRIBUTE: (&str, &str) = ("bl_parent_id", "_PT_");
