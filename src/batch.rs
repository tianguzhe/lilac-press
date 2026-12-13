use image::{
    DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits,
    codecs::{png::PngDecoder, webp::WebPDecoder},
    metadata::Orientation,
};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, BufReader, Write},
    path::{Path, PathBuf},
    sync::{
        Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tempfile::NamedTempFile;

use crate::webp_encoding::{self, Encoding, Mode, Quality};

pub struct Batch {
    pub files: Vec<PathBuf>,
    pub output_dir: PathBuf,
    pub in_place: bool,
    pub min_size_bytes: u64,
    pub perceptual_quality: Quality,
}

pub enum FileResult {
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

pub struct Entry {
    pub path: PathBuf,
    pub bytes: u64,
    pub result: Option<FileResult>,
}

pub fn scan_paths(paths: Vec<PathBuf>) -> (Vec<Entry>, usize) {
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
                    | "ico"
                    | "tga"
                    | "ppm"
                    | "pgm"
                    | "pbm"
                    | "pnm"
                    | "qoi"
            )
        })
}

// Cap concurrent decoded-image working memory (~1 GiB) to avoid OOM/swap
// when processing many high-resolution images on high-core-count machines.
const MAX_CONCURRENT_MEMORY_BYTES: u64 = 1024 * 1024 * 1024;
// Approximate peak bytes per pixel across decode, alpha optimization, and quality check.
const ESTIMATED_PEAK_BYTES_PER_PIXEL: u64 = 16;

struct MemoryBudget {
    limit: u64,
    in_use: Mutex<u64>,
    available: Condvar,
}

impl MemoryBudget {
    fn new(limit: u64) -> Self {
        Self {
            limit,
            in_use: Mutex::new(0),
            available: Condvar::new(),
        }
    }

    fn acquire(&self, requested: u64, cancel: &AtomicBool) -> Option<MemoryPermit<'_>> {
        let reservation = requested.max(1);
        let mut in_use = self
            .in_use
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Always admit a single huge image when nothing else is in flight so it cannot deadlock.
        while *in_use > 0 && in_use.saturating_add(reservation) > self.limit {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let (guard, _) = self
                .available
                .wait_timeout(in_use, Duration::from_millis(25))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            in_use = guard;
        }
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        *in_use = in_use.saturating_add(reservation);
        Some(MemoryPermit {
            budget: self,
            reservation,
        })
    }
}

struct MemoryPermit<'a> {
    budget: &'a MemoryBudget,
    reservation: u64,
}

impl Drop for MemoryPermit<'_> {
    fn drop(&mut self) {
        let mut in_use = self
            .budget
            .in_use
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *in_use = in_use.saturating_sub(self.reservation);
        self.budget.available.notify_all();
    }
}

pub fn compress_batch(batch: &Batch) -> Vec<FileResult> {
    let cancel = AtomicBool::new(false);
    let results = Mutex::new(
        (0..batch.files.len())
            .map(|_| None)
            .collect::<Vec<Option<FileResult>>>(),
    );
    compress_batch_stream(batch, &cancel, |index, result| {
        results
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())[index] = Some(result);
    });
    results
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .into_iter()
        .map(|item| item.expect("uncancelled batch produces a result for every file"))
        .collect()
}

pub fn compress_batch_stream(
    batch: &Batch,
    cancel: &AtomicBool,
    on_result: impl Fn(usize, FileResult) + Sync,
) {
    if !batch.in_place
        && let Err(error) = fs::create_dir_all(&batch.output_dir)
    {
        for index in 0..batch.files.len() {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            on_result(
                index,
                FileResult::Failed {
                    reason: format!("无法创建输出目录：{error}"),
                },
            );
        }
        return;
    }

    let conflicts = if batch.in_place {
        in_place_conflicts(&batch.files, batch.min_size_bytes)
    } else {
        HashSet::new()
    };
    let budget = MemoryBudget::new(MAX_CONCURRENT_MEMORY_BYTES);
    // Dynamic LPT (largest-file-first) scheduling launches heavy 4K/2K images immediately on
    // separate workers so tail latency is not dominated by a big straggler near the end.
    let mut order: Vec<(usize, u64)> = batch
        .files
        .iter()
        .enumerate()
        .map(|(index, path)| {
            let size = fs::metadata(path).map_or(0, |meta| meta.len());
            (index, size)
        })
        .collect();
    order.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let next = AtomicUsize::new(0);
    let workers = rayon::current_num_threads().min(order.len()).max(1);
    rayon::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|_| {
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let pos = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&(index, _)) = order.get(pos) else {
                        return;
                    };
                    let source = &batch.files[index];
                    let result = if conflicts.contains(source) {
                        FileResult::Skipped {
                            reason: "原地输出与队列中的图片重名".into(),
                        }
                    } else {
                        let Some(result) = compress_file(source, batch, cancel, &budget) else {
                            return;
                        };
                        result
                    };
                    on_result(index, result);
                }
            });
        }
    });
}

