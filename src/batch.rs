use image::{
    DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits,
    codecs::{png::PngDecoder, webp::WebPDecoder},
    metadata::Orientation,
};
use rayon::prelude::*;
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, BufReader, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

use super::webp_encoding::{self, Encoding, Mode, Quality};

pub(super) struct Batch {
    pub(super) files: Vec<PathBuf>,
    pub(super) output_dir: PathBuf,
    pub(super) in_place: bool,
    pub(super) min_size_bytes: u64,
    pub(super) perceptual_quality: Quality,
}

pub(super) enum FileResult {
    Processed {
        output: PathBuf,
        mode: Mode,
        original_bytes: u64,
        output_bytes: u64,
    },
    Skipped {
        reason: String,
    },
    Failed {
        reason: String,
    },
}

pub(super) struct Entry {
    pub(super) path: PathBuf,
    pub(super) bytes: u64,
    pub(super) result: Option<FileResult>,
}

pub(super) fn scan_paths(paths: Vec<PathBuf>) -> (Vec<Entry>, usize) {
    let mut pending: Vec<_> = paths.into_iter().map(|path| (path, true)).collect();
    let mut entries = Vec::new();
    let mut inaccessible = 0;
    while let Some((path, explicitly_selected)) = pending.pop() {
        let metadata = if explicitly_selected {
            fs::metadata(&path)
        } else {
            fs::symlink_metadata(&path)
        };
        match metadata {
            Ok(metadata) if metadata.is_dir() => match fs::read_dir(path) {
                Ok(children) => {
                    for child in children {
                        match child {
                            Ok(child) => pending.push((child.path(), false)),
                            Err(_) => inaccessible += 1,
                        }
                    }
                }
                Err(_) => inaccessible += 1,
            },
            Ok(metadata)
                if metadata.is_file() && (explicitly_selected || image_extension(&path)) =>
            {
                entries.push(Entry {
                    path,
                    bytes: metadata.len(),
                    result: None,
                });
            }
            Err(_) => inaccessible += 1,
            _ => {}
        }
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    (entries, inaccessible)
}

fn image_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|suffix| suffix.to_str())
        .is_some_and(|suffix| {
            matches!(
                suffix.to_ascii_lowercase().as_str(),
                "png"
                    | "apng"
                    | "jpg"
                    | "jpeg"
                    | "jfif"
                    | "webp"
                    | "gif"
                    | "bmp"
                    | "dib"
                    | "tif"
                    | "tiff"
                    | "avif"
                    | "heic"
                    | "heif"
                    | "ico"
                    | "icns"
                    | "jp2"
                    | "j2k"
                    | "jxl"
                    | "psd"
                    | "tga"
                    | "ppm"
                    | "pgm"
                    | "pbm"
                    | "pnm"
                    | "pcx"
                    | "dds"
                    | "qoi"
            )
        })
}

pub(super) fn compress_batch(batch: &Batch) -> Vec<FileResult> {
    if !batch.in_place
        && let Err(error) = fs::create_dir_all(&batch.output_dir)
    {
        return batch
            .files
            .iter()
            .map(|_| FileResult::Failed {
                reason: format!("无法创建输出目录：{error}"),
            })
            .collect();
    }

    let conflicts = if batch.in_place {
        in_place_conflicts(&batch.files)
    } else {
        HashSet::new()
    };
    batch
        .files
        .par_iter()
        .map(|source| {
            if conflicts.contains(source) {
                return FileResult::Skipped {
                    reason: "原地输出与队列中的图片重名".into(),
                };
            }
            compress_file(source, batch)
        })
        .collect()
}

fn in_place_conflicts(files: &[PathBuf]) -> HashSet<&PathBuf> {
    let mut targets = HashMap::<_, Vec<_>>::new();
    for source in files
        .iter()
        .filter(|path| skip_reason_by_name(path).is_none())
    {
        let target = in_place_target(source);
        let parent = target.parent().expect("image has a file name");
        let directory = parent
            .canonicalize()
            .unwrap_or_else(|_| parent.to_path_buf());
        // Common macOS volumes treat names that differ only by case as the same file.
        let file_name = target
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        targets
            .entry((directory, file_name))
            .or_default()
            .push(source);
    }
    targets
        .into_values()
        .filter(|sources| sources.len() > 1)
        .flatten()
        .collect()
}

