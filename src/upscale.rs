//! AI Super-Resolution upscaler for picoSun2 via bundled `upscayl-bin.exe`
//! and `4xLSDIRCompactC3` NCNN/Vulkan model. Runs off the UI thread with zero
//! console window (`CREATE_NO_WINDOW`) and atomic sibling save.

use image::DynamicImage;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const MODEL_NAME: &str = "4xLSDIRCompactC3";
pub const MAX_UPSCALED_DIM: u32 = 16_384;
const AUTO_4X_MAX_SIDE: u32 = 960;
const PRIMARY_TILE_SIZE: &str = "256";
const FALLBACK_TILE_SIZE: &str = "64";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpscaleOutFmt {
    Png,
    Jpg,
    Webp,
}

impl UpscaleOutFmt {
    pub fn as_flag(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpg => "jpg",
            Self::Webp => "webp",
        }
    }

    pub fn ext(self) -> &'static str {
        self.as_flag()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpscalerPaths {
    pub dir: PathBuf,
    pub exe: PathBuf,
    pub model_bin: PathBuf,
    pub model_param: PathBuf,
}

/// Strip Windows extended-length `\\?\` prefix so external tools and dialogs
/// see normal paths.
pub(crate) fn strip_extended_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

/// Choose upscale factor (2× or 4×) cleanly without exceeding OpenGL/memory limits.
/// - `requested == None` (1-click / `U` key): 4× for small photos (max side <= 960px),
///   2× for larger photos so textures stay natural and within 16K GPU limits.
/// - `requested == Some(4)`: 4× if both sides fit `<= 16384`, else falls back to 2×.
/// - `requested == Some(2)`: 2× if both sides fit `<= 16384`.
pub fn choose_upscale_factor(width: u32, height: u32, requested: Option<u8>) -> Result<u8, String> {
    if width == 0 || height == 0 {
        return Err("Empty image".to_string());
    }
    let fits = |factor: u32| -> bool {
        width.checked_mul(factor).is_some_and(|w| w <= MAX_UPSCALED_DIM)
            && height.checked_mul(factor).is_some_and(|h| h <= MAX_UPSCALED_DIM)
    };
    match requested {
        Some(4) => {
            if fits(4) {
                Ok(4)
            } else if fits(2) {
                Ok(2)
            } else {
                Err(format!(
                    "Image ({width}×{height}) is already near maximum size"
                ))
            }
        }
        Some(2) => {
            if fits(2) {
                Ok(2)
            } else {
                Err(format!(
                    "Image ({width}×{height}) is already near maximum size"
                ))
            }
        }
        Some(other) => Err(format!("Unsupported scale {other}×")),
        None => {
            if width.max(height) <= AUTO_4X_MAX_SIDE && fits(4) {
                Ok(4)
            } else if fits(2) {
                Ok(2)
            } else {
                Err(format!(
                    "Image ({width}×{height}) is already near maximum size"
                ))
            }
        }
    }
}

/// Output format for upscaled sibling:
/// - Opaque JPEG sources keep `.jpg` (saved by upscayl-bin WIC ImageQuality=1.0).
/// - Opaque WebP sources keep `.webp` (quality 100), unless alpha forces PNG? Actually
///   upscayl-bin WebP preserves alpha cleanly too, while PNG/RAW/other/alpha use lossless `.png`.
pub fn upscale_output_format(src: &Path, has_alpha: bool) -> UpscaleOutFmt {
    if has_alpha {
        return UpscaleOutFmt::Png;
    }
    let ext = src
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" | "jpe" | "jfif" => UpscaleOutFmt::Jpg,
        "webp" => UpscaleOutFmt::Webp,
        _ => UpscaleOutFmt::Png,
    }
}

/// Target path next to `src`, guaranteed not to overwrite an existing file:
/// `<stem>_upscaled.<ext>`, then `<stem>_upscaled_2.<ext>`, etc.
pub fn unique_upscale_target(src: &Path, has_alpha: bool) -> PathBuf {
    let clean = strip_extended_prefix(src);
    let fmt = upscale_output_format(&clean, has_alpha);
    let stem = clean
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let stem = if stem.is_empty() {
        "image".to_string()
    } else {
        stem
    };
    let ext = fmt.ext();
    let first = clean.with_file_name(format!("{stem}_upscaled.{ext}"));
    if !first.exists() {
        return first;
    }
    for n in 2..10_000u32 {
        let cand = clean.with_file_name(format!("{stem}_upscaled_{n}.{ext}"));
        if !cand.exists() {
            return cand;
        }
    }
    clean.with_file_name(format!("{stem}_upscaled_extra.{ext}"))
}

