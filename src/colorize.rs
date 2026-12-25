//! AI Photo Colorizer & Quality Restorer (`colorize.rs`):
//!
//! 1. Automatically detects whether a photo is monochrome / single-tint
//!    (grayscale, JPEG-noisy B&W, sepia, cyanotype, monochromatic art) vs.
//!    already full-color (including muted/faded color and selective-color).
//! 2. If monochrome:
//!    - Upscales / denoises with `upscale::run_upscale_to_image` (`4xLSDIRCompactC3`)
//!      so the luminance channel is razor-sharp and free of compression blocking.
//!    - Colorizes with `DDColor` (`ddcolor-tiny-512-mixed.onnx`) via direct
//!      Win32 `LoadLibraryW` + ONNX Runtime C API vtable (`onnxruntime.dll`),
//!      snapping `ab` chroma to the high-res `L` channel using a fast separable
//!      L-guided filter and mild flat-region chroma taming.
//! 3. If already colored:
//!    - Skips colorization and runs high-quality AI quality restoration / upscaling
//!      with `upscale::run_upscale` (no synthetic recoloring).
//! 4. Saves atomically right beside the source image (`<stem>_colorized.<ext>` or
//!    `<stem>_enhanced.<ext>`) without clobbering existing files.

use crate::upscale::{
    choose_upscale_factor, locate_upscaler, run_upscale, run_upscale_to_image,
    strip_extended_prefix, upscale_output_format, UpscaleOutFmt, UpscalerPaths,
};
use image::{DynamicImage, GenericImageView, ImageBuffer, Rgb, Rgba};
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub const MODEL_FILE: &str = "ddcolor-tiny-512-mixed.onnx";
pub const ORT_DLL_FILE: &str = "onnxruntime.dll";
const DD_INPUT_SIZE: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorClassification {
    Monochrome,
    SingleTint,
    Colored,
}

impl ColorClassification {
    pub fn needs_colorize(self) -> bool {
        matches!(self, Self::Monochrome | Self::SingleTint)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColorizerPaths {
    pub dir: PathBuf,
    pub dll: PathBuf,
    pub model: PathBuf,
}

pub fn locate_colorizer_in(candidates: &[PathBuf]) -> Option<ColorizerPaths> {
    for raw_dir in candidates {
        let dir = strip_extended_prefix(raw_dir);
        let dll = dir.join(ORT_DLL_FILE);
        let model = dir.join(MODEL_FILE);
        if dll.is_file() && model.is_file() {
            return Some(ColorizerPaths { dir, dll, model });
        }
    }
    None
}

pub fn locate_colorizer() -> Option<ColorizerPaths> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("colorizer"));
            candidates.push(dir.to_path_buf());
            if let Some(p) = dir.parent().and_then(|d| d.parent()) {
                candidates.push(p.join("colorizer"));
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("colorizer"));
    }
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("colorizer"));
    locate_colorizer_in(&candidates)
}

/// Target path beside `src`:
/// - Monochrome -> `<stem>_colorized.<ext>`
/// - Already colored -> `<stem>_enhanced.<ext>`
///
/// Never overwrites existing files (`_2`, `_3`, ...).
pub fn unique_restore_target(src: &Path, has_alpha: bool, needs_colorize: bool) -> PathBuf {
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
    let tag = if needs_colorize { "colorized" } else { "enhanced" };
    let ext = fmt.ext();
    let first = clean.with_file_name(format!("{stem}_{tag}.{ext}"));
    if !first.exists() {
        return first;
    }
    for n in 2..10_000u32 {
        let cand = clean.with_file_name(format!("{stem}_{tag}_{n}.{ext}"));
        if !cand.exists() {
            return cand;
        }
    }
    clean.with_file_name(format!("{stem}_{tag}_extra.{ext}"))
}

