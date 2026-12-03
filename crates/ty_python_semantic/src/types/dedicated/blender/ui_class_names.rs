//! Editor navigation for the idnames of menus, panels, headers and UI lists: the strings of
//! `layout.menu("MY_MT_menu")`, `layout.popover`, `layout.template_list`, `wm.call_menu(name=...)`
//! and a panel's `bl_parent_id`, and a UI class's own `bl_idname` ([`UI_CLASS_SINKS`]).
//!
//! The idname of a class without a `bl_idname` is its class name, so renaming it renames the class
//! too. A built-in name goes to its class in Blender's startup scripts (`bl_ui`) when they are on
//! the search path, past any stubs of them, and otherwise to its class in the `bpy.types` stubs; it
//! is not renamed.

use ruff_db::parsed::{ParsedModuleRef, parsed_module};
use ruff_db::source::source_text;
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, walk_expr, walk_stmt};
use ruff_python_ast::{self as ast, Expr, Stmt};
use ruff_text_size::{Ranged, TextRange, TextSize};
use ty_blender::{
    IdnameFamily, PARENT_PANEL_ATTRIBUTE, UI_CLASS_OPERATOR_KEYWORD, UI_CLASS_OPERATORS,
    UI_CLASS_SINKS, UiClassSink,
};
use ty_python_core::{ProgramFile, semantic_index};

use crate::types::infer::infer_complete_scope_types;
use crate::types::{StaticClassLiteral, Type};
use crate::{Db, ProgramEnvironment};

use super::classes::{class_attribute, own_binding};
use super::external::{is_renamable_addon, reference_files, seen_addons};
use super::index::{addon_in_program, file_facts};
use super::navigation::{
    BlenderNameSite, BlenderNavigationTarget, BlenderReferences, BlenderRename, bl_idname_site,
    class_string_at, class_target, startup_files, string_site,
};
use super::operator_properties::{branch_strings, receiver_class};
use super::operators::operator_call_at;
use super::registration_checks::idname_family;
use super::symbols::{blender_module_name, bpy_types_bases};
use super::vector::module_class;

/// The idname of a UI class, with the separator of its family (`_MT_`, `_PT_`, `_HT_`, `_UL_`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct UiName {
    separator: &'static str,
    idname: String,
}