fn in_place_conflicts(files: &[PathBuf], min_size_bytes: u64) -> HashSet<&PathBuf> {
    let mut targets = HashMap::<_, Vec<_>>::new();
    for source in files.iter().filter(|path| {
        skip_reason_by_name(path).is_none()
            && fs::metadata(path).is_ok_and(|metadata| metadata.len() >= min_size_bytes)
    }) {
        let target = in_place_target(source);
        let parent = parent_directory(&target);
        let directory = parent
            .canonicalize()
            .unwrap_or_else(|_| parent.to_path_buf());
        let file_name = normalize_file_name(target.file_name().unwrap_or_default());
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

fn parent_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn normalize_file_name(name: &std::ffi::OsStr) -> String {
    let text = name.to_string_lossy();
    // Common macOS and Windows volumes treat names that differ only by case as the same file.
    if cfg!(any(target_os = "macos", target_os = "windows")) {
        text.to_lowercase()
    } else {
        text.into_owned()
    }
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

fn compress_file(
    source: &Path,
    batch: &Batch,
    cancel: &AtomicBool,
    budget: &MemoryBudget,
) -> Option<FileResult> {
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    if let Some(reason) = skip_reason_by_name(source) {
        return Some(FileResult::Skipped {
            reason: reason.into(),
        });
    }

    let original_bytes = match fs::metadata(source) {
        Ok(metadata) => metadata.len(),
        Err(error) => {
            return Some(FileResult::Failed {
                reason: format!("无法读取文件：{error}"),
            });
        }
    };
    if original_bytes < batch.min_size_bytes {
        return Some(FileResult::Skipped {
            reason: "低于大小阈值".into(),
        });
    }

    let in_place_output = batch.in_place.then(|| in_place_target(source));
    let renamed_in_place = in_place_output
        .as_deref()
        .filter(|&target| target != source);
    if renamed_in_place.is_some_and(|target| target.symlink_metadata().is_ok()) {
        return Some(skip_existing_webp());
    }

    let reader = match ImageReader::open(source).and_then(ImageReader::with_guessed_format) {
        Ok(reader) => reader,
        Err(error) => {
            return Some(FileResult::Failed {
                reason: format!("无法读取图片：{error}"),
            });
        }
    };
    let format = reader.format();
    if format == Some(ImageFormat::Gif) {
        return Some(FileResult::Skipped {
            reason: "GIF 图片".into(),
        });
    }

    let ((image, profile), permit) = match decode_image(reader, batch.in_place, cancel, budget) {
        Ok(DecodeOutcome::Decoded(decoded, permit)) => (decoded, permit),
        Ok(DecodeOutcome::Animated) => {
            return Some(FileResult::Skipped {
                reason: "原地覆盖已跳过动图".into(),
            });
        }
        Ok(DecodeOutcome::Cancelled) => return None,
        Err(error) => return Some(FileResult::Failed { reason: error }),
    };
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let must_shrink = batch.in_place || format == Some(ImageFormat::WebP);
    let options = webp_encoding::CompressOptions {
        preset: batch.perceptual_quality,
        source_bytes: Some(original_bytes),
        must_shrink,
        source_is_lossy: format == Some(ImageFormat::Jpeg),
    };
    let Encoding { data, mode } = match webp_encoding::compress(image, profile.as_deref(), options)
    {
        Ok(result) => result,
        Err(error) => return Some(FileResult::Failed { reason: error }),
    };
    // Decoded pixel buffers have been dropped; release the memory reservation before disk I/O.
    drop(permit);
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    if must_shrink && data.len() as u64 >= original_bytes {
        return Some(FileResult::Skipped {
            reason: "压缩后体积未减小".into(),
        });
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
            return Some(skip_existing_webp());
        }
        Err(error) => {
            return Some(FileResult::Failed {
                reason: format!("写入 WebP 失败：{error}"),
            });
        }
    };

    Some(FileResult::Processed {
        output,
        mode,
        original_bytes,
        output_bytes: data.len() as u64,
    })
}

fn skip_existing_webp() -> FileResult {
    FileResult::Skipped {
        reason: "原目录已有同名 WebP".into(),
    }
}

type DecodedImage = (DynamicImage, Option<Vec<u8>>);

enum DecodeOutcome<'a> {
    Decoded(DecodedImage, MemoryPermit<'a>),
    Animated,
    Cancelled,
}

fn decode_image<'a>(
    reader: ImageReader<BufReader<File>>,
    in_place: bool,
    cancel: &AtomicBool,
    budget: &'a MemoryBudget,
) -> Result<DecodeOutcome<'a>, String> {
    let decoder_error = |error| format!("无法创建图片解码器：{error}");
    if in_place {
        match reader.format() {
            Some(ImageFormat::WebP) => {
                let mut decoder = WebPDecoder::new(reader.into_inner()).map_err(decoder_error)?;
                if decoder.has_animation() {
                    return Ok(DecodeOutcome::Animated);
                }
                decoder
                    .set_limits(Limits::default())
                    .map_err(decoder_error)?;
                return decode_pixels(decoder, cancel, budget);
            }
            Some(ImageFormat::Png) => {
                let decoder = PngDecoder::with_limits(reader.into_inner(), Limits::default())
                    .map_err(decoder_error)?;
                if decoder.is_apng().map_err(decoder_error)? {
                    return Ok(DecodeOutcome::Animated);
                }
                return decode_pixels(decoder, cancel, budget);
            }
            _ => {}
        }
    }
    let decoder = reader.into_decoder().map_err(decoder_error)?;
    decode_pixels(decoder, cancel, budget)
}

