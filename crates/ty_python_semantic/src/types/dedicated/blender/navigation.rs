//! Editor navigation for Blender's name strings: the strings Blender reads as the name of an
//! operator (`layout.operator("my_addon.run")`), and the operator names of `bpy.ops` chains
//! (`bpy.ops.my_addon.run()`), which ty only knows as members of a synthesised type. The names of
//! menus, panels, headers and UI lists are in [`super::ui_class_names`], property names in
//! [`super::property_names`].
//!
//! Go to definition takes such a name to the class that defines it: the add-on's own class, or,
//! for one of Blender's operators, its class in Blender's startup scripts (`bl_operators`) when
//! they are on the search path, and otherwise its `def` in the `bpy.ops` stubs.
//!
//! Find references gives every Name site of the operator in either idname form, the operator names
//! of its `bpy.ops` chains and the `bl_idname` that declares it, over the files of the add-on;
//! ty's own references of an add-on's class are added in `ty_ide`. A file whose source does not
//! hold the operator's name cannot name it and is skipped before any inference.
//!
//! Rename changes an add-on's own operator at every site of its references, each in its own
//! spelling: the new name is read in the spelling of the site it starts from and must be an idname
//! Blender accepts. Blender's own operators and names nothing defines are not renamed.

use ruff_db::files::File;
use ruff_db::parsed::{ParsedModuleRef, parsed_module};
use ruff_db::source::source_text;
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, walk_expr, walk_stmt};
use ruff_python_ast::{self as ast, Expr, Stmt};
use ruff_text_size::{Ranged, TextRange, TextSize};
use ty_blender::{IdnameFamily, OperatorIdname, folder_source_files};
use ty_module_resolver::{ModuleName, resolve_real_module_confident};
use ty_python_core::ProgramFile;
use ty_python_core::definition::{Definition, DefinitionKind};

use crate::types::{StaticClassLiteral, Type};
use crate::{Db, ProgramEnvironment};

use super::classes::{operator_idname, own_binding};
use super::external::{is_renamable_addon, reference_files};
use super::index::{addon_in_program, file_facts};
use super::operator_properties::{OperatorOrigin, find_operator, idname_string_at, idname_strings};
use super::operators::operator_call_at;
use super::{property_names, ui_class_names};

/// Where a Blender name leads: the range to show (the class's name) inside the range of the whole
/// statement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlenderNavigationTarget {
    pub file: File,
    pub focus_range: TextRange,
    pub full_range: TextRange,
}

/// How a site spells a Blender name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlenderNameSpelling {
    /// An operator idname in the Python form, `category.name`.
    PythonForm,
    /// An operator idname in the C form, `CATEGORY_OT_name`.
    CForm,
    /// The operator name of `bpy.ops.<category>.<name>`.
    OpsChain,
    /// The idname of a menu, panel, header or UI list, which has one form.
    UiClass,
    /// The name of a property, in a string, an attribute or a keyword.
    Property,
}

/// A place that spells a Blender name: the contents of a string, or the name of a `bpy.ops` chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlenderNameSite {
    pub file: File,
    pub range: TextRange,
    pub spelling: BlenderNameSpelling,
    /// Whether this is the `bl_idname` that declares the name.
    pub declaration: bool,
    /// For a `bpy.ops` chain that spells the category too (`bpy.ops.category.name`), the range of
    /// `category.name`.
    pub chain: Option<TextRange>,
}

/// What refers to a Blender name.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct BlenderReferences {
    pub sites: Vec<BlenderNameSite>,
    /// The add-on's class that defines the name, whose own references also refer to it.
    pub class: Option<BlenderNavigationTarget>,
    /// The definition of a built-in name.
    pub definition: Option<BlenderNavigationTarget>,
}

/// The edits of a rename, each with its new text.
#[derive(Debug, PartialEq, Eq)]
pub struct BlenderRename {
    pub edits: Vec<(File, TextRange, String)>,
    /// A class whose name is the Blender name: ty's own rename of the class to the new name
    /// completes the edits.
    pub class: Option<BlenderNavigationTarget>,
}

