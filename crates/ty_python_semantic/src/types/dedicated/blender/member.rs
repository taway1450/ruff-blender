//! Property members: the property behind an attribute of a Blender instance.
//!
//! An attribute such as `scene.my_value` or `group.count` can be a property of three origins:
//!
//! - an Annotated property, `count: IntProperty()` in the body of a Property host, which ty already
//!   sees as a class member (type-expression inference gives the annotation its value type);
//! - a Registered property, `bpy.types.Scene.my_value = IntProperty()` anywhere in the add-on, which
//!   no class body declares and which the [Add-on index](super::index) holds instead;
//! - a property that a class decorator adds: `@orientation_helper(...)` gives the class
//!   `axis_forward` and `axis_up`.
//!
//! All origins are resolved by [`instance_property`], so every rule about a property's value type,
//! writability and visibility is decided once, whatever the origin. The hooks into ty's member lookup,
//! attribute reads and writes, override checks and completions all go through it.

use ruff_db::parsed::parsed_module;
use ruff_python_ast as ast;
use ruff_python_ast::name::Name;
use ruff_python_ast::visitor::{Visitor, walk_expr, walk_stmt};
use ty_python_core::ProgramFile;
use ty_python_core::definition::{Definition, DefinitionState};
use ty_python_core::scope::{FileScopeId, NodeWithScopeRef, ScopeId};
use ty_python_core::{place_table, semantic_index, use_def_map};

use crate::place::{Definedness, Place, PlaceAndQualifiers, TypeOrigin};
use crate::types::attribute_write::{
    AttributeWriteRequirement, ClassAttributeWriteMember, ExplicitAttributeWriteRequirement,
    FallbackAttributeWriteRequirement, InstanceAttributeWriteMember, attribute_write_requirement,
};
use crate::types::context::InferContext;
use crate::types::diagnostic::INVALID_ASSIGNMENT;
use crate::types::infer::nearest_enclosing_class;
use crate::types::list_members::Member;
use crate::types::{
    ClassBase, ClassType, IntersectionType, StaticClassLiteral, SubclassOfInner, Type,
    TypeQualifiers, TypeVarBoundOrConstraints, UnionType, definition_expression_type_in_scope,
};
use crate::{Db, ProgramEnvironment};

use super::classes::registered_class;
use super::evaluate::{PropertyValue, property_value};
use super::external::{
    ExternalAddon, ExternalSource, external_addons, external_registration, undeclared_help,
    undeclared_registration,
};
use super::follow::{Resolved, resolve_expression};
use super::index::{
    AddonInProgram, RegisteredProperty, addon_in_program, addon_index, file_facts,
    registered_properties,
};
use super::lints::BLENDER_CLASS_VALUE_WRITE;
use super::mixin_self::mixin_users;
use super::operators::{bpy_ops_module, undeclared_operator_addon};
use super::properties::PropertyDeclaration;
use super::symbols::{
    blender_function_name, blender_module_name, bpy_types_bases, is_bpy_types_class,
    is_property_deferred,
};
use super::vector::module_class;
use super::{
    assumptions, context_assumptions, context_members, id_data, operator_properties, operators,
    pointer_aliases, poll_checks, preferences, rna_class_reads, subclass_members, tag_locals,
    tag_writes, temp_override,
};

/// The property that gives instances of `class` the attribute `name` in `file`.
///
/// The method resolution order is walked from the most derived class. The first class whose
/// decorator adds `name` decides, as does the first whose body declares or assigns `name`: its Annotated property, or nothing when it is a plain class
/// attribute, or when the class is an Ignored host (`value: IntProperty()` on a Panel creates no
/// property). A body that only reads the name (`alias = items`) does not decide. A class whose body
/// does not mention `name` gives way to the last registration of `name` on it in the add-on. A name
/// that no class decides comes from another add-on's registration ([`external_registration`]).
fn instance_property<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    class: StaticClassLiteral<'db>,
    name: &str,
) -> Option<&'db PropertyValue<'db>> {
    match own_instance_property(db, file, class, name) {
        Some(decided) => decided,
        None => external_registration(db, file, class, name).map(|(property, _)| &property.value),
    }
}

/// Where a property is declared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PropertyOrigin<'db> {
    /// `name: SomeProperty()` in the body of the class.
    Annotated(StaticClassLiteral<'db>),
    /// `bpy.types.Owner.name = SomeProperty()` in the add-on, on the owner class.
    Registered(StaticClassLiteral<'db>),
    /// A decorator of the class (`@orientation_helper(...)`).
    Decorator(StaticClassLiteral<'db>),
    /// One of Blender's own properties, which the `bpy.types` class declares in the stubs.
    Builtin(StaticClassLiteral<'db>),
    /// `bpy.types.Owner.name = SomeProperty()` in an add-on the file sees (one it declares, or a
    /// workspace add-on under `[blender] addon-visibility = "workspace"`), on the owner class.
    Visible(StaticClassLiteral<'db>, AddonInProgram<'db>),
}

/// Where the property that gives instances of `class` the attribute `name` in `file` is declared,
/// decided as [`instance_property`] decides it, for editor navigation. A `bpy.types` class that
/// declares `name` decides that it is Blender's own. A name no class decides is a Registered
/// property of an add-on the file sees, when one registers it; the startup packages' and default
/// add-ons' are not followed.
pub(super) fn property_origin<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    class: StaticClassLiteral<'db>,
    name: &str,
) -> Option<PropertyOrigin<'db>> {
    let registered = registered_properties(db, file);
    let registered = registered.iter().any(|property| property.name == name);
    class
        .iter_mro(db, None)
        .find_map(|base| {
            let ClassBase::Class(base) = base else {
                return None;
            };
            let base = base.class_literal(db).as_static()?;
            if decorator_property(db, base, name).is_some() {
                return Some(
                    (!is_ignored_host(db, base)).then_some(PropertyOrigin::Decorator(base)),
                );
            }
            if body_binds(db, base, name) {
                if is_bpy_types_class(db, base) {
                    return Some(Some(PropertyOrigin::Builtin(base)));
                }
                return Some(
                    annotated_property(db, base, name)
                        .filter(|_| !is_ignored_host(db, base))
                        .map(|_| PropertyOrigin::Annotated(base)),
                );
            }
            registered
                .then(|| registered_on(db, file, base, name))
                .flatten()
                .filter(|property| property.accepted)
                .map(|_| Some(PropertyOrigin::Registered(base)))
        })
        .unwrap_or_else(|| {
            let (property, addon) = external_registration(db, file, class, name)?;
            matches!(
                addon.source,
                ExternalSource::Declared | ExternalSource::Workspace
            )
            .then_some(PropertyOrigin::Visible(property.owner, addon.key))
        })
}

/// The add-on Blender enables by default whose registration gives instances of `class` the
/// attribute `name` in `file`, when [`instance_property`] takes it from one.
fn default_addon_property<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    class: StaticClassLiteral<'db>,
    name: &str,
) -> Option<&'db ExternalAddon<'db>> {
    if own_instance_property(db, file, class, name).is_some() {
        return None;
    }
    let (_, addon) = external_registration(db, file, class, name)?;
    (addon.source == ExternalSource::Default).then_some(addon)
}

