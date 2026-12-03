//! Guaranteed context members: the members of `bpy.types.Context` that Blender always fills when
//! it calls a Blender callback, so they are never `None` there although the stubs say `X | None`.
//!
//! - `preferences`, `window_manager`, `blend_data`, `scene`, `view_layer`, `tool_settings` and
//!   `collection` are filled in every callback, `Operator.execute` in background mode included:
//!   `preferences` is a static global (`rna_Context_preferences_get`), the window manager and `Main`
//!   live for the whole session, `scene` is the window's or the loaded file's scene, and the view
//!   layer and tool settings belong to the scene (`CTX_data_view_layer`, `scene_init_data`). The
//!   collection is the active layer collection's, else the scene's master collection
//!   (`CTX_data_collection`), so it is `None` exactly when `scene` is.
//! - `area`, `space_data` and `region` are filled when Blender calls the callback in an editor of the
//!   class's `bl_space_type`: a Panel or a Header is registered into that editor's region type and
//!   drawn only there, and a gizmo group is kept in that editor's gizmo map. A Menu, a UIList, an
//!   Operator or a RenderEngine has no `bl_space_type` and runs from any editor, or none.
//! - `window`, `screen` and `workspace` are filled when Blender draws a Panel, Menu, Header or
//!   UIList ([`draws_in_window`]): it draws them only in a window's screen. An operator may run in
//!   background mode, with no window.
//!
//! Only Blender calling the callback guarantees this: a helper function or `bpy.context` while an
//! add-on is imported gets no such promise, and `context.temp_override(scene=None)` breaks it.

/// When Blender fills a member of `bpy.types.Context`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ContextGuarantee {
    /// In every Blender callback.
    Always,
    /// In a callback that Blender calls in an editor of the class's `bl_space_type`
    /// ([`runs_in_editor`]).
    InEditor,
    /// In a draw callback of a Panel, Menu, Header or UIList ([`draws_in_window`]).
    InWindow,
}

/// When Blender fills the member `name` of `bpy.types.Context`, or `None` when it may be `None` in
/// any callback.
pub fn context_guarantee(name: &str) -> Option<ContextGuarantee> {
    match name {
        "preferences" | "window_manager" | "blend_data" | "scene" | "view_layer"
        | "tool_settings" | "collection" => Some(ContextGuarantee::Always),
        "area" | "space_data" | "region" => Some(ContextGuarantee::InEditor),
        "window" | "screen" | "workspace" => Some(ContextGuarantee::InWindow),
        _ => None,
    }
}

/// Whether Blender calls the callback `name` of the root `root` only while it draws a window's
/// screen: the draw callbacks of a Panel, Menu, Header or UIList, which a region, a popup or a
/// `template_list` draws. The window's screen and workspace are then set too.
pub fn draws_in_window(root: &str, name: &str) -> bool {
    matches!(root, "Panel" | "Menu" | "Header" | "UIList")
        && matches!(
            name,
            "draw" | "draw_header" | "draw_header_preset" | "draw_item" | "draw_filter"
        )
}

/// Whether the member `name` of `bpy.types.Context` is an assumed one outside Blender callbacks:
/// `scene`, `view_layer`, `tool_settings` and `collection` hold the window's or the loaded file's
/// scene (or its master collection) wherever
/// Python code runs in ordinary use (a timer runs with the first window set, an app handler, a
/// `--python` script, a test or a preset with the loaded file's scene), and are `None` only under
/// `context.temp_override(scene=None)` or in a FileHandler's import operator run by the collection
/// importer. While an add-on is imported or registered, `bpy.context` has no `scene` at all: it
/// raises, which no type expresses.
///
/// The other Guaranteed members are left out: `preferences` and `window_manager` are never `None`
/// in the stubs, and `blend_data` is not read outside callbacks in practice.
pub fn is_assumed_context_member(name: &str) -> bool {
    matches!(
        name,
        "scene" | "view_layer" | "tool_settings" | "collection"
    )
}

