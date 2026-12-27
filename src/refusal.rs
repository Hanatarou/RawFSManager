//! The refusals every writer words alike. The texts are keys of the message
//! catalog (`lang/*.toml`), which is how they reach the user translated.

pub(crate) const FILE_OVER_FOLDER: &str = "a file cannot replace a folder";
pub(crate) const FOLDER_OVER_FILE: &str = "a folder cannot replace a file";
pub(crate) const FOLDER_OVER_FULL: &str = "a folder cannot replace a folder that is not empty";
pub(crate) const FOLDER_IMMUTABLE: &str = "the folder is marked immutable";
pub(crate) const FOLDER_APPEND_ONLY: &str = "the folder is marked append-only";
pub(crate) const FILE_IMMUTABLE: &str = "the file is marked immutable";
pub(crate) const FILE_APPEND_ONLY: &str = "the file is marked append-only";
pub(crate) const FOLDER_NOT_EMPTY: &str = "the folder is not empty";
pub(crate) const NEEDS_RECURSION: &str = "directory is not empty; use recursive deletion";

/// The refusal of a replacement between a file and a folder, if it is one.
pub(crate) fn kinds_clash(source_is_folder: bool, target_is_folder: bool) -> Option<&'static str> {
    match (source_is_folder, target_is_folder) {
        (false, true) => Some(FILE_OVER_FOLDER),
        (true, false) => Some(FOLDER_OVER_FILE),
        _ => None,
    }
}