/// The default add-on whose registration gives some arm of `receiver` the attribute `name` in
/// `file`, taken apart as [`instance_value_type`] does: an arm of a union, an element of an
/// intersection, a bound or constraint of a type variable.
fn default_addon_of<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    file: ProgramFile<'db>,
    receiver: Type<'db>,
    name: &str,
) -> Option<&'db ExternalAddon<'db>> {
    let first = |mut arms: &mut dyn Iterator<Item = &Type<'db>>| {
        Iterator::find_map(&mut arms, |arm| default_addon_of(db, env, file, *arm, name))
    };
    match receiver {
        Type::NominalInstance(instance) => {
            let class = instance.class(db, env).class_literal(db).as_static()?;
            default_addon_property(db, file, class, name)
        }
        Type::Union(union) => first(&mut union.elements(db).iter()),
        Type::Intersection(intersection) => first(&mut intersection.positive(db).iter()),
        Type::TypeVar(typevar) => match typevar.typevar(db).bound_or_constraints(db, env)? {
            TypeVarBoundOrConstraints::UpperBound(bound) => {
                default_addon_of(db, env, file, bound, name)
            }
            TypeVarBoundOrConstraints::Constraints(constraints) => {
                first(&mut constraints.elements(db).iter())
            }
        },
        Type::TypeAlias(alias) => default_addon_of(db, env, file, alias.value_type(db), name),
        _ => None,
    }
}

/// Adds to the `missing-attribute` diagnostic of `receiver.name` the workspace add-on that
/// registers `name` on the receiver's class, when `file` does not see that add-on
/// (`[blender] addon-visibility = "declared"` and no `uses` entry for it), and why an Annotated
/// property is missing on a class object reached through `Self` (`cls.count` in `poll`,
/// `type(self).count`), see [`on_instance_only_attribute`].
pub(crate) fn on_missing_attribute<'db>(
    context: &InferContext<'db, '_>,
    receiver: Type<'db>,
    name: &str,
    diagnostic: &mut ruff_db::diagnostic::Diagnostic,
) {
    let db = context.db();
    let env = context.program_environment();
    let file = context.program_file();
    on_instance_only_attribute(context, receiver, name, diagnostic);
    let addon = match receiver {
        Type::NominalInstance(instance) => {
            let Some(class) = instance.class(db, env).class_literal(db).as_static() else {
                return;
            };
            undeclared_registration(db, file, class, name)
        }
        // `bpy.ops.<category>` and `bpy.ops.<category>.<name>`.
        Type::ModuleLiteral(module) => {
            let Some(module) = bpy_ops_module(db, env, module.module(db)) else {
                return;
            };
            match module.strip_prefix("bpy.ops") {
                Some("") => undeclared_operator_addon(db, file, name, None),
                Some(category) => {
                    let Some(category) = category.strip_prefix('.') else {
                        return;
                    };
                    undeclared_operator_addon(db, file, category, Some(name))
                }
                None => None,
            }
        }
        _ => None,
    };
    if let Some(addon) = addon {
        diagnostic.help(undeclared_help(db, file, addon));
    }
}

/// Explains the `missing-attribute` diagnostic of `receiver.name` on a class object, when `name`
/// is an Annotated property: ty says the attribute is only on instances, and Blender adds why.
///
/// Registration reads `count: IntProperty()` from the class's annotations and leaves no class
/// attribute, so `MyGroup.count` raises `AttributeError` before and after registration: the value
/// is on an instance, the declaration in `__annotations__`. In a `poll` classmethod
/// (`cls.count`) there is no instance at all.
pub(crate) fn on_instance_only_attribute<'db>(
    context: &InferContext<'db, '_>,
    receiver: Type<'db>,
    name: &str,
    diagnostic: &mut ruff_db::diagnostic::Diagnostic,
) {
    let db = context.db();
    let Some(class) = class_object_class(db, context.program_environment(), receiver) else {
        return;
    };
    let Some(declaring) = annotated_property_owner(db, class, name) else {
        return;
    };
    diagnostic.help(format_args!(
        "Blender makes the annotated property `{name}` an attribute of each instance; the class \
         keeps only its declaration, `{}.__annotations__[\"{name}\"]`",
        declaring.name(db),
    ));
    if in_poll(db, context.scope()) {
        diagnostic.help(format_args!(
            "Blender calls `poll` on the class, without an instance, so it cannot read `{name}`",
        ));
    }
}

/// The class behind a class-object receiver, also one reached through `Self` (`cls` in a
/// classmethod, `type(self)`), whose upper bound is an instance of the enclosing class.
pub(super) fn class_object_class<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    receiver: Type<'db>,
) -> Option<StaticClassLiteral<'db>> {
    if let Type::SubclassOf(subclass_of) = receiver
        && let SubclassOfInner::TypeVar(typevar) = subclass_of.subclass_of()
    {
        let Some(TypeVarBoundOrConstraints::UpperBound(Type::NominalInstance(instance))) =
            typevar.typevar(db).bound_or_constraints(db, env)
        else {
            return None;
        };
        return instance.class(db, env).class_literal(db).as_static();
    }
    class_receiver(db, receiver)
}

/// Whether `scope` is a function named `poll` defined in a class body (the classmethod Blender
/// calls before an operator, gizmo group or node exists), or a lambda or comprehension inside it.
pub(super) fn in_poll<'db>(db: &'db dyn Db, scope: ScopeId<'db>) -> bool {
    let file = scope.program_file(db);
    let index = semantic_index(db, file);
    let Some((function, node)) = index
        .ancestor_scopes(scope.file_scope_id(db))
        .find_map(|(id, ancestor)| ancestor.node().as_function().map(|node| (id, node)))
    else {
        return false;
    };
    let in_class_body = index
        .parent_scope_id(function)
        .is_some_and(|parent| index.scope(parent).node().as_class().is_some());
    let module = parsed_module(db, file.python_file(db)).load(db);
    in_class_body && node.node(&module).name.as_str() == "poll"
}

/// The property that the add-on of `file` gives instances of `class` for `name` (see
/// [`instance_property`]): `Some(None)` when a class decides there is none, `None` when no class
/// decides.
fn own_instance_property<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    class: StaticClassLiteral<'db>,
    name: &str,
) -> Option<Option<&'db PropertyValue<'db>>> {
    let registered = registered_properties(db, file);
    let registered = registered.iter().any(|property| property.name == name);
    class.iter_mro(db, None).find_map(|base| {
        let ClassBase::Class(base) = base else {
            return None;
        };
        let base = base.class_literal(db).as_static()?;
        if let Some(property) = decorator_property(db, base, name) {
            return Some(Some(property).filter(|_| !is_ignored_host(db, base)));
        }
        if body_binds(db, base, name) {
            return Some(annotated_property(db, base, name).filter(|_| !is_ignored_host(db, base)));
        }
        // A registration on a class that doesn't accept one (`bpy.types.Area.x = IntProperty()`)
        // creates no property.
        registered
            .then(|| registered_on(db, file, base, name))
            .flatten()
            .filter(|property| property.accepted)
            .map(|property| Some(&property.value))
    })
}

/// The two properties that `@bpy_extras.io_utils.orientation_helper(...)` adds to the class it
/// decorates.
const ORIENTATION_AXES: [&str; 2] = ["axis_forward", "axis_up"];

/// The property that `class` gets for `name` from its decorators. `@orientation_helper(...)` puts
/// `axis_forward` and `axis_up` into the class's own annotations, over any the body declares, as
/// enums of the six axes. No stub can express a decorator that adds attributes to a class.
fn decorator_property<'db>(
    db: &'db dyn Db,
    class: StaticClassLiteral<'db>,
    name: &str,
) -> Option<&'db PropertyValue<'db>> {
    if !ORIENTATION_AXES.contains(&name) {
        return None;
    }
    orientation_axis_property(db, class).as_ref()
}