/// Classify whether `img` is monochrome/single-tint or genuinely full-color.
/// Uses a fast 3×3-block-averaged grid sample (suppresses JPEG/scanner RGB noise
/// without smearing fine objects) and opponent-space PCA + circular hue spread.
pub fn classify_image_color(img: &DynamicImage) -> ColorClassification {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return ColorClassification::Monochrome;
    }
    let fallback: Vec<u8>;
    let (px, stride, is_luma): (&[u8], usize, bool) = match img {
        DynamicImage::ImageLuma8(_)
        | DynamicImage::ImageLumaA8(_)
        | DynamicImage::ImageLuma16(_)
        | DynamicImage::ImageLumaA16(_) => (&[], 1, true),
        DynamicImage::ImageRgb8(b) => (b.as_raw(), 3, false),
        DynamicImage::ImageRgba8(b) => (b.as_raw(), 4, false),
        other => {
            fallback = other.to_rgb8().into_raw();
            (&fallback, 3, false)
        }
    };
    if is_luma {
        return ColorClassification::Monochrome;
    }

    let wi = w as usize;
    let hi = h as usize;
    let mut samples: Vec<[f32; 3]> = Vec::new();
    if wi >= 3 && hi >= 3 {
        let sy = ((hi - 2) / 160).max(1);
        let sx = ((wi - 2) / 160).max(1);
        let cap = ((hi - 2) / sy + 1) * ((wi - 2) / sx + 1);
        samples.reserve(cap);
        let mut y = 0usize;
        while y + 2 < hi {
            let mut x = 0usize;
            while x + 2 < wi {
                let mut sr = 0u32;
                let mut sg = 0u32;
                let mut sb = 0u32;
                for dy in 0..3usize {
                    let row = (y + dy) * wi;
                    for dx in 0..3usize {
                        let i = (row + x + dx) * stride;
                        sr += px[i] as u32;
                        sg += px[i + 1] as u32;
                        sb += px[i + 2] as u32;
                    }
                }
                samples.push([sr as f32 / 9.0, sg as f32 / 9.0, sb as f32 / 9.0]);
                x += sx;
            }
            y += sy;
        }
    } else {
        for idx in 0..(wi * hi) {
            let i = idx * stride;
            samples.push([px[i] as f32, px[i + 1] as f32, px[i + 2] as f32]);
        }
    }
    if samples.is_empty() {
        return ColorClassification::Monochrome;
    }

    let total = samples.len() as f32;
    let mut n_c8 = 0usize;
    let mut n_d20 = 0usize;
    let mut n_d45 = 0usize;
    let mut deltas: Vec<f32> = Vec::with_capacity(samples.len());
    let mut sxx = 0.0f64;
    let mut syy = 0.0f64;
    let mut sxy = 0.0f64;
    let mut ux = 0.0f64;
    let mut uy = 0.0f64;

    for &[r, g, b] in &samples {
        let maxc = r.max(g).max(b);
        let minc = r.min(g).min(b);
        let delta = maxc - minc;
        deltas.push(delta);
        if delta > 20.0 {
            n_d20 += 1;
        }
        if delta > 45.0 {
            n_d45 += 1;
        }
        let rg = (r - g) as f64;
        let yb = (0.5 * (r + g) - b) as f64;
        let ch = rg.hypot(yb);
        if ch > 8.0 {
            n_c8 += 1;
            sxx += rg * rg;
            syy += yb * yb;
            sxy += rg * yb;
            ux += rg / ch;
            uy += yb / ch;
        }
    }

    let frac_c8 = n_c8 as f32 / total;
    let frac_d20 = n_d20 as f32 / total;
    let frac_d45 = n_d45 as f32 / total;

    if frac_c8 < 0.015 && frac_d20 < 0.005 {
        return ColorClassification::Monochrome;
    }

    deltas.sort_unstable_by(|a, b| a.total_cmp(b));
    let p99_idx = (((deltas.len() as f32) * 0.99).floor() as usize).min(deltas.len() - 1);
    let p99_d = deltas[p99_idx];

    // Intentional selective color (mostly grayscale with vivid colored subject)
    if frac_c8 < 0.35 && p99_d >= 70.0 && frac_d45 >= 0.008 {
        return ColorClassification::Colored;
    }

    if n_c8 < 16 {
        return ColorClassification::Monochrome;
    }

    let nt = n_c8 as f64;
    let mxx = sxx / nt;
    let myy = syy / nt;
    let mxy = sxy / nt;
    let tr = mxx + myy;
    let disc = ((mxx - myy).powi(2) + 4.0 * mxy * mxy).max(0.0).sqrt();
    let s1 = (0.5 * (tr + disc)).max(0.0).sqrt();
    let s2 = (0.5 * (tr - disc)).max(0.0).sqrt();
    let mrl = (ux / nt).hypot(uy / nt).clamp(1e-6, 1.0);
    let ang_std = (-2.0 * mrl.ln()).max(0.0).sqrt();

    if ang_std < 0.22 && s2 < 3.1 && s1 < 75.0 {
        return ColorClassification::SingleTint;
    }

    ColorClassification::Colored
}

// ---------------------------------------------------------------------------
// Color math: sRGB <-> CIE Lab (D65) + fast separable O(W*H) guided filter
// ---------------------------------------------------------------------------

#[inline]
fn srgb_to_linear(u: f32) -> f32 {
    if u <= 0.04045 {
        u / 12.92
    } else {
        ((u + 0.055) / 1.055).powf(2.4)
    }
}

#[inline]
fn linear_to_srgb(y: f32) -> f32 {
    let y = y.clamp(0.0, 1.0);
    if y <= 0.0031308 {
        12.92 * y
    } else {
        1.055 * y.powf(1.0 / 2.4) - 0.055
    }
}

#[inline]
fn inv_lab_f(f: f32) -> f32 {
    if f > 6.0 / 29.0 {
        f * f * f
    } else {
        (f - 4.0 / 29.0) * (108.0 / 841.0)
    }
}

fn prepare_ddcolor_luminance(img: &DynamicImage) -> (usize, usize, Vec<f32>, Vec<f32>, Vec<f32>) {
    let rgb = img.to_rgb8();
    let w = rgb.width() as usize;
    let h = rgb.height() as usize;
    let raw = rgb.as_raw();
    let n = w * h;
    let mut y_full = Vec::with_capacity(n);
    let mut gray_full = Vec::with_capacity(n);

    // Precompute 256-entry sRGB -> linear LUT for crisp speed on huge images
    let mut lin_lut = [0.0f32; 256];
    for (i, slot) in lin_lut.iter_mut().enumerate() {
        *slot = srgb_to_linear(i as f32 / 255.0);
    }

    for px in raw.as_chunks::<3>().0 {
        let rl = lin_lut[px[0] as usize];
        let gl = lin_lut[px[1] as usize];
        let bl = lin_lut[px[2] as usize];
        let y = 0.2126729 * rl + 0.7151522 * gl + 0.0721750 * bl;
        y_full.push(y);
        gray_full.push(linear_to_srgb(y));
    }

    // Resize gray_full bilinearly to 512x512 and duplicate into NCHW [1, 3, 512, 512]
    let plane = bilinear_resize_plane(&gray_full, w, h, DD_INPUT_SIZE, DD_INPUT_SIZE);
    let side_n = DD_INPUT_SIZE * DD_INPUT_SIZE;
    let mut nchw = Vec::with_capacity(3 * side_n);
    nchw.extend_from_slice(&plane);
    nchw.extend_from_slice(&plane);
    nchw.extend_from_slice(&plane);
    (w, h, y_full, gray_full, nchw)
}

