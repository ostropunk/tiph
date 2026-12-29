//! A program's settings file, in TOML: only what the user chose is in it.

use std::path::Path;

/// The settings in the file; none if there is no file yet.
pub fn read(file: &Path) -> Result<toml::Table, String> {
    match std::fs::read_to_string(file) {
        Ok(text) => text.parse().map_err(|e: toml::de::Error| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(toml::Table::new()),
        Err(e) => Err(e.to_string()),
    }
}

/// Lets `edit` change some settings, and saves them with the others in the file. If the file can't be read,
/// perhaps because of a typing mistake in it, this gives an error and leaves the file alone: writing it anew
/// would lose everything in it.
pub fn change(file: &Path, edit: impl FnOnce(&mut toml::Table)) -> Result<(), String> {
    let mut settings = read(file)?;
    edit(&mut settings);
    if let Some(folder) = file.parent() {
        crate::fsx::make_folder(folder).map_err(|e| e.to_string())?;
    }
    crate::fsx::write_atomic(file, settings.to_string().as_bytes()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mistake_in_the_file_costs_nothing() {
        let temp_dir = crate::testing::TempDir::new("settings");
        let (file, linked_file) =
            (temp_dir.path().join("config/settings.toml"), temp_dir.path().join("mine.toml"));
        let edit = |settings: &mut toml::Table| drop(settings.insert("tab".into(), "all".into()));
        change(&file, edit).unwrap();
        assert_eq!(read(&file).unwrap().len(), 1);
        let broken_text = "language = \"sv\"\nshare-command = [\"a\"\n";
        std::fs::write(&file, broken_text).unwrap();
        assert!(change(&file, edit).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), broken_text);
        // If the file is a link, for example into the user's dotfiles, it stays a link.
        std::fs::write(&linked_file, "language = \"sv\"\n").unwrap();
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(&linked_file, &file).unwrap();
        change(&file, edit).unwrap();
        assert!(file.is_symlink());
        assert_eq!(read(&linked_file).unwrap().len(), 2);
        // If the file that the link leads to is gone (its disk is unplugged), the link is left as it is.
        std::fs::remove_file(&linked_file).unwrap();
        assert!(change(&file, edit).is_err());
        assert!(file.is_symlink() && !linked_file.exists());
    }
}
