//! A program's settings file, in TOML: only what the user chose is in it.

use std::path::Path;

/// The settings in the file; none if there is no file yet.
pub fn read(file: &Path) -> Result<toml::Table, String> {
    match std::fs::read_to_string(file) {
        Ok(s) => s.parse().map_err(|e: toml::de::Error| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(toml::Table::new()),
        Err(e) => Err(e.to_string()),
    }
}

/// Changes settings, and leaves the others in the file. One that can't be read (a mistake typed in it,
/// say) is left as it is: writing it anew would lose all that's in it.
pub fn change(file: &Path, edit: impl FnOnce(&mut toml::Table)) -> Result<(), String> {
    let mut t = read(file)?;
    edit(&mut t);
    if let Some(dir) = file.parent() {
        crate::fsx::make_folder(dir).map_err(|e| e.to_string())?;
    }
    crate::fsx::write_atomic(file, t.to_string().as_bytes()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mistake_in_the_file_costs_nothing() {
        let d = crate::testing::TempDir::new("settings");
        let (file, target) = (d.path().join("config/settings.toml"), d.path().join("mine.toml"));
        let set = |t: &mut toml::Table| drop(t.insert("tab".into(), "all".into()));
        change(&file, set).unwrap();
        assert_eq!(read(&file).unwrap().len(), 1);
        let typed = "language = \"sv\"\nshare-command = [\"a\"\n";
        std::fs::write(&file, typed).unwrap();
        assert!(change(&file, set).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), typed);
        // A link, to the user's dotfiles say, stays one.
        std::fs::write(&target, "language = \"sv\"\n").unwrap();
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(&target, &file).unwrap();
        change(&file, set).unwrap();
        assert!(file.is_symlink());
        assert_eq!(read(&target).unwrap().len(), 2);
        // Its target gone (a disk that isn't there): the link is left as it is.
        std::fs::remove_file(&target).unwrap();
        assert!(change(&file, set).is_err());
        assert!(file.is_symlink() && !target.exists());
    }
}
