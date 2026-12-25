//! picoSun2 viewer — one file. Folder scan, decode cache, egui UI with strip.
//! Feature parity with the picoSun session, minus the bugs we paid for.

use crate::exif::{read_exif_info, ExifInfo};
use crate::win32;
use eframe::egui;
use image::DynamicImage;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SETTLE: Duration = Duration::from_millis(220);
const TILE_FALLBACK_DELAY: Duration = Duration::from_millis(220);
const NOTCH: f32 = 40.0; // egui Options::line_scroll_speed: one wheel notch in points
const FADE: f32 = 0.18; // crossfade seconds

/// Premultiplied crossfade tints for `egui_glow` (`FRAMEBUFFER_SRGB` disabled,
/// `GL_ONE / GL_ONE_MINUS_SRC_ALPHA`): RGB must scale linearly with alpha so
/// `prev_srgb * (1 - t) + next_srgb * t` stays at constant luminance without
/// `from_rgba_unmultiplied`'s gamma-curve overbrightness spike.
fn crossfade_tints(progress: f32) -> (egui::Color32, egui::Color32) {
    let t = progress.clamp(0.0, 1.0);
    let beta = (t * 255.0).round() as u8;
    let alpha = 255u8.saturating_sub(beta);
    (
        egui::Color32::from_rgba_premultiplied(alpha, alpha, alpha, alpha),
        egui::Color32::from_rgba_premultiplied(beta, beta, beta, beta),
    )
}

fn premul_tint(rgb: [u8; 3], scale: u8) -> egui::Color32 {
    let s = scale as u16;
    egui::Color32::from_rgba_premultiplied(
        ((rgb[0] as u16 * s) / 255) as u8,
        ((rgb[1] as u16 * s) / 255) as u8,
        ((rgb[2] as u16 * s) / 255) as u8,
        scale,
    )
}
const TILE: f32 = 49.0; // Picasa strip tile height
const BAR: f32 = 26.0; // info bar above the strip
const CHIP_W: f32 = 40.0; // floating button, top-right of the window
const CHIP_H: f32 = 30.0;
const CHIP_GAP: f32 = 8.0;
const TOAST_TTL: Duration = Duration::from_millis(2200);
const SLIDESHOW_INTERVAL: Duration = Duration::from_millis(3500);
const PARALLEL_THRESHOLD: usize = 262_144; // 512x512: skip rayon overhead on tiny thumbs

/// Master photo texture options: linear magnification + mipmapped minification
/// so 26MP photos fitted on 1080p stay crisp without moire/shimmer.
fn master_tex_opts() -> egui::TextureOptions {
    egui::TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear))
}

/// Geometry of the floating buttons. Top row: leave fullscreen, close.
/// Bottom row: colorize & enhance, upscale, auto-enhance, rotate counter-clockwise, rotate clockwise.
///
/// `update()` needs the same rects to keep photo clicks off the buttons, so
/// the geometry lives here instead of inside `paint()`.
fn chip_rects(area: egui::Rect) -> [egui::Rect; 7] {
    let c2 = area.right() - CHIP_GAP - CHIP_W;
    let c1 = c2 - CHIP_GAP - CHIP_W;
    let c0 = c1 - CHIP_GAP - CHIP_W;
    let c_up = c0 - CHIP_GAP - CHIP_W;
    let c_col = c_up - CHIP_GAP - CHIP_W;
    let y2 = CHIP_GAP * 2.0 + CHIP_H;
    let at = |x: f32, y: f32| {
        egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(CHIP_W, CHIP_H))
    };
    // [leave-fs, close, rot-ccw, rot-cw, auto-enhance, upscale, colorize-restore]
    [
        at(c1, CHIP_GAP),
        at(c2, CHIP_GAP),
        at(c1, y2),
        at(c2, y2),
        at(c0, y2),
        at(c_up, y2),
        at(c_col, y2),
    ]
}

/// Everything the floating buttons cover — a click in here is a button, never a
/// click on the photo underneath it.
fn chips_rect(area: egui::Rect) -> egui::Rect {
    let r = chip_rects(area);
    r[0].union(r[6]).union(r[3])
}

const IMAGE_EXTS: &[&str] = &[
    "jpg", "jpeg", "jpe", "jfif", "png", "gif", "webp", "bmp", "dib", "tif", "tiff", "ico",
    "cur", "tga", "ppm", "pgm", "pbm", "pnm", "qoi", "dds", "hdr", "exr", "avif", "jp2",
    "jxl", "heic", "heif", "hif", "psd", "pcx", "svg", "svgz", "xpm", "xbm", "psb",
    // RAW: listed so folders sort right; decode falls through with a clear error.
    "arw", "cr2", "cr3", "crw", "dng", "nef", "nrw", "orf", "raf", "rw2", "raw", "erf",
    "3fr", "fff", "gpr", "iiq", "kdc", "mrw", "pef", "rwl", "srw", "x3f", "bay", "cap",
    "dcr", "dcs", "k25", "mdc", "mef", "mos", "ptx", "pxn", "r3d", "sr2", "srf", "ari",
    "drf", "eip", "obm", "rwz",
];

/// Cache files live in a hidden `<dir>/.p2cache/` subfolder — anything
/// inside it is not a photo. The folder scan must skip it or the filmstrip
/// fills with cached PNGs instead of real photos.
fn is_cache_sidecar(p: &Path) -> bool {
    p.parent()
        .and_then(|d| d.file_name())
        .and_then(|n| n.to_str())
        .map(|n| n == ".p2cache")
        .unwrap_or(false)
}

fn is_image(p: &Path) -> bool {
    if is_cache_sidecar(p) {
        return false;
    }
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| IMAGE_EXTS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// RAW formats rawler 0.8 actually decodes (GoPro GPR & friends stay
/// plain "unsupported" errors instead of lying about support).
const RAW_DECODE_EXTS: &[&str] = &[
    "3fr", "ari", "arw", "cr2", "cr3", "crw", "dcs", "dcr", "dng", "erf", "iiq", "kdc",
    "mef", "mos", "mrw", "nef", "nrw", "orf", "pef", "raf", "rw2", "srw", "x3f",
];

fn is_raw(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| RAW_DECODE_EXTS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// Explorer-style natural sort: digit runs compare numerically (pic2 < pic10).
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    // ponytail: digit-run chunks only; close enough to Explorer without a locale table
    let (mut ia, mut ib) = (0usize, 0usize);
    let (ba, bb) = (a.as_bytes(), b.as_bytes());
    while ia < ba.len() && ib < bb.len() {
        if ba[ia].is_ascii_digit() && bb[ib].is_ascii_digit() {
            let na = ba[ia..].iter().take_while(|c| c.is_ascii_digit()).count();
            let nb = bb[ib..].iter().take_while(|c| c.is_ascii_digit()).count();
            let va: u64 =
                std::str::from_utf8(&ba[ia..ia + na]).unwrap_or("").parse().unwrap_or(0);
            let vb: u64 =
                std::str::from_utf8(&bb[ib..ib + nb]).unwrap_or("").parse().unwrap_or(0);
            if va != vb {
                return va.cmp(&vb);
            }
            ia += na;
            ib += nb;
        } else {
            match ba[ia].to_ascii_lowercase().cmp(&bb[ib].to_ascii_lowercase()) {
                std::cmp::Ordering::Equal => {
                    ia += 1;
                    ib += 1;
                }
                o => return o,
            }
        }
    }
    (ba.len() - ia).cmp(&(bb.len() - ib))
}

#[derive(Default, PartialEq, Clone, Copy)]
enum ZoomMode {
    #[default]
    Fit,
    Fill,
    Width,
    Height,
    Actual,
}

struct Zoom {
    mode: ZoomMode,
    scale: f32,
    offset: egui::Vec2,
    locked: bool, // Lock Zoom (L): a landing keeps the user's scale
}

impl Default for Zoom {
    fn default() -> Self {
        // derive(Default) would give scale=0.0 (f32 default) → fit_rect
        // multiplies by 0 → zero-size rect → photo invisible (the "black photos")
        Self {
            mode: ZoomMode::Fit,
            scale: 1.0,
            offset: egui::Vec2::ZERO,
            locked: false,
        }
    }
}

struct AnimFrame {
    tex: egui::TextureHandle,
    raw: egui::ColorImage,
    delay: Duration,
}

struct AnimData {
    path: PathBuf,
    frames: Vec<AnimFrame>,
    current: usize,
    playing: bool,
    next_at: Instant,
}

enum DialogResult {
    Open(Option<PathBuf>),
    SaveAs(Option<PathBuf>),
    UpscaleSaveAs(Option<PathBuf>, Option<u8>),
    ColorRestoreSaveAs(Option<PathBuf>, Option<u8>),
}

enum BgResult {
    Saved {
        src: Option<PathBuf>,
        target: PathBuf,
        baked: Arc<DynamicImage>,
        overwrote: bool,
        res: Result<(), String>,
    },
    Upscaled {
        src: Option<PathBuf>,
        target: PathBuf,
        res: Result<(u32, u32), String>,
    },
    ColorRestored {
        src: Option<PathBuf>,
        target: PathBuf,
        res: Result<(crate::colorize::ColorClassification, u8, u32, u32), String>,
    },
    Deleted {
        path: PathBuf,
        name: String,
        res: Result<(), String>,
    },
    Copied(Result<(), String>),
    PastedPath(PathBuf),
    PastedImage(Arc<DynamicImage>, egui::ColorImage),
    Noop,
}

pub struct App {
    folder: Vec<PathBuf>,
    index: usize,
    tex: Option<egui::TextureHandle>,      // settled photo
    prev_tex: Option<egui::TextureHandle>, // fading-out photo (old fades OUT on top)
    shown_path: Option<PathBuf>,
    prev_path: Option<PathBuf>,
    wait_start: Option<Instant>,
    backdrop_fade: Option<(PathBuf, Instant)>,
    fade: Option<Instant>,
    zoom: Zoom,
    error: Option<String>,
    toast: Option<(String, Instant)>,
    pick_mode: bool, // Color Picker armed (K)
    rot: u8,         // 0/1/2/3 × 90° (R key, session: rotate)
    flipped: bool,   // H key flips horizontally
    frame: usize,    // multi-frame index (GIF etc.)
    enh: bool,       // auto-enhance on (E key / sun chip) — session, saves baked
    // wheel paging: bank notches during a burst; settle lands the last one
    banked: i32,
    wheel_points: f32, // strip scroll: accumulate egui's smoothed points, step per notch
    last_notch: Instant,
    strip_hover: bool,
    strip_on: bool,     // Ctrl+T shows/hides the strip (old viewer parity)
    drag_accum: f32,    // pixels dragged this press: click toggles only if tiny
    menu_at: Option<egui::Pos2>, // right-click context menu anchor
    thumbs: HashMap<PathBuf, egui::TextureHandle>,
    // ponytail: queued-but-not-yet-decoded tiles. Without this the preload
    // loop re-spawned every in-flight tile every frame (60/s × 30 tiles),
    // flooding the tile pool so later tiles never decoded.
    queued_tiles: HashSet<PathBuf>,
    inflight_tiles: HashSet<PathBuf>,
    prefetching: HashSet<PathBuf>, // neighbours decoding ahead of the wheel
    decoding: Option<PathBuf>,
    tile_rx: Receiver<(PathBuf, Result<Arc<DynamicImage>, String>)>,
    tile_tx: Sender<(PathBuf, Result<Arc<DynamicImage>, String>)>,
    master_rx: Receiver<(PathBuf, Result<egui::ColorImage, String>)>,
    master_tx: Sender<(PathBuf, Result<egui::ColorImage, String>)>,
    master_tex: Vec<(PathBuf, egui::TextureHandle)>, // uploaded masters, LRU-4
    info_size: u64, // file size for the info bar: stat once, not per frame
    show_info: bool,
    exif: Option<(PathBuf, ExifInfo)>,
    exif_pending: HashSet<PathBuf>,
    exif_tx: Sender<(PathBuf, ExifInfo)>,
    exif_rx: Receiver<(PathBuf, ExifInfo)>,
    anim: Option<AnimData>,
    anim_pending: HashSet<PathBuf>,
    anim_tx: Sender<(PathBuf, Vec<(egui::ColorImage, Duration)>)>,
    anim_rx: Receiver<(PathBuf, Vec<(egui::ColorImage, Duration)>)>,
    confirm_delete: Option<PathBuf>,
    slideshow: Option<Instant>,
    dialog_open: bool,
    dialog_tx: Sender<DialogResult>,
    dialog_rx: Receiver<DialogResult>,
    bg_ops: usize,
    bg_tx: Sender<BgResult>,
    bg_rx: Receiver<BgResult>,
    upscaling: Option<PathBuf>,
    color_restoring: Option<PathBuf>,
    clipboard_img: Option<Arc<DynamicImage>>,
    last_title: String,
    last_ctx: Option<egui::Context>, // stashed each update for retexture()
}

impl App {
    pub fn new(_cc: &eframe::CreationContext<'_>, start: Option<String>) -> Self {
        // thumb decodes can saturate rayon's global pool — leave one core
        // for the UI thread (build_global fails harmlessly if already built)
        let _ = rayon::ThreadPoolBuilder::new()
            .num_threads(
                std::thread::available_parallelism()
                    .map(|n| n.get().saturating_sub(1).max(1))
                    .unwrap_or(3),
            )
            .build_global();
        let (tile_tx, tile_rx) = channel();
        let (master_tx, master_rx) = channel();
        let (exif_tx, exif_rx) = channel();
        let (anim_tx, anim_rx) = channel();
        let (dialog_tx, dialog_rx) = channel();
        let (bg_tx, bg_rx) = channel();
        let mut app = Self {
            folder: vec![],
            index: 0,
            tex: None,
            prev_tex: None,
            shown_path: None,
            prev_path: None,
            wait_start: None,
            backdrop_fade: None,
            fade: None,
            zoom: Zoom::default(),
            error: None,
            toast: None,
            pick_mode: false,
            rot: 0,
            flipped: false,
            frame: 0,
            banked: 0,
            wheel_points: 0.0,
            last_notch: Instant::now(),
            strip_hover: false,
            strip_on: true,
            queued_tiles: HashSet::new(),
            inflight_tiles: HashSet::new(),
            prefetching: HashSet::new(),
            drag_accum: 0.0,
            menu_at: None,
            thumbs: HashMap::new(),
            decoding: None,
            tile_rx,
            tile_tx,
            master_rx,
            master_tx,
            master_tex: vec![],
            enh: false,
            info_size: 0,
            show_info: false,
            exif: None,
            exif_pending: HashSet::new(),
            exif_tx,
            exif_rx,
            anim: None,
            anim_pending: HashSet::new(),
            anim_tx,
            anim_rx,
            confirm_delete: None,
            slideshow: None,
            dialog_open: false,
            dialog_tx,
            dialog_rx,
            bg_ops: 0,
            bg_tx,
            bg_rx,
            upscaling: None,
            color_restoring: None,
            clipboard_img: None,
            last_title: String::from("picoSun2"),
            last_ctx: None,
        };
        if let Some(p) = start {
            app.open(&p);
        }
        app
    }

    // ------------------------------------------------------------------ state

    fn current(&self) -> Option<&Path> {
        if self.clipboard_img.is_some() {
            return None;
        }
        self.folder.get(self.index).map(|p| p.as_path())
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    fn reset_photo_state(&mut self) {
        self.rot = 0;
        self.flipped = false;
        self.enh = false;
        self.frame = 0;
        self.pick_mode = false;
        self.anim = None;
        self.confirm_delete = None;
        self.clipboard_img = None;
    }

    /// Re-read the folder, Explorer order, photos only.
    fn rescan(&mut self, anchor: &Path) {
        let dir = anchor.parent().unwrap_or(Path::new("."));
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| p.is_file() && is_image(p))
                    .collect()
            })
            .unwrap_or_default();
        files.sort_by(|a, b| {
            natural_cmp(
                &a.file_name().unwrap_or_default().to_string_lossy(),
                &b.file_name().unwrap_or_default().to_string_lossy(),
            )
        });
        self.folder = files;
        self.index = self.folder.iter().position(|p| p == anchor).unwrap_or(0);
        self.queued_tiles.clear(); // new folder: in-flight queues are stale
        self.inflight_tiles.clear();
        self.prefetching.clear();
        self.exif_pending.clear();
        self.anim_pending.clear();
    }

    /// Explicit open (arg, double-click, drop): instant-first.
    fn open(&mut self, path: &str) {
        let path = match std::fs::canonicalize(path) {
            Ok(p) => p,
            Err(e) => {
                self.error = Some(format!("{}: {}", path, e));
                return;
            }
        };
        if !path.is_file() {
            self.error = Some(format!("not a file: {}", path.display()));
            return;
        }
        self.clipboard_img = None;
        self.rescan(&path);
        self.show_current();
    }

    fn present_tex(&mut self, tex: egui::TextureHandle, path: Option<PathBuf>, animate: bool) {
        self.wait_start = None;
        self.backdrop_fade = None;
        if animate {
            let same = self.tex.as_ref().is_some_and(|cur| cur.id() == tex.id());
            if same {
                self.prev_tex = None;
                self.prev_path = None;
                self.fade = None;
            } else {
                self.prev_tex = self.tex.take();
                self.prev_path = self.shown_path.take();
                self.fade = self.prev_tex.as_ref().map(|_| Instant::now());
            }
        } else {
            self.prev_tex = None;
            self.prev_path = None;
            self.fade = None;
        }
        self.tex = Some(tex);
        self.shown_path = path;
    }

    /// Show the current index: fit landing, master decode queued on worker.
    fn show_current(&mut self) {
        self.reset_photo_state();
        let Some(p) = self.current().map(|p| p.to_path_buf()) else { return };
        self.error = None;
        self.info_size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
        if !self.zoom.locked {
            // landing = fit view, fresh pan (Lock Zoom keeps the user's scale)
            self.zoom.mode = ZoomMode::Fit;
            self.zoom.scale = 1.0;
            self.zoom.offset = egui::Vec2::ZERO;
        }
        if !self.thumbs.contains_key(&p) {
            self.queue_thumb(p.clone());
        }
        self.queue_exif(p.clone());
        self.queue_anim(p.clone());
        if let Some(h) = self.cached_master(&p) {
            // uploaded already this session: land instantly, no decode wait
            self.decoding = None;
            self.present_tex(h, Some(p), true);
            self.prefetch_neighbors();
            return;
        }
        self.decoding = Some(p);
        self.wait_start = Some(Instant::now());
        if let Some(path) = self.decoding.clone() {
            spawn_master(path, self.master_tx.clone());
        }
    }

    fn queue_exif(&mut self, p: PathBuf) {
        if self.exif.as_ref().is_some_and(|(q, _)| q == &p)
            || !self.exif_pending.insert(p.clone())
        {
            return;
        }
        static EXIF_POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
        let pool = EXIF_POOL.get_or_init(|| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(2)
                .thread_name(|i| format!("p2-exif-{i}"))
                .build()
                .unwrap_or_else(|e| {
                    eprintln!("exif pool build failed ({e}); 1-thread fallback");
                    rayon::ThreadPoolBuilder::new()
                        .num_threads(1)
                        .build()
                        .unwrap_or_else(|_| panic!("exif pool"))
                })
        });
        let tx = self.exif_tx.clone();
        let raw = is_raw(&p);
        let wake = self.last_ctx.clone();
        pool.spawn(move || {
            let info = read_exif_info(&p, raw);
            let _ = tx.send((p, info));
            if let Some(c) = wake {
                c.request_repaint();
            }
        });
    }

    fn queue_anim(&mut self, p: PathBuf) {
        if !maybe_animated(&p) || !self.anim_pending.insert(p.clone()) {
            return;
        }
        let tx = self.anim_tx.clone();
        let wake = self.last_ctx.clone();
        std::thread::spawn(move || {
            let frames = decode_anim_frames(&p).unwrap_or_default();
            let _ = tx.send((p, frames));
            if let Some(c) = wake {
                c.request_repaint();
            }
        });
    }

    /// Uploaded master textures: paging back shows the photo at once
    /// (no re-decode, no re-upload — the per-landing stutter).
    fn cached_master(&self, p: &Path) -> Option<egui::TextureHandle> {
        self.master_tex.iter().find(|(q, _)| q == p).map(|(_, h)| h.clone())
    }

    fn put_master(&mut self, p: PathBuf, h: egui::TextureHandle) {
        self.master_tex.retain(|(q, _)| q != &p);
        // LRU-4: each master is a full-res 71MB texture — 8 of them was
        // 570MB of VRAM. 4 keeps paging back instant without the blowup.
        if self.master_tex.len() >= 4 {
            let _ = self.master_tex.remove(0); // dropping the handle evicts the texture
        }
        self.master_tex.push((p, h));
    }

    /// Warm the two neighbours' masters right after the current photo
    /// lands, so paging with the wheel becomes a texture upload instead of
    /// a decode. Bounded: one decode per neighbour, no disk-cache write,
    /// and the pool's own threads (never the UI thread).
    fn prefetch_neighbors(&mut self) {
        for d in [1i32, -1] {
            let i = self.index as i32 + d;
            if i < 0 || i as usize >= self.folder.len() {
                continue;
            }
            let p = self.folder[i as usize].clone();
            if self.master_tex.iter().any(|(q, _)| q == &p) {
                continue;
            }
            if self.decoding.as_deref() == Some(p.as_path()) {
                continue;
            }
            if !self.prefetching.insert(p.clone()) {
                continue;
            }
            spawn_prefetch(p, self.master_tx.clone());
        }
    }

    /// Decode one small tile on the worker pool (never blocks the UI).
    fn queue_thumb(&mut self, path: PathBuf) {
        // ponytail: dedupe on BOTH decoded and in-flight. No logging here —
        // this runs once per tile per frame during preload, and a file open
        // per call was costing ~1800 opens/sec on a 87-photo folder.
        if self.thumbs.contains_key(&path) || !self.queued_tiles.insert(path.clone()) {
            return;
        }
        self.inflight_tiles.insert(path.clone());
        let tx = self.tile_tx.clone();
        // ponytail: TILES go to a SEPARATE pool sized to the CPU. On V: each
        // tile is a full 5184x3456 decode (~400ms); 2 threads meant 87 tiles
        // took 17s and the strip stayed black mid-scroll. Wider pool fills
        // the visible window in ~2s while the master keeps its own pool.
        static TILE_POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
        let pool = TILE_POOL.get_or_init(|| {
            match rayon::ThreadPoolBuilder::new()
                .num_threads(std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(4, 8))
                .thread_name(|i| format!("p2-tile-{i}"))
                .build()
            {
                Ok(p) => p,
                // ponytail: a fan-out build failure degrades to the global pool;
                // a once-poisoned OnceLock would strand every tile forever.
                Err(e) => {
                    eprintln!("tile pool build failed ({e}); global pool fallback");
                    rayon::ThreadPoolBuilder::new().build().unwrap_or_else(|_| panic!("global pool"))
                }
            }
        });
        pool.spawn(move || {
            // read_thumb already returns the 147px preview (and caches it)
            let img = read_thumb(&path).map(Arc::new);
            let _ = tx.send((path, img.map_err(|e| e.to_string())));
        });
    }

    fn step(&mut self, delta: i32) {
        if self.folder.len() < 2 {
            return;
        }
        let n = self.folder.len() as i32;
        let next = (self.index as i32 + delta).clamp(0, n - 1) as usize;
        if next != self.index {
            self.index = next; // hard stop at folder edges
            self.show_current();
        }
    }

    /// Wheel paging, session contract: one notch = one photo, hard stop at
    /// edges. Each notch moves instantly on the cached tile; the full master
    /// decodes only once the wheel settles (see update()).
    fn wheel(&mut self, delta: i32) {
        if self.folder.len() < 2 {
            return;
        }
        self.wheel_step(delta.signum());
        self.banked += delta;
        self.last_notch = Instant::now();
    }

    /// Light step: move the index and show the cached tile now (~0ms).
    /// No master decode here — the settle handler queues exactly one.
    fn wheel_step(&mut self, delta: i32) {
        let n = self.folder.len() as i32;
        let next = (self.index as i32 + delta).clamp(0, n - 1) as usize;
        if next == self.index {
            return; // hard stop at folder edges
        }
        self.reset_photo_state();
        self.index = next;
        self.error = None;
        if !self.zoom.locked {
            self.zoom.mode = ZoomMode::Fit;
            self.zoom.scale = 1.0;
            self.zoom.offset = egui::Vec2::ZERO;
        }
        let p = self.folder[self.index].clone();
        self.info_size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
        self.queue_exif(p.clone());
        self.wait_start = None;
        if !self.thumbs.contains_key(&p) {
            self.queue_thumb(p.clone());
        } else if let Some(tile) = self.thumbs.get(&p).cloned() {
            // instant feedback: show the tile until the master lands
            self.present_tex(tile, Some(p), false);
        }
    }

    /// Queue exactly one master decode for wherever the wheel settled.
    fn settle_master(&mut self) {
        let Some(p) = self.current().map(|p| p.to_path_buf()) else { return };
        if self.decoding.as_deref() == Some(p.as_path()) {
            return; // already in flight
        }
        self.queue_anim(p.clone());
        if let Some(h) = self.cached_master(&p) {
            // seen this session: sharpen instantly (tile → master crossfade)
            self.decoding = None;
            self.present_tex(h, Some(p), true);
            self.prefetch_neighbors();
            return;
        }
        self.decoding = Some(p.clone());
        self.wait_start = None;
        spawn_master(p, self.master_tx.clone());
    }

    /// Take tiles, masters, EXIF, animations and dialogs off worker channels.
    fn poll_decode(&mut self, ctx: &egui::Context) {
        while let Ok((path, res)) = self.tile_rx.try_recv() {
            self.inflight_tiles.remove(&path);
            // a tile that fails to decode is just a grey slot
            if let Ok(img) = res {
                let tex = upload(ctx, &path, &img);
                let is_current = self.current() == Some(path.as_path());
                let master_shown = self.tex.as_ref().is_some_and(|t| {
                    self.master_tex
                        .iter()
                        .any(|(p, h)| *p == path && h.id() == t.id())
                });
                let allow_tile_preview = self.tex.is_none()
                    || self.wait_start.is_none()
                    || self
                        .wait_start
                        .is_some_and(|w| w.elapsed() >= TILE_FALLBACK_DELAY);
                if is_current && !master_shown && allow_tile_preview && self.fade.is_none() {
                    self.present_tex(tex.clone(), Some(path.clone()), true);
                }
                if self.shown_path.as_deref() == Some(path.as_path())
                    && !self.thumbs.contains_key(&path)
                    && self.fade.is_none()
                {
                    self.backdrop_fade = Some((path.clone(), Instant::now()));
                }
                self.thumbs.insert(path, tex);
            }
        }
        while let Ok((path, res)) = self.master_rx.try_recv() {
            // stale (user paged past) or a neighbour prefetch: keep the
            // finished decode in the texture cache — paging back is an
            // upload, not a 4s RAW demosaic. Never clobbers the screen.
            let _ = self.prefetching.remove(&path);
            if self.decoding.as_deref() != Some(path.as_path()) {
                if let Ok(cimg) = res {
                    let tex =
                        ctx.load_texture(path.display().to_string(), cimg, master_tex_opts());
                    self.put_master(path, tex);
                }
                continue;
            }
            match res {
                Ok(cimg) => {
                    // conversion happened on the worker; this is GPU upload only
                    let tex =
                        ctx.load_texture(path.display().to_string(), cimg, master_tex_opts());
                    self.put_master(path.clone(), tex.clone());
                    self.present_tex(tex, Some(path), true);
                    self.decoding = None;
                    self.prefetch_neighbors();
                }
                Err(e) => {
                    self.error = Some(format!("{}: {}", path.display(), e));
                    self.decoding = None;
                    self.wait_start = None;
                }
            }
        }
        while let Ok((path, info)) = self.exif_rx.try_recv() {
            self.exif_pending.remove(&path);
            if self.current() == Some(path.as_path()) {
                self.exif = Some((path, info));
            }
        }
        while let Ok((path, frames)) = self.anim_rx.try_recv() {
            self.anim_pending.remove(&path);
            if self.current() == Some(path.as_path()) && frames.len() >= 2 {
                let first_delay = frames[0].1;
                let built: Vec<AnimFrame> = frames
                    .into_iter()
                    .enumerate()
                    .map(|(idx, (raw, delay))| {
                        let tex = ctx.load_texture(
                            format!("{}#f{}", path.display(), idx),
                            raw.clone(),
                            master_tex_opts(),
                        );
                        AnimFrame { tex, raw, delay }
                    })
                    .collect();
                let first_tex = built[0].tex.clone();
                if !self.edits() {
                    self.present_tex(first_tex, Some(path.clone()), false);
                }
                self.frame = 0;
                self.anim = Some(AnimData {
                    path,
                    frames: built,
                    current: 0,
                    playing: true,
                    next_at: Instant::now() + first_delay,
                });
            }
        }
        while let Ok(res) = self.dialog_rx.try_recv() {
            self.dialog_open = false;
            match res {
                DialogResult::Open(Some(p)) => self.open(&p.to_string_lossy()),
                DialogResult::SaveAs(Some(target)) => self.save_to_explicit_target(&target),
                DialogResult::UpscaleSaveAs(Some(target), requested_scale) => {
                    self.start_upscale_to_explicit_target(&target, requested_scale);
                }
                DialogResult::ColorRestoreSaveAs(Some(target), requested_scale) => {
                    self.start_color_restore_to_explicit_target(&target, requested_scale);
                }
                DialogResult::Open(None)
                | DialogResult::SaveAs(None)
                | DialogResult::UpscaleSaveAs(None, _)
                | DialogResult::ColorRestoreSaveAs(None, _) => {}
            }
        }
        while let Ok(res) = self.bg_rx.try_recv() {
            self.bg_ops = self.bg_ops.saturating_sub(1);
            match res {
                BgResult::Saved {
                    src,
                    target,
                    baked,
                    overwrote,
                    res,
                } => match res {
                    Ok(_) => {
                        if overwrote && src.as_deref() == Some(target.as_path()) {
                            let _ = std::fs::remove_file(cache_thumb(&target));
                            pixel_cache_put(target.clone(), baked);
                            self.master_tex.retain(|(q, _)| q != &target);
                            if self.current() == Some(target.as_path()) {
                                self.rot = 0;
                                self.flipped = false;
                                self.enh = false;
                                self.retexture();
                            }
                            self.set_toast("Saved");
                        } else {
                            let fname = target.file_name().unwrap_or_default().to_string_lossy();
                            self.set_toast(format!("Saved {fname}"));
                            if let Some(dir_cur) = self.current().and_then(|p| p.parent()) {
                                if target.parent() == Some(dir_cur) {
                                    if let Some(c) = self.current().map(|p| p.to_path_buf()) {
                                        self.rescan(&c);
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        p2trace(&format!("save failed: {e}"));
                        self.error = Some(format!("save failed: {e}"));
                    }
                },
                BgResult::Upscaled { src, target, res } => {
                    self.upscaling = None;
                    match res {
                        Ok((w, h)) => {
                            let fname = target.file_name().unwrap_or_default().to_string_lossy().into_owned();
                            let same_cur = match (&src, self.current()) {
                                (Some(s), Some(c)) => s.as_path() == c,
                                (None, None) => self.clipboard_img.is_some(),
                                _ => false,
                            };
                            if same_cur {
                                self.open(&target.to_string_lossy());
                            } else if let Some(cur) = self.current().map(|p| p.to_path_buf()) {
                                let canon_target = std::fs::canonicalize(&target).unwrap_or_else(|_| target.clone());
                                if canon_target.parent() == cur.parent() {
                                    self.rescan(&cur);
                                }
                            }
                            self.set_toast(format!("Saved {fname} ({w}×{h})"));
                        }
                        Err(e) => {
                            p2trace(&format!("upscale failed: {e}"));
                            self.error = Some(format!("Upscale failed: {e}"));
                        }
                    }
                }
                BgResult::ColorRestored { src, target, res } => {
                    self.color_restoring = None;
                    match res {
                        Ok((cls, _scale, w, h)) => {
                            let fname = target.file_name().unwrap_or_default().to_string_lossy().into_owned();
                            let same_cur = match (&src, self.current()) {
                                (Some(s), Some(c)) => s.as_path() == c,
                                (None, None) => self.clipboard_img.is_some(),
                                _ => false,
                            };
                            if same_cur {
                                self.open(&target.to_string_lossy());
                            } else if let Some(cur) = self.current().map(|p| p.to_path_buf()) {
                                let canon_target = std::fs::canonicalize(&target).unwrap_or_else(|_| target.clone());
                                if canon_target.parent() == cur.parent() {
                                    self.rescan(&cur);
                                }
                            }
                            let label = if cls.needs_colorize() {
                                "Colorized & enhanced"
                            } else {
                                "Enhanced (already color)"
                            };
                            self.set_toast(format!("{label}: {fname} ({w}×{h})"));
                        }
                        Err(e) => {
                            p2trace(&format!("color-restore failed: {e}"));
                            self.error = Some(format!("Colorize & enhance failed: {e}"));
                        }
                    }
                }
                BgResult::Deleted { path, name, res } => match res {
                    Ok(_) => {
                        drop_cache_for(&path);
                        self.thumbs.remove(&path);
                        self.queued_tiles.remove(&path);
                        self.inflight_tiles.remove(&path);
                        self.prefetching.remove(&path);
                        self.master_tex.retain(|(q, _)| q != &path);
                        if let Ok(mut pc) = pixel_cache().lock() {
                            pc.remove(&path);
                        }
                        if let Ok(mut lc) = lut_cache().lock() {
                            lc.retain(|(q, _)| q != &path);
                        }
                        if let Some(pos) = self.folder.iter().position(|p| p == &path) {
                            self.folder.remove(pos);
                            if self.folder.is_empty() {
                                self.index = 0;
                                self.tex = None;
                                self.prev_tex = None;
                                self.shown_path = None;
                                self.prev_path = None;
                                self.wait_start = None;
                                self.backdrop_fade = None;
                                self.fade = None;
                                self.decoding = None;
                                self.exif = None;
                                self.anim = None;
                                self.slideshow = None;
                                self.info_size = 0;
                            } else {
                                self.index = next_index_after_delete(pos, self.folder.len());
                                self.show_current();
                            }
                        }
                        self.set_toast(format!("Moved {name} to Recycle Bin"));
                    }
                    Err(e) => self.error = Some(e),
                },
                BgResult::Copied(res) => match res {
                    Ok(_) => self.set_toast("Copied image"),
                    Err(e) => self.error = Some(format!("clipboard failed: {e}")),
                },
                BgResult::PastedPath(p) => self.open(&p.to_string_lossy()),
                BgResult::PastedImage(dyn_img, cimg) => {
                    self.reset_photo_state();
                    self.error = None;
                    self.decoding = None;
                    self.exif = None;
                    self.info_size = 0;
                    self.clipboard_img = Some(dyn_img);
                    if !self.zoom.locked {
                        self.set_mode(ZoomMode::Fit);
                    }
                    let tex = ctx.load_texture("clipboard", cimg, master_tex_opts());
                    self.present_tex(tex, None, true);
                    self.set_toast("Pasted clipboard image");
                }
                BgResult::Noop => {}
            }
        }
    }
}

/// Masters decode AND convert on their own pool: the RGB→RGBA conversion of
/// a 12MP photo (~48MB) used to hitch the UI thread for 40-80ms on every
/// landing; only the GPU upload stays on the UI side.
///
/// The pool is MULTI-THREADED on purpose: the RAW demosaic is a 26MP
/// par_chunks_mut loop, and on a 1-thread pool that nested parallelism
/// saturates the pool and serialises (measured 12.4s vs 3.8s on the global
/// pool). Letting the master pool own several cores keeps the demosaic fast
/// while still isolating it from the thumb storm on the global pool.
fn spawn_master(
    path: PathBuf,
    tx: Sender<(PathBuf, Result<egui::ColorImage, String>)>,
) {
    spawn_master_impl(path, tx, true);
}

/// Neighbour prefetch: same decode path, but it does not write the big PNG
/// cache (the user may never land here) — only the tiny thumb.
fn spawn_prefetch(
    path: PathBuf,
    tx: Sender<(PathBuf, Result<egui::ColorImage, String>)>,
) {
    spawn_master_impl(path, tx, false);
}

fn spawn_master_impl(
    path: PathBuf,
    tx: Sender<(PathBuf, Result<egui::ColorImage, String>)>,
    save_cache: bool,
) {
    let t0 = std::time::Instant::now();
    static POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
    let pool = POOL.get_or_init(|| {
        match rayon::ThreadPoolBuilder::new()
            .num_threads(rayon::current_num_threads().max(2))
            .thread_name(|i| format!("p2-master-{i}"))
            .build()
        {
            Ok(p) => p,
            Err(e) => {
                eprintln!("master pool build failed ({e}); global pool fallback");
                rayon::ThreadPoolBuilder::new().build().unwrap_or_else(|_| panic!("global pool"))
            }
        }
    });
    pool.spawn(move || {
        let needs_raw_cache = save_cache && is_heavy_cache_format(&path) && !cache_is_fresh(&path);
        match read_image(&path).map(Arc::new) {
            Ok(arc) => {
                let cimg = to_color_image(&arc);
                // pixel cache first: Color Picker / Save are ready on arrival
                pixel_cache_put(path.clone(), arc.clone());
                // Send to UI immediately so disk cache write never adds latency.
                let _ = tx.send((path.clone(), Ok(cimg)));

                let need_thumb = !thumb_is_fresh(&path);
                if needs_raw_cache || need_thumb {
                    static CACHE_POOL: std::sync::OnceLock<rayon::ThreadPool> =
                        std::sync::OnceLock::new();
                    let cpool = CACHE_POOL.get_or_init(|| {
                        rayon::ThreadPoolBuilder::new()
                            .num_threads(1)
                            .thread_name(|_| "p2-cache".to_string())
                            .build()
                            .unwrap_or_else(|_| panic!("cache pool"))
                    });
                    cpool.spawn(move || {
                        if need_thumb && !thumb_is_fresh(&path) {
                            let thumb = arc.thumbnail((TILE * 3.0) as u32, (TILE * 3.0) as u32);
                            save_thumb_cache(&path, &thumb);
                        }
                        if needs_raw_cache && !cache_is_fresh(&path) {
                            save_to_disk_cache(&path, &arc);
                            save_cache_meta(&path);
                        }
                    });
                }
                if !save_cache {
                    p2trace(&format!(
                        "prefetch: {}ms",
                        t0.elapsed().as_millis()
                    ));
                }
            }
            Err(e) => {
                let _ = tx.send((path, Err(e)));
            }
        }
    });
}

fn is_heavy_cache_format(path: &Path) -> bool {
    if is_raw(path) {
        return true;
    }
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("tif" | "tiff" | "exr" | "hdr" | "avif")
    )
}

/// The cache lives in a hidden subfolder next to the photos:
/// `<dir>/.p2cache/<filename>.png` + `<dir>/.p2cache/<filename>.meta`.
/// One hidden folder per photo folder — the photo folder stays clean, and
/// the whole cache for a folder is one thing to delete or move.
fn cache_dir(path: &Path) -> std::path::PathBuf {
    path.parent().unwrap_or(Path::new(".")).join(".p2cache")
}

fn cache_sidecar(path: &Path) -> std::path::PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_string();
    cache_dir(path).join(format!("{}.png", name))
}

fn cache_meta_sidecar(path: &Path) -> std::path::PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_string();
    cache_dir(path).join(format!("{}.meta", name))
}

