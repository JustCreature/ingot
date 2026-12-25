//! What the app remembers between runs: where photos go, how they are filed, and how
//! the window was set up.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use ingot_core::{DEFAULT_SENSITIVITY, DateFolders, ExtensionCase};
use serde::{Deserialize, Serialize};

use super::imports::write_atomically;

/// Missing fields load as defaults, so a file from an older version keeps working. The
/// subfolder, custom text and start number aren't here: they belong to one shoot, and
/// carrying them over would file the next one under the wrong name.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub destination: String,
    pub second_copy: String,
    pub organize: usize,
    pub date_format: String,
    pub rename: bool,
    pub template: String,
    pub extensions: SavedCase,
    pub gdrive: bool,
    pub only_new: bool,
    pub thumbnail_size: f32,
    pub auto_advance: bool,
    pub sensitivity: f32,
    pub export_folder: String,
    pub export_long_edge: Option<usize>,
    pub export_quality: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SavedCase {
    AsIs,
    Lower,
    Upper,
}

impl From<ExtensionCase> for SavedCase {
    fn from(case: ExtensionCase) -> Self {
        match case {
            ExtensionCase::AsIs => SavedCase::AsIs,
            ExtensionCase::Lower => SavedCase::Lower,
            ExtensionCase::Upper => SavedCase::Upper,
        }
    }
}

impl From<SavedCase> for ExtensionCase {
    fn from(case: SavedCase) -> Self {
        match case {
            SavedCase::AsIs => ExtensionCase::AsIs,
            SavedCase::Lower => ExtensionCase::Lower,
            SavedCase::Upper => ExtensionCase::Upper,
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            destination: String::new(),
            second_copy: String::new(),
            organize: 0,
            date_format: DateFolders::YEAR_DATE.to_string(),
            rename: false,
            template: "{custom}-{seq:4}".to_string(),
            extensions: SavedCase::AsIs,
            gdrive: false,
            only_new: true,
            thumbnail_size: 190.0,
            auto_advance: true,
            sensitivity: DEFAULT_SENSITIVITY,
            export_folder: dirs::picture_dir()
                .map(|dir| dir.join("Ingot Exports").display().to_string())
                .unwrap_or_default(),
            export_long_edge: None,
            export_quality: 92,
        }
    }
}

impl Settings {
    /// A missing or damaged file means defaults: preferences must never stop the app.
    pub fn load(path: &Path) -> Self {
        let mut settings: Settings = fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        // Values that index or size something, in case the file was edited by hand.
        settings.organize = settings.organize.min(2);
        settings.thumbnail_size = finite_or(settings.thumbnail_size, 190.0).clamp(110.0, 420.0);
        settings.sensitivity =
            finite_or(settings.sensitivity, DEFAULT_SENSITIVITY).clamp(0.0, 100.0);
        settings.export_quality = settings.export_quality.clamp(1, 100);
        settings
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        write_atomically(path, &serde_json::to_string_pretty(self)?)
    }
}

fn finite_or(value: f32, fallback: f32) -> f32 {
    if value.is_finite() { value } else { fallback }
}

/// A folder as typed or chosen: `~` means the home folder, and anything else has to be
/// a full path. A relative one would land wherever the app happened to start.
pub fn typed_folder(text: &str, home: Option<&Path>) -> Result<PathBuf, String> {
    let text = text.trim();
    let path = match (text.strip_prefix('~'), home) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => {
            home.join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(text),
    };
    if path.is_absolute() {
        Ok(path)
    } else {
        Err(format!(
            "\"{text}\" isn't a full folder path. Use Choose…, or start it with / or ~."
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_survive_a_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("deep/settings.json");
        let settings = Settings {
            destination: "/Volumes/Photos".into(),
            organize: 2,
            extensions: SavedCase::Lower,
            export_long_edge: Some(2048),
            ..Default::default()
        };
        settings.save(&path).unwrap();
        assert_eq!(Settings::load(&path), settings);
    }

    #[test]
    fn a_missing_damaged_or_older_file_still_opens() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        assert_eq!(Settings::load(&path), Settings::default());
        fs::write(&path, "{ nope").unwrap();
        assert_eq!(Settings::load(&path), Settings::default());
        fs::write(&path, r#"{"destination": "/a", "organize": 77}"#).unwrap();
        let loaded = Settings::load(&path);
        assert_eq!(loaded.destination, "/a");
        assert_eq!(loaded.organize, 2);
        assert!(loaded.auto_advance);
    }

    #[test]
    fn typed_folders_expand_home_and_refuse_relative_paths() {
        let home = Some(Path::new("/Users/anna"));
        let folder = |text| typed_folder(text, home);
        assert_eq!(folder("~/Photos").unwrap(), Path::new("/Users/anna/Photos"));
        assert_eq!(folder(" /Volumes/A ").unwrap(), Path::new("/Volumes/A"));
        assert_eq!(folder("~").unwrap(), Path::new("/Users/anna"));
        assert!(folder("Photos").is_err());
        assert!(folder("~bob/Photos").is_err());
    }
}