fn skip_reason_by_name(source: &Path) -> Option<&'static str> {
    if source
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("gif"))
    {
        Some("GIF 图片")
    } else if source.file_name().is_some_and(|name| {
        name.to_string_lossy()
            .to_ascii_lowercase()
            .ends_with(".9.png")
    }) {
        Some("Android .9.png")
    } else {
        None
    }
}

fn compress_file(source: &Path, batch: &Batch) -> FileResult {
    if let Some(reason) = skip_reason_by_name(source) {
        return FileResult::Skipped {
            reason: reason.into(),
        };
    }

    let original_bytes = match fs::metadata(source) {
        Ok(metadata) => metadata.len(),
        Err(error) => {
            return FileResult::Failed {
                reason: format!("无法读取文件：{error}"),
            };
        }
    };
    if original_bytes < batch.min_size_bytes {
        return FileResult::Skipped {
            reason: "低于大小阈值".into(),
        };
    }

    let in_place_output = batch.in_place.then(|| in_place_target(source));
    let renamed_in_place = in_place_output
        .as_deref()
        .filter(|&target| target != source);
    if renamed_in_place.is_some_and(|target| target.symlink_metadata().is_ok()) {
        return skip_existing_webp();
    }

    let reader = match ImageReader::open(source).and_then(ImageReader::with_guessed_format) {
        Ok(reader) => reader,
        Err(error) => {
            return FileResult::Failed {
                reason: format!("无法读取图片：{error}"),
            };
        }
    };
    let format = reader.format();
    if format == Some(ImageFormat::Gif) {
        return FileResult::Skipped {
            reason: "GIF 图片".into(),
        };
    }

    let (image, profile) = match decode_image(reader, batch.in_place) {
        Ok(Some(result)) => result,
        Ok(None) => {
            return FileResult::Skipped {
                reason: "原地覆盖已跳过动图".into(),
            };
        }
        Err(error) => return FileResult::Failed { reason: error },
    };
    let original_size = (format == Some(ImageFormat::WebP)).then_some(original_bytes);
    let Encoding { data, mode } = match webp_encoding::compress(
        image,
        profile.as_deref(),
        batch.perceptual_quality,
        original_size,
    ) {
        Ok(result) => result,
        Err(error) => return FileResult::Failed { reason: error },
    };
    if original_size.is_some_and(|size| data.len() as u64 >= size) {
        return FileResult::Skipped {
            reason: "压缩后体积未减小".into(),
        };
    }

    let output = if batch.in_place {
        write_in_place(source, &data)
    } else {
        write_to_directory(&batch.output_dir, source, &data)
    };
    let output = match output {
        Ok(path) => path,
        Err(error)
            if renamed_in_place.is_some() && error.kind() == io::ErrorKind::AlreadyExists =>
        {
            return skip_existing_webp();
        }
        Err(error) => {
            return FileResult::Failed {
                reason: format!("写入 WebP 失败：{error}"),
            };
        }
    };

    FileResult::Processed {
        output,
        mode,
        original_bytes,
        output_bytes: data.len() as u64,
    }
}

fn skip_existing_webp() -> FileResult {
    FileResult::Skipped {
        reason: "原目录已有同名 WebP".into(),
    }
}

type DecodedImage = (DynamicImage, Option<Vec<u8>>);

fn decode_image(
    reader: ImageReader<BufReader<File>>,
    in_place: bool,
) -> Result<Option<DecodedImage>, String> {
    let decoder_error = |error| format!("无法创建图片解码器：{error}");
    if in_place {
        match reader.format() {
            Some(ImageFormat::WebP) => {
                let mut decoder = WebPDecoder::new(reader.into_inner()).map_err(decoder_error)?;
                if decoder.has_animation() {
                    return Ok(None);
                }
                decoder
                    .set_limits(Limits::default())
                    .map_err(decoder_error)?;
                return decode_pixels(decoder).map(Some);
            }
            Some(ImageFormat::Png) => {
                let decoder = PngDecoder::with_limits(reader.into_inner(), Limits::default())
                    .map_err(decoder_error)?;
                if decoder.is_apng().map_err(decoder_error)? {
                    return Ok(None);
                }
                return decode_pixels(decoder).map(Some);
            }
            _ => {}
        }
    }
    let decoder = reader.into_decoder().map_err(decoder_error)?;
    decode_pixels(decoder).map(Some)
}