/// A tiny 147px preview per photo: `<dir>/.p2cache/<filename>.t.png`.
/// The strip decodes 30+ tiles at a time; a full decode per tile is
/// ~490ms on a 24MP JPEG (33s of CPU for an 87-photo folder). A cached
/// thumb is a 6KB PNG — ~5ms to load.
fn cache_thumb(path: &Path) -> std::path::PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_string();
    cache_dir(path).join(format!("{}.t.png", name))
}

/// A cached PNG is only valid while the source file has not changed. Store
/// the source's mtime+len in a sidecar .meta — a cheap stdlib stat() check,
/// no DB. Source edited after caching → stale entry → fresh demosaic.
fn cache_is_fresh(path: &Path) -> bool {
    let meta = cache_meta_sidecar(path);
    let Ok(src) = std::fs::metadata(path) else {
        return false;
    };
    let Ok(cached) = std::fs::read_to_string(&meta) else {
        return false;
    };
    let want = format!(
        "{} {}",
        src.modified()
            .ok()
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0),
        src.len()
    );
    cached.trim() == want && cache_sidecar(path).exists()
}

fn save_cache_meta(path: &Path) {
    if let Ok(src) = std::fs::metadata(path) {
        let s = format!(
            "{} {}",
            src.modified()
                .ok()
                .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0),
            src.len()
        );
        let _ = std::fs::create_dir_all(cache_dir(path));
        let _ = std::fs::write(cache_meta_sidecar(path), s);
    }
}

