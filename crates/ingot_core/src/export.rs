//! Finished JPEGs for sharing: encoded at export quality, carrying the camera's
//! shooting details, and never written over an existing file.

use std::{
    ffi::OsStr,
    fs,
    io::{self, Cursor, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use exif::{Field, In, Tag, Value, experimental::Writer};

use crate::{
    metadata::{EXIF_HEADER_PREFIX_LEN, read_exif_header_from_path},
    preview::{PreviewError, resize},
    replicate::{candidate_name, publish_no_replace},
};

type ExportError = Box<dyn std::error::Error + Send + Sync>;

const MAX_NAME_ATTEMPTS: u32 = 10_000;

/// What an exported JPEG keeps from the original. Location is left out on purpose,
/// because exports are what people post online. Maker notes are left out because they
/// hold offsets that break when moved.
const KEPT_TAGS: [Tag; 22] = [
    Tag::Make,
    Tag::Model,
    Tag::DateTime,
    Tag::Artist,
    Tag::Copyright,
    Tag::ExposureTime,
    Tag::FNumber,
    Tag::ExposureProgram,
    Tag::PhotographicSensitivity,
    Tag::DateTimeOriginal,
    Tag::DateTimeDigitized,
    Tag::OffsetTime,
    Tag::OffsetTimeOriginal,
    Tag::OffsetTimeDigitized,
    Tag::SubSecTimeOriginal,
    Tag::ExposureBiasValue,
    Tag::MeteringMode,
    Tag::Flash,
    Tag::FocalLength,
    Tag::FocalLengthIn35mmFilm,
    Tag::LensSpecification,
    Tag::LensModel,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExportOptions {
    /// Shrinks to this many pixels on the long edge. Never enlarges.
    pub long_edge: Option<usize>,
    /// JPEG quality, 1 to 100.
    pub quality: i32,
}

impl Default for ExportOptions {
    fn default() -> Self {
        ExportOptions {
            long_edge: None,
            quality: 92,
        }
    }
}

/// Encodes an upright sRGB image, with the shooting details of `original`. An original
/// whose details can't be read still exports, without them.
pub fn encode_export(
    image: turbojpeg::Image<Vec<u8>>,
    original: &Path,
    options: ExportOptions,
) -> Result<Vec<u8>, ExportError> {
    let image = match options.long_edge {
        Some(edge) if edge > 0 && image.width.max(image.height) > edge => resize(image, edge)?,
        _ => image,
    };
    let (width, height) = (image.width, image.height);
    let jpeg = compress_for_export(image, options.quality)?;
    let details = export_exif(original, width, height)?;
    insert_exif(&jpeg, &details)
}

fn compress_for_export(
    image: turbojpeg::Image<Vec<u8>>,
    quality: i32,
) -> Result<Vec<u8>, PreviewError> {
    let mut compressor = turbojpeg::Compressor::new()?;
    compressor.set_quality(quality.clamp(1, 100))?;
    // Full color resolution. Halving it, the default, smears saturated edges.
    compressor.set_subsamp(turbojpeg::Subsamp::None)?;
    let mut out = turbojpeg::OutputBuf::new_owned();
    compressor.compress(image.as_deref(), &mut out)?;
    Ok(out.to_vec())
}

/// The EXIF block for an export: the kept tags, plus what is now true of the new file.
fn export_exif(original: &Path, width: usize, height: usize) -> Result<Vec<u8>, ExportError> {
    let source = read_exif_header_from_path(original, EXIF_HEADER_PREFIX_LEN);
    let field = |tag, value| Field {
        tag,
        ifd_num: In::PRIMARY,
        value,
    };
    let own = [
        // The pixels are already upright.
        field(Tag::Orientation, Value::Short(vec![1])),
        // 1 is sRGB.
        field(Tag::ColorSpace, Value::Short(vec![1])),
        field(Tag::PixelXDimension, Value::Long(vec![width as u32])),
        field(Tag::PixelYDimension, Value::Long(vec![height as u32])),
        field(Tag::Software, Value::Ascii(vec![b"Ingot".to_vec()])),
    ];
    let mut writer = Writer::new();
    for field in &own {
        writer.push_field(field);
    }
    if let Some(source) = &source {
        for tag in KEPT_TAGS {
            if let Some(field) = source.get_field(tag, In::PRIMARY) {
                writer.push_field(field);
            }
        }
    }
    let mut out = Cursor::new(vec![]);
    writer.write(&mut out, false)?;
    Ok(out.into_inner())
}

/// Puts an EXIF block straight after the JPEG's start marker, where readers look.
fn insert_exif(jpeg: &[u8], tiff: &[u8]) -> Result<Vec<u8>, ExportError> {
    const NAME: &[u8] = b"Exif\0\0";
    let body = jpeg
        .strip_prefix(&[0xFF, 0xD8])
        .ok_or("the encoder did not return a JPEG")?;
    // The segment length counts its own two bytes.
    let length = u16::try_from(2 + NAME.len() + tiff.len())
        .map_err(|_| "the shooting details don't fit in a JPEG header")?;
    let mut out = Vec::with_capacity(jpeg.len() + usize::from(length) + 2);
    out.extend([0xFF, 0xD8, 0xFF, 0xE1]);
    out.extend(length.to_be_bytes());
    out.extend(NAME);
    out.extend(tiff);
    out.extend(body);
    Ok(out)
}

/// Saves `bytes` as `name` in `dir`, or as `name-2`, `name-3` and so on if that is
/// taken. The file appears whole or not at all. Returns where it went.
pub fn write_new_file(dir: &Path, name: &OsStr, bytes: &[u8]) -> Result<PathBuf, ExportError> {
    fs::create_dir_all(dir)?;
    for attempt in 1..=MAX_NAME_ATTEMPTS {
        let path = dir.join(candidate_name(name, attempt));
        if path.try_exists()? {
            continue;
        }
        let mut tmp = path.clone();
        tmp.as_mut_os_string().push(".ingot-tmp");
        let written = (|| -> io::Result<bool> {
            let mut file = fs::File::create(&tmp)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            drop(file);
            publish_no_replace(&tmp, &path)
        })();
        match written {
            Ok(true) => return Ok(path),
            // Something else took the name in between.
            Ok(false) => {
                let _ = fs::remove_file(&tmp);
            }
            Err(err) => {
                let _ = fs::remove_file(&tmp);
                return Err(format!("could not write {}: {err}", path.display()).into());
            }
        }
    }
    Err(format!("no free name for {}", dir.join(name).display()).into())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiskSpace {
    /// Tells disks apart, so two folders on one disk can be recognised.
    pub device: u64,
    /// Bytes a normal user can still write.
    pub free: u64,
}

/// The disk holding `path`. The path itself doesn't have to exist yet: its nearest
/// existing parent answers for it.
pub fn disk_space(path: &Path) -> io::Result<DiskSpace> {
    let mut at = path;
    while !at.try_exists()? {
        at = at
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such disk"))?;
    }
    let stat = rustix::fs::statvfs(at)?;
    Ok(DiskSpace {
        device: fs::metadata(at)?.dev(),
        free: stat.f_bavail.saturating_mul(stat.f_frsize),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preview::decompress;

    fn image(width: usize, height: usize) -> turbojpeg::Image<Vec<u8>> {
        turbojpeg::Image {
            pixels: vec![120; width * height * 3],
            width,
            pitch: width * 3,
            height,
            format: turbojpeg::PixelFormat::RGB,
        }
    }

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata/test_exif_read")
            .join(name)
    }

    fn read_back(jpeg: &[u8]) -> exif::Exif {
        exif::Reader::new()
            .read_from_container(&mut Cursor::new(jpeg))
            .unwrap()
    }

    #[test]
    fn an_export_keeps_the_shooting_details_and_is_marked_upright() {
        for name in ["IMG_1800.CR2", "IMG_1800.JPG"] {
            let original = fixture(name);
            let jpeg = encode_export(image(60, 40), &original, ExportOptions::default()).unwrap();
            let (ours, theirs) = (
                read_back(&jpeg),
                read_exif_header_from_path(&original, EXIF_HEADER_PREFIX_LEN).unwrap(),
            );
            for tag in [
                Tag::Model,
                Tag::DateTimeOriginal,
                Tag::ExposureTime,
                Tag::FNumber,
            ] {
                let text = |exif: &exif::Exif| {
                    exif.get_field(tag, In::PRIMARY)
                        .map(|field| field.display_value().to_string())
                };
                assert!(text(&ours).is_some(), "{name} {tag}");
                assert_eq!(text(&ours), text(&theirs), "{name} {tag}");
            }
            // The original is stored sideways; the export's pixels are upright.
            let orientation = |exif: &exif::Exif| {
                exif.get_field(Tag::Orientation, In::PRIMARY)
                    .and_then(|field| field.value.get_uint(0))
            };
            assert_ne!(orientation(&theirs), Some(1));
            assert_eq!(orientation(&ours), Some(1));
            assert_eq!(
                ours.get_field(Tag::PixelXDimension, In::PRIMARY)
                    .and_then(|field| field.value.get_uint(0)),
                Some(60)
            );
            let decoded = decompress(&jpeg, usize::MAX).unwrap();
            assert_eq!((decoded.width, decoded.height), (60, 40));
        }
    }

    #[test]
    fn an_export_never_carries_a_location() {
        assert!(
            !KEPT_TAGS
                .iter()
                .any(|tag| tag.context() == exif::Context::Gps)
        );
    }

    #[test]
    fn an_original_without_details_still_exports() {
        let tmp = tempfile::tempdir().unwrap();
        let original = tmp.path().join("plain.jpg");
        fs::write(&original, b"no exif here").unwrap();
        let jpeg = encode_export(image(20, 10), &original, ExportOptions::default()).unwrap();
        assert!(decompress(&jpeg, usize::MAX).is_ok());
    }

    #[test]
    fn a_long_edge_shrinks_but_never_enlarges() {
        let size = |edge| {
            let options = ExportOptions {
                long_edge: Some(edge),
                quality: 90,
            };
            let jpeg = encode_export(image(600, 400), &fixture("IMG_1800.JPG"), options).unwrap();
            let decoded = decompress(&jpeg, usize::MAX).unwrap();
            (decoded.width, decoded.height)
        };
        assert_eq!(size(300), (300, 200));
        assert_eq!(size(5000), (600, 400));
    }

    #[test]
    fn a_taken_name_gets_a_number_and_the_old_file_stays() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("new folder");
        let name = OsStr::new("a.jpg");
        let first = write_new_file(&dir, name, b"one").unwrap();
        let second = write_new_file(&dir, name, b"two").unwrap();
        assert_eq!(first, dir.join("a.jpg"));
        assert_eq!(second, dir.join("a-2.jpg"));
        assert_eq!(fs::read(first).unwrap(), b"one");
        assert_eq!(fs::read(second).unwrap(), b"two");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    }

    #[test]
    fn disk_space_answers_for_a_folder_that_does_not_exist_yet() {
        let tmp = tempfile::tempdir().unwrap();
        let there = disk_space(tmp.path()).unwrap();
        let not_yet = disk_space(&tmp.path().join("not/made/yet")).unwrap();
        assert!(not_yet.free > 0);
        assert_eq!(there.device, not_yet.device);
    }
}