/// Whether the member `name` of `bpy.types.Context` is one of the editor's: `area`, `region` and
/// `space_data`, set when Blender calls the code while it draws an editor.
pub fn is_editor_member(name: &str) -> bool {
    matches!(name, "area" | "region" | "space_data")
}

/// Whether Blender calls the callback `name` of the root `root` while it draws an editor, though the
/// class names no editor of its own: a Panel's, Menu's or asset shelf's `poll`, which Blender runs
/// while drawing a region (`ED_region_panels`, `UI_menutype_draw`), and `RenderEngine.view_update`
/// and `view_draw`, called for the 3D viewport that shows the render. A script, `wm.call_menu` or
/// `wm.call_panel` can poll a menu or panel with no editor, so the editor members there are an
/// Assumption.
pub fn assumes_editor(root: &str, name: &str) -> bool {
    match root {
        "Panel" | "Menu" | "AssetShelf" => name == "poll",
        "RenderEngine" => matches!(name, "view_update" | "view_draw"),
        _ => false,
    }
}

/// Whether a function named `name` draws a tool's settings: `WorkSpaceTool.draw_settings`, or a
/// function the tool system takes as one (`draw_settings`, `draw_settings_interactive_add` in
/// `bl_ui`'s tool definitions). Blender calls it while drawing the tool header or the tool settings
/// of an editor.
pub fn is_tool_draw_settings(name: &str) -> bool {
    name == "draw_settings" || name.starts_with("draw_settings_")
}

/// Whether the member `name` of `bpy.types.Context` is the active object an operator that adds an
/// object makes the new one ([`adds_object`]).
pub fn is_added_object_member(name: &str) -> bool {
    matches!(name, "object" | "active_object")
}

/// Whether the operator `bpy.ops.<category>.<name>` is taken to add an object and make it the
/// active one: `object.add` and every `*_add` operator (`mesh.primitive_cube_add`,
/// `object.light_add`). `ED_object_add_type` selects the new object and makes it active; whether the
/// call succeeded is not visible in the code, so this is an Assumption.
pub fn adds_object(name: &str) -> bool {
    name == "add" || name.ends_with("_add")
}

/// The `type` keyword of an operator call, as far as its syntax shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypeArgument<'a> {
    /// No `type` keyword, nor `**kwargs` that could hold one: the operator's default.
    Absent,
    /// A string literal.
    Literal(&'a str),
    /// Any other value (`type=kind`), or `**kwargs`.
    Unknown,
}

/// The Type tag (`Object.type`) of the object the operator `bpy.ops.<category>.<name>` adds, with
/// the `type` keyword it is given: `mesh.primitive_*_add` adds a `'MESH'` object,
/// `object.add(type='LATTICE')` a `'LATTICE'` one and `object.add()` an `'EMPTY'` one. `None` for
/// `object.add` with a `type` the call doesn't show, for an operator whose object type depends on
/// more than that (`object.effector_add` adds a curve for a guide and an empty otherwise) and for
/// operators that add no object.
pub fn added_object_type(
    category: &str,
    name: &str,
    type_argument: TypeArgument,
) -> Option<&'static str> {
    if name.starts_with("primitive_") {
        return match category {
            "mesh" => Some("MESH"),
            "curve" => Some("CURVE"),
            "surface" => Some("SURFACE"),
            _ => None,
        };
    }
    if category != "object" {
        return None;
    }
    if name == "add" {
        let tag = match type_argument {
            TypeArgument::Absent => "EMPTY",
            TypeArgument::Literal(tag) => tag,
            TypeArgument::Unknown => return None,
        };
        return OBJECT_TYPES.iter().copied().find(|known| *known == tag);
    }
    Some(match name {
        "armature_add" => "ARMATURE",
        "camera_add" => "CAMERA",
        "curves_empty_hair_add" | "curves_random_add" => "CURVES",
        "empty_add" | "empty_image_add" | "collection_instance_add" => "EMPTY",
        "grease_pencil_add" => "GREASEPENCIL",
        "light_add" => "LIGHT",
        "lightprobe_add" => "LIGHT_PROBE",
        "metaball_add" => "META",
        "pointcloud_random_add" => "POINTCLOUD",
        "speaker_add" => "SPEAKER",
        "text_add" => "FONT",
        "volume_add" => "VOLUME",
        _ => return None,
    })
}