fn save_to_disk_cache(path: &Path, img: &DynamicImage) {
    use image::ImageEncoder;
    let p = cache_sidecar(path);
    let _ = std::fs::create_dir_all(cache_dir(path));
    let tmp = p.with_extension("png.tmp");
    let Ok(file) = std::fs::File::create(&tmp) else { return };
    let bw = std::io::BufWriter::with_capacity(256 * 1024, file);
    let enc = image::codecs::png::PngEncoder::new_with_quality(
        bw,
        image::codecs::png::CompressionType::Fast,
        image::codecs::png::FilterType::Sub,
    );
    let ok = match img {
        DynamicImage::ImageRgb8(rgb) => enc
            .write_image(
                rgb.as_raw(),
                rgb.width(),
                rgb.height(),
                image::ExtendedColorType::Rgb8,
            )
            .is_ok(),
        DynamicImage::ImageRgba8(rgba) => enc
            .write_image(
                rgba.as_raw(),
                rgba.width(),
                rgba.height(),
                image::ExtendedColorType::Rgba8,
            )
            .is_ok(),
        _ => {
            let rgb = img.to_rgb8();
            enc.write_image(
                rgb.as_raw(),
                rgb.width(),
                rgb.height(),
                image::ExtendedColorType::Rgb8,
            )
            .is_ok()
        }
    };
    if ok {
        let _ = std::fs::rename(&tmp, &p);
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}

fn load_from_disk_cache(path: &Path) -> Option<Arc<DynamicImage>> {
    let f = std::fs::File::open(cache_sidecar(path)).ok()?;
    let img = image::load(std::io::BufReader::new(f), image::ImageFormat::Png).ok()?;
    Some(Arc::new(img))
}

fn drop_cache_for(path: &Path) {
    let _ = std::fs::remove_file(cache_sidecar(path));
    let _ = std::fs::remove_file(cache_thumb(path));
    let _ = std::fs::remove_file(cache_meta_sidecar(path));
}

fn read_image(path: &Path) -> Result<DynamicImage, String> {
    // Check freshness metadata FIRST so stale cache files aren't read off disk.
    if cache_is_fresh(path) {
        if let Some(img) = load_from_disk_cache(path) {
            return Ok((*img).clone());
        }
    } else if cache_sidecar(path).exists() || cache_meta_sidecar(path).exists() {
        let _ = std::fs::remove_file(cache_sidecar(path));
        let _ = std::fs::remove_file(cache_meta_sidecar(path));
    }
    if is_raw(path) {
        return read_raw(path, true);
    }
    decode_regular(path)
}

fn thumb_is_fresh(path: &Path) -> bool {
    let Ok(src) = std::fs::metadata(path) else {
        return false;
    };
    let Ok(t) = std::fs::metadata(cache_thumb(path)) else {
        return false;
    };
    match (src.modified(), t.modified()) {
        (Ok(s), Ok(tm)) => tm >= s,
        _ => false,
    }
}

fn orientation_to_xform(orient: u16) -> (u8, bool) {
    match orient {
        2 => (0, true),
        3 => (2, false),
        4 => (2, true),
        5 => (3, true),
        6 => (1, false),
        7 => (1, true),
        8 => (3, false),
        _ => (0, false),
    }
}

fn raw_orientation_to_u16(o: rawler::decoders::Orientation) -> u16 {
    use rawler::decoders::Orientation::*;
    match o {
        Normal | Unknown => 1,
        HorizontalFlip => 2,
        Rotate180 => 3,
        VerticalFlip => 4,
        Transpose => 5,
        Rotate90 => 6,
        Transverse => 7,
        Rotate270 => 8,
    }
}

fn try_raw_preview_thumb(path: &Path) -> Option<DynamicImage> {
    let src = rawler::rawsource::RawSource::new(path).ok()?;
    let dec = rawler::get_decoder(&src).ok()?;
    let params = rawler::decoders::RawDecodeParams::default();
    let orient = dec
        .raw_metadata(&src, &params)
        .ok()
        .and_then(|m| m.exif.orientation)
        .unwrap_or(1);
    let img = dec
        .preview_image(&src, &params)
        .ok()
        .flatten()
        .or_else(|| dec.thumbnail_image(&src, &params).ok().flatten())?;
    let (rot, flip) = orientation_to_xform(orient);
    Some(if rot != 0 || flip {
        apply_xform(&img, rot, flip)
    } else {
        img
    })
}

fn read_thumb(path: &Path) -> Result<DynamicImage, String> {
    let tp = cache_thumb(path);
    if thumb_is_fresh(path) {
        if let Ok(f) = std::fs::File::open(&tp) {
            if let Ok(img) = image::load(std::io::BufReader::new(f), image::ImageFormat::Png) {
                return Ok(img);
            }
        }
    }
    if tp.exists() {
        let _ = std::fs::remove_file(&tp); // stale or corrupt
    }
    let src = if is_raw(path) {
        match try_raw_preview_thumb(path) {
            Some(p) => p,
            None => read_raw(path, false)?,
        }
    } else {
        decode_regular(path)?
    };
    let thumb = src.thumbnail((TILE * 3.0) as u32, (TILE * 3.0) as u32);
    save_thumb_cache(path, &thumb);
    Ok(thumb)
}

/// Best-effort atomic write of a 147px preview.
fn save_thumb_cache(path: &Path, thumb: &DynamicImage) {
    let tp = cache_thumb(path);
    let _ = std::fs::create_dir_all(cache_dir(path));
    let tmp = tp.with_extension("t.png.tmp");
    if let Ok(f) = std::fs::File::create(&tmp) {
        let mut bw = std::io::BufWriter::new(f);
        if thumb.write_to(&mut bw, image::ImageFormat::Png).is_ok() {
            let _ = std::fs::rename(&tmp, &tp);
        } else {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// EXIF orientation (0x0112) from the file's own APP1: 1x1 JPEGs carry no
/// pixel-side orientation, and the `image` crate does not rotate them. A
/// camera frame stored sideways (orientation 6/8) otherwise opens tilted.
#[cfg(test)]
fn exif_orientation(path: &Path) -> u16 {
    crate::exif::read_jpeg_exif(path).orientation
}

fn decode_regular(path: &Path) -> Result<DynamicImage, String> {
    let img = image::ImageReader::open(path)
        .and_then(|r| r.with_guessed_format())
        .map_err(|e| e.to_string())?
        .decode()
        .map_err(|e| e.to_string())?;
    let (rot, flip) = orientation_to_xform(crate::exif::read_jpeg_exif(path).orientation);
    Ok(if rot != 0 || flip {
        apply_xform(&img, rot, flip)
    } else {
        img
    })
}

/// RAW (ARW/CR2/NEF/…): rawler reads the sensor data; the camera's own
/// white balance and black/white levels are applied per channel. `smooth` =
/// pre-normalized parallel 5x5 neighborhood demosaic for the photo; `false` =
/// 2×2 CFA block average for thumbs. Respects `raw.orientation`.
fn read_raw(path: &Path, smooth: bool) -> Result<DynamicImage, String> {
    let raw = rawler::decode_file(path).map_err(|e| e.to_string())?;
    let (w, h) = (raw.width, raw.height);
    if w < 16 || h < 16 {
        return Err("raw too small".into());
    }
    let raw_orient = raw_orientation_to_u16(raw.orientation);
    let (rot, flip) = orientation_to_xform(raw_orient);
    let orient_if_needed = |img: DynamicImage| -> DynamicImage {
        if rot != 0 || flip {
            apply_xform(&img, rot, flip)
        } else {
            img
        }
    };

    // usable area: the recommended crop, else the active sensor area
    let (l, t, cw, ch) = match raw.crop_area.or(raw.active_area) {
        Some(r) => (
            r.p.x.min(w.saturating_sub(16)),
            r.p.y.min(h.saturating_sub(16)),
            r.d.w.min(w.saturating_sub(r.p.x.min(w.saturating_sub(16)))),
            r.d.h.min(h.saturating_sub(r.p.y.min(h.saturating_sub(16)))),
        ),
        None => (0, 0, w, h),
    };
    if cw < 8 || ch < 8 {
        return Err("raw crop empty".into());
    }

    let wb = raw.wb_coeffs;
    let wb_of = |c: usize| if wb[c] > 0.0 { wb[c] } else { 1.0 };
    let white = raw.whitelevel.as_bayer_array();
    let bl = &raw.blacklevel.levels;
    let black: [f32; 4] = if bl.len() >= 4 {
        [bl[0].as_f32(), bl[1].as_f32(), bl[2].as_f32(), bl[3].as_f32()]
    } else {
        [bl.first().map(|r| r.as_f32()).unwrap_or(0.0); 4]
    };
    let inv_span: [f32; 4] = [
        1.0 / (white[0].max(black[0] + 1.0) - black[0]),
        1.0 / (white[1].max(black[1] + 1.0) - black[1]),
        1.0 / (white[2].max(black[2] + 1.0) - black[2]),
        1.0 / (white[3].max(black[3] + 1.0) - black[3]),
    ];
    let cfa = match &raw.photometric {
        rawler::rawimage::RawPhotometricInterpretation::Cfa(cfg) => Some(&cfg.cfa),
        _ => None,
    };
    let col_of = |y: usize, x: usize| cfa.map_or(0, |c| c.color_at(y, x));

    let mut lut = [0u8; 1024];
    for (i, v) in lut.iter_mut().enumerate() {
        *v = ((i as f32 / 1023.0).powf(1.0 / 2.2) * 255.0 + 0.5) as u8;
    }
    let gamma = |v: f32| lut[(v.clamp(0.0, 1.0) * 1023.0) as usize];
    let norm = |data: &[u16], x: usize, y: usize, c: usize| -> f32 {
        let s = data[y * w + x] as f32;
        let cc = c.min(3);
        ((s - black[cc]) * inv_span[cc]).clamp(0.0, 1.0)
    };

    match &raw.data {
        rawler::RawImageData::Integer(data) => {
            if raw.cpp == 3 {
                let mut rgb = Vec::with_capacity(cw * ch * 3);
                for y in t..t + ch {
                    for x in l..l + cw {
                        for c in 0..3 {
                            let s = data[(y * w + x) * 3 + c] as f32;
                            let v = ((s - black[c]) * inv_span[c]).clamp(0.0, 1.0);
                            rgb.push(gamma(v * wb_of(c)));
                        }
                    }
                }
                let img = DynamicImage::ImageRgb8(
                    image::RgbImage::from_raw(cw as u32, ch as u32, rgb)
                        .ok_or("raw rgb buffer")?,
                );
                return Ok(orient_if_needed(img));
            }
            if raw.cpp != 1 {
                return Err(format!("raw cpp {} not supported", raw.cpp));
            }
            if !smooth {
                let (ow, oh) = (cw / 2, ch / 2);
                let mut out = vec![0u8; ow * oh * 3];
                for y in 0..oh {
                    for x in 0..ow {
                        let mut sums = [0f32; 4];
                        let mut cnts = [0u32; 4];
                        for (dy, dx) in [(0usize, 0usize), (1, 0), (0, 1), (1, 1)] {
                            let (px, py) = (x * 2 + dx + l, y * 2 + dy + t);
                            let c = col_of(py, px).min(3);
                            sums[c] += norm(data, px, py, c);
                            cnts[c] += 1;
                        }
                        for c in 0..3 {
                            let v = if cnts[c] > 0 {
                                sums[c] / cnts[c] as f32
                            } else if cnts[0] > 0 {
                                sums[0] / cnts[0] as f32
                            } else {
                                0.0
                            };
                            out[(y * ow + x) * 3 + c] = gamma(v * wb_of(c));
                        }
                    }
                }
                let img = DynamicImage::ImageRgb8(
                    image::RgbImage::from_raw(ow as u32, oh as u32, out)
                        .ok_or("raw thumb buffer")?,
                );
                return Ok(orient_if_needed(img));
            }

            // Pre-normalize crop region & cache CFA color once per pixel, then
            // accumulate R/G/B in a single 5x5 pass per pixel in parallel.
            use rayon::prelude::*;
            let mut norm_crop = vec![0.0f32; cw * ch];
            let mut col_crop = vec![0u8; cw * ch];
            norm_crop
                .par_chunks_mut(cw)
                .zip(col_crop.par_chunks_mut(cw))
                .enumerate()
                .for_each(|(y, (nrow, crow))| {
                    let ay = y + t;
                    let src_row = &data[ay * w..];
                    for x in 0..cw {
                        let ax = x + l;
                        let c = col_of(ay, ax).min(3);
                        crow[x] = c as u8;
                        let s = src_row[ax] as f32;
                        nrow[x] = ((s - black[c]) * inv_span[c]).clamp(0.0, 1.0);
                    }
                });

            let mut out = vec![0u8; cw * ch * 3];
            let wb0 = wb_of(0);
            let wb1 = wb_of(1);
            let wb2 = wb_of(2);
            out.par_chunks_mut(cw * 3).enumerate().for_each(|(y, row)| {
                let y0 = y.saturating_sub(2);
                let y1 = (y + 2).min(ch - 1);
                for x in 0..cw {
                    let x0 = x.saturating_sub(2);
                    let x1 = (x + 2).min(cw - 1);
                    let own_val = norm_crop[y * cw + x];
                    let mut sums = [0.0f32; 3];
                    let mut cnts = [0u32; 3];
                    for ny in y0..=y1 {
                        let nr = &norm_crop[ny * cw..];
                        let cr = &col_crop[ny * cw..];
                        for nx in x0..=x1 {
                            let cc = cr[nx] as usize;
                            if cc < 3 {
                                sums[cc] += nr[nx];
                                cnts[cc] += 1;
                            }
                        }
                    }
                    let vr = if cnts[0] > 0 { sums[0] / cnts[0] as f32 } else { own_val };
                    let vg = if cnts[1] > 0 { sums[1] / cnts[1] as f32 } else { own_val };
                    let vb = if cnts[2] > 0 { sums[2] / cnts[2] as f32 } else { own_val };
                    let idx = x * 3;
                    row[idx] = gamma(vr * wb0);
                    row[idx + 1] = gamma(vg * wb1);
                    row[idx + 2] = gamma(vb * wb2);
                }
            });
            let img = DynamicImage::ImageRgb8(
                image::RgbImage::from_raw(cw as u32, ch as u32, out).ok_or("raw buffer")?,
            );
            Ok(orient_if_needed(img))
        }
        rawler::RawImageData::Float(_) => Err("float-encoded raw not supported".into()),
    }
}

fn maybe_animated(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("gif" | "webp" | "png")
    )
}

fn clamp_anim_delay(d: Duration) -> Duration {
    if d.as_millis() < 20 {
        Duration::from_millis(100)
    } else {
        d
    }
}

fn decode_anim_frames(path: &Path) -> Option<Vec<(egui::ColorImage, Duration)>> {
    use image::AnimationDecoder;

    const MAX_FRAMES: usize = 240;
    const MAX_BYTES: usize = 256 * 1024 * 1024;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let f = std::fs::File::open(path).ok()?;
    let br = std::io::BufReader::new(f);

    let frames: image::Frames<'_> = match ext.as_str() {
        "gif" => image::codecs::gif::GifDecoder::new(br).ok()?.into_frames(),
        "webp" => {
            let dec = image::codecs::webp::WebPDecoder::new(br).ok()?;
            if !dec.has_animation() {
                return None;
            }
            dec.into_frames()
        }
        "png" => {
            let dec = image::codecs::png::PngDecoder::new(br).ok()?;
            if !dec.is_apng().unwrap_or(false) {
                return None;
            }
            dec.apng().ok()?.into_frames()
        }
        _ => return None,
    };

    let mut out = Vec::new();
    let mut bytes_used = 0usize;
    for fr_res in frames {
        let fr = fr_res.ok()?;
        let delay = clamp_anim_delay(Duration::from(fr.delay()));
        let rgba = fr.into_buffer();
        let (w, h) = (rgba.width() as usize, rgba.height() as usize);
        bytes_used += w * h * 4;
        if out.len() >= MAX_FRAMES || bytes_used > MAX_BYTES {
            break;
        }
        let cimg = egui::ColorImage::from_rgba_unmultiplied([w, h], rgba.as_raw());
        out.push((cimg, delay));
    }
    if out.len() >= 2 { Some(out) } else { None }
}

/// RGB→RGBA for the GPU. Parallelized for large images (24MP+) so worker
/// decode-to-ColorImage finishes faster without losing pixel parity.
fn to_color_image(img: &DynamicImage) -> egui::ColorImage {
    use rayon::prelude::*;

    let (w, h) = (img.width() as usize, img.height() as usize);
    let n = w * h;
    match img {
        DynamicImage::ImageRgb8(rgb) => {
            if n >= PARALLEL_THRESHOLD {
                let raw = rgb.as_raw();
                let mut pixels = vec![egui::Color32::BLACK; n];
                pixels
                    .par_chunks_mut(65536)
                    .zip(raw.par_chunks(65536 * 3))
                    .for_each(|(dst, src)| {
                        for (d, s) in dst.iter_mut().zip(src.as_chunks::<3>().0.iter()) {
                            *d = egui::Color32::from_rgb(s[0], s[1], s[2]);
                        }
                    });
                egui::ColorImage {
                    size: [w, h],
                    pixels,
                }
            } else {
                egui::ColorImage::from_rgb([w, h], rgb.as_raw())
            }
        }
        DynamicImage::ImageRgba8(rgba) => {
            egui::ColorImage::from_rgba_unmultiplied([w, h], rgba.as_raw())
        }
        other => {
            let r = other.to_rgba8();
            egui::ColorImage::from_rgba_unmultiplied([w, h], r.as_raw())
        }
    }
}

fn upload(ctx: &egui::Context, path: &Path, img: &DynamicImage) -> egui::TextureHandle {
    ctx.load_texture(path.display().to_string(), to_color_image(img), Default::default())
}

/// masters cache: decoded DynamicImage per path (session: master_for).
/// Lets Color Picker read real pixels; Arc-shared with the decode worker.
fn pixel_cache() -> &'static std::sync::Mutex<HashMap<PathBuf, Arc<DynamicImage>>> {
    static CELL: std::sync::OnceLock<Mutex<HashMap<PathBuf, Arc<DynamicImage>>>> =
        std::sync::OnceLock::new();
    CELL.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Session pixel cache, capped: a 26MP master is ~78MB, so an uncapped map
/// reached gigabytes after a few dozen photos in one folder. Callers keep an
/// Arc, so evicting here can never free pixels that are still on screen.
fn pixel_cache_put(path: PathBuf, img: Arc<DynamicImage>) {
    const CAP: usize = 3;
    static ORDER: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    let Ok(mut c) = pixel_cache().lock() else { return };
    let Ok(mut o) = ORDER.lock() else { return };
    if let Some(i) = o.iter().position(|q| q == &path) {
        o.remove(i);
    }
    o.push(path.clone());
    c.insert(path.clone(), img);
    if let Ok(mut l) = lut_cache().lock() {
        l.retain(|(q, _)| q != &path);
    }
    while o.len() > CAP {
        let old = o.remove(0);
        c.remove(&old);
    }
}

/// Apply the rotate/flip transform to a decoded master. Shared by the
/// retexture path and the save path so both agree on the result.
/// Debug trace: point `P2_TRACE` at a file and every edit action appends a
/// line there. A GUI-subsystem build has no console, so `eprintln!` is lost.
fn p2trace(msg: &str) {
    let Ok(p) = std::env::var("P2_TRACE") else { return };
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "{msg}");
    }
}

fn apply_xform(img: &DynamicImage, rot: u8, flipped: bool) -> DynamicImage {
    let mut out = match rot {
        1 => img.rotate90(),
        2 => img.rotate180(),
        3 => img.rotate270(),
        _ => img.clone(),
    };
    if flipped {
        out = out.fliph();
    }
    out
}

/// Display bake: rotate/flip + enhance straight into a ColorImage, one pass.
#[cfg(test)]
fn bake_color(img: &DynamicImage, rot: u8, flipped: bool, enh: bool) -> egui::ColorImage {
    let lut = if enh { Some(enhance_lut(img)) } else { None };
    bake_color_lut(img, rot, flipped, lut.as_ref())
}

/// Per-path cache of the enhance LUT.
type LutEntry = (PathBuf, [u8; 768]);

fn lut_cache() -> &'static Mutex<Vec<LutEntry>> {
    static CELL: std::sync::OnceLock<Mutex<Vec<LutEntry>>> = std::sync::OnceLock::new();
    CELL.get_or_init(|| Mutex::new(Vec::new()))
}

fn enhance_lut_for(path: &Path, img: &DynamicImage) -> [u8; 768] {
    if let Ok(c) = lut_cache().lock() {
        if let Some((_, l)) = c.iter().find(|(p, _)| p == path) {
            return *l;
        }
    }
    let l = enhance_lut(img);
    if let Ok(mut c) = lut_cache().lock() {
        if c.len() >= 6 {
            c.remove(0);
        }
        c.push((path.to_path_buf(), l));
    }
    l
}

#[inline(always)]
fn pixels_write(dst: &mut egui::Color32, r: u8, g: u8, b: u8, a: u8) {
    *dst = if a == 255 {
        egui::Color32::from_rgb(r, g, b)
    } else {
        egui::Color32::from_rgba_unmultiplied(r, g, b, a)
    };
}

fn bake_color_lut(
    img: &DynamicImage,
    rot: u8,
    flipped: bool,
    lut: Option<&[u8; 768]>,
) -> egui::ColorImage {
    use rayon::prelude::*;

    if rot.is_multiple_of(4) && !flipped {
        return color_image_with_lut(img, lut);
    }
    let (src, ch): (&[u8], usize) = match img {
        DynamicImage::ImageRgb8(b) => (b.as_raw(), 3),
        DynamicImage::ImageRgba8(b) => (b.as_raw(), 4),
        _ => {
            // 16-bit or exotic layout: correctness over speed
            let d = apply_xform(img, rot, flipped);
            return color_image_with_lut(&d, lut);
        }
    };
    let (swi, shi) = (img.width() as usize, img.height() as usize);
    let (dwi, dhi) = if rot % 2 == 1 { (shi, swi) } else { (swi, shi) };
    let mut pixels = vec![egui::Color32::BLACK; dwi * dhi];
    // Blocked for L1 cache locality + parallelized across row strips.
    const T: usize = 32;
    let fill_strip = |strip_idx: usize, strip: &mut [egui::Color32]| {
        let dy0 = strip_idx * T;
        let dy_end = (dy0 + T).min(dhi);
        for dx0 in (0..dwi).step_by(T) {
            let dx_end = (dx0 + T).min(dwi);
            for dy in dy0..dy_end {
                let out_row = (dy - dy0) * dwi;
                for dx in dx0..dx_end {
                    let x = if flipped { dwi - 1 - dx } else { dx };
                    // image crate's rotate90 is clockwise: dest(x,y) <- src(y,h-1-x)
                    let i = match rot & 3 {
                        1 => ((shi - 1 - x) * swi + dy) * ch,
                        2 => ((shi - 1 - dy) * swi + swi - 1 - x) * ch,
                        3 => (x * swi + swi - 1 - dy) * ch,
                        _ => (dy * swi + x) * ch,
                    };
                    let (mut r, mut g, mut b) = (src[i], src[i + 1], src[i + 2]);
                    if let Some(l) = lut {
                        r = l[r as usize];
                        g = l[256 + g as usize];
                        b = l[512 + b as usize];
                    }
                    pixels_write(
                        &mut strip[out_row + dx],
                        r,
                        g,
                        b,
                        if ch == 4 { src[i + 3] } else { 255 },
                    );
                }
            }
        }
    };
    if dwi * dhi >= PARALLEL_THRESHOLD {
        pixels
            .par_chunks_mut(dwi * T)
            .enumerate()
            .for_each(|(si, strip)| fill_strip(si, strip));
    } else {
        for (si, strip) in pixels.chunks_mut(dwi * T).enumerate() {
            fill_strip(si, strip);
        }
    }
    egui::ColorImage {
        size: [dwi, dhi],
        pixels,
    }
}

/// Master bytes -> ColorImage, applying the LUT inline in parallel when large.
fn color_image_with_lut(img: &DynamicImage, lut: Option<&[u8; 768]>) -> egui::ColorImage {
    use rayon::prelude::*;

    let Some(l) = lut else {
        return to_color_image(img);
    };
    let (w, h) = (img.width() as usize, img.height() as usize);
    let (src, ch): (&[u8], usize) = match img {
        DynamicImage::ImageRgb8(b) => (b.as_raw(), 3),
        DynamicImage::ImageRgba8(b) => (b.as_raw(), 4),
        _ => {
            let d = apply_lut_owned(img.clone(), l);
            return to_color_image(&d);
        }
    };
    let n = w * h;
    let mut pixels = vec![egui::Color32::BLACK; n];
    if n >= PARALLEL_THRESHOLD {
        pixels
            .par_chunks_mut(65536)
            .zip(src.par_chunks(65536 * ch))
            .for_each(|(dst, s)| {
                for (d, px) in dst.iter_mut().zip(s.chunks_exact(ch)) {
                    let r = l[px[0] as usize];
                    let g = l[256 + px[1] as usize];
                    let b = l[512 + px[2] as usize];
                    pixels_write(d, r, g, b, if ch == 4 { px[3] } else { 255 });
                }
            });
    } else {
        for (d, px) in pixels.iter_mut().zip(src.chunks_exact(ch)) {
            let r = l[px[0] as usize];
            let g = l[256 + px[1] as usize];
            let b = l[512 + px[2] as usize];
            pixels_write(d, r, g, b, if ch == 4 { px[3] } else { 255 });
        }
    }
    egui::ColorImage {
        size: [w, h],
        pixels,
    }
}

/// Auto-enhance: a per-channel 0.4–99.6% percentile stretch (auto levels +
/// auto white balance), then a gentle S-curve. Histogram is sampled and the
/// result is one LUT per channel — ~0.3s on a 24MP photo, once per toggle,
/// never per frame. ponytail: no new crates.
fn enhance_lut(img: &DynamicImage) -> [u8; 768] {
    // ponytail: walk the master's own bytes. `to_rgb8()` here allocated a
    // 78MB copy of a 26MP photo only to fill three 256-bin histograms.
    let fallback: Vec<u8>;
    let (px, stride): (&[u8], usize) = match img {
        DynamicImage::ImageRgb8(b) => (b.as_raw(), 3),
        DynamicImage::ImageRgba8(b) => (b.as_raw(), 4),
        DynamicImage::ImageLuma8(b) => (b.as_raw(), 1),
        other => {
            fallback = other.to_rgb8().into_raw();
            (&fallback, 3)
        }
    };
    let n = (img.width() as usize) * (img.height() as usize);
    let step = if n > 4_000_000 { 7 } else { 3 }; // sample 24MP, don't scan it
    let mut hist = [[0u32; 256]; 3];
    let mut i = 0usize;
    while i < n {
        let p = &px[i * stride..i * stride + stride];
        if stride == 1 {
            hist[0][p[0] as usize] += 1;
        } else {
            for (c, &v) in p.iter().take(3).enumerate() {
                hist[c][v as usize] += 1;
            }
        }
        i += step;
    }
    let cut = ((hist[0].iter().sum::<u32>() as f32) * 0.004).max(1.0) as u32;
    let mut lut = [0u8; 768];
    for c in 0..3 {
        let (mut lo, mut hi) = (0usize, 255usize);
        let mut acc = 0u32;
        for (v, &n) in hist[c].iter().enumerate() {
            acc += n;
            if acc > cut {
                lo = v;
                break;
            }
        }
        acc = 0;
        for (v, &n) in hist[c].iter().enumerate().rev() {
            acc += n;
            if acc > cut {
                hi = v;
                break;
            }
        }
        if hi <= lo {
            lo = 0;
            hi = 255;
        }
        let span = (hi - lo) as f32;
        for v in 0..256 {
            let t = ((v as f32 - lo as f32) / span).clamp(0.0, 1.0);
            // gentle S: lifts midtones, keeps both ends anchored
            let e = t + 0.14 * (2.0 * t * (1.0 - t) - 0.5);
            lut[c * 256 + v] = (e.clamp(0.0, 1.0) * 255.0).round() as u8;
        }
    }
    lut
}

/// In-place variant: the rotate/apply path owns its buffer already, so
/// enhancing it must not clone it again (53MB per 24MP press).
#[cfg(test)] // the app goes through apply_lut_owned with a source-based LUT
fn apply_enhance_owned(img: DynamicImage) -> DynamicImage {
    let lut = enhance_lut(&img);
    apply_lut_owned(img, &lut)
}

/// Apply an already-computed LUT. The LUT always comes from the *source*
/// master, so rotating a photo can never shift its enhancement (the sampled
/// pixel set must not depend on the view transform).
fn apply_lut_owned(mut img: DynamicImage, lut: &[u8; 768]) -> DynamicImage {
    let m8 = |v: u8, c: usize| lut[c * 256 + v as usize];
    let m16 = |v: u16, c: usize| lut[c * 256 + (v >> 8) as usize] as u16 * 257;
    let mut handled = true;
    match &mut img {
        DynamicImage::ImageRgb8(r) => {
            for p in r.as_mut().as_chunks_mut::<3>().0 {
                for (c, b) in p.iter_mut().enumerate() {
                    *b = m8(*b, c);
                }
            }
        }
        DynamicImage::ImageRgba8(r) => {
            for p in r.pixels_mut() {
                for (c, ch) in p.0[..3].iter_mut().enumerate() {
                    *ch = m8(*ch, c);
                }
            }
        }
        DynamicImage::ImageLuma8(g) => {
            for p in g.as_mut() {
                *p = m8(*p, 0);
            }
        }
        DynamicImage::ImageLumaA8(g) => {
            for p in g.pixels_mut() {
                p.0[0] = m8(p.0[0], 0);
            }
        }
        DynamicImage::ImageLuma16(g) => {
            for p in g.as_mut() {
                *p = m16(*p, 0);
            }
        }
        DynamicImage::ImageLumaA16(g) => {
            for p in g.pixels_mut() {
                p.0[0] = m16(p.0[0], 0);
            }
        }
        DynamicImage::ImageRgb16(r) => {
            for p in r.pixels_mut() {
                for (c, ch) in p.0.iter_mut().enumerate() {
                    *ch = m16(*ch, c);
                }
            }
        }
        DynamicImage::ImageRgba16(r) => {
            for p in r.pixels_mut() {
                for (c, ch) in p.0[..3].iter_mut().enumerate() {
                    *ch = m16(*ch, c);
                }
            }
        }
        _ => handled = false,
    }
    if handled {
        return img;
    }
    let mut o = img.to_rgb8();
    for p in o.as_mut().as_chunks_mut::<3>().0 {
        for (c, b) in p.iter_mut().enumerate() {
            *b = m8(*b, c);
        }
    }
    DynamicImage::ImageRgb8(o)
}

/// Write `img` to `target`, format by extension. JPEGs get quality 97 — the
/// image crate's default (75) would visibly degrade a master that is already
/// a JPEG, and a save must not cost quality.
fn save_image(img: &DynamicImage, target: &Path) -> Result<(), String> {
    let ext = target
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    if matches!(ext.as_str(), "jpg" | "jpeg" | "jpe" | "jfif") {
        let f = std::fs::File::create(target).map_err(|e| e.to_string())?;
        let mut w = std::io::BufWriter::new(f);
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut w, 97);
        // encode the master's own slice: `to_rgb8()` here copied 78MB of a
        // 26MP photo just to hand three bytes a pixel to the encoder
        let (w_, h_) = (img.width(), img.height());
        let enc_res = match img {
            DynamicImage::ImageRgb8(r) => {
                enc.encode(r.as_raw(), w_, h_, image::ExtendedColorType::Rgb8)
            }
            DynamicImage::ImageLuma8(l) => {
                enc.encode(l.as_raw(), w_, h_, image::ExtendedColorType::L8)
            }
            DynamicImage::ImageRgba8(r) => {
                enc.encode(r.as_raw(), w_, h_, image::ExtendedColorType::Rgba8)
            }
            other => enc.encode_image(&other.to_rgb8()),
        };
        return enc_res.map_err(|e| e.to_string());
    }
    img.save(target).map_err(|e| e.to_string())
}

/// Where a save lands: the file itself when its format can be re-encoded,
/// else a JPEG sibling — a RAW cannot be written back, and neither can a
/// format this build has no encoder for.
fn save_target(path: &Path) -> std::path::PathBuf {
    let ext = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    let encodable = matches!(
        ext.as_str(),
        "jpg" | "jpeg" | "jpe" | "jfif" | "png" | "gif" | "webp" | "bmp" | "dib" | "tif" | "tiff"
            | "ico" | "tga" | "qoi"
    );
    if is_raw(path) || !encodable {
        let stem = path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        return path.with_file_name(format!("{stem}_edited.jpg"));
    }
    path.to_path_buf()
}

/// Map a display-space point (u,v in 0..1 over the ROTATED/FLIPPED texture)
/// back to master pixel coordinates. This is the exact inverse of the
/// bake_color gather: the display pixel (dx,dy) first undoes the flip
/// (xf = flipped ? dw-1-dx : dx), then the rotation formulas apply:
///   rot0: (xf, dy)          rot1: (dy, sh-1-xf)
///   rot2: (sw-1-xf, sh-1-dy) rot3: (sw-1-dy, xf)
/// Coordinates are clamped to the master, so a click on the letterbox edge
/// can never index out of range.
fn display_to_src(u: f32, v: f32, rot: u8, flipped: bool, sw: u32, sh: u32) -> (u32, u32) {
    let (sw, sh) = (sw as i64, sh as i64);
    let (dw, dh) = if rot.is_multiple_of(2) { (sw, sh) } else { (sh, sw) };
    let dx = ((u.clamp(0.0, 1.0) * dw as f32) as i64).min(dw - 1).max(0);
    let dy = ((v.clamp(0.0, 1.0) * dh as f32) as i64).min(dh - 1).max(0);
    let xf = if flipped { dw - 1 - dx } else { dx };
    let (sx, sy) = match rot & 3 {
        1 => (dy, sh - 1 - xf),
        2 => (sw - 1 - xf, sh - 1 - dy),
        3 => (sw - 1 - dy, xf),
        _ => (xf, dy),
    };
    (sx.clamp(0, sw - 1) as u32, sy.clamp(0, sh - 1) as u32)
}

