//! Name sites: the arguments that Blender reads as the idname of a menu, a panel or a UI list, or as
//! the name of a property of some data. Operator idnames are read at the [`SINKS`](crate::SINKS).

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

/// Where a [`PropertySink`] takes the data whose property a string names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PropertyData {
    /// The method's receiver: `ob.keyframe_insert("location")`.
    Receiver,
    /// A parameter, by name and position (after `self`): `layout.prop(ob, "location")`.
    Parameter(&'static str, usize),
}

/// A method whose string argument names a property of some data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PropertySink {
    /// The `bpy.types` class that defines it.
    pub class: &'static str,
    pub method: &'static str,
    /// Each data and the parameter (name and position) that names one of its properties.
    pub pairs: &'static [(PropertyData, &'static str, usize)],
    /// Whether the string is a data path (`"location"`, `"modifiers[0].show_viewport"`): only a
    /// single-segment path names a property of the data.
    pub path: bool,
}

const DATA_PROPERTY: &[(PropertyData, &str, usize)] =
    &[(PropertyData::Parameter("data", 0), "property", 1)];
const RECEIVER_PROPERTY: &[(PropertyData, &str, usize)] =
    &[(PropertyData::Receiver, "property", 0)];

pub const PROPERTY_SINKS: [PropertySink; 18] = [
    PropertySink::new("UILayout", "prop", DATA_PROPERTY),
    PropertySink::new("UILayout", "props_enum", DATA_PROPERTY),
    PropertySink::new("UILayout", "prop_menu_enum", DATA_PROPERTY),
    PropertySink::new("UILayout", "prop_with_popover", DATA_PROPERTY),
    PropertySink::new("UILayout", "prop_with_menu", DATA_PROPERTY),
    PropertySink::new("UILayout", "prop_tabs_enum", DATA_PROPERTY),
    PropertySink::new("UILayout", "prop_enum", DATA_PROPERTY),
    PropertySink::new("UILayout", "prop_decorator", DATA_PROPERTY),
    PropertySink::new(
        "UILayout",
        "prop_search",
        &[
            (PropertyData::Parameter("data", 0), "property", 1),
            (
                PropertyData::Parameter("search_data", 2),
                "search_property",
                3,
            ),
        ],
    ),
    PropertySink::new(
        "UILayout",
        "template_list",
        &[
            (PropertyData::Parameter("dataptr", 2), "propname", 3),
            (
                PropertyData::Parameter("active_dataptr", 4),
                "active_propname",
                5,
            ),
        ],
    ),
    PropertySink::new("bpy_struct", "is_property_set", RECEIVER_PROPERTY),
    PropertySink::new("bpy_struct", "is_property_hidden", RECEIVER_PROPERTY),
    PropertySink::new("bpy_struct", "is_property_readonly", RECEIVER_PROPERTY),
    PropertySink::new("bpy_struct", "property_unset", RECEIVER_PROPERTY),
    PropertySink::new(
        "bpy_struct",
        "keyframe_insert",
        &[(PropertyData::Receiver, "data_path", 0)],
    )
    .with_path(),
    PropertySink::new(
        "bpy_struct",
        "keyframe_delete",
        &[(PropertyData::Receiver, "data_path", 0)],
    )
    .with_path(),
    PropertySink::new(
        "bpy_struct",
        "driver_add",
        &[(PropertyData::Receiver, "path", 0)],
    )
    .with_path(),
    PropertySink::new(
        "bpy_struct",
        "driver_remove",
        &[(PropertyData::Receiver, "path", 0)],
    )
    .with_path(),
];

impl PropertySink {
    const fn new(
        class: &'static str,
        method: &'static str,
        pairs: &'static [(PropertyData, &'static str, usize)],
    ) -> Self {
        PropertySink {
            class,
            method,
            pairs,
            path: false,
        }
    }

    const fn with_path(self) -> Self {
        PropertySink { path: true, ..self }
    }
}

/// The class attribute that names a property of the class's own instances: an operator's
/// `bl_property`, the property its search popup and `invoke_props_popup` edit.
pub const OWN_PROPERTY_ATTRIBUTE: &str = "bl_property";

/// Python's keywords, which no attribute can be named.
const PYTHON_KEYWORDS: [&str; 35] = [
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];

/// Why a property cannot be named `name`, or `None` when it can: a property is read as an
/// attribute, so its name is an ASCII identifier and no keyword, and Blender rejects one that starts
/// with `_`.
pub fn property_name_problem(name: &str) -> Option<String> {
    let mut characters = name.chars();
    let Some(first) = characters.next() else {
        return Some("a property name cannot be empty".to_string());
    };
    if first == '_' {
        return Some(format!(
            "Blender rejects property names that start with `_`: `{name}`"
        ));
    }
    if !first.is_ascii_alphabetic() {
        return Some(format!("`{name}` does not start with a letter"));
    }
    if !characters.all(|character| character.is_ascii_alphanumeric() || character == '_') {
        return Some(format!(
            "`{name}` has a character that is not an ASCII letter, digit or `_`"
        ));
    }
    if PYTHON_KEYWORDS.contains(&name) {
        return Some(format!("`{name}` is a Python keyword"));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::property_name_problem;

    #[test]
    fn property_names() {
        assert!(property_name_problem("total").is_none());
        assert!(property_name_problem("count_2").is_none());
        assert!(property_name_problem("2count").is_some());
        assert!(property_name_problem("_count").is_some());
        assert!(property_name_problem("class").is_some());
        assert!(property_name_problem("na me").is_some());
        assert!(property_name_problem("").is_some());
    }
}
