//! A built-in RNA property read on the class object: `bpy.types.Scene.frame_start`.
//!
//! Blender's RNA properties are attributes of instances only. A struct's class object has its
//! static and class RNA functions, `bl_rna`, the members Blender's Python code defines and the
//! Registered properties, but no RNA property, so `bpy.types.Scene.frame_start` raises
//! `AttributeError` (the class-level `__getattro__` hook in `bpy_rna.cc` is compiled out). The
//! stubs declare the properties in the class body all the same (`frame_start: int`), and stock ty
//! accepts the read as an `int`:
//!
//! ```python
//! bpy.types.Scene.frame_start  # error: the value is on a scene, `context.scene.frame_start`
//! bpy.types.Scene.bl_rna.properties["frame_start"]  # the property's definition
//! ```
//!
//! An RNA property is an annotated attribute that the stub of a `bpy.types` class declares, other
//! than the class attributes `ty_blender` lists ([`ty_blender::is_class_attribute`]) and the
//! properties Blender's own scripts register, whose class read is the declaration. A read
//! through a `bpy.types` class whose stub body is empty is not one: that is a class Blender's own
//! scripts define and register (`VIEW3D_MT_add`), whose body the stubs leave out and which sets
//! `bl_label` and others as class attributes.

use ruff_db::parsed::parsed_module;
use ruff_python_ast::{self as ast, Expr};
use ty_python_core::definition::{DefinitionKind, DefinitionState};
use ty_python_core::{place_table, use_def_map};

use crate::Db;
use crate::types::context::InferContext;
use crate::types::diagnostic::MISSING_ATTRIBUTE;
use crate::types::{ClassBase, StaticClassLiteral, Type};

use super::member::{body_binds, in_poll};
use super::symbols::bpy_types_class_name;

/// What a read of `name` on the class object `class` finds, when the first class in its MRO that
/// declares `name` is a `bpy.types` class.
pub(super) enum BuiltinClassRead<'db> {
    /// An RNA property, which the stub of the class declares: the read raises `AttributeError`.
    RnaProperty(StaticClassLiteral<'db>),
    /// A property Blender's startup packages or default add-ons register on the class
    /// ([`ty_blender::is_startup_registration`]): the read gives the declaration.
    StartupRegistration,
}

/// What a read of `name` on the class object `class` finds in the `bpy.types` stubs: `None` for a
/// class attribute, a member of a user class, or a read through a class whose stub body is empty.
pub(super) fn builtin_class_read<'db>(
    db: &'db dyn Db,
    class: StaticClassLiteral<'db>,
    name: &str,
) -> Option<BuiltinClassRead<'db>> {
    for base in class.iter_mro(db, None) {
        let base = match base {
            ClassBase::Class(base) => base.class_literal(db).as_static()?,
            // An unknown base may have the attribute.
            ClassBase::Dynamic(_) => return None,
            _ => continue,
        };
        let struct_name = bpy_types_class_name(db, base);
        if body_binds(db, base, name) {
            let struct_name = struct_name?;
            if struct_name == "bpy_struct"
                || ty_blender::is_class_attribute(struct_name, name)
                || !is_annotated_attribute(db, base, name)
            {
                return None;
            }
            return Some(if ty_blender::is_startup_registration(struct_name, name) {
                BuiltinClassRead::StartupRegistration
            } else {
                BuiltinClassRead::RnaProperty(base)
            });
        }
        if struct_name.is_some() && place_table(db, base.body_scope(db)).symbols().len() == 0 {
            return None;
        }
    }
    None
}

/// Whether every declaration of `name` in the body of `class` is an annotation that is not a
/// `ClassVar` (`frame_start: int` or `frame_start: int = ...`), not a method or a `@property`.
fn is_annotated_attribute<'db>(
    db: &'db dyn Db,
    class: StaticClassLiteral<'db>,
    name: &str,
) -> bool {
    let scope = class.body_scope(db);
    let Some(symbol) = place_table(db, scope).symbol_id(name) else {
        return false;
    };
    let mut declarations = use_def_map(db, scope)
        .end_of_scope_symbol_declarations(symbol)
        .filter_map(|declaration| match declaration.declaration {
            DefinitionState::Defined(definition) => Some(definition),
            DefinitionState::Undefined | DefinitionState::Deleted => None,
        })
        .peekable();
    declarations.peek().is_some()
        && declarations.all(|definition| {
            let DefinitionKind::AnnotatedAssignment(assignment) = definition.kind(db) else {
                return false;
            };
            let module = parsed_module(db, definition.python_file(db)).load(db);
            !is_class_var(assignment.annotation(&module))
        })
}

/// Whether `annotation` is `ClassVar` or `ClassVar[...]`, also qualified (`typing.ClassVar`).
fn is_class_var(annotation: &Expr) -> bool {
    let annotation = match annotation {
        Expr::Subscript(subscript) => &*subscript.value,
        annotation => annotation,
    };
    match annotation {
        Expr::Name(name) => name.id == "ClassVar",
        Expr::Attribute(attribute) => attribute.attr.id == "ClassVar",
        _ => false,
    }
}

/// Reports `attribute`, a read of the RNA property `name` that the stub of `owner` declares, on
/// the class object `receiver`, as `missing-attribute`.
pub(super) fn report(
    context: &InferContext<'_, '_>,
    attribute: &ast::ExprAttribute,
    receiver: Type<'_>,
    owner: StaticClassLiteral<'_>,
    name: &str,
) {
    let db = context.db();
    let Some(builder) = context.report_lint(&MISSING_ATTRIBUTE, attribute) else {
        return;
    };
    let mut diagnostic = builder.into_diagnostic(format_args!(
        "Attribute `{name}` can only be accessed on instances, not on the class object `{}` \
         itself.",
        receiver.display(db, context.program_environment()),
    ));
    let owner = owner.name(db);
    diagnostic.help(format_args!(
        "`{name}` is an RNA property of `{owner}`: Blender makes it an attribute of each \
         instance, and the class has no attribute `{name}`; the property's definition is \
         `{owner}.bl_rna.properties[\"{name}\"]`",
    ));
    if in_poll(db, context.scope()) {
        diagnostic.help(format_args!(
            "Blender calls `poll` on the class, without an instance, so it cannot read `{name}`",
        ));
    }
}
