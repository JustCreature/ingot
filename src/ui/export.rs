//! Exporting finished JPEGs: what the export window holds, and the work for one photo.
//! No drawing happens here.

use std::path::{Path, PathBuf};

use ingot_core::{CardPermit, ExportOptions, encode_export, preview, write_new_file};
use ingot_develop::{DevelopParams, orient_exif};

use super::settings::Settings;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportScope {
    /// The photo on screen.
    Current,
    Selected,
    Picks,
    Shown,
}

/// The export window's choices.
#[derive(Clone, Debug)]
pub struct ExportForm {
    pub scope: ExportScope,
    pub folder: String,
    pub long_edge: Option<usize>,
    pub quality: i32,
    pub error: Option<String>,
}

/// Sizes offered, by long edge.
pub const SIZES: [(Option<usize>, &str); 4] = [
    (None, "Full size"),
    (Some(4096), "4096 px"),
    (Some(2048), "2048 px, for the web"),
    (Some(1080), "1080 px, for social media"),
];

impl ExportForm {
    pub fn new(settings: &Settings, scope: ExportScope) -> Self {
        ExportForm {
            scope,
            folder: settings.export_folder.clone(),
            long_edge: settings.export_long_edge,
            quality: settings.export_quality,
            error: None,
        }
    }

    pub fn options(&self) -> ExportOptions {
        ExportOptions {
            long_edge: self.long_edge,
            quality: self.quality,
        }
    }
}

/// One photo to export, with everything the work needs so it can run on its own.
#[derive(Clone, Debug)]
pub struct ExportItem {
    pub name: String,
    pub raw: Option<PathBuf>,
    pub jpeg: Option<PathBuf>,
    pub params: DevelopParams,
}

/// Develops a RAW with its settings, or takes a JPEG as it is, and saves the result as a
/// new file. `card` waits for a turn on the card and is held only for the read.
pub fn export_photo(
    item: &ExportItem,
    folder: &Path,
    options: ExportOptions,
    card: impl FnOnce() -> CardPermit,
) -> Result<PathBuf, String> {
    let fail = |err: &dyn std::fmt::Display| format!("{}: {err}", item.name);
    let (image, original) = if let Some(raw) = &item.raw {
        let sensor = {
            let _turn = card();
            ingot_develop::load_sensor(raw).map_err(|err| fail(&err))?
        };
        let image = ingot_develop::develop(sensor, &item.params).map_err(|err| fail(&err))?;
        (image, raw)
    } else if let Some(jpeg) = &item.jpeg {
        let bytes = {
            let _turn = card();
            std::fs::read(jpeg).map_err(|err| fail(&err))?
        };
        let image = preview::decompress(&bytes, usize::MAX).map_err(|err| fail(&err))?;
        let orientation = ingot_core::read_orientation(jpeg).unwrap_or(1);
        (
            orient_exif(image.pixels, image.width, image.height, orientation),
            jpeg,
        )
    } else {
        return Err(fail(&"there is no file to export"));
    };

    let bytes = encode_export(
        turbojpeg::Image {
            pixels: image.rgb,
            width: image.width,
            pitch: image.width * 3,
            height: image.height,
            format: turbojpeg::PixelFormat::RGB,
        },
        original,
        options,
    )
    .map_err(|err| fail(&err))?;
    let stem = original.file_stem().unwrap_or(original.as_os_str());
    let mut name = stem.to_os_string();
    name.push(".jpg");
    write_new_file(folder, &name, &bytes).map_err(|err| fail(&err))
}

#[cfg(test)]
mod tests {
    use ingot_core::CardGate;

    use super::*;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("crates/ingot_core/testdata/test_exif_read")
            .join(name)
    }

    fn export(item: &ExportItem, folder: &Path) -> Result<PathBuf, String> {
        let gate = CardGate::new(1);
        let options = ExportOptions {
            long_edge: Some(600),
            quality: 90,
        };
        export_photo(item, folder, options, || gate.acquire_on_demand())
    }

    fn size(path: &Path) -> (usize, usize) {
        let image = preview::decompress(&std::fs::read(path).unwrap(), usize::MAX).unwrap();
        (image.width, image.height)
    }

    #[test]
    fn a_raw_and_a_sideways_jpeg_of_one_portrait_both_export_upright() {
        let tmp = tempfile::tempdir().unwrap();
        let item = |raw: Option<&str>, jpeg: Option<&str>| ExportItem {
            name: "IMG_1800".into(),
            raw: raw.map(fixture),
            jpeg: jpeg.map(fixture),
            params: DevelopParams::default(),
        };
        let raw = export(
            &item(Some("IMG_1800.CR2"), Some("IMG_1800.JPG")),
            tmp.path(),
        )
        .unwrap();
        let jpeg = export(&item(None, Some("IMG_1800.JPG")), tmp.path()).unwrap();
        assert_eq!(raw, tmp.path().join("IMG_1800.jpg"));
        assert_eq!(jpeg, tmp.path().join("IMG_1800-2.jpg"));
        assert_eq!(size(&raw), (400, 600));
        assert_eq!(size(&jpeg), (400, 600));
        assert_eq!(ingot_core::read_orientation(&raw), Some(1));
        assert_eq!(ingot_core::read_orientation(&jpeg), Some(1));
    }

    #[test]
    fn a_broken_file_is_reported_by_name_and_leaves_nothing_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let broken = tmp.path().join("BAD.JPG");
        std::fs::write(&broken, b"not a photo").unwrap();
        let out = tmp.path().join("out");
        let item = ExportItem {
            name: "BAD.JPG".into(),
            raw: None,
            jpeg: Some(broken),
            params: DevelopParams::default(),
        };
        assert!(export(&item, &out).unwrap_err().starts_with("BAD.JPG: "));
        assert!(!out.exists());
    }
}