fn bilinear_resize_plane(src: &[f32], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<f32> {
    let mut dst = vec![0.0f32; dw * dh];
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return dst;
    }
    let sx_scale = sw as f32 / dw as f32;
    let sy_scale = sh as f32 / dh as f32;
    for dy in 0..dh {
        let fy = ((dy as f32 + 0.5) * sy_scale - 0.5).clamp(0.0, (sh - 1) as f32);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let wy = fy - y0 as f32;
        let row0 = y0 * sw;
        let row1 = y1 * sw;
        let out_row = dy * dw;
        for dx in 0..dw {
            let fx = ((dx as f32 + 0.5) * sx_scale - 0.5).clamp(0.0, (sw - 1) as f32);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let wx = fx - x0 as f32;
            let v00 = src[row0 + x0];
            let v01 = src[row0 + x1];
            let v10 = src[row1 + x0];
            let v11 = src[row1 + x1];
            let top = v00 + (v01 - v00) * wx;
            let bot = v10 + (v11 - v10) * wx;
            dst[out_row + dx] = top + (bot - top) * wy;
        }
    }
    dst
}

/// Fast separable box filter with edge clamping in O(W*H) time.
fn box_filter_f32(src: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    if w == 0 || h == 0 || r == 0 {
        return src.to_vec();
    }
    let mut tmp = vec![0.0f32; w * h];
    let mut dst = vec![0.0f32; w * h];
    let win = (2 * r + 1) as f32;

    // Horizontal pass
    for y in 0..h {
        let row = &src[y * w..(y + 1) * w];
        let out = &mut tmp[y * w..(y + 1) * w];
        let mut acc = row[0] * (r as f32 + 1.0);
        for dx in 1..=r {
            acc += row[dx.min(w - 1)];
        }
        out[0] = acc / win;
        for (x, slot) in out.iter_mut().enumerate().take(w).skip(1) {
            let add_idx = (x + r).min(w - 1);
            let sub_idx = x.saturating_sub(r + 1);
            acc += row[add_idx] - row[sub_idx];
            *slot = acc / win;
        }
    }

    // Vertical pass (row-by-row accumulator for cache friendliness)
    let mut col_sum = vec![0.0f32; w];
    for x in 0..w {
        col_sum[x] = tmp[x] * (r as f32 + 1.0);
    }
    for dy in 1..=r {
        let ry = dy.min(h - 1) * w;
        for x in 0..w {
            col_sum[x] += tmp[ry + x];
        }
    }
    for x in 0..w {
        dst[x] = col_sum[x] / win;
    }
    for y in 1..h {
        let add_row = (y + r).min(h - 1) * w;
        let sub_row = y.saturating_sub(r + 1) * w;
        let out_row = y * w;
        for x in 0..w {
            col_sum[x] += tmp[add_row + x] - tmp[sub_row + x];
            dst[out_row + x] = col_sum[x] / win;
        }
    }
    dst
}

struct GuideStats<'a> {
    guide: &'a [f32],
    mean_i: &'a [f32],
    var_i: &'a [f32],
    w: usize,
    h: usize,
    r: usize,
    eps: f32,
}

fn guided_filter_with_guide_stats(stats: &GuideStats<'_>, p: &[f32]) -> Vec<f32> {
    let GuideStats {
        guide,
        mean_i,
        var_i,
        w,
        h,
        r,
        eps,
    } = *stats;
    let mean_p = box_filter_f32(p, w, h, r);
    let ip: Vec<f32> = guide.iter().zip(p.iter()).map(|(&i, &pv)| i * pv).collect();
    let corr_ip = box_filter_f32(&ip, w, h, r);
    let mut a = vec![0.0f32; w * h];
    let mut b = vec![0.0f32; w * h];
    for k in 0..(w * h) {
        let cov = corr_ip[k] - mean_i[k] * mean_p[k];
        let ak = cov / (var_i[k] + eps);
        a[k] = ak;
        b[k] = mean_p[k] - ak * mean_i[k];
    }
    let mean_a = box_filter_f32(&a, w, h, r);
    let mean_b = box_filter_f32(&b, w, h, r);
    let mut out = vec![0.0f32; w * h];
    for k in 0..(w * h) {
        out[k] = mean_a[k] * guide[k] + mean_b[k];
    }
    out
}

