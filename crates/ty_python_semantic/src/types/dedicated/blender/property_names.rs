//! Editor navigation for property names: the strings Blender reads as the name of a property of
//! some data (`layout.prop(settings, "count")`, `ob.keyframe_insert("location")`, an operator's
//! `bl_property`, the [`PROPERTY_SINKS`]).
//!
//! The property is the one the paired data gives the name, decided as attribute reads decide it
//! ([`property_origin`]): an Annotated property, a Registered property, one a class decorator adds,
//! or one of Blender's own. Its references are its Name sites, the attribute accesses that reach it
//! (`settings.count`, `self.factor`, a write on a sink result, `del bpy.types.Object.my_prop`) and
//! the keywords of `bpy.ops` calls of an operator that has it.

use ruff_db::parsed::{ParsedModuleRef, parsed_module};
use ruff_db::source::source_text;
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, walk_expr, walk_stmt};
use ruff_python_ast::{self as ast, Expr, Stmt};
use ruff_text_size::{Ranged, TextRange, TextSize};
use ty_blender::{
    OWN_PROPERTY_ATTRIBUTE, PROPERTY_SINKS, PropertyData, PropertySink, property_name_problem,
};
use ty_python_core::definition::DefinitionState;
use ty_python_core::scope::ScopeId;
use ty_python_core::{ProgramFile, place_table, semantic_index, use_def_map};

use crate::types::infer::infer_complete_scope_types;
use crate::types::{SubclassOfInner, Type, TypeVarBoundOrConstraints};
use crate::{Db, ProgramEnvironment};

use super::external::{is_renamable_addon, reference_files};
use super::index::{AddonInProgram, addon_in_program, file_facts};
use super::member::{PropertyOrigin, property_origin};
use super::navigation::{
    BlenderNameSite, BlenderNameSpelling, BlenderNavigationTarget, BlenderReferences,
    BlenderRename, class_string_at, definition_target, string_site,
};
use super::operator_properties::{
    OperatorOrigin, branch_strings, find_operator, receiver_class, refined_operator,
};
use super::operators::operator_call_at;
use super::symbols::{blender_module_name, bpy_types_bases};

/// A property: where it is declared and its name.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Property<'db> {
    origin: PropertyOrigin<'db>,
    name: String,
}

/// See [`super::navigation::blender_definition`].
pub(super) fn definition(
    db: &dyn Db,
    file: ProgramFile<'_>,
    offset: TextSize,
) -> Option<(TextRange, Vec<BlenderNavigationTarget>)> {
    let module = parsed_module(db, file.python_file(db)).load(db);
    let (range, _, property) = name_at(db, file, &module, offset)?;
    let target = property.and_then(|property| property_definition(db, file, &property));
    Some((range, target.into_iter().collect()))
}

