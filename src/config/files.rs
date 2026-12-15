//! The files the config is read from: `config.toml`, and `config.local.toml` beside it, read over it.
//!
//! A `config.toml` kept in git (a dotfiles repository) cannot leave a part of itself out, and some
//! settings belong to one machine alone: the other machines it reaches (`[machines]`), a theme for
//! its screen. Those go in `config.local.toml`, which taw never makes and never needs: it reads
//! `config.toml`, then the local file over it. A table in both is merged key by key, at any depth,
//! so the local file holds only what differs; any other value in it (a word, a number, a list) takes
//! the place of the one in `config.toml` whole.

use std::path::{Path, PathBuf};

use crate::paths::{LOCAL_CONFIG_NAME, Paths};

/// The config files in the order they are read: `config.toml`, then `config.local.toml` over it.
pub fn in_order(paths: &Paths) -> [PathBuf; 2] {
    [paths.config_file.clone(), paths.local_config_file()]
}

/// `over` read over `base`: a table in both is merged key by key, at any depth; any other value of
/// `over` (a word, a number, a list, or a table where `base` has none) takes the place of what `base`
/// had under its key.
pub fn merge(base: &mut toml::Table, over: toml::Table) {
    for (key, value) in over {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(mine)), toml::Value::Table(theirs)) => merge(mine, theirs),
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

/// Whether anything is at `path`, a link whose file is gone included: the local file is there for
/// the readers as soon as something is.
pub fn is_there(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// A path as a person is told it: with `~` for their home folder.
pub fn word(path: &Path) -> String {
    match dirs::home_dir() {
        Some(home) => crate::session::naming::tilde(path, &home),
        None => path.display().to_string(),
    }
}

/// The config as a person is told where it is: `config.toml` in [`word`]'s form, and when
/// `config.local.toml` is there as well, `and config.local.toml` after it (the two are in one folder).
pub fn words(paths: &Paths) -> String {
    and_the_local_file(word(&paths.config_file), paths)
}

/// [`words`] with the whole path of `config.toml`, as taw's warnings name it.
pub fn shown(paths: &Paths) -> String {
    and_the_local_file(paths.config_file.display().to_string(), paths)
}

fn and_the_local_file(shared: String, paths: &Paths) -> String {
    if is_there(&paths.local_config_file()) {
        format!("{shared} and {LOCAL_CONFIG_NAME}")
    } else {
        shared
    }
}

/// Why a config file a strict reader needs could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unread {
    /// A link to a file that is not there, as stow leaves one when the dotfiles move; with what
    /// reading it said.
    Gone(String),
    /// It could not be read: why.
    Failed(String),
}