pub fn locate_upscaler_in(candidates: &[PathBuf]) -> Option<UpscalerPaths> {
    for raw_dir in candidates {
        let dir = strip_extended_prefix(raw_dir);
        let exe = dir.join("upscayl-bin.exe");
        let models = dir.join("models");
        let model_bin = models.join(format!("{MODEL_NAME}.bin"));
        let model_param = models.join(format!("{MODEL_NAME}.param"));
        if exe.is_file() && model_bin.is_file() && model_param.is_file() {
            return Some(UpscalerPaths {
                dir,
                exe,
                model_bin,
                model_param,
            });
        }
    }
    None
}

pub fn locate_upscaler() -> Option<UpscalerPaths> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("upscaler"));
            candidates.push(dir.to_path_buf());
            if let Some(p) = dir.parent().and_then(|d| d.parent()) {
                // cargo run from target/release/ or target/debug/
                candidates.push(p.join("upscaler"));
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("upscaler"));
    }
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("upscaler"));
    locate_upscaler_in(&candidates)
}

pub fn build_upscale_args(
    input: &Path,
    output: &Path,
    scale: u8,
    fmt: UpscaleOutFmt,
    tile_size: &str,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "-i".into(),
        strip_extended_prefix(input).into_os_string(),
        "-o".into(),
        strip_extended_prefix(output).into_os_string(),
        "-m".into(),
        "models".into(),
        "-n".into(),
        MODEL_NAME.into(),
        "-z".into(),
        "4".into(),
        "-s".into(),
        scale.to_string().into(),
        "-t".into(),
        tile_size.into(),
        "-f".into(),
        fmt.as_flag().into(),
    ];
    if fmt == UpscaleOutFmt::Webp {
        // 0 compression = 100 quality in upscayl-bin (100 - compression)
        args.push("-c".into());
        args.push("0".into());
    }
    args
}

fn next_temp_id() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id() as u64;
    (pid << 20) ^ n
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn write_temp_input(img: &DynamicImage, base_stem: &Path) -> Result<PathBuf, String> {
    if img.color().has_alpha() {
        let p = base_stem.with_extension("png");
        let f = std::fs::File::create(&p).map_err(|e| format!("temp input create: {e}"))?;
        let w = std::io::BufWriter::new(f);
        let enc = image::codecs::png::PngEncoder::new_with_quality(
            w,
            image::codecs::png::CompressionType::Fast,
            image::codecs::png::FilterType::NoFilter,
        );
        let rgba = img.to_rgba8();
        use image::ImageEncoder;
        enc.write_image(
            rgba.as_raw(),
            rgba.width(),
            rgba.height(),
            image::ExtendedColorType::Rgba8,
        )
        .map_err(|e| format!("temp png encode: {e}"))?;
        Ok(p)
    } else {
        // Uncompressed BMP writes in milliseconds and WIC decodes RGB cleanly.
        let p = base_stem.with_extension("bmp");
        let rgb = img.to_rgb8();
        rgb.save(&p).map_err(|e| format!("temp bmp encode: {e}"))?;
        Ok(p)
    }
}

fn invoke_upscayl(
    paths: &UpscalerPaths,
    input: &Path,
    output: &Path,
    scale: u8,
    fmt: UpscaleOutFmt,
    tile_size: &str,
) -> Result<(), String> {
    let args = build_upscale_args(input, output, scale, fmt, tile_size);
    let mut cmd = std::process::Command::new(&paths.exe);
    cmd.args(&args)
        .current_dir(&paths.dir)
        .stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("failed to start upscaler: {e}"))?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let combined_lower = format!("{stdout}\n{stderr}").to_ascii_lowercase();
    let has_vk_fail = combined_lower.contains("vkqueuesubmit failed")
        || combined_lower.contains("vkallocatememory failed")
        || combined_lower.contains("vkwaitforfences failed")
        || combined_lower.contains("invalid gpu device");
    if !out.status.success() || has_vk_fail {
        let tail = stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("upscaler failed")
            .trim()
            .to_string();
        return Err(format!(
            "{tail} (exit {:?})",
            out.status.code().unwrap_or(-1)
        ));
    }
    let meta = std::fs::metadata(output).map_err(|_| "upscaler wrote no output".to_string())?;
    if meta.len() == 0 {
        return Err("upscaler wrote empty output".to_string());
    }
    Ok(())
}