/// The attribute name at `offset` (`scene.my_settings`, `layout.operator("my.op").count`) with the
/// property it reaches, when that is one ty's own navigation cannot follow: a Registered property,
/// or a property of an operator that a sink result holds.
fn attribute_at<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    module: &ParsedModuleRef,
    offset: TextSize,
) -> Option<(TextRange, BlenderNameSite, Option<Property<'db>>)> {
    struct Finder<'m> {
        offset: TextSize,
        found: Option<&'m ast::ExprAttribute>,
    }
    impl<'m> SourceOrderVisitor<'m> for Finder<'m> {
        fn visit_expr(&mut self, expr: &'m Expr) {
            if let Expr::Attribute(attribute) = expr
                && attribute.attr.range.contains_inclusive(self.offset)
            {
                self.found = Some(attribute);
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
    let receiver = expression_type(db, file, &attribute.value)?;
    let property = type_property(db, &env, file, receiver, attribute.attr.as_str())?;
    let followed = matches!(
        property.origin,
        PropertyOrigin::Registered(_) | PropertyOrigin::Visible(..)
    ) || refined_operator(db, &env, receiver).is_some();
    if !followed {
        return None;
    }
    let site = BlenderNameSite {
        file: file.file(db),
        range: attribute.attr.range,
        spelling: BlenderNameSpelling::Property,
        declaration: false,
        chain: None,
    };
    Some((attribute.attr.range, site, Some(property)))
}

/// See [`super::navigation::blender_references`].
pub(super) fn references(
    db: &dyn Db,
    file: ProgramFile<'_>,
    offset: TextSize,
) -> Option<BlenderReferences> {
    let module = parsed_module(db, file.python_file(db)).load(db);
    let (_, _, property) = name_at(db, file, &module, offset)?;
    let Some(property) = property else {
        return Some(BlenderReferences::default());
    };
    let mut references = BlenderReferences::default();
    let files = match defining_addon(db, file, &property) {
        Some(defining) => reference_files(db, file, defining),
        None => match addon_in_program(db, file) {
            Some(addon) => addon.all_files(db).collect(),
            None => vec![file],
        },
    };
    for candidate in files {
        if !source_text(db, candidate.file(db)).contains(property.name.as_str()) {
            continue;
        }
        let module = parsed_module(db, candidate.python_file(db)).load(db);
        property_sites(db, candidate, &module, &property, &mut references.sites);
    }
    let definition = property_definition(db, file, &property);
    match property.origin {
        // The declaration `name: SomeProperty()` is a site of its own; a Registered property's
        // assignment is an attribute access the search above finds.
        PropertyOrigin::Annotated(_) => {
            references
                .sites
                .extend(definition.map(|target| BlenderNameSite {
                    file: target.file,
                    range: target.focus_range,
                    spelling: BlenderNameSpelling::Property,
                    declaration: true,
                    chain: None,
                }));
        }
        PropertyOrigin::Registered(_) | PropertyOrigin::Visible(..) => {}
        PropertyOrigin::Decorator(_) | PropertyOrigin::Builtin(_) => {
            references.definition = definition;
        }
    }
    references
        .sites
        .sort_by_key(|site| (site.file, site.range.start()));
    references.sites.dedup();
    Some(references)
}

/// See [`super::navigation::blender_can_rename`]. An Annotated or Registered property of the
/// add-on can be renamed; one a decorator adds or one of Blender's own cannot.
pub(super) fn can_rename(
    db: &dyn Db,
    file: ProgramFile<'_>,
    offset: TextSize,
) -> Option<Option<TextRange>> {
    let module = parsed_module(db, file.python_file(db)).load(db);
    let (_, site, property) = name_at(db, file, &module, offset)?;
    Some(
        property
            .filter(|property| is_renamable(db, file, property))
            .map(|_| site.range),
    )
}

/// See [`super::navigation::blender_rename`]: every site of the property, its declaration, its
/// attribute accesses, its Name sites and the `bpy.ops` keywords, gets `new_name`.
pub(super) fn rename(
    db: &dyn Db,
    file: ProgramFile<'_>,
    offset: TextSize,
    new_name: &str,
) -> Option<Result<BlenderRename, String>> {
    let module = parsed_module(db, file.python_file(db)).load(db);
    let (_, _, property) = name_at(db, file, &module, offset)?;
    if !property
        .as_ref()
        .is_some_and(|property| is_renamable(db, file, property))
    {
        return Some(Err(
            "only a property defined in the workspace can be renamed".to_string(),
        ));
    }
    if let Some(problem) = property_name_problem(new_name) {
        return Some(Err(format!(
            "`{new_name}` cannot name a property: {problem}"
        )));
    }
    let references = references(db, file, offset)?;
    Some(Ok(BlenderRename {
        edits: references
            .sites
            .iter()
            .map(|site| (site.file, site.range, new_name.to_string()))
            .collect(),
        class: None,
    }))
}

/// Whether `property` is declared by code a rename from `file` may edit, as an Annotated or a
/// Registered property of the add-on's own or of a workspace add-on ([`is_renamable_addon`]).
fn is_renamable<'db>(db: &'db dyn Db, file: ProgramFile<'db>, property: &Property<'db>) -> bool {
    match property.origin {
        PropertyOrigin::Annotated(_)
        | PropertyOrigin::Registered(_)
        | PropertyOrigin::Visible(..) => defining_addon(db, file, property)
            .is_none_or(|defining| is_renamable_addon(db, file, defining)),
        PropertyOrigin::Decorator(_) | PropertyOrigin::Builtin(_) => false,
    }
}

