//! Editor navigation for Blender's name strings (`layout.operator("my_addon.run")`) and the
//! operator names of `bpy.ops` chains, which ty's own navigation sees as plain strings and members
//! of a synthesised type.

use ruff_db::files::FileRange;
use ruff_db::parsed::parsed_module;
use ruff_text_size::{Ranged, TextRange, TextSize};
use ty_python_core::ProgramFile;
use ty_python_semantic::SemanticModel;
use ty_python_semantic::types::{
    BlenderNavigationTarget, blender_can_rename, blender_definition, blender_references,
    blender_rename as semantic_rename,
};

use crate::goto::find_goto_target;
use crate::references::{ReferencesMode, references as symbol_references};
use crate::{Db, NavigationTarget, NavigationTargets, RangedValue, ReferenceKind, ReferenceTarget};

/// The definitions of the Blender name at `offset`, when there is one there.
pub(crate) fn goto_definition(
    db: &dyn Db,
    file: ProgramFile<'_>,
    offset: TextSize,
) -> Option<RangedValue<NavigationTargets>> {
    let (range, targets) = blender_definition(db, file, offset)?;
    Some(RangedValue {
        range: FileRange::new(file.file(db), range),
        value: NavigationTargets::unique(targets.into_iter().map(navigation_target)),
    })
}

/// The references of the Blender name at `offset`, when there is one there: its Name sites, and
/// ty's own references of the add-on class that defines it or the definition of a built-in one.
pub(crate) fn references(
    db: &dyn Db,
    file: ProgramFile<'_>,
    offset: TextSize,
    mode: ReferencesMode,
) -> Option<Vec<ReferenceTarget>> {
    let found = blender_references(db, file, offset)?;
    let declarations = !matches!(mode, ReferencesMode::ReferencesSkipDeclaration);
    let mut targets: Vec<ReferenceTarget> = found
        .sites
        .iter()
        .filter(|site| declarations || !site.declaration)
        .map(|site| {
            let kind = if site.declaration {
                ReferenceKind::Other
            } else {
                ReferenceKind::Read
            };
            ReferenceTarget::new(site.file, site.range, kind)
        })
        .collect();
    if declarations && let Some(definition) = found.definition {
        targets.push(ReferenceTarget::new(
            definition.file,
            definition.focus_range,
            ReferenceKind::Other,
        ));
    }
    if let Some(class) = found.class {
        // The class's own references are searched from its name, in every file; a document
        // highlight keeps those of the current file below.
        let class_mode = match mode {
            ReferencesMode::ReferencesSkipDeclaration => mode,
            _ => ReferencesMode::References,
        };
        targets.extend(class_references(db, file, class, class_mode));
    }
    if matches!(mode, ReferencesMode::DocumentHighlights) {
        targets.retain(|target| target.file() == file.file(db));
    }
    targets.sort_by_key(|target| (target.file(), target.range().start()));
    targets.dedup();
    Some(targets)
}

/// The range a rename of the Blender name at `offset` replaces: `None` when there is no Blender
/// name there, `Some(None)` when there is one that cannot be renamed.
pub(crate) fn can_rename(
    db: &dyn Db,
    file: ProgramFile<'_>,
    offset: TextSize,
) -> Option<Option<TextRange>> {
    blender_can_rename(db, file, offset)
}

/// The edits that rename the Blender name at `offset` to `new_name`, each with its own text (every
/// site keeps its spelling), or why the rename is refused. `None` when there is no Blender name at
/// `offset`.
pub fn blender_rename(
    db: &dyn Db,
    file: ProgramFile<'_>,
    offset: TextSize,
    new_name: &str,
) -> Option<Result<Vec<RangedValue<String>>, String>> {
    let rename = match semantic_rename(db, file, offset, new_name)? {
        Ok(rename) => rename,
        Err(message) => return Some(Err(message)),
    };
    let mut edits: Vec<RangedValue<String>> = rename
        .edits
        .into_iter()
        .map(|(file, range, text)| RangedValue {
            range: FileRange::new(file, range),
            value: text,
        })
        .collect();
    if let Some(class) = rename.class {
        edits.extend(
            class_references(db, file, class, ReferencesMode::RenameMultiFile)
                .into_iter()
                .map(|reference| RangedValue {
                    range: reference.file_range(),
                    value: new_name.to_string(),
                }),
        );
    }
    edits.sort_by_key(|edit| (edit.range.file(), edit.range.start()));
    edits.dedup_by_key(|edit| edit.range);
    Some(Ok(edits))
}

/// ty's own references of `class`, searched from its name.
fn class_references(
    db: &dyn Db,
    file: ProgramFile<'_>,
    class: BlenderNavigationTarget,
    mode: ReferencesMode,
) -> Vec<ReferenceTarget> {
    let class_file = ProgramFile::new(db, class.file, file.program(db));
    let module = parsed_module(db, class_file.python_file(db)).load(db);
    let model = SemanticModel::new(db, class_file);
    find_goto_target(&model, &module, class.focus_range.start())
        .and_then(|target| symbol_references(db, class_file, &target, mode))
        .unwrap_or_default()
}

fn navigation_target(target: BlenderNavigationTarget) -> NavigationTarget {
    NavigationTarget {
        file: target.file,
        focus_range: target.focus_range,
        full_range: target.full_range,
    }
}
