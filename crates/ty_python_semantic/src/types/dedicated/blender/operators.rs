//! Operator calls: `bpy.ops.<category>.<name>(...)` for an add-on's own operators and Blender's.
//!
//! Blender adds `bpy.ops.my_addon.run` when `register()` registers an operator with the idname
//! `my_addon.run`. No stub can say so, so the attribute is synthesised where ty misses it, from the
//! operators of the add-on of the file that asks ([`addon_operators`]): another add-on's operators
//! stay missing.
//!
//! - A new category (`bpy.ops.my_addon`) is a protocol with one read-only member per operator.
//! - An operator is a protocol whose `__call__` takes the execution context and the undo flag
//!   positionally (or the undo flag alone), then one optional keyword per property, in Blender's
//!   order ([`operator_properties`]), typed as Blender converts it. It also has `poll()`,
//!   `idname()`, `idname_py()` and `get_rna_type()`.
//! - An add-on operator in one of Blender's categories (`bpy.ops.object.my_op`) sits next to the
//!   built-in ones, and replaces a built-in operator with the same idname, as it does at runtime.
//! - A macro takes one dict per step, named by the step's `CATEGORY_OT_name` idname.
//! - A built-in operator, in any file (also outside an add-on), gets the same protocol, with the
//!   keywords of its stub ([`builtin_operator`]): the stubs make it keyword-only (Blender's own) or
//!   type the positional arguments loosely (fake-bpy-module's `__new__`).

use std::fmt::Write as _;

use ruff_db::parsed::{ParsedModuleRef, parsed_module};
use ruff_python_ast::name::Name;
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, walk_expr};
use ruff_python_ast::{self as ast, Expr};
use ruff_text_size::{Ranged, TextRange, TextSize};
use ty_blender::{EXECUTION_CONTEXTS, OPERATOR_RESULTS, OperatorIdname};
use ty_module_resolver::Module;
use ty_python_core::{ProgramFile, place_table, semantic_index};

use crate::types::callable::CallableTypeKind;
use crate::types::infer::infer_complete_scope_types;
use crate::types::list_members::Member;
use crate::types::signatures::CallableSignature;
use crate::types::typed_dict::{TypedDictFieldBuilder, TypedDictSchema};
use crate::types::{
    CallableType, ClassBase, KnownClass, Parameter, Parameters, Signature, StaticClassLiteral,
    Type, TypedDictType, UnionType, binding_type,
};
use crate::{Db, ProgramEnvironment};

use super::addon::is_first_party;
use super::assumptions::is_conditional_class;
use super::classes::{derives_from, maybe_registered_classes, operator_idname};
use super::evaluate::PropertyValue;
use super::external::{ExternalSource, external_addons, undeclared_addons};
use super::follow::module_by_name;
use super::index::{AddonInProgram, addon_in_program, addon_index};
use super::member::{annotated_property, decorator_properties};
use super::operator_properties::builtin_operator;
use super::properties::{PointerTarget, PropertyDeclaration, PropertyKind};
use super::symbols::{blender_module_name, bpy_types_bases};
use super::vector::module_class;
use super::walk::{Event, register_walk};

/// The operators an add-on registers, by idname.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, get_size2::GetSize, salsa::SalsaValue)]
pub(super) struct AddonOperators<'db> {
    pub(super) operators: Box<[AddonOperator<'db>]>,
    /// Whether `register()` was followed to its end. When it was not, every operator class of the
    /// add-on counts, and a macro's steps are unknown.
    pub(super) complete: bool,
}

impl<'db> AddonOperators<'db> {
    fn in_category<'a>(
        &'a self,
        category: &'a str,
    ) -> impl Iterator<Item = &'a AddonOperator<'db>> {
        self.operators
            .iter()
            .filter(move |operator| operator.category == category)
    }

    pub(super) fn get(&self, category: &str, name: &str) -> Option<&AddonOperator<'db>> {
        self.operators
            .iter()
            .find(|operator| operator.category == category && operator.name == name)
    }

    fn categories(&self) -> impl Iterator<Item = &Name> {
        let mut seen: Vec<&Name> = Vec::new();
        self.operators.iter().filter_map(move |operator| {
            (!seen.contains(&&operator.category)).then(|| {
                seen.push(&operator.category);
                &operator.category
            })
        })
    }
}