/// The class a UI name finds.
enum UiClass<'db> {
    Addon(StaticClassLiteral<'db>),
    /// A class of an add-on the file sees ([`seen_addons`]).
    Visible(StaticClassLiteral<'db>),
    Builtin(BlenderNavigationTarget),
}

/// See [`super::navigation::blender_definition`].
pub(super) fn definition(
    db: &dyn Db,
    file: ProgramFile<'_>,
    offset: TextSize,
) -> Option<(TextRange, Vec<BlenderNavigationTarget>)> {
    let module = parsed_module(db, file.python_file(db)).load(db);
    let (range, _, name) = name_at(db, file, &module, offset)?;
    let target = find_class(db, file, &name).map(|class| match class {
        UiClass::Addon(class) | UiClass::Visible(class) => class_target(db, class),
        UiClass::Builtin(target) => target,
    });
    Some((range, target.into_iter().collect()))
}

/// See [`super::navigation::blender_references`].
pub(super) fn references(
    db: &dyn Db,
    file: ProgramFile<'_>,
    offset: TextSize,
) -> Option<BlenderReferences> {
    let module = parsed_module(db, file.python_file(db)).load(db);
    let (_, _, name) = name_at(db, file, &module, offset)?;
    let Some(class) = find_class(db, file, &name) else {
        return Some(BlenderReferences::default());
    };
    let defining = match class {
        UiClass::Addon(_) => addon_in_program(db, file),
        UiClass::Visible(class) => addon_in_program(db, class.program_file(db)),
        UiClass::Builtin(_) => None,
    };
    let files = match defining {
        Some(defining) => reference_files(db, file, defining),
        None => match addon_in_program(db, file) {
            Some(addon) => addon.all_files(db).collect(),
            None => vec![file],
        },
    };
    let mut references = BlenderReferences::default();
    for candidate in files {
        if !source_text(db, candidate.file(db)).contains(name.idname.as_str()) {
            continue;
        }
        let module = parsed_module(db, candidate.python_file(db)).load(db);
        for string in ui_strings(db, candidate, &module, |string| {
            string.value.to_str() == name.idname
        })
        .into_iter()
        .filter_map(|(string, separator)| (separator == name.separator).then_some(string))
        .chain(parent_panel_strings(&module, &name))
        {
            references
                .sites
                .push(string_site(candidate.file(db), string, false));
        }
    }
    match class {
        UiClass::Addon(class) | UiClass::Visible(class) => {
            references.sites.extend(bl_idname_site(db, class));
            references.class = Some(class_target(db, class));
        }
        UiClass::Builtin(target) => references.definition = Some(target),
    }
    references
        .sites
        .sort_by_key(|site| (site.file, site.range.start()));
    references.sites.dedup();
    Some(references)
}

/// See [`super::navigation::blender_can_rename`].
pub(super) fn can_rename(
    db: &dyn Db,
    file: ProgramFile<'_>,
    offset: TextSize,
) -> Option<Option<TextRange>> {
    let module = parsed_module(db, file.python_file(db)).load(db);
    let (_, site, name) = name_at(db, file, &module, offset)?;
    Some(
        find_class(db, file, &name)
            .and_then(|class| renamable_class(db, file, &class))
            .map(|_| site.range),
    )
}

/// See [`super::navigation::blender_rename`]. A UI idname has one form, so every site gets
/// `new_name`; a class without a `bl_idname` is renamed with it.
pub(super) fn rename(
    db: &dyn Db,
    file: ProgramFile<'_>,
    offset: TextSize,
    new_name: &str,
) -> Option<Result<BlenderRename, String>> {
    let module = parsed_module(db, file.python_file(db)).load(db);
    let (_, _, name) = name_at(db, file, &module, offset)?;
    let Some(class) = find_class(db, file, &name)
        .as_ref()
        .and_then(|class| renamable_class(db, file, class))
    else {
        return Some(Err(
            "only a class defined in the workspace can be renamed".to_string()
        ));
    };
    if let Some(problem) = IdnameFamily::Struct(name.separator).problem(new_name) {
        return Some(Err(format!(
            "Blender refuses the idname `{new_name}`: {problem}"
        )));
    }
    let references = references(db, file, offset)?;
    let edits = references
        .sites
        .iter()
        .map(|site| (site.file, site.range, new_name.to_string()))
        .collect();
    let renames_class = own_binding(db, class, "bl_idname").is_none();
    Some(Ok(BlenderRename {
        edits,
        class: renames_class.then(|| class_target(db, class)),
    }))
}

/// The class of `found` when a rename from `file` may edit it: the add-on's own, or one of a
/// workspace add-on ([`is_renamable_addon`]).
fn renamable_class<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    found: &UiClass<'db>,
) -> Option<StaticClassLiteral<'db>> {
    match *found {
        UiClass::Addon(class) => Some(class),
        UiClass::Visible(class) => {
            let defining = addon_in_program(db, class.program_file(db))?;
            is_renamable_addon(db, file, defining).then_some(class)
        }
        UiClass::Builtin(_) => None,
    }
}