/// The values of `Object.type` (`rna_enum_object_type_items`).
const OBJECT_TYPES: &[&str] = &[
    "MESH",
    "CURVE",
    "SURFACE",
    "META",
    "FONT",
    "CURVES",
    "POINTCLOUD",
    "VOLUME",
    "GREASEPENCIL",
    "ARMATURE",
    "LATTICE",
    "EMPTY",
    "LIGHT",
    "LIGHT_PROBE",
    "CAMERA",
    "SPEAKER",
];

/// Whether the file at `path` is a preset that a panel or menu applies: a Python file in a folder
/// named `presets` (`scripts/presets/camera/1_inch.py`, an add-on's `presets/<subdir>/`). Blender
/// runs such a preset with the context of the panel or menu that applies it
/// (`script.execute_preset`). A keymap preset (`presets/keyconfig/`) is not one: Blender runs it
/// when it loads a key configuration (`bpy.utils.keyconfig_set`), with no panel's context.
pub fn is_preset_path(path: &str) -> bool {
    let folders: Vec<&str> = path.split(['/', '\\']).collect();
    let folders = folders.split_last().map_or(&[][..], |(_, folders)| folders);
    folders
        .iter()
        .rposition(|folder| *folder == "presets")
        .is_some_and(|presets| folders.get(presets + 1) != Some(&"keyconfig"))
}

/// The operator whose redo panel or file browser applies the preset at `path`, as Blender names
/// its folder (`WM_PT_operator_presets`): `presets/operator/export_scene.fbx/` for
/// `EXPORT_SCENE_OT_fbx`. Such a preset reads `bpy.context.active_operator` as that operator.
pub fn preset_operator(path: &str) -> Option<&str> {
    let mut folders = path.split(['/', '\\']).rev().skip(1);
    let operator = folders.next()?;
    (folders.next()? == "operator" && folders.next()? == "presets").then_some(operator)
}

/// The struct a preset at `path` reads the context member `member` as, when the panel that applies
/// it shows only for that struct: the sequencer's text-style presets
/// (`presets/sequencer/text_style/`) apply from the Style panel of a text strip, so their
/// `context.active_strip` is a `TextStrip`.
pub fn preset_member_struct(path: &str, member: &str) -> Option<&'static str> {
    let folders: Vec<&str> = path.split(['/', '\\']).collect();
    let folders = folders.split_last().map_or(&[][..], |(_, folders)| folders);
    PRESET_MEMBER_STRUCTS
        .iter()
        .find(|preset| preset.member == member && folders.ends_with(preset.folders))
        .map(|preset| preset.struct_name)
}

/// A preset folder whose presets read a context member as one struct.
struct PresetMemberStruct {
    /// The folders the preset file sits in, innermost last.
    folders: &'static [&'static str],
    /// The context member the presets read.
    member: &'static str,
    /// The `bpy.types` struct the member is when the preset runs.
    struct_name: &'static str,
}

const PRESET_MEMBER_STRUCTS: &[PresetMemberStruct] = &[
    PresetMemberStruct {
        folders: &["presets", "sequencer", "text_style"],
        member: "active_strip",
        struct_name: "TextStrip",
    },
    // The fluid presets apply from the Viscosity panel, which shows only for a domain.
    PresetMemberStruct {
        folders: &["presets", "fluid"],
        member: "fluid",
        struct_name: "_FluidModifier_DOMAIN",
    },
];

/// Whether a preset at `path` takes the pointer `member` of a `struct_name` as set, because the
/// panel that applies it shows only when it is: a Grease Pencil material preset
/// (`presets/gpencil_material/`) applies from the Surface panel of a Grease Pencil material, so
/// its `material.grease_pencil` is set.
pub fn preset_set_pointer(path: &str, struct_name: &str, member: &str) -> bool {
    let folders: Vec<&str> = path.split(['/', '\\']).collect();
    let folders = folders.split_last().map_or(&[][..], |(_, folders)| folders);
    PRESET_SET_POINTERS.iter().any(|preset| {
        preset.struct_name == struct_name
            && preset.member == member
            && folders.ends_with(preset.folders)
    })
}