fn combine_luminance_and_ab(
    y_full: &[f32],
    gray_full: &[f32],
    ab_512: &[f32],
    w: usize,
    h: usize,
    alpha_src: Option<&DynamicImage>,
) -> DynamicImage {
    let n = w * h;
    let plane_sz = DD_INPUT_SIZE * DD_INPUT_SIZE;
    let a_512 = &ab_512[..plane_sz];
    let b_512 = &ab_512[plane_sz..2 * plane_sz];

    let a_bi = bilinear_resize_plane(a_512, DD_INPUT_SIZE, DD_INPUT_SIZE, w, h);
    let b_bi = bilinear_resize_plane(b_512, DD_INPUT_SIZE, DD_INPUT_SIZE, w, h);

    let rad = (w.max(h) as f32 / 256.0).round().clamp(3.0, 10.0) as usize;
    let mean_i = box_filter_f32(gray_full, w, h, rad);
    let ii: Vec<f32> = gray_full.iter().map(|&v| v * v).collect();
    let corr_ii = box_filter_f32(&ii, w, h, rad);
    let var_i: Vec<f32> = corr_ii
        .iter()
        .zip(mean_i.iter())
        .map(|(&c, &m)| (c - m * m).max(0.0))
        .collect();

    let stats = GuideStats {
        guide: gray_full,
        mean_i: &mean_i,
        var_i: &var_i,
        w,
        h,
        r: rad,
        eps: 0.004,
    };
    let a_gf = guided_filter_with_guide_stats(&stats, &a_bi);
    let b_gf = guided_filter_with_guide_stats(&stats, &b_bi);

    // Local flatness (6px window) for fading tiny residual color tints on plain backdrops
    let flat_mean = if rad == 6 {
        mean_i
    } else {
        box_filter_f32(gray_full, w, h, 6)
    };
    let flat_corr = if rad == 6 {
        corr_ii
    } else {
        box_filter_f32(&ii, w, h, 6)
    };

    let mut rgb_out = vec![0u8; n * 3];
    for k in 0..n {
        let y = y_full[k];
        let fy = if y > 216.0 / 24389.0 {
            y.cbrt()
        } else {
            y * (841.0 / 108.0) + 4.0 / 29.0
        };
        let l_star = 116.0 * fy - 16.0;
        let var_l = (flat_corr[k] - flat_mean[k] * flat_mean[k]).max(0.0);
        let flatness = (-var_l / 0.0008).exp();

        let ak = a_gf[k];
        let bk = b_gf[k];
        let chroma = ak.hypot(bk);
        let (a_t, b_t) = if chroma > 1e-4 {
            let thresh = 4.0 + 11.0 * flatness;
            let fade = ((chroma - thresh * 0.35) / (thresh * 0.65).max(1.0)).clamp(0.0, 1.0);
            let l_env =
                (l_star / 16.0).clamp(0.15, 1.0) * ((102.0 - l_star) / 12.0).clamp(0.15, 1.0);
            let new_c = (chroma * 1.02 * fade * l_env).min(56.0);
            let ratio = new_c / chroma;
            (ak * ratio, bk * ratio)
        } else {
            (0.0, 0.0)
        };

        let x = 0.95047 * inv_lab_f(fy + a_t / 500.0);
        let z = 1.08883 * inv_lab_f(fy - b_t / 200.0);

        let r_lin = 3.2404542 * x - 1.5371385 * y - 0.4985314 * z;
        let g_lin = -0.969_266 * x + 1.8760108 * y + 0.0415560 * z;
        let b_lin = 0.0556434 * x - 0.2040259 * y + 1.0572252 * z;

        let idx = k * 3;
        rgb_out[idx] = (linear_to_srgb(r_lin) * 255.0).round().clamp(0.0, 255.0) as u8;
        rgb_out[idx + 1] = (linear_to_srgb(g_lin) * 255.0).round().clamp(0.0, 255.0) as u8;
        rgb_out[idx + 2] = (linear_to_srgb(b_lin) * 255.0).round().clamp(0.0, 255.0) as u8;
    }

    if let Some(alpha_img) = alpha_src {
        let src_rgba = alpha_img.to_rgba8();
        let src_raw = src_rgba.as_raw();
        let mut rgba = vec![0u8; n * 4];
        for k in 0..n {
            let si = k * 3;
            let di = k * 4;
            rgba[di] = rgb_out[si];
            rgba[di + 1] = rgb_out[si + 1];
            rgba[di + 2] = rgb_out[si + 2];
            rgba[di + 3] = src_raw[di + 3];
        }
        let buf = ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(w as u32, h as u32, rgba)
            .expect("rgba size");
        DynamicImage::ImageRgba8(buf)
    } else {
        let buf = ImageBuffer::<Rgb<u8>, Vec<u8>>::from_raw(w as u32, h as u32, rgb_out)
            .expect("rgb size");
        DynamicImage::ImageRgb8(buf)
    }
}