/// One operator of an add-on.
#[derive(Clone, Debug, PartialEq, Eq, Hash, get_size2::GetSize, salsa::SalsaValue)]
pub(super) struct AddonOperator<'db> {
    pub(super) category: Name,
    pub(super) name: Name,
    pub(super) class: StaticClassLiteral<'db>,
    /// A macro's steps in the order `define()` added them, each in its `CATEGORY_OT_name` form.
    pub(super) steps: Box<[Name]>,
}

impl AddonOperator<'_> {
    pub(super) fn idname(&self) -> OperatorIdname {
        OperatorIdname::new(self.category.as_str(), self.name.as_str())
    }
}

/// Whether `class` is an operator or a macro of an add-on.
pub(super) fn is_operator_class<'db>(db: &'db dyn Db, class: StaticClassLiteral<'db>) -> bool {
    derives_from(db, class, &["Operator", "Macro"])
}

pub(super) fn is_macro_class<'db>(db: &'db dyn Db, class: StaticClassLiteral<'db>) -> bool {
    bpy_types_bases(db, class).any(|base| base == "Macro")
}

/// The operators of an add-on: the operator classes `register()` registers, or every operator
/// class of the add-on's files when the walk gave up, each under its idname when Blender accepts
/// it. A class registered later with the same idname replaces the earlier one, as at runtime.
#[salsa::tracked(
    returns(ref),
    cycle_initial=|_, _, _, _| AddonOperators::default(),
    heap_size=ruff_memory_usage::heap_size
)]
pub(super) fn addon_operators<'db>(
    db: &'db dyn Db,
    key: AddonInProgram<'db>,
) -> AddonOperators<'db> {
    let classes = maybe_registered_classes(db, key);
    let walk = register_walk(db, key);
    let mut operators: Vec<AddonOperator<'db>> = Vec::new();
    for class in classes {
        if !is_operator_class(db, class) {
            continue;
        }
        let Some(idname) = operator_idname(db, class) else {
            continue;
        };
        let mut steps: Vec<Name> = Vec::new();
        if is_macro_class(db, class) {
            for event in &walk.events {
                if let Event::DefineMacroStep {
                    macro_class,
                    idname: step,
                } = event
                    && *macro_class == class
                    && let Some(step) = OperatorIdname::from_either(step)
                {
                    let step = Name::new(step.bl_form());
                    if !steps.contains(&step) {
                        steps.push(step);
                    }
                }
            }
        }
        let category = Name::new(&idname.category);
        let name = Name::new(&idname.name);
        operators.retain(|operator| operator.category != category || operator.name != name);
        operators.push(AddonOperator {
            category,
            name,
            class,
            steps: steps.into_boxed_slice(),
        });
    }
    AddonOperators {
        operators: operators.into_boxed_slice(),
        complete: addon_index(db, key).complete,
    }
}

/// The operators `file` knows: those of the add-on it belongs to or, for a first-party file in no
/// add-on (a doc example, a template, a test), its own ([`script_operators`]), then those of the
/// add-ons it declares or, under `[blender] addon-visibility = "workspace"`, of every workspace
/// add-on ([`visible_operators`]).
pub(super) fn operators_of<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
) -> Option<&'db AddonOperators<'db>> {
    (addon_in_program(db, file).is_some() || is_first_party(db, file))
        .then(|| visible_operators(db, file))
}

/// The add-ons besides `file`'s own whose operators it knows: those it declares and, under
/// `"workspace"`, the workspace add-ons. The startup packages' and default add-ons' operators are
/// Blender's own, which the stubs give.
pub(super) fn operator_addons<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
) -> impl Iterator<Item = AddonInProgram<'db>> {
    external_addons(db, file)
        .iter()
        .filter(|addon| {
            matches!(
                addon.source,
                ExternalSource::Declared | ExternalSource::Workspace
            )
        })
        .map(|addon| addon.key)
}

