use std::{
    collections::BTreeMap,
    env,
    fs::{self, File},
    io::{BufWriter, Cursor, Write},
    path::{Path, PathBuf},
    time::Instant,
};

use image::{
    DynamicImage, ImageDecoder, ImageEncoder, ImageFormat, ImageReader, Rgb, RgbImage, Rgba,
    RgbaImage, codecs::jpeg::JpegEncoder, codecs::png::PngEncoder, metadata::Orientation,
};
use image_webp::WebPDecoder;
use lilac_press::{
    batch::{Batch, FileResult, compress_batch, scan_paths},
    webp_encoding::{self, CompressOptions, Mode, Quality},
};

struct CliArgs {
    corpus_dir: Option<PathBuf>,
    generate_dir: Option<PathBuf>,
    preset: PresetChoice,
    min_size_kb: u64,
    in_place_sim: bool,
    json_path: Option<PathBuf>,
    keep_output_dir: Option<PathBuf>,
}

#[derive(Clone, Copy)]
enum PresetChoice {
    Balanced,
    Smaller,
    Both,
}

impl PresetChoice {
    fn presets(self) -> &'static [Quality] {
        match self {
            Self::Balanced => &[Quality::Balanced],
            Self::Smaller => &[Quality::Smaller],
            Self::Both => &[Quality::Balanced, Quality::Smaller],
        }
    }
}

struct ImageMetrics {
    rel_path: String,
    category: String,
    source_format: String,
    width: u32,
    height: u32,
    original_bytes: u64,
    output_bytes: Option<u64>,
    status: String,
    mode: String,
    reason: String,
    elapsed_ms: f64,
    psnr_db: Option<f64>,
    mean_rgb_err: Option<f64>,
    alpha_exact: Option<bool>,
    icc_preserved: Option<bool>,
}

struct PresetReport {
    preset_key: &'static str,
    preset_label: &'static str,
    batch_wall_ms: f64,
    total_megapixels: f64,
    throughput_mp_per_sec: f64,
    items: Vec<ImageMetrics>,
}

fn main() {
    let args = match parse_args() {
        Ok(args) => args,
        Err(message) => {
            eprintln!("{message}");
            print_usage();
            std::process::exit(2);
        }
    };

    if let Some(dir) = &args.generate_dir {
        if let Err(error) = generate_synthetic_corpus(dir) {
            eprintln!("Failed to generate synthetic corpus: {error}");
            std::process::exit(1);
        }
        eprintln!("Generated synthetic corpus at {}", dir.display());
        if args.corpus_dir.is_none() {
            return;
        }
    }

    let corpus_dir = args
        .corpus_dir
        .as_ref()
        .or(args.generate_dir.as_ref())
        .cloned()
        .expect("corpus directory checked in parse_args");

    let (entries, inaccessible) = scan_paths(vec![corpus_dir.clone()]);
    if entries.is_empty() {
        eprintln!(
            "No supported images found under {} (inaccessible: {inaccessible})",
            corpus_dir.display()
        );
        std::process::exit(1);
    }

    let files: Vec<PathBuf> = entries.into_iter().map(|entry| entry.path).collect();
    eprintln!(
        "Benchmarking {} files from {} (inaccessible: {inaccessible})...",
        files.len(),
        corpus_dir.display()
    );

    let mut reports = Vec::new();
    for &preset in args.preset.presets() {
        let report = run_preset_benchmark(&corpus_dir, &files, preset, &args);
        print_preset_summary(&report);
        reports.push(report);
    }

    if let Some(json_path) = &args.json_path {
        if let Err(error) = write_json_report(json_path, &corpus_dir, &reports) {
            eprintln!("Failed to write JSON report: {error}");
            std::process::exit(1);
        }
        eprintln!("Wrote JSON report to {}", json_path.display());
    }
}

fn print_usage() {
    eprintln!(
        "Usage:\n  cargo run --locked --release --example bench -- [OPTIONS] [CORPUS_DIR]\n\nOptions:\n  --generate <DIR>       Generate a multi-category synthetic corpus in DIR\n  --preset <MODE>        balanced | smaller | both (default: both)\n  --min-kb <N>           Minimum size threshold in KB (default: 0 for full corpus testing)\n  --in-place-sim         Simulate must_shrink behavior of in-place mode\n  --json <FILE>          Write full benchmark metrics as JSON\n  --keep-output <DIR>    Save compressed WebP outputs under DIR/<preset>/"
    );
}