fn decode_pixels<'a>(
    mut decoder: impl ImageDecoder,
    cancel: &AtomicBool,
    budget: &'a MemoryBudget,
) -> Result<DecodeOutcome<'a>, String> {
    let (width, height) = decoder.dimensions();
    let estimated_bytes = u64::from(width)
        .saturating_mul(u64::from(height))
        .saturating_mul(ESTIMATED_PEAK_BYTES_PER_PIXEL);
    let Some(permit) = budget.acquire(estimated_bytes, cancel) else {
        return Ok(DecodeOutcome::Cancelled);
    };
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let profile = decoder
        .icc_profile()
        .ok()
        .flatten()
        .filter(|profile| profile.get(16..20) == Some(b"RGB "));
    let mut image =
        DynamicImage::from_decoder(decoder).map_err(|error| format!("无法解码图片：{error}"))?;
    image.apply_orientation(orientation);

    Ok(DecodeOutcome::Decoded((image, profile), permit))
}

fn write_to_directory(directory: &Path, source: &Path, data: &[u8]) -> io::Result<PathBuf> {
    let stem = source.file_stem().unwrap_or_default();
    let mut temporary = write_temp_file(directory, data, false)?;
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
    let directory = parent_directory(&target);
    let temporary = write_temp_file(directory, data, true)?;
    #[cfg(unix)]
    temporary
        .as_file()
        .set_permissions(source.metadata()?.permissions())?;
    if target == source {
        temporary.persist(&target).map_err(|error| error.error)?;
    } else {
        temporary
            .persist_noclobber(&target)
            .map_err(|error| error.error)?;
        if let Err(error) = fs::remove_file(source) {
            let _ = fs::remove_file(&target);
            return Err(error);
        }
    }
    Ok(target)
}