// ---------------------------------------------------------------------------
// Direct Win32 ONNX Runtime C API vtable binding (ORT v16..1.31+, zero crates)
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod ort_ffi {
    use super::*;

    type OrtStatusPtr = *mut c_void;
    type OrtEnvPtr = *mut c_void;
    type OrtSessionPtr = *mut c_void;
    type OrtSessionOptionsPtr = *mut c_void;
    type OrtMemoryInfoPtr = *mut c_void;
    type OrtValuePtr = *mut c_void;
    type OrtAllocatorPtr = *mut c_void;

    #[repr(C)]
    struct OrtApiBase {
        get_api: unsafe extern "system" fn(version: u32) -> *const *const c_void,
        _get_version_string: unsafe extern "system" fn() -> *const c_char,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *const c_void;
    }

    type OrtGetApiBaseFn = unsafe extern "system" fn() -> *const OrtApiBase;

    // Exact Microsoft `OrtApi` vtable slot indices (verified against ORT 1.18..1.31 headers & runtime):
    const IDX_GET_ERROR_MESSAGE: usize = 2;
    const IDX_CREATE_ENV: usize = 3;
    const IDX_CREATE_SESSION: usize = 7;
    const IDX_RUN: usize = 9;
    const IDX_CREATE_SESSION_OPTIONS: usize = 10;
    const IDX_SET_GRAPH_OPT: usize = 23;
    const IDX_SET_INTRA_THREADS: usize = 24;
    const IDX_SET_INTER_THREADS: usize = 25;
    const IDX_GET_INPUT_NAME: usize = 36;
    const IDX_GET_OUTPUT_NAME: usize = 37;
    const IDX_CREATE_TENSOR_WITH_DATA: usize = 49;
    const IDX_GET_TENSOR_DATA: usize = 51;
    const IDX_CREATE_CPU_MEMORY_INFO: usize = 69;
    const IDX_ALLOCATOR_FREE: usize = 76;
    const IDX_GET_DEFAULT_ALLOCATOR: usize = 78;
    const IDX_RELEASE_ENV: usize = 92;
    const IDX_RELEASE_STATUS: usize = 93;
    const IDX_RELEASE_MEMORY_INFO: usize = 94;
    const IDX_RELEASE_SESSION: usize = 95;
    const IDX_RELEASE_VALUE: usize = 96;
    const IDX_RELEASE_SESSION_OPTIONS: usize = 100;
    const IDX_ADD_SESSION_CONFIG_ENTRY: usize = 130;

    type FnGetErrorMessage = unsafe extern "system" fn(OrtStatusPtr) -> *const c_char;
    type FnCreateEnv = unsafe extern "system" fn(c_int, *const c_char, *mut OrtEnvPtr) -> OrtStatusPtr;
    type FnCreateSession = unsafe extern "system" fn(
        OrtEnvPtr,
        *const u16,
        OrtSessionOptionsPtr,
        *mut OrtSessionPtr,
    ) -> OrtStatusPtr;
    type FnRun = unsafe extern "system" fn(
        OrtSessionPtr,
        *const c_void,
        *const *const c_char,
        *const OrtValuePtr,
        usize,
        *const *const c_char,
        usize,
        *mut OrtValuePtr,
    ) -> OrtStatusPtr;
    type FnCreateSessionOptions =
        unsafe extern "system" fn(*mut OrtSessionOptionsPtr) -> OrtStatusPtr;
    type FnSetIntOption = unsafe extern "system" fn(OrtSessionOptionsPtr, c_int) -> OrtStatusPtr;
    type FnGetIoName = unsafe extern "system" fn(
        OrtSessionPtr,
        usize,
        OrtAllocatorPtr,
        *mut *mut c_char,
    ) -> OrtStatusPtr;
    type FnCreateTensorWithData = unsafe extern "system" fn(
        OrtMemoryInfoPtr,
        *mut c_void,
        usize,
        *const i64,
        usize,
        c_int,
        *mut OrtValuePtr,
    ) -> OrtStatusPtr;
    type FnGetTensorData =
        unsafe extern "system" fn(OrtValuePtr, *mut *mut c_void) -> OrtStatusPtr;
    type FnCreateCpuMemInfo =
        unsafe extern "system" fn(c_int, c_int, *mut OrtMemoryInfoPtr) -> OrtStatusPtr;
    type FnAllocatorFree =
        unsafe extern "system" fn(OrtAllocatorPtr, *mut c_void) -> OrtStatusPtr;
    type FnGetDefaultAllocator =
        unsafe extern "system" fn(*mut OrtAllocatorPtr) -> OrtStatusPtr;
    type FnRelease = unsafe extern "system" fn(*mut c_void);
    type FnAddConfigEntry = unsafe extern "system" fn(
        OrtSessionOptionsPtr,
        *const c_char,
        *const c_char,
    ) -> OrtStatusPtr;

    struct OrtApiFns {
        vtable: *const *const c_void,
    }

    // Safety: function pointers inside `OrtApi` table live statically for DLL lifetime.
    unsafe impl Send for OrtApiFns {}
    unsafe impl Sync for OrtApiFns {}

    impl OrtApiFns {
        unsafe fn slot<T: Copy>(&self, idx: usize) -> T {
            let ptr = *self.vtable.add(idx);
            std::mem::transmute_copy(&ptr)
        }

        unsafe fn check(&self, status: OrtStatusPtr) -> Result<(), String> {
            if status.is_null() {
                return Ok(());
            }
            let get_msg: FnGetErrorMessage = self.slot(IDX_GET_ERROR_MESSAGE);
            let rel: FnRelease = self.slot(IDX_RELEASE_STATUS);
            let msg = CStr::from_ptr(get_msg(status))
                .to_string_lossy()
                .into_owned();
            rel(status);
            Err(msg)
        }
    }

    pub struct OrtColorSession {
        api: OrtApiFns,
        env: OrtEnvPtr,
        opts: OrtSessionOptionsPtr,
        sess: OrtSessionPtr,
        mem_info: OrtMemoryInfoPtr,
        alloc: OrtAllocatorPtr,
        in_name_ptr: *mut c_char,
        out_name_ptr: *mut c_char,
        in_name: CString,
        out_name: CString,
        model_path: PathBuf,
    }

    // Safety: ONNX Runtime `Session::Run` with read-only inputs is thread-safe,
    // and we still serialize access via a Mutex around the cached session.
    unsafe impl Send for OrtColorSession {}

    impl Drop for OrtColorSession {
        fn drop(&mut self) {
            unsafe {
                let free_fn: FnAllocatorFree = self.api.slot(IDX_ALLOCATOR_FREE);
                if !self.in_name_ptr.is_null() && !self.alloc.is_null() {
                    let st = free_fn(self.alloc, self.in_name_ptr as *mut c_void);
                    let _ = self.api.check(st);
                }
                if !self.out_name_ptr.is_null() && !self.alloc.is_null() {
                    let st = free_fn(self.alloc, self.out_name_ptr as *mut c_void);
                    let _ = self.api.check(st);
                }
                let rel_mem: FnRelease = self.api.slot(IDX_RELEASE_MEMORY_INFO);
                let rel_sess: FnRelease = self.api.slot(IDX_RELEASE_SESSION);
                let rel_opts: FnRelease = self.api.slot(IDX_RELEASE_SESSION_OPTIONS);
                let rel_env: FnRelease = self.api.slot(IDX_RELEASE_ENV);
                if !self.mem_info.is_null() {
                    rel_mem(self.mem_info);
                }
                if !self.sess.is_null() {
                    rel_sess(self.sess);
                }
                if !self.opts.is_null() {
                    rel_opts(self.opts);
                }
                if !self.env.is_null() {
                    rel_env(self.env);
                }
            }
        }
    }

    impl OrtColorSession {
        fn load(paths: &ColorizerPaths) -> Result<Self, String> {
            let dll_w: Vec<u16> = paths
                .dll
                .to_string_lossy()
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let module = unsafe { LoadLibraryW(dll_w.as_ptr()) };
            if module.is_null() {
                return Err(format!("Could not load {}", paths.dll.display()));
            }
            let sym = CString::new("OrtGetApiBase").unwrap();
            let raw_sym = unsafe { GetProcAddress(module, sym.as_ptr()) };
            if raw_sym.is_null() {
                return Err("OrtGetApiBase export not found in onnxruntime.dll".to_string());
            }
            let get_base: OrtGetApiBaseFn = unsafe { std::mem::transmute(raw_sym) };
            let base = unsafe { get_base() };
            if base.is_null() {
                return Err("OrtGetApiBase returned null".to_string());
            }
            let vtable = unsafe { ((*base).get_api)(16) };
            if vtable.is_null() {
                return Err("ONNX Runtime API v16 unavailable".to_string());
            }
            let api = OrtApiFns { vtable };

            unsafe {
                let mut env: OrtEnvPtr = std::ptr::null_mut();
                let log_id = CString::new("picoSun2").unwrap();
                let create_env: FnCreateEnv = api.slot(IDX_CREATE_ENV);
                api.check(create_env(3, log_id.as_ptr(), &mut env))?;

                let mut opts: OrtSessionOptionsPtr = std::ptr::null_mut();
                let create_opts: FnCreateSessionOptions = api.slot(IDX_CREATE_SESSION_OPTIONS);
                if let Err(e) = api.check(create_opts(&mut opts)) {
                    let rel_env: FnRelease = api.slot(IDX_RELEASE_ENV);
                    rel_env(env);
                    return Err(e);
                }

                let set_graph_opt: FnSetIntOption = api.slot(IDX_SET_GRAPH_OPT);
                let set_intra: FnSetIntOption = api.slot(IDX_SET_INTRA_THREADS);
                let set_inter: FnSetIntOption = api.slot(IDX_SET_INTER_THREADS);
                let add_cfg: FnAddConfigEntry = api.slot(IDX_ADD_SESSION_CONFIG_ENTRY);
                let _ = api.check(set_graph_opt(opts, 99));
                let _ = api.check(set_intra(opts, 0));
                let _ = api.check(set_inter(opts, 1));
                let k_denorm = CString::new("session.set_denormal_as_zero").unwrap();
                let v_denorm = CString::new("1").unwrap();
                let _ = api.check(add_cfg(opts, k_denorm.as_ptr(), v_denorm.as_ptr()));

                let model_w: Vec<u16> = paths
                    .model
                    .to_string_lossy()
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .collect();
                let mut sess: OrtSessionPtr = std::ptr::null_mut();
                let create_sess: FnCreateSession = api.slot(IDX_CREATE_SESSION);
                if let Err(e) = api.check(create_sess(env, model_w.as_ptr(), opts, &mut sess)) {
                    let rel_opts: FnRelease = api.slot(IDX_RELEASE_SESSION_OPTIONS);
                    let rel_env: FnRelease = api.slot(IDX_RELEASE_ENV);
                    rel_opts(opts);
                    rel_env(env);
                    return Err(e);
                }

                let mut alloc: OrtAllocatorPtr = std::ptr::null_mut();
                let get_alloc: FnGetDefaultAllocator = api.slot(IDX_GET_DEFAULT_ALLOCATOR);
                api.check(get_alloc(&mut alloc))?;

                let mut in_name_ptr: *mut c_char = std::ptr::null_mut();
                let mut out_name_ptr: *mut c_char = std::ptr::null_mut();
                let get_in: FnGetIoName = api.slot(IDX_GET_INPUT_NAME);
                let get_out: FnGetIoName = api.slot(IDX_GET_OUTPUT_NAME);
                api.check(get_in(sess, 0, alloc, &mut in_name_ptr))?;
                api.check(get_out(sess, 0, alloc, &mut out_name_ptr))?;
                let in_name = CStr::from_ptr(in_name_ptr).to_owned();
                let out_name = CStr::from_ptr(out_name_ptr).to_owned();

                let mut mem_info: OrtMemoryInfoPtr = std::ptr::null_mut();
                let create_mem: FnCreateCpuMemInfo = api.slot(IDX_CREATE_CPU_MEMORY_INFO);
                api.check(create_mem(1, 0, &mut mem_info))?;

                Ok(Self {
                    api,
                    env,
                    opts,
                    sess,
                    mem_info,
                    alloc,
                    in_name_ptr,
                    out_name_ptr,
                    in_name,
                    out_name,
                    model_path: paths.model.clone(),
                })
            }
        }

        fn run_ab(&mut self, nchw_input: &mut [f32]) -> Result<Vec<f32>, String> {
            let expected_in = 3 * DD_INPUT_SIZE * DD_INPUT_SIZE;
            if nchw_input.len() != expected_in {
                return Err("Invalid DDColor input tensor length".to_string());
            }
            let shape = [1i64, 3, DD_INPUT_SIZE as i64, DD_INPUT_SIZE as i64];
            unsafe {
                let create_tensor: FnCreateTensorWithData =
                    self.api.slot(IDX_CREATE_TENSOR_WITH_DATA);
                let mut in_val: OrtValuePtr = std::ptr::null_mut();
                self.api.check(create_tensor(
                    self.mem_info,
                    nchw_input.as_mut_ptr() as *mut c_void,
                    std::mem::size_of_val(nchw_input),
                    shape.as_ptr(),
                    shape.len(),
                    1, // ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT
                    &mut in_val,
                ))?;

                let in_names = [self.in_name.as_ptr()];
                let out_names = [self.out_name.as_ptr()];
                let in_vals = [in_val];
                let mut out_vals = [std::ptr::null_mut::<c_void>()];
                let run_fn: FnRun = self.api.slot(IDX_RUN);
                let run_res = self.api.check(run_fn(
                    self.sess,
                    std::ptr::null(),
                    in_names.as_ptr(),
                    in_vals.as_ptr(),
                    1,
                    out_names.as_ptr(),
                    1,
                    out_vals.as_mut_ptr(),
                ));

                let rel_val: FnRelease = self.api.slot(IDX_RELEASE_VALUE);
                rel_val(in_val);
                if let Err(e) = run_res {
                    if !out_vals[0].is_null() {
                        rel_val(out_vals[0]);
                    }
                    return Err(e);
                }

                let get_data: FnGetTensorData = self.api.slot(IDX_GET_TENSOR_DATA);
                let mut out_ptr: *mut c_void = std::ptr::null_mut();
                let data_res = self.api.check(get_data(out_vals[0], &mut out_ptr));
                if let Err(e) = data_res {
                    rel_val(out_vals[0]);
                    return Err(e);
                }
                let out_len = 2 * DD_INPUT_SIZE * DD_INPUT_SIZE;
                let slice = std::slice::from_raw_parts(out_ptr as *const f32, out_len);
                let ab = slice.to_vec();
                rel_val(out_vals[0]);
                Ok(ab)
            }
        }
    }

    static CACHED_SESSION: OnceLock<Mutex<Option<OrtColorSession>>> = OnceLock::new();

    pub fn infer_ab(paths: &ColorizerPaths, nchw_input: &mut [f32]) -> Result<Vec<f32>, String> {
        let cell = CACHED_SESSION.get_or_init(|| Mutex::new(None));
        let mut guard = cell
            .lock()
            .map_err(|_| "Colorizer session lock poisoned".to_string())?;
        let need_load = match guard.as_ref() {
            Some(s) => s.model_path != paths.model,
            None => true,
        };
        if need_load {
            *guard = Some(OrtColorSession::load(paths)?);
        }
        guard.as_mut().expect("session").run_ab(nchw_input)
    }
}