/// One config file for a reader that must know it read the whole config (`taw sandbox`, the
/// machines): its text, byte order marks dealt with, or `None` when nothing is at `path`. A link
/// whose file is gone, and a file that cannot be read, are refused: they are a config taw cannot
/// read, not no config.
pub fn read_strict(path: &Path) -> Result<Option<String>, Unread> {
    match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(Unread::Failed(err.to_string())),
        Ok(_) => {}
    }
    match std::fs::read_to_string(path) {
        Ok(raw) => Ok(Some(super::normalize_utf8_bom(&raw))),
        Err(err)
            if std::fs::metadata(path)
                .is_err_and(|gone| gone.kind() == std::io::ErrorKind::NotFound) =>
        {
            Err(Unread::Gone(err.to_string()))
        }
        Err(err) => Err(Unread::Failed(err.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(text: &str) -> toml::Table {
        toml::from_str(text).unwrap()
    }

    fn merged(base: &str, over: &str) -> toml::Table {
        let mut base = table(base);
        merge(&mut base, table(over));
        base
    }

    /// A table in both files is merged key by key: the local file says only what differs, and what it
    /// does not say stays as `config.toml` has it.
    #[test]
    fn a_table_in_both_files_is_merged_key_by_key() {
        let got = merged(
            "[ui]\ndepth = \"agents\"\nlayout = \"flat\"\n[theme]\nname = \"nord\"\n",
            "[ui]\ndepth = \"all\"\n",
        );
        assert_eq!(
            got,
            table("[ui]\ndepth = \"all\"\nlayout = \"flat\"\n[theme]\nname = \"nord\"\n")
        );
    }

    /// The merge goes as deep as the tables do: a machine's own table takes the local file's `taw`
    /// beside the `ssh` that `config.toml` gave it.
    #[test]
    fn tables_inside_tables_are_merged_too() {
        let got = merged(
            "[machines]\npi = \"pi\"\n[machines.studio]\nssh = \"studio.local\"\n",
            "[machines.studio]\ntaw = \"~/bin/taw\"\n[machines]\nden = \"den\"\n",
        );
        assert_eq!(
            got,
            table(
                "[machines]\npi = \"pi\"\nden = \"den\"\n\
                 [machines.studio]\nssh = \"studio.local\"\ntaw = \"~/bin/taw\"\n"
            )
        );
    }

    /// A word, a number and a list in the local file take the place of `config.toml`'s whole: a list is
    /// not added to, and a value that is a table in one file and not in the other is the local file's.
    #[test]
    fn any_other_value_of_the_local_file_takes_the_place_of_the_shared_one() {
        let got = merged(
            "[sessions]\nproject_dirs = [\"~/a\", \"~/b\"]\n[ui]\nsidebar_width = 30\n\
             [machines]\npi = \"pi\"\n",
            "[sessions]\nproject_dirs = [\"~/c\"]\n[ui]\nsidebar_width = 40\n\
             [machines.pi]\nssh = \"pi.lan\"\n",
        );
        assert_eq!(
            got,
            table(
                "[sessions]\nproject_dirs = [\"~/c\"]\n[ui]\nsidebar_width = 40\n\
                 [machines.pi]\nssh = \"pi.lan\"\n"
            )
        );
        // And the other way round: a value where `config.toml` had a table.
        let got = merged("[machines.pi]\nssh = \"pi\"\n", "machines = \"none\"\n");
        assert_eq!(got, table("machines = \"none\"\n"));
    }

    /// The local file sits beside `config.toml`, in whatever folder that is.
    #[test]
    fn the_files_are_read_config_toml_first_then_the_local_file_beside_it() {
        let paths = Paths::rooted_at("/c/fg".into(), "/s/t".into());
        assert_eq!(
            in_order(&paths),
            [
                PathBuf::from("/c/fg/config.toml"),
                PathBuf::from("/c/fg/config.local.toml")
            ]
        );
    }

    /// The config is named as one file while there is no local file, and as both once there is one,
    /// a link whose file is gone included.
    #[test]
    fn the_config_is_named_as_both_files_once_the_local_file_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::rooted_at(dir.path().to_path_buf(), dir.path().join("state"));
        let shared = word(&dir.path().join("config.toml"));
        assert_eq!(words(&paths), shared);
        std::os::unix::fs::symlink(dir.path().join("gone"), paths.local_config_file()).unwrap();
        assert_eq!(words(&paths), format!("{shared} and config.local.toml"));
    }

    /// Nothing at the path is no file; a link whose file is gone and a folder are files taw cannot read.
    #[test]
    fn a_strict_read_tells_no_file_from_one_it_cannot_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.local.toml");
        assert_eq!(read_strict(&path), Ok(None));
        std::fs::write(&path, "\u{feff}[ui]\n").unwrap();
        assert_eq!(read_strict(&path), Ok(Some("[ui]\n".to_string())));
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(dir.path().join("moved"), &path).unwrap();
        assert!(
            matches!(read_strict(&path), Err(Unread::Gone(_))),
            "{:?}",
            read_strict(&path)
        );
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(
            matches!(read_strict(&path), Err(Unread::Failed(_))),
            "{:?}",
            read_strict(&path)
        );
    }
}