/// The add-on that declares `property`, for an Annotated or Registered property: the add-on of
/// its class's file, or the one that registers it.
fn defining_addon<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    property: &Property<'db>,
) -> Option<AddonInProgram<'db>> {
    match property.origin {
        PropertyOrigin::Annotated(class) => addon_in_program(db, class.program_file(db)),
        PropertyOrigin::Registered(_) => addon_in_program(db, file),
        PropertyOrigin::Visible(_, addon) => Some(addon),
        PropertyOrigin::Decorator(_) | PropertyOrigin::Builtin(_) => None,
    }
}

/// [`property_origin`] as one name for every file: a Registered property of an add-on is
/// [`PropertyOrigin::Visible`] with that add-on, so its registering add-on and the add-ons that
/// see it agree on it.
fn origin_in<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    class: crate::types::StaticClassLiteral<'db>,
    name: &str,
) -> Option<PropertyOrigin<'db>> {
    let origin = property_origin(db, file, class, name)?;
    Some(match (origin, addon_in_program(db, file)) {
        (PropertyOrigin::Registered(owner), Some(addon)) => PropertyOrigin::Visible(owner, addon),
        (origin, _) => origin,
    })
}

/// The property name at `offset`: the range of its string (or attribute name, [`attribute_at`]),
/// the site and the property, `None` when the data has no such property.
fn name_at<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    module: &ParsedModuleRef,
    offset: TextSize,
) -> Option<(TextRange, BlenderNameSite, Option<Property<'db>>)> {
    if let Some((string, property)) = property_strings(db, file, module, |string| {
        string.range().contains_inclusive(offset)
    })
    .into_iter()
    .next()
    {
        return Some((
            string.range(),
            property_site(db, file, string, false),
            property,
        ));
    }
    let Some((class, attribute, string)) = class_string_at(module, offset) else {
        return attribute_at(db, file, module, offset);
    };
    if attribute != OWN_PROPERTY_ATTRIBUTE {
        return None;
    }
    let property = own_property(db, file, class, string);
    Some((
        string.range(),
        property_site(db, file, string, false),
        property,
    ))
}

/// The property that a class's `bl_property = "name"` names.
fn own_property<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    class: &ast::StmtClassDef,
    string: &ast::ExprStringLiteral,
) -> Option<Property<'db>> {
    let class = file_facts(db, file)
        .classes
        .iter()
        .find(|candidate| candidate.name_range == class.name.range)?
        .class;
    let name = string.value.to_str();
    Some(Property {
        origin: origin_in(db, file, class, name)?,
        name: name.to_string(),
    })
}

fn property_site(
    db: &dyn Db,
    file: ProgramFile<'_>,
    string: &ast::ExprStringLiteral,
    declaration: bool,
) -> BlenderNameSite {
    let mut site = string_site(file.file(db), string, declaration);
    site.spelling = BlenderNameSpelling::Property;
    site
}