/// The properties that the decorators of `class` add to its annotations, in their order.
pub(super) fn decorator_properties<'db>(
    db: &'db dyn Db,
    class: StaticClassLiteral<'db>,
) -> Vec<(Name, Option<PropertyValue<'db>>)> {
    orientation_axis_property(db, class)
        .as_ref()
        .map(|property| {
            ORIENTATION_AXES
                .iter()
                .map(|axis| (Name::new_static(axis), Some(property.clone())))
                .collect()
        })
        .unwrap_or_default()
}

/// The six-axis enum property of `axis_forward` and `axis_up`, when `class` is decorated with
/// `@orientation_helper(...)`. The decorator is read from the class statement, and its callee's type
/// from the class definition's inference, so that any import of the function is recognised.
#[salsa::tracked(
    returns(ref),
    cycle_initial=|_, _, _, _| None,
    heap_size=ruff_memory_usage::heap_size
)]
fn orientation_axis_property<'db>(
    db: &'db dyn Db,
    class: StaticClassLiteral<'db>,
) -> Option<PropertyValue<'db>> {
    let module = parsed_module(db, class.program_file(db).python_file(db)).load(db);
    let body_scope = class.body_scope(db);
    let statement = body_scope.node(db).expect_class().node(&module);
    let definition = class.definition(db);
    let scope = definition.scope(db);
    statement
        .decorator_list
        .iter()
        .any(|decorator| {
            let ast::Expr::Call(call) = &decorator.expression else {
                return false;
            };
            let callee = definition_expression_type_in_scope(db, definition, &call.func, scope);
            blender_function_name(db, callee, "bpy_extras.io_utils") == Some("orientation_helper")
        })
        .then(|| {
            PropertyValue::Declarations(Box::new([PropertyDeclaration::static_enum(&[
                "X", "Y", "Z", "-X", "-Y", "-Z",
            ])]))
        })
}

/// The last registration of `name` on `owner` in `file`'s add-on.
fn registered_on<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    owner: StaticClassLiteral<'db>,
    name: &str,
) -> Option<&'db RegisteredProperty<'db>> {
    registered_properties(db, file)
        .iter()
        .rev()
        .find(|property| property.owner == owner && property.name == name)
}

/// The registration of `name` on the first class in the method resolution order of `class` that
/// has one in `file`'s add-on.
pub(super) fn registration_on_class<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    class: StaticClassLiteral<'db>,
    name: &str,
) -> Option<&'db RegisteredProperty<'db>> {
    class.iter_mro(db, None).find_map(|base| match base {
        ClassBase::Class(base) => {
            registered_on(db, file, base.class_literal(db).as_static()?, name)
        }
        _ => None,
    })
}

/// Whether some class in the method resolution order of `class` has a registration of `name` in
/// `file`'s add-on. This is what makes `bpy.types.Scene.my_value` a known name of the class object,
/// for the registration itself and for `del` in `unregister()`.
fn is_registered_on_class<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    class: StaticClassLiteral<'db>,
    name: &str,
) -> bool {
    if !registered_properties(db, file)
        .iter()
        .any(|property| property.name == name)
    {
        return false;
    }
    class.iter_mro(db, None).any(|base| match base {
        ClassBase::Class(base) => base
            .class_literal(db)
            .as_static()
            .is_some_and(|base| registered_on(db, file, base, name).is_some()),
        _ => false,
    })
}

/// Whether the body of `class` declares or assigns `name`.
pub(super) fn body_binds<'db>(db: &'db dyn Db, class: StaticClassLiteral<'db>, name: &str) -> bool {
    let table = place_table(db, class.body_scope(db));
    table.symbol_id(name).is_some_and(|symbol| {
        let symbol = table.symbol(symbol);
        symbol.is_declared() || symbol.is_bound()
    })
}

/// Adds Blender's side to ty's `invalid-attribute-access` for `MyGroup.count = 5`, a value written
/// to the class over an Annotated property: once the class is registered, Blender frees the
/// property (`pyrna_struct_meta_idprop_setattro`), and every instance reads the class value.
pub(crate) fn on_instance_only_write<'db>(
    context: &InferContext<'db, '_>,
    receiver: Type<'db>,
    name: &str,
    diagnostic: &mut ruff_db::diagnostic::Diagnostic,
) {
    let db = context.db();
    let Some(class) = class_object_class(db, context.program_environment(), receiver) else {
        return;
    };
    if annotated_property_owner(db, class, name).is_none() {
        return;
    }
    diagnostic.info(format_args!(
        "Once `{}` is registered, Blender frees the annotated property `{name}` a value is written over, and every instance then reads this one class-wide value, which is not saved with the file",
        class.name(db),
    ));
    diagnostic.help("Write the value on an instance");
}

/// The class in the MRO of `class` whose body declares `name` as an Annotated property that
/// Blender registers (on a property host that does not ignore annotations).
fn annotated_property_owner<'db>(
    db: &'db dyn Db,
    class: StaticClassLiteral<'db>,
    name: &str,
) -> Option<StaticClassLiteral<'db>> {
    let declaring = class.iter_mro(db, None).find_map(|base| match base {
        ClassBase::Class(base) => base
            .class_literal(db)
            .as_static()
            .filter(|base| body_binds(db, *base, name)),
        _ => None,
    })?;
    (annotated_property(db, declaring, name).is_some() && !is_ignored_host(db, declaring))
        .then_some(declaring)
}

/// The property that the class body of `class` declares as `name: SomeProperty(...)`.
pub(super) fn annotated_property<'db>(
    db: &'db dyn Db,
    class: StaticClassLiteral<'db>,
    name: &str,
) -> Option<&'db PropertyValue<'db>> {
    let scope = class.body_scope(db);
    let symbol = place_table(db, scope).symbol_id(name)?;
    use_def_map(db, scope)
        .end_of_scope_symbol_declarations(symbol)
        .find_map(|declaration| match declaration.declaration {
            DefinitionState::Defined(definition) => property_value(db, definition).as_ref(),
            DefinitionState::Undefined | DefinitionState::Deleted => None,
        })
}

/// Whether Blender ignores the annotations of `class`: it derives from a `bpy.types` class, but
/// from none of the Property hosts (a Panel or a Menu, not a `PropertyGroup` or an Operator). A
/// plain class keeps its annotations, as it may be a mixin of a Property host.
pub(super) fn is_ignored_host<'db>(db: &'db dyn Db, class: StaticClassLiteral<'db>) -> bool {
    const PROPERTY_HOSTS: [&str; 11] = [
        "PropertyGroup",
        "Operator",
        "Macro",
        "AddonPreferences",
        "UIList",
        "Node",
        "NodeSocket",
        "NodeTree",
        "NodeTreeInterfaceSocket",
        "Gizmo",
        "KeyConfigPreferences",
    ];
    let mut bases = bpy_types_bases(db, class)
        .filter(|base| *base != "bpy_struct")
        .peekable();
    bases.peek().is_some() && !bases.any(|base| PROPERTY_HOSTS.contains(&base))
}

/// The value type of the attribute `name` read from `receiver` in `file`: ty's own where it finds
/// the attribute, otherwise the one a property ty does not see gives it ([`instance_value_type`]).
pub(super) fn attribute_value_type<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    file: ProgramFile<'db>,
    receiver: Type<'db>,
    name: &str,
) -> Option<Type<'db>> {
    match receiver.member(db, env, name).place {
        Place::Defined(defined) if defined.definedness == Definedness::AlwaysDefined => {
            Some(defined.ty)
        }
        _ => instance_value_type(db, env, file, receiver, name),
    }
}