/// The operators of `file`'s own add-on (or the file's own, outside an add-on) followed by those of
/// the [`operator_addons`] that no earlier one has under the same idname: Blender keeps one operator
/// per idname, and the file's own add-on registers after the add-ons it relies on. A macro's steps
/// are known only when every walk was followed to its end.
#[salsa::tracked(
    returns(ref),
    cycle_initial=|_, _, _, _| AddonOperators::default(),
    heap_size=ruff_memory_usage::heap_size
)]
fn visible_operators<'db>(db: &'db dyn Db, file: ProgramFile<'db>) -> AddonOperators<'db> {
    let own = match addon_in_program(db, file) {
        Some(key) => addon_operators(db, key),
        None => script_operators(db, file),
    };
    let mut merged = own.clone();
    let mut operators = merged.operators.into_vec();
    for key in operator_addons(db, file) {
        let external = addon_operators(db, key);
        merged.complete &= external.complete;
        for operator in &external.operators {
            if operators
                .iter()
                .all(|known| known.category != operator.category || known.name != operator.name)
            {
                operators.push(operator.clone());
            }
        }
    }
    merged.operators = operators.into_boxed_slice();
    merged
}

/// The add-on among `file`'s own and its [`operator_addons`] that registers the operator
/// `category.name`, with that operator.
pub(super) fn operator_owner<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    category: &str,
    name: &str,
) -> Option<(AddonInProgram<'db>, &'db AddonOperator<'db>)> {
    addon_in_program(db, file)
        .into_iter()
        .chain(operator_addons(db, file))
        .find_map(|key| Some((key, addon_operators(db, key).get(category, name)?)))
}

/// The workspace add-on that `file` does not see (`[blender] addon-visibility = "declared"`) whose
/// operators have the category `category` and, when given, the name `name`.
pub(super) fn undeclared_operator_addon<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    category: &str,
    name: Option<&str>,
) -> Option<&'db Name> {
    undeclared_addons(db, file)
        .find(|addon| {
            addon_operators(db, addon.key)
                .operators
                .iter()
                .any(|operator| {
                    operator.category == category && name.is_none_or(|name| operator.name == name)
                })
        })
        .map(|addon| &addon.name)
}

/// The operators of `file`, a first-party file in no add-on: every operator class it defines with
/// an idname, at any scope (a test defines its operators in its test methods), since such a file
/// registers its own operators and calls them (`bpy.ops.<category>.<name>()`,
/// `layout.operator("<category>.<name>")`), as an add-on does. A macro's steps are not followed,
/// and another such file's operators stay unknown to it.
#[salsa::tracked(
    returns(ref),
    cycle_initial=|_, _, _, _| AddonOperators::default(),
    heap_size=ruff_memory_usage::heap_size
)]
fn script_operators<'db>(db: &'db dyn Db, file: ProgramFile<'db>) -> AddonOperators<'db> {
    #[derive(Default)]
    struct ClassFinder<'m> {
        classes: Vec<&'m ast::StmtClassDef>,
    }
    impl<'m> SourceOrderVisitor<'m> for ClassFinder<'m> {
        fn visit_stmt(&mut self, statement: &'m ast::Stmt) {
            if let ast::Stmt::ClassDef(class) = statement {
                self.classes.push(class);
            }
            ruff_python_ast::visitor::source_order::walk_stmt(self, statement);
        }
    }
    // Without `bpy.types` no class is an operator; the check keeps every other project from
    // inferring the classes of its scripts.
    if module_by_name(db, file, "bpy.types").is_none() {
        return AddonOperators::default();
    }
    let module = parsed_module(db, file.python_file(db)).load(db);
    let mut finder = ClassFinder::default();
    finder.visit_body(module.suite());
    let index = semantic_index(db, file);
    let mut operators: Vec<AddonOperator<'db>> = Vec::new();
    for statement in finder.classes {
        let Some(definition) = index.try_definition(statement) else {
            continue;
        };
        let Type::ClassLiteral(class) = binding_type(db, definition) else {
            continue;
        };
        let Some(class) = class
            .as_static()
            .filter(|class| is_operator_class(db, *class))
        else {
            continue;
        };
        let Some(idname) = operator_idname(db, class) else {
            continue;
        };
        let category = Name::new(&idname.category);
        let name = Name::new(&idname.name);
        operators.retain(|operator| operator.category != category || operator.name != name);
        operators.push(AddonOperator {
            category,
            name,
            class,
            steps: Box::default(),
        });
    }
    AddonOperators {
        operators: operators.into_boxed_slice(),
        complete: false,
    }
}