fn bake_image(img: &DynamicImage, rot: u8, flipped: bool, enh: bool) -> DynamicImage {
    let out = apply_xform(img, rot, flipped);
    if enh {
        apply_lut_owned(out, &enhance_lut(img))
    } else {
        out
    }
}

impl App {
    /// Any edit in flight that the on-screen pixels carry (rotate/flip/enhance).
    fn edits(&self) -> bool {
        self.rot != 0 || self.flipped || self.enh
    }

    /// Non-blocking master lookup: returns clipboard or in-memory cached master,
    /// falling back to fast disk cache (never runs a multi-second RAW decode on
    /// the UI thread).
    fn current_master_cached_or_fast(&mut self) -> Option<(Option<PathBuf>, Arc<DynamicImage>)> {
        if let Some(img) = &self.clipboard_img {
            return Some((None, Arc::clone(img)));
        }
        let path = self.current()?.to_path_buf();
        if let Some(hit) = pixel_cache().lock().ok().and_then(|c| c.get(&path).cloned()) {
            return Some((Some(path), hit));
        }
        if is_raw(&path) {
            if let Some(arc) = load_from_disk_cache(&path) {
                pixel_cache_put(path.clone(), arc.clone());
                return Some((Some(path), arc));
            }
            self.set_toast("Decoding RAW…");
            return None;
        }
        let arc = read_image(&path).ok().map(Arc::new)?;
        pixel_cache_put(path.clone(), arc.clone());
        Some((Some(path), arc))
    }

    /// Save the current (rot/flip/enh-applied) master to disk, format by extension.
    fn save_current(&mut self) {
        if self.clipboard_img.is_some() {
            self.save_as_dialog_async();
            return;
        }
        let Some(path) = self.current().map(|p| p.to_path_buf()) else { return };
        let target = save_target(&path);
        self.save_to_explicit_target(&target);
    }

    fn save_to_explicit_target(&mut self, target: &Path) {
        let Some((maybe_src_path, img)) = self.current_master_cached_or_fast() else {
            return;
        };
        let rot = self.rot;
        let flipped = self.flipped;
        let enh = self.enh;
        let edits = self.edits();
        let target = target.to_path_buf();
        let overwrote = maybe_src_path.as_deref() == Some(target.as_path());
        self.bg_ops += 1;
        self.set_toast("Saving…");
        let tx = self.bg_tx.clone();
        let wake = self.last_ctx.clone();
        std::thread::spawn(move || {
            let baked = if edits {
                Arc::new(bake_image(&img, rot, flipped, enh))
            } else {
                img
            };
            p2trace(&format!(
                "save: rot={} flip={} enh={} {}x{} -> {}",
                rot,
                flipped,
                enh,
                baked.width(),
                baked.height(),
                target.display()
            ));
            let res = save_image(&baked, &target).map_err(|e| e.to_string());
            if res.is_ok() && overwrote {
                if is_heavy_cache_format(&target) {
                    save_to_disk_cache(&target, &baked);
                    save_cache_meta(&target);
                } else {
                    drop_cache_for(&target);
                }
            }
            let _ = tx.send(BgResult::Saved {
                src: maybe_src_path,
                target,
                baked,
                overwrote,
                res,
            });
            if let Some(c) = wake {
                c.request_repaint();
            }
        });
    }

    fn upscale_preview_label(&self, requested_scale: Option<u8>) -> Option<(u8, u32, u32)> {
        let size = self.tex.as_ref().map(|t| t.size_vec2())?;
        let (w, h) = (size.x.round().max(1.0) as u32, size.y.round().max(1.0) as u32);
        let scale = crate::upscale::choose_upscale_factor(w, h, requested_scale).ok()?;
        Some((scale, w * scale as u32, h * scale as u32))
    }

    fn upscale_current(&mut self, requested_scale: Option<u8>) {
        if self.upscaling.is_some() || self.color_restoring.is_some() {
            self.set_toast("Processing already in progress…");
            return;
        }
        if self.clipboard_img.is_some() {
            if self.dialog_open || self.tex.is_none() {
                return;
            }
            self.dialog_open = true;
            let tx = self.dialog_tx.clone();
            std::thread::spawn(move || {
                let res = win32::save_file_dialog(Path::new("clipboard_upscaled.png"));
                let _ = tx.send(DialogResult::UpscaleSaveAs(res, requested_scale));
            });
            return;
        }
        let Some((maybe_src_path, img)) = self.current_master_cached_or_fast() else {
            return;
        };
        let Some(src_path) = maybe_src_path else {
            return;
        };
        let has_alpha = img.color().has_alpha();
        let target = crate::upscale::unique_upscale_target(&src_path, has_alpha);
        let fmt = crate::upscale::upscale_output_format(&src_path, has_alpha);
        self.spawn_upscale_job(Some(src_path), img, target, fmt, requested_scale);
    }

    fn start_upscale_to_explicit_target(&mut self, target: &Path, requested_scale: Option<u8>) {
        if self.upscaling.is_some() || self.color_restoring.is_some() {
            self.set_toast("Processing already in progress…");
            return;
        }
        let Some((maybe_src_path, img)) = self.current_master_cached_or_fast() else {
            return;
        };
        let has_alpha = img.color().has_alpha();
        let fmt = crate::upscale::upscale_output_format(target, has_alpha);
        self.spawn_upscale_job(maybe_src_path, img, target.to_path_buf(), fmt, requested_scale);
    }

    fn color_restore_current(&mut self, requested_scale: Option<u8>) {
        if self.upscaling.is_some() || self.color_restoring.is_some() {
            self.set_toast("Processing already in progress…");
            return;
        }
        if self.clipboard_img.is_some() {
            if self.dialog_open || self.tex.is_none() {
                return;
            }
            self.dialog_open = true;
            let tx = self.dialog_tx.clone();
            std::thread::spawn(move || {
                let res = win32::save_file_dialog(Path::new("clipboard_colorized.png"));
                let _ = tx.send(DialogResult::ColorRestoreSaveAs(res, requested_scale));
            });
            return;
        }
        let Some((maybe_src_path, img)) = self.current_master_cached_or_fast() else {
            return;
        };
        let Some(src_path) = maybe_src_path else {
            return;
        };
        let baked_probe = if self.edits() {
            Some(Arc::new(bake_image(&img, self.rot, self.flipped, self.enh)))
        } else {
            None
        };
        let probe_img = baked_probe.as_ref().unwrap_or(&img);
        let cls = crate::colorize::classify_image_color(probe_img);
        let has_alpha = probe_img.color().has_alpha();
        let target = crate::colorize::unique_restore_target(&src_path, has_alpha, cls.needs_colorize());
        let fmt = crate::upscale::upscale_output_format(&src_path, has_alpha);
        self.spawn_color_restore_job(
            Some(src_path),
            baked_probe.unwrap_or(img),
            target,
            fmt,
            requested_scale,
            cls,
            true,
        );
    }

    fn start_color_restore_to_explicit_target(&mut self, target: &Path, requested_scale: Option<u8>) {
        if self.upscaling.is_some() || self.color_restoring.is_some() {
            self.set_toast("Processing already in progress…");
            return;
        }
        let Some((maybe_src_path, img)) = self.current_master_cached_or_fast() else {
            return;
        };
        let baked_probe = if self.edits() {
            Some(Arc::new(bake_image(&img, self.rot, self.flipped, self.enh)))
        } else {
            None
        };
        let probe_img = baked_probe.as_ref().unwrap_or(&img);
        let cls = crate::colorize::classify_image_color(probe_img);
        let has_alpha = probe_img.color().has_alpha();
        let fmt = crate::upscale::upscale_output_format(target, has_alpha);
        self.spawn_color_restore_job(
            maybe_src_path,
            baked_probe.unwrap_or(img),
            target.to_path_buf(),
            fmt,
            requested_scale,
            cls,
            true,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_color_restore_job(
        &mut self,
        maybe_src_path: Option<PathBuf>,
        img: Arc<DynamicImage>,
        target: PathBuf,
        fmt: crate::upscale::UpscaleOutFmt,
        requested_scale: Option<u8>,
        cls: crate::colorize::ColorClassification,
        already_baked: bool,
    ) {
        let (Some(up_paths), maybe_col_paths) = crate::colorize::locate_both() else {
            self.error = Some(
                "Upscaler binary/model missing (upscaler/upscayl-bin.exe)".to_string(),
            );
            return;
        };
        if cls.needs_colorize() && maybe_col_paths.is_none() {
            self.error = Some(
                "Colorizer files missing (colorizer/onnxruntime.dll & ddcolor-tiny-512-mixed.onnx)"
                    .to_string(),
            );
            return;
        }
        let (disp_w, disp_h) = if already_baked || self.rot.is_multiple_of(2) {
            (img.width(), img.height())
        } else {
            (img.height(), img.width())
        };
        let scale = match crate::upscale::choose_upscale_factor(disp_w, disp_h, requested_scale) {
            Ok(s) => s,
            Err(e) => {
                self.error = Some(e);
                return;
            }
        };
        let rot = self.rot;
        let flipped = self.flipped;
        let enh = self.enh;
        let edits = !already_baked && self.edits();
        let out_w = disp_w * scale as u32;
        let out_h = disp_h * scale as u32;
        self.color_restoring = Some(target.clone());
        self.bg_ops += 1;
        if cls.needs_colorize() {
            self.set_toast(format!("Colorizing & enhancing {scale}× ({out_w}×{out_h})…"));
        } else {
            self.set_toast(format!("Already color — enhancing {scale}× ({out_w}×{out_h})…"));
        }
        let tx = self.bg_tx.clone();
        let wake = self.last_ctx.clone();
        std::thread::spawn(move || {
            let baked = if edits {
                Arc::new(bake_image(&img, rot, flipped, enh))
            } else {
                img
            };
            p2trace(&format!(
                "color-restore ({cls:?}): {}x{} -> {scale}x ({out_w}x{out_h}) -> {}",
                baked.width(),
                baked.height(),
                target.display()
            ));
            let res = crate::colorize::run_colorize_or_enhance(
                &baked,
                &target,
                fmt,
                &up_paths,
                maybe_col_paths.as_ref(),
                requested_scale,
            );
            let _ = tx.send(BgResult::ColorRestored {
                src: maybe_src_path,
                target,
                res,
            });
            if let Some(c) = wake {
                c.request_repaint();
            }
        });
    }

    fn spawn_upscale_job(
        &mut self,
        maybe_src_path: Option<PathBuf>,
        img: Arc<DynamicImage>,
        target: PathBuf,
        fmt: crate::upscale::UpscaleOutFmt,
        requested_scale: Option<u8>,
    ) {
        let Some(paths) = crate::upscale::locate_upscaler() else {
            self.error = Some(
                "Upscaler binary/model missing (upscaler/upscayl-bin.exe)".to_string(),
            );
            return;
        };
        let (disp_w, disp_h) = if self.rot.is_multiple_of(2) {
            (img.width(), img.height())
        } else {
            (img.height(), img.width())
        };
        let scale = match crate::upscale::choose_upscale_factor(disp_w, disp_h, requested_scale) {
            Ok(s) => s,
            Err(e) => {
                self.error = Some(e);
                return;
            }
        };
        let rot = self.rot;
        let flipped = self.flipped;
        let enh = self.enh;
        let edits = self.edits();
        let out_w = disp_w * scale as u32;
        let out_h = disp_h * scale as u32;
        self.upscaling = Some(target.clone());
        self.bg_ops += 1;
        self.set_toast(format!("Upscaling {scale}× ({out_w}×{out_h})…"));
        let tx = self.bg_tx.clone();
        let wake = self.last_ctx.clone();
        std::thread::spawn(move || {
            let baked = if edits {
                Arc::new(bake_image(&img, rot, flipped, enh))
            } else {
                img
            };
            p2trace(&format!(
                "upscale: {}x{} -> {scale}x ({out_w}x{out_h}) -> {}",
                baked.width(),
                baked.height(),
                target.display()
            ));
            let res = crate::upscale::run_upscale(&baked, &target, scale, fmt, &paths);
            let _ = tx.send(BgResult::Upscaled {
                src: maybe_src_path,
                target,
                res,
            });
            if let Some(c) = wake {
                c.request_repaint();
            }
        });
    }

    /// Resize the master in place (factor <1 shrinks), save, refresh cache.
    fn resize_master(&mut self, factor: f32) {
        let Some(path) = self.current().map(|p| p.to_path_buf()) else { return };
        let Some(img) = pixel_cache().lock().ok().and_then(|c| c.get(&path).cloned()) else {
            return;
        };
        let w = ((img.width() as f32 * factor).round() as u32).max(1);
        let h = ((img.height() as f32 * factor).round() as u32).max(1);
        let img = Arc::new(img.resize(w, h, image::imageops::FilterType::Lanczos3));
        pixel_cache_put(path.clone(), img.clone());
        self.master_tex.retain(|(q, _)| q != &path);
        match save_image(&img, &path) {
            Ok(_) => {
                drop_cache_for(&path);
                self.retexture();
                self.set_toast(format!("Resized to {w}×{h}"));
            }
            Err(e) => self.error = Some(format!("resize failed: {e}")),
        }
    }

    /// Step one frame of an animated image; pauses auto-play when stepping manually.
    fn anim_step(&mut self, dir: i64) {
        let edits = self.edits();
        let next_tex = {
            let Some(anim) = &mut self.anim else { return };
            if anim.frames.len() < 2 {
                return;
            }
            anim.playing = false;
            let len = anim.frames.len() as i64;
            anim.current = (anim.current as i64 + dir).rem_euclid(len) as usize;
            let idx = anim.current;
            let tex = (!edits).then(|| anim.frames[idx].tex.clone());
            (idx, tex)
        };
        self.frame = next_tex.0;
        if let Some(tex) = next_tex.1 {
            self.tex = Some(tex);
            self.fade = None;
            self.prev_tex = None;
        } else {
            self.retexture();
        }
    }

    fn toggle_anim_play(&mut self) {
        let msg = if let Some(anim) = &mut self.anim {
            if anim.frames.len() >= 2 {
                anim.playing = !anim.playing;
                anim.next_at = Instant::now() + anim.frames[anim.current].delay;
                Some(if anim.playing { "Playing" } else { "Paused" })
            } else {
                None
            }
        } else {
            None
        };
        if let Some(m) = msg {
            self.set_toast(m);
        }
    }

    fn open_file_dialog_async(&mut self) {
        if self.dialog_open {
            return;
        }
        self.dialog_open = true;
        let init_dir = self
            .current()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()));
        let tx = self.dialog_tx.clone();
        std::thread::spawn(move || {
            let res = win32::open_file_dialog(init_dir.as_deref());
            let _ = tx.send(DialogResult::Open(res));
        });
    }

    fn save_as_dialog_async(&mut self) {
        if self.dialog_open {
            return;
        }
        if self.tex.is_none() {
            return;
        }
        let suggested = if let Some(p) = self.current() {
            if is_raw(p) {
                let stem = p.file_stem().unwrap_or_default().to_string_lossy();
                p.with_file_name(format!("{stem}.jpg"))
            } else {
                p.to_path_buf()
            }
        } else {
            PathBuf::from("clipboard.png")
        };
        self.dialog_open = true;
        let tx = self.dialog_tx.clone();
        std::thread::spawn(move || {
            let res = win32::save_file_dialog(&suggested);
            let _ = tx.send(DialogResult::SaveAs(res));
        });
    }

    fn build_cimg(&self, maybe_path: Option<&Path>, img: &DynamicImage) -> egui::ColorImage {
        if self.edits() {
            let lut = self.enh.then(|| match maybe_path {
                Some(p) => enhance_lut_for(p, img),
                None => enhance_lut(img),
            });
            bake_color_lut(img, self.rot, self.flipped, lut.as_ref())
        } else {
            to_color_image(img)
        }
    }

    fn copy_image_to_clipboard(&mut self) {
        let Some((maybe_path, img)) = self.current_master_cached_or_fast() else {
            return;
        };
        let rot = self.rot;
        let flipped = self.flipped;
        let enh = self.enh;
        let edits = self.edits();
        self.bg_ops += 1;
        let tx = self.bg_tx.clone();
        let wake = self.last_ctx.clone();
        std::thread::spawn(move || {
            let cimg = if edits {
                let lut = enh.then(|| match maybe_path.as_deref() {
                    Some(p) => enhance_lut_for(p, &img),
                    None => enhance_lut(&img),
                });
                bake_color_lut(&img, rot, flipped, lut.as_ref())
            } else {
                to_color_image(&img)
            };
            let mut rgba = Vec::with_capacity(cimg.pixels.len() * 4);
            for px in &cimg.pixels {
                rgba.extend_from_slice(&px.to_srgba_unmultiplied());
            }
            let res = arboard::Clipboard::new()
                .and_then(|mut cb| {
                    cb.set_image(arboard::ImageData {
                        width: cimg.size[0],
                        height: cimg.size[1],
                        bytes: std::borrow::Cow::Owned(rgba),
                    })
                })
                .map_err(|e| e.to_string());
            let _ = tx.send(BgResult::Copied(res));
            if let Some(c) = wake {
                c.request_repaint();
            }
        });
    }

    fn copy_path_to_clipboard(&mut self) {
        let Some(p) = self.current() else { return };
        let s = p.to_string_lossy().to_string();
        if let Ok(mut cb) = arboard::Clipboard::new() {
            if cb.set_text(s).is_ok() {
                self.set_toast("Copied path");
            }
        }
    }

    fn paste_from_clipboard(&mut self) {
        self.bg_ops += 1;
        let tx = self.bg_tx.clone();
        let wake = self.last_ctx.clone();
        std::thread::spawn(move || {
            let mut out = BgResult::Noop;
            if let Ok(mut cb) = arboard::Clipboard::new() {
                if let Ok(txt) = cb.get_text() {
                    let trimmed = txt.trim().trim_matches('"');
                    if !trimmed.is_empty() {
                        let p = Path::new(trimmed);
                        if p.is_file() && is_image(p) {
                            out = BgResult::PastedPath(p.to_path_buf());
                        }
                    }
                }
                if matches!(out, BgResult::Noop) {
                    if let Ok(img_data) = cb.get_image() {
                        if let Some(rgba) = image::RgbaImage::from_raw(
                            img_data.width as u32,
                            img_data.height as u32,
                            img_data.bytes.into_owned(),
                        ) {
                            let dyn_img = Arc::new(DynamicImage::ImageRgba8(rgba));
                            let cimg = to_color_image(&dyn_img);
                            out = BgResult::PastedImage(dyn_img, cimg);
                        }
                    }
                }
            }
            let _ = tx.send(out);
            if let Some(c) = wake {
                c.request_repaint();
            }
        });
    }

    fn confirm_and_delete_current(&mut self) {
        let Some(path) = self.confirm_delete.take() else { return };
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        self.bg_ops += 1;
        self.set_toast(format!("Deleting {name}…"));
        let tx = self.bg_tx.clone();
        let wake = self.last_ctx.clone();
        std::thread::spawn(move || {
            let res = win32::move_to_recycle_bin(&path);
            let _ = tx.send(BgResult::Deleted { path, name, res });
            if let Some(c) = wake {
                c.request_repaint();
            }
        });
    }

    fn sync_title(&mut self, ctx: &egui::Context) {
        let want = if self.clipboard_img.is_some() {
            "Clipboard — picoSun2".to_string()
        } else if let Some(p) = self.current() {
            format!(
                "{} — picoSun2",
                p.file_name().unwrap_or_default().to_string_lossy()
            )
        } else {
            "picoSun2".to_string()
        };
        if want != self.last_title {
            self.last_title = want.clone();
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(want));
        }
    }

    /// Rebuild the current texture from the cached master: rot/flip → enhance.
    fn retexture(&mut self) {
        let t0 = std::time::Instant::now();
        if let Some(anim) = &self.anim {
            if anim.frames.len() >= 2 && self.edits() {
                if let Some(fr) = anim.frames.get(anim.current) {
                    let rgba = image::RgbaImage::from_raw(
                        fr.raw.size[0] as u32,
                        fr.raw.size[1] as u32,
                        fr.raw.pixels.iter().flat_map(|p| p.to_srgba_unmultiplied()).collect(),
                    );
                    if let Some(r) = rgba {
                        let dyn_fr = DynamicImage::ImageRgba8(r);
                        let lut = self.enh.then(|| enhance_lut(&dyn_fr));
                        let cimg = bake_color_lut(&dyn_fr, self.rot, self.flipped, lut.as_ref());
                        let anim_path = anim.path.clone();
                        if let Some(ctx) = self.ctx() {
                            let tex = ctx.load_texture(
                                format!("{}#f{}", anim.path.display(), anim.current),
                                cimg,
                                master_tex_opts(),
                            );
                            self.present_tex(tex, Some(anim_path), false);
                        }
                    }
                }
                return;
            } else if anim.frames.len() >= 2 && !self.edits() {
                if let Some(fr) = anim.frames.get(anim.current) {
                    let tex = fr.tex.clone();
                    let anim_path = anim.path.clone();
                    self.present_tex(tex, Some(anim_path), false);
                }
                return;
            }
        }

        let Some((maybe_path, master)) = self.current_master_cached_or_fast() else {
            return;
        };
        let label = maybe_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "clipboard".to_string());
        let cimg = self.build_cimg(maybe_path.as_deref(), &master);
        p2trace(&format!(
            "retexture: rot={} flip={} enh={} -> {}x{} ctx={} {}ms",
            self.rot,
            self.flipped,
            self.enh,
            cimg.size[0],
            cimg.size[1],
            self.ctx().is_some(),
            t0.elapsed().as_millis()
        ));
        if let Some(ctx) = self.ctx() {
            let tex = ctx.load_texture(label, cimg, master_tex_opts());
            self.present_tex(tex, maybe_path, false);
        }
    }

    fn ctx(&self) -> Option<egui::Context> {
        self.last_ctx.clone()
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes > 1_048_576 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    } else {
        format!("{} KB", bytes / 1024)
    }
}

