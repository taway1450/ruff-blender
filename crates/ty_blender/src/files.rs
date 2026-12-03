//! The Python files of an add-on.

use ruff_db::Db;
use ruff_db::files::{File, directory_listing, system_path_to_file};
use ruff_db::system::SystemPath;

use crate::build_paths::BuildPaths;
use crate::discovery::{Addon, existing_file, folder_addon};
use crate::metadata::manifest;

/// The `.py` files of `addon`, in a fixed order: the files of a folder by name, then its sub-folders by
/// name.
///
/// The add-on root is walked as a folder tree rather than by following imports, because some files are
/// never imported (scripts, checks) and an add-on may load modules dynamically. The walk skips
/// `__pycache__` and dot-folders and stops at nested add-on roots (a folder with a manifest or a
/// `bl_info` package), whose files belong to the nested add-on. Roots listed in a `[tool.blender]`
/// table are not looked for. A single-file add-on is just its file.
///
/// These are the files that belong to the add-on, for navigation and renaming. What the add-on does
/// in Blender comes from [`addon_shipped_files`].
///
/// Not cached here: the caller caches what it derives from the files per add-on. Every read goes through
/// the db, so a caller's query is invalidated when a file or folder of the add-on is added or removed.
pub fn addon_source_files(db: &dyn Db, addon: &Addon) -> Vec<File> {
    addon_files(db, addon, &BuildPaths::All)
}

/// The `.py` files of `addon` that its build ships, in the order of [`addon_source_files`]: for an
/// extension, those its manifest's `[build]` table does not leave out (a check script, a test, a
/// build script next to its code), for a Legacy add-on all of them. Blender never imports the
/// others, so they are not part of what the add-on does: its registrations, classes and operators.
pub fn addon_shipped_files(db: &dyn Db, addon: &Addon) -> Vec<File> {
    let build = addon
        .manifest_file(db)
        .map(|file| manifest(db, file).build.clone())
        .unwrap_or_default();
    addon_files(db, addon, &build)
}

fn addon_files(db: &dyn Db, addon: &Addon, build: &BuildPaths) -> Vec<File> {
    let mut files = Vec::new();
    if addon.kind.is_module() {
        files.extend(existing_file(db, &addon.root));
    } else {
        collect_folder(db, &addon.root, "", build, &mut files);
    }
    files
}

/// The `.py` files directly in `folder`, by name: the files that share a folder with a file in no
/// add-on, such as Blender's own `bl_ui` modules.
pub fn folder_source_files(db: &dyn Db, folder: &SystemPath) -> Vec<File> {
    let Ok(listing) = directory_listing(db, folder) else {
        return Vec::new();
    };
    listing
        .iter()
        .filter(|(name, _)| listing.entry_is_file(db, folder, name))
        .map(|(name, _)| folder.join(name))
        .filter(|path| path.extension() == Some("py"))
        .filter_map(|path| system_path_to_file(db, path).ok())
        .collect()
}

/// The `.py` files of `folder`, which is at `relative` (forward slashes, empty for the add-on's root)
/// in the add-on, that `build` ships.
fn collect_folder(
    db: &dyn Db,
    folder: &SystemPath,
    relative: &str,
    build: &BuildPaths,
    files: &mut Vec<File>,
) {
    let Ok(listing) = directory_listing(db, folder) else {
        return;
    };
    let path_in_addon = |name: &str| {
        if relative.is_empty() {
            name.to_string()
        } else {
            format!("{relative}/{name}")
        }
    };
    let mut sub_folders = Vec::new();
    for (name, _) in listing.iter() {
        if listing.entry_is_file(db, folder, name) {
            let path = folder.join(name);
            if path.extension() == Some("py")
                && build.ships_file(&path_in_addon(name))
                && let Ok(file) = system_path_to_file(db, path)
            {
                files.push(file);
            }
        } else if !name.starts_with('.')
            && name != "__pycache__"
            && listing.entry_is_directory(db, folder, name)
            && build.enters_folder(&path_in_addon(name))
        {
            sub_folders.push((folder.join(name), path_in_addon(name)));
        }
    }
    for (sub_folder, sub_relative) in sub_folders {
        if folder_addon(db, &sub_folder).is_none() {
            collect_folder(db, &sub_folder, &sub_relative, build, files);
        }
    }
}