fn write_temp_file(directory: &Path, data: &[u8], sync: bool) -> io::Result<NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o666));
    }
    let mut file = builder.tempfile_in(directory)?;
    file.write_all(data)?;
    if sync {
        file.as_file().sync_all()?;
    }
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

    #[test]
    fn in_place_conflicts_ignore_files_below_threshold() {
        let directory = tempfile::tempdir().unwrap();
        let kept = directory.path().join("photo.png");
        let small_duplicate = directory.path().join("photo.jpg");
        DynamicImage::new_rgb8(32, 32).save(&kept).unwrap();
        DynamicImage::new_rgb8(8, 8).save(&small_duplicate).unwrap();

        let min_size_bytes = 20 * 1024;
        File::options()
            .write(true)
            .open(&kept)
            .unwrap()
            .set_len(min_size_bytes)
            .unwrap();
        assert!(fs::metadata(&small_duplicate).unwrap().len() < min_size_bytes);

        let results = compress_batch(&Batch {
            files: vec![kept.clone(), small_duplicate.clone()],
            output_dir: directory.path().into(),
            in_place: true,
            min_size_bytes,
            perceptual_quality: Quality::Balanced,
        });

        assert!(matches!(
            &results[0],
            FileResult::Processed { output, .. } if output == &directory.path().join("photo.webp")
        ));
        assert!(matches!(
            &results[1],
            FileResult::Skipped { reason } if reason == "低于大小阈值"
        ));
        assert!(!kept.exists());
        assert!(small_duplicate.is_file());
    }

    #[test]
    fn in_place_skips_non_webp_when_output_is_not_smaller() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("tiny.jpg");
        // High-frequency noise compressed aggressively as JPEG can grow when re-encoded.
        let noise = image::RgbImage::from_fn(96, 96, |x, y| {
            let v =
                ((x.wrapping_mul(37) ^ y.wrapping_mul(91)).wrapping_mul(2654435761) >> 24) as u8;
            image::Rgb([v, v.wrapping_mul(3), v.wrapping_mul(7)])
        });
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 5)
            .encode_image(&DynamicImage::ImageRgb8(noise))
            .unwrap();
        fs::write(&source, &jpeg).unwrap();

        let results = compress_batch(&Batch {
            files: vec![source.clone()],
            output_dir: directory.path().into(),
            in_place: true,
            min_size_bytes: 0,
            perceptual_quality: Quality::Balanced,
        });

        assert!(matches!(
            &results[0],
            FileResult::Skipped { reason } if reason == "压缩后体积未减小"
        ));
        assert_eq!(fs::read(&source).unwrap(), jpeg);
        assert!(!directory.path().join("tiny.webp").exists());
    }

    #[test]
    fn scan_paths_skips_unsupported_extensions_in_directories() {
        let directory = tempfile::tempdir().unwrap();
        let supported = directory.path().join("ok.png");
        let unsupported_heic = directory.path().join("photo.heic");
        let unsupported_psd = directory.path().join("design.psd");
        fs::write(&supported, b"png").unwrap();
        fs::write(&unsupported_heic, b"heic").unwrap();
        fs::write(&unsupported_psd, b"psd").unwrap();

        let (entries, inaccessible) = scan_paths(vec![directory.path().to_path_buf()]);
        assert_eq!(inaccessible, 0);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, supported);

        // Explicitly selected files are still included so the user gets explicit feedback.
        let (explicit, _) = scan_paths(vec![unsupported_heic.clone()]);
        assert_eq!(explicit.len(), 1);
        assert_eq!(explicit[0].path, unsupported_heic);
    }

    #[test]
    fn compress_batch_stream_respects_cancellation() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("sample.png");
        DynamicImage::new_rgb8(24, 24).save(&source).unwrap();
        let output_dir = directory.path().join("out");

        let cancel = AtomicBool::new(true);
        let received = Mutex::new(Vec::new());
        compress_batch_stream(
            &Batch {
                files: vec![source],
                output_dir: output_dir.clone(),
                in_place: false,
                min_size_bytes: 0,
                perceptual_quality: Quality::Balanced,
            },
            &cancel,
            |index, result| {
                received.lock().unwrap().push((index, result));
            },
        );

        assert!(received.lock().unwrap().is_empty());
        assert!(!output_dir.join("sample.webp").exists());
    }

    #[test]
    fn memory_budget_allows_oversized_single_request_without_deadlock() {
        let cancel = AtomicBool::new(false);
        let budget = MemoryBudget::new(1024);
        let permit = budget.acquire(4096, &cancel).unwrap();
        assert_eq!(*budget.in_use.lock().unwrap(), 4096);
        drop(permit);
        assert_eq!(*budget.in_use.lock().unwrap(), 0);
    }

    #[test]
    fn memory_budget_wakes_and_exits_when_cancelled() {
        let cancel = AtomicBool::new(false);
        let budget = MemoryBudget::new(1024);
        let held = budget.acquire(1024, &cancel).unwrap();
        cancel.store(true, Ordering::Relaxed);
        assert!(budget.acquire(512, &cancel).is_none());
        drop(held);
        assert_eq!(*budget.in_use.lock().unwrap(), 0);
    }
}