/// Upscale `img` by `scale` (2 or 4) in memory (using lossless staging) and return
/// the decoded `DynamicImage`. Used by the Colorize + Quality Restore pipeline so
/// DDColor runs on clean, sharp upscaled luminance without an intermediate lossy encode.
pub fn run_upscale_to_image(
    img: &DynamicImage,
    scale: u8,
    paths: &UpscalerPaths,
) -> Result<DynamicImage, String> {
    let want_w = img
        .width()
        .checked_mul(scale as u32)
        .ok_or_else(|| "Output width overflow".to_string())?;
    let want_h = img
        .height()
        .checked_mul(scale as u32)
        .ok_or_else(|| "Output height overflow".to_string())?;

    let id = next_temp_id();
    let tmp_dir = strip_extended_prefix(&std::env::temp_dir());
    let in_stem = tmp_dir.join(format!("p2_up_mem_in_{id}"));
    let in_path = write_temp_input(img, &in_stem)?;
    let _in_guard = TempFileGuard(in_path.clone());

    let stage_out = tmp_dir.join(format!("p2_up_mem_out_{id}.png"));
    let _out_guard = TempFileGuard(stage_out.clone());

    if let Err(first_err) = invoke_upscayl(
        paths,
        &in_path,
        &stage_out,
        scale,
        UpscaleOutFmt::Png,
        PRIMARY_TILE_SIZE,
    ) {
        let _ = std::fs::remove_file(&stage_out);
        invoke_upscayl(
            paths,
            &in_path,
            &stage_out,
            scale,
            UpscaleOutFmt::Png,
            FALLBACK_TILE_SIZE,
        )
        .map_err(|second_err| format!("{first_err}; retry failed: {second_err}"))?;
    }

    let decoded = image::open(&stage_out).map_err(|e| format!("Invalid upscaled output: {e}"))?;
    if decoded.width() != want_w || decoded.height() != want_h {
        return Err(format!(
            "Unexpected upscaled dimensions {}×{} (expected {want_w}×{want_h})",
            decoded.width(),
            decoded.height()
        ));
    }
    Ok(decoded)
}