/// The operator class of the add-on of `file` that `attribute`, `bpy.ops.<category>.<name>` (or
/// `ops.<category>.<name>`), names, when `register()` registers it only on a branch
/// ([`super::assumptions`]). Read from the syntax: the category is a protocol, not a module.
pub(super) fn conditional_operator<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    attribute: &ast::ExprAttribute,
) -> Option<StaticClassLiteral<'db>> {
    let ast::Expr::Attribute(category) = &*attribute.value else {
        return None;
    };
    let is_ops = match &*category.value {
        ast::Expr::Name(name) => name.id == "ops",
        ast::Expr::Attribute(ops) => {
            ops.attr.id == "ops" && matches!(&*ops.value, ast::Expr::Name(bpy) if bpy.id == "bpy")
        }
        _ => false,
    };
    if !is_ops {
        return None;
    }
    let (key, operator) =
        operator_owner(db, file, category.attr.as_str(), attribute.attr.as_str())?;
    is_conditional_class(db, key, operator.class).then_some(operator.class)
}

/// The attribute `name` of the module `module`, read in `file`, when it is an operator category or
/// an operator of `file`'s add-on that the stubs do not have, or a built-in operator of the stubs.
/// `bound` says whether ty found the attribute: a category the stubs have stays their module, while
/// an add-on operator replaces a built-in one with the same idname.
pub(super) fn module_attribute<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    file: ProgramFile<'db>,
    module: Module<'db>,
    name: &str,
    bound: bool,
) -> Option<Type<'db>> {
    let module_name = bpy_ops_module(db, env, module)?;
    let operators = operators_of(db, file);
    match module_name.strip_prefix("bpy.ops") {
        Some("") if !bound => {
            let operators = operators?;
            operators
                .in_category(name)
                .next()
                .map(|_| category_type(db, env, operators, name))
        }
        Some(category) => {
            let category = category.strip_prefix('.')?;
            if let Some(operators) = operators
                && let Some(operator) = operators.get(category, name)
            {
                return Some(operator_type(db, env, operators, operator));
            }
            if !bound {
                return None;
            }
            builtin_operator_type(db, env, category, name)
        }
        None => None,
    }
}

/// The type of `bpy.ops.<category>.<name>` for a built-in operator: the protocol of an add-on
/// operator, with one keyword per keyword-only parameter of the stub, typed as a write accepts it.
fn builtin_operator_type<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    category: &str,
    name: &str,
) -> Option<Type<'db>> {
    let idname = OperatorIdname::new(category, name);
    let keywords = builtin_keywords(db, env, &idname)?;
    Some(operator_protocol(db, env, &idname, keywords))
}

/// The keyword-only parameters of a built-in operator's call: one per writable keyword of its stub.
fn builtin_keywords<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    idname: &OperatorIdname,
) -> Option<Vec<Parameter<'db>>> {
    let operator = builtin_operator(db, env, idname)?;
    Some(
        operator
            .properties
            .into_iter()
            .filter_map(|property| Some(keyword(property.name, property.write?)))
            .collect(),
    )
}

/// An optional keyword-only parameter of an operator call.
fn keyword<'db>(name: Name, ty: Type<'db>) -> Parameter<'db> {
    Parameter::keyword_only(name)
        .with_annotated_type(ty)
        .with_default_type(ty)
}

/// The name of `module` when it is Blender's `bpy.ops` or one of its category modules.
pub(super) fn bpy_ops_module<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    module: Module<'db>,
) -> Option<&'db str> {
    let file = ProgramFile::new(db, module.file(db)?, env.program(db));
    let name = blender_module_name(db, file)?;
    let rest = name.strip_prefix("bpy.ops")?;
    (rest.is_empty()
        || rest
            .strip_prefix('.')
            .is_some_and(|rest| !rest.contains('.')))
    .then_some(name)
}

/// A category of the add-on that the stubs don't have: one read-only member per operator.
fn category_type<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    operators: &AddonOperators<'db>,
    category: &str,
) -> Type<'db> {
    let members: Vec<(&str, Type<'db>)> = operators
        .in_category(category)
        .map(|operator| {
            (
                operator.name.as_str(),
                operator_type(db, env, operators, operator),
            )
        })
        .collect();
    Type::protocol_with_readonly_members(db, env, members)
}

/// The type of `bpy.ops.<category>.<name>` for an operator of the add-on.
fn operator_type<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    operators: &AddonOperators<'db>,
    operator: &AddonOperator<'db>,
) -> Type<'db> {
    let keywords = call_keywords(db, env, operators, operator);
    operator_protocol(db, env, &operator.idname(), keywords)
}