/// The definitions of the Blender name at `offset` in `file`, with the range of the name: the
/// whole string of a Name site, the operator name of a `bpy.ops` chain. `None` when there is no
/// Blender name at `offset`; an empty list when the name is one nothing defines.
pub fn blender_definition<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    offset: TextSize,
) -> Option<(TextRange, Vec<BlenderNavigationTarget>)> {
    let module = parsed_module(db, file.python_file(db)).load(db);
    let Some((range, _, idname)) = operator_name_at(db, file, &module, offset) else {
        return ui_class_names::definition(db, file, offset)
            .or_else(|| property_names::definition(db, file, offset));
    };
    let targets = idname
        .and_then(|idname| operator_definition(db, file, &idname))
        .into_iter()
        .collect();
    Some((range, targets))
}

/// The references of the Blender name at `offset` in `file`. `None` when there is no Blender name
/// at `offset`; no references when the name is one nothing defines.
pub fn blender_references<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    offset: TextSize,
) -> Option<BlenderReferences> {
    let module = parsed_module(db, file.python_file(db)).load(db);
    let Some((_, _, idname)) = operator_name_at(db, file, &module, offset) else {
        return ui_class_names::references(db, file, offset)
            .or_else(|| property_names::references(db, file, offset));
    };
    let env = ProgramEnvironment::from_file(file);
    let Some((idname, operator)) = idname.and_then(|idname| {
        let operator = find_operator(db, &env, file, &idname)?;
        Some((idname, operator))
    }) else {
        return Some(BlenderReferences::default());
    };
    let defining = match operator.origin {
        OperatorOrigin::Addon(class) => addon_in_program(db, class.program_file(db)),
        OperatorOrigin::Builtin(_) => None,
    };
    let files: Vec<ProgramFile<'db>> = match defining.or_else(|| addon_in_program(db, file)) {
        Some(addon) => reference_files(db, file, addon),
        None => vec![file],
    };
    let mut references = BlenderReferences::default();
    for candidate in files {
        if !source_text(db, candidate.file(db)).contains(idname.name.as_str()) {
            continue;
        }
        let module = parsed_module(db, candidate.python_file(db)).load(db);
        operator_sites(db, candidate, &module, &idname, &mut references.sites);
    }
    match operator.origin {
        OperatorOrigin::Addon(class) => {
            references.sites.extend(bl_idname_site(db, class));
            references.class = Some(class_target(db, class));
        }
        OperatorOrigin::Builtin(_) => {
            references.definition = operator_definition(db, file, &idname);
        }
    }
    Some(references)
}

/// The range a rename of the Blender name at `offset` replaces, when it is an add-on's own
/// operator. `None` when there is no Blender name at `offset`, `Some(None)` when there is one that
/// cannot be renamed: one of Blender's own operators, or a name nothing defines.
pub fn blender_can_rename(
    db: &dyn Db,
    file: ProgramFile<'_>,
    offset: TextSize,
) -> Option<Option<TextRange>> {
    let module = parsed_module(db, file.python_file(db)).load(db);
    let Some((_, site, idname)) = operator_name_at(db, file, &module, offset) else {
        return ui_class_names::can_rename(db, file, offset)
            .or_else(|| property_names::can_rename(db, file, offset));
    };
    Some(
        idname
            .and_then(|idname| own_operator(db, file, &idname))
            .map(|()| site.range),
    )
}