fn decode_pixels(mut decoder: impl ImageDecoder) -> Result<DecodedImage, String> {
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let profile = decoder
        .icc_profile()
        .ok()
        .flatten()
        .filter(|profile| profile.get(16..20) == Some(b"RGB "));
    let mut image =
        DynamicImage::from_decoder(decoder).map_err(|error| format!("无法解码图片：{error}"))?;
    image.apply_orientation(orientation);

    Ok((image, profile))
}

fn write_to_directory(directory: &Path, source: &Path, data: &[u8]) -> io::Result<PathBuf> {
    let stem = source.file_stem().unwrap_or_default();
    let mut temporary = write_temp_file(directory, data)?;
    for index in 1.. {
        let mut name = stem.to_os_string();
        if index > 1 {
            name.push(format!("-{index}"));
        }
        name.push(".webp");
        let target = directory.join(name);
        match temporary.persist_noclobber(&target) {
            Ok(_) => return Ok(target),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                temporary = error.file;
            }
            Err(error) => return Err(error.error),
        }
    }
    unreachable!("output suffixes are unbounded")
}

fn in_place_target(source: &Path) -> PathBuf {
    if source
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("webp"))
    {
        source.to_path_buf()
    } else {
        source.with_extension("webp")
    }
}

fn write_in_place(source: &Path, data: &[u8]) -> io::Result<PathBuf> {
    let target = in_place_target(source);
    let directory = target.parent().expect("image has a file name");
    let temporary = write_temp_file(directory, data)?;
    temporary
        .as_file()
        .set_permissions(source.metadata()?.permissions())?;
    if target == source {
        temporary.persist(&target).map_err(|error| error.error)?;
    } else {
        temporary
            .persist_noclobber(&target)
            .map_err(|error| error.error)?;
        fs::remove_file(source)?;
    }
    Ok(target)
}