/// Whether `ty` is the `__call__` of an operator as `bpy.ops` gives it ([`operator_protocol`]),
/// bound or not: a callable with a positional-only `execution_context` parameter, which only these
/// synthesized signatures have.
pub(super) fn is_operator_call(db: &dyn Db, ty: Type<'_>) -> bool {
    let Type::Callable(callable) = ty else {
        return false;
    };
    callable.signatures(db).iter().any(|signature| {
        signature.parameters().iter().any(|parameter| {
            parameter.is_positional_only()
                && parameter
                    .name()
                    .is_some_and(|name| name == "execution_context")
        })
    })
}

/// An operator as `bpy.ops` gives it: `__call__` takes the execution context and the undo flag
/// positionally (or the undo flag alone, a `bool` or an `int`), then `keywords`; plus `poll()`,
/// `idname()`, `idname_py()` and `get_rna_type()`.
fn operator_protocol<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    idname: &OperatorIdname,
    keywords: Vec<Parameter<'db>>,
) -> Type<'db> {
    let string = |value: &str| Type::string_literal(db, value);
    let literals = |values: &[&str]| {
        UnionType::from_elements(db, env, values.iter().map(|value| string(value)))
    };
    let context = literals(&EXECUTION_CONTEXTS);
    let result = KnownClass::Set.to_specialized_instance(db, env, &[literals(&OPERATOR_RESULTS)]);
    let bool_type = KnownClass::Bool.to_instance(db, env);
    // `bpy_op_parse_args` takes a `bool` or an `int` as the undo flag.
    let undo_type =
        UnionType::from_elements(db, env, [bool_type, KnownClass::Int.to_instance(db, env)]);
    let self_parameter = || Parameter::positional_only(Some(Name::new_static("self")));

    let with_context = [
        self_parameter(),
        Parameter::positional_only(Some(Name::new_static("execution_context")))
            .with_annotated_type(context)
            .with_default_type(context),
        Parameter::positional_only(Some(Name::new_static("undo")))
            .with_annotated_type(undo_type)
            .with_default_type(undo_type),
    ];
    let undo_alone = [
        self_parameter(),
        Parameter::positional_only(Some(Name::new_static("undo"))).with_annotated_type(undo_type),
    ];
    let call = CallableType::new(
        db,
        CallableSignature::from_overloads([
            Signature::new(
                Parameters::standard(with_context.into_iter().chain(keywords.iter().cloned())),
                result,
            ),
            Signature::new(
                Parameters::standard(undo_alone.into_iter().chain(keywords)),
                result,
            ),
        ]),
        CallableTypeKind::FunctionLike,
    );
    let method = |parameters: Vec<Parameter<'db>>, returns: Type<'db>| {
        CallableType::function_like(
            db,
            Signature::new(Parameters::standard(parameters), returns),
        )
    };
    let poll = method(
        vec![
            self_parameter(),
            Parameter::positional_only(Some(Name::new_static("execution_context")))
                .with_annotated_type(context)
                .with_default_type(context),
        ],
        bool_type,
    );
    let idname_method = method(vec![self_parameter()], string(&idname.bl_form()));
    let idname_py = method(vec![self_parameter()], string(&idname.py_form()));
    let struct_type = module_class(db, env, "bpy.types", "Struct")
        .map_or_else(Type::any, |class| {
            Type::instance(db, env, class.default_specialization(db))
        });
    let get_rna_type = method(vec![self_parameter()], struct_type);
    Type::protocol_with_methods(
        db,
        env,
        [
            ("__call__", call),
            ("poll", poll),
            ("idname", idname_method),
            ("idname_py", idname_py),
            ("get_rna_type", get_rna_type),
        ],
    )
}