/// The edits that rename the Blender name at `offset` to `new_name`, each with its new text, or why
/// the rename is refused. `None` when there is no Blender name at `offset`.
///
/// `new_name` is read in the spelling of the site at `offset`: an idname in either form for a
/// string, the operator's name alone for a `bpy.ops` chain. Every site is rewritten in its own
/// spelling, so renaming `"my_addon.run"` to `"my_addon.start"` also rewrites `"MY_ADDON_OT_run"`
/// to `"MY_ADDON_OT_start"` and `bpy.ops.my_addon.run` to `bpy.ops.my_addon.start`.
pub fn blender_rename(
    db: &dyn Db,
    file: ProgramFile<'_>,
    offset: TextSize,
    new_name: &str,
) -> Option<Result<BlenderRename, String>> {
    let module = parsed_module(db, file.python_file(db)).load(db);
    let Some((_, site, idname)) = operator_name_at(db, file, &module, offset) else {
        return ui_class_names::rename(db, file, offset, new_name)
            .or_else(|| property_names::rename(db, file, offset, new_name));
    };
    let Some(idname) = idname.filter(|idname| own_operator(db, file, idname).is_some()) else {
        return Some(Err(
            "only an operator defined in the workspace can be renamed".to_string(),
        ));
    };
    let new = match site.spelling {
        BlenderNameSpelling::OpsChain => {
            Some(OperatorIdname::new(idname.category.as_str(), new_name))
        }
        BlenderNameSpelling::PythonForm
        | BlenderNameSpelling::CForm
        | BlenderNameSpelling::UiClass
        | BlenderNameSpelling::Property => OperatorIdname::from_lookup(new_name),
    };
    let problem = match &new {
        Some(new) => IdnameFamily::Operator.problem(&new.py_form()),
        None => Some(format!(
            "an operator idname is `category.name` or `CATEGORY_OT_name`, not `{new_name}`"
        )),
    };
    let (Some(new), None) = (new, problem.clone()) else {
        let problem = problem.unwrap_or_default();
        return Some(Err(format!(
            "Blender refuses the operator idname `{new_name}`: {problem}"
        )));
    };
    let references = blender_references(db, file, offset)?;
    let mut edits = Vec::with_capacity(references.sites.len());
    for site in references.sites {
        let edit = match site.spelling {
            BlenderNameSpelling::PythonForm => (site.range, new.py_form()),
            BlenderNameSpelling::CForm => (site.range, new.bl_form()),
            BlenderNameSpelling::UiClass | BlenderNameSpelling::Property => {
                (site.range, new_name.to_string())
            }
            BlenderNameSpelling::OpsChain if new.category == idname.category => {
                (site.range, new.name.clone())
            }
            BlenderNameSpelling::OpsChain => match site.chain {
                Some(chain) => (chain, new.py_form()),
                None => {
                    return Some(Err(
                        "a `bpy.ops` chain names the category through a variable, so the \
                         category cannot be renamed"
                            .to_string(),
                    ));
                }
            },
        };
        edits.push((site.file, edit.0, edit.1));
    }
    Some(Ok(BlenderRename { edits, class: None }))
}

/// `Some` when the operator `idname` is the add-on's own or a workspace add-on's
/// ([`is_renamable_addon`]).
fn own_operator(db: &dyn Db, file: ProgramFile<'_>, idname: &OperatorIdname) -> Option<()> {
    let env = ProgramEnvironment::from_file(file);
    match find_operator(db, &env, file, idname)?.origin {
        OperatorOrigin::Addon(class) => match addon_in_program(db, class.program_file(db)) {
            Some(defining) => is_renamable_addon(db, file, defining).then_some(()),
            None => Some(()),
        },
        OperatorOrigin::Builtin(_) => None,
    }
}

/// The operator name at `offset`: the range of its whole expression, the site it is and the
/// idname. It is the idname string of a sink, the `bl_idname` string of an operator class or the
/// operator name of a `bpy.ops` chain. The idname is `None` for a string Blender's lookup cannot
/// convert.
fn operator_name_at(
    db: &dyn Db,
    file: ProgramFile<'_>,
    module: &ParsedModuleRef,
    offset: TextSize,
) -> Option<(TextRange, BlenderNameSite, Option<OperatorIdname>)> {
    if let Some((string, _)) = idname_string_at(db, file, module, |candidate| {
        candidate.range().contains_inclusive(offset)
    }) {
        return Some((
            string.range(),
            string_site(file.file(db), string, false),
            OperatorIdname::from_lookup(string.value.to_str()),
        ));
    }
    if let Some((string, idname)) = bl_idname_string_at(db, file, module, offset) {
        return Some((
            string.range(),
            string_site(file.file(db), string, true),
            Some(idname),
        ));
    }
    let (range, idname) = operator_call_at(db, file, module, offset)?;
    Some((
        range,
        chain_site(file.file(db), module, range),
        Some(idname),
    ))
}