fn next_index_after_delete(old_index: usize, new_len: usize) -> usize {
    if new_len == 0 {
        0
    } else {
        old_index.min(new_len - 1)
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.last_ctx = Some(ctx.clone());
        self.poll_decode(ctx);
        self.sync_title(ctx);

        let now = Instant::now();
        if let Some(t) = self.fade {
            if t.elapsed().as_secs_f32() >= FADE {
                self.fade = None;
                self.prev_tex = None;
                self.prev_path = None;
            }
        }
        if let Some((_, t)) = &self.backdrop_fade {
            if t.elapsed().as_secs_f32() >= FADE {
                self.backdrop_fade = None;
            }
        }
        // Promote cached preview tile only if a slow master decode (e.g. RAW) exceeds TILE_FALLBACK_DELAY
        if let Some(ws) = self.wait_start {
            if ws.elapsed() >= TILE_FALLBACK_DELAY && self.fade.is_none() {
                if let Some(p) = self.decoding.clone() {
                    if let Some(tile) = self.thumbs.get(&p).cloned() {
                        self.present_tex(tile, Some(p), true);
                    }
                }
            }
        }
        if self.toast.as_ref().is_some_and(|(_, t)| t.elapsed() >= TOAST_TTL) {
            self.toast = None;
        }

        // Animated GIF/WebP/APNG tick
        let edits = self.edits();
        let mut anim_rebake = false;
        let mut anim_tex: Option<(usize, Option<egui::TextureHandle>)> = None;
        if let Some(anim) = &mut self.anim {
            if anim.playing && anim.frames.len() >= 2 {
                if now >= anim.next_at {
                    anim.current = (anim.current + 1) % anim.frames.len();
                    anim.next_at = now + anim.frames[anim.current].delay;
                    let idx = anim.current;
                    let tex = (!edits).then(|| anim.frames[idx].tex.clone());
                    anim_tex = Some((idx, tex));
                    if edits {
                        anim_rebake = true;
                    }
                }
                let wait = anim.next_at.saturating_duration_since(Instant::now());
                ctx.request_repaint_after(wait.clamp(Duration::from_millis(8), Duration::from_millis(250)));
            }
        }
        if let Some((idx, tex)) = anim_tex {
            self.frame = idx;
            if let Some(t) = tex {
                let path = self.anim.as_ref().map(|a| a.path.clone());
                self.present_tex(t, path, false);
            }
        }
        if anim_rebake {
            self.retexture();
        }

        // Slideshow timer
        if let Some(next_at) = self.slideshow {
            if self.folder.len() < 2 || self.confirm_delete.is_some() || self.dialog_open {
                self.slideshow = None;
            } else if now >= next_at {
                self.index = (self.index + 1) % self.folder.len();
                self.show_current();
                self.slideshow = Some(Instant::now() + SLIDESHOW_INTERVAL);
            } else {
                let wait = next_at.saturating_duration_since(now);
                ctx.request_repaint_after(wait.min(Duration::from_millis(120)));
            }
        }

        // settle: wheel quiet → decode the master for wherever we landed.
        if self.banked != 0 && self.last_notch.elapsed() >= SETTLE {
            self.banked = 0;
            self.settle_master();
        }

        // Delete confirmation modal blocks background shortcuts until answered
        if self.confirm_delete.is_some() {
            if ctx.input(|i| i.key_pressed(egui::Key::Enter) || i.key_pressed(egui::Key::Y)) {
                self.confirm_and_delete_current();
            } else if ctx.input(|i| i.key_pressed(egui::Key::Escape) || i.key_pressed(egui::Key::N)) {
                self.confirm_delete = None;
            }
        } else {
            // File & clipboard shortcuts
            if ctx.input(|i| i.key_pressed(egui::Key::O) && i.modifiers.ctrl) {
                self.open_file_dialog_async();
            }
            if ctx.input(|i| i.key_pressed(egui::Key::S) && i.modifiers.ctrl && i.modifiers.shift) {
                self.save_as_dialog_async();
            } else if ctx.input(|i| i.key_pressed(egui::Key::S) && i.modifiers.ctrl) {
                self.save_current();
            } else if ctx.input(|i| i.key_pressed(egui::Key::S) && !i.modifiers.ctrl && !i.modifiers.shift) {
                if self.slideshow.is_some() {
                    self.slideshow = None;
                    self.set_toast("Slideshow stopped");
                } else if self.folder.len() >= 2 {
                    self.slideshow = Some(Instant::now() + SLIDESHOW_INTERVAL);
                    self.set_toast("Slideshow started (S to stop)");
                }
            }
            if ctx.input(|i| i.key_pressed(egui::Key::C) && i.modifiers.ctrl && i.modifiers.shift) {
                self.copy_path_to_clipboard();
            } else if ctx.input(|i| i.key_pressed(egui::Key::C) && i.modifiers.ctrl) {
                self.copy_image_to_clipboard();
            }
            if ctx.input(|i| i.key_pressed(egui::Key::V) && i.modifiers.ctrl) {
                self.paste_from_clipboard();
            }
            if ctx.input(|i| i.key_pressed(egui::Key::E) && i.modifiers.ctrl) {
                if let Some(p) = self.current() {
                    if let Err(e) = win32::reveal_in_explorer(p) {
                        self.error = Some(e);
                    }
                }
            }
            if ctx.input(|i| i.key_pressed(egui::Key::Delete)) {
                if let Some(p) = self.current().map(|p| p.to_path_buf()) {
                    self.slideshow = None;
                    self.confirm_delete = Some(p);
                }
            }
            if ctx.input(|i| i.key_pressed(egui::Key::I) && !i.modifiers.ctrl) {
                self.show_info = !self.show_info;
            }
            if ctx.input(|i| i.key_pressed(egui::Key::P) && !i.modifiers.ctrl) {
                self.toggle_anim_play();
            }

            // Fullscreen
            if ctx.input(|i| (i.key_pressed(egui::Key::F) && !i.modifiers.shift && !i.modifiers.ctrl) || i.key_pressed(egui::Key::F11)) {
                let fs = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fs));
            }
            // Esc: close menu → stop slideshow → leave fullscreen → fit → close window
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                if self.menu_at.take().is_some() {
                    // menu closed
                } else if self.slideshow.take().is_some() {
                    self.set_toast("Slideshow stopped");
                } else {
                    let fs = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
                    if fs {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                    } else if !self.is_fitted() {
                        self.set_mode(ZoomMode::Fit);
                    } else {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            }

            if ctx.input(|i| i.key_pressed(egui::Key::L) && !i.modifiers.ctrl) {
                self.zoom.locked = !self.zoom.locked;
                self.set_toast(if self.zoom.locked { "Zoom locked" } else { "Zoom unlocked" });
            }
            if ctx.input(|i| i.key_pressed(egui::Key::R) && !i.modifiers.ctrl) {
                let shift = ctx.input(|i| i.modifiers.shift);
                self.rot = if shift {
                    (self.rot + 3) % 4
                } else {
                    (self.rot + 1) % 4
                };
                p2trace(&format!("key R -> rot={} src={}", self.rot, self.current().map(|q| q.display().to_string()).unwrap_or_default()));
                self.retexture();
            }
            if ctx.input(|i| i.key_pressed(egui::Key::H) && i.modifiers.ctrl) {
                self.flipped = !self.flipped;
                self.retexture();
            }
            if ctx.input(|i| i.key_pressed(egui::Key::E) && !i.modifiers.ctrl) {
                self.enh = !self.enh;
                p2trace(&format!("key E -> enh={}", self.enh));
                self.retexture();
            }
            if ctx.input(|i| i.key_pressed(egui::Key::U) && !i.modifiers.ctrl) {
                let req = if ctx.input(|i| i.modifiers.shift) { Some(4) } else { None };
                p2trace(&format!("key U -> upscale req={req:?}"));
                self.upscale_current(req);
            }
            if ctx.input(|i| i.key_pressed(egui::Key::C) && !i.modifiers.ctrl) {
                let req = if ctx.input(|i| i.modifiers.shift) { Some(4) } else { None };
                p2trace(&format!("key C -> color-restore req={req:?}"));
                self.color_restore_current(req);
            }
            if ctx.input(|i| i.key_pressed(egui::Key::Num0) && !i.modifiers.ctrl) {
                self.set_mode(ZoomMode::Fit);
            }
            if ctx.input(|i| i.key_pressed(egui::Key::Num1) && !i.modifiers.ctrl) {
                self.set_mode(ZoomMode::Actual);
            }
            if ctx.input(|i| i.key_pressed(egui::Key::W) && !i.modifiers.ctrl) {
                self.set_mode(ZoomMode::Width);
            }
            if ctx.input(|i| i.key_pressed(egui::Key::H) && !i.modifiers.ctrl) {
                self.set_mode(ZoomMode::Height);
            }
            if ctx.input(|i| i.key_pressed(egui::Key::F) && i.modifiers.shift && !i.modifiers.ctrl) {
                self.set_mode(ZoomMode::Fill);
            }
            if ctx.input(|i| i.key_pressed(egui::Key::T) && i.modifiers.ctrl) {
                self.strip_on = !self.strip_on;
            }
            if ctx.input(|i| i.key_pressed(egui::Key::Equals)) {
                self.zoom_key(self.photo_area(ui_rect(ctx)), 1.0, ctx.input(|i| i.pointer.latest_pos()));
            }
            if ctx.input(|i| i.key_pressed(egui::Key::Minus)) {
                self.zoom_key(self.photo_area(ui_rect(ctx)), -1.0, ctx.input(|i| i.pointer.latest_pos()));
            }
            if ctx.input(|i| i.key_pressed(egui::Key::Space)) {
                self.slideshow = None;
                self.step(1);
            }
            if ctx.input(|i| i.key_pressed(egui::Key::PageDown)) {
                self.slideshow = None;
                self.step(1);
            }
            if ctx.input(|i| i.key_pressed(egui::Key::PageUp)) {
                self.slideshow = None;
                self.step(-1);
            }
            if ctx.input(|i| i.key_pressed(egui::Key::Backspace)) {
                self.slideshow = None;
                self.step(-1);
            }
            if ctx.input(|i| i.key_pressed(egui::Key::Home)) && !self.folder.is_empty() {
                self.slideshow = None;
                self.index = 0;
                self.show_current();
            }
            if ctx.input(|i| i.key_pressed(egui::Key::End)) {
                let n = self.folder.len();
                if n > 0 {
                    self.slideshow = None;
                    self.index = n - 1;
                    self.show_current();
                }
            }

            let screen = ui_rect(ctx);
            let area = self.photo_area(screen);
            let img_size = self.tex.as_ref().map(|t| t.size_vec2());
            let photo_rect = img_size.map(|s| fit_rect(area, s, &self.zoom));
            let (wheel_y, pos, strip_hot, drag_delta) = ctx.input(|i| {
                (
                    i.smooth_scroll_delta.y,
                    i.pointer.latest_pos(),
                    self.strip_hover,
                    i.pointer.delta(),
                )
            });
            let (left_nav, right_nav) = edge_nav_rects(area);
            let over_nav = self.folder.len() > 1
                && area.width() > 240.0
                && area.height() > 120.0
                && pos.is_some_and(|p| {
                    (self.index > 0 && left_nav.contains(p))
                        || (self.index + 1 < self.folder.len() && right_nav.contains(p))
                });
            let on_photo = pos.is_some_and(|p| {
                photo_rect.is_some_and(|r| r.contains(p))
                    && !chips_rect(screen).contains(p)
                    && !over_nav
            });
            let ctrl_zoom = ctx.input(|i| i.zoom_delta());
            if ctrl_zoom != 1.0 {
                if let Some(size) = img_size {
                    let f = if ctrl_zoom > 1.0 { 1.15 } else { 1.0 / 1.15 };
                    let pt = pos.filter(|_| on_photo).unwrap_or_else(|| area.center());
                    zoom_step(&mut self.zoom, area, size, f, pt);
                }
            }
            if wheel_y != 0.0 {
                if strip_hot || !on_photo {
                    self.slideshow = None;
                    self.wheel_points += wheel_y;
                    let notch = NOTCH;
                    while self.wheel_points <= -notch {
                        self.wheel_points += notch;
                        self.wheel(1);
                    }
                    while self.wheel_points >= notch {
                        self.wheel_points -= notch;
                        self.wheel(-1);
                    }
                } else {
                    self.wheel_points += wheel_y;
                    while self.wheel_points.abs() >= NOTCH {
                        let up = self.wheel_points > 0.0;
                        self.wheel_points = if up {
                            self.wheel_points - NOTCH
                        } else {
                            self.wheel_points + NOTCH
                        };
                        let f = if up { 1.15 } else { 1.0 / 1.15 };
                        if let (Some(s), Some(pt)) = (img_size, pos) {
                            zoom_step(&mut self.zoom, area, s, f, pt);
                        }
                    }
                }
            }
            if ctx.input(|i| i.key_pressed(egui::Key::ArrowRight)) {
                self.slideshow = None;
                self.step(1);
            }
            if ctx.input(|i| i.key_pressed(egui::Key::ArrowLeft)) {
                self.slideshow = None;
                self.step(-1);
            }
            if ctx.input(|i| i.pointer.primary_down()) && !over_nav {
                self.zoom.offset += drag_delta;
                self.drag_accum += drag_delta.length();
                if let Some(s) = img_size {
                    clamp_view(&mut self.zoom, area, s);
                }
            }

            // drag & drop a photo → open it
            if ctx.input(|i| !i.raw.dropped_files.is_empty()) {
                if let Some(f) = ctx.input(|i| i.raw.dropped_files.clone()).first() {
                    if let Some(p) = &f.path {
                        self.open(&p.to_string_lossy());
                    }
                }
            }

            // frame navigation for animated images: . / , keys
            if ctx.input(|i| i.key_pressed(egui::Key::Period)) {
                self.anim_step(1);
            }
            if ctx.input(|i| i.key_pressed(egui::Key::Comma)) {
                self.anim_step(-1);
            }

            if ctx.input(|i| i.key_pressed(egui::Key::R) && i.modifiers.ctrl && i.modifiers.shift) {
                self.resize_master(0.5);
            }

            // Color Picker: K arms it, next click copies the pixel color
            if ctx.input(|i| i.key_pressed(egui::Key::K) && !i.modifiers.ctrl) {
                self.pick_mode = !self.pick_mode;
                self.set_toast(if self.pick_mode { "Color picker armed — click photo" } else { "Color picker off" });
            }
            let pick_armed = self.pick_mode;
            if self.pick_mode {
                if let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) {
                    if ctx.input(|i| i.pointer.primary_clicked()) {
                        if let Some(tex) = &self.tex {
                            let rect = fit_rect(area, tex.size_vec2(), &self.zoom);
                            if rect.contains(pos) {
                                let u = ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
                                let v = ((pos.y - rect.top()) / rect.height()).clamp(0.0, 1.0);
                                if let Some(px) = self.peek_pixel_cached(u, v) {
                                    let hex = format!("#{:02X}{:02X}{:02X}", px[0], px[1], px[2]);
                                    if let Ok(mut cb) = arboard::Clipboard::new() {
                                        let _ = cb.set_text(&hex);
                                    }
                                    self.set_toast(format!("Copied {hex}"));
                                    self.pick_mode = false;
                                }
                            }
                        }
                    }
                }
            }

            // click on the photo: toggle fit ↔ 100%; double-click leaves fullscreen.
            let dbl = ctx.input(|i| i.pointer.button_double_clicked(egui::PointerButton::Primary));
            let clicked = ctx.input(|i| i.pointer.primary_clicked());
            if (dbl || clicked) && self.menu_at.is_none() {
                let fs = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
                let tiny_drag = self.drag_accum < 3.0;
                self.drag_accum = 0.0;
                let on = on_photo && !strip_hot;
                if dbl && fs {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                } else if on && tiny_drag && !pick_armed {
                    self.toggle_fit();
                }
            }

            // middle-click on the photo: toggle fullscreen ↔ windowed
            if ctx.input(|i| i.pointer.button_clicked(egui::PointerButton::Middle)) && on_photo {
                let fs = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fs));
            }

            if ctx.input(|i| i.pointer.secondary_clicked()) {
                self.menu_at = ctx.input(|i| i.pointer.hover_pos());
            }
        }

        // the whole window is one layer: photo floats, desktop shows through
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| self.paint(ui));

        // right-click context menu
        if let Some(mp) = self.menu_at {
            let mut close = false;
            let rect = egui::Area::new(egui::Id::new("p2_ctx_menu"))
                .fixed_pos(mp)
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    egui::Frame::menu(ui.style()).show(ui, |ui| {
                        macro_rules! item {
                            ($label:expr, $action:expr) => {
                                if ui.button($label).clicked() {
                                    $action;
                                    close = true;
                                }
                            };
                        }
                        item!("Open file...\tCtrl+O", self.open_file_dialog_async());
                        if let Some(p) = self.current().map(|q| q.to_path_buf()) {
                            item!("Reveal in Explorer\tCtrl+E", {
                                if let Err(e) = win32::reveal_in_explorer(&p) {
                                    self.error = Some(e);
                                }
                            });
                        }
                        ui.separator();
                        item!("Previous photo\t\u{2190}", self.step(-1));
                        item!("Next photo\t\u{2192}", self.step(1));
                        if self.folder.len() >= 2 {
                            let ss_label = if self.slideshow.is_some() {
                                "Stop slideshow\tS"
                            } else {
                                "Start slideshow\tS"
                            };
                            item!(ss_label, {
                                if self.slideshow.is_some() {
                                    self.slideshow = None;
                                    self.set_toast("Slideshow stopped");
                                } else {
                                    self.slideshow = Some(Instant::now() + SLIDESHOW_INTERVAL);
                                    self.set_toast("Slideshow started");
                                }
                            });
                        }
                        ui.separator();
                        item!("Fit to window\t0", self.set_mode(ZoomMode::Fit));
                        item!("Actual size\t1", self.set_mode(ZoomMode::Actual));
                        let lock_label = if self.zoom.locked {
                            "Unlock zoom\tL"
                        } else {
                            "Lock zoom\tL"
                        };
                        item!(lock_label, self.zoom.locked = !self.zoom.locked);
                        ui.separator();
                        item!("Rotate right\tR", {
                            self.rot = (self.rot + 1) % 4;
                            self.retexture();
                        });
                        item!("Rotate left\tShift+R", {
                            self.rot = (self.rot + 3) % 4;
                            self.retexture();
                        });
                        item!("Flip horizontal\tCtrl+H", {
                            self.flipped = !self.flipped;
                            self.retexture();
                        });
                        let enh_label = if self.enh {
                            "Auto-enhance: on\tE"
                        } else {
                            "Auto-enhance: off\tE"
                        };
                        item!(enh_label, {
                            self.enh = !self.enh;
                            self.retexture();
                        });
                        if self.upscaling.is_some() || self.color_restoring.is_some() {
                            let busy = if self.color_restoring.is_some() {
                                "Colorizing & enhancing…"
                            } else {
                                "Upscaling…"
                            };
                            ui.add_enabled(false, egui::Button::new(busy));
                        } else if let Some((s, ow, oh)) = self.upscale_preview_label(None) {
                            let col_label = format!("Colorize & Enhance {s}\u{00d7} ({ow}\u{00d7}{oh})\tC");
                            item!(col_label, self.color_restore_current(None));
                            let up_label = format!("Upscale {s}\u{00d7} ({ow}\u{00d7}{oh})\tU");
                            item!(up_label, self.upscale_current(None));
                            if s != 4 {
                                if let Some((4, ow4, oh4)) = self.upscale_preview_label(Some(4)) {
                                    let up4_label = format!("Upscale 4\u{00d7} ({ow4}\u{00d7}{oh4})\tShift+U");
                                    item!(up4_label, self.upscale_current(Some(4)));
                                }
                            }
                        } else {
                            item!("Colorize & Enhance\tC", self.color_restore_current(None));
                            item!("Upscale\tU", self.upscale_current(None));
                        }
                        item!("Color picker\tK", self.pick_mode = !self.pick_mode);
                        ui.separator();
                        item!("Copy image\tCtrl+C", self.copy_image_to_clipboard());
                        if self.current().is_some() {
                            item!("Copy file path\tCtrl+Shift+C", self.copy_path_to_clipboard());
                        }
                        item!("Paste\tCtrl+V", self.paste_from_clipboard());
                        ui.separator();
                        item!("Save\tCtrl+S", self.save_current());
                        item!("Save as...\tCtrl+Shift+S", self.save_as_dialog_async());
                        if let Some(p) = self.current().map(|q| q.to_path_buf()) {
                            item!("Move to Recycle Bin\tDel", {
                                self.slideshow = None;
                                self.confirm_delete = Some(p);
                            });
                        }
                        ui.separator();
                        let strip_label = if self.strip_on {
                            "Hide filmstrip\tCtrl+T"
                        } else {
                            "Show filmstrip\tCtrl+T"
                        };
                        item!(strip_label, self.strip_on = !self.strip_on);
                        let info_label = if self.show_info {
                            "Hide photo info\tI"
                        } else {
                            "Show photo info\tI"
                        };
                        item!(info_label, self.show_info = !self.show_info);
                        let fs = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
                        let fs_label = if fs { "Leave fullscreen\tF" } else { "Enter fullscreen\tF" };
                        item!(fs_label, ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fs)));
                    })
                })
                .response
                .rect;
            if close
                || (ctx.input(|i| i.pointer.primary_clicked())
                    && ctx
                        .input(|i| i.pointer.hover_pos())
                        .is_some_and(|p| !rect.contains(p)))
            {
                self.menu_at = None;
            }
        }

        if self.fade.is_some() || self.backdrop_fade.is_some() {
            ctx.request_repaint();
        }
        if self.toast.is_some() {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
        if self.banked != 0 {
            ctx.request_repaint_after(SETTLE + Duration::from_millis(32));
        }
        if self.decoding.is_some()
            || !self.inflight_tiles.is_empty()
            || self.dialog_open
            || !self.exif_pending.is_empty()
            || !self.anim_pending.is_empty()
            || self.bg_ops > 0
        {
            ctx.request_repaint_after(Duration::from_millis(24));
        }
    }
}

fn edge_nav_rects(parea: egui::Rect) -> (egui::Rect, egui::Rect) {
    let y = parea.center().y;
    let l = egui::Rect::from_center_size(egui::pos2(parea.left() + 26.0, y), egui::vec2(38.0, 56.0));
    let r = egui::Rect::from_center_size(egui::pos2(parea.right() - 26.0, y), egui::vec2(38.0, 56.0));
    (l, r)
}

fn display_zoom_pct(area: egui::Rect, size: egui::Vec2, z: &Zoom) -> u32 {
    (k_of(z, area, size) * 100.0).round().max(1.0) as u32
}

/// O(visible) filmstrip windowing: returns `(start_index, x0_of_start)`.
/// Keeps `0..=index` left-aligned near the start, centers `index` mid-folder,
/// and clamps cleanly to the right edge at the end of a folder.
#[cfg(test)]
fn strip_window(widths: &[f32], index: usize, left: f32, right: f32) -> (usize, f32) {
    strip_window_by(widths.len(), index, left, right, |i| widths[i])
}

fn strip_window_by(
    count: usize,
    index: usize,
    left: f32,
    right: f32,
    width_of: impl Fn(usize) -> f32,
) -> (usize, f32) {
    if count == 0 || index >= count {
        return (0, left + 8.0);
    }
    let l_pad = left + 8.0;
    let r_pad = right - 8.0;
    let avail = (r_pad - l_pad).max(60.0);
    let cur = width_of(index);

    // Check forward distance from `index` to folder end (bounded by avail).
    let mut after_w = 0.0f32;
    let mut j = index + 1;
    while j < count && after_w <= avail {
        after_w += 2.0 + width_of(j);
        j += 1;
    }
    let hit_end = j == count;

    // Walk backward from `index` up to avail.
    let mut total_back = 0.0f32;
    let mut b = index;
    while b > 0 && total_back + cur <= avail {
        total_back += width_of(b - 1) + 2.0;
        b -= 1;
    }
    let hit_start = b == 0;

    // Case 1: whole folder fits on screen -> always flush left.
    if hit_start && hit_end && total_back + cur + after_w <= avail {
        return (0, l_pad);
    }

    // Case 2: near the start -> stay flush left until active tile passes center.
    let target_x = l_pad + (avail - cur) * 0.5;
    if hit_start && l_pad + total_back <= target_x {
        return (0, l_pad);
    }

    // Case 3: near the end -> pin last tile flush with r_pad.
    if hit_end && cur + after_w <= avail * 0.5 + cur * 0.5 {
        let mut tail_acc = 0.0f32;
        let mut k = count - 1;
        let last_w = width_of(k);
        while k > 0 {
            let step = width_of(k - 1) + 2.0;
            if tail_acc + step + last_w > avail {
                break;
            }
            tail_acc += step;
            k -= 1;
        }
        let x0 = (r_pad - last_w) - tail_acc;
        return (k, x0);
    }

    // Case 4: centered mid-folder.
    let mut acc = 0.0f32;
    let mut start = index;
    let max_left = (target_x - l_pad).max(0.0);
    while start > 0 {
        let step = width_of(start - 1) + 2.0;
        if acc + step > max_left {
            break;
        }
        acc += step;
        start -= 1;
    }
    let x0 = target_x - acc;
    (start, x0)
}

/// The central panel rect without building a Ui (for input math).
fn ui_rect(ctx: &egui::Context) -> egui::Rect {
    ctx.screen_rect()
}

impl App {
    /// The photo is fitted with no pan (Esc close-when-fitted, click toggle).
    fn is_fitted(&self) -> bool {
        self.zoom.mode == ZoomMode::Fit
            && (self.zoom.scale - 1.0).abs() < 1e-3
            && self.zoom.offset == egui::Vec2::ZERO
    }

    /// One-shot view modes: 0 fit / 1 actual / W width / H height / Shift+F fill.
    fn set_mode(&mut self, mode: ZoomMode) {
        self.zoom.mode = mode;
        self.zoom.scale = 1.0;
        self.zoom.offset = egui::Vec2::ZERO;
    }

    /// click / double-click: toggle fit ↔ 100% (old viewer parity).
    fn toggle_fit(&mut self) {
        if self.is_fitted() {
            self.set_mode(ZoomMode::Actual);
        } else {
            self.set_mode(ZoomMode::Fit);
        }
    }

    /// +/− keys: zoom anchored at the pointer when it is on the photo,
    /// from the centre otherwise (old nav-bar behaviour).
    fn zoom_key(&mut self, area: egui::Rect, dir: f32, pos: Option<egui::Pos2>) {
        let Some(size) = self.tex.as_ref().map(|t| t.size_vec2()) else {
            return;
        };
        let f = if dir > 0.0 { 1.15 } else { 1.0 / 1.15 };
        let pt = match pos {
            Some(p) if fit_rect(area, size, &self.zoom).contains(p) => p,
            _ => area.center(),
        };
        zoom_step(&mut self.zoom, area, size, f, pt);
    }

    /// The photo's viewport: the window minus the info bar and the filmstrip.
    ///
    /// The bars are drawn OVER the window's bottom edge, so fitting the photo
    /// into the whole window hid its last ~66px behind them — the visible
    /// photo was cropped, not the letterboxed one. Fit into what is left.
    fn photo_area(&self, area: egui::Rect) -> egui::Rect {
        let bars = BAR + if self.strip_on { TILE } else { 0.0 };
        egui::Rect::from_min_max(area.min, egui::pos2(area.right(), area.bottom() - bars))
    }