#[cfg(not(windows))]
mod ort_ffi {
    use super::*;
    pub fn infer_ab(_paths: &ColorizerPaths, _nchw_input: &mut [f32]) -> Result<Vec<f32>, String> {
        Err("ONNX Runtime colorizer is Windows-only".to_string())
    }
}

/// Colorize `img` in full resolution using DDColor ONNX + L-guided chroma upsampling.
pub fn colorize_image(img: &DynamicImage, paths: &ColorizerPaths) -> Result<DynamicImage, String> {
    let (w, h, y_full, gray_full, mut nchw) = prepare_ddcolor_luminance(img);
    let ab = ort_ffi::infer_ab(paths, &mut nchw)?;
    let alpha_src = img.color().has_alpha().then_some(img);
    Ok(combine_luminance_and_ab(
        &y_full,
        &gray_full,
        &ab,
        w,
        h,
        alpha_src,
    ))
}

/// Full automatic Colorize + Quality Restore pipeline:
/// - Monochrome / single-tint image -> AI quality enhance/upscale + DDColor colorization
/// - Already colored image -> AI quality enhance/upscale only (preserves natural colors)
pub fn run_colorize_or_enhance(
    img: &DynamicImage,
    target: &Path,
    fmt: UpscaleOutFmt,
    upscaler: &UpscalerPaths,
    colorizer: Option<&ColorizerPaths>,
    requested_scale: Option<u8>,
) -> Result<(ColorClassification, u8, u32, u32), String> {
    let class = classify_image_color(img);
    let (w, h) = img.dimensions();
    let scale = choose_upscale_factor(w, h, requested_scale)?;

    if !class.needs_colorize() {
        let (ow, oh) = run_upscale(img, target, scale, fmt, upscaler)?;
        return Ok((class, scale, ow, oh));
    }

    let col_paths = colorizer
        .ok_or_else(|| "Colorizer model missing (colorizer/ddcolor-tiny-512-mixed.onnx)".to_string())?;

    // Upscale luminance cleanly first so DDColor and L-guided chroma snap to sharp edges.
    let upscaled = run_upscale_to_image(img, scale, upscaler)?;
    let colorized = colorize_image(&upscaled, col_paths)?;
    let (ow, oh) = colorized.dimensions();
    save_restored_atomically(&colorized, target, fmt)?;
    Ok((class, scale, ow, oh))
}