/// A preset folder whose presets take a pointer of a struct as set.
struct PresetSetPointer {
    /// The folders the preset file sits in, innermost last.
    folders: &'static [&'static str],
    /// The `bpy.types` struct the pointer belongs to.
    struct_name: &'static str,
    /// The pointer.
    member: &'static str,
}

const PRESET_SET_POINTERS: &[PresetSetPointer] = &[PresetSetPointer {
    folders: &["presets", "gpencil_material"],
    struct_name: "Material",
    member: "grease_pencil",
}];

/// Whether Blender calls the callback `name` of the root `root` in an editor of the class's
/// `bl_space_type`: every callback of a Panel and a Header, and of a GizmoGroup but
/// `setup_keymap`, which runs when the key map is set up, outside any editor.
///
/// A `Gizmo` runs in its group's editor too, but that is not confirmed callback by callback, so it
/// is left out.
pub fn runs_in_editor(root: &str, name: &str) -> bool {
    match root {
        "Panel" | "Header" => true,
        "GizmoGroup" => name != "setup_keymap",
        _ => false,
    }
}

/// The `bl_space_type` of the editor a menu with the idname `idname` is drawn in, by the prefix
/// Blender's naming convention gives it: `<PREFIX>_MT_<name>`, `<PREFIX>` being one of the editors'
/// header prefixes (`CLIP_MT_view` is drawn in the clip editor, as its header is `CLIP_HT_header`).
/// Menu search relies on the same convention (each editor's root menu is
/// `<PREFIX>_MT_editor_menus`). `TIME` and `ASSETBROWSER` are modes of the dope sheet and the file
/// browser. `None` for any other idname: a data prefix (`OBJECT_MT_`, `MASK_MT_`) or an add-on's own.
///
/// A menu has no `bl_space_type` and can be drawn from any editor (`wm.call_menu` in a user key
/// map), so this is a convention, not a guarantee.
pub fn menu_space_type(idname: &str) -> Option<&'static str> {
    let (prefix, _) = idname.split_once("_MT_")?;
    MENU_PREFIXES
        .iter()
        .find(|(menu_prefix, _)| *menu_prefix == prefix)
        .map(|(_, space_type)| *space_type)
}

/// The menu idname prefixes and the `bl_space_type` they name: the 19 header prefixes of
/// Blender's editors (`<PREFIX>_HT_header`), and `TIME` and `ASSETBROWSER`.
const MENU_PREFIXES: [(&str, &str); 21] = [
    ("VIEW3D", "VIEW_3D"),
    ("IMAGE", "IMAGE_EDITOR"),
    ("NODE", "NODE_EDITOR"),
    ("SEQUENCER", "SEQUENCE_EDITOR"),
    ("CLIP", "CLIP_EDITOR"),
    ("DOPESHEET", "DOPESHEET_EDITOR"),
    ("GRAPH", "GRAPH_EDITOR"),
    ("NLA", "NLA_EDITOR"),
    ("TEXT", "TEXT_EDITOR"),
    ("CONSOLE", "CONSOLE"),
    ("INFO", "INFO"),
    ("OUTLINER", "OUTLINER"),
    ("PROPERTIES", "PROPERTIES"),
    ("FILEBROWSER", "FILE_BROWSER"),
    ("SPREADSHEET", "SPREADSHEET"),
    ("USERPREF", "PREFERENCES"),
    ("PROJECT", "PROJECT"),
    ("TOPBAR", "TOPBAR"),
    ("STATUSBAR", "STATUSBAR"),
    ("TIME", "DOPESHEET_EDITOR"),
    ("ASSETBROWSER", "FILE_BROWSER"),
];