/// The definition of `property`: its declaration, the registration's attribute, the decorator or
/// Blender's stub.
fn property_definition<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    property: &Property<'db>,
) -> Option<BlenderNavigationTarget> {
    match property.origin {
        PropertyOrigin::Annotated(class) | PropertyOrigin::Builtin(class) => {
            let scope = class.body_scope(db);
            let symbol = place_table(db, scope).symbol_id(&property.name)?;
            let use_def = use_def_map(db, scope);
            let declared =
                use_def
                    .end_of_scope_symbol_declarations(symbol)
                    .find_map(|declaration| match declaration.declaration {
                        DefinitionState::Defined(definition) => Some(definition),
                        DefinitionState::Undefined | DefinitionState::Deleted => None,
                    });
            let definition = declared.or_else(|| {
                use_def
                    .end_of_scope_symbol_bindings(symbol)
                    .find_map(|binding| match binding.binding {
                        DefinitionState::Defined(definition) => Some(definition),
                        DefinitionState::Undefined | DefinitionState::Deleted => None,
                    })
            })?;
            Some(definition_target(db, definition))
        }
        PropertyOrigin::Decorator(class) => {
            let module = parsed_module(db, class.program_file(db).python_file(db)).load(db);
            let statement = class.body_scope(db).node(db).expect_class().node(&module);
            let decorator = statement.decorator_list.first()?;
            let callee = match &decorator.expression {
                Expr::Call(call) => &*call.func,
                expression => expression,
            };
            let focus = match callee {
                Expr::Attribute(attribute) => attribute.attr.range,
                callee => callee.range(),
            };
            Some(BlenderNavigationTarget {
                file: class.program_file(db).file(db),
                focus_range: focus,
                full_range: decorator.range(),
            })
        }
        PropertyOrigin::Registered(owner) => {
            let files = match addon_in_program(db, file) {
                Some(addon) => addon.files_seen_from(db, file).collect(),
                None => vec![file],
            };
            registration_in(db, files, owner, &property.name)
        }
        PropertyOrigin::Visible(owner, addon) => {
            registration_in(db, addon.files(db).collect(), owner, &property.name)
        }
    }
}

/// The first assignment among `files` that registers `name` on `owner`.
fn registration_in<'db>(
    db: &'db dyn Db,
    files: Vec<ProgramFile<'db>>,
    owner: crate::types::StaticClassLiteral<'db>,
    name: &str,
) -> Option<BlenderNavigationTarget> {
    files.into_iter().find_map(|candidate| {
        if !source_text(db, candidate.file(db)).contains(name) {
            return None;
        }
        let module = parsed_module(db, candidate.python_file(db)).load(db);
        registration(db, candidate, &module, owner, name)
    })
}

/// The assignment `Owner.name = ...` of `file` that registers `name` on `owner`.
fn registration<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    module: &ParsedModuleRef,
    owner: crate::types::StaticClassLiteral<'db>,
    name: &str,
) -> Option<BlenderNavigationTarget> {
    struct Finder<'m, 'n> {
        name: &'n str,
        found: Vec<(&'m ast::StmtAssign, &'m ast::ExprAttribute)>,
    }
    impl<'m> SourceOrderVisitor<'m> for Finder<'m, '_> {
        fn visit_stmt(&mut self, stmt: &'m Stmt) {
            if let Stmt::Assign(assign) = stmt
                && let [Expr::Attribute(target)] = assign.targets.as_slice()
                && target.attr.as_str() == self.name
            {
                self.found.push((assign, target));
            }
            walk_stmt(self, stmt);
        }
    }
    let mut finder = Finder {
        name,
        found: Vec::new(),
    };
    finder.visit_body(module.suite());
    finder.found.into_iter().find_map(|(assign, target)| {
        let Type::ClassLiteral(class) = expression_type(db, file, &target.value)? else {
            return None;
        };
        (class.as_static()? == owner).then(|| BlenderNavigationTarget {
            file: file.file(db),
            focus_range: target.attr.range,
            full_range: assign.range(),
        })
    })
}