fn save_restored_atomically(
    img: &DynamicImage,
    target: &Path,
    fmt: UpscaleOutFmt,
) -> Result<(), String> {
    let clean = strip_extended_prefix(target);
    let parent = clean
        .parent()
        .ok_or_else(|| "Invalid output path".to_string())?;
    let id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    let stage = parent.join(format!(".p2_col_tmp_{}_{}.{}", std::process::id(), id, fmt.ext()));

    let write_res = match fmt {
        UpscaleOutFmt::Jpg => (|| -> Result<(), String> {
            let f = std::fs::File::create(&stage).map_err(|e| e.to_string())?;
            let mut w = std::io::BufWriter::new(f);
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut w, 98);
            let rgb = img.to_rgb8();
            enc.encode(
                rgb.as_raw(),
                rgb.width(),
                rgb.height(),
                image::ExtendedColorType::Rgb8,
            )
            .map_err(|e| e.to_string())
        })(),
        UpscaleOutFmt::Webp | UpscaleOutFmt::Png => img.save(&stage).map_err(|e| e.to_string()),
    };
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&stage);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&stage, &clean) {
        let _ = std::fs::remove_file(&stage);
        return Err(format!("Could not save {}: {e}", clean.display()));
    }
    Ok(())
}

/// Preview helper so UI tooltips/menu know what action this button will take when `img` is available.
pub fn locate_both() -> (Option<UpscalerPaths>, Option<ColorizerPaths>) {
    (locate_upscaler(), locate_colorizer())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_detects_grayscale_sepia_and_full_color() {
        let bw = DynamicImage::ImageRgb8(ImageBuffer::from_fn(96, 96, |x, y| {
            let v = ((x * 2 + y) % 255) as u8;
            Rgb([v, v, v])
        }));
        assert_eq!(classify_image_color(&bw), ColorClassification::Monochrome);

        let sepia = DynamicImage::ImageRgb8(ImageBuffer::from_fn(96, 96, |x, y| {
            let v = ((x + y) % 180 + 30) as f32;
            Rgb([
                (v * 1.08 + 10.0).clamp(0.0, 255.0) as u8,
                (v * 0.98 + 3.0).clamp(0.0, 255.0) as u8,
                (v * 0.80 - 4.0).clamp(0.0, 255.0) as u8,
            ])
        }));
        assert_eq!(classify_image_color(&sepia), ColorClassification::SingleTint);

        let color = DynamicImage::ImageRgb8(ImageBuffer::from_fn(96, 96, |x, y| {
            if x < 48 {
                Rgb([210, 95, 65])
            } else if y < 48 {
                Rgb([55, 165, 95])
            } else {
                Rgb([65, 120, 210])
            }
        }));
        assert_eq!(classify_image_color(&color), ColorClassification::Colored);
    }

    #[test]
    fn classify_preserves_selective_color_as_colored() {
        let img = DynamicImage::ImageRgb8(ImageBuffer::from_fn(100, 100, |x, y| {
            if x < 24 && y < 24 {
                Rgb([220, 35, 35])
            } else {
                let v = ((x + y) % 200) as u8;
                Rgb([v, v, v])
            }
        }));
        assert_eq!(classify_image_color(&img), ColorClassification::Colored);
    }

    #[test]
    fn unique_restore_target_uses_colorized_vs_enhanced_without_clobbering() {
        let dir = std::env::temp_dir().join("p2_restore_target_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("old family.jpg");
        std::fs::write(&src, b"src").unwrap();

        let c1 = unique_restore_target(&src, false, true);
        assert_eq!(c1, dir.join("old family_colorized.jpg"));
        std::fs::write(&c1, b"1").unwrap();
        let c2 = unique_restore_target(&src, false, true);
        assert_eq!(c2, dir.join("old family_colorized_2.jpg"));

        let e1 = unique_restore_target(&src, false, false);
        assert_eq!(e1, dir.join("old family_enhanced.jpg"));
        std::fs::write(&e1, b"1").unwrap();
        let e2 = unique_restore_target(&src, false, false);
        assert_eq!(e2, dir.join("old family_enhanced_2.jpg"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn guided_filter_constant_input_returns_exact_constant() {
        let guide: Vec<f32> = (0..64 * 64).map(|i| (i % 64) as f32 / 64.0).collect();
        let p = vec![17.5f32; 64 * 64];
        let mean_i = box_filter_f32(&guide, 64, 64, 4);
        let ii: Vec<f32> = guide.iter().map(|&v| v * v).collect();
        let corr_ii = box_filter_f32(&ii, 64, 64, 4);
        let var_i: Vec<f32> = corr_ii
            .iter()
            .zip(mean_i.iter())
            .map(|(&c, &m)| (c - m * m).max(0.0))
            .collect();
        let stats = GuideStats {
            guide: &guide,
            mean_i: &mean_i,
            var_i: &var_i,
            w: 64,
            h: 64,
            r: 4,
            eps: 0.004,
        };
        let out = guided_filter_with_guide_stats(&stats, &p);
        for v in out {
            assert!((v - 17.5).abs() < 1e-3, "got {v}");
        }
    }

    #[test]
    fn run_colorize_or_enhance_end_to_end_handles_bw_and_color_paths() {
        let (Some(up), Some(col)) = locate_both() else {
            return;
        };
        if std::env::var_os("GITHUB_ACTIONS").is_some() {
            // Hosted CI runners lack a Vulkan GPU (`Invalid GPU Device`), so skip GPU e2e there;
            // still exercise DDColor CPU ONNX inference directly below.
            let bw = DynamicImage::ImageRgb8(ImageBuffer::from_fn(48, 32, |x, y| {
                let v = ((x * 4 + y * 5) % 240) as u8;
                Rgb([v, v, v])
            }));
            let colorized = colorize_image(&bw, &col)
                .expect("ddcolor CPU inference works in CI");
            assert_eq!((colorized.width(), colorized.height()), (48, 32));
            return;
        }
        let dir = std::env::temp_dir().join("p2_col_restore_e2e_یونیکد");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Grayscale input -> upscale 4x AND colorize!
        let bw = DynamicImage::ImageRgb8(ImageBuffer::from_fn(48, 32, |x, y| {
            let v = ((x * 4 + y * 5) % 240) as u8;
            Rgb([v, v, v])
        }));
        let bw_src = dir.join("قدیمی.png");
        let bw_out = unique_restore_target(&bw_src, false, true);
        let (cls1, scale1, w1, h1) =
            run_colorize_or_enhance(&bw, &bw_out, UpscaleOutFmt::Png, &up, Some(&col), None)
                .expect("bw colorize+upscale");
        assert_eq!(cls1, ColorClassification::Monochrome);
        assert_eq!(scale1, 4);
        assert_eq!((w1, h1), (192, 128));
        assert!(bw_out.is_file());

        // 2. Full-color input -> ONLY enhance/upscale (skip DDColor) and preserve hues!
        let col_img = DynamicImage::ImageRgb8(ImageBuffer::from_fn(48, 32, |x, _| {
            if x < 24 {
                Rgb([220, 40, 40])
            } else {
                Rgb([40, 80, 220])
            }
        }));
        let col_src = dir.join("رنگی.png");
        let col_out = unique_restore_target(&col_src, false, false);
        let (cls2, scale2, w2, h2) =
            run_colorize_or_enhance(&col_img, &col_out, UpscaleOutFmt::Png, &up, Some(&col), None)
                .expect("color enhance-only");
        assert_eq!(cls2, ColorClassification::Colored);
        assert_eq!(scale2, 4);
        assert_eq!((w2, h2), (192, 128));
        let loaded = image::open(&col_out).unwrap().to_rgb8();
        let left_px = loaded.get_pixel(20, 64).0;
        let right_px = loaded.get_pixel(160, 64).0;
        assert!(left_px[0] > left_px[2] + 80, "red preserved: {left_px:?}");
        assert!(right_px[2] > right_px[0] + 80, "blue preserved: {right_px:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
