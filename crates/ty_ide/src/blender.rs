//! Editor navigation for Blender's name strings (`layout.operator("my_addon.run")`) and the
//! operator names of `bpy.ops` chains, which ty's own navigation sees as plain strings and members
//! of a synthesised type.

use ruff_db::files::FileRange;
use ruff_text_size::TextSize;
use ty_python_core::ProgramFile;
use ty_python_semantic::types::{BlenderNavigationTarget, blender_definition};

use crate::{Db, NavigationTarget, NavigationTargets, RangedValue};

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

fn navigation_target(target: BlenderNavigationTarget) -> NavigationTarget {
    NavigationTarget {
        file: target.file,
        focus_range: target.focus_range,
        full_range: target.full_range,
    }
}