fn parse_args() -> Result<CliArgs, String> {
    let mut args = env::args().skip(1);
    let mut corpus_dir = None;
    let mut generate_dir = None;
    let mut preset = PresetChoice::Both;
    let mut min_size_kb = 0u64;
    let mut in_place_sim = false;
    let mut json_path = None;
    let mut keep_output_dir = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_usage();
                std::process::exit(0);
            }
            "--generate" => {
                let value = args.next().ok_or("--generate requires a directory path")?;
                generate_dir = Some(PathBuf::from(value));
            }
            "--preset" => {
                let value = args.next().ok_or("--preset requires a value")?;
                preset = match value.as_str() {
                    "balanced" => PresetChoice::Balanced,
                    "smaller" => PresetChoice::Smaller,
                    "both" => PresetChoice::Both,
                    other => return Err(format!("Unsupported preset: {other}")),
                };
            }
            "--min-kb" => {
                let value = args.next().ok_or("--min-kb requires an integer")?;
                min_size_kb = value
                    .parse::<u64>()
                    .map_err(|_| format!("Invalid --min-kb value: {value}"))?;
            }
            "--in-place-sim" => {
                in_place_sim = true;
            }
            "--json" => {
                let value = args.next().ok_or("--json requires an output path")?;
                json_path = Some(PathBuf::from(value));
            }
            "--keep-output" => {
                let value = args
                    .next()
                    .ok_or("--keep-output requires a directory path")?;
                keep_output_dir = Some(PathBuf::from(value));
            }
            flag if flag.starts_with('-') => {
                return Err(format!("Unknown flag: {flag}"));
            }
            positional => {
                corpus_dir = Some(PathBuf::from(positional));
            }
        }
    }

    if corpus_dir.is_none() && generate_dir.is_none() {
        return Err("Provide either a CORPUS_DIR or --generate <DIR>".to_string());
    }

    Ok(CliArgs {
        corpus_dir,
        generate_dir,
        preset,
        min_size_kb,
        in_place_sim,
        json_path,
        keep_output_dir,
    })
}

fn preset_key_label(preset: Quality) -> (&'static str, &'static str) {
    match preset {
        Quality::Balanced => ("balanced", "均衡 (Balanced)"),
        Quality::Smaller => ("smaller", "更小 (Smaller)"),
    }
}