    /// Fullscreen backdrop. Windowed the window is `with_transparent(true)`,
    /// so a near-zero alpha keeps the desktop showing through. Fullscreen gets
    /// no compositing there and the GL swap chain is opaque — that alpha comes
    /// out as pure black, which is what the black-background report was.
    /// So: stretch the photo's own filmstrip tile over the window with a heavy
    /// dark tint. Nothing new is uploaded (the tile is already in VRAM) and the
    /// letterbox becomes a dim, blown-up version of the photo — never a void.
    fn paint_backdrop(&self, painter: &egui::Painter, area: egui::Rect, fs: bool) {
        if !fs {
            painter.rect_filled(area, 0.0, egui::Color32::from_rgba_unmultiplied(0, 0, 0, 1));
            return;
        }
        const AMBIENT: [u8; 3] = [48, 51, 58];
        let base = egui::Color32::from_rgb(14, 15, 19);
        painter.rect_filled(area, 0.0, base);

        let cp = painter.with_clip_rect(area);
        let draw_thumb = |t: &egui::TextureHandle, tint: egui::Color32| {
            let ts = t.size_vec2();
            if ts.x > 0.0 && ts.y > 0.0 {
                let k = (area.width() / ts.x).max(area.height() / ts.y) * 1.08;
                let r = egui::Rect::from_center_size(area.center(), ts * k);
                cp.image(
                    t.id(),
                    r,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    tint,
                );
            }
        };

        let cur_thumb = self.shown_path.as_ref().and_then(|p| self.thumbs.get(p));
        let prev_thumb = self.prev_path.as_ref().and_then(|p| self.thumbs.get(p));

        if let Some(fade_t) = self.fade {
            let same_photo = self.prev_path.is_some() && self.prev_path == self.shown_path;
            if same_photo {
                if let Some(t) = cur_thumb {
                    draw_thumb(t, egui::Color32::from_rgb(AMBIENT[0], AMBIENT[1], AMBIENT[2]));
                }
                return;
            }
            let (prev_t, next_t) = crossfade_tints(fade_t.elapsed().as_secs_f32() / FADE);
            match (prev_thumb, cur_thumb) {
                (Some(pt), Some(nt)) => {
                    draw_thumb(nt, egui::Color32::from_rgb(AMBIENT[0], AMBIENT[1], AMBIENT[2]));
                    draw_thumb(pt, premul_tint(AMBIENT, prev_t.a()));
                }
                (Some(pt), None) => {
                    draw_thumb(pt, premul_tint(AMBIENT, prev_t.a()));
                }
                (None, Some(nt)) => {
                    draw_thumb(nt, premul_tint(AMBIENT, next_t.a()));
                }
                (None, None) => {}
            }
            return;
        }

        if let Some(t) = cur_thumb {
            let scale = match &self.backdrop_fade {
                Some((bp, bt)) if self.shown_path.as_ref() == Some(bp) => {
                    ((bt.elapsed().as_secs_f32() / FADE).clamp(0.0, 1.0) * 255.0).round() as u8
                }
                _ => 255,
            };
            if scale > 0 {
                draw_thumb(t, premul_tint(AMBIENT, scale));
            }
        }
    }

    fn peek_pixel_cached(&self, u: f32, v: f32) -> Option<[u8; 3]> {
        let img: Arc<DynamicImage> = if let Some(c) = &self.clipboard_img {
            Arc::clone(c)
        } else {
            let path = self.current()?;
            pixel_cache().lock().ok()?.get(path).cloned()?
        };
        let (w, h) = (img.width(), img.height());
        let (x, y) = display_to_src(u, v, self.rot, self.flipped, w, h);
        let p = match img.as_ref() {
            DynamicImage::ImageRgb8(rgb) => rgb.get_pixel(x, y).0,
            DynamicImage::ImageRgba8(rgba) => {
                let p = rgba.get_pixel(x, y).0;
                [p[0], p[1], p[2]]
            }
            other => {
                let p = other.to_rgba8().get_pixel(x, y).0;
                [p[0], p[1], p[2]]
            }
        };
        Some(p)
    }

    /// One layer: photo floats over nothing; bars draw on top.
    fn paint(&mut self, ui: &mut egui::Ui) {
        let area = ui.max_rect();
        let painter = ui.painter().clone();
        let fs = ui.ctx().input(|i| i.viewport().fullscreen.unwrap_or(false));
        self.paint_backdrop(&painter, area, fs);

        let parea = self.photo_area(area);
        let comparing = self.edits()
            && self.confirm_delete.is_none()
            && ui.ctx().input(|i| i.key_down(egui::Key::Backslash));
        let active_tex = if comparing {
            self.current()
                .and_then(|p| self.cached_master(p))
                .or_else(|| self.tex.clone())
        } else {
            self.tex.clone()
        };

        // photo + crossfade (premultiplied alpha keeps constant luminance — no brightness spike)
        if let Some(tex) = active_tex.clone() {
            let size = tex.size_vec2();
            let rect = fit_rect(parea, size, &self.zoom);
            let paint_shadow = |r: egui::Rect, scale: u8| {
                for (pad, a) in [(6.0, 60u8), (14.0, 34), (26.0, 16)] {
                    let sa = ((a as u16 * scale as u16) / 255) as u8;
                    if sa > 0 {
                        painter.rect_filled(r.expand(pad), 4.0, egui::Color32::from_black_alpha(sa));
                    }
                }
            };
            let fading = if !comparing {
                self.fade.and_then(|t| {
                    self.prev_tex
                        .clone()
                        .filter(|prev| prev.id() != tex.id())
                        .map(|prev| (t, prev))
                })
            } else {
                None
            };
            if let Some((t, prev)) = fading {
                let (prev_tint, next_tint) = crossfade_tints(t.elapsed().as_secs_f32() / FADE);
                let prev_rect = fit_rect(parea, prev.size_vec2(), &self.zoom);
                let same_rect = (rect.min - prev_rect.min).length_sq() < 1.0
                    && (rect.size() - prev_rect.size()).length_sq() < 1.0;
                if same_rect {
                    paint_shadow(rect, 255);
                    painter.image(tex.id(), rect, uv(), egui::Color32::WHITE);
                    if prev_tint.a() > 0 {
                        painter.image(prev.id(), prev_rect, uv(), prev_tint);
                    }
                } else {
                    if prev_tint.a() > 0 {
                        paint_shadow(prev_rect, prev_tint.a());
                        painter.image(prev.id(), prev_rect, uv(), prev_tint);
                    }
                    if next_tint.a() > 0 {
                        paint_shadow(rect, next_tint.a());
                        painter.image(tex.id(), rect, uv(), next_tint);
                    }
                    let ov = rect.intersect(prev_rect);
                    if ov.is_positive() {
                        let cp = painter.with_clip_rect(ov);
                        cp.image(tex.id(), rect, uv(), egui::Color32::WHITE);
                        if prev_tint.a() > 0 {
                            cp.image(prev.id(), prev_rect, uv(), prev_tint);
                        }
                    }
                }
            } else {
                paint_shadow(rect, 255);
                painter.image(tex.id(), rect, uv(), egui::Color32::WHITE);
            }
        }

        // Edge navigation pills (< / >) on hover near left/right edge
        let ptr_pos = ui.ctx().input(|i| i.pointer.hover_pos());
        if self.folder.len() > 1
            && parea.width() > 240.0
            && parea.height() > 120.0
            && self.confirm_delete.is_none()
            && self.menu_at.is_none()
        {
            let (left_nav, right_nav) = edge_nav_rects(parea);
            let show_left = self.index > 0
                && ptr_pos.is_some_and(|p| parea.contains(p) && p.x <= parea.left() + 92.0);
            let show_right = self.index + 1 < self.folder.len()
                && ptr_pos.is_some_and(|p| parea.contains(p) && p.x >= parea.right() - 92.0);
            for (show, rect, is_left, delta) in [
                (show_left, left_nav, true, -1i32),
                (show_right, right_nav, false, 1i32),
            ] {
                if show {
                    let resp = ui.allocate_rect(rect, egui::Sense::click());
                    let bg = if resp.hovered() {
                        egui::Color32::from_rgba_premultiplied(36, 42, 54, 210)
                    } else {
                        egui::Color32::from_rgba_premultiplied(16, 20, 28, 145)
                    };
                    painter.rect_filled(rect, 9.0, bg);
                    let c = rect.center();
                    let dx = if is_left { -4.5f32 } else { 4.5 };
                    let s = egui::Stroke::new(2.0_f32, egui::Color32::WHITE);
                    painter.line_segment([egui::pos2(c.x - dx, c.y - 8.0), egui::pos2(c.x + dx, c.y)], s);
                    painter.line_segment([egui::pos2(c.x + dx, c.y), egui::pos2(c.x - dx, c.y + 8.0)], s);
                    if resp.clicked() {
                        self.slideshow = None;
                        self.step(delta);
                    }
                }
            }
        }

        // Picasa strip: navy band at the bottom (Ctrl+T hides the whole row)
        let strip_h = if self.strip_on { TILE } else { 0.0 };
        let strip_rect = egui::Rect::from_min_size(
            egui::pos2(area.left(), area.bottom() - strip_h),
            egui::vec2(area.width(), strip_h),
        );
        if self.strip_on {
            painter.rect_filled(strip_rect, 0.0, egui::Color32::from_rgb(8, 9, 12));
        }

        // floating chips, top-right
        let icon = |p: &egui::Painter, r: egui::Rect, kind: u8| {
            let c = r.center();
            let s = egui::Stroke::new(1.8_f32, egui::Color32::WHITE);
            match kind {
                // X: close
                0 => {
                    let d = egui::vec2(6.0, 6.0);
                    p.line_segment([c - d, c + d], s);
                    p.line_segment([c + egui::vec2(-d.x, d.y), c + egui::vec2(d.x, -d.y)], s);
                }
                // Enter fullscreen: outward corner arrows
                1 => {
                    for (dx, dy) in [(1.0f32, -1.0f32), (-1.0, 1.0)] {
                        let tail = c + egui::vec2(-dx * 2.5, -dy * 2.5);
                        let tip = c + egui::vec2(dx * 6.5, dy * 6.5);
                        p.line_segment([tail, tip], s);
                        p.line_segment([tip, tip + egui::vec2(-dx * 4.0, 0.0)], s);
                        p.line_segment([tip, tip + egui::vec2(0.0, -dy * 4.0)], s);
                    }
                }
                // Leave fullscreen: inward arrows
                5 => {
                    for (dx, dy) in [(1.0f32, -1.0f32), (-1.0, 1.0)] {
                        let tip = c + egui::vec2(dx * 2.0, dy * 2.0);
                        let tail = c + egui::vec2(dx * 6.8, dy * 6.8);
                        p.line_segment([tail, tip], s);
                        p.line_segment([tip, tip + egui::vec2(dx * 4.0, 0.0)], s);
                        p.line_segment([tip, tip + egui::vec2(0.0, dy * 4.0)], s);
                    }
                }
                // circular arrow: ccw for 2, cw for 3
                2 | 3 => {
                    let dir = if kind == 3 { 1.0f32 } else { -1.0 };
                    let rad = 6.0;
                    let start = -0.5f32;
                    let sweep = dir * 4.7;
                    let n = 24;
                    let pts: Vec<egui::Pos2> = (0..=n)
                        .map(|i| {
                            let a = start + sweep * (i as f32 / n as f32);
                            egui::pos2(c.x + rad * a.cos(), c.y + rad * a.sin())
                        })
                        .collect();
                    p.add(egui::Shape::line(pts, s));
                    let a = start + sweep;
                    let tip = egui::pos2(c.x + rad * a.cos(), c.y + rad * a.sin());
                    let tan = egui::vec2(-a.sin() * dir, a.cos() * dir);
                    let nrm = egui::vec2(-tan.y, tan.x);
                    p.add(egui::Shape::convex_polygon(
                        vec![tip + tan * 4.2, tip + nrm * 3.0, tip - nrm * 3.0],
                        egui::Color32::WHITE,
                        egui::Stroke::NONE,
                    ));
                }
                // upscale: nested small frame expanding toward top-right 4-point sparkle
                6 => {
                    let x0 = c.x - 6.8;
                    let y0 = c.y - 6.8;
                    let x1 = c.x + 6.8;
                    let y1 = c.y + 6.8;
                    // Small inner square at bottom-left
                    p.rect_stroke(
                        egui::Rect::from_min_max(
                            egui::pos2(x0, c.y + 0.8),
                            egui::pos2(c.x - 0.8, y1),
                        ),
                        1.0,
                        s,
                        egui::StrokeKind::Middle,
                    );
                    // Outer L-brackets (top-left & bottom-right) framing the expanded scale
                    p.line_segment([egui::pos2(x0, c.y - 2.0), egui::pos2(x0, y0)], s);
                    p.line_segment([egui::pos2(x0, y0), egui::pos2(c.x - 0.5, y0)], s);
                    p.line_segment([egui::pos2(c.x + 2.0, y1), egui::pos2(x1, y1)], s);
                    p.line_segment([egui::pos2(x1, y1), egui::pos2(x1, c.y + 0.5)], s);
                    // Crisp 4-point AI sparkle star at top-right
                    let sc = egui::pos2(c.x + 3.4, c.y - 3.4);
                    let pts: Vec<egui::Pos2> = (0..8)
                        .map(|i| {
                            let a = i as f32 * std::f32::consts::FRAC_PI_4
                                - std::f32::consts::FRAC_PI_2;
                            let rad = if i % 2 == 0 { 4.8 } else { 1.5 };
                            egui::pos2(sc.x + rad * a.cos(), sc.y + rad * a.sin())
                        })
                        .collect();
                    p.add(egui::Shape::convex_polygon(
                        pts,
                        egui::Color32::WHITE,
                        egui::Stroke::NONE,
                    ));
                }
                // colorize & enhance: split circle (left monochrome white arc + divider,
                // right vivid 3-segment coral/gold/sky color arc + crisp white core dot)
                7 => {
                    let rad = 6.5_f32;
                    let draw_arc = |a0: f32, a1: f32, stroke: egui::Stroke| {
                        let n = 12usize;
                        let pts: Vec<egui::Pos2> = (0..=n)
                            .map(|i| {
                                let a = a0 + (a1 - a0) * (i as f32 / n as f32);
                                egui::pos2(c.x + rad * a.cos(), c.y + rad * a.sin())
                            })
                            .collect();
                        p.add(egui::Shape::line(pts, stroke));
                    };
                    let pi = std::f32::consts::PI;
                    // Left semicircle (pi/2 .. 3pi/2) in crisp white + vertical divider hairline
                    draw_arc(pi * 0.5, pi * 1.5, s);
                    p.line_segment(
                        [egui::pos2(c.x, c.y - rad + 0.6), egui::pos2(c.x, c.y + rad - 0.6)],
                        egui::Stroke::new(1.3_f32, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 175)),
                    );
                    // Right semicircle (-pi/2 .. +pi/2) split into Coral, Warm Gold, Sky Blue
                    let col_w = 2.0_f32;
                    draw_arc(
                        -pi * 0.5,
                        -pi / 6.0,
                        egui::Stroke::new(col_w, egui::Color32::from_rgb(255, 118, 102)),
                    );
                    draw_arc(
                        -pi / 6.0,
                        pi / 6.0,
                        egui::Stroke::new(col_w, egui::Color32::from_rgb(250, 204, 88)),
                    );
                    draw_arc(
                        pi / 6.0,
                        pi * 0.5,
                        egui::Stroke::new(col_w, egui::Color32::from_rgb(96, 182, 255)),
                    );
                    // Small white core dot bridging B&W to color
                    p.circle_filled(c, 1.9, egui::Color32::WHITE);
                }
                // sun: auto-enhance toggle
                _ => {
                    p.circle_stroke(c, 3.1, s);
                    for i in 0..8 {
                        let a = i as f32 * std::f32::consts::TAU / 8.0;
                        let (dx, dy) = (a.cos(), a.sin());
                        p.line_segment(
                            [
                                egui::pos2(c.x + dx * 5.1, c.y + dy * 5.1),
                                egui::pos2(c.x + dx * 7.6, c.y + dy * 7.6),
                            ],
                            s,
                        );
                    }
                }
            }
        };
        let chip = |ui: &mut egui::Ui, kind: u8, r: egui::Rect, danger: bool, on: bool| {
            let resp = ui.allocate_rect(r, egui::Sense::click());
            let fill = if resp.hovered() && danger {
                egui::Color32::from_rgb(196, 43, 28)
            } else if resp.hovered() {
                egui::Color32::from_rgb(48, 55, 70)
            } else if on {
                egui::Color32::from_rgb(30, 74, 122)
            } else {
                egui::Color32::from_rgba_premultiplied(16, 20, 30, 120)
            };
            painter.rect_filled(r, 8.0, fill);
            icon(&painter, r, kind);
            resp
        };
        let cr = chip_rects(area);
        let fs_kind = if fs { 5 } else { 1 };
        let fs_tip = if fs { "Leave fullscreen (F)" } else { "Fullscreen (F)" };
        if chip(ui, fs_kind, cr[0], false, false)
            .on_hover_text(fs_tip)
            .clicked()
        {
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fs));
        }
        if chip(ui, 0, cr[1], true, false).on_hover_text("Close").clicked() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if chip(ui, 2, cr[2], false, false)
            .on_hover_text("Rotate left (Shift+R)")
            .clicked()
        {
            self.rot = (self.rot + 3) % 4;
            p2trace(&format!("chip rotate-left -> rot={}", self.rot));
            self.retexture();
        }
        if chip(ui, 3, cr[3], false, false)
            .on_hover_text("Rotate right (R)")
            .clicked()
        {
            self.rot = (self.rot + 1) % 4;
            p2trace(&format!("chip rotate-right -> rot={}", self.rot));
            self.retexture();
        }
        if chip(ui, 4, cr[4], false, self.enh)
            .on_hover_text("Auto-enhance (E)")
            .clicked()
        {
            self.enh = !self.enh;
            p2trace(&format!("chip enhance -> enh={}", self.enh));
            self.retexture();
        }
        let up_tip = if self.upscaling.is_some() {
            "Upscaling…".to_string()
        } else if let Some((s, ow, oh)) = self.upscale_preview_label(None) {
            format!("Upscale {s}\u{00d7} ({ow}\u{00d7}{oh}) \u{2014} U")
        } else {
            "Upscale (U)".to_string()
        };
        if chip(ui, 6, cr[5], false, self.upscaling.is_some())
            .on_hover_text(up_tip)
            .clicked()
        {
            p2trace("chip upscale clicked");
            self.upscale_current(None);
        }
        let col_tip = if self.color_restoring.is_some() {
            "Colorizing & enhancing…".to_string()
        } else if let Some((s, ow, oh)) = self.upscale_preview_label(None) {
            format!(
                "Auto Colorize + Enhance {s}\u{00d7} ({ow}\u{00d7}{oh}) \u{2014} C\n\
                 B&W/sepia photos are colorized & upscaled; color photos are enhanced only"
            )
        } else {
            "Auto Colorize + Enhance (C)".to_string()
        };
        if chip(ui, 7, cr[6], false, self.color_restoring.is_some())
            .on_hover_text(col_tip)
            .clicked()
        {
            p2trace("chip color-restore clicked");
            self.color_restore_current(None);
        }

        // info bar above the strip
        let bar_rect = egui::Rect::from_min_size(
            egui::pos2(area.left(), strip_rect.top() - BAR),
            egui::vec2(area.width(), BAR),
        );
        painter.rect_filled(bar_rect, 0.0, egui::Color32::from_rgb(20, 21, 24));
        painter.rect_stroke(
            egui::Rect::from_min_size(
                bar_rect.left_top(),
                egui::vec2(bar_rect.width(), 1.0),
            ),
            0.0,
            egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(44, 46, 52)),
            egui::StrokeKind::Inside,
        );
        let f = egui::FontId::proportional(12.5);
        if self.clipboard_img.is_some() {
            let dims = self
                .tex
                .as_ref()
                .map(|t| {
                    let s = t.size_vec2();
                    format!("{}×{}", s.x as u32, s.y as u32)
                })
                .unwrap_or_default();
            let pct = self
                .tex
                .as_ref()
                .map(|t| format!("  ·  {}%", display_zoom_pct(parea, t.size_vec2(), &self.zoom)))
                .unwrap_or_default();
            painter.text(
                bar_rect.left_top() + egui::vec2(12.0, BAR / 2.0),
                egui::Align2::LEFT_CENTER,
                format!("Clipboard{pct}"),
                f.clone(),
                egui::Color32::from_rgb(214, 216, 222),
            );
            painter.text(
                bar_rect.center(),
                egui::Align2::CENTER_CENTER,
                dims,
                f.clone(),
                egui::Color32::from_rgb(138, 141, 149),
            );
            painter.text(
                bar_rect.right_center() - egui::vec2(12.0, 0.0),
                egui::Align2::RIGHT_CENTER,
                "Ctrl+Shift+S to save",
                f.clone(),
                egui::Color32::from_rgb(198, 200, 206),
            );
        } else if let Some(p) = self.current() {
            let name = p.file_name().unwrap_or_default().to_string_lossy().to_string();
            let dims = self
                .tex
                .as_ref()
                .map(|t| {
                    let s = t.size_vec2();
                    format!("{}×{}", s.x as u32, s.y as u32)
                })
                .unwrap_or_default();
            let kb = format_bytes(self.info_size);
            let pct = self
                .tex
                .as_ref()
                .map(|t| format!("  ·  {}%", display_zoom_pct(parea, t.size_vec2(), &self.zoom)))
                .unwrap_or_default();
            let mut left_txt = format!("{} / {}{}", self.index + 1, self.folder.len(), pct);
            if self.zoom.locked {
                left_txt.push_str("  ·  LOCK");
            }
            if self.slideshow.is_some() {
                left_txt.push_str("  ·  PLAY");
            }
            painter.text(
                bar_rect.left_top() + egui::vec2(12.0, BAR / 2.0),
                egui::Align2::LEFT_CENTER,
                left_txt,
                f.clone(),
                egui::Color32::from_rgb(214, 216, 222),
            );

            let mut center_parts = Vec::new();
            if !dims.is_empty() {
                center_parts.push(dims);
            }
            center_parts.push(kb);
            if area.width() >= 920.0 {
                if let Some((_, ex)) = &self.exif {
                    if let Some(sum) = ex.inline_summary() {
                        center_parts.push(sum);
                    }
                }
            }
            if let Some(anim) = &self.anim {
                if anim.frames.len() >= 2 {
                    center_parts.push(format!(
                        "{} {}/{}",
                        if anim.playing { "▶" } else { "❚❚" },
                        anim.current + 1,
                        anim.frames.len()
                    ));
                }
            }
            if self.enh {
                center_parts.push("enhanced".into());
            }
            if self.rot != 0 || self.flipped {
                center_parts.push("edited".into());
            }
            painter.text(
                bar_rect.center(),
                egui::Align2::CENTER_CENTER,
                center_parts.join("  ·  "),
                f.clone(),
                egui::Color32::from_rgb(138, 141, 149),
            );
            painter.text(
                bar_rect.right_center() - egui::vec2(12.0, 0.0),
                egui::Align2::RIGHT_CENTER,
                &name,
                f.clone(),
                egui::Color32::from_rgb(198, 200, 206),
            );
        }

        // O(visible) filmstrip tiles
        let mut hot = false;
        let mut clicked: Option<usize> = None;
        let count = if self.strip_on { self.folder.len() } else { 0 };
        let mut start = 0usize;
        let mut x = area.left() + 8.0;
        let wid = |t: &egui::TextureHandle| {
            let s = t.size_vec2();
            (s.x * (TILE / s.y)).clamp(20.0, TILE * 2.0)
        };
        if count > 0 {
            let (s_idx, x0) = strip_window_by(count, self.index, area.left(), area.right(), |i| {
                self.thumbs.get(&self.folder[i]).map(wid).unwrap_or(60.0)
            });
            start = s_idx;
            x = x0;
        }
        let strip_painter = painter.with_clip_rect(strip_rect);
        let mut vis_end = start;
        for i in start..count {
            let (w, r) = match self.thumbs.get(&self.folder[i]) {
                Some(tex) => {
                    let w = wid(tex);
                    let r = egui::Rect::from_min_size(egui::pos2(x, strip_rect.top()), egui::vec2(w, TILE));
                    strip_painter.image(tex.id(), r, uv(), egui::Color32::WHITE);
                    (w, r)
                }
                None => {
                    let r = egui::Rect::from_min_size(egui::pos2(x, strip_rect.top()), egui::vec2(60.0, TILE));
                    strip_painter.rect_filled(r, 0.0, egui::Color32::from_rgb(30, 31, 35));
                    strip_painter.rect_filled(
                        egui::Rect::from_min_size(r.min, egui::vec2(r.width(), 1.0)),
                        0.0,
                        egui::Color32::from_rgb(40, 42, 47),
                    );
                    (60.0, r)
                }
            };
            if i == self.index {
                strip_painter.rect_stroke(
                    r,
                    0.0,
                    egui::Stroke::new(2.0_f32, egui::Color32::from_rgb(56, 145, 224)),
                    egui::StrokeKind::Inside,
                );
                strip_painter.rect_filled(
                    egui::Rect::from_min_max(
                        egui::pos2(r.left(), r.bottom() - 3.0),
                        egui::pos2(r.right(), r.bottom()),
                    ),
                    0.0,
                    egui::Color32::from_rgb(56, 145, 224),
                );
            }
            let hit_r = r.intersect(strip_rect);
            if hit_r.width() > 1.0 {
                let resp = ui.allocate_rect(hit_r, egui::Sense::click());
                if resp.hovered() {
                    hot = true;
                }
                if resp.clicked() {
                    clicked = Some(i);
                }
            }
            x += w + 2.0;
            vis_end = i + 1;
            if x > area.right() {
                break;
            }
        }
        self.strip_hover = hot;
        if let Some(i) = clicked {
            self.slideshow = None;
            self.index = i;
            self.show_current();
        }

        if self.strip_on {
            let q_start = start.saturating_sub(4);
            let q_end = (vis_end + 10).min(count);
            for i in q_start..q_end {
                if let Some(n) = self.folder.get(i) {
                    if !self.thumbs.contains_key(n) {
                        self.queue_thumb(n.clone());
                    }
                }
            }
        } else if self.current().is_some() {
            for d in [-1i64, 1] {
                if let Some(n) = self.folder.get((self.index as i64 + d) as usize) {
                    if !self.thumbs.contains_key(n) {
                        self.queue_thumb(n.clone());
                    }
                }
            }
        }

        // EXIF Metadata HUD (I key)
        if self.show_info {
            let mut rows: Vec<(String, String)> = Vec::new();
            if let Some(p) = self.current() {
                rows.push((
                    "File".into(),
                    p.file_name().unwrap_or_default().to_string_lossy().to_string(),
                ));
            } else if self.clipboard_img.is_some() {
                rows.push(("Source".into(), "Clipboard".into()));
            }
            if let Some(t) = &self.tex {
                let s = t.size_vec2();
                rows.push(("Size".into(), format!("{} × {} px", s.x as u32, s.y as u32)));
            }
            if self.info_size > 0 {
                rows.push(("Disk".into(), format_bytes(self.info_size)));
            }
            if let Some((_, ex)) = &self.exif {
                for (k, v) in ex.hud_rows() {
                    rows.push((k.to_string(), v));
                }
            }
            if let Some(anim) = &self.anim {
                rows.push(("Frames".into(), format!("{} ({})", anim.frames.len(), if anim.playing { "playing" } else { "paused" })));
            }
            if !rows.is_empty() {
                let row_h = 20.0f32;
                let hud_w = 310.0f32.min((parea.width() - 28.0).max(200.0));
                let hud_h = 20.0 + rows.len() as f32 * row_h;
                let hud_rect = egui::Rect::from_min_size(
                    egui::pos2(parea.left() + 14.0, parea.top() + 14.0),
                    egui::vec2(hud_w, hud_h),
                );
                painter.rect_filled(
                    hud_rect,
                    8.0,
                    egui::Color32::from_rgba_premultiplied(16, 18, 23, 224),
                );
                painter.rect_stroke(
                    hud_rect,
                    8.0,
                    egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(52, 57, 68)),
                    egui::StrokeKind::Inside,
                );
                let kf = egui::FontId::proportional(11.5);
                let vf = egui::FontId::proportional(12.0);
                for (idx, (k, v)) in rows.iter().enumerate() {
                    let y = hud_rect.top() + 10.0 + idx as f32 * row_h + row_h * 0.5;
                    painter.text(
                        egui::pos2(hud_rect.left() + 12.0, y),
                        egui::Align2::LEFT_CENTER,
                        k,
                        kf.clone(),
                        egui::Color32::from_rgb(138, 144, 158),
                    );
                    painter.text(
                        egui::pos2(hud_rect.left() + 82.0, y),
                        egui::Align2::LEFT_CENTER,
                        v,
                        vf.clone(),
                        egui::Color32::from_rgb(228, 232, 240),
                    );
                }
            }
        }

        // Color picker live loupe near cursor
        if self.pick_mode {
            if let (Some(pos), Some(tex)) = (ptr_pos, &self.tex) {
                let rect = fit_rect(parea, tex.size_vec2(), &self.zoom);
                if rect.contains(pos) {
                    let u = ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
                    let v = ((pos.y - rect.top()) / rect.height()).clamp(0.0, 1.0);
                    if let Some(px) = self.peek_pixel_cached(u, v) {
                        let hex = format!("#{:02X}{:02X}{:02X}", px[0], px[1], px[2]);
                        let lx = (pos.x + 16.0).min(parea.right() - 108.0).max(parea.left() + 6.0);
                        let ly = (pos.y - 34.0).max(parea.top() + 6.0);
                        let pill = egui::Rect::from_min_size(egui::pos2(lx, ly), egui::vec2(96.0, 26.0));
                        painter.rect_filled(pill, 6.0, egui::Color32::from_rgba_premultiplied(18, 20, 25, 235));
                        painter.rect_stroke(pill, 6.0, egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(64, 70, 84)), egui::StrokeKind::Inside);
                        let swatch = egui::Rect::from_min_size(egui::pos2(pill.left() + 6.0, pill.top() + 5.0), egui::vec2(16.0, 16.0));
                        painter.rect_filled(swatch, 3.0, egui::Color32::from_rgb(px[0], px[1], px[2]));
                        painter.rect_stroke(swatch, 3.0, egui::Stroke::new(1.0_f32, egui::Color32::WHITE), egui::StrokeKind::Inside);
                        painter.text(
                            egui::pos2(swatch.right() + 7.0, pill.center().y),
                            egui::Align2::LEFT_CENTER,
                            hex,
                            egui::FontId::monospace(11.5),
                            egui::Color32::from_rgb(235, 238, 245),
                        );
                    }
                }
            }
        }

        // Before/After badge OR Toast pill at top-center
        let badge_msg: Option<(String, u8)> = if comparing {
            Some(("ORIGINAL".to_string(), 235))
        } else if let Some((msg, t)) = &self.toast {
            let rem = TOAST_TTL.saturating_sub(t.elapsed()).as_secs_f32();
            let alpha = ((rem / 0.30).clamp(0.0, 1.0) * 230.0) as u8;
            Some((msg.clone(), alpha))
        } else {
            None
        };
        if let Some((msg, alpha)) = badge_msg {
            if alpha > 0 {
                let w = (msg.chars().count() as f32 * 7.2 + 28.0).clamp(90.0, 360.0);
                let pill = egui::Rect::from_center_size(
                    egui::pos2(parea.center().x, parea.top() + 24.0),
                    egui::vec2(w, 28.0),
                );
                painter.rect_filled(
                    pill,
                    14.0,
                    egui::Color32::from_rgba_premultiplied(20, 22, 28, alpha),
                );
                painter.rect_stroke(
                    pill,
                    14.0,
                    egui::Stroke::new(1.0_f32, egui::Color32::from_rgba_premultiplied(74, 82, 98, alpha)),
                    egui::StrokeKind::Inside,
                );
                painter.text(
                    pill.center(),
                    egui::Align2::CENTER_CENTER,
                    msg,
                    egui::FontId::proportional(12.5),
                    egui::Color32::from_rgba_unmultiplied(238, 240, 246, alpha),
                );
            }
        }

        // Confirm Recycle Bin delete modal
        if let Some(del_path) = self.confirm_delete.clone() {
            painter.rect_filled(area, 0.0, egui::Color32::from_black_alpha(145));
            let _ = ui.allocate_rect(area, egui::Sense::click());
            let card = egui::Rect::from_center_size(area.center(), egui::vec2(360.0, 136.0));
            painter.rect_filled(card, 10.0, egui::Color32::from_rgb(24, 26, 32));
            painter.rect_stroke(
                card,
                10.0,
                egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(62, 68, 82)),
                egui::StrokeKind::Inside,
            );
            painter.text(
                egui::pos2(card.left() + 20.0, card.top() + 26.0),
                egui::Align2::LEFT_CENTER,
                "Move to Recycle Bin?",
                egui::FontId::proportional(15.5),
                egui::Color32::from_rgb(240, 242, 248),
            );
            let fname = del_path.file_name().unwrap_or_default().to_string_lossy().to_string();
            let short_name = if fname.chars().count() > 40 {
                let tail: String = fname.chars().take(37).collect();
                format!("{tail}…")
            } else {
                fname
            };
            painter.text(
                egui::pos2(card.left() + 20.0, card.top() + 54.0),
                egui::Align2::LEFT_CENTER,
                short_name,
                egui::FontId::proportional(12.5),
                egui::Color32::from_rgb(156, 162, 176),
            );
            let cancel_r = egui::Rect::from_min_size(
                egui::pos2(card.right() - 252.0, card.bottom() - 46.0),
                egui::vec2(104.0, 30.0),
            );
            let del_r = egui::Rect::from_min_size(
                egui::pos2(card.right() - 138.0, card.bottom() - 46.0),
                egui::vec2(120.0, 30.0),
            );
            let c_resp = ui.allocate_rect(cancel_r, egui::Sense::click());
            painter.rect_filled(
                cancel_r,
                6.0,
                if c_resp.hovered() {
                    egui::Color32::from_rgb(56, 62, 74)
                } else {
                    egui::Color32::from_rgb(40, 44, 54)
                },
            );
            painter.text(
                cancel_r.center(),
                egui::Align2::CENTER_CENTER,
                "Cancel (Esc)",
                egui::FontId::proportional(12.5),
                egui::Color32::WHITE,
            );
            let d_resp = ui.allocate_rect(del_r, egui::Sense::click());
            painter.rect_filled(
                del_r,
                6.0,
                if d_resp.hovered() {
                    egui::Color32::from_rgb(214, 58, 48)
                } else {
                    egui::Color32::from_rgb(184, 44, 36)
                },
            );
            painter.text(
                del_r.center(),
                egui::Align2::CENTER_CENTER,
                "Delete (Enter)",
                egui::FontId::proportional(12.5),
                egui::Color32::WHITE,
            );
            if c_resp.clicked() {
                self.confirm_delete = None;
            } else if d_resp.clicked() {
                self.confirm_and_delete_current();
            }
        }

        if let Some(e) = &self.error.clone() {
            painter.text(
                area.center(),
                egui::Align2::CENTER_CENTER,
                e,
                egui::FontId::proportional(14.0),
                egui::Color32::from_rgb(230, 120, 120),
            );
        }
        if self.tex.is_none() && self.error.is_none() {
            let msg = match self.current() {
                Some(p) if is_raw(p) => "Decoding RAW…",
                Some(_) => "Loading…",
                None => "No image — drop a photo here · Ctrl+O",
            };
            painter.text(
                area.center(),
                egui::Align2::CENTER_CENTER,
                msg,
                egui::FontId::proportional(14.0),
                egui::Color32::from_rgb(226, 229, 236),
            );
        }
    }
}