/// The value type of the attribute `name` read from `receiver` in `file`, when a property that ty
/// does not see gives it one.
///
/// The receiver is taken apart the way ty's member lookup does: every arm of a union and every
/// constraint of a type variable must have the attribute, from its class or from a property; a
/// positive element of an intersection is enough; a bounded type variable reads its bound.
fn instance_value_type<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    file: ProgramFile<'db>,
    receiver: Type<'db>,
    name: &str,
) -> Option<Type<'db>> {
    // An arm that ty resolves itself keeps ty's type; the others need a property.
    let arm_type = |arm: Type<'db>| attribute_value_type(db, env, file, arm, name);
    let all_arms = |arms: &[Type<'db>]| {
        let types = arms
            .iter()
            .map(|arm| arm_type(*arm))
            .collect::<Option<Vec<_>>>()?;
        Some(UnionType::from_elements(db, env, types))
    };
    match receiver {
        Type::NominalInstance(instance) => {
            let class = instance.class(db, env).class_literal(db).as_static()?;
            Some(instance_property(db, file, class, name)?.value_type(db, env))
        }
        Type::Union(union) => all_arms(union.elements(db)),
        Type::Intersection(intersection) => {
            let positive = intersection.positive(db);
            // `hasattr(x, "name")` intersects `x` with a protocol that has the member.
            let checked = positive.iter().any(|element| {
                element.is_protocol_instance()
                    && !element.member(db, env, name).place.is_undefined()
            });
            let types = positive
                .iter()
                .filter_map(|element| {
                    arm_type(*element).or_else(|| {
                        checked
                            .then(|| checked_registration_type(db, env, file, *element, name))
                            .flatten()
                    })
                })
                .collect::<Vec<_>>();
            (!types.is_empty()).then(|| IntersectionType::from_elements(db, env, types))
        }
        Type::TypeVar(typevar) => match typevar.typevar(db).bound_or_constraints(db, env)? {
            TypeVarBoundOrConstraints::UpperBound(bound) => arm_type(bound),
            TypeVarBoundOrConstraints::Constraints(constraints) => {
                all_arms(constraints.elements(db))
            }
        },
        Type::TypeAlias(alias) => instance_value_type(db, env, file, alias.value_type(db), name),
        _ => None,
    }
}

/// The value type of the attribute `name` of the instance `receiver` in `file` after
/// `hasattr(receiver, "name")`, from a registration of `name` that the add-on (or the file, outside
/// an add-on) makes anywhere, also outside the code `register()` runs:
///
/// ```python
/// def on_filter_changed(self, context):          # an update callback
///     bpy.types.Scene.my_filter = bpy.props.CollectionProperty(type=MyItem)
///
/// if hasattr(scene, "my_filter"):
///     for item in scene.my_filter: ...            # `bpy_prop_collection_idprop[MyItem]`
/// ```
///
/// The test shows the registration ran. The last registration of `name` on the first class of the
/// method resolution order that has one decides, as for an indexed one; a class whose body binds
/// `name` decides first ([`own_instance_property`]), and is not looked past here.
fn checked_registration_type<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    file: ProgramFile<'db>,
    receiver: Type<'db>,
    name: &str,
) -> Option<Type<'db>> {
    let Type::NominalInstance(instance) = receiver else {
        return None;
    };
    let class = instance.class(db, env).class_literal(db).as_static()?;
    if own_instance_property(db, file, class, name).is_some() {
        return None;
    }
    let registrations = |file| {
        file_facts(db, file)
            .registered_properties
            .iter()
            .filter(|property| property.name == name && property.accepted)
            .collect::<Vec<_>>()
    };
    let registrations: Vec<&RegisteredProperty<'db>> = match addon_in_program(db, file) {
        Some(addon) => addon
            .files_seen_from(db, file)
            .flat_map(registrations)
            .collect(),
        None => registrations(file),
    };
    let property = class.iter_mro(db, None).find_map(|base| {
        let ClassBase::Class(base) = base else {
            return None;
        };
        let base = base.class_literal(db).as_static()?;
        registrations
            .iter()
            .rev()
            .find(|property| property.owner == base)
    })?;
    Some(property.value.value_type(db, env))
}

/// Whether the instance `element` has the Blender property `name` in `file`: a property of its
/// class or a registration, also one made outside `register()` ([`checked_registration_type`]).
fn has_blender_property<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    file: ProgramFile<'db>,
    element: Type<'db>,
    name: &str,
) -> bool {
    let Type::NominalInstance(instance) = element else {
        return false;
    };
    let Some(class) = instance.class(db, env).class_literal(db).as_static() else {
        return false;
    };
    instance_property(db, file, class, name).is_some()
        || checked_registration_type(db, env, file, element, name).is_some()
}

/// What a write to the attribute `name` of the instance `receiver` in `file` accepts, when a
/// property of either origin gives it the attribute. A vector property accepts more than its value
/// type: `s.location = (0.0, 0.0, 1.0)` where `s.location` is a `Vector`.
fn instance_write_type<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    file: ProgramFile<'db>,
    receiver: Type<'db>,
    name: &str,
) -> Option<Type<'db>> {
    let Type::NominalInstance(instance) = receiver else {
        return None;
    };
    let class = instance.class(db, env).class_literal(db).as_static()?;
    Some(instance_property(db, file, class, name)?.write_type(db, env))
}

/// Whether writing the attribute `name` of `receiver` in `file` hits a read-only property on any
/// arm of the receiver: every arm of a union, element of an intersection and bound or constraint
/// of a type variable is written to.
fn is_read_only<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    file: ProgramFile<'db>,
    receiver: Type<'db>,
    name: &str,
) -> bool {
    let any_arm = |mut arms: &mut dyn Iterator<Item = &Type<'db>>| {
        Iterator::any(&mut arms, |arm| is_read_only(db, env, file, *arm, name))
    };
    match receiver {
        Type::NominalInstance(instance) => instance
            .class(db, env)
            .class_literal(db)
            .as_static()
            .and_then(|class| instance_property(db, file, class, name))
            .is_some_and(|declaration| declaration.is_read_only(db)),
        Type::Union(union) => any_arm(&mut union.elements(db).iter()),
        Type::Intersection(intersection) => any_arm(&mut intersection.positive(db).iter()),
        Type::TypeVar(typevar) => match typevar.typevar(db).bound_or_constraints(db, env) {
            Some(TypeVarBoundOrConstraints::UpperBound(bound)) => {
                is_read_only(db, env, file, bound, name)
            }
            Some(TypeVarBoundOrConstraints::Constraints(constraints)) => {
                any_arm(&mut constraints.elements(db).iter())
            }
            None => false,
        },
        Type::TypeAlias(alias) => is_read_only(db, env, file, alias.value_type(db), name),
        _ => false,
    }
}

/// The class behind a class-object receiver (`bpy.types.Scene`, `type[Scene]`).
fn class_receiver<'db>(db: &'db dyn Db, receiver: Type<'db>) -> Option<StaticClassLiteral<'db>> {
    match receiver {
        Type::ClassLiteral(class) => class.as_static(),
        Type::SubclassOf(subclass_of) => match subclass_of.subclass_of() {
            SubclassOfInner::Class(class) => class.class_literal(db).as_static(),
            _ => None,
        },
        _ => None,
    }
}

/// Whether the class attribute `name` of `class` is hidden because it is an Annotated property.
///
/// Blender replaces the class attribute with an RNA property when it registers the class, so
/// `MyGroup.count` is an `AttributeError` at runtime, while `my_group.count` is the value.
pub(crate) fn hides_class_member<'db>(
    db: &'db dyn Db,
    class: StaticClassLiteral<'db>,
    name: &str,
) -> bool {
    annotated_property(db, class, name).is_some()
}