fn run_preset_benchmark(
    corpus_dir: &Path,
    files: &[PathBuf],
    preset: Quality,
    args: &CliArgs,
) -> PresetReport {
    let (preset_key, preset_label) = preset_key_label(preset);
    let min_size_bytes = args.min_size_kb * 1024;

    // Phase 1: Parallel batch wall-clock throughput via production batch::compress_batch.
    let batch_output = tempfile::tempdir().expect("create temp output dir");
    let batch_start = Instant::now();
    let batch_results = compress_batch(&Batch {
        files: files.to_vec(),
        output_dir: batch_output.path().to_path_buf(),
        in_place: false,
        min_size_bytes,
        perceptual_quality: preset,
    });
    let batch_wall_ms = batch_start.elapsed().as_secs_f64() * 1000.0;

    // Phase 2: Per-image isolated timing and quality verification.
    let mut items = Vec::with_capacity(files.len());
    let mut total_pixels = 0u64;
    for (source, batch_result) in files.iter().zip(batch_results.iter()) {
        let metrics = evaluate_single_image(
            corpus_dir,
            source,
            batch_result,
            preset,
            min_size_bytes,
            args.in_place_sim,
            args.keep_output_dir.as_deref(),
            preset_key,
        );
        if metrics.status == "processed" {
            total_pixels = total_pixels
                .saturating_add(u64::from(metrics.width).saturating_mul(u64::from(metrics.height)));
        }
        items.push(metrics);
    }

    let total_megapixels = total_pixels as f64 / 1_000_000.0;
    let throughput_mp_per_sec = if batch_wall_ms > 0.0 {
        total_megapixels / (batch_wall_ms / 1000.0)
    } else {
        0.0
    };

    PresetReport {
        preset_key,
        preset_label,
        batch_wall_ms,
        total_megapixels,
        throughput_mp_per_sec,
        items,
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_single_image(
    corpus_dir: &Path,
    source: &Path,
    batch_result: &FileResult,
    preset: Quality,
    min_size_bytes: u64,
    in_place_sim: bool,
    keep_output_dir: Option<&Path>,
    preset_key: &str,
) -> ImageMetrics {
    let rel = source.strip_prefix(corpus_dir).unwrap_or(source);
    let rel_path = rel.to_string_lossy().replace('\\', "/");
    let category = rel
        .components()
        .next()
        .and_then(|c| {
            if rel.components().count() > 1 {
                Some(c.as_os_str().to_string_lossy().into_owned())
            } else {
                None
            }
        })
        .unwrap_or_else(|| "root".to_string());
    let original_bytes = fs::metadata(source).map_or(0, |m| m.len());

    if let FileResult::Skipped { reason } = batch_result {
        return ImageMetrics {
            rel_path,
            category,
            source_format: guess_format_name(source),
            width: 0,
            height: 0,
            original_bytes,
            output_bytes: None,
            status: "skipped".to_string(),
            mode: "Skipped".to_string(),
            reason: reason.clone(),
            elapsed_ms: 0.0,
            psnr_db: None,
            mean_rgb_err: None,
            alpha_exact: None,
            icc_preserved: None,
        };
    }
    if let FileResult::Failed { reason } = batch_result {
        return ImageMetrics {
            rel_path,
            category,
            source_format: guess_format_name(source),
            width: 0,
            height: 0,
            original_bytes,
            output_bytes: None,
            status: "failed".to_string(),
            mode: "Failed".to_string(),
            reason: reason.clone(),
            elapsed_ms: 0.0,
            psnr_db: None,
            mean_rgb_err: None,
            alpha_exact: None,
            icc_preserved: None,
        };
    }

    if original_bytes < min_size_bytes {
        return ImageMetrics {
            rel_path,
            category,
            source_format: guess_format_name(source),
            width: 0,
            height: 0,
            original_bytes,
            output_bytes: None,
            status: "skipped".to_string(),
            mode: "Skipped".to_string(),
            reason: "低于大小阈值".to_string(),
            elapsed_ms: 0.0,
            psnr_db: None,
            mean_rgb_err: None,
            alpha_exact: None,
            icc_preserved: None,
        };
    }

    let reader = match ImageReader::open(source).and_then(ImageReader::with_guessed_format) {
        Ok(reader) => reader,
        Err(error) => {
            return ImageMetrics {
                rel_path,
                category,
                source_format: "unknown".to_string(),
                width: 0,
                height: 0,
                original_bytes,
                output_bytes: None,
                status: "failed".to_string(),
                mode: "Failed".to_string(),
                reason: error.to_string(),
                elapsed_ms: 0.0,
                psnr_db: None,
                mean_rgb_err: None,
                alpha_exact: None,
                icc_preserved: None,
            };
        }
    };
    let format = reader.format();
    let source_format = format_name(format);
    let Ok(mut decoder) = reader.into_decoder() else {
        return ImageMetrics {
            rel_path,
            category,
            source_format,
            width: 0,
            height: 0,
            original_bytes,
            output_bytes: None,
            status: "failed".to_string(),
            mode: "Failed".to_string(),
            reason: "decoder init failed".to_string(),
            elapsed_ms: 0.0,
            psnr_db: None,
            mean_rgb_err: None,
            alpha_exact: None,
            icc_preserved: None,
        };
    };

    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let profile = decoder
        .icc_profile()
        .ok()
        .flatten()
        .filter(|profile| profile.get(16..20) == Some(b"RGB "));
    let Ok(mut decoded) = DynamicImage::from_decoder(decoder) else {
        return ImageMetrics {
            rel_path,
            category,
            source_format,
            width: 0,
            height: 0,
            original_bytes,
            output_bytes: None,
            status: "failed".to_string(),
            mode: "Failed".to_string(),
            reason: "decode failed".to_string(),
            elapsed_ms: 0.0,
            psnr_db: None,
            mean_rgb_err: None,
            alpha_exact: None,
            icc_preserved: None,
        };
    };
    decoded.apply_orientation(orientation);
    let reference = decoded.to_rgba8();
    let (width, height) = reference.dimensions();
    let has_non_opaque = reference.pixels().any(|p| p[3] != 255);

    let must_shrink = in_place_sim || format == Some(ImageFormat::WebP);
    let options = CompressOptions {
        preset,
        source_bytes: Some(original_bytes),
        must_shrink,
        source_is_lossy: format == Some(ImageFormat::Jpeg),
    };

    let start = Instant::now();
    let encoded = webp_encoding::compress(decoded, profile.as_deref(), options);
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;

    let encoding = match encoded {
        Ok(encoding) => encoding,
        Err(reason) => {
            return ImageMetrics {
                rel_path,
                category,
                source_format,
                width,
                height,
                original_bytes,
                output_bytes: None,
                status: "failed".to_string(),
                mode: "Failed".to_string(),
                reason,
                elapsed_ms,
                psnr_db: None,
                mean_rgb_err: None,
                alpha_exact: None,
                icc_preserved: None,
            };
        }
    };

    if must_shrink && encoding.data.len() as u64 >= original_bytes {
        return ImageMetrics {
            rel_path,
            category,
            source_format,
            width,
            height,
            original_bytes,
            output_bytes: Some(encoding.data.len() as u64),
            status: "skipped".to_string(),
            mode: mode_name(encoding.mode),
            reason: "压缩后体积未减小".to_string(),
            elapsed_ms,
            psnr_db: None,
            mean_rgb_err: None,
            alpha_exact: None,
            icc_preserved: None,
        };
    }

    if let Some(out_root) = keep_output_dir {
        let out_path = out_root.join(preset_key).join(rel).with_extension("webp");
        if let Some(parent) = out_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(&out_path, &encoding.data);
    }

    let (psnr_db, mean_rgb_err, alpha_exact, icc_preserved) = verify_output(
        &reference,
        has_non_opaque,
        profile.as_deref(),
        &encoding.data,
    );

    ImageMetrics {
        rel_path,
        category,
        source_format,
        width,
        height,
        original_bytes,
        output_bytes: Some(encoding.data.len() as u64),
        status: "processed".to_string(),
        mode: mode_name(encoding.mode),
        reason: String::new(),
        elapsed_ms,
        psnr_db,
        mean_rgb_err,
        alpha_exact,
        icc_preserved,
    }
}

fn verify_output(
    reference: &RgbaImage,
    has_non_opaque: bool,
    expected_icc: Option<&[u8]>,
    webp_data: &[u8],
) -> (Option<f64>, Option<f64>, Option<bool>, Option<bool>) {
    let Ok(mut decoder) = WebPDecoder::new(Cursor::new(webp_data)) else {
        return (None, None, Some(false), Some(false));
    };
    let icc_preserved = expected_icc
        .map(|profile| decoder.icc_profile().ok().flatten().as_deref() == Some(profile));
    let decoded_has_alpha = decoder.has_alpha();
    let (w, h) = decoder.dimensions();
    if (w, h) != reference.dimensions() {
        return (None, None, Some(false), icc_preserved);
    }
    let channels = if decoded_has_alpha { 4usize } else { 3usize };
    let mut raw = vec![0u8; (w as usize) * (h as usize) * channels];
    if decoder.read_image(&mut raw).is_err() {
        return (None, None, Some(false), icc_preserved);
    }

    let mut sq_err_sum = 0.0f64;
    let mut abs_err_sum = 0.0f64;
    let mut weight_sum = 0.0f64;
    let mut alpha_exact = true;

    let ref_pixels = reference.as_raw().as_chunks::<4>().0;
    for (idx, &[sr, sg, sb, sa]) in ref_pixels.iter().enumerate() {
        let base = idx * channels;
        let (dr, dg, db, da) = if decoded_has_alpha {
            (raw[base], raw[base + 1], raw[base + 2], raw[base + 3])
        } else {
            (raw[base], raw[base + 1], raw[base + 2], 255)
        };
        if sa != da {
            alpha_exact = false;
        }
        let weight = f64::from(sa) / 255.0;
        if weight > 0.0 {
            let er = (f64::from(sr) - f64::from(dr)) * weight;
            let eg = (f64::from(sg) - f64::from(dg)) * weight;
            let eb = (f64::from(sb) - f64::from(db)) * weight;
            sq_err_sum += er * er + eg * eg + eb * eb;
            abs_err_sum += er.abs() + eg.abs() + eb.abs();
            weight_sum += 3.0;
        }
    }

    let mean_err = if weight_sum > 0.0 {
        Some(abs_err_sum / weight_sum)
    } else {
        Some(0.0)
    };
    let psnr = if weight_sum == 0.0 || sq_err_sum == 0.0 {
        None
    } else {
        let mse = sq_err_sum / weight_sum;
        Some(10.0 * (255.0_f64 * 255.0 / mse).log10())
    };
    let alpha_check = has_non_opaque.then_some(alpha_exact);
    (psnr, mean_err, alpha_check, icc_preserved)
}

fn guess_format_name(path: &Path) -> String {
    ImageReader::open(path)
        .and_then(ImageReader::with_guessed_format)
        .ok()
        .map(|reader| format_name(reader.format()))
        .unwrap_or_else(|| "unknown".to_string())
}

fn format_name(format: Option<ImageFormat>) -> String {
    match format {
        Some(ImageFormat::Png) => "PNG",
        Some(ImageFormat::Jpeg) => "JPEG",
        Some(ImageFormat::WebP) => "WebP",
        Some(ImageFormat::Gif) => "GIF",
        Some(ImageFormat::Bmp) => "BMP",
        Some(ImageFormat::Tiff) => "TIFF",
        Some(other) => return format!("{other:?}"),
        None => "unknown",
    }
    .to_string()
}

fn mode_name(mode: Mode) -> String {
    match mode {
        Mode::Lossless => "Lossless".to_string(),
        Mode::NearLossless => "NearLossless".to_string(),
        Mode::Lossy(q) => format!("Lossy({q})"),
    }
}

fn print_preset_summary(report: &PresetReport) {
    let processed: Vec<_> = report
        .items
        .iter()
        .filter(|i| i.status == "processed")
        .collect();
    let skipped = report
        .items
        .iter()
        .filter(|i| i.status == "skipped")
        .count();
    let failed = report.items.iter().filter(|i| i.status == "failed").count();
    let orig_sum: u64 = processed.iter().map(|i| i.original_bytes).sum();
    let out_sum: u64 = processed.iter().filter_map(|i| i.output_bytes).sum();
    let grew = processed
        .iter()
        .filter(|i| i.output_bytes.is_some_and(|o| o >= i.original_bytes))
        .count();
    let total_delta = if orig_sum > 0 {
        (out_sum as f64 - orig_sum as f64) / orig_sum as f64 * 100.0
    } else {
        0.0
    };

    let mut times: Vec<f64> = processed.iter().map(|i| i.elapsed_ms).collect();
    times.sort_by(f64::total_cmp);
    let p50 = percentile(&times, 50.0);
    let p95 = percentile(&times, 95.0);

    println!("\n=== {} ===", report.preset_label);
    println!(
        "Processed: {} | Skipped: {} | Failed: {} | Grew: {}",
        processed.len(),
        skipped,
        failed,
        grew
    );
    println!(
        "Total Size: {:.1} KB -> {:.1} KB ({:+.1}%)",
        orig_sum as f64 / 1024.0,
        out_sum as f64 / 1024.0,
        total_delta
    );
    println!(
        "Parallel Batch Wall: {:.1} ms | Volume: {:.2} MP | Throughput: {:.2} MP/s | Per-file P50: {:.1} ms, P95: {:.1} ms",
        report.batch_wall_ms, report.total_megapixels, report.throughput_mp_per_sec, p50, p95
    );

    let mut by_category: BTreeMap<&str, Vec<&ImageMetrics>> = BTreeMap::new();
    for item in &processed {
        by_category
            .entry(item.category.as_str())
            .or_default()
            .push(item);
    }
    println!(
        "{:<18} {:>5} {:>10} {:>10} {:>8} {:>9}",
        "Category", "Count", "Orig KB", "Out KB", "Delta", "Avg ms"
    );
    for (cat, group) in by_category {
        let g_orig: u64 = group.iter().map(|i| i.original_bytes).sum();
        let g_out: u64 = group.iter().filter_map(|i| i.output_bytes).sum();
        let g_delta = if g_orig > 0 {
            (g_out as f64 - g_orig as f64) / g_orig as f64 * 100.0
        } else {
            0.0
        };
        let avg_ms = group.iter().map(|i| i.elapsed_ms).sum::<f64>() / group.len() as f64;
        println!(
            "{:<18} {:>5} {:>10.1} {:>10.1} {:>+7.1}% {:>9.1}",
            cat,
            group.len(),
            g_orig as f64 / 1024.0,
            g_out as f64 / 1024.0,
            g_delta,
            avg_ms
        );
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((p / 100.0) * (sorted.len() - 1) as f64).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn json_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 2);
    out.push('"');
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn opt_f64(value: Option<f64>) -> String {
    value
        .filter(|v| v.is_finite())
        .map_or_else(|| "null".to_string(), |v| format!("{v:.3}"))
}

fn opt_u64(value: Option<u64>) -> String {
    value.map_or_else(|| "null".to_string(), |v| v.to_string())
}

fn opt_bool(value: Option<bool>) -> String {
    value.map_or_else(|| "null".to_string(), |v| v.to_string())
}

fn write_json_report(
    path: &Path,
    corpus_dir: &Path,
    reports: &[PresetReport],
) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let mut writer = BufWriter::new(File::create(path)?);
    writeln!(writer, "{{")?;
    writeln!(
        writer,
        "  \"corpus_dir\": {},",
        json_escape(&corpus_dir.display().to_string())
    )?;
    writeln!(writer, "  \"presets\": [")?;
    for (r_idx, report) in reports.iter().enumerate() {
        writeln!(writer, "    {{")?;
        writeln!(writer, "      \"key\": {},", json_escape(report.preset_key))?;
        writeln!(
            writer,
            "      \"label\": {},",
            json_escape(report.preset_label)
        )?;
        writeln!(
            writer,
            "      \"batch_wall_ms\": {:.3},",
            report.batch_wall_ms
        )?;
        writeln!(
            writer,
            "      \"total_megapixels\": {:.4},",
            report.total_megapixels
        )?;
        writeln!(
            writer,
            "      \"throughput_mp_per_sec\": {:.3},",
            report.throughput_mp_per_sec
        )?;
        writeln!(writer, "      \"items\": [")?;
        for (i_idx, item) in report.items.iter().enumerate() {
            let comma = if i_idx + 1 < report.items.len() {
                ","
            } else {
                ""
            };
            writeln!(
                writer,
                "        {{\"path\": {}, \"category\": {}, \"source_format\": {}, \"width\": {}, \"height\": {}, \"original_bytes\": {}, \"output_bytes\": {}, \"status\": {}, \"mode\": {}, \"reason\": {}, \"elapsed_ms\": {:.3}, \"psnr_db\": {}, \"mean_rgb_err\": {}, \"alpha_exact\": {}, \"icc_preserved\": {}}}{comma}",
                json_escape(&item.rel_path),
                json_escape(&item.category),
                json_escape(&item.source_format),
                item.width,
                item.height,
                item.original_bytes,
                opt_u64(item.output_bytes),
                json_escape(&item.status),
                json_escape(&item.mode),
                json_escape(&item.reason),
                item.elapsed_ms,
                opt_f64(item.psnr_db),
                opt_f64(item.mean_rgb_err),
                opt_bool(item.alpha_exact),
                opt_bool(item.icc_preserved),
            )?;
        }
        let r_comma = if r_idx + 1 < reports.len() { "," } else { "" };
        writeln!(writer, "      ]")?;
        writeln!(writer, "    }}{r_comma}")?;
    }
    writeln!(writer, "  ]")?;
    writeln!(writer, "}}")?;
    writer.flush()
}

fn generate_synthetic_corpus(root: &Path) -> Result<(), Box<dyn std::error::Error>> {
    for sub in [
        "photo",
        "ui",
        "alpha",
        "dark_gradient",
        "webp_recompress",
        "edge_cases",
    ] {
        fs::create_dir_all(root.join(sub))?;
    }

    // 1. Photos: multi-frequency natural-like scenes at 1080p, 2K, 4K in PNG and JPEG.
    let photo_1080 = make_photo_scene(1920, 1080, 1);
    photo_1080.save(root.join("photo/landscape_1080p.png"))?;
    save_jpeg(&photo_1080, 85, &root.join("photo/landscape_1080p_q85.jpg"))?;
    save_jpeg(&photo_1080, 72, &root.join("photo/landscape_1080p_q72.jpg"))?;

    let photo_2k = make_photo_scene(2560, 1440, 2);
    photo_2k.save(root.join("photo/textured_2k.png"))?;

    let photo_4k = make_photo_scene(3840, 2160, 3);
    save_jpeg(&photo_4k, 82, &root.join("photo/camera_4k_q82.jpg"))?;

    // 2. UI & Screenshots: white-bg antialiased table (>256 colors), ICC P3 screenshot, dark code UI, JPEG screenshot.
    let ui_table = make_ui_table_screenshot(960, 1040);
    ui_table.save(root.join("ui/white_table_screenshot.png"))?;
    save_jpeg(&ui_table, 76, &root.join("ui/white_table_wechat.jpg"))?;

    let icc_profile = make_synthetic_rgb_icc();
    save_png_with_icc(
        &ui_table,
        &icc_profile,
        &root.join("ui/macos_p3_screenshot.png"),
    )?;

    let ui_dark = make_dark_ui_code(1280, 800);
    ui_dark.save(root.join("ui/dark_editor_ui.png"))?;

    let ui_flat_icon = make_flat_palette_badge(512, 512);
    ui_flat_icon.save(root.join("ui/flat_palette_icon.png"))?;

    // 3. Alpha / Design assets: soft shadow card, dirty-RGB transparent sticker, large banner, solid mask, ICC alpha.
    let alpha_card = make_alpha_shadow_card(1024, 768, false);
    alpha_card.save(root.join("alpha/soft_shadow_card.png"))?;

    let alpha_dirty = make_alpha_shadow_card(900, 640, true);
    alpha_dirty.save(root.join("alpha/dirty_transparent_sticker.png"))?;

    let alpha_banner = make_alpha_shadow_card(2048, 1024, false);
    alpha_banner.save(root.join("alpha/hero_banner_2k.png"))?;

    let solid_mask = RgbaImage::from_fn(768, 512, |x, y| {
        let a = if ((x / 16) + (y / 16)).is_multiple_of(2) {
            255
        } else {
            0
        };
        Rgba([88, 66, 189, a])
    });
    solid_mask.save(root.join("alpha/solid_mask.png"))?;

    // 4. Dark gradients: pure dark ramp, dark ramp with crisp UI edge.
    let dark_ramp = RgbImage::from_fn(1280, 720, |x, y| {
        Rgb([
            (8 + x * 46 / 1280) as u8,
            (10 + y * 38 / 720) as u8,
            (16 + (x + y) * 32 / 2000) as u8,
        ])
    });
    dark_ramp.save(root.join("dark_gradient/pure_dark_ramp.png"))?;

    let dark_card = RgbImage::from_fn(1200, 800, |x, y| {
        if (180..=1020).contains(&x) && (y == 180 || y == 620)
            || (180..=620).contains(&y) && (x == 180 || x == 1020)
        {
            Rgb([190, 185, 220])
        } else {
            Rgb([
                (12 + x * 34 / 1200) as u8,
                (14 + y * 30 / 800) as u8,
                (22 + (x + y) * 26 / 2000) as u8,
            ])
        }
    });
    dark_card.save(root.join("dark_gradient/dark_card_with_border.png"))?;

    // 5. WebP recompression cases.
    DynamicImage::ImageRgba8(alpha_card.clone())
        .save(root.join("webp_recompress/lossless_card.webp"))?;
    let high_q_webp = webp_lossy::Encoder::new(webp_lossy::Config::new(92.0).with_method(2))
        .encode_rgb(photo_1080.width(), photo_1080.height(), photo_1080.as_raw())?;
    fs::write(root.join("webp_recompress/photo_q92.webp"), high_q_webp)?;
    let low_q_webp = webp_lossy::Encoder::new(webp_lossy::Config::new(55.0).with_method(4))
        .encode_rgb(photo_1080.width(), photo_1080.height(), photo_1080.as_raw())?;
    fs::write(
        root.join("webp_recompress/photo_already_small_q55.webp"),
        low_q_webp,
    )?;

    // 6. Edge cases: GIF, .9.png, tiny file, extreme low-Q noisy JPEG, animated WebP.
    DynamicImage::new_rgb8(64, 64)
        .save_with_format(root.join("edge_cases/sample.gif"), ImageFormat::Gif)?;
    DynamicImage::new_rgb8(64, 64).save(root.join("edge_cases/button.9.png"))?;
    let noisy = RgbImage::from_fn(256, 256, |x, y| {
        let v = ((x.wrapping_mul(73) ^ y.wrapping_mul(197)).wrapping_mul(2654435761) >> 24) as u8;
        Rgb([v, v.wrapping_mul(5), v.wrapping_mul(11)])
    });
    save_jpeg(&noisy, 8, &root.join("edge_cases/extreme_noisy_q8.jpg"))?;

    let mut anim = webp_lossy::AnimationEncoder::new(
        64,
        64,
        webp_lossy::Config::new(75.0),
        webp_lossy::AnimationConfig::default(),
    )?;
    anim.add_frame(&[40; 64 * 64 * 4], 0)?;
    anim.add_frame(&[180; 64 * 64 * 4], 150)?;
    fs::write(root.join("edge_cases/animated.webp"), anim.finish()?)?;

    Ok(())
}

fn save_jpeg(img: &RgbImage, quality: u8, path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let mut bytes = Vec::new();
    JpegEncoder::new_with_quality(&mut bytes, quality)
        .encode_image(&DynamicImage::ImageRgb8(img.clone()))?;
    fs::write(path, bytes)?;
    Ok(())
}

fn save_png_with_icc(
    img: &RgbImage,
    profile: &[u8],
    path: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut bytes = Vec::new();
    let mut encoder = PngEncoder::new(&mut bytes);
    encoder.set_icc_profile(profile.to_vec())?;
    encoder.write_image(
        img.as_raw(),
        img.width(),
        img.height(),
        image::ExtendedColorType::Rgb8,
    )?;
    fs::write(path, bytes)?;
    Ok(())
}

fn make_synthetic_rgb_icc() -> Vec<u8> {
    let mut profile = vec![0u8; 128];
    profile[0..4].copy_from_slice(&(128u32).to_be_bytes());
    profile[16..20].copy_from_slice(b"RGB ");
    profile[20..24].copy_from_slice(b"XYZ ");
    profile[36..40].copy_from_slice(b"acsp");
    profile
}

fn make_photo_scene(width: u32, height: u32, seed: u32) -> RgbImage {
    RgbImage::from_fn(width, height, |x, y| {
        let fx = x as f32 / width as f32;
        let fy = y as f32 / height as f32;
        let wave = ((fx * 19.0 + seed as f32).sin() * (fy * 13.0).cos() * 24.0) as i32;
        let detail = ((fx * 110.0 + fy * 80.0).sin() * 14.0) as i32;
        let hash = ((x.wrapping_mul(374761393)
            ^ y.wrapping_mul(668265263)
            ^ seed.wrapping_mul(1442695041))
        .wrapping_mul(1274126177)
            >> 28) as i32
            - 8;
        let horizon = 0.55 + 0.08 * (fx * std::f32::consts::TAU + seed as f32).sin();
        let (br, bg, bb) = if fy < horizon {
            (
                (110.0 + fx * 90.0 - fy * 60.0) as i32,
                (155.0 + fx * 40.0 - fy * 40.0) as i32,
                (215.0 - fy * 55.0) as i32,
            )
        } else {
            (
                (65.0 + (fy - horizon) * 140.0) as i32,
                (95.0 + (1.0 - fy) * 90.0) as i32,
                (55.0 + fx * 60.0) as i32,
            )
        };
        Rgb([
            (br + wave + detail + hash).clamp(0, 255) as u8,
            (bg + wave / 2 + detail + hash).clamp(0, 255) as u8,
            (bb - wave / 2 + hash).clamp(0, 255) as u8,
        ])
    })
}

fn make_ui_table_screenshot(width: u32, height: u32) -> RgbImage {
    RgbImage::from_fn(width, height, |x, y| {
        // Outer subtle frame
        if x == 16 || x == width - 17 || y == 16 || y == height - 17 {
            return Rgb([225, 228, 236]);
        }
        // Highlighted red callout box
        if (520..=880).contains(&x)
            && (220..=270).contains(&y)
            && (x <= 522 || x >= 878 || y <= 222 || y >= 268)
        {
            return Rgb([218, 42, 42]);
        }
        // Primary CTA blue button at bottom
        if (540..=660).contains(&x) && (height - 84..=height - 46).contains(&y) {
            return Rgb([52, 132, 245]);
        }
        // Subtle zebra rows
        let row = y / 44;
        let bg = if row == 5 {
            [244, 246, 250]
        } else {
            [255, 255, 255]
        };
        if y % 44 == 0 && (40..width - 40).contains(&x) {
            return Rgb([232, 235, 242]);
        }
        // Antialiased multi-shade glyph-like strokes (>256 distinct RGB shades)
        let ry = y % 44;
        if (14..=28).contains(&ry)
            && ((56..320).contains(&x) || (540..840).contains(&x))
            && (x / 10 + row) % 4 != 0
        {
            let stroke = ((x * 17 + y * 31) % 13) as i32;
            if stroke < 5 {
                let shade = (38 + stroke * 36 + (x % 7) as i32 * 5).clamp(35, 220) as u8;
                return Rgb([shade, shade.saturating_add(4), shade.saturating_add(14)]);
            }
        }
        Rgb(bg)
    })
}

fn make_dark_ui_code(width: u32, height: u32) -> RgbImage {
    RgbImage::from_fn(width, height, |x, y| {
        if x < 220 {
            return Rgb([24, 26, 36]);
        }
        if x == 220 {
            return Rgb([48, 52, 70]);
        }
        let line = y / 28;
        let ly = y % 28;
        if (8..=19).contains(&ly) && x > 260 && x < 260 + ((line * 97) % 620 + 120) {
            let token = ((x / 48) + line) % 5;
            if (x % 9) < 5 {
                return match token {
                    0 => Rgb([198, 160, 246]),
                    1 => Rgb([138, 173, 244]),
                    2 => Rgb([166, 218, 149]),
                    3 => Rgb([238, 212, 159]),
                    _ => Rgb([202, 211, 245]),
                };
            }
        }
        Rgb([30, 32, 48])
    })
}

fn make_flat_palette_badge(width: u32, height: u32) -> RgbImage {
    let cx = width as i32 / 2;
    let cy = height as i32 / 2;
    let r2 = (width as i32 / 3).pow(2);
    RgbImage::from_fn(width, height, |x, y| {
        let dx = x as i32 - cx;
        let dy = y as i32 - cy;
        if dx * dx + dy * dy <= r2 {
            if dx.abs() < 36 || dy.abs() < 36 {
                Rgb([255, 255, 255])
            } else {
                Rgb([88, 66, 189])
            }
        } else {
            Rgb([248, 249, 252])
        }
    })
}

fn make_alpha_shadow_card(width: u32, height: u32, dirty_transparent: bool) -> RgbaImage {
    let margin = (width.min(height) / 10) as i32;
    let radius = 36.0f32;
    let left = margin as f32;
    let top = margin as f32;
    let right = (width as i32 - margin) as f32;
    let bottom = (height as i32 - margin) as f32;

    RgbaImage::from_fn(width, height, |x, y| {
        let fx = x as f32;
        let fy = y as f32;
        let clamped_x = fx.clamp(left + radius, right - radius);
        let clamped_y = fy.clamp(top + radius, bottom - radius);
        let dist = ((fx - clamped_x).powi(2) + (fy - clamped_y).powi(2)).sqrt() - radius;

        if dist <= 0.0 {
            let wave = ((fx * 0.04).sin() * 28.0 + (fy * 0.03).cos() * 24.0) as i32;
            let r = (120 + (fx / width as f32 * 90.0) as i32 + wave).clamp(0, 255) as u8;
            let g = (105 + (fy / height as f32 * 85.0) as i32 + wave / 2).clamp(0, 255) as u8;
            let b = (210 - (fx / width as f32 * 45.0) as i32).clamp(0, 255) as u8;
            Rgba([r, g, b, 255])
        } else if dist < 24.0 {
            let alpha = ((1.0 - dist / 24.0).powi(2) * 140.0).round() as u8;
            Rgba([35, 38, 62, alpha])
        } else if dirty_transparent {
            Rgba([
                ((x * 13) % 255) as u8,
                ((y * 29) % 255) as u8,
                (((x + y) * 7) % 255) as u8,
                0,
            ])
        } else {
            Rgba([0, 0, 0, 0])
        }
    })
}