/// The context path that the `bpy.types` function `class.function`, called with the context,
/// checks when it returns true: the member chain from the context that is then not `None`.
///
/// `XrSessionState.is_running(context)` is true only while the window manager's XR session
/// exists (`WM_xr_session_exists`), and `window_manager.xr_session_state` is that session's state
/// (`rna_WindowManager_xr_session_state_get`), `None` only without one.
pub fn checked_by_call(class: &str, function: &str) -> Option<&'static [&'static str]> {
    CHECKED_BY_CALL
        .iter()
        .find(|(known_class, known_function, _)| {
            *known_class == class && *known_function == function
        })
        .map(|(_, _, path)| *path)
}

const CHECKED_BY_CALL: [(&str, &str, &[&str]); 1] = [(
    "XrSessionState",
    "is_running",
    &["window_manager", "xr_session_state"],
)];

#[cfg(test)]
mod tests {
    use super::{
        ContextGuarantee, TypeArgument, added_object_type, adds_object, assumes_editor,
        context_guarantee, draws_in_window, is_added_object_member, is_assumed_context_member,
        is_editor_member, is_preset_path, is_tool_draw_settings, menu_space_type,
        preset_member_struct, preset_operator, preset_set_pointer, runs_in_editor,
    };

    #[test]
    fn guarantees() {
        assert_eq!(context_guarantee("scene"), Some(ContextGuarantee::Always));
        assert_eq!(
            context_guarantee("tool_settings"),
            Some(ContextGuarantee::Always)
        );
        assert_eq!(
            context_guarantee("space_data"),
            Some(ContextGuarantee::InEditor)
        );
        assert_eq!(
            context_guarantee("collection"),
            Some(ContextGuarantee::Always)
        );
        assert_eq!(
            context_guarantee("window"),
            Some(ContextGuarantee::InWindow)
        );
        assert_eq!(context_guarantee("object"), None);
    }

    #[test]
    fn window_draws() {
        assert!(draws_in_window("Panel", "draw_header_preset"));
        assert!(draws_in_window("UIList", "draw_filter"));
        assert!(draws_in_window("Header", "draw"));
        assert!(!draws_in_window("Panel", "poll"));
        assert!(!draws_in_window("Operator", "draw"));
    }

    #[test]
    fn assumed_members() {
        assert!(is_assumed_context_member("scene"));
        assert!(is_assumed_context_member("view_layer"));
        assert!(is_assumed_context_member("tool_settings"));
        assert!(is_assumed_context_member("collection"));
        assert!(!is_assumed_context_member("blend_data"));
        assert!(!is_assumed_context_member("object"));
    }

    #[test]
    fn editors() {
        assert!(runs_in_editor("Panel", "draw"));
        assert!(runs_in_editor("Header", "draw"));
        assert!(runs_in_editor("GizmoGroup", "setup"));
        assert!(!runs_in_editor("GizmoGroup", "setup_keymap"));
        assert!(!runs_in_editor("Menu", "draw"));
        assert!(!runs_in_editor("Operator", "execute"));
        assert!(!runs_in_editor("Gizmo", "draw"));
    }

    #[test]
    fn editor_members() {
        assert!(is_editor_member("region"));
        assert!(is_editor_member("space_data"));
        assert!(!is_editor_member("window"));
        assert!(assumes_editor("Panel", "poll"));
        assert!(assumes_editor("Menu", "poll"));
        assert!(assumes_editor("RenderEngine", "view_draw"));
        assert!(!assumes_editor("Menu", "draw"));
        assert!(!assumes_editor("RenderEngine", "render"));
        assert!(!assumes_editor("Operator", "poll"));
        assert!(is_tool_draw_settings("draw_settings"));
        assert!(is_tool_draw_settings("draw_settings_interactive_add"));
        assert!(!is_tool_draw_settings("draw"));
    }