/// Whether the instance attribute `name` of `class` is hidden because Blender ignores the
/// Annotated property that declares it: `value: IntProperty()` on a Panel creates nothing.
pub(crate) fn hides_instance_member<'db>(
    db: &'db dyn Db,
    class: StaticClassLiteral<'db>,
    name: &str,
) -> bool {
    annotated_property(db, class, name).is_some() && is_ignored_host(db, class)
}

/// Whether overriding `name` of `superclass` with `definition` is never an incompatible override,
/// because one of the two is an Annotated property.
///
/// A subclass may give an inherited property another type (`base_value: StringProperty()` over
/// `base_value: IntProperty()`), or replace it with a plain class attribute (`base_value = 5`),
/// and its instances then have the subclass's attribute.
pub(crate) fn exempts_attribute_override<'db>(
    db: &'db dyn Db,
    superclass: ClassType<'db>,
    name: &str,
    definition: Definition<'db>,
) -> bool {
    property_value(db, definition).is_some()
        || superclass
            .class_literal(db)
            .as_static()
            .is_some_and(|superclass| annotated_property(db, superclass, name).is_some())
}

/// The attribute `attribute` read from `receiver` in the file of `context`, where ty found `place`.
///
/// `context` is where a Blender rule that accepts a narrowed read reports it, at the read.
///
/// When ty finds nothing, or finds it on only some arms of the receiver, a Registered property in
/// the file's add-on gives the attribute its value type. On a class object the attribute is the
/// property declaration, not the value ([`class_read`]), and `del bpy.types.Scene.my_value` in
/// `unregister()` is accepted.
///
/// It also replaces names ty does find: `preferences.addons[__package__].preferences` is the
/// add-on's own preferences class ([`preferences`]), and `bpy.ops` and operator idnames give the
/// add-on's operators.
pub(crate) fn on_load<'db>(
    context: &InferContext<'db, '_>,
    attribute: &ast::ExprAttribute,
    receiver: Type<'db>,
    place: PlaceAndQualifiers<'db>,
) -> PlaceAndQualifiers<'db> {
    let db = context.db();
    let env = context.program_environment();
    let file = context.program_file();
    let name = attribute.attr.id.as_str();
    if name == "preferences"
        && let Some(ty) = preferences::preferences_load(db, env, file, attribute, receiver)
    {
        assumptions::report_preferences_read(context, attribute);
        return Place::bound(ty).into();
    }
    if attribute.ctx.is_load()
        && let Some(class) = operators::conditional_operator(db, file, attribute)
    {
        assumptions::report_conditional_class(
            context,
            attribute,
            &format!("`{}`", display_dotted(attribute)),
            class,
        );
    }
    if let Type::ModuleLiteral(module) = receiver
        && let Some(ty) = operators::module_attribute(
            db,
            env,
            file,
            module.module(db),
            name,
            place.place.is_definitely_bound(),
        )
    {
        return Place::bound(ty).into();
    }
    // `bpy.types.POSELIB_OT_restore_previous_action`: a class the add-on registers.
    if let Type::ModuleLiteral(module) = receiver
        && place.is_undefined()
        && let Some(module_file) = module.module(db).file(db)
        && blender_module_name(db, ProgramFile::new(db, module_file, file.program(db)))
            == Some("bpy.types")
        && let Some(class) = registered_class(db, file, name)
    {
        return Place::bound(Type::from(class)).into();
    }
    // `layout.operator("my_addon.run").count`: the operator's properties, also where the stub's
    // `__getattr__` accepts any name.
    if let Some(member) = operator_properties::load(context, attribute, receiver) {
        return member;
    }
    if name == "properties"
        && let Some(ty) = operator_properties::own_properties(db, env, file, receiver)
    {
        return Place::bound(ty).into();
    }
    if name == "layout" && is_drawn_layout(db, file, attribute) {
        return place.map_type(|ty| without_none(db, ty));
    }
    if name == "id_data"
        && let Some(ty) = id_data::id_data_type(db, env, receiver)
    {
        return Place::bound(ty).into();
    }
    // `fluid.domain_settings` after `fluid.fluid_type = 'DOMAIN'`.
    if let Some(member) = tag_writes::on_load(context, attribute, receiver) {
        return member;
    }
    // `strip.speed_control` under `if strip_type == 'SPEED':`, after `strip_type = strip.type`.
    if let Some(member) = tag_locals::on_load(context, attribute, receiver) {
        return member;
    }
    // A Grease Pencil brush's settings, a member passed to `temp_override`.
    if let Some(member) = pointer_aliases::on_load(context, attribute, place) {
        return member;
    }
    if let Some(member) = temp_override::on_load(context, attribute, receiver, place) {
        return member;
    }
    // `context.scene` inside a Blender callback, and a pointer its class's `poll()` checked
    // (`context.object` in `draw`), narrowed further.
    let guaranteed = context_members::on_load(context, attribute, receiver, place);
    if let Some(member) = poll_checks::on_load(context, attribute, guaranteed.unwrap_or(place)) {
        return member;
    }
    if let Some(member) = guaranteed {
        return member;
    }
    if let Some(member) = context_assumptions::on_load(context, attribute, receiver, place) {
        return member;
    }
    if let Some(member) =
        context_assumptions::on_preset_pointer_load(context, attribute, receiver, place)
    {
        return member;
    }
    // `scene.x` after `hasattr(scene, "x")`: ty reads the protocol's `object`, while a property `x`
    // of the scene's class gives its type, also one only registered outside `register()`
    // ([`checked_registration_type`]).
    if attribute.ctx.is_load()
        && place.place.is_definitely_bound()
        && let Type::Intersection(intersection) = receiver
        && intersection
            .positive(db)
            .iter()
            .any(|element| has_blender_property(db, env, file, *element, name))
        && let Some(ty) = instance_value_type(db, env, file, receiver, name)
    {
        return Place::bound(ty).into();
    }
    // `bpy.types.Scene.frame_start`, `bpy.types.Scene.frame_set`: an RNA property or instance
    // method the stubs declare, read on the class, is an error. A property Blender's own scripts or a visible add-on register is the declaration
    // (`bpy.types.WindowManager.addon_filter`, which the stubs also declare).
    if attribute.ctx.is_load()
        && place.place.is_definitely_bound()
        && let Some(class) = class_object_class(db, env, receiver)
        && let Some(read) = rna_class_reads::builtin_class_read(db, class, name)
    {
        if let Some(ty) = class_read(context, attribute, class, name) {
            return Place::bound(ty).into();
        }
        return match read {
            rna_class_reads::BuiltinClassRead::StartupRegistration => {
                property_deferred(db, env).map_or(place, |ty| Place::bound(ty).into())
            }
            rna_class_reads::BuiltinClassRead::Rna { owner, kind } => {
                rna_class_reads::report(context, attribute, receiver, owner, kind, name);
                Place::bound(Type::unknown()).into()
            }
        };
    }
    if place.place.is_definitely_bound() {
        return place;
    }
    if let Some(class) = class_receiver(db, receiver) {
        if attribute.ctx.is_del()
            && place.is_undefined()
            && is_registered_on_class(db, file, class, name)
        {
            return Place::bound(Type::unknown()).into();
        }
        if attribute.ctx.is_load()
            && let Some(ty) = class_read(context, attribute, class, name)
        {
            return Place::bound(ty).into();
        }
        return place;
    }
    match instance_value_type(db, env, file, receiver, name) {
        Some(ty) => {
            if attribute.ctx.is_load()
                && let Type::NominalInstance(instance) = receiver
                && let Some(class) = instance.class(db, env).class_literal(db).as_static()
            {
                if let Some(property) = registration_on_class(db, file, class, name) {
                    if let Some(key) = addon_in_program(db, file) {
                        assumptions::report_conditional_property(
                            context,
                            attribute,
                            key,
                            property.owner,
                            &property.name,
                        );
                    }
                } else if own_instance_property(db, file, class, name).is_none()
                    && let Some((property, addon)) = external_registration(db, file, class, name)
                {
                    assumptions::report_conditional_property(
                        context,
                        attribute,
                        addon.key,
                        property.owner,
                        &property.name,
                    );
                }
            }
            if attribute.ctx.is_load()
                && let Some(addon) = default_addon_of(db, env, file, receiver, name)
            {
                assumptions::report_default_addon(context, attribute, &addon.name);
            }
            Place::bound(ty).into()
        }
        // `ob.constraints[0].target`: a member only some refined subclasses declare.
        None => subclass_members::on_load(context, attribute, receiver, place).unwrap_or(place),
    }
}