/// The keyword-only parameters of an operator's call: one per property, or for a macro one dict
/// per step.
fn call_keywords<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    operators: &AddonOperators<'db>,
    operator: &AddonOperator<'db>,
) -> Vec<Parameter<'db>> {
    if !is_macro_class(db, operator.class) {
        return operator_properties(db, operator.class)
            .iter()
            .map(|property| {
                keyword(
                    property.name.clone(),
                    argument_type(db, env, &property.value, 0),
                )
            })
            .collect();
    }
    if !operators.complete {
        // `define()` may have run where the walk could not follow.
        return vec![
            Parameter::keyword_variadic(Name::new_static("kwargs"))
                .with_annotated_type(Type::any()),
        ];
    }
    operator
        .steps
        .iter()
        .map(|step| {
            let ty = OperatorIdname::from_either(step)
                .and_then(|idname| operators.get(&idname.category, &idname.name))
                .map_or_else(
                    // A built-in step takes the arguments of its `bpy.ops` call.
                    || {
                        OperatorIdname::from_either(step)
                            .and_then(|idname| builtin_operator(db, env, &idname))
                            .map_or_else(
                                || {
                                    KnownClass::Dict.to_specialized_instance(
                                        db,
                                        env,
                                        &[KnownClass::Str.to_instance(db, env), Type::any()],
                                    )
                                },
                                |step| {
                                    typed_dict(
                                        db,
                                        step.properties.into_iter().filter_map(|property| {
                                            Some((property.name, property.write?))
                                        }),
                                        false,
                                    )
                                },
                            )
                    },
                    |step| {
                        typed_dict(
                            db,
                            operator_properties(db, step.class).iter().map(|property| {
                                (
                                    property.name.clone(),
                                    argument_type(db, env, &property.value, 0),
                                )
                            }),
                            false,
                        )
                    },
                );
            keyword(step.clone(), ty)
        })
        .collect()
}

/// A property of a class, in Blender's order.
#[derive(Clone, Debug, PartialEq, Eq, Hash, get_size2::GetSize, salsa::SalsaValue)]
pub(super) struct ClassProperty<'db> {
    pub(super) name: Name,
    pub(super) value: PropertyValue<'db>,
    /// The class that declares it.
    pub(super) owner: StaticClassLiteral<'db>,
}

/// The properties Blender gives `class` when it registers it, in its order.
///
/// Blender reads them with `typing.get_type_hints(cls)`, which merges the annotations of the method
/// resolution order from its end: the base-most class first, every class counting (mixins and
/// registered base operators alike). A name declared again keeps its first position and takes the
/// most derived declaration; an annotation that is not a property removes it. The properties that a
/// decorator adds (`@orientation_helper`) follow the body's annotations of the decorated class.
#[salsa::tracked(
    returns(ref),
    cycle_initial=|_, _, _, _| Box::default(),
    heap_size=ruff_memory_usage::heap_size
)]
pub(super) fn class_properties<'db>(
    db: &'db dyn Db,
    class: StaticClassLiteral<'db>,
) -> Box<[ClassProperty<'db>]> {
    let mro: Vec<StaticClassLiteral<'db>> = class
        .iter_mro(db, None)
        .filter_map(|base| match base {
            ClassBase::Class(class_type) => class_type.class_literal(db).as_static(),
            _ => None,
        })
        .collect();
    let mut properties: Vec<ClassProperty<'db>> = Vec::new();
    for base in mro.into_iter().rev() {
        let table = place_table(db, base.body_scope(db));
        let declared = table
            .symbols()
            .filter(|symbol| symbol.is_declared())
            .map(|symbol| symbol.name().clone());
        let decorated = decorator_properties(db, base);
        let names: Vec<(Name, Option<PropertyValue<'db>>)> = declared
            .map(|name| {
                let value = annotated_property(db, base, &name).cloned();
                (name, value)
            })
            .chain(decorated)
            .collect();
        for (name, value) in names {
            let position = properties.iter().position(|property| property.name == name);
            match (value, position) {
                (Some(value), Some(position)) => {
                    properties[position].value = value;
                    properties[position].owner = base;
                }
                (Some(value), None) => properties.push(ClassProperty {
                    name,
                    value,
                    owner: base,
                }),
                (None, Some(position)) => {
                    properties.remove(position);
                }
                (None, None) => {}
            }
        }
    }
    properties.into_boxed_slice()
}

/// The properties an operator's call takes: [`class_properties`] up to the first that Blender
/// refuses on an operator ([`refused_property`]), which it drops with every property after it.
pub(super) fn operator_properties<'db>(
    db: &'db dyn Db,
    class: StaticClassLiteral<'db>,
) -> &'db [ClassProperty<'db>] {
    let properties = class_properties(db, class);
    let end = refused_property(db, class).unwrap_or(properties.len());
    &properties[..end]
}

