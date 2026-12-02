//! Editor navigation for Blender's name strings: the strings Blender reads as the name of an
//! operator (`layout.operator("my_addon.run")`), and the operator names of `bpy.ops` chains
//! (`bpy.ops.my_addon.run()`), which ty only knows as members of a synthesised type.
//!
//! Go to definition takes such a name to the class that defines it: the add-on's own class, or,
//! for one of Blender's operators, its class in Blender's startup scripts (`bl_operators`) when
//! they are on the search path, and otherwise its `def` in the `bpy.ops` stubs.
//!
//! Find references gives every Name site of the operator in either idname form, the operator names
//! of its `bpy.ops` chains and the `bl_idname` that declares it, over the files of the add-on;
//! ty's own references of an add-on's class are added in `ty_ide`. A file whose source does not
//! hold the operator's name cannot name it and is skipped before any inference.

use ruff_db::files::File;
use ruff_db::parsed::{ParsedModuleRef, parsed_module};
use ruff_db::source::source_text;
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, walk_expr, walk_stmt};
use ruff_python_ast::{self as ast, Expr, Stmt};
use ruff_text_size::{Ranged, TextRange, TextSize};
use ty_blender::{OperatorIdname, folder_source_files};
use ty_python_core::ProgramFile;
use ty_python_core::definition::{Definition, DefinitionKind};

use crate::types::{StaticClassLiteral, Type};
use crate::{Db, ProgramEnvironment};

use super::classes::{operator_idname, own_binding};
use super::follow::module_by_name;
use super::index::{addon_in_program, file_facts};
use super::operator_properties::{OperatorOrigin, find_operator, idname_string_at, idname_strings};
use super::operators::operator_call_at;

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
}

/// A place that spells a Blender name: the contents of a string, or the name of a `bpy.ops` chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlenderNameSite {
    pub file: File,
    pub range: TextRange,
    pub spelling: BlenderNameSpelling,
    /// Whether this is the `bl_idname` that declares the name.
    pub declaration: bool,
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

/// The definitions of the Blender name at `offset` in `file`, with the range of the name: the
/// whole string of a Name site, the operator name of a `bpy.ops` chain. `None` when there is no
/// Blender name at `offset`; an empty list when the name is one nothing defines.
pub fn blender_definition<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    offset: TextSize,
) -> Option<(TextRange, Vec<BlenderNavigationTarget>)> {
    let module = parsed_module(db, file.python_file(db)).load(db);
    let (range, idname) = operator_name_at(db, file, &module, offset)?;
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
    let (_, idname) = operator_name_at(db, file, &module, offset)?;
    let env = ProgramEnvironment::from_file(file);
    let Some((idname, operator)) = idname.and_then(|idname| {
        let operator = find_operator(db, &env, file, &idname)?;
        Some((idname, operator))
    }) else {
        return Some(BlenderReferences::default());
    };
    let files: Vec<ProgramFile<'db>> = match addon_in_program(db, file) {
        Some(addon) => addon.files(db).collect(),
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

/// The operator name at `offset`, with its range: the idname string of a sink, the `bl_idname`
/// string of an operator class or the operator name of a `bpy.ops` chain. The idname is `None` for
/// a string Blender's lookup cannot convert.
fn operator_name_at(
    db: &dyn Db,
    file: ProgramFile<'_>,
    module: &ParsedModuleRef,
    offset: TextSize,
) -> Option<(TextRange, Option<OperatorIdname>)> {
    if let Some((string, _)) = idname_string_at(db, file, module, |candidate| {
        candidate.range().contains_inclusive(offset)
    }) {
        return Some((
            string.range(),
            OperatorIdname::from_lookup(string.value.to_str()),
        ));
    }
    if let Some((string, idname)) = bl_idname_string_at(db, file, module, offset) {
        return Some((string.range(), Some(idname)));
    }
    let (range, idname) = operator_call_at(db, file, module, offset)?;
    Some((range, Some(idname)))
}

/// The `bl_idname = "..."` string at `offset` in the body of a class, with the idname, when the
/// class is the add-on operator that idname finds.
fn bl_idname_string_at<'m>(
    db: &dyn Db,
    file: ProgramFile<'_>,
    module: &'m ParsedModuleRef,
    offset: TextSize,
) -> Option<(&'m ast::ExprStringLiteral, OperatorIdname)> {
    struct Finder<'m> {
        offset: TextSize,
        found: Option<(&'m ast::StmtClassDef, &'m ast::ExprStringLiteral)>,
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
                        && target.id == "bl_idname"
                        && let Expr::StringLiteral(string) = &*assign.value
                        && string.range().contains_inclusive(self.offset)
                    {
                        self.found = Some((class, string));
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
    let (class, string) = finder.found?;
    let idname = OperatorIdname::from_lookup(string.value.to_str())?;
    let env = ProgramEnvironment::from_file(file);
    match find_operator(db, &env, file, &idname)?.origin {
        OperatorOrigin::Addon(found) if found.name(db) == class.name.as_str() => {
            Some((string, idname))
        }
        _ => None,
    }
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
            sites.push(BlenderNameSite {
                file: file.file(db),
                range,
                spelling: BlenderNameSpelling::OpsChain,
                declaration: false,
            });
        }
    }
}

/// The `bl_idname` string that declares the operator `class`.
fn bl_idname_site<'db>(db: &'db dyn Db, class: StaticClassLiteral<'db>) -> Option<BlenderNameSite> {
    let (definition, _) = own_binding(db, class, "bl_idname")?;
    let DefinitionKind::Assignment(assignment) = definition.kind(db) else {
        return None;
    };
    let module = parsed_module(db, definition.python_file(db)).load(db);
    let string = assignment.value(&module).as_string_literal_expr()?;
    Some(string_site(definition.file(db), string, true))
}

/// The site of an idname string: its contents, in the form it is spelled in.
fn string_site(file: File, string: &ast::ExprStringLiteral, declaration: bool) -> BlenderNameSite {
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
    let package = module_by_name(db, file, "bl_operators")?;
    let folder = package.file(db).path(db).as_system_path()?.parent()?;
    folder_source_files(db, folder).iter().find_map(|source| {
        file_facts(db, ProgramFile::new(db, *source, file.program(db)))
            .classes
            .iter()
            .map(|candidate| candidate.class)
            .find(|class| operator_idname(db, *class).as_ref() == Some(idname))
    })
}

fn class_target<'db>(db: &'db dyn Db, class: StaticClassLiteral<'db>) -> BlenderNavigationTarget {
    definition_target(db, class.definition(db))
}

fn definition_target<'db>(db: &'db dyn Db, definition: Definition<'db>) -> BlenderNavigationTarget {
    let module = parsed_module(db, definition.python_file(db)).load(db);
    BlenderNavigationTarget {
        file: definition.file(db),
        focus_range: definition.focus_range(db, &module).range(),
        full_range: definition.full_range(db, &module).range(),
    }
}
