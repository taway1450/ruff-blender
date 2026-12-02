//! Editor navigation for Blender's name strings: the strings Blender reads as the name of an
//! operator (`layout.operator("my_addon.run")`), and the operator names of `bpy.ops` chains
//! (`bpy.ops.my_addon.run()`), which ty only knows as members of a synthesised type.
//!
//! Go to definition takes such a name to the class that defines it: the add-on's own class, or,
//! for one of Blender's operators, its class in Blender's startup scripts (`bl_operators`) when
//! they are on the search path, and otherwise its `def` in the `bpy.ops` stubs.

use ruff_db::files::File;
use ruff_db::parsed::parsed_module;
use ruff_text_size::{Ranged, TextRange, TextSize};
use ty_blender::{OperatorIdname, folder_source_files};
use ty_python_core::ProgramFile;
use ty_python_core::definition::Definition;

use crate::types::{StaticClassLiteral, Type};
use crate::{Db, ProgramEnvironment};

use super::classes::operator_idname;
use super::follow::module_by_name;
use super::index::file_facts;
use super::operator_properties::{OperatorOrigin, find_operator, idname_string_at};
use super::operators::operator_call_at;

/// Where a Blender name leads: the range to show (the class's name) inside the range of the whole
/// statement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlenderNavigationTarget {
    pub file: File,
    pub focus_range: TextRange,
    pub full_range: TextRange,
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
    let (range, idname) = match idname_string_at(db, file, &module, |candidate| {
        candidate.range().contains_inclusive(offset)
    }) {
        Some((string, _)) => (
            string.range(),
            OperatorIdname::from_lookup(string.value.to_str()),
        ),
        None => {
            let (range, idname) = operator_call_at(db, file, &module, offset)?;
            (range, Some(idname))
        }
    };
    let targets = idname
        .and_then(|idname| operator_definition(db, file, &idname))
        .into_iter()
        .collect();
    Some((range, targets))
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