/// The type of `class.name` read on the class object, when `name` is a Registered property of
/// `class` or a base: the `bpy.props._PropertyDeferred` of the stubs.
///
/// `bpy.types.Scene.my_value = IntProperty()` registers the property and also stores the
/// declaration as a class attribute, so `bpy.types.Scene.my_value` (or `type(scene).my_value`)
/// gives the declaration back, not the value: code reads its `keywords`
/// (`bpy.types.WindowManager.addon_filter.keywords["items"]`) or tests `hasattr` on it. An
/// Annotated property leaves no class attribute, so `MyGroup.count` stays an error.
///
/// The registration is looked up as for an instance read, the file's own add-on first, then the
/// Visible add-ons, and a read that relies on a conditional registration or a default add-on is
/// reported the same way.
fn class_read<'db>(
    context: &InferContext<'db, '_>,
    attribute: &ast::ExprAttribute,
    class: StaticClassLiteral<'db>,
    name: &str,
) -> Option<Type<'db>> {
    let db = context.db();
    let env = context.program_environment();
    let file = context.program_file();
    let deferred = property_deferred(db, env)?;
    if let Some(property) = registration_on_class(db, file, class, name) {
        if let Some(key) = addon_in_program(db, file) {
            assumptions::report_conditional_property(
                context,
                attribute,
                key,
                property.owner,
                &property.name,
            );
        }
    } else {
        let (property, addon) = external_registration(db, file, class, name)?;
        if addon.source == ExternalSource::Default {
            assumptions::report_default_addon(context, attribute, &addon.name);
        } else {
            assumptions::report_conditional_property(
                context,
                attribute,
                addon.key,
                property.owner,
                &property.name,
            );
        }
    }
    Some(deferred)
}

/// Reports `blender-class-value-write` for `owner.name = value` where `owner` is a class object,
/// `name` a Registered property (of the file's add-on, a Visible add-on or Blender's own scripts)
/// or a built-in RNA property of it, and `value` is no declaration: Blender frees the Registered
/// property and keeps the value as a class attribute, or keeps a class attribute no instance reads.
fn check_class_value_write<'db>(
    context: &InferContext<'db, '_>,
    target: &ast::ExprAttribute,
    object_ty: Type<'db>,
    name: &str,
    value_ty: Type<'db>,
) {
    let db = context.db();
    let env = context.program_environment();
    let file = context.program_file();
    let Some(class) = class_object_class(db, env, object_ty) else {
        return;
    };
    let is_declaration = |ty: Type<'db>| ty.is_dynamic() || is_property_deferred(db, env, ty);
    let may_be_declaration = match value_ty {
        Type::Union(union) => union.elements(db).iter().any(|ty| is_declaration(*ty)),
        ty => is_declaration(ty),
    };
    if may_be_declaration || value_ty.is_never() {
        return;
    }
    let registered = registration_on_class(db, file, class, name).is_some()
        || external_registration(db, file, class, name).is_some();
    // Whether the write frees a Registered property, rather than shadowing a built-in one. (Over an
    // Annotated property, ty reports `invalid-attribute-access` and `on_instance_only_write` adds
    // that Blender frees it too.)
    let frees = registered
        || match rna_class_reads::builtin_class_read(db, class, name) {
            Some(rna_class_reads::BuiltinClassRead::StartupRegistration) => true,
            Some(rna_class_reads::BuiltinClassRead::Rna {
                kind: rna_class_reads::RnaMember::Property,
                ..
            }) => false,
            _ => return,
        };
    let Some(builder) = context.report_lint(&BLENDER_CLASS_VALUE_WRITE, target) else {
        return;
    };
    let mut diagnostic = if frees {
        let mut diagnostic = builder.into_diagnostic(format_args!(
            "Writing a value to `{name}` on the class frees the Registered property",
        ));
        diagnostic.info(
            "Every instance then reads this one class-wide value, which is not saved with the file",
        );
        diagnostic
    } else {
        builder.into_diagnostic(format_args!(
            "Writing a value to `{name}` on the class sets a class attribute that no instance reads",
        ))
    };
    diagnostic.help(format_args!(
        "Write the value on an instance of `{}`, or assign a declaration to register the property",
        class.name(db),
    ));
}

/// An instance of the stubs' `bpy.props._PropertyDeferred`, what `bpy.props.IntProperty()` and the
/// other property functions return.
fn property_deferred<'db>(db: &'db dyn Db, env: &ProgramEnvironment<'db>) -> Option<Type<'db>> {
    let deferred = module_class(db, env, "bpy.props", "_PropertyDeferred")?;
    Some(Type::instance(db, env, deferred.default_specialization(db)))
}

/// The dotted source of `expression`, as far as it is names and attributes (`bpy.ops.my.run`).
fn display_dotted(expression: &ast::ExprAttribute) -> String {
    match &*expression.value {
        ast::Expr::Name(name) => format!("{}.{}", name.id, expression.attr.id),
        ast::Expr::Attribute(value) => format!("{}.{}", display_dotted(value), expression.attr.id),
        _ => expression.attr.id.to_string(),
    }
}

/// The callbacks in which Blender gives `self.layout` a layout, by the `bpy.types` class that
/// declares them. Elsewhere (`poll`, a timer, `AddonPreferences.draw`, an Operator's `execute`) it
/// may be `None`.
const DRAW_CALLBACKS: [(&str, &[&str]); 1] = [("Operator", &["draw"])];

/// The `bpy.types` classes whose instances Python only ever sees while Blender draws them: a Panel,
/// Menu or Header instance exists only in its `draw` callbacks (`poll` is a classmethod), so every
/// instance method of such a class, `draw` or a helper it calls on `self`, runs while the layout is
/// set.
const DRAWN_CLASSES: [&str; 3] = ["Panel", "Menu", "Header"];

/// Whether `attribute` reads the layout of the instance being drawn: its receiver is the first
/// parameter (`self`) of a draw callback ([`is_draw_callback`]), in its body or in a comprehension
/// or lambda inside it. Another instance's `layout` (`other.layout`) may still be `None`.
fn is_drawn_layout<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    attribute: &ast::ExprAttribute,
) -> bool {
    let ast::Expr::Name(receiver) = &*attribute.value else {
        return false;
    };
    let index = semantic_index(db, file);
    let Some(scope) = index.try_expression_scope_id(&*attribute.value) else {
        return false;
    };
    let Some((function, node)) = index
        .ancestor_scopes(scope)
        .find_map(|(id, ancestor)| Some((id, ancestor.node().as_function()?)))
    else {
        return false;
    };
    let module = parsed_module(db, file.python_file(db)).load(db);
    let parameters = &node.node(&module).parameters;
    let first = parameters.posonlyargs.iter().chain(&parameters.args).next();
    first.is_some_and(|first| first.parameter.name.id == receiver.id)
        && *is_draw_callback(db, function.to_scope_id(db, file))
}