/// Full-texture UV rect. egui expects NORMALIZED [0,1] UVs — pixel-sized
/// ones (0..width) clamp to the edge, so the whole photo rendered as a single
/// color (the bottom-right pixel) and tiles looked monochrome.
fn uv() -> egui::Rect {
    egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0))
}

/// Fit/fill/width/height/actual rect for a texture inside the view area.
fn fit_rect(area: egui::Rect, size: egui::Vec2, z: &Zoom) -> egui::Rect {
    if size.x <= 0.0 || size.y <= 0.0 || area.is_negative() {
        return area;
    }
    let k = k_of(z, area, size);
    let r = egui::Rect::from_center_size(area.center(), size * k);
    egui::Rect::from_min_max(r.min + z.offset, r.max + z.offset)
}

/// The magnification the zoom state currently implies (img px → view px).
fn k_of(z: &Zoom, area: egui::Rect, size: egui::Vec2) -> f32 {
    let (sx, sy) = (area.width() / size.x, area.height() / size.y);
    let k = match z.mode {
        ZoomMode::Fill => sx.max(sy),
        ZoomMode::Width => sx,
        ZoomMode::Height => sy,
        ZoomMode::Actual => 1.0,
        ZoomMode::Fit => sx.min(sy),
    };
    k * z.scale
}

/// The old viewer's pan rule: an axis where the image FITS is centred
/// (there is nothing to pan to); an axis where it is BIGGER pans freely so
/// the anchor stays honoured exactly ("free while pannable, centred once
/// the image fits" — test_zoom_anchor).
fn clamp_view(z: &mut Zoom, area: egui::Rect, size: egui::Vec2) {
    if size.x <= 0.0 || area.is_negative() {
        return;
    }
    let ext = size * k_of(z, area, size);
    if ext.x <= area.width() {
        z.offset.x = 0.0;
    }
    if ext.y <= area.height() {
        z.offset.y = 0.0;
    }
}

/// One wheel/±zoom step anchored at `pt`: the image point under the cursor
/// stays under it (old viewer rule — test_zoom_anchor ported as zoom_anchor).
/// The fit→free transition re-bases `scale` to the CURRENT effective k first,
/// so switching modes never jumps the magnification.
fn zoom_step(z: &mut Zoom, area: egui::Rect, size: egui::Vec2, f: f32, pt: egui::Pos2) {
    if size.x <= 0.0 || area.is_negative() || f <= 0.0 {
        return;
    }
    let old = fit_rect(area, size, z);
    if old.width() <= 0.0 {
        return;
    }
    z.mode = ZoomMode::Actual;
    z.scale = ((old.width() / size.x) * f).clamp(0.02, 64.0);
    let new = fit_rect(area, size, z);
    let rx = new.width() / old.width();
    let ry = new.height() / old.height();
    z.offset += egui::vec2(
        pt.x - (pt.x - old.min.x) * rx - new.min.x,
        pt.y - (pt.y - old.min.y) * ry - new.min.y,
    );
    clamp_view(z, area, size);
}

#[cfg(test)]
mod decode_tests {
    use super::*;

    #[test]
    fn decode_pic1() {
        let p = std::path::Path::new(r"Z:\hermes\picasa-photo-viewer\testpics\pic1.jpg");
        if !p.exists() {
            return;
        }
        let img = read_image(p).expect("decode failed");
        println!("dims: {}x{}", img.width(), img.height());
        let rgba = img.to_rgba8();
        for (x, y, label) in [
            (0usize, 0usize, "topleft"),
            (800, 500, "center"),
            (1599, 999, "botright"),
            (800, 10, "toprow"),
        ] {
            let px = rgba.get_pixel(x as u32, y as u32);
            println!("{label} ({x},{y}): {:?}", px.0);
        }
        let mut sum = [0u64; 3];
        let mut n = 0u64;
        for py in rgba.as_chunks::<4>().0.iter().step_by(137) {
            sum[0] += py[0] as u64;
            sum[1] += py[1] as u64;
            sum[2] += py[2] as u64;
            n += 1;
        }
        println!("mean: ({},{},{}) over {} samples", sum[0] / n, sum[1] / n, sum[2] / n, n);
        // PIL reference: dims 1600x1000, topleft ~61, mean (58,53,72)
    }

    /// Disk cache round-trip: save a decoded photo, load it back, pixels
    /// must survive unchanged (PNG is lossless). This is the guard that the
    /// cache serves EXACTLY what a demosaic produced — a silent colour shift
    /// here would be invisible until the user saw it.
    #[test]
    fn disk_cache_roundtrip() {
        let src = std::path::Path::new(
            r"Z:\hermes\projects\picoSun2\testdata\sample.arw",
        );
        if !src.exists() {
            return;
        }
        // decode once, save to cache
        let img = read_raw(src, true).expect("decode");
        save_to_disk_cache(src, &img);
        save_cache_meta(src);
        // load from cache
        let back = load_from_disk_cache(src).expect("cache hit");
        assert_eq!(back.width(), img.width());
        assert_eq!(back.height(), img.height());
        let a = img.to_rgb8();
        let b = back.to_rgb8();
        // lossless PNG: every pixel must match
        assert!(a.pixels().zip(b.pixels()).all(|(x, y)| x == y));
    }

    /// Stale cache must not serve an old decode: touch the source's mtime
    /// after caching, then read_image must NOT return the cached bytes
    /// (it re-decodes). Guarded by the .meta sidecar — a photo edited after
    /// caching must show the edit, not the cached original.
    #[test]
    fn disk_cache_staleness() {
        use std::io::Write;
        let dir = std::env::temp_dir().join("p2_cache_test");
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("tiny.png");
        // write the SOURCE first — cache_is_fresh stats the source file
        let red = DynamicImage::ImageRgb8(image::RgbImage::from_fn(4, 4, |_, _| {
            image::Rgb([255, 0, 0])
        }));
        let mut buf = std::io::Cursor::new(Vec::new());
        red.write_to(&mut buf, image::ImageFormat::Png).unwrap();
        std::fs::write(&src, buf.into_inner()).unwrap();
        // 4x4 red decoded image
        let img = red.clone();
        save_to_disk_cache(&src, &img);
        save_cache_meta(&src);
        assert!(cache_is_fresh(&src), "fresh cache after save");
        // source changes: 4x4 blue, different mtime
        let blue = DynamicImage::ImageRgb8(image::RgbImage::from_fn(4, 4, |_, _| {
            image::Rgb([0, 0, 255])
        }));
        let mut buf = std::io::Cursor::new(Vec::new());
        blue.write_to(&mut buf, image::ImageFormat::Png).unwrap();
        let bytes = buf.into_inner();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        // rewrite with a NEW mtime (1.1s sleep ensures the mtime differs)
        let _ = std::fs::remove_file(&src);
        let mut f = std::fs::File::create(&src).unwrap();
        f.write_all(&bytes).unwrap();
        drop(f);
        assert!(
            !cache_is_fresh(&src),
            "stale cache after source mtime/len change"
        );
    }

    /// The 147px preview must be valid on its own — it has no `.meta`
    /// sidecar, and it must NOT be tied to the master cache. Regression:
    /// `read_thumb` used `cache_is_fresh`, so a photo whose master was never
    /// opened re-decoded its full JPEG on every launch.
    #[test]
    fn thumb_cache_is_independent_of_the_master_cache() {
        use std::io::Write;
        let dir = std::env::temp_dir().join("p2_thumb_test");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("tiny.png");
        let red = DynamicImage::ImageRgb8(image::RgbImage::from_fn(4, 4, |_, _| {
            image::Rgb([255, 0, 0])
        }));
        let mut buf = std::io::Cursor::new(Vec::new());
        red.write_to(&mut buf, image::ImageFormat::Png).unwrap();
        std::fs::write(&src, buf.into_inner()).unwrap();
        // no save_cache_meta() here — the master cache was never written
        let _ = std::fs::create_dir_all(cache_dir(&src));
        let mut buf = std::io::Cursor::new(Vec::new());
        red.write_to(&mut buf, image::ImageFormat::Png).unwrap();
        std::fs::write(cache_thumb(&src), buf.into_inner()).unwrap();
        assert!(
            thumb_is_fresh(&src),
            "a fresh thumb is valid without a master cache"
        );
        // source touched later → the thumb is stale
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let mut f = std::fs::File::create(&src).unwrap();
        f.write_all(red.to_rgba8().as_raw()).unwrap();
        drop(f);
        assert!(!thumb_is_fresh(&src), "a thumb older than its source is stale");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Cache files live in `<dir>/.p2cache/` — anything inside it must never
    /// be counted as a photo. The .png files inside end in .png, and without
    /// the filter the folder scan sees every cached photo twice.
    #[test]
    fn cache_sidecar_is_not_an_image() {
        let p = |s: &str| std::path::PathBuf::from(s);
        assert!(!is_image(&p("photos/.p2cache/IMG_1.JPG.png")));
        assert!(!is_image(&p("photos/.p2cache/IMG_1.JPG.meta")));
        assert!(!is_image(&p("photos/.p2cache/shot.arw.png")));
        // real photos still count
        assert!(is_image(&p("IMG_1.JPG")));
        assert!(is_image(&p("shot.arw")));
        assert!(is_image(&p("a.png")));
        assert!(is_image(&p("b.PNG")));
    }

    /// Where does the load time actually go? decode vs the RGB→RGBA
    /// conversion that used to run on the UI thread. Fails only if decode
    /// takes absurdly long (>5s for a 1600x1000 JPEG), not on timing noise.
    #[test]
    fn decode_timing_pic1() {
        let p = std::path::Path::new(r"Z:\hermes\picasa-photo-viewer\testpics\pic1.jpg");
        if !p.exists() {
            return;
        }
        let t0 = std::time::Instant::now();
        let img = read_image(p).expect("decode failed");
        let t1 = std::time::Instant::now();
        let _cimg = to_color_image(&img);
        let t2 = std::time::Instant::now();
        let d = img.width() * img.height();
        eprintln!(
            "decode {:>7.1}ms  convert {:>7.1}ms  total {:>7.1}ms  ({}x{}, {:.1}MP)",
            t1.duration_since(t0).as_secs_f64() * 1e3,
            t2.duration_since(t1).as_secs_f64() * 1e3,
            t2.duration_since(t0).as_secs_f64() * 1e3,
            img.width(),
            img.height(),
            d as f64 / 1e6
        );
        let total = t2.duration_since(t0).as_secs_f64();
        assert!(total < 5.0, "decode+convert took {total:.2}s — a real regression");
    }

    /// The real RAW path the user hit: full 26MP a7R decode + demosaic +
    /// ColorImage conversion, all on the master worker thread. This is what
    /// the "loading is slow" report measures when the file is an ARW.
    #[test]
    fn decode_timing_arw() {
        let p = std::path::Path::new(r"Z:\hermes\projects\picoSun2\testdata\sample.arw");
        if !p.exists() {
            return;
        }
        // cold start: drop any sidecar a previous test left next to the file
        let _ = std::fs::remove_file(cache_sidecar(p));
        let _ = std::fs::remove_file(cache_meta_sidecar(p));
        let t0 = std::time::Instant::now();
        // Reproduce the production master pool exactly: spawn_master runs the
        // decode on a multi-thread rayon (the 1-thread version made the 26MP
        // par_chunks_mut demosaic serialise — 12.4s vs 3.8s).
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(rayon::current_num_threads().max(2))
            .build()
            .unwrap();
        let (img, t1_inner) = pool.install(|| {
            let t = std::time::Instant::now();
            let img = read_raw(p, true).expect("arw decode");
            (img, t)
        });
        let t1 = std::time::Instant::now();
        let _cimg = to_color_image(&img);
        let t2 = std::time::Instant::now();
        // write cache + meta, then re-read through the real load path
        // (read_image hits the disk cache first, but only when fresh)
        save_to_disk_cache(p, &img);
        save_cache_meta(p);
        let t3 = std::time::Instant::now();
        let cached = read_image(p).expect("cache hit");
        let t4 = std::time::Instant::now();
        // split the 4s: rawler file read vs demosaic. Re-open so the timing
        // separates the two phases of read_raw().
        let _raw2 = rawler::decode_file(p).ok();
        let t5 = std::time::Instant::now();
        eprintln!(
            "ARW cold {:>7.1}ms  convert {:>7.1}ms  total {:>7.1}ms  | CACHED load {:>7.1}ms  | rawler::decode_file {:>7.1}ms  ({}x{}, {:.1}MP)",
            t1.duration_since(t1_inner).as_secs_f64() * 1e3,
            t2.duration_since(t1).as_secs_f64() * 1e3,
            t2.duration_since(t0).as_secs_f64() * 1e3,
            t4.duration_since(t3).as_secs_f64() * 1e3,
            t5.duration_since(t4).as_secs_f64() * 1e3,
            img.width(),
            img.height(),
            (img.width() * img.height()) as f64 / 1e6
        );
        assert_eq!(cached.width(), img.width());
        assert_eq!(cached.height(), img.height());
        // ponytail: cache benefit guard. A 26MP 15-bit ARW decodes in ~8s; a
        // cached PNG reload is still a big 27MB read — measured 0.97s release.
        // `cargo test` builds debug, where the uninlined `image` PNG decoder
        // runs ~6x slower (6.0s here) and the demosaic ~9x slower, so both
        // budgets are profile aware: still catch a real regression, never
        // flake on a busy debug run.
        let cached_s = t4.duration_since(t3).as_secs_f64();
        let cache_budget = if cfg!(debug_assertions) { 20.0 } else { 3.0 };
        assert!(
            cached_s < cache_budget,
            "cached load {cached_s:.2}s — too slow to matter"
        );
        // a 26MP demosaic on one thread is seconds; that is the visible hitch
        let decode_budget = if cfg!(debug_assertions) { 180.0 } else { 30.0 };
        let decode_s = t2.duration_since(t0).as_secs_f64();
        assert!(
            decode_s < decode_budget,
            "ARW decode absurdly slow: {decode_s:.1}s"
        );
    }
}

#[cfg(test)]
mod zoom_tests {
    use super::*;