/// The UI class name at `offset`: the range of its string, the site and the name.
fn name_at(
    db: &dyn Db,
    file: ProgramFile<'_>,
    module: &ParsedModuleRef,
    offset: TextSize,
) -> Option<(TextRange, BlenderNameSite, UiName)> {
    let site = |string: &ast::ExprStringLiteral, declaration: bool| {
        string_site(file.file(db), string, declaration)
    };
    if let Some((string, separator)) = ui_strings(db, file, module, |string| {
        string.range().contains_inclusive(offset)
    })
    .into_iter()
    .next()
    {
        let name = UiName {
            separator,
            idname: string.value.to_str().to_string(),
        };
        return Some((string.range(), site(string, false), name));
    }
    let (class, attribute, string) = class_string_at(module, offset)?;
    let idname = string.value.to_str().to_string();
    if attribute == PARENT_PANEL_ATTRIBUTE.0 {
        let name = UiName {
            separator: PARENT_PANEL_ATTRIBUTE.1,
            idname,
        };
        return Some((string.range(), site(string, false), name));
    }
    let class = file_facts(db, file)
        .classes
        .iter()
        .find(|candidate| candidate.name_range == class.name.range)?
        .class;
    let separator = class_separator(db, class)?;
    Some((
        string.range(),
        site(string, true),
        UiName { separator, idname },
    ))
}

/// The class `name` finds from `file`: the add-on's own, else one of an add-on it sees, else
/// Blender's class in the startup scripts' `bl_ui`, else its class in the `bpy.types` stubs.
fn find_class<'db>(db: &'db dyn Db, file: ProgramFile<'db>, name: &UiName) -> Option<UiClass<'db>> {
    let find = |file: ProgramFile<'db>| {
        file_facts(db, file)
            .classes
            .iter()
            .map(|candidate| candidate.class)
            .find(|class| {
                class_separator(db, *class) == Some(name.separator)
                    && class_idname(db, *class).as_deref() == Some(name.idname.as_str())
            })
    };
    if let Some(class) = addon_files(db, file).into_iter().find_map(find) {
        return Some(UiClass::Addon(class));
    }
    if let Some(class) = seen_addons(db, file).find_map(|addon| addon.key.files(db).find_map(find))
    {
        return Some(UiClass::Visible(class));
    }
    let startup = startup_files(db, file, "bl_ui").into_iter().find_map(find);
    if let Some(class) = startup {
        return Some(UiClass::Builtin(class_target(db, class)));
    }
    let env = ProgramEnvironment::from_file(file);
    let class = module_class(db, &env, "bpy.types", &name.idname)?;
    (class_separator(db, class) == Some(name.separator))
        .then(|| UiClass::Builtin(class_target(db, class)))
}

/// The files of `file`'s add-on, or `file` alone when it belongs to none.
fn addon_files<'db>(db: &'db dyn Db, file: ProgramFile<'db>) -> Vec<ProgramFile<'db>> {
    match addon_in_program(db, file) {
        Some(addon) => addon.files_seen_from(db, file).collect(),
        None => vec![file],
    }
}

/// The separator of the idname family of a menu, panel, header or UI list class.
fn class_separator(db: &dyn Db, class: StaticClassLiteral<'_>) -> Option<&'static str> {
    match idname_family(db, class)? {
        IdnameFamily::Struct(separator) => Some(separator),
        IdnameFamily::Operator => None,
    }
}

/// The idname a UI class registers under: its `bl_idname`, else its class name.
fn class_idname(db: &dyn Db, class: StaticClassLiteral<'_>) -> Option<String> {
    match class_attribute(db, class, "bl_idname") {
        None => Some(class.name(db).to_string()),
        Some((_, idname)) => idname,
    }
}

/// The strings of `module` named by `bl_parent_id` that are `name`, when `name` is a panel's.
fn parent_panel_strings<'m>(
    module: &'m ParsedModuleRef,
    name: &UiName,
) -> Vec<&'m ast::ExprStringLiteral> {
    struct Finder<'m, 'n> {
        idname: &'n str,
        found: Vec<&'m ast::ExprStringLiteral>,
    }
    impl<'m> SourceOrderVisitor<'m> for Finder<'m, '_> {
        fn visit_stmt(&mut self, stmt: &'m Stmt) {
            if let Stmt::ClassDef(class) = stmt {
                for statement in &class.body {
                    if let Stmt::Assign(assign) = statement
                        && let [Expr::Name(target)] = assign.targets.as_slice()
                        && target.id == PARENT_PANEL_ATTRIBUTE.0
                        && let Expr::StringLiteral(string) = &*assign.value
                        && string.value.to_str() == self.idname
                    {
                        self.found.push(string);
                    }
                }
            }
            walk_stmt(self, stmt);
        }
    }
    if name.separator != PARENT_PANEL_ATTRIBUTE.1 {
        return Vec::new();
    }
    let mut finder = Finder {
        idname: &name.idname,
        found: Vec::new(),
    };
    finder.visit_body(module.suite());
    finder.found
}