/// Whether the function scope `function` is a draw callback: a method, in the body of a class
/// deriving from the `bpy.types` class that declares the callback ([`DRAW_CALLBACKS`]), or any
/// instance method of a class deriving from a Panel, Menu or Header ([`DRAWN_CLASSES`]). A
/// module-level function whose first parameter is annotated with such a class
/// (`def menu_func(self: Menu, context)`, a function given to `Menu.append`) is one too: its first
/// argument is an instance, which exists only while Blender draws it.
///
/// The callback is found by its name, not by registration: an unregistered base's `draw` is
/// inherited by the registered subclass that Blender calls it on. Since the hook changes the type
/// of the expression, `layout = self.layout` is a `UILayout` too.
#[salsa::tracked(cycle_initial=|_, _, _, _| false, heap_size=ruff_memory_usage::heap_size)]
fn is_draw_callback<'db>(db: &'db dyn Db, function: ScopeId<'db>) -> bool {
    let file = function.program_file(db);
    let index = semantic_index(db, file);
    let Some(parent) = index.parent_scope_id(function.file_scope_id(db)) else {
        return false;
    };
    let in_class_body = index.scope(parent).node().as_class().is_some();
    let Some(node) = function.node(db).as_function() else {
        return false;
    };
    let module = parsed_module(db, file.python_file(db)).load(db);
    let node = node.node(&module);
    if !in_class_body {
        return parent.is_global()
            && has_drawn_first_parameter(db, parent.to_scope_id(db, file), node);
    }
    let name = node.name.as_str();
    let Some(class) = nearest_enclosing_class(db, index, function) else {
        return false;
    };
    let is_instance_method = !node.decorator_list.iter().any(|decorator| {
        decorator
            .expression
            .as_name_expr()
            .is_some_and(|decorator| {
                matches!(decorator.id.as_str(), "classmethod" | "staticmethod")
            })
    });
    let is_drawn = |class| {
        bpy_types_bases(db, class).any(|base| {
            (is_instance_method && DRAWN_CLASSES.contains(&base))
                || DRAW_CALLBACKS
                    .iter()
                    .any(|(root, callbacks)| *root == base && callbacks.contains(&name))
        })
    };
    is_drawn(class)
        || {
            // A mixin's method is drawn when it is for every user of the mixin.
            let users = mixin_users(db, class);
            !users.is_empty() && users.iter().all(|user| is_drawn(*user))
        }
        || (is_instance_method && is_draw_helper(db, file, parent, node))
}

/// Whether `method`, an instance method in the body of the class scope `class_scope`, is a helper
/// that its class calls only while drawing:
///
/// ```python
/// class MY_OT_install(Operator):
///     def draw(self, context):
///         self._draw_options()       # the only use of `_draw_options`
///
///     def _draw_options(self):
///         self.layout.prop(self, "target")   # `UILayout`, as in `draw`
/// ```
///
/// Every use of `self.<name>` in the methods of the class body is a call, there is at least one,
/// and each is directly in a method that is a draw callback itself (`draw`, or another such
/// helper). A use as a value (`self.handler = self._draw_options`), one in a nested function or
/// lambda (which may run after `draw` returns) or a use of the bare name in the class body makes
/// the method an ordinary one, whose `self.layout` may be `None`. Calls from outside the class body
/// are not seen.
fn is_draw_helper<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    class_scope: FileScopeId,
    method: &ast::StmtFunctionDef,
) -> bool {
    let index = semantic_index(db, file);
    let Some(class) = index.scope(class_scope).node().as_class() else {
        return false;
    };
    let module = parsed_module(db, file.python_file(db)).load(db);
    let class = class.node(&module);
    let name = &method.name.id;
    let mut called = false;
    for statement in &class.body {
        let ast::Stmt::FunctionDef(caller) = statement else {
            // `handler = _draw_options` in the class body.
            let mut uses = BareNameUses { name, found: false };
            uses.visit_stmt(statement);
            if uses.found {
                return false;
            }
            continue;
        };
        let parameters = &caller.parameters;
        let Some(receiver) = parameters.posonlyargs.iter().chain(&parameters.args).next() else {
            continue;
        };
        let mut uses = SelfUses {
            receiver: &receiver.parameter.name.id,
            name,
            nested: 0,
            calls: 0,
            other: false,
        };
        uses.visit_body(&caller.body);
        if uses.other {
            return false;
        }
        // A recursive call adds nothing: the method is drawn only if its other callers are.
        if uses.calls == 0 || caller.name.id == *name {
            continue;
        }
        let caller = index
            .node_scope(NodeWithScopeRef::Function(caller))
            .to_scope_id(db, file);
        if !*is_draw_callback(db, caller) {
            return false;
        }
        called = true;
    }
    called
}

/// The uses of `<receiver>.<name>` in a method body: calls made directly in the body, and any other
/// use (as a value, or in a nested function, class or lambda).
struct SelfUses<'a> {
    receiver: &'a Name,
    name: &'a Name,
    /// How many nested functions, classes and lambdas the visitor is in.
    nested: usize,
    calls: usize,
    other: bool,
}

impl SelfUses<'_> {
    fn is_use(&self, expression: &ast::Expr) -> bool {
        matches!(
            expression,
            ast::Expr::Attribute(attribute)
                if attribute.attr.id == *self.name
                    && matches!(&*attribute.value, ast::Expr::Name(value) if value.id == *self.receiver)
        )
    }
}

impl<'a> Visitor<'a> for SelfUses<'_> {
    fn visit_stmt(&mut self, statement: &'a ast::Stmt) {
        if matches!(
            statement,
            ast::Stmt::FunctionDef(_) | ast::Stmt::ClassDef(_)
        ) {
            self.nested += 1;
            walk_stmt(self, statement);
            self.nested -= 1;
        } else {
            walk_stmt(self, statement);
        }
    }

    fn visit_expr(&mut self, expression: &'a ast::Expr) {
        match expression {
            ast::Expr::Call(call) if self.nested == 0 && self.is_use(&call.func) => {
                self.calls += 1;
                for argument in call.arguments.iter_source_order() {
                    self.visit_expr(argument.value());
                }
            }
            ast::Expr::Lambda(_) => {
                self.nested += 1;
                walk_expr(self, expression);
                self.nested -= 1;
            }
            _ if self.is_use(expression) => self.other = true,
            _ => walk_expr(self, expression),
        }
    }
}

/// Whether a statement of a class body names `name` (`handler = _draw_options`).
struct BareNameUses<'a> {
    name: &'a Name,
    found: bool,
}

impl<'a> Visitor<'a> for BareNameUses<'_> {
    fn visit_expr(&mut self, expression: &'a ast::Expr) {
        if let ast::Expr::Name(name) = expression
            && name.id == *self.name
        {
            self.found = true;
        }
        walk_expr(self, expression);
    }
}

/// Whether the first parameter of the module-level function `node`, defined in `scope`, is
/// annotated with a class deriving from a Panel, Menu or Header ([`DRAWN_CLASSES`]).
fn has_drawn_first_parameter<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    node: &ast::StmtFunctionDef,
) -> bool {
    let parameters = &node.parameters;
    let Some(annotation) = parameters
        .posonlyargs
        .iter()
        .chain(&parameters.args)
        .next()
        .and_then(|first| first.parameter.annotation.as_deref())
    else {
        return false;
    };
    let Some(Resolved::Value(Type::ClassLiteral(class))) =
        resolve_expression(db, scope, annotation)
    else {
        return false;
    };
    class
        .as_static()
        .is_some_and(|class| bpy_types_bases(db, class).any(|base| DRAWN_CLASSES.contains(&base)))
}