    /// display_to_src must invert bake_color's gather exactly: for every
    /// display pixel under every rot/flip, asking for its centre (u,v)
    /// must return the master pixel bake_color copied from. Guards the
    /// colour picker against reading the mirrored/opposite corner.
    #[test]
    fn display_to_src_inverts_bake_color() {
        let (sw, sh) = (7u32, 5u32);
        // bake_color's gather (rot/flip only, no enhance): read from src.
        for rot in 0..4u8 {
            for flipped in [false, true] {
                let (dw, dh) = if rot % 2 == 1 { (sh, sw) } else { (sw, sh) };
                for dy in 0..dh {
                    for dx in 0..dw {
                        let xf = if flipped { dw - 1 - dx } else { dx };
                        let want = match rot & 3 {
                            1 => (dy, sh - 1 - xf),
                            2 => (sw - 1 - xf, sh - 1 - dy),
                            3 => (sw - 1 - dy, xf),
                            _ => (xf, dy),
                        };
                        let u = (dx as f32 + 0.5) / dw as f32;
                        let v = (dy as f32 + 0.5) / dh as f32;
                        assert_eq!(
                            display_to_src(u, v, rot, flipped, sw, sh),
                            want,
                            "rot={rot} flip={flipped} disp=({dx},{dy})"
                        );
                    }
                }
            }
        }
    }


    const VIEW: (f32, f32) = (1000.0, 700.0);
    const IMG: (f32, f32) = (4000.0, 3000.0);

    fn area() -> egui::Rect {
        egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(VIEW.0, VIEW.1))
    }
    fn img() -> egui::Vec2 {
        egui::vec2(IMG.0, IMG.1)
    }
    /// The image-space point currently under `pt` (the old test's img_point).
    fn img_point(z: &Zoom, pt: egui::Pos2) -> egui::Pos2 {
        let r = fit_rect(area(), img(), z);
        egui::pos2(
            (pt.x - r.min.x) / (r.width() / IMG.0),
            (pt.y - r.min.y) / (r.height() / IMG.1),
        )
    }
    fn drift(a: egui::Pos2, b: egui::Pos2) -> f32 {
        (a.x - b.x).abs().max((a.y - b.y).abs())
    }

    #[test]
    fn wheel_zoom_is_anchored_at_the_cursor() {
        let mut z = Zoom::default(); // fit
        let pt = egui::pos2(250.0, 200.0); // well off-centre: drift would show
        let k0 = k_of(&z, area(), img());
        let p0 = img_point(&z, pt);
        for _ in 0..8 {
            zoom_step(&mut z, area(), img(), 1.15, pt);
        }
        let k1 = k_of(&z, area(), img());
        assert!(
            (k1 / k0 - 1.15f32.powi(8)).abs() < 1e-3,
            "fit→free must not jump the magnification: k {k0} → {k1}"
        );
        assert!(drift(img_point(&z, pt), p0) < 0.5, "wheel-in anchored");
        // zoom back out while the image still fills the view: still anchored
        for _ in 0..4 {
            zoom_step(&mut z, area(), img(), 1.0 / 1.15, pt);
        }
        assert!(drift(img_point(&z, pt), p0) < 0.5, "wheel-out anchored");
        // a different anchor must give a different result (anchor drives it)
        let mut a = Zoom::default();
        let mut b = Zoom::default();
        zoom_step(&mut a, area(), img(), 1.15, egui::pos2(200.0, 150.0));
        zoom_step(&mut b, area(), img(), 1.15, egui::pos2(800.0, 550.0));
        assert!(
            (fit_rect(area(), img(), &a).left() - fit_rect(area(), img(), &b).left()).abs() > 1.0,
            "the anchor point actually drives the result"
        );
    }

    #[test]
    fn axes_clamp_independently() {
        // tiny: centred on both axes (nothing to pan to)
        let mut z = Zoom {
            mode: ZoomMode::Actual,
            scale: 0.02,
            offset: egui::vec2(500.0, -300.0),
            ..Default::default()
        };
        clamp_view(&mut z, area(), img());
        let r = fit_rect(area(), img(), &z);
        assert!(
            (r.center().x - VIEW.0 / 2.0).abs() < 1.0 && (r.center().y - VIEW.1 / 2.0).abs() < 1.0,
            "tiny zoom centres, got {:?}",
            r.center()
        );

        // bigger than the view: panning is FREE — the old viewer honours
        // the anchor exactly and never fights the drag ("free while
        // pannable, centred once the image fits")
        z.scale = 2.0;
        z.offset = egui::vec2(77.0, -55.0);
        clamp_view(&mut z, area(), img());
        assert!(
            z.offset == egui::vec2(77.0, -55.0),
            "bigger axis pans freely, got {:?}",
            z.offset
        );

        // wider than the view but shorter: free horizontally, centred
        // vertically — the two axes decide alone
        let wide = egui::vec2(4000.0, 2000.0);
        let mut z = Zoom {
            mode: ZoomMode::Actual,
            scale: 0.26, // → 1040×520 in 1000×700
            offset: egui::vec2(777.0, -555.0),
            ..Default::default()
        };
        clamp_view(&mut z, area(), wide);
        assert!(z.offset.x == 777.0, "wide axis stays free: {}", z.offset.x);
        assert!(z.offset.y == 0.0, "short axis centred: {}", z.offset.y);
        let r = fit_rect(area(), wide, &z);
        assert!(
            (r.center().y - VIEW.1 / 2.0).abs() < 1.0,
            "short axis centred: {:?}",
            r.center()
        );
    }

    #[test]
    fn a_fitted_axis_cannot_be_panned() {
        // fit view: every axis fits → a drag is reset, the photo cannot be
        // lost in the letterbox (the dizzying drift the old notes warn about)
        let mut z = Zoom {
            offset: egui::vec2(40.0, -30.0), // 933×700 fitted into 1000×700
            ..Default::default()
        };
        clamp_view(&mut z, area(), img());
        assert!(
            z.offset == egui::Vec2::ZERO,
            "fitted photo centres, got {:?}",
            z.offset
        );
    }
}

#[cfg(test)]
mod exif_tests {
    use super::*;

    /// Smallest little-endian JPEG carrying one EXIF orientation entry,
    /// built byte-by-byte so the test needs no external fixture.
    fn jpeg_with_orientation(orient: u16) -> Vec<u8> {
        let mut v: Vec<u8> = vec![0xFF, 0xD8]; // SOI
        let mut app1: Vec<u8> = Vec::new();
        app1.extend_from_slice(b"Exif\0\0II*\0");
        app1.extend_from_slice(&8u32.to_le_bytes()); // IFD0 at 8
        app1.extend_from_slice(&1u16.to_le_bytes()); // one entry
        app1.extend_from_slice(&0x0112u16.to_le_bytes()); // tag
        app1.extend_from_slice(&3u16.to_le_bytes()); // SHORT
        app1.extend_from_slice(&1u32.to_le_bytes()); // count
        app1.extend_from_slice(&orient.to_le_bytes());
        app1.extend_from_slice(&[0, 0]); // SHORT value pads to 4 bytes
        app1.extend_from_slice(&0u32.to_le_bytes()); // next IFD = none
        let len = (app1.len() + 2) as u16;
        v.extend_from_slice(&[0xFF, 0xE1]);
        v.extend_from_slice(&len.to_be_bytes());
        v.extend_from_slice(&app1);
        v.extend_from_slice(&[0xFF, 0xDA]); // SOS: scan follows
        v
    }

    #[test]
    fn exif_orientation_reads_every_value() {
        let dir = std::env::temp_dir().join("p2_exif_test");
        let _ = std::fs::create_dir_all(&dir);
        for o in 1..=8u16 {
            let f = dir.join(format!("o{o}.jpg"));
            std::fs::write(&f, jpeg_with_orientation(o)).unwrap();
            assert_eq!(exif_orientation(&f), o, "value {o}");
        }
        // big-endian ("MM") header must read too: rebuild with MM mark
        let mut bytes = jpeg_with_orientation(6);
        bytes[11] = b'M';
        bytes[12] = b'M';
        // MM is big-endian: every field must be BE too, so rebuild fully
        let mut mm: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE1];
        let mut app1: Vec<u8> = b"Exif\0\0MM\0*".to_vec();
        app1.extend_from_slice(&8u32.to_be_bytes());
        app1.extend_from_slice(&1u16.to_be_bytes());
        app1.extend_from_slice(&0x0112u16.to_be_bytes());
        app1.extend_from_slice(&3u16.to_be_bytes());
        app1.extend_from_slice(&1u32.to_be_bytes());
        app1.extend_from_slice(&6u16.to_be_bytes());
        app1.extend_from_slice(&[0, 0]);
        app1.extend_from_slice(&0u32.to_be_bytes());
        let len = (app1.len() + 2) as u16;
        mm.extend_from_slice(&len.to_be_bytes());
        mm.extend_from_slice(&app1);
        mm.extend_from_slice(&[0xFF, 0xDA]);
        let mm_f = dir.join("mm6.jpg");
        std::fs::write(&mm_f, &mm).unwrap();
        let _ = &bytes;
        assert_eq!(exif_orientation(&mm_f), 6, "big-endian");
        // missing files never panic — default upright
        assert_eq!(exif_orientation(Path::new("nope.jpg")), 1);
    }

    /// decode_regular must rotate the stored pixels so a sideways camera
    /// frame (orientation 6) opens upright: a 4x2 landscape frame stored
    /// with tag 6 must come back 2x4 portrait.
    #[test]
    fn decode_regular_applies_exif_orientation() {
        let dir = std::env::temp_dir().join("p2_exif_test");
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("landscape.jpg");
        let mut img = image::RgbImage::new(4, 2);
        for y in 0..2 {
            for x in 0..4 {
                img.put_pixel(x, y, image::Rgb([
                    (x * 60) as u8,
                    (y * 120) as u8,
                    ((x + y) * 30) as u8,
                ]));
            }
        }
        let mut buf = std::io::Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(img)
            .write_to(&mut buf, image::ImageFormat::Jpeg)
            .unwrap();
        let mut bytes = buf.into_inner();
        let app1 = jpeg_with_orientation(6);
        // splice the whole APP1 segment right after SOI, before JFIF APP0
        bytes.splice(2..2, app1[2..app1.len() - 2].to_vec());
        std::fs::write(&src, &bytes).unwrap();
        let out = decode_regular(&src).expect("decode");
        assert_eq!((out.width(), out.height()), (2, 4), "6 rotates to portrait");
    }
}


mod raw_tests {
    #[allow(unused_imports)] // used by the raw tests; clippy sees the cfg(test) strip
    use super::*;

    /// A real Sony ARW (raw.pixls.us, ILCE-7RM5): decodes, sane dimensions,
    /// and the white balance/levels produce a roughly neutral photo — a
    /// channel scaled by the wrong WB convention lands far from the others.
    #[test]
    fn decode_sample_arw() {
        let p = Path::new(r"Z:\hermes\projects\picoSun2\testdata\sample.arw");
        if !p.exists() {
            eprintln!("no ARW sample on this machine, skipping");
            return;
        }
        let img = read_raw(p, true).expect("arw decode");
        println!("arw: {}x{}", img.width(), img.height());
        assert!(img.width() > 1000 && img.height() > 700, "sensor dims");

        let rgb = img.to_rgb8();
        let mut sums = [0f64; 3];
        let mut n = 0f64;
        for px in rgb.as_chunks::<4001>().0.iter() {
            // prime stride: samples every channel across the whole frame
            sums[0] += px[0] as f64;
            sums[1] += px[1] as f64;
            sums[2] += px[2] as f64;
            n += 1.0;
        }
        let mean = [sums[0] / n, sums[1] / n, sums[2] / n];
        println!("mean RGB: {:.0},{:.0},{:.0}", mean[0], mean[1], mean[2]);
        for (c, m) in mean.iter().enumerate() {
            assert!(*m > 10.0 && *m < 245.0, "channel {c} mean {m}");
        }
        let mn = mean.iter().cloned().fold(f64::INFINITY, f64::min);
        let mx = mean.iter().cloned().fold(0.0f64, f64::max);
        assert!(
            mx / mn.max(1.0) < 2.5,
            "channels wildly apart (WB/level bug): {:?}",
            mean
        );

        // thumb path: 2×2 CFA average, roughly half size, also sane
        let thumb = read_raw(p, false).expect("arw thumb decode");
        println!("thumb: {}x{}", thumb.width(), thumb.height());
        assert!(thumb.width() > 500 && thumb.width() < img.width());
    }
    #[test]
    fn enhance_stretches_levels_and_balances_white() {
        // a photo with no black and no white and a warm cast on every channel
        let mut img = image::RgbImage::new(64, 64);
        for (x, y, p) in img.enumerate_pixels_mut() {
            let t = (x + y) % 20;
            *p = image::Rgb([70 + t as u8, 60 + t as u8, 50 + t as u8]);
        }
        let out = apply_enhance_owned(DynamicImage::ImageRgb8(img)).to_rgb8();
        assert_eq!((out.width(), out.height()), (64, 64), "dims must survive");
        let (mut lo, mut hi) = (255u8, 0u8);
        for p in out.pixels() {
            lo = lo.min(p.0[0]);
            hi = hi.max(p.0[0]);
        }
        assert!(lo < 20 && hi > 235, "levels not stretched: {lo}..{hi}");
        let mean = |c: usize| {
            out.pixels().map(|p| p.0[c] as f64).sum::<f64>() / (out.width() * out.height()) as f64
        };
        assert!((mean(0) - mean(2)).abs() < 12.0, "WB not balanced");
    }

    #[test]
    fn enhance_keeps_sixteen_bit_depth() {
        let img = DynamicImage::ImageRgb16(image::ImageBuffer::from_pixel(
            8,
            8,
            image::Rgb([8000u16, 20000, 40000]),
        ));
        match apply_enhance_owned(img) {
            DynamicImage::ImageRgb16(o) => {
                assert!(o.get_pixel(0, 0).0[0] < 8000, "dark end not lifted");
            }
            other => panic!("depth dropped to {:?}", other.color()),
        }
    }

    #[test]
    fn save_target_never_writes_a_raw_in_place() {
        assert_eq!(
            save_target(Path::new("C:/x/IMG_1.ARW")),
            PathBuf::from("C:/x/IMG_1_edited.jpg")
        );
        assert_eq!(save_target(Path::new("C:/x/a.JPG")), PathBuf::from("C:/x/a.JPG"));
        assert_eq!(save_target(Path::new("C:/x/a.png")), PathBuf::from("C:/x/a.png"));
    }

    #[test]
    fn save_image_writes_a_jpeg_without_visible_loss() {
        let dir = std::env::temp_dir().join("p2_enh_test");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let out = dir.join("t.jpg");
        let mut img = image::RgbImage::new(32, 32);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = image::Rgb([((x * 3 + y) % 256) as u8, 128, 200]);
        }
        save_image(&DynamicImage::ImageRgb8(img), &out).expect("jpeg write");
        let back = read_image(&out).expect("jpeg read").to_rgb8();
        let g = back.get_pixel(8, 8).0[1] as i16;
        assert!((g - 128).abs() <= 3, "q97 changed a flat green: {g}");
        let _ = std::fs::remove_file(&out);
    }

    /// The one-pass screen bake must be pixel-identical to the reference path
    /// (image-crate rotate/flip + enhance + to_color_image).
    #[test]
    fn bake_color_matches_the_reference_path() {
        let mut img = image::RgbImage::new(7, 4);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = image::Rgb([
                (x * 31 + y * 7) as u8,
                (x * 5 + y * 43) as u8,
                (x * 17 + y * 11 + 60) as u8,
            ]);
        }
        let img = DynamicImage::ImageRgb8(img);
        for rot in 0..4u8 {
            for flipped in [false, true] {
                for enh in [false, true] {
                    let want = {
                        let d = apply_xform(&img, rot, flipped);
                        let d = if enh { apply_lut_owned(d, &enhance_lut(&img)) } else { d };
                        to_color_image(&d)
                    };
                    let got = bake_color(&img, rot, flipped, enh);
                    assert_eq!(
                        (got.size, &got.pixels),
                        (want.size, &want.pixels),
                        "rot={rot} flip={flipped} enh={enh}"
                    );
                }
            }
        }
    }

    /// The LUT must read RGBA masters on their 4-byte stride, not treat the
    /// alpha bytes as colour (the old code converted to RGB first).
    #[test]
    fn enhance_lut_ignores_the_alpha_channel() {
        let rgb = DynamicImage::ImageRgb8(image::RgbImage::from_fn(6, 6, |x, y| {
            image::Rgb([(x * 40) as u8, (y * 40) as u8, 120])
        }));
        let rgba = DynamicImage::ImageRgba8(image::RgbaImage::from_fn(6, 6, |x, y| {
            image::Rgba([(x * 40) as u8, (y * 40) as u8, 120, 0])
        }));
        assert_eq!(enhance_lut(&rgb), enhance_lut(&rgba));
    }

    /// Not a correctness gate — a number to quote. Run:
    /// `cargo test --release perf_bake -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn perf_bake_26mp() {
        let img = DynamicImage::ImageRgb8(image::RgbImage::from_fn(6000, 4000, |x, y| {
            image::Rgb([(x % 251) as u8, (y % 241) as u8, ((x + y) % 239) as u8])
        }));
        for (rot, flip) in [(0u8, false), (1u8, false)] {
            let t = std::time::Instant::now();
            let _ = bake_color(&img, rot, flip, true);
            let new = t.elapsed();
            let t = std::time::Instant::now();
            let _ = bake_color_naive(&img, rot, flip, true);
            let naive = t.elapsed();
            let t = std::time::Instant::now();
            let _ = apply_lut_owned(apply_xform(&img, rot, flip), &enhance_lut(&img));
            let lut_only = t.elapsed();
            println!(
                "26MP rot={rot} enh: new {}ms | naive gather {}ms | xform+lut {}ms",
                new.as_millis(),
                naive.as_millis(),
                lut_only.as_millis()
            );
        }
    }

    /// The one-pass gather bake, kept only to benchmark against.
    #[cfg(test)]
    fn bake_color_naive(img: &DynamicImage, rot: u8, flipped: bool, enh: bool) -> egui::ColorImage {
        let (sw, sh) = (img.width(), img.height());
        let (dw, dh) = if rot % 2 == 1 { (sh, sw) } else { (sw, sh) };
        let src = match img {
            DynamicImage::ImageRgb8(b) => b.as_raw(),
            _ => unimplemented!(),
        };
        let lut = if enh { Some(enhance_lut(img)) } else { None };
        let (swi, shi, dwi) = (sw as usize, sh as usize, dw as usize);
        let mut pixels = vec![egui::Color32::BLACK; dwi * dh as usize];
        for dy in 0..dh as usize {
            let row = dy * dwi;
            for dx in 0..dwi {
                let x = if flipped { dwi - 1 - dx } else { dx };
                let (sx, sy) = match rot & 3 {
                    1 => (dy, shi - 1 - x),
                    2 => (swi - 1 - x, shi - 1 - dy),
                    3 => (swi - 1 - dy, x),
                    _ => (x, dy),
                };
                let i = (sy * swi + sx) * 3;
                let (mut r, mut g, mut b) = (src[i], src[i + 1], src[i + 2]);
                if let Some(l) = &lut {
                    r = l[r as usize];
                    g = l[256 + g as usize];
                    b = l[512 + b as usize];
                }
                pixels[row + dx] = egui::Color32::from_rgb(r, g, b);
            }
        }
        egui::ColorImage {
            size: [dwi, dh as usize],
            pixels,
        }
    }
}

#[cfg(test)]
mod upgrade_tests {
    use super::*;

    #[test]
    fn strip_window_keeps_active_tile_inside_bounds_everywhere() {
        let widths = vec![60.0f32; 80];
        let left = 0.0;
        let right = 1000.0;
        for idx in 0..widths.len() {
            let (start, mut x) = strip_window(&widths, idx, left, right);
            assert!(start <= idx, "start {start} > idx {idx}");
            let mut active_rect = None;
            for (i, &w) in widths.iter().enumerate().skip(start) {
                if i == idx {
                    active_rect = Some((x, x + w));
                    break;
                }
                x += w + 2.0;
            }
            let (ax0, ax1) = active_rect.expect("active tile drawn");
            assert!(
                ax0 >= left + 7.5 && ax1 <= right - 7.5,
                "idx {idx}: tile ({ax0}..{ax1}) clipped outside [{}, {}]",
                left + 8.0,
                right - 8.0
            );
        }
        // Small folder (< viewport): always flush left from index 0
        let small = vec![60.0f32; 4];
        for idx in 0..4 {
            assert_eq!(strip_window(&small, idx, 0.0, 1000.0), (0, 8.0));
        }
    }

    #[test]
    fn next_index_after_delete_clamps_gracefully() {
        assert_eq!(next_index_after_delete(0, 0), 0);
        assert_eq!(next_index_after_delete(0, 5), 0);
        assert_eq!(next_index_after_delete(4, 4), 3);
        assert_eq!(next_index_after_delete(2, 4), 2);
    }

    #[test]
    fn heavy_cache_format_skips_fast_formats() {
        assert!(is_heavy_cache_format(Path::new("a.arw")));
        assert!(is_heavy_cache_format(Path::new("a.NEF")));
        assert!(is_heavy_cache_format(Path::new("a.tiff")));
        assert!(!is_heavy_cache_format(Path::new("a.jpg")));
        assert!(!is_heavy_cache_format(Path::new("a.png")));
        assert!(!is_heavy_cache_format(Path::new("a.webp")));
    }

    #[test]
    fn anim_gif_roundtrip_decodes_all_frames() {
        use image::{Delay, Frame, RgbaImage};
        let dir = std::env::temp_dir().join("p2_anim_test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("two_frames.gif");
        let f1 = Frame::from_parts(
            RgbaImage::from_pixel(12, 10, image::Rgba([255, 0, 0, 255])),
            0,
            0,
            Delay::from_numer_denom_ms(80, 1),
        );
        let f2 = Frame::from_parts(
            RgbaImage::from_pixel(12, 10, image::Rgba([0, 0, 255, 255])),
            0,
            0,
            Delay::from_numer_denom_ms(120, 1),
        );
        {
            let file = std::fs::File::create(&path).unwrap();
            let mut enc = image::codecs::gif::GifEncoder::new(file);
            enc.encode_frames([f1, f2]).unwrap();
        }
        let frames = decode_anim_frames(&path).expect("2 anim frames");
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].0.size, [12, 10]);
        assert!(frames[0].1.as_millis() >= 20);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn rgba_bake_color_matches_reference() {
        let img = DynamicImage::ImageRgba8(image::RgbaImage::from_fn(7, 5, |x, y| {
            image::Rgba([
                (x * 31 + y * 9) as u8,
                (x * 7 + y * 41) as u8,
                (x * 13 + y * 17 + 40) as u8,
                200,
            ])
        }));
        for rot in 0..4u8 {
            for flipped in [false, true] {
                for enh in [false, true] {
                    let want = {
                        let d = apply_xform(&img, rot, flipped);
                        let d = if enh { apply_lut_owned(d, &enhance_lut(&img)) } else { d };
                        to_color_image(&d)
                    };
                    let got = bake_color(&img, rot, flipped, enh);
                    assert_eq!(
                        (got.size, &got.pixels),
                        (want.size, &want.pixels),
                        "rgba rot={rot} flip={flipped} enh={enh}"
                    );
                }
            }
        }
    }

    #[test]
    fn crossfade_tints_are_premultiplied_and_sum_to_255() {
        for step in 0..=100 {
            let (prev_t, next_t) = crossfade_tints(step as f32 / 100.0);
            // Premultiplied invariant: RGB channels equal alpha so egui_glow
            // never applies sRGB gamma boost over GL_ONE_MINUS_SRC_ALPHA.
            assert_eq!(prev_t.r(), prev_t.a());
            assert_eq!(prev_t.g(), prev_t.a());
            assert_eq!(prev_t.b(), prev_t.a());
            assert_eq!(next_t.r(), next_t.a());
            assert_eq!(next_t.g(), next_t.a());
            assert_eq!(next_t.b(), next_t.a());
            assert_eq!(prev_t.a() as u16 + next_t.a() as u16, 255);
        }
    }

    #[test]
    fn premul_tint_scales_channels_with_alpha() {
        assert_eq!(premul_tint([48, 51, 58], 0), egui::Color32::TRANSPARENT);
        assert_eq!(
            premul_tint([48, 51, 58], 255),
            egui::Color32::from_rgb(48, 51, 58)
        );
        let half = premul_tint([100, 200, 50], 128);
        assert_eq!(half.a(), 128);
        assert_eq!(half.r(), 50);
        assert_eq!(half.g(), 100);
        assert_eq!(half.b(), 25);
    }

    #[test]
    fn chip_rects_places_upscale_left_of_auto_enhance_and_colorize_left_of_upscale() {
        let area = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1280.0, 720.0));
        let cr = chip_rects(area);
        let auto_enhance = cr[4];
        let upscale = cr[5];
        let colorize = cr[6];
        assert_eq!(upscale.top(), auto_enhance.top());
        assert_eq!(colorize.top(), upscale.top());
        assert!((upscale.right() + CHIP_GAP - auto_enhance.left()).abs() < 0.01);
        assert!((colorize.right() + CHIP_GAP - upscale.left()).abs() < 0.01);
        let bounds = chips_rect(area);
        for r in cr {
            assert!(bounds.contains_rect(r), "chip {r:?} outside chips_rect {bounds:?}");
        }
    }
}
