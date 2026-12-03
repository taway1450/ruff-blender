//! A built-in RNA member read on the class object: `bpy.types.Scene.frame_start`,
//! `bpy.types.Scene.frame_set`.
//!
//! Blender's RNA properties and RNA instance methods are attributes of instances only. A struct's
//! class object has its static and class RNA functions (`pyrna_subtype_set_rna`), `bl_rna`, the
//! members Blender's Python code defines and the Registered properties, but no RNA property and
//! no RNA instance method, so `bpy.types.Scene.frame_start` and `bpy.types.Scene.frame_set` raise
//! `AttributeError` (the class-level `__getattro__` hook in `bpy_rna.cc` is compiled out). The
//! stubs declare them in the class body all the same (`frame_start: int`, `@property def location`,
//! `def frame_set(self, ...)`), and stock ty accepts the reads:
//!
//! ```python
//! bpy.types.Scene.frame_start  # error: the value is on a scene, `context.scene.frame_start`
//! bpy.types.Scene.frame_set  # error: call it on a scene, `context.scene.frame_set(1)`
//! bpy.types.Scene.bl_rna.properties["frame_start"]  # the property's definition
//! ```
//!
//! An RNA member is what the stub of a `bpy.types` class declares as an annotated attribute, a
//! `@property` or a method that is neither a classmethod nor a staticmethod, other than the class
//! attributes `ty_blender` lists ([`ty_blender::is_class_attribute`]) and the properties Blender's
//! own scripts register, whose class read is the declaration. A read through a `bpy.types` class
//! whose stub body is empty is not one: that is a class Blender's own scripts define and register
//! (`VIEW3D_MT_add`), whose body the stubs leave out and which sets `bl_label`, `draw` and others
//! as class attributes.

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
    /// An RNA member, which the stub of the class declares: the read raises `AttributeError`.
    Rna {
        owner: StaticClassLiteral<'db>,
        kind: RnaMember,
    },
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
            if struct_name == "bpy_struct" || ty_blender::is_class_attribute(struct_name, name) {
                return None;
            }
            let kind = rna_member(db, base, name)?;
            return Some(
                if kind == RnaMember::Property
                    && ty_blender::is_startup_registration(struct_name, name)
                {
                    BuiltinClassRead::StartupRegistration
                } else {
                    BuiltinClassRead::Rna { owner: base, kind }
                },
            );
        }
        if struct_name.is_some() && place_table(db, base.body_scope(db)).symbols().len() == 0 {
            return None;
        }
    }
    None
}

/// What the stub of a `bpy.types` struct declares an RNA member as.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum RnaMember {
    /// An annotated attribute (`frame_start: int`) or a `@property` (`def location(self)`).
    Property,
    /// A method that is neither a classmethod nor a staticmethod (`def frame_set(self, ...)`).
    Function,
}

/// What the declarations of `name` in the body of `class` make it: `None` for a `ClassVar`, a
/// classmethod or a staticmethod (on the class at runtime), or a declaration of another kind.
fn rna_member<'db>(
    db: &'db dyn Db,
    class: StaticClassLiteral<'db>,
    name: &str,
) -> Option<RnaMember> {
    let scope = class.body_scope(db);
    let symbol = place_table(db, scope).symbol_id(name)?;
    let mut member = None;
    for declaration in use_def_map(db, scope).end_of_scope_symbol_declarations(symbol) {
        let DefinitionState::Defined(definition) = declaration.declaration else {
            continue;
        };
        let module = parsed_module(db, definition.python_file(db)).load(db);
        let kind = match definition.kind(db) {
            DefinitionKind::AnnotatedAssignment(assignment) => {
                if is_class_var(assignment.annotation(&module)) {
                    return None;
                }
                RnaMember::Property
            }
            DefinitionKind::Function(function) => {
                method_kind(&function.node(&module).decorator_list)?
            }
            _ => return None,
        };
        // A `@property` with its setter, or the overloads of one method.
        if member.is_some_and(|member| member != kind) {
            return None;
        }
        member = Some(kind);
    }
    member
}

/// What a method with `decorators` is on a struct: a property for `@property` (or its setter), a
/// function without one, `None` for a classmethod or a staticmethod.
fn method_kind(decorators: &[ast::Decorator]) -> Option<RnaMember> {
    let mut kind = RnaMember::Function;
    for decorator in decorators {
        match &decorator.expression {
            Expr::Name(name) if matches!(name.id.as_str(), "classmethod" | "staticmethod") => {
                return None;
            }
            Expr::Name(name) if name.id == "property" => kind = RnaMember::Property,
            Expr::Attribute(attribute)
                if matches!(attribute.attr.id.as_str(), "setter" | "getter" | "deleter") =>
            {
                kind = RnaMember::Property;
            }
            _ => {}
        }
    }
    Some(kind)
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

/// Reports `attribute`, a read of the RNA member `name` that the stub of `owner` declares, on the
/// class object `receiver`, as `missing-attribute`.
pub(super) fn report(
    context: &InferContext<'_, '_>,
    attribute: &ast::ExprAttribute,
    receiver: Type<'_>,
    owner: StaticClassLiteral<'_>,
    kind: RnaMember,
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
    match kind {
        RnaMember::Property => diagnostic.help(format_args!(
            "`{name}` is an RNA property of `{owner}`: Blender makes it an attribute of each \
             instance, and the class has no attribute `{name}`; the property's definition is \
             `{owner}.bl_rna.properties[\"{name}\"]`",
        )),
        RnaMember::Function => diagnostic.help(format_args!(
            "`{name}` is an RNA function of `{owner}`: Blender binds it to each instance, and \
             the class has no attribute `{name}`; call it on an instance, or read its definition \
             as `{owner}.bl_rna.functions[\"{name}\"]`",
        )),
    }
    if in_poll(db, context.scope()) {
        diagnostic.help(format_args!(
            "Blender calls `poll` on the class, without an instance, so it cannot read `{name}`",
        ));
    }
}