/// The sites of `file` that name `property`: its Name sites, the attribute accesses that reach it,
/// the `bpy.ops` keywords and `bl_property` strings.
fn property_sites<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    module: &ParsedModuleRef,
    property: &Property<'db>,
    sites: &mut Vec<BlenderNameSite>,
) {
    let name = property.name.as_str();
    let site = |range: TextRange| BlenderNameSite {
        file: file.file(db),
        range,
        spelling: BlenderNameSpelling::Property,
        declaration: false,
        chain: None,
    };
    for (string, found) in
        property_strings(db, file, module, |string| string.value.to_str() == name)
    {
        if found.as_ref() == Some(property) {
            sites.push(property_site(db, file, string, false));
        }
    }
    struct Finder<'m, 'n> {
        name: &'n str,
        attributes: Vec<&'m ast::ExprAttribute>,
        keywords: Vec<(&'m ast::ExprCall, &'m ast::Keyword)>,
        classes: Vec<(&'m ast::StmtClassDef, &'m ast::ExprStringLiteral)>,
    }
    impl<'m> SourceOrderVisitor<'m> for Finder<'m, '_> {
        fn visit_stmt(&mut self, stmt: &'m Stmt) {
            if let Stmt::ClassDef(class) = stmt {
                for statement in &class.body {
                    if let Stmt::Assign(assign) = statement
                        && let [Expr::Name(target)] = assign.targets.as_slice()
                        && target.id == OWN_PROPERTY_ATTRIBUTE
                        && let Expr::StringLiteral(string) = &*assign.value
                        && string.value.to_str() == self.name
                    {
                        self.classes.push((class, string));
                    }
                }
            }
            walk_stmt(self, stmt);
        }
        fn visit_expr(&mut self, expr: &'m Expr) {
            match expr {
                Expr::Attribute(attribute) if attribute.attr.as_str() == self.name => {
                    self.attributes.push(attribute);
                }
                Expr::Call(call) => {
                    for keyword in &call.arguments.keywords {
                        if keyword
                            .arg
                            .as_ref()
                            .is_some_and(|arg| arg.as_str() == self.name)
                        {
                            self.keywords.push((call, keyword));
                        }
                    }
                }
                _ => {}
            }
            walk_expr(self, expr);
        }
    }
    let mut finder = Finder {
        name,
        attributes: Vec::new(),
        keywords: Vec::new(),
        classes: Vec::new(),
    };
    finder.visit_body(module.suite());
    let env = ProgramEnvironment::from_file(file);
    for attribute in finder.attributes {
        if expression_type(db, file, &attribute.value)
            .and_then(|receiver| type_property(db, &env, file, receiver, name))
            .as_ref()
            == Some(property)
        {
            sites.push(site(attribute.attr.range));
        }
    }
    for (call, keyword) in finder.keywords {
        let Expr::Attribute(callee) = &*call.func else {
            continue;
        };
        let Some((_, idname)) = operator_call_at(db, file, module, callee.attr.range.start())
        else {
            continue;
        };
        if let Some(found) = find_operator(db, &env, file, &idname)
            && let OperatorOrigin::Addon(class) = found.origin
            && origin_in(db, file, class, name) == Some(property.origin)
            && let Some(arg) = &keyword.arg
        {
            sites.push(site(arg.range));
        }
    }
    for (class, string) in finder.classes {
        if own_property(db, file, class, string).as_ref() == Some(property) {
            sites.push(property_site(db, file, string, false));
        }
    }
}

/// The property that `receiver` gives the attribute `name`: of an instance, a class or a subclass
/// of one, an arm of a union, or the operator whose properties a sink result holds.
fn type_property<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    file: ProgramFile<'db>,
    receiver: Type<'db>,
    name: &str,
) -> Option<Property<'db>> {
    let class = match receiver {
        Type::NominalInstance(instance) => instance.class(db, env).class_literal(db).as_static(),
        Type::ClassLiteral(class) => class.as_static(),
        Type::SubclassOf(subclass_of) => match subclass_of.subclass_of() {
            SubclassOfInner::Class(class) => class.class_literal(db).as_static(),
            _ => None,
        },
        Type::Union(union) => {
            return union
                .elements(db)
                .iter()
                .find_map(|element| type_property(db, env, file, *element, name));
        }
        Type::Intersection(intersection) => {
            if let Some(idname) = refined_operator(db, env, receiver) {
                match find_operator(db, env, file, &idname)?.origin {
                    OperatorOrigin::Addon(class) => Some(class),
                    OperatorOrigin::Builtin(_) => None,
                }
            } else {
                return intersection
                    .positive(db)
                    .iter()
                    .find_map(|element| type_property(db, env, file, *element, name));
            }
        }
        Type::TypeVar(typevar) => match typevar.typevar(db).bound_or_constraints(db, env)? {
            TypeVarBoundOrConstraints::UpperBound(bound) => {
                return type_property(db, env, file, bound, name);
            }
            TypeVarBoundOrConstraints::Constraints(_) => None,
        },
        _ => None,
    }?;
    Some(Property {
        origin: origin_in(db, file, class, name)?,
        name: name.to_string(),
    })
}