fn write_temp_file(directory: &Path, data: &[u8]) -> io::Result<NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o666));
    }
    let mut file = builder.tempfile_in(directory)?;
    file.write_all(data)?;
    file.as_file().sync_all()?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DEFAULT_MIN_SIZE_KB;

    #[test]
    fn in_place_skips_gifs_and_files_below_the_default_threshold() {
        let directory = tempfile::tempdir().unwrap();
        let gif = directory.path().join("image.GIF");
        let renamed_gif = directory.path().join("renamed.png");
        let below = directory.path().join("small.png");
        let at_threshold = directory.path().join("image.png");
        let image = DynamicImage::new_rgb8(17, 15);
        image.save_with_format(&gif, ImageFormat::Gif).unwrap();
        image
            .save_with_format(&renamed_gif, ImageFormat::Gif)
            .unwrap();
        image.save(&below).unwrap();
        image.save(&at_threshold).unwrap();
        let min_size_bytes = DEFAULT_MIN_SIZE_KB * 1024;
        for (path, size) in [
            (&renamed_gif, min_size_bytes),
            (&below, min_size_bytes - 1),
            (&at_threshold, min_size_bytes),
        ] {
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_len(size)
                .unwrap();
        }

        let results = compress_batch(&Batch {
            files: vec![
                gif.clone(),
                renamed_gif.clone(),
                below.clone(),
                at_threshold.clone(),
            ],
            output_dir: directory.path().to_path_buf(),
            in_place: true,
            min_size_bytes,
            perceptual_quality: Quality::Balanced,
        });

        for (result, expected) in results.iter().zip(["GIF 图片", "GIF 图片", "低于大小阈值"])
        {
            assert!(matches!(result, FileResult::Skipped { reason } if reason == expected));
        }
        assert!([gif, renamed_gif, below].iter().all(|path| path.is_file()));
        assert!(matches!(&results[3], FileResult::Processed { output, .. }
            if output == &directory.path().join("image.webp") && output.is_file()));
        assert!(!at_threshold.exists());
    }

    #[test]
    fn parallel_exports_keep_both_images_with_the_same_name() {
        let directory = tempfile::tempdir().unwrap();
        let sources: Vec<_> = ["first", "second"]
            .map(|name| {
                let subdirectory = directory.path().join(name);
                fs::create_dir(&subdirectory).unwrap();
                let source = subdirectory.join("book.png");
                DynamicImage::new_rgb8(17, 15).save(&source).unwrap();
                source
            })
            .into();
        let output_dir = directory.path().join("output");
        let results = compress_batch(&Batch {
            files: sources.clone(),
            output_dir: output_dir.clone(),
            in_place: false,
            min_size_bytes: 0,
            perceptual_quality: Quality::Balanced,
        });

        assert!(
            results
                .iter()
                .all(|result| matches!(result, FileResult::Processed { .. }))
        );
        assert!(sources.iter().all(|source| source.is_file()));
        for name in ["book.webp", "book-2.webp"] {
            assert_eq!(image::open(output_dir.join(name)).unwrap().width(), 17);
        }
    }

    #[test]
    fn recompresses_a_transparent_webp_without_changing_its_alpha() {
        let directory = tempfile::tempdir().unwrap();
        let source_path = directory.path().join("background.webp");
        let source = image::RgbaImage::from_fn(256, 160, |x, y| {
            let noise = ((x + y * 256).wrapping_mul(0x9e3779b9) >> 28) as u8;
            let alpha = if y < 144 { 255 } else { ((159 - y) * 17) as u8 };
            image::Rgba([140 + (x / 8) as u8 + noise, 130 + (y / 5) as u8, 224, alpha])
        });
        DynamicImage::ImageRgba8(source.clone())
            .save(&source_path)
            .unwrap();

        let results = compress_batch(&Batch {
            files: vec![source_path.clone()],
            output_dir: directory.path().join("output"),
            in_place: false,
            min_size_bytes: 0,
            perceptual_quality: Quality::Balanced,
        });

        let [
            FileResult::Processed {
                output,
                original_bytes,
                output_bytes,
                ..
            },
        ] = results.as_slice()
        else {
            panic!("the lossless WebP should compress");
        };
        assert!(output_bytes < original_bytes);
        let decoded = image::open(output).unwrap().into_rgba8();
        assert_eq!(decoded.dimensions(), source.dimensions());
        assert!(
            source
                .pixels()
                .zip(decoded.pixels())
                .all(|(original, output)| original[3] == output[3])
        );
    }

    #[test]
    fn failed_in_place_output_keeps_the_source() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("image.png");
        let original = b"original contents";
        fs::write(&source, original).unwrap();
        fs::create_dir(directory.path().join("image.webp")).unwrap();

        assert!(write_in_place(&source, b"output").is_err());
        assert_eq!(fs::read(source).unwrap(), original);
    }

    #[test]
    fn in_place_preserves_a_webp_already_at_the_output_path() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("icon.png");
        let target = directory.path().join("icon.webp");
        let image = DynamicImage::new_rgb8(24, 24);
        image.save(&source).unwrap();
        image.save(&target).unwrap();
        let original = fs::read(&source).unwrap();
        let existing_webp = fs::read(&target).unwrap();

        let result = compress_batch(&Batch {
            files: vec![source.clone()],
            output_dir: directory.path().into(),
            in_place: true,
            min_size_bytes: 0,
            perceptual_quality: Quality::Balanced,
        });

        assert!(
            matches!(&result[0], FileResult::Skipped { reason } if reason == "原目录已有同名 WebP")
        );
        let error = write_in_place(&source, b"new output").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(source).unwrap(), original);
        assert_eq!(fs::read(target).unwrap(), existing_webp);
    }

    #[test]
    fn in_place_preserves_animated_webp() {
        use webp_lossy::{AnimationConfig, AnimationEncoder, Config};

        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("animation.webp");
        let mut animation =
            AnimationEncoder::new(16, 16, Config::new(80.), AnimationConfig::default()).unwrap();
        animation.add_frame(&[28; 16 * 16 * 4], 0).unwrap();
        animation.add_frame(&[92; 16 * 16 * 4], 200).unwrap();
        let original = animation.finish().unwrap();
        fs::write(&source, &original).unwrap();

        let result = compress_batch(&Batch {
            files: vec![source.clone()],
            output_dir: directory.path().into(),
            in_place: true,
            min_size_bytes: 0,
            perceptual_quality: Quality::Balanced,
        });

        assert!(
            matches!(&result[0], FileResult::Skipped { reason } if reason == "原地覆盖已跳过动图")
        );
        assert_eq!(fs::read(source).unwrap(), original);
    }
}