    #[test]
    fn added_objects() {
        assert!(adds_object("primitive_cube_add"));
        assert!(adds_object("add"));
        assert!(!adds_object("select_all"));
        assert!(!adds_object("add_named"));
        assert!(is_added_object_member("active_object"));
        assert!(!is_added_object_member("scene"));
        assert_eq!(
            added_object_type("mesh", "primitive_cube_add", TypeArgument::Absent),
            Some("MESH")
        );
        assert_eq!(
            added_object_type(
                "surface",
                "primitive_nurbs_surface_torus_add",
                TypeArgument::Absent
            ),
            Some("SURFACE")
        );
        assert_eq!(
            added_object_type("object", "text_add", TypeArgument::Absent),
            Some("FONT")
        );
        assert_eq!(
            added_object_type("object", "add", TypeArgument::Absent),
            Some("EMPTY")
        );
        assert_eq!(
            added_object_type("object", "add", TypeArgument::Literal("LATTICE")),
            Some("LATTICE")
        );
        assert_eq!(
            added_object_type("object", "add", TypeArgument::Literal("NOPE")),
            None
        );
        assert_eq!(
            added_object_type("object", "add", TypeArgument::Unknown),
            None
        );
        assert_eq!(
            added_object_type("object", "effector_add", TypeArgument::Absent),
            None
        );
        assert_eq!(
            added_object_type("object", "modifier_add", TypeArgument::Absent),
            None
        );
    }

    #[test]
    fn preset_set_pointers() {
        let path = "scripts/presets/gpencil_material/Fill_Only.py";
        assert!(preset_set_pointer(path, "Material", "grease_pencil"));
        assert!(!preset_set_pointer(path, "Material", "node_tree"));
        assert!(!preset_set_pointer(
            "scripts/presets/camera/1_inch.py",
            "Material",
            "grease_pencil"
        ));
        assert_eq!(
            preset_member_struct("scripts/presets/fluid/Honey.py", "fluid"),
            Some("_FluidModifier_DOMAIN")
        );
    }

    #[test]
    fn preset_member_structs() {
        let path = "scripts/presets/sequencer/text_style/Main_Title.py";
        assert_eq!(
            preset_member_struct(path, "active_strip"),
            Some("TextStrip")
        );
        assert_eq!(preset_member_struct(path, "scene"), None);
        assert_eq!(
            preset_member_struct(
                "C:\\addon\\presets\\sequencer\\text_style\\a.py",
                "active_strip"
            ),
            Some("TextStrip")
        );
        assert_eq!(
            preset_member_struct("scripts/presets/camera/1_inch.py", "active_strip"),
            None
        );
        assert_eq!(
            preset_member_struct(
                "scripts/presets/sequencer/text_style/old/a.py",
                "active_strip"
            ),
            None
        );
    }

    #[test]
    fn presets() {
        assert!(is_preset_path("scripts/presets/camera/1_inch.py"));
        assert!(is_preset_path("C:\\addon\\presets\\x\\a.py"));
        assert!(!is_preset_path("scripts/presets.py"));
        assert!(!is_preset_path("addon/operators/presets_menu.py"));
        assert!(!is_preset_path("scripts/presets/keyconfig/Blender.py"));
        assert!(!is_preset_path(
            "scripts/presets/keyconfig/keymap_data/blender_default.py"
        ));
        assert!(is_preset_path(
            "scripts/presets/operator/export_scene.fbx/unity.py"
        ));
        assert_eq!(
            preset_operator("scripts/presets/operator/export_scene.fbx/unity.py"),
            Some("export_scene.fbx")
        );
        assert_eq!(preset_operator("scripts/presets/camera/1_inch.py"), None);
    }

    #[test]
    fn menu_prefixes() {
        assert_eq!(menu_space_type("CLIP_MT_view"), Some("CLIP_EDITOR"));
        assert_eq!(menu_space_type("TIME_MT_view"), Some("DOPESHEET_EDITOR"));
        assert_eq!(menu_space_type("TOPBAR_MT_file"), Some("TOPBAR"));
        assert_eq!(menu_space_type("OBJECT_MT_modifier_add"), None);
        assert_eq!(menu_space_type("MYADDON_MT_menu"), None);
        assert_eq!(menu_space_type("VIEW3D_PT_tools"), None);
    }
}