/// The position in [`class_properties`] of the first property Blender refuses on the operator
/// `class`: a pointer to a data-block (an ID), or a pointer or collection to a group that contains
/// one at any depth (`STRUCT_CONTAINS_DATABLOCK_IDPROPERTIES`, `bpy_props.cc`).
pub(super) fn refused_property<'db>(
    db: &'db dyn Db,
    class: StaticClassLiteral<'db>,
) -> Option<usize> {
    class_properties(db, class)
        .iter()
        .position(|property| contains_data_blocks(db, &property.value, 0))
}

/// How deep groups in groups are followed.
const MAX_GROUP_DEPTH: u32 = 8;

/// Whether a property is, or holds, a pointer to a data-block.
pub(super) fn contains_data_blocks<'db>(
    db: &'db dyn Db,
    value: &PropertyValue<'db>,
    depth: u32,
) -> bool {
    let PropertyValue::Declarations(declarations) = value else {
        return false;
    };
    declarations
        .iter()
        .any(|declaration| declaration_contains_data_blocks(db, declaration, depth).is_some())
}

/// The class that makes a declaration hold data-blocks: the ID class it points to, or the group it
/// points to when that group holds one at any depth. `None` when it holds none.
pub(super) fn declaration_contains_data_blocks<'db>(
    db: &'db dyn Db,
    declaration: &PropertyDeclaration<'db>,
    depth: u32,
) -> Option<StaticClassLiteral<'db>> {
    if !matches!(
        declaration.kind,
        PropertyKind::Pointer | PropertyKind::Collection
    ) {
        return None;
    }
    match declaration.target_class(db)? {
        (id, PointerTarget::Id) => Some(id),
        (group, PointerTarget::PropertyGroup) => (depth < MAX_GROUP_DEPTH
            && class_properties(db, group)
                .iter()
                .any(|property| contains_data_blocks(db, &property.value, depth + 1)))
        .then_some(group),
    }
}

/// The type an operator call takes for a property, as Blender converts it.
fn argument_type<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    value: &PropertyValue<'db>,
    depth: u32,
) -> Type<'db> {
    match value {
        PropertyValue::Declarations(declarations) => UnionType::from_elements(
            db,
            env,
            declarations
                .iter()
                .map(|declaration| declaration_argument_type(db, env, declaration, depth)),
        ),
        PropertyValue::Opaque => Type::any(),
    }
}

/// The argument type of one declaration: the write type, except that a pointer to a group takes a
/// dict of the group's properties, all optional, and a collection a sequence of dicts with every
/// property of the item (Blender raises `TypeError` for a missing one).
fn declaration_argument_type<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    declaration: &PropertyDeclaration<'db>,
    depth: u32,
) -> Type<'db> {
    let group = || match declaration.target_class(db) {
        Some((group, PointerTarget::PropertyGroup)) if depth < MAX_GROUP_DEPTH => Some(group),
        _ => None,
    };
    let group_dict = |group: StaticClassLiteral<'db>, required: bool| {
        let properties = class_properties(db, group);
        // Every group has `name`, an RNA property of `PropertyGroup` rather than an annotation.
        let named = (!properties.iter().any(|property| property.name == "name")).then(|| {
            (
                Name::new_static("name"),
                KnownClass::Str.to_instance(db, env),
            )
        });
        typed_dict(
            db,
            named.into_iter().chain(properties.iter().map(|property| {
                (
                    property.name.clone(),
                    argument_type(db, env, &property.value, depth + 1),
                )
            })),
            required,
        )
    };
    match declaration.kind {
        PropertyKind::Pointer => group().map_or_else(Type::any, |group| group_dict(group, false)),
        PropertyKind::Collection => group().map_or_else(Type::any, |group| {
            KnownClass::Sequence.to_specialized_instance(db, env, &[group_dict(group, true)])
        }),
        _ => declaration.write_type(db, env),
    }
}

/// A `TypedDict` with one key per `(name, type)` of `fields`, all required or all optional.
fn typed_dict<'db>(
    db: &'db dyn Db,
    fields: impl Iterator<Item = (Name, Type<'db>)>,
    required: bool,
) -> Type<'db> {
    let schema: TypedDictSchema<'db> = fields
        .map(|(name, ty)| {
            (
                name,
                TypedDictFieldBuilder::new(ty).required(required).build(),
            )
        })
        .collect();
    Type::TypedDict(TypedDictType::from_schema_items(db, schema))
}