/// `ty` without `None`.
pub(super) fn without_none<'db>(db: &'db dyn Db, ty: Type<'db>) -> Type<'db> {
    match ty {
        Type::Union(union) => union.filter(db, |element| !element.is_none(db)),
        _ => ty,
    }
}

/// The write requirement of `object_ty.attribute = ...` in `file`, given the one ty computed.
///
/// Where ty finds no declared member, a Registered property in the file's add-on decides: an
/// instance write must be assignable to the property's write type, and a write to the class object
/// (the registration itself) is unconstrained. Where ty finds the instance attribute that an
/// Annotated property declares, which has the value type, the write type replaces it. The two
/// differ only for a vector property. Read-only properties are rejected afterwards by [`check_property_write`].
///
/// ty resolves a union receiver arm by arm (`Scene | Object`, or `Scene | Unknown` for an item of
/// a list that typed and untyped code filled), so the requirement of each arm passes through here
/// too.
pub(in crate::types) fn on_store<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    file: ProgramFile<'db>,
    attribute: &str,
    requirement: AttributeWriteRequirement<'db>,
) -> AttributeWriteRequirement<'db> {
    // `layout.operator("my_addon.run").count = 1` writes an operator property.
    if let AttributeWriteRequirement::Any { object_ty, .. }
    | AttributeWriteRequirement::All { object_ty, .. } = requirement
        && let Some(write) = operator_properties::write_type(db, env, file, object_ty, attribute)
    {
        return match write {
            Some(ty) => AttributeWriteRequirement::Instance {
                object_ty,
                receiver: None,
                member: InstanceAttributeWriteMember::Explicit {
                    member: ExplicitAttributeWriteRequirement::AssignableTo {
                        ty,
                        origin: TypeOrigin::Declared,
                        qualifiers: TypeQualifiers::empty(),
                    },
                    fallback: None,
                },
            },
            None => AttributeWriteRequirement::CannotAssign,
        };
    }
    // `coll.my_prop = 1` after `if coll:` (`BoneCollection & ~AlwaysFalsy`) or `hasattr`: ty
    // resolves the write on the positive elements of the intersection later, without this hook, so
    // the element that has the property decides here.
    if let AttributeWriteRequirement::Any {
        intersection,
        receiver,
        ..
    } = requirement
        && let Some(element) = intersection
            .positive(db)
            .iter()
            .find(|element| instance_write_type(db, env, file, **element, attribute).is_some())
    {
        return on_store(
            db,
            env,
            file,
            attribute,
            attribute_write_requirement(db, env, *element, attribute, receiver),
        );
    }
    match requirement {
        AttributeWriteRequirement::Instance {
            object_ty,
            receiver,
            member: InstanceAttributeWriteMember::SetAttr,
        } if let Some(ty) = instance_write_type(db, env, file, object_ty, attribute)
            .or_else(|| instance_value_type(db, env, file, object_ty, attribute)) =>
        {
            AttributeWriteRequirement::Instance {
                object_ty,
                receiver,
                member: InstanceAttributeWriteMember::Explicit {
                    member: ExplicitAttributeWriteRequirement::AssignableTo {
                        ty,
                        origin: TypeOrigin::Declared,
                        qualifiers: TypeQualifiers::empty(),
                    },
                    fallback: None,
                },
            }
        }
        // `count: IntProperty()` without a value declares an instance attribute, not a class one.
        AttributeWriteRequirement::Instance {
            object_ty,
            receiver,
            member:
                InstanceAttributeWriteMember::Instance(
                    FallbackAttributeWriteRequirement::AssignableTo {
                        qualifiers,
                        possibly_missing,
                        ..
                    },
                ),
        } if let Some(ty) = instance_write_type(db, env, file, object_ty, attribute) => {
            AttributeWriteRequirement::Instance {
                object_ty,
                receiver,
                member: InstanceAttributeWriteMember::Instance(
                    FallbackAttributeWriteRequirement::AssignableTo {
                        ty,
                        origin: TypeOrigin::Declared,
                        qualifiers,
                        possibly_missing,
                    },
                ),
            }
        }
        AttributeWriteRequirement::Class {
            object_ty,
            member: ClassAttributeWriteMember::Unresolved { .. },
        } if class_receiver(db, object_ty)
            .is_some_and(|class| is_registered_on_class(db, file, class, attribute)) =>
        {
            AttributeWriteRequirement::Unconstrained
        }
        // The stubs, generated from a running Blender, declare the properties its startup scripts
        // register (`WindowManager.preset_name: str`): the registration itself is the write.
        AttributeWriteRequirement::Class {
            object_ty,
            member:
                ClassAttributeWriteMember::ClassAttribute(
                    FallbackAttributeWriteRequirement::AssignableTo { ty, .. },
                ),
        } if class_receiver(db, object_ty)
            .and_then(|class| registration_on_class(db, file, class, attribute))
            .is_some_and(|property| {
                property
                    .value
                    .value_type(db, env)
                    .is_assignable_to(db, env, ty)
            }) =>
        {
            AttributeWriteRequirement::Unconstrained
        }
        requirement => requirement,
    }
}

/// Check a write `target = ...` to the attribute `attribute` of `object_ty`, which ty's own checks
/// have accepted, against a read-only property of either origin. Reports an `invalid-assignment`
/// and returns `false` when the property is read-only.
///
/// Blender's read-only properties behave like a property with a getter and no setter: writing
/// `group.items = []` or `scene.my_group = other` raises `AttributeError`.
///
/// With the type of the written value, a value written to a property on the class object is
/// reported too ([`check_class_value_write`]), without changing the result.
pub(crate) fn check_property_write<'db>(
    context: &InferContext<'db, '_>,
    env: &ProgramEnvironment<'db>,
    target: &ast::ExprAttribute,
    object_ty: Type<'db>,
    attribute: &str,
    value_ty: Option<Type<'db>>,
    emit_diagnostics: bool,
) -> bool {
    let db = context.db();
    if emit_diagnostics && let Some(value_ty) = value_ty {
        check_class_value_write(context, target, object_ty, attribute, value_ty);
    }
    if !is_read_only(db, env, context.program_file(), object_ty, attribute) {
        return true;
    }
    if emit_diagnostics && let Some(builder) = context.report_lint(&INVALID_ASSIGNMENT, target) {
        builder.into_diagnostic(format_args!(
            "Property `{attribute}` defined in `{}` is read-only",
            object_ty.display(db, env)
        ));
    }
    false
}

/// The Registered properties and the properties added by a decorator that complete `receiver.` in
/// `file`, with their value types.
pub(crate) fn completions<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    file: ProgramFile<'db>,
    receiver: Type<'db>,
) -> Vec<Member<'db>> {
    let mut members: Vec<Member<'db>> = operators::completions(db, env, file, receiver);
    members.extend(operator_properties::completions(db, env, file, receiver));
    let axes = ORIENTATION_AXES.map(Name::new_static);
    let names = registered_properties(db, file)
        .iter()
        .chain(
            external_addons(db, file)
                .iter()
                .flat_map(|addon| addon_index(db, addon.key).registered_properties.iter()),
        )
        .map(|property| &property.name)
        .chain(&axes);
    for name in names {
        if members.iter().any(|member| &member.name == name)
            || receiver.member(db, env, name).place.is_definitely_bound()
        {
            continue;
        }
        if let Some(ty) = instance_value_type(db, env, file, receiver, name) {
            members.push(Member {
                name: name.clone(),
                ty,
                is_type_check_only: false,
            });
        }
    }
    members
}