/// Every string of `module` that `matches` and that names a UI class as the argument of a
/// [`UI_CLASS_SINKS`] method or the `name` of a [`UI_CLASS_OPERATORS`] call, with the separator of
/// the family it names.
fn ui_strings<'m>(
    db: &dyn Db,
    file: ProgramFile<'_>,
    module: &'m ParsedModuleRef,
    matches: impl Fn(&ast::ExprStringLiteral) -> bool,
) -> Vec<(&'m ast::ExprStringLiteral, &'static str)> {
    struct Finder<'m, F> {
        matches: F,
        found: Vec<(&'m ast::ExprCall, &'m ast::ExprStringLiteral)>,
    }
    impl<'m, F: Fn(&ast::ExprStringLiteral) -> bool> SourceOrderVisitor<'m> for Finder<'m, F> {
        fn visit_expr(&mut self, expr: &'m Expr) {
            if let Expr::Call(call) = expr {
                let first = call.arguments.args.first();
                let keywords = call.arguments.keywords.iter().map(|keyword| &keyword.value);
                for argument in first.into_iter().chain(keywords) {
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
    let index = semantic_index(db, file);
    finder
        .found
        .into_iter()
        .filter_map(|(call, string)| {
            let (argument, separator) = if let Expr::Attribute(attribute) = &*call.func
                && let Some((_, idname)) =
                    operator_call_at(db, file, module, attribute.attr.range.start())
            {
                let separator = UI_CLASS_OPERATORS
                    .iter()
                    .find(|(operator, _)| *operator == idname.py_form())?
                    .1;
                (
                    &call
                        .arguments
                        .find_keyword(UI_CLASS_OPERATOR_KEYWORD)?
                        .value,
                    separator,
                )
            } else {
                let scope = index
                    .try_expression_scope_id(&*call.func)?
                    .to_scope_id(db, file);
                let callee =
                    infer_complete_scope_types(db, scope).try_expression_type(&*call.func)?;
                let sink = match callee {
                    Type::Union(union) => union
                        .elements(db)
                        .iter()
                        .find_map(|element| ui_sink_of(db, &env, *element)),
                    callee => ui_sink_of(db, &env, callee),
                }?;
                (
                    call.arguments.find_argument_value(sink.parameter, 0)?,
                    sink.separator,
                )
            };
            branch_strings(argument)
                .any(|branch| branch.range() == string.range())
                .then_some((string, separator))
        })
        .collect()
}

/// The [`UI_CLASS_SINKS`] entry of the method `callable`.
fn ui_sink_of<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    callable: Type<'db>,
) -> Option<UiClassSink> {
    let Type::BoundMethod(method) = callable else {
        return None;
    };
    let function = method.function(db)?;
    if blender_module_name(db, function.program_file(db)).as_deref() != Some("bpy.types") {
        return None;
    }
    let name = function.name(db).as_str();
    let receiver = receiver_class(db, env, method.self_instance(db))?;
    UI_CLASS_SINKS.into_iter().find(|sink| {
        sink.method == name && bpy_types_bases(db, receiver).any(|base| base == sink.class)
    })
}