/// Every string of `module` that `matches` and that names a property at a [`PROPERTY_SINKS`]
/// call, with the property its data gives that name.
fn property_strings<'db, 'm>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    module: &'m ParsedModuleRef,
    matches: impl Fn(&ast::ExprStringLiteral) -> bool,
) -> Vec<(&'m ast::ExprStringLiteral, Option<Property<'db>>)> {
    struct Finder<'m, F> {
        matches: F,
        found: Vec<(&'m ast::ExprCall, &'m ast::ExprStringLiteral)>,
    }
    impl<'m, F: Fn(&ast::ExprStringLiteral) -> bool> SourceOrderVisitor<'m> for Finder<'m, F> {
        fn visit_expr(&mut self, expr: &'m Expr) {
            if let Expr::Call(call) = expr {
                let positional = call.arguments.args.iter();
                let keywords = call.arguments.keywords.iter().map(|keyword| &keyword.value);
                for argument in positional.chain(keywords) {
                    for string in branch_strings(argument) {
                        if (self.matches)(string) {
                            self.found.push((call, string));
                        }
                    }
                }
            }
            walk_expr(self, expr);
        }
    }
    let mut finder = Finder {
        matches,
        found: Vec::new(),
    };
    finder.visit_body(module.suite());
    if finder.found.is_empty() {
        return Vec::new();
    }
    let env = ProgramEnvironment::from_file(file);
    finder
        .found
        .into_iter()
        .filter_map(|(call, string)| {
            let scope = expression_scope(db, file, &call.func)?;
            let callee = infer_complete_scope_types(db, scope).try_expression_type(&*call.func)?;
            let (sink, receiver) = match callee {
                Type::Union(union) => union
                    .elements(db)
                    .iter()
                    .find_map(|element| property_sink_of(db, &env, *element)),
                callee => property_sink_of(db, &env, callee),
            }?;
            let (data, _, _) = sink.pairs.iter().find(|(_, parameter, position)| {
                call.arguments
                    .find_argument_value(parameter, *position)
                    .is_some_and(|argument| {
                        branch_strings(argument).any(|branch| branch.range() == string.range())
                    })
            })?;
            let name = string.value.to_str();
            if sink.path && name.contains(['.', '[']) {
                return None;
            }
            let data = match data {
                PropertyData::Receiver => receiver,
                PropertyData::Parameter(parameter, position) => {
                    let argument = call.arguments.find_argument_value(parameter, *position)?;
                    infer_complete_scope_types(db, scope).try_expression_type(argument)?
                }
            };
            Some((string, type_property(db, &env, file, data, name)))
        })
        .collect()
}

/// The [`PROPERTY_SINKS`] entry of the method `callable`, with its receiver.
fn property_sink_of<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    callable: Type<'db>,
) -> Option<(PropertySink, Type<'db>)> {
    let Type::BoundMethod(method) = callable else {
        return None;
    };
    let function = method.function(db)?;
    if blender_module_name(db, function.program_file(db)).as_deref() != Some("bpy.types") {
        return None;
    }
    let name = function.name(db).as_str();
    let receiver = method.self_instance(db);
    let class = receiver_class(db, env, receiver)?;
    PROPERTY_SINKS
        .into_iter()
        .find(|sink| {
            sink.method == name && bpy_types_bases(db, class).any(|base| base == sink.class)
        })
        .map(|sink| (sink, receiver))
}

/// The scope of `expression` in `file`.
fn expression_scope<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    expression: &Expr,
) -> Option<ScopeId<'db>> {
    Some(
        semantic_index(db, file)
            .try_expression_scope_id(expression)?
            .to_scope_id(db, file),
    )
}

/// The inferred type of `expression` in `file`.
fn expression_type<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    expression: &Expr,
) -> Option<Type<'db>> {
    let scope = expression_scope(db, file, expression)?;
    infer_complete_scope_types(db, scope).try_expression_type(expression)
}