/// Upscale `img` by `scale` (2 or 4) and save atomically to `target`.
/// Returns the resulting `(width, height)` dimensions on success.
pub fn run_upscale(
    img: &DynamicImage,
    target: &Path,
    scale: u8,
    fmt: UpscaleOutFmt,
    paths: &UpscalerPaths,
) -> Result<(u32, u32), String> {
    let want_w = img
        .width()
        .checked_mul(scale as u32)
        .ok_or_else(|| "Output width overflow".to_string())?;
    let want_h = img
        .height()
        .checked_mul(scale as u32)
        .ok_or_else(|| "Output height overflow".to_string())?;

    let id = next_temp_id();
    let tmp_dir = strip_extended_prefix(&std::env::temp_dir());
    let in_stem = tmp_dir.join(format!("p2_up_in_{id}"));
    let in_path = write_temp_input(img, &in_stem)?;
    let _in_guard = TempFileGuard(in_path.clone());

    let target_clean = strip_extended_prefix(target);
    let parent = target_clean
        .parent()
        .ok_or_else(|| "Invalid output path".to_string())?;
    let stage_out = parent.join(format!(".p2_upscale_tmp_{id}.{}", fmt.ext()));
    let _out_guard = TempFileGuard(stage_out.clone());

    if let Err(first_err) = invoke_upscayl(paths, &in_path, &stage_out, scale, fmt, PRIMARY_TILE_SIZE)
    {
        let _ = std::fs::remove_file(&stage_out);
        invoke_upscayl(paths, &in_path, &stage_out, scale, fmt, FALLBACK_TILE_SIZE)
            .map_err(|second_err| format!("{first_err}; retry failed: {second_err}"))?;
    }

    let (got_w, got_h) = image::image_dimensions(&stage_out)
        .map_err(|e| format!("Invalid upscaled output: {e}"))?;
    if got_w != want_w || got_h != want_h {
        return Err(format!(
            "Unexpected upscaled dimensions {got_w}×{got_h} (expected {want_w}×{want_h})"
        ));
    }

    std::fs::rename(&stage_out, &target_clean)
        .map_err(|e| format!("Could not save {}: {e}", target_clean.display()))?;
    Ok((got_w, got_h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choose_upscale_factor_picks_4x_for_small_and_2x_for_large() {
        assert_eq!(choose_upscale_factor(400, 250, None), Ok(4));
        assert_eq!(choose_upscale_factor(960, 540, None), Ok(4));
        assert_eq!(choose_upscale_factor(961, 540, None), Ok(2));
        assert_eq!(choose_upscale_factor(1920, 1080, None), Ok(2));
        assert_eq!(choose_upscale_factor(3000, 2000, None), Ok(2));
        assert_eq!(choose_upscale_factor(6000, 4000, None), Ok(2));
    }

    #[test]
    fn choose_upscale_factor_clamps_to_max_dim_and_rejects_oversized() {
        assert_eq!(choose_upscale_factor(3000, 2000, Some(4)), Ok(4));
        // 5000 * 4 = 20000 > 16384 -> clamps down to 2x (10000 <= 16384)
        assert_eq!(choose_upscale_factor(5000, 3000, Some(4)), Ok(2));
        // 9000 * 2 = 18000 > 16384 -> error
        assert!(choose_upscale_factor(9000, 6000, None).is_err());
        assert!(choose_upscale_factor(0, 100, None).is_err());
    }

    #[test]
    fn upscale_output_format_preserves_alpha_and_photo_families() {
        assert_eq!(
            upscale_output_format(Path::new("shot.jpg"), false),
            UpscaleOutFmt::Jpg
        );
        assert_eq!(
            upscale_output_format(Path::new("shot.JPEG"), false),
            UpscaleOutFmt::Jpg
        );
        assert_eq!(
            upscale_output_format(Path::new("shot.webp"), false),
            UpscaleOutFmt::Webp
        );
        assert_eq!(
            upscale_output_format(Path::new("shot.webp"), true),
            UpscaleOutFmt::Png
        );
        assert_eq!(
            upscale_output_format(Path::new("shot.arw"), false),
            UpscaleOutFmt::Png
        );
        assert_eq!(
            upscale_output_format(Path::new("shot.bmp"), false),
            UpscaleOutFmt::Png
        );
    }

    #[test]
    fn unique_upscale_target_writes_next_to_source_without_clobbering() {
        let dir = std::env::temp_dir().join("p2_upscale_target_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let src = dir.join("my photo.jpg");
        std::fs::write(&src, b"orig").unwrap();

        let t1 = unique_upscale_target(&src, false);
        assert_eq!(t1, dir.join("my photo_upscaled.jpg"));

        std::fs::write(&t1, b"first").unwrap();
        let t2 = unique_upscale_target(&src, false);
        assert_eq!(t2, dir.join("my photo_upscaled_2.jpg"));

        std::fs::write(&t2, b"second").unwrap();
        let t3 = unique_upscale_target(&src, false);
        assert_eq!(t3, dir.join("my photo_upscaled_3.jpg"));

        let ext_src = PathBuf::from(format!(r"\\?\{}", src.display()));
        let t_ext = unique_upscale_target(&ext_src, false);
        assert_eq!(t_ext, dir.join("my photo_upscaled_3.jpg"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn locate_upscaler_in_requires_exe_and_both_model_files() {
        let root = std::env::temp_dir().join("p2_locate_upscaler_test");
        let _ = std::fs::remove_dir_all(&root);
        let incomplete = root.join("incomplete");
        std::fs::create_dir_all(incomplete.join("models")).unwrap();
        std::fs::write(incomplete.join("upscayl-bin.exe"), b"exe").unwrap();
        // missing .bin and .param
        assert!(locate_upscaler_in(std::slice::from_ref(&incomplete)).is_none());

        let complete = root.join("complete");
        std::fs::create_dir_all(complete.join("models")).unwrap();
        std::fs::write(complete.join("upscayl-bin.exe"), b"exe").unwrap();
        std::fs::write(complete.join("models").join(format!("{MODEL_NAME}.bin")), b"b").unwrap();
        std::fs::write(
            complete.join("models").join(format!("{MODEL_NAME}.param")),
            b"p",
        )
        .unwrap();

        let found = locate_upscaler_in(&[incomplete, complete.clone()]).expect("found");
        assert_eq!(found.dir, complete);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn build_upscale_args_uses_relative_models_and_compression_for_webp() {
        let args = build_upscale_args(
            Path::new(r"\\?\Z:\temp\عکس.bmp"),
            Path::new(r"Z:\out\عکس_upscaled.webp"),
            2,
            UpscaleOutFmt::Webp,
            "256",
        );
        let strs: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            strs,
            vec![
                "-i",
                r"Z:\temp\عکس.bmp",
                "-o",
                r"Z:\out\عکس_upscaled.webp",
                "-m",
                "models",
                "-n",
                MODEL_NAME,
                "-z",
                "4",
                "-s",
                "2",
                "-t",
                "256",
                "-f",
                "webp",
                "-c",
                "0",
            ]
        );
    }

    #[test]
    fn run_upscale_end_to_end_creates_exact_scaled_sibling_when_bundled() {
        let Some(paths) = locate_upscaler() else {
            return;
        };
        if std::env::var_os("GITHUB_ACTIONS").is_some() {
            // Hosted CI runners lack a Vulkan GPU (`Invalid GPU Device`), so skip GPU e2e there.
            return;
        }
        let dir = std::env::temp_dir().join("p2_upscale_e2e_test یونیکد");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("تست.png");
        let target = unique_upscale_target(&src, false);

        let img = DynamicImage::ImageRgb8(image::RgbImage::from_fn(48, 32, |x, y| {
            image::Rgb([(x * 5) as u8, (y * 7) as u8, ((x + y) * 3) as u8])
        }));
        let (w, h) = run_upscale(&img, &target, 4, UpscaleOutFmt::Png, &paths)
            .expect("upscale runs on GPU");
        assert_eq!((w, h), (192, 128));
        assert!(target.is_file());
        assert_eq!(image::image_dimensions(&target).unwrap(), (192, 128));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