/// The site of the `bpy.ops` chain whose operator name is at `name`.
fn chain_site(file: File, module: &ParsedModuleRef, name: TextRange) -> BlenderNameSite {
    struct Finder {
        name: TextRange,
        chain: Option<TextRange>,
    }
    impl<'m> SourceOrderVisitor<'m> for Finder {
        fn visit_expr(&mut self, expr: &'m Expr) {
            if self.chain.is_some() || !expr.range().contains_range(self.name) {
                return;
            }
            if let Expr::Attribute(attribute) = expr
                && attribute.attr.range == self.name
            {
                if let Expr::Attribute(category) = &*attribute.value {
                    self.chain = Some(TextRange::new(category.attr.start(), self.name.end()));
                }
                return;
            }
            walk_expr(self, expr);
        }
    }
    let mut finder = Finder { name, chain: None };
    finder.visit_body(module.suite());
    BlenderNameSite {
        file,
        range: name,
        spelling: BlenderNameSpelling::OpsChain,
        declaration: false,
        chain: finder.chain,
    }
}

/// The `bl_idname = "..."` string at `offset` in the body of a class, with the idname, when the
/// class is the add-on operator that idname finds.
fn bl_idname_string_at<'m>(
    db: &dyn Db,
    file: ProgramFile<'_>,
    module: &'m ParsedModuleRef,
    offset: TextSize,
) -> Option<(&'m ast::ExprStringLiteral, OperatorIdname)> {
    let (class, attribute, string) = class_string_at(module, offset)?;
    if attribute != "bl_idname" {
        return None;
    }
    let idname = OperatorIdname::from_lookup(string.value.to_str())?;
    let env = ProgramEnvironment::from_file(file);
    match find_operator(db, &env, file, &idname)?.origin {
        OperatorOrigin::Addon(found) if found.name(db) == class.name.as_str() => {
            Some((string, idname))
        }
        _ => None,
    }
}

/// The string at `offset` that a class body assigns to a `bl_*` attribute
/// (`bl_idname = "my_addon.run"`), with the class and the attribute's name.
pub(super) fn class_string_at<'m>(
    module: &'m ParsedModuleRef,
    offset: TextSize,
) -> Option<(&'m ast::StmtClassDef, &'m str, &'m ast::ExprStringLiteral)> {
    struct Finder<'m> {
        offset: TextSize,
        found: Option<(&'m ast::StmtClassDef, &'m str, &'m ast::ExprStringLiteral)>,
    }
    impl<'m> SourceOrderVisitor<'m> for Finder<'m> {
        fn visit_stmt(&mut self, stmt: &'m Stmt) {
            if self.found.is_some() || !stmt.range().contains_inclusive(self.offset) {
                return;
            }
            if let Stmt::ClassDef(class) = stmt {
                for statement in &class.body {
                    if let Stmt::Assign(assign) = statement
                        && let [Expr::Name(target)] = assign.targets.as_slice()
                        && target.id.starts_with("bl_")
                        && let Expr::StringLiteral(string) = &*assign.value
                        && string.range().contains_inclusive(self.offset)
                    {
                        self.found = Some((class, target.id.as_str(), string));
                        return;
                    }
                }
            }
            walk_stmt(self, stmt);
        }
    }
    let mut finder = Finder {
        offset,
        found: None,
    };
    finder.visit_body(module.suite());
    finder.found
}

/// The sites of `file` that name the operator `idname`: its idname strings and the operator names
/// of its `bpy.ops` chains.
fn operator_sites(
    db: &dyn Db,
    file: ProgramFile<'_>,
    module: &ParsedModuleRef,
    idname: &OperatorIdname,
    sites: &mut Vec<BlenderNameSite>,
) {
    struct Finder<'m, 'n> {
        name: &'n str,
        found: Vec<&'m ast::ExprAttribute>,
    }
    impl<'m> SourceOrderVisitor<'m> for Finder<'m, '_> {
        fn visit_expr(&mut self, expr: &'m Expr) {
            if let Expr::Attribute(attribute) = expr
                && attribute.attr.as_str() == self.name
            {
                self.found.push(attribute);
            }
            walk_expr(self, expr);
        }
    }
    for (string, _) in idname_strings(db, file, module, |candidate| {
        OperatorIdname::from_lookup(candidate.value.to_str()).as_ref() == Some(idname)
    }) {
        sites.push(string_site(file.file(db), string, false));
    }
    let mut finder = Finder {
        name: &idname.name,
        found: Vec::new(),
    };
    finder.visit_body(module.suite());
    for attribute in finder.found {
        if let Some((range, found)) =
            operator_call_at(db, file, module, attribute.attr.range.start())
            && found == *idname
        {
            sites.push(chain_site(file.file(db), module, range));
        }
    }
}