/// The idname of the operator whose name the cursor is on in `bpy.ops.<category>.<name>`, with
/// the range of the name. The operator itself may not exist.
pub(super) fn operator_call_at<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    module: &ParsedModuleRef,
    offset: TextSize,
) -> Option<(TextRange, OperatorIdname)> {
    struct Finder<'m> {
        offset: TextSize,
        found: Option<&'m ast::ExprAttribute>,
    }
    impl<'m> SourceOrderVisitor<'m> for Finder<'m> {
        fn visit_expr(&mut self, expr: &'m Expr) {
            if self.found.is_some() || !expr.range().contains_inclusive(self.offset) {
                return;
            }
            if let Expr::Attribute(attribute) = expr
                && attribute.attr.range.contains_inclusive(self.offset)
            {
                self.found = Some(attribute);
                return;
            }
            walk_expr(self, expr);
        }
    }
    let mut finder = Finder {
        offset,
        found: None,
    };
    finder.visit_body(module.suite());
    let attribute = finder.found?;
    let env = ProgramEnvironment::from_file(file);
    let operators = operators_of(db, file);
    let scope = semantic_index(db, file)
        .try_expression_scope_id(&*attribute.value)?
        .to_scope_id(db, file);
    let receiver = infer_complete_scope_types(db, scope).try_expression_type(&*attribute.value)?;
    let category = match receiver {
        Type::ModuleLiteral(module) => bpy_ops_module(db, &env, module.module(db))?
            .strip_prefix("bpy.ops.")?
            .to_string(),
        Type::ProtocolInstance(_) => {
            let operators = operators?;
            operators
                .categories()
                .find(|category| category_type(db, &env, operators, category) == receiver)?
                .to_string()
        }
        _ => return None,
    };
    Some((
        attribute.attr.range,
        OperatorIdname::new(category, attribute.attr.as_str()),
    ))
}

/// The operator whose name the cursor is on in `bpy.ops.<category>.<name>`, an add-on's or a
/// built-in one, with the range of the name and how the call is spelled with its keywords, for
/// hover. The synthesised operator type itself only shows its member names.
pub(super) fn operator_call_hover<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    module: &ParsedModuleRef,
    offset: TextSize,
) -> Option<(TextRange, OperatorIdname, String)> {
    let (range, idname) = operator_call_at(db, file, module, offset)?;
    let env = ProgramEnvironment::from_file(file);
    let keywords = match operators_of(db, file).and_then(|operators| {
        operators
            .get(&idname.category, &idname.name)
            .map(|operator| (operators, operator))
    }) {
        Some((operators, operator)) => call_keywords(db, &env, operators, operator),
        None => builtin_keywords(db, &env, &idname)?,
    };
    let (category, name) = (&idname.category, &idname.name);
    let mut call = format!("bpy.ops.{category}.{name}(execution_context, undo, *");
    for keyword in keywords {
        let name = keyword.name().map(Name::as_str).unwrap_or_default();
        let ty = keyword.annotated_type().display(db, &env);
        let _ = write!(call, ", {name}: {ty}");
    }
    call.push(')');
    Some((range, idname, call))
}

/// The categories and operators of `file`'s add-on that complete `receiver.`: the new categories
/// under `bpy.ops`, the add-on's operators under a category module or a new category.
pub(super) fn completions<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    file: ProgramFile<'db>,
    receiver: Type<'db>,
) -> Vec<Member<'db>> {
    let Some(operators) = operators_of(db, file) else {
        return Vec::new();
    };
    let member = |name: &Name, ty: Type<'db>| Member {
        name: name.clone(),
        ty,
        is_type_check_only: false,
    };
    let operator_members = |category: &str| {
        operators
            .in_category(category)
            .map(|operator| member(&operator.name, operator_type(db, env, operators, operator)))
            .collect::<Vec<_>>()
    };
    if let Type::ModuleLiteral(module) = receiver
        && let Some(name) = bpy_ops_module(db, env, module.module(db))
    {
        return match name.strip_prefix("bpy.ops.") {
            Some(category) => operator_members(category),
            None => operators
                .categories()
                .filter(|category| {
                    !receiver
                        .member(db, env, category)
                        .place
                        .is_definitely_bound()
                })
                .map(|category| member(category, category_type(db, env, operators, category)))
                .collect(),
        };
    }
    if let Type::ProtocolInstance(_) = receiver {
        for category in operators.categories() {
            if category_type(db, env, operators, category) == receiver {
                return operator_members(category);
            }
        }
    }
    Vec::new()
}
