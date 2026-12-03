//! The attributes a `bpy.types` class object has besides its RNA functions.
//!
//! Blender's RNA properties are attributes of instances only: `bpy.types.Scene.frame_start` raises
//! `AttributeError`, as the class-level `__getattro__` hook in `bpy_rna.cc` is compiled out. The
//! stubs declare them in the class body all the same (`frame_start: int`), as they declare the
//! few class attributes that do exist and the properties Blender's own scripts register, listed
//! here.

/// The class attributes of Blender's structs: `bl_rna` (set on each class by
/// `pyrna_srna_Subtype`), `id_data` (a getset of the `bpy_struct` type, which the stubs redeclare
/// on many structs with a narrower type) and `is_registered`, a property of the metaclass of the
/// registrable structs (`Operator`, `Panel`, ...), which fake-bpy-module declares as an annotation
/// on each of them. `Property.is_registered` and `Function.is_registered` are RNA properties, left
/// unreported.
const STRUCT_CLASS_ATTRIBUTES: [&str; 3] = ["bl_rna", "id_data", "is_registered"];

/// The members that `scripts/modules/_bpy_types.py` defines on built-in structs, by struct: Python
/// properties and class constants, which a class read finds (`bpy.types.Object.children` is the
/// `property` object). fake-bpy-module declares them as annotations, like an RNA property.
/// `_GenericBone`'s members are listed under each of `Bone`, `EditBone` and `PoseBone`.
const PYTHON_MEMBERS: &[(&str, &[&str])] = &[
    ("Bone", &GENERIC_BONE),
    ("BoneCollection", &["bones_recursive"]),
    ("Collection", &["children_recursive", "users_dupli_group"]),
    ("EditBone", &GENERIC_BONE_WITH_CHILDREN),
    ("GreasePencilDrawing", &["strokes"]),
    (
        "HydraRenderEngine",
        &["bl_delegate_id", "bl_use_shading_nodes_custom"],
    ),
    ("Library", &["users_id"]),
    (
        "Mesh",
        &[
            "edge_creases",
            "edge_keys",
            "vertex_creases",
            "vertex_paint_mask",
        ],
    ),
    ("MeshEdge", &["key"]),
    ("MeshLoopTriangle", &["center", "edge_keys"]),
    ("MeshPolygon", &["edge_keys", "loop_indices"]),
    ("NodeSocket", &["links"]),
    (
        "Object",
        &[
            "children",
            "children_recursive",
            "users_collection",
            "users_scene",
        ],
    ),
    ("PoseBone", &GENERIC_BONE_WITH_CHILDREN),
    ("Sound", &["factory"]),
    ("Texture", &["users_material", "users_object_modifier"]),
];

/// The properties of `_GenericBone`, the Python base of `Bone`, `EditBone` and `PoseBone`.
const GENERIC_BONE: [&str; 9] = [
    "basename",
    "center",
    "children_recursive",
    "children_recursive_basename",
    "parent_recursive",
    "vector",
    "x_axis",
    "y_axis",
    "z_axis",
];

/// [`GENERIC_BONE`] and `children`, which `EditBone` and `PoseBone` define in Python (a `Bone`'s
/// `children` is an RNA collection).
const GENERIC_BONE_WITH_CHILDREN: [&str; 10] = [
    "basename",
    "center",
    "children",
    "children_recursive",
    "children_recursive_basename",
    "parent_recursive",
    "vector",
    "x_axis",
    "y_axis",
    "z_axis",
];

/// The Registered properties that Blender's startup packages ([`crate::STARTUP_PACKAGES`]) and
/// default add-ons ([`crate::DEFAULT_ADDONS`]) assign to built-in structs, by struct. The stubs
/// generated from a running Blender declare them like RNA properties
/// (`WindowManager.addon_filter: str`), while a class read gives the declaration, a
/// `bpy.props._PropertyDeferred`: `bl_extract_messages.py` reads
/// `bpy.types.WindowManager.addon_filter.keywords["items"]`. glTF's, which it registers only when
/// one of its options is on, are left out. The `props_rna` feature test compares the list with
/// Blender's (`Property.is_runtime`).
const STARTUP_REGISTRATIONS: &[(&str, &[&str])] = &[
    ("Camera", &["cycles_custom"]),
    ("Curve", &["cycles"]),
    ("Light", &["cycles"]),
    ("Material", &["cycles"]),
    ("Mesh", &["cycles"]),
    ("MetaBall", &["cycles"]),
    (
        "Object",
        &["active_selection_set", "cycles", "selection_sets"],
    ),
    ("Scene", &["cycles", "cycles_curves"]),
    ("View3DShading", &["cycles"]),
    ("ViewLayer", &["cycles"]),
    (
        "WindowManager",
        &[
            "addon_filter",
            "addon_search",
            "addon_support",
            "addon_tags",
            "asset_path_dummy",
            "extension_repo_filter",
            "extension_search",
            "extension_show_panel_available",
            "extension_show_panel_installed",
            "extension_tags",
            "extension_type",
            "extension_use_filter",
            "poselib_previous_action",
            "preset_name",
        ],
    ),
    ("WorkSpace", &["active_addon"]),
    ("World", &["cycles", "cycles_visibility"]),
];

/// Whether Blender's startup packages or default add-ons register `name` on the `bpy.types` struct
/// `class` ([`STARTUP_REGISTRATIONS`]), so that `bpy.types.<class>.<name>` is the declaration.
pub fn is_startup_registration(class: &str, name: &str) -> bool {
    STARTUP_REGISTRATIONS
        .iter()
        .any(|(owner, names)| *owner == class && names.contains(&name))
}

/// Whether `name`, declared in the stub of the `bpy.types` class `class`, is an attribute of the
/// class object at runtime rather than an RNA property: a class attribute of every struct, or a
/// member `_bpy_types.py` defines.
pub fn is_class_attribute(class: &str, name: &str) -> bool {
    STRUCT_CLASS_ATTRIBUTES.contains(&name)
        || PYTHON_MEMBERS
            .iter()
            .any(|(owner, names)| *owner == class && names.contains(&name))
}

#[cfg(test)]
mod tests {
    use super::{is_class_attribute, is_startup_registration};

    #[test]
    fn struct_attributes_and_python_members() {
        assert!(is_class_attribute("Scene", "bl_rna"));
        assert!(is_class_attribute("Object", "id_data"));
        assert!(is_class_attribute("Operator", "is_registered"));
        assert!(is_class_attribute("Object", "children"));
        assert!(is_class_attribute("PoseBone", "x_axis"));
        assert!(!is_class_attribute("Bone", "children"));
        assert!(!is_class_attribute("Scene", "frame_start"));
    }

    #[test]
    fn startup_registrations() {
        assert!(is_startup_registration("WindowManager", "addon_filter"));
        assert!(is_startup_registration("Scene", "cycles"));
        assert!(!is_startup_registration("ID", "cycles"));
        assert!(!is_startup_registration("Scene", "frame_start"));
    }
}