/// The `bl_idname` string that declares the class `class`.
pub(super) fn bl_idname_site<'db>(
    db: &'db dyn Db,
    class: StaticClassLiteral<'db>,
) -> Option<BlenderNameSite> {
    let (definition, _) = own_binding(db, class, "bl_idname")?;
    let DefinitionKind::Assignment(assignment) = definition.kind(db) else {
        return None;
    };
    let module = parsed_module(db, definition.python_file(db)).load(db);
    let string = assignment.value(&module).as_string_literal_expr()?;
    Some(string_site(definition.file(db), string, true))
}

/// The site of an idname string: its contents, in the form it is spelled in.
pub(super) fn string_site(
    file: File,
    string: &ast::ExprStringLiteral,
    declaration: bool,
) -> BlenderNameSite {
    let range = match string.value.as_slice() {
        [part] => part.content_range(),
        _ => string.range(),
    };
    let spelling = if string.value.to_str().contains('.') {
        BlenderNameSpelling::PythonForm
    } else {
        BlenderNameSpelling::CForm
    };
    BlenderNameSite {
        file,
        range,
        spelling,
        declaration,
        chain: None,
    }
}

/// The definition of the operator `idname` as `file` finds it.
fn operator_definition<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    idname: &OperatorIdname,
) -> Option<BlenderNavigationTarget> {
    let env = ProgramEnvironment::from_file(file);
    match find_operator(db, &env, file, idname)?.origin {
        OperatorOrigin::Addon(class) => Some(class_target(db, class)),
        OperatorOrigin::Builtin(ty) => startup_operator(db, file, idname)
            .map(|class| class_target(db, class))
            .or_else(|| {
                let definition = match ty {
                    Type::FunctionLiteral(function) => function.definition(db),
                    Type::ClassLiteral(class) => class.as_static()?.definition(db),
                    _ => return None,
                };
                Some(definition_target(db, definition))
            }),
    }
}

/// The class of Blender's operator `idname` in the startup scripts' `bl_operators`, when they are
/// on `file`'s search path. Operators written in C have none.
fn startup_operator<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    idname: &OperatorIdname,
) -> Option<StaticClassLiteral<'db>> {
    startup_files(db, file, "bl_operators")
        .into_iter()
        .find_map(|source| {
            file_facts(db, source)
                .classes
                .iter()
                .map(|candidate| candidate.class)
                .find(|class| operator_idname(db, *class).as_ref() == Some(idname))
        })
}

/// The source files of the package `name` of Blender's startup scripts (`bl_operators`, `bl_ui`),
/// when they are on `file`'s search path. The package is resolved to its runtime source, past any
/// stubs of it (fake-bpy-module ships `bl_ui-stubs`), which hold no `bl_idname` values.
pub(super) fn startup_files<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    name: &str,
) -> Vec<ProgramFile<'db>> {
    let env = ProgramEnvironment::from_file(file);
    let Some(package) = ModuleName::new(name)
        .and_then(|name| resolve_real_module_confident(db, env.resolver_environment(db), &name))
    else {
        return Vec::new();
    };
    let Some(folder) = package.file(db).and_then(|package| {
        package
            .path(db)
            .as_system_path()?
            .parent()
            .map(ToOwned::to_owned)
    }) else {
        return Vec::new();
    };
    folder_source_files(db, &folder)
        .iter()
        .map(|source| ProgramFile::new(db, *source, file.program(db)))
        .collect()
}

pub(super) fn class_target<'db>(
    db: &'db dyn Db,
    class: StaticClassLiteral<'db>,
) -> BlenderNavigationTarget {
    definition_target(db, class.definition(db))
}

pub(super) fn definition_target<'db>(
    db: &'db dyn Db,
    definition: Definition<'db>,
) -> BlenderNavigationTarget {
    let module = parsed_module(db, definition.python_file(db)).load(db);
    BlenderNavigationTarget {
        file: definition.file(db),
        focus_range: definition.focus_range(db, &module).range(),
        full_range: definition.full_range(db, &module).range(),
    }
}
