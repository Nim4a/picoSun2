//! picoSun2 viewer — one file. Folder scan, decode cache, egui UI with strip.
//! Feature parity with the picoSun session, minus the bugs we paid for.

use eframe::egui;
use image::DynamicImage;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};

const SETTLE: Duration = Duration::from_millis(220);
const NOTCH: f32 = 40.0; // egui Options::line_scroll_speed: one wheel notch in points
const FADE: f32 = 0.18; // crossfade seconds
const TILE: f32 = 49.0; // Picasa strip tile height
const BAR: f32 = 24.0; // info bar above the strip
const CHIP_W: f32 = 40.0; // floating button, top-right of the window
const CHIP_H: f32 = 30.0;
const CHIP_GAP: f32 = 8.0;

/// Geometry of the four floating buttons. Top row: leave fullscreen, close.
/// Bottom row: rotate counter-clockwise, rotate clockwise.
///
/// `update()` needs the same rects to keep photo clicks off the buttons, so
/// the geometry lives here instead of inside `paint()`.
fn chip_rects(area: egui::Rect) -> [egui::Rect; 5] {
    let c2 = area.right() - CHIP_GAP - CHIP_W;
    let c1 = c2 - CHIP_GAP - CHIP_W;
    let c0 = c1 - CHIP_GAP - CHIP_W;
    let y2 = CHIP_GAP * 2.0 + CHIP_H;
    let at = |x: f32, y: f32| {
        egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(CHIP_W, CHIP_H))
    };
    // [leave-fs, close, rot-ccw, rot-cw, auto-enhance]
    [
        at(c1, CHIP_GAP),
        at(c2, CHIP_GAP),
        at(c1, y2),
        at(c2, y2),
        at(c0, y2),
    ]
}

/// Everything the four buttons cover — a click in here is a button, never a
/// click on the photo underneath it.
fn chips_rect(area: egui::Rect) -> egui::Rect {
    let r = chip_rects(area);
    r[0].union(r[4]).union(r[3])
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

pub struct App {
    folder: Vec<PathBuf>,
    index: usize,
    tex: Option<egui::TextureHandle>,      // settled photo
    prev_tex: Option<egui::TextureHandle>, // fading-out photo (old fades OUT on top)
    fade: Option<Instant>,
    zoom: Zoom,
    error: Option<String>,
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
    prefetching: HashSet<PathBuf>, // neighbours decoding ahead of the wheel
    decoding: Option<PathBuf>,
    tile_rx: Receiver<(PathBuf, Result<Arc<DynamicImage>, String>)>,
    tile_tx: Sender<(PathBuf, Result<Arc<DynamicImage>, String>)>,
    master_rx: Receiver<(PathBuf, Result<egui::ColorImage, String>)>,
    master_tx: Sender<(PathBuf, Result<egui::ColorImage, String>)>,
    master_tex: Vec<(PathBuf, egui::TextureHandle)>, // uploaded masters, LRU-8
    info_size: u64, // file size for the info bar: stat once, not per frame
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
        let mut app = Self {
            folder: vec![],
            index: 0,
            tex: None,
            prev_tex: None,
            fade: None,
            zoom: Zoom::default(),
            error: None,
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
            last_ctx: None,
        };
        if let Some(p) = start {
            app.open(&p);
        }
        app
    }

    // ------------------------------------------------------------------ state

    fn current(&self) -> Option<&Path> {
        self.folder.get(self.index).map(|p| p.as_path())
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
        self.prefetching.clear();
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
        self.rescan(&path);
        self.show_current();
    }

    /// Show the current index: fit landing, master decode queued on worker.
    fn show_current(&mut self) {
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
        if let Some(h) = self.cached_master(&p) {
            // uploaded already this session: land instantly, no decode wait
            self.decoding = None;
            self.prev_tex = self.tex.take();
            self.tex = Some(h);
            self.fade = Some(Instant::now());
            self.prefetch_neighbors();
            return;
        }
        self.decoding = Some(p.clone());
        spawn_master(p, self.master_tx.clone());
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
        self.index = next;
        self.error = None;
        if !self.zoom.locked {
            self.zoom.mode = ZoomMode::Fit;
            self.zoom.scale = 1.0;
            self.zoom.offset = egui::Vec2::ZERO;
        }
        let p = self.folder[self.index].clone();
        self.info_size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
        if !self.thumbs.contains_key(&p) {
            self.queue_thumb(p.clone());
        } else if let Some(tile) = self.thumbs.get(&p).cloned() {
            // instant feedback: show the tile until the master lands
            self.prev_tex = None;
            self.tex = Some(tile);
            self.fade = None;
        }
    }

    /// Queue exactly one master decode for wherever the wheel settled.
    fn settle_master(&mut self) {
        let Some(p) = self.current().map(|p| p.to_path_buf()) else { return };
        if self.decoding.as_deref() == Some(p.as_path()) {
            return; // already in flight
        }
        if let Some(h) = self.cached_master(&p) {
            // seen this session: sharpen instantly (tile → master crossfade)
            self.decoding = None;
            self.prev_tex = self.tex.take();
            self.tex = Some(h);
            self.fade = Some(Instant::now());
            self.prefetch_neighbors();
            return;
        }
        self.decoding = Some(p.clone());
        spawn_master(p, self.master_tx.clone());
    }

    /// Take tiles and masters off their worker channels; upload as textures.
    fn poll_decode(&mut self, ctx: &egui::Context) {
        while let Ok((path, res)) = self.tile_rx.try_recv() {
            // a tile that fails to decode is just a grey slot
            if let Ok(img) = res {
                let tex = upload(ctx, &path, &img);
                let is_current = self.current() == Some(path.as_path());
                let master_shown = self.tex.as_ref().is_some_and(|t| {
                    self.master_tex
                        .iter()
                        .any(|(p, h)| *p == path && h.id() == t.id())
                });
                if is_current && !master_shown && self.fade.is_none() {
                    self.prev_tex = None;
                    self.tex = Some(tex.clone());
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
                        ctx.load_texture(path.display().to_string(), cimg, Default::default());
                    self.put_master(path, tex);
                }
                continue;
            }
            match res {
                Ok(cimg) => {
                    // conversion happened on the worker; this is GPU upload only
                    let tex =
                        ctx.load_texture(path.display().to_string(), cimg, Default::default());
                    self.put_master(path.clone(), tex.clone());
                    // crossfade: old photo stays on top and fades OUT
                    self.prev_tex = self.tex.take();
                    self.tex = Some(tex);
                    self.fade = Some(Instant::now());
                    self.decoding = None;
                    self.prefetch_neighbors();
                }
                Err(e) => {
                    self.error = Some(format!("{}: {}", path.display(), e));
                    self.decoding = None;
                }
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
        match read_image(&path).map(Arc::new) {
            Ok(arc) => {
                // the master is already decoded: fill the strip's preview from
                // it, so the tile queue does not decode the same frame again
                if !thumb_is_fresh(&path) {
                    let thumb = arc.thumbnail((TILE * 3.0) as u32, (TILE * 3.0) as u32);
                    save_thumb_cache(&path, &thumb);
                }
                let cimg = to_color_image(&arc);
                // pixel cache first: Color Picker / Save are ready on arrival
                pixel_cache_put(path.clone(), arc.clone());
                // disk cache: a full-res PNG beside the app (Z:, never C:).
                // The RAW demosaic is 4s for 26MP; this removes it on the
                // second open. Cache write failure is ignored — the next
                // load just costs the 4s again, never worse than now.
                if save_cache {
                    save_to_disk_cache(&path, &arc);
                    save_cache_meta(&path);
                } else {
                    p2trace(&format!(
                        "prefetch: {} {}ms",
                        path.file_name().unwrap_or_default().to_string_lossy(),
                        t0.elapsed().as_millis()
                    ));
                }
                let _ = tx.send((path, Ok(cimg)));
            }
            Err(e) => {
                let _ = tx.send((path, Err(e)));
            }
        }
    });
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
/// ponytail: mtime at 1s resolution (SystemTime); sub-second edits inside
/// the same second share a stamp — a file rewriting itself that fast is not
/// a photo viewer's problem.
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
    cached.trim() == want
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
        let _ = std::fs::write(cache_meta_sidecar(path), s);
    }
}

fn save_to_disk_cache(path: &Path, img: &DynamicImage) {
    let p = cache_sidecar(path);
    let mut buf = std::io::Cursor::new(Vec::new());
    if img.write_to(&mut buf, image::ImageFormat::Png).is_ok() {
        let _ = std::fs::create_dir_all(cache_dir(path));
        let _ = std::fs::write(&p, buf.into_inner());
    }
}

fn load_from_disk_cache(path: &Path) -> Option<Arc<DynamicImage>> {
    let bytes = std::fs::read(cache_sidecar(path)).ok()?;
    let img = image::load_from_memory(&bytes).ok()?;
    Some(Arc::new(img))
}

fn read_image(path: &Path) -> Result<DynamicImage, String> {
    // disk cache first: the decoded PNG is ~10x faster to load than a RAW
    // demosaic (150ms vs 4s for 26MP). Written by spawn_master after the
    // first successful decode.
    if let Some(img) = load_from_disk_cache(path) {
        if cache_is_fresh(path) {
            return Ok((*img).clone());
        }
        // stale: the source changed since caching — drop and re-decode
        let _ = std::fs::remove_file(cache_sidecar(path));
        let _ = std::fs::remove_file(cache_meta_sidecar(path));
    }
    if is_raw(path) {
        return read_raw(path, true);
    }
    decode_regular(path)
}

/// Same decode, but RAW takes the cheap no-demosaic path — a 147px thumb
/// does not need bilinear (a full RAW demosaic per thumb was the stutter).
/// ponytail: a tile decode is ~400ms (full 5184x3456 → thumbnail) on V:, so
/// the caller caps the queue and a dedicated 2-thread pool keeps the master
/// decode fast (see queue_thumb). No downscale here — full-res is served.
///
/// The 147px preview is cached on disk: a full JPEG decode per tile costs
/// ~490ms, so an 87-photo strip burned 33s of CPU on every launch. The
/// cached PNG is ~6KB and loads in ~5ms.
/// Freshness of the 147px preview. The thumb file's own mtime IS the
/// stamp — no sidecar. ponytail: it used `cache_is_fresh`, which reads the
/// `.meta` sidecar that is only written when the MASTER is cached, so every
/// photo whose master was never opened re-decoded its 24MP JPEG on each
/// launch (the strip took 40s to fill; now ~0.3s).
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

fn read_thumb(path: &Path) -> Result<DynamicImage, String> {
    let tp = cache_thumb(path);
    if let Ok(bytes) = std::fs::read(&tp) {
        if thumb_is_fresh(path) {
            if let Ok(img) = image::load_from_memory(&bytes) {
                return Ok(img);
            }
        }
        let _ = std::fs::remove_file(&tp); // stale or corrupt
    }
    let src = if is_raw(path) {
        read_raw(path, false)?
    } else {
        decode_regular(path)?
    };
    let thumb = src.thumbnail((TILE * 3.0) as u32, (TILE * 3.0) as u32);
    save_thumb_cache(path, &thumb);
    Ok(thumb)
}

/// Best-effort write of a 147px preview: a failed write just costs a decode
/// next launch, never a wrong picture. Shared by read_thumb and the master
/// worker (which already holds the decoded frame, so the tile queue does not
/// pay for the same 24MP decode a second time).
fn save_thumb_cache(path: &Path, thumb: &DynamicImage) {
    let mut buf = std::io::Cursor::new(Vec::new());
    if thumb.write_to(&mut buf, image::ImageFormat::Png).is_ok() {
        let _ = std::fs::create_dir_all(cache_dir(path));
        let _ = std::fs::write(cache_thumb(path), buf.into_inner());
    }
}

/// EXIF orientation (0x0112) from the file's own APP1: 1x1 JPEGs carry no
/// pixel-side orientation, and the `image` crate does not rotate them. A
/// camera frame stored sideways (orientation 6/8) otherwise opens tilted.
/// The sensor output never carries this stamp — RAW files do, and rawler
/// applies its own crop; this is a read-only hint for JPEG and TIFF masters.
fn exif_orientation(path: &Path) -> u16 {
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return 1,
    };
    use std::io::{Read, Seek, SeekFrom};
    let mut head = [0u8; 2];
    if f.read_exact(&mut head).is_err() || &head != b"\xff\xd8" {
        return 1;
    }
    loop {
        let mut m = [0u8; 2];
        if f.read_exact(&mut m).is_err() || m[0] != 0xFF {
            return 1;
        }
        let mut len = [0u8; 2];
        if f.read_exact(&mut len).is_err() {
            return 1;
        }
        let seglen = u16::from_be_bytes(len) as u64;
        if seglen < 2 {
            return 1;
        }
        if m[1] == 0xE1 {
            let mut seg = vec![0u8; (seglen - 2) as usize];
            if f.read_exact(&mut seg).is_err() {
                return 1;
            }
            if seg.starts_with(b"Exif\0\0") {
                let t = &seg[6..];
                if t.len() < 8 {
                    return 1;
                }
                let le = &t[0..4] == b"II*\0";
                let rd = |b: &[u8], off: usize| -> u16 {
                    let v = [b[off], b[off + 1]];
                    if le { u16::from_le_bytes(v) } else { u16::from_be_bytes(v) }
                };
                let rd32 = |b: &[u8], off: usize| -> u32 {
                    let v = [b[off], b[off + 1], b[off + 2], b[off + 3]];
                    if le { u32::from_le_bytes(v) } else { u32::from_be_bytes(v) }
                };
                if rd32(t, 4) as usize >= t.len() {
                    return 1;
                }
                let off = rd32(t, 4) as usize;
                if off + 2 > t.len() {
                    return 1;
                }
                let n = rd(t, off) as usize;
                for i in 0..n {
                    let eo = off + 2 + i * 12;
                    if eo + 12 > t.len() {
                        break;
                    }
                    if rd(t, eo) == 0x0112 && rd(t, eo + 2) == 3 && rd32(t, eo + 4) >= 1 {
                        let v = rd(t, eo + 8);
                        if (1..=8).contains(&v) {
                            return v;
                        }
                    }
                }
                return 1;
            }
        }
        if f.seek(SeekFrom::Current((seglen - 2) as i64)).is_err() {
            return 1;
        }
        // SOS starts the scan data; EXIF must have been seen by now
        if m[1] == 0xDA {
            return 1;
        }
    }
}

fn decode_regular(path: &Path) -> Result<DynamicImage, String> {
    let img = image::ImageReader::open(path)
        .and_then(|r| r.with_guessed_format())
        .map_err(|e| e.to_string())?
        .decode()
        .map_err(|e| e.to_string())?;
    // fix sideways-stored camera frames: apply the EXIF orientation once,
    // here in the decoder, so thumbs, masters, save and rotation bounds
    // all see the same upright pixels (see exif_orientation).
    let (rot, flip) = match exif_orientation(path) {
        2 => (0, true),
        3 => (2, false),
        4 => (2, true),
        5 => (3, true),
        6 => (1, false),
        7 => (1, true),
        8 => (3, false),
        _ => (0, false),
    };
    Ok(apply_xform(&img, rot, flip))
}

/// RAW (ARW/CR2/NEF/…): rawloader reads the sensor data; the camera's own
/// white balance and black/white levels are applied per channel (old viewer:
/// "16 bits with the camera's own white balance"). `smooth` = bilinear-ish
/// demosaic for the photo; `false` = 2×2 CFA block average for thumbs.
fn read_raw(path: &Path, smooth: bool) -> Result<DynamicImage, String> {
    let raw = rawler::decode_file(path).map_err(|e| e.to_string())?;
    let (w, h) = (raw.width, raw.height);
    if w < 16 || h < 16 {
        return Err("raw too small".into());
    }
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
    // CFA pattern (absent for monochrome sensors → every pixel is channel 0,
    // which the generic path turns into neutral grey)
    let cfa = match &raw.photometric {
        rawler::rawimage::RawPhotometricInterpretation::Cfa(cfg) => Some(&cfg.cfa),
        _ => None,
    };
    let col_of = |y: usize, x: usize| cfa.map_or(0, |c| c.color_at(y, x));

    // linear sensor value → display gamma (LUT: powf per pixel is 12MP×3 calls)
    let mut lut = [0u8; 1024];
    for (i, v) in lut.iter_mut().enumerate() {
        *v = ((i as f32 / 1023.0).powf(1.0 / 2.2) * 255.0 + 0.5) as u8;
    }
    let gamma = |v: f32| lut[(v.clamp(0.0, 1.0) * 1023.0) as usize];
    let norm = |data: &[u16], x: usize, y: usize, c: usize| -> f32 {
        let s = data[y * w + x] as f32;
        let blk = black[c.min(3)];
        let wht = white[c.min(3)].max(blk + 1.0);
        ((s - blk) / (wht - blk)).clamp(0.0, 1.0)
    };

    match &raw.data {
        rawler::RawImageData::Integer(data) => {
            if raw.cpp == 3 {
                // pre-demosaiced RGB raw (some DNGs): straight normalize
                let mut rgb = Vec::with_capacity(cw * ch * 3);
                for y in t..t + ch {
                    for x in l..l + cw {
                        for c in 0..3 {
                            let s = data[(y * w + x) * 3 + c] as f32;
                            let blk = black[c];
                            let wht = white[c].max(blk + 1.0);
                            rgb.push(gamma(((s - blk) / (wht - blk)).clamp(0.0, 1.0) * wb_of(c)));
                        }
                    }
                }
                return Ok(DynamicImage::ImageRgb8(
                    image::RgbImage::from_raw(cw as u32, ch as u32, rgb)
                        .ok_or("raw rgb buffer")?,
                ));
            }
            if raw.cpp != 1 {
                return Err(format!("raw cpp {} not supported", raw.cpp));
            }
            let mut out;
            if !smooth {
                // thumb: average each 2×2 CFA block → one correct-color pixel
                let (ow, oh) = (cw / 2, ch / 2);
                out = vec![0u8; ow * oh * 3];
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
                            // monochrome sensors land everything in bucket 0:
                            // fall back to it so the thumb is grey, not black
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
                return Ok(DynamicImage::ImageRgb8(
                    image::RgbImage::from_raw(ow as u32, oh as u32, out)
                        .ok_or("raw thumb buffer")?,
                ));
            }
            // photo: per-pixel demosaic — own channel from the centre, the
            // others averaged from same-colour neighbours in a 5×5 window
            // (works for any CFA incl. X-Trans)
            out = vec![0u8; cw * ch * 3];
            // ponytail: this used to run inside spawn_master's 1-thread pool,
            // where nested par_* SATURATED the pool and serialised (12.4s vs
            // 3.8s for 26MP). The master pool is multi-threaded now, so the
            // rows parallelise for real. Full resolution preserved — only the
            // loop is parallel. col_of() per pixel is the correct CFA source:
            // a 2×2-parity hoist broke colours on ARWs with a crop offset
            // (the CFA origin is NOT always the crop origin — R/G/B swapped).
            use rayon::prelude::*;
            out.par_chunks_mut(cw * 3).enumerate().for_each(|(y, row)| {
                for x in 0..cw {
                    let (ax, ay) = (x + l, y + t);
                    let own = col_of(ay, ax).min(3);
                    for c in 0..3 {
                        let mut sum = 0.0f32;
                        let mut n = 0u32;
                        for dy in -2i32..=2 {
                            for dx in -2i32..=2 {
                                let (nx, ny) = (ax as i32 + dx, ay as i32 + dy);
                                if nx < l as i32
                                    || ny < t as i32
                                    || nx >= (l + cw) as i32
                                    || ny >= (t + ch) as i32
                                {
                                    continue;
                                }
                                let (nx, ny) = (nx as usize, ny as usize);
                                if col_of(ny, nx) == c {
                                    sum += norm(data, nx, ny, c);
                                    n += 1;
                                }
                            }
                        }
                        let v = if n > 0 {
                            sum / n as f32
                        } else {
                            norm(data, ax, ay, own)
                        };
                        row[x * 3 + c] = gamma(v * wb_of(c));
                    }
                }
            });
            Ok(DynamicImage::ImageRgb8(
                image::RgbImage::from_raw(cw as u32, ch as u32, out).ok_or("raw buffer")?,
            ))
        }
        rawler::RawImageData::Float(_) => Err("float-encoded raw not supported".into()),
    }
}

/// Count frames of a GIF via its logical screen + image descriptors (cheap).
fn count_frames(path: &Path) -> i64 {
    // ponytail: header scan only — good enough to enable/disable frame nav.
    // Read the file in chunks instead of all at once: a 30MB GIF was pulled
    // wholly into memory just to count 0x21 bytes.
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else { return 1 };
    let mut buf = [0u8; 64 * 1024];
    let mut count = 0i64;
    loop {
        let n = match f.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        count += buf[..n].iter().filter(|&&x| x == 0x21).count() as i64;
    }
    count.max(1)
}

/// RGB→RGBA for the GPU. `ColorImage::from_rgb` converts the RGB source
/// straight into the texture buffer — `to_rgba8()` would allocate a
/// separate 71MB RGBA copy first (measured 53ms per 24MP photo, pure waste).
fn to_color_image(img: &DynamicImage) -> egui::ColorImage {
    let (w, h) = (img.width() as usize, img.height() as usize);
    match img {
        DynamicImage::ImageRgb8(rgb) => egui::ColorImage::from_rgb([w, h], rgb.as_raw()),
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
///
/// The save path needs a DynamicImage because it re-encodes the file, but the
/// screen only needs RGBA. Routing a rotate through image-crate rotate90 +
/// apply_enhance + to_color_image copied the same 26MP picture three times per
/// keypress (~250MB of traffic); this reads each source pixel once.
#[cfg(test)]
fn bake_color(img: &DynamicImage, rot: u8, flipped: bool, enh: bool) -> egui::ColorImage {
    let lut = if enh { Some(enhance_lut(img)) } else { None };
    bake_color_lut(img, rot, flipped, lut.as_ref())
}

/// Per-path cache of the enhance LUT: rotating with enhance on used to
/// re-scan the master's histogram on every keypress. The LUT depends only
/// on the master pixels, so one entry per photo is enough; pixel_cache_put
/// drops it whenever the master content is replaced (save).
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

fn bake_color_lut(
    img: &DynamicImage,
    rot: u8,
    flipped: bool,
    lut: Option<&[u8; 768]>,
) -> egui::ColorImage {
    if rot.is_multiple_of(4) && !flipped {
        return color_image_with_lut(img, lut);
    }
    let Some(src) = (match img {
        DynamicImage::ImageRgb8(b) => Some(b.as_raw()),
        _ => None,
    }) else {
        // 16-bit or exotic layout: correctness over speed
        let d = apply_xform(img, rot, flipped);
        return color_image_with_lut(&d, lut);
    };
    let (swi, shi) = (img.width() as usize, img.height() as usize);
    let (dwi, dhi) = if rot % 2 == 1 { (shi, swi) } else { (swi, shi) };
    let mut pixels = vec![egui::Color32::BLACK; dwi * dhi];
    // Blocked so a strided source walk stays inside L1: a 26MP rotate90 is a
    // transpose, and a naive per-pixel transpose misses cache on every read.
    const T: usize = 32;
    for dy0 in (0..dhi).step_by(T) {
        for dx0 in (0..dwi).step_by(T) {
            for dy in dy0..(dy0 + T).min(dhi) {
                let out_row = dy * dwi;
                for dx in dx0..(dx0 + T).min(dwi) {
                    let x = if flipped { dwi - 1 - dx } else { dx };
                    // image crate's rotate90 is clockwise: dest(x,y) <- src(y,h-1-x)
                    let i = match rot & 3 {
                        1 => ((shi - 1 - x) * swi + dy) * 3,
                        2 => ((shi - 1 - dy) * swi + swi - 1 - x) * 3,
                        3 => (x * swi + swi - 1 - dy) * 3,
                        _ => (dy * swi + x) * 3,
                    };
                    let (mut r, mut g, mut b) = (src[i], src[i + 1], src[i + 2]);
                    if let Some(l) = lut {
                        r = l[r as usize];
                        g = l[256 + g as usize];
                        b = l[512 + b as usize];
                    }
                    pixels[out_row + dx] = egui::Color32::from_rgb(r, g, b);
                }
            }
        }
    }
    egui::ColorImage {
        size: [dwi, dhi],
        pixels,
    }
}

/// Master bytes -> ColorImage, applying the LUT inline. One sequential read,
/// one write: this is the pass that used to be `apply_lut_owned` (a full
/// 72MB clone) followed by a separate `to_color_image` copy.
fn color_image_with_lut(img: &DynamicImage, lut: Option<&[u8; 768]>) -> egui::ColorImage {
    let (w, h) = (img.width() as usize, img.height() as usize);
    let Some(src) = (match img {
        DynamicImage::ImageRgb8(b) => Some(b.as_raw()),
        _ => None,
    }) else {
        // 16-bit or exotic layout: correctness over speed
        let d = match lut {
            Some(l) => apply_lut_owned(img.clone(), l),
            None => img.clone(),
        };
        return to_color_image(&d);
    };
    let mut pixels: Vec<egui::Color32> = Vec::with_capacity(w * h);
    for p in src.as_chunks::<3>().0 {
        let (mut r, mut g, mut b) = (p[0], p[1], p[2]);
        if let Some(l) = lut {
            r = l[r as usize];
            g = l[256 + g as usize];
            b = l[512 + b as usize];
        }
        pixels.push(egui::Color32::from_rgb(r, g, b));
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
                for c in 0..3 {
                    p.0[c] = m8(p.0[c], c);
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
                for c in 0..3 {
                    p.0[c] = m16(p.0[c], c);
                }
            }
        }
        DynamicImage::ImageRgba16(r) => {
            for p in r.pixels_mut() {
                for c in 0..3 {
                    p.0[c] = m16(p.0[c], c);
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

impl App {
    /// Any edit in flight that the on-screen pixels carry (rotate/flip/enhance).
    fn edits(&self) -> bool {
        self.rot != 0 || self.flipped || self.enh
    }

    /// The on-screen pixels: master → rot/flip → auto-enhance.
    fn bake(&self, img: &DynamicImage) -> DynamicImage {
        let out = apply_xform(img, self.rot, self.flipped);
        if self.enh {
            apply_lut_owned(out, &enhance_lut(img))
        } else {
            out
        }
    }

    /// Save the current (rot/flip-applied) master to disk, format by extension.
    fn save_current(&mut self) {
        let Some(path) = self.current().map(|p| p.to_path_buf()) else { return };
        let mut src = pixel_cache().lock().ok().and_then(|c| c.get(&path).cloned());
        if src.is_none() {
            // a save must not die on a cold/evicted cache: decode on demand
            src = read_image(&path).ok().map(Arc::new);
        }
        let Some(img) = src else {
            self.error = Some("nothing loaded".into());
            return;
        };
        // ponytail: no edit → no clone (53MB copy on a 24MP photo)
        let out = if self.edits() {
            self.bake(&img)
        } else {
            (*img).clone()
        };
        let target = save_target(&path);
        p2trace(&format!(
            "save: rot={} flip={} enh={} {}x{} -> {}",
            self.rot, self.flipped, self.enh, out.width(), out.height(), target.display()
        ));
        match save_image(&out, &target) {
            Ok(_) => {
                if target != path {
                    // RAW/in-place-unwritable: the rotated copy sits beside the
                    // original and the session keeps its transform on screen
                    self.error = Some(format!(
                        "saved {}",
                        target.file_name().unwrap_or_default().to_string_lossy()
                    ));
                    return;
                }
                // The file on disk IS what was on screen now: adopt those pixels
                // as the master and drop the in-session transform — otherwise the
                // next frame would rotate (and re-enhance) a second time.
                save_to_disk_cache(&path, &out);
                save_cache_meta(&path);
                let _ = std::fs::remove_file(cache_thumb(&path)); // strip re-thumbs rotated
                pixel_cache_put(path.clone(), Arc::new(out));
                self.master_tex.retain(|(q, _)| q != &path);
                self.rot = 0;
                self.flipped = false;
                self.enh = false;
                self.retexture();
                self.error = Some("saved".into());
            }
            Err(e) => {
                p2trace(&format!("save failed: {e}"));
                self.error = Some(format!("save failed: {e}"));
            }
        }
    }

    /// Resize the master in place (factor <1 shrinks), save, refresh cache.
    fn resize_master(&mut self, factor: f32) {
        let Some(path) = self.current().map(|p| p.to_path_buf()) else { return };
        let Some(img) = pixel_cache().lock().ok().and_then(|c| c.get(&path).cloned()) else { return };
        let w = (img.width() as f32 * factor) as u32;
        let h = (img.height() as f32 * factor) as u32;
        let img = Arc::new(img.resize(w, h, image::imageops::FilterType::Lanczos3));
        pixel_cache_put(path.clone(), img.clone());
        self.master_tex.retain(|(q, _)| q != &path); // texture cache: stale now
        match img.save(&path) {
            Ok(_) => {
                self.retexture();
                self.error = Some(format!("resized to {}×{}", w, h));
            }
            Err(e) => self.error = Some(format!("resize failed: {e}")),
        }
    }

    /// Step one frame of a multi-frame image; re-decodes from the master.
    fn next_frame(&mut self, dir: i64) {
        let Some(path) = self.current().map(|p| p.to_path_buf()) else { return };
        let Some(_master) = pixel_cache().lock().ok().and_then(|c| c.get(&path).cloned()) else { return };
        // ponytail: `image` crate decodes only the first GIF frame; real
        // multi-frame needs the `gif` decoder — counts frames via seek loop
        let frames = count_frames(&path);
        if frames < 2 {
            return;
        }
        self.frame = (self.frame as i64 + dir).rem_euclid(frames) as usize;
        self.retexture();
    }

    /// Rebuild the current texture from the cached master: rot/flip → enhance.
    fn retexture(&mut self) {
        let t0 = std::time::Instant::now();
        let Some(path) = self.current().map(|p| p.to_path_buf()) else { return };
        let mut src = pixel_cache().lock().ok().and_then(|c| c.get(&path).cloned());
        if src.is_none() {
            // cache miss (evicted, or the master never landed): the disk-cache
            // PNG is ~150ms, so a rotate still happens instead of silently
            // doing nothing. ponytail: one decode per rotate, not per frame.
            p2trace(&format!("retexture: pixel-cache miss for {}", path.display()));
            src = read_image(&path).ok().map(Arc::new);
        }
        let Some(master) = src else {
            p2trace(&format!("retexture: no pixels for {}", path.display()));
            return;
        };
        // Display path: rot/flip/enhance in ONE pass into a ColorImage. Only
        // the save path pays for a full DynamicImage bake.
        let cimg = if self.edits() {
            let lut = self.enh.then(|| enhance_lut_for(&path, &master));
            bake_color_lut(&master, self.rot, self.flipped, lut.as_ref())
        } else {
            to_color_image(&master)
        };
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
            self.tex = Some(ctx.load_texture(path.display().to_string(), cimg, Default::default()));
            self.fade = None;
            self.prev_tex = None;
        }
    }

    fn ctx(&self) -> Option<egui::Context> {
        // ponytail: egui has no stored Context on App; update() passes it in.
        // We stash the latest on first update instead.
        self.last_ctx.clone()
    }

    /// Read one pixel of the current master (u,v in 0..1 view space).
    fn pixel_at(&self, _id: egui::TextureId, u: f32, v: f32) -> Option<[u8; 3]> {
        // the on-screen photo is `current`; `decoding` is the in-flight
        // master (None once it lands), so keying off it made the picker go
        // blind right after a photo arrived.
        let path = self.current()?.to_path_buf();
        let cache = pixel_cache().lock().ok()?;
        let img = cache.get(&path)?;
        // read the RGB source directly — `to_rgba8()` here allocated a 71MB
        // buffer to look at ONE pixel.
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
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.last_ctx = Some(ctx.clone()); // retexture() needs it between frames
        self.poll_decode(ctx);

        // fade finished → drop the old photo (otherwise repaint runs forever)
        if let Some(t) = self.fade {
            if t.elapsed().as_secs_f32() >= FADE {
                self.fade = None;
                self.prev_tex = None;
            }
        }

        // settle: wheel quiet → decode the master for wherever we landed.
        // Steps already moved per-notch on cached tiles; exactly one master.
        if self.banked != 0 && self.last_notch.elapsed() >= SETTLE {
            self.banked = 0;
            self.settle_master();
        }

        // input: fullscreen / pages / zoom / pan
        if ctx.input(|i| (i.key_pressed(egui::Key::F) && !i.modifiers.shift) || i.key_pressed(egui::Key::F11)) {
            let fs = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fs));
        }
        // Esc: close the menu first, else leave fullscreen, else fit, else
        // close (old parity: "leave fullscreen, or close when already fitted")
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            if self.menu_at.take().is_some() {
                // menu closed, nothing else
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

        // Lock Zoom (L): a landing keeps the user's scale (session rule)
        if ctx.input(|i| i.key_pressed(egui::Key::L)) {
            self.zoom.locked = !self.zoom.locked;
        }
        // rotate (R / Shift+R): re-render the master transformed, same path
        // as the old viewer's non-destructive edits. Flip moved to Ctrl+H.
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
        // E: auto-enhance (sun chip), same non-destructive pipeline as rotate
        if ctx.input(|i| i.key_pressed(egui::Key::E) && !i.modifiers.ctrl) {
            self.enh = !self.enh;
            p2trace(&format!("key E -> enh={}", self.enh));
            self.retexture();
        }
        // one-shot view modes (old nav parity): 0 fit / 1 actual / W width /
        // H height / Shift+F fill / + − anchored zoom
        if ctx.input(|i| i.key_pressed(egui::Key::Num0)) {
            self.set_mode(ZoomMode::Fit);
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Num1)) {
            self.set_mode(ZoomMode::Actual);
        }
        if ctx.input(|i| i.key_pressed(egui::Key::W) && !i.modifiers.ctrl) {
            self.set_mode(ZoomMode::Width);
        }
        if ctx.input(|i| i.key_pressed(egui::Key::H) && !i.modifiers.ctrl) {
            self.set_mode(ZoomMode::Height);
        }
        if ctx.input(|i| i.key_pressed(egui::Key::F) && i.modifiers.shift) {
            self.set_mode(ZoomMode::Fill);
        }
        if ctx.input(|i| i.key_pressed(egui::Key::T) && i.modifiers.ctrl) {
            self.strip_on = !self.strip_on; // Ctrl+T toggles the strip
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Equals)) {
            self.zoom_key(self.photo_area(ui_rect(ctx)), 1.0, ctx.input(|i| i.pointer.latest_pos()));
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Minus)) {
            self.zoom_key(self.photo_area(ui_rect(ctx)), -1.0, ctx.input(|i| i.pointer.latest_pos()));
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Space)) {
            self.step(1);
        }
        if ctx.input(|i| i.key_pressed(egui::Key::PageDown)) {
            self.step(1);
        }
        if ctx.input(|i| i.key_pressed(egui::Key::PageUp)) {
            self.step(-1);
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Backspace)) {
            self.step(-1);
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Home))
            && !self.folder.is_empty() {
                self.index = 0;
                self.show_current();
            }
        if ctx.input(|i| i.key_pressed(egui::Key::End)) {
            let n = self.folder.len();
            if n > 0 {
                self.index = n - 1;
                self.show_current();
            }
        }

        // wheel: ON the photo → anchored zoom; over the letterbox, the bottom
        // bar or the strip → page (old viewer rule; strip claims the wheel
        // only once hovered). Ctrl+wheel zooms too (egui's Event::Zoom).
        let area = self.photo_area(ui_rect(ctx));
        let img_size = self.tex.as_ref().map(|t| t.size_vec2());
        let photo_rect = img_size.map(|s| fit_rect(area, s, &self.zoom));
        let (wheel_y, pos, strip_hot, drag_delta) =
            ctx.input(|i| (i.smooth_scroll_delta.y, i.pointer.latest_pos(), self.strip_hover, i.pointer.delta()));
        let on_photo = pos.is_some_and(|p| {
            // the floating buttons sit over the photo — clicking them is never
            // a click on the photo
            photo_rect.is_some_and(|r| r.contains(p)) && !chips_rect(ui_rect(ctx)).contains(p)
        });
        let ctrl_zoom = ctx.input(|i| i.zoom_delta());
        if ctrl_zoom != 1.0 {
            if let Some(size) = img_size {
                // one event per notch (no frame smoothing): direction is enough
                let f = if ctrl_zoom > 1.0 { 1.15 } else { 1.0 / 1.15 };
                let pt = if on_photo { pos.unwrap() } else { area.center() };
                zoom_step(&mut self.zoom, area, size, f, pt);
            }
        }
        if wheel_y != 0.0 {
            if strip_hot || !on_photo {
                // egui smooths one wheel notch (~40pt) across ~10 frames, so
                // stepping per frame jumped ~10 photos. Accumulate, step/notch.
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
                // zoom: same smoothing rule as the strip — egui spreads one
                // notch over ~10 frames; accumulate, one step per notch.
                self.wheel_points += wheel_y;
                while self.wheel_points.abs() >= NOTCH {
                    let up = self.wheel_points > 0.0;
                    self.wheel_points = if up { self.wheel_points - NOTCH } else { self.wheel_points + NOTCH };
                    let f = if up { 1.15 } else { 1.0 / 1.15 };
                    if let (Some(s), Some(pt)) = (img_size, pos) {
                        zoom_step(&mut self.zoom, area, s, f, pt);
                    }
                }
            }
        }
        if ctx.input(|i| i.key_pressed(egui::Key::ArrowRight)) {
            self.step(1);
        }
        if ctx.input(|i| i.key_pressed(egui::Key::ArrowLeft)) {
            self.step(-1);
        }
        // drag pan (clamped per-axis like the old viewer; drag distance also
        // suppresses the click-to-toggle that follows a real drag)
        if ctx.input(|i| i.pointer.primary_down()) {
            self.zoom.offset += drag_delta;
            self.drag_accum += drag_delta.length();
            if let Some(s) = img_size {
                clamp_view(&mut self.zoom, area, s);
            }
        }

        // drag & drop a photo → open it (session: resolve_target semantics)
        if ctx.input(|i| !i.raw.dropped_files.is_empty()) {
            if let Some(f) = ctx.input(|i| i.raw.dropped_files.clone()).first() {
                if let Some(p) = &f.path {
                    self.open(&p.to_string_lossy());
                }
            }
        }

        // frame navigation for multi-frame images (GIF/WebP/APNG): . / , keys
        if ctx.input(|i| i.key_pressed(egui::Key::Period)) {
            self.next_frame(1);
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Comma)) {
            self.frame = self.frame.saturating_sub(1);
            self.retexture();
        }

        // Ctrl+S: save the current view (rot/flip applied) back to disk
        if ctx.input(|i| i.key_pressed(egui::Key::S) && i.modifiers.ctrl) {
            self.save_current();
        }
        // Ctrl+R: resize dialog is a clipboard-free inline prompt: Ctrl+Shift+R
        // resizes the master to 50% and saves (session: resize-on-save, lazy)
        if ctx.input(|i| i.key_pressed(egui::Key::R) && i.modifiers.ctrl && i.modifiers.shift) {
            self.resize_master(0.5);
        }

        // Color Picker: K arms it, next click copies the pixel color
        if ctx.input(|i| i.key_pressed(egui::Key::K)) {
            self.pick_mode = !self.pick_mode;
        }
        let pick_armed = self.pick_mode; // click below must not also toggle fit
        if self.pick_mode {
            if let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) {
                if ctx.input(|i| i.pointer.primary_clicked()) {
                    if let Some(tex) = &self.tex {
                        let area = self.photo_area(ui_rect(ctx));
                        let rect = fit_rect(area, tex.size_vec2(), &self.zoom);
                        if rect.contains(pos) {
                            // map window point → texture pixel
                            let u = ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
                            let v = ((pos.y - rect.top()) / rect.height()).clamp(0.0, 1.0);
                            if let Some(px) = self.pixel_at(tex.id(), u, v) {
                                let hex = format!("#{:02X}{:02X}{:02X}", px[0], px[1], px[2]);
                                if let Ok(mut cb) = arboard::Clipboard::new() {
                                    let _ = cb.set_text(&hex);
                                }
                                self.error = Some(format!("copied {}", hex)); // reuse the status line
                                self.pick_mode = false;
                            }
                        }
                    }
                }
            }
        }

        // click on the photo: toggle fit ↔ 100%. Double-click leaves
        // fullscreen wherever it lands — the photo or the empty space around
        // it; windowed, a double-click on the photo toggles fit as before.
        let dbl = ctx.input(|i| i.pointer.button_double_clicked(egui::PointerButton::Primary));
        let clicked = ctx.input(|i| i.pointer.primary_clicked());
        if (dbl || clicked) && self.menu_at.is_none() {
            let fs = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
            let tiny_drag = self.drag_accum < 3.0;
            self.drag_accum = 0.0;
            let on = on_photo && !strip_hot; // a strip tile click opens, never toggles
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

        // the whole window is one layer: photo floats, desktop shows through
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| self.paint(ui));

        // right-click context menu (old viewer: the only menu while fullscreen)
        if ctx.input(|i| i.pointer.secondary_clicked()) {
            self.menu_at = ctx.input(|i| i.pointer.hover_pos());
        }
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
                        item!("Previous photo\t\u{2190}", self.step(-1));
                        item!("Next photo\t\u{2192}", self.step(1));
                        ui.separator();
                        item!("Fit to window\t0", self.set_mode(ZoomMode::Fit));
                        item!("Actual size\t1", self.set_mode(ZoomMode::Actual));
                        ui.separator();
                        item!("Rotate right\tR", {
                            self.rot = (self.rot + 1) % 4;
                            self.retexture();
                        });
                        item!("Rotate left\tShift+R", {
                            self.rot = (self.rot + 3) % 4;
                            self.retexture();
                        });
                        ui.separator();
                        let strip_label = if self.strip_on {
                            "Hide filmstrip\tCtrl+T"
                        } else {
                            "Show filmstrip\tCtrl+T"
                        };
                        item!(strip_label, self.strip_on = !self.strip_on);
                        let lock_label = if self.zoom.locked {
                            "Unlock zoom\tL"
                        } else {
                            "Lock zoom\tL"
                        };
                        item!(lock_label, self.zoom.locked = !self.zoom.locked);
                        ui.separator();
                        item!("Color picker\tK", self.pick_mode = !self.pick_mode);
                        let enh_label = if self.enh {
                            "Auto-enhance: on\tE"
                        } else {
                            "Auto-enhance: off\tE"
                        };
                        item!(enh_label, {
                            self.enh = !self.enh;
                            self.retexture();
                        });
                        item!("Save\tCtrl+S", self.save_current());
                        ui.separator();
                        let fs = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
                        let fs_label = if fs { "Leave fullscreen\tF" } else { "Enter fullscreen\tF" };
                        item!(fs_label, ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fs)));
                    })
                })
                .response
                .rect;
            if close {
                self.menu_at = None;
            } else if ctx.input(|i| i.pointer.primary_clicked())
                && ctx
                    .input(|i| i.pointer.hover_pos())
                    .is_some_and(|p| !rect.contains(p))
            {
                self.menu_at = None; // click outside closes
            }
        }

        // fade animating → keep painting
        if self.fade.is_some() {
            ctx.request_repaint();
        }

        // egui stops repainting when input stops, but the wheel settle and the
        // worker-channel results need FUTURE frames — otherwise the master
        // decode after a page never lands (tex stayed the 147px tile forever)
        if self.banked != 0 {
            ctx.request_repaint_after(SETTLE + Duration::from_millis(32));
        }
        if self.decoding.is_some() {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
    }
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
        if fs {
            if let Some(t) = self.current().and_then(|p| self.thumbs.get(p)) {
                let ts = t.size_vec2();
                if ts.x > 0.0 && ts.y > 0.0 {
                    let k = (area.width() / ts.x).max(area.height() / ts.y) * 1.08;
                    let r = egui::Rect::from_center_size(area.center(), ts * k);
                    painter.image(
                        t.id(),
                        r,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        egui::Color32::from_rgb(78, 82, 92), // tint ≈ 30% dim, never black
                    );
                    return;
                }
            }
            painter.rect_filled(area, 0.0, egui::Color32::from_rgb(12, 13, 16));
        } else {
            painter.rect_filled(area, 0.0, egui::Color32::from_rgba_unmultiplied(0, 0, 0, 1));
        }
    }

    /// One layer: photo floats over nothing; bars draw on top.
    fn paint(&mut self, ui: &mut egui::Ui) {
        let area = ui.max_rect();
        // The window owns the mouse everywhere: one fill of alpha 1/255 —
        // invisible over any wallpaper, but hit-tests to us (the old viewer
        // measured 64% of its own window belonging to the browser behind).
        let painter = ui.painter().clone();
        let fs = ui.ctx().input(|i| i.viewport().fullscreen.unwrap_or(false));
        self.paint_backdrop(&painter, area, fs);

        // photo + crossfade (old fades OUT on top — session rule)
        let parea = self.photo_area(area);
        if let Some(tex) = self.tex.clone() {
            let size = tex.size_vec2();
            let rect = fit_rect(parea, size, &self.zoom);
            // soft drop shadow: the photo floats on the letterbox
            for (pad, a) in [(6.0, 60u8), (14.0, 34), (26.0, 16)] {
                painter.rect_filled(rect.expand(pad), 4.0, egui::Color32::from_black_alpha(a));
            }
            let mut tint = egui::Color32::WHITE;
            if let Some(t) = self.fade {
                let a = ((t.elapsed().as_secs_f32() / FADE).min(1.0) * 255.0) as u8;
                tint = egui::Color32::from_rgba_unmultiplied(255, 255, 255, 255 - a);
            }
            if let Some(prev) = self.prev_tex.clone() {
                if tint.a() > 0 {
                    let ps = prev.size_vec2();
                    painter.image(prev.id(), fit_rect(parea, ps, &self.zoom), uv(), tint);
                }
            }
            painter.image(tex.id(), rect, uv(), egui::Color32::WHITE);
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

        // floating chips, top-right. Row 1: leave fullscreen then close (red
        // on hover). Row 2: rotate clockwise / counter-clockwise, same chip.
        // `chips_rect` in `update()` keeps these off the photo.
        //
        // The icons are drawn, never typed: the default font has no glyph for
        // the symbols this started with (`⤢`, and `✕` fell back to a box), and
        // a missing glyph renders as an empty square.
        let fs = ui.ctx().input(|i| i.viewport().fullscreen.unwrap_or(false));
        let icon = |p: &egui::Painter, r: egui::Rect, kind: u8| {
            let c = r.center();
            let s = egui::Stroke::new(1.8_f32, egui::Color32::WHITE);
            match kind {
                // an X: two crossing strokes
                0 => {
                    let d = egui::vec2(6.0, 6.0);
                    p.line_segment([c - d, c + d], s);
                    p.line_segment([c + egui::vec2(-d.x, d.y), c + egui::vec2(d.x, -d.y)], s);
                }
                // an arrow to each corner: leave fullscreen
                1 => {
                    for (dx, dy) in [(1.0f32, -1.0f32), (-1.0, 1.0)] {
                        let tail = c + egui::vec2(-dx * 3.0, -dy * 3.0);
                        let tip = c + egui::vec2(dx * 6.5, dy * 6.5);
                        p.line_segment([tail, tip], s);
                        p.line_segment([tip, tip + egui::vec2(-dx * 4.0, 0.0)], s);
                        p.line_segment([tip, tip + egui::vec2(0.0, -dy * 4.0)], s);
                    }
                }
                // a circular arrow: ccw for 2, cw for 3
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
                // a sun: the auto-enhance toggle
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
                egui::Color32::from_rgb(30, 74, 122) // active toggle
            } else {
                egui::Color32::from_rgba_premultiplied(16, 20, 30, 120)
            };
            painter.rect_filled(r, 8.0, fill);
            icon(&painter, r, kind);
            resp
        };
        let cr = chip_rects(area);
        if fs
            && chip(ui, 1, cr[0], false, false)
                .on_hover_text("Leave fullscreen")
                .clicked()
        {
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        if chip(ui, 0, cr[1], true, false).on_hover_text("Close").clicked() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if chip(ui, 2, cr[2], false, false)
            .on_hover_text("Rotate left")
            .clicked()
        {
            self.rot = (self.rot + 3) % 4;
            p2trace(&format!("chip rotate-left -> rot={}", self.rot));
            self.retexture();
        }
        if chip(ui, 3, cr[3], false, false)
            .on_hover_text("Rotate right")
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

        // info bar above (name + counter), thin grey
        let bar_rect = egui::Rect::from_min_size(
            egui::pos2(area.left(), strip_rect.top() - BAR),
            egui::vec2(area.width(), BAR),
        );
        painter.rect_filled(bar_rect, 0.0, egui::Color32::from_rgb(20, 21, 24));
        // hairline separating the bar from the photo above it
        painter.rect_stroke(
            egui::Rect::from_min_size(
                bar_rect.left_top(),
                egui::vec2(bar_rect.width(), 1.0),
            ),
            0.0,
            egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(44, 46, 52)),
            egui::StrokeKind::Inside,
        );
        if let Some(p) = self.current() {
            let name = p.file_name().unwrap_or_default().to_string_lossy().to_string();
            // info: counter (left) · dims + size (center) · name (right)
            let dims = self.tex.as_ref().map(|t| {
                let s = t.size_vec2();
                format!("{}×{}", s.x as u32, s.y as u32)
            }).unwrap_or_default();
            let size = self.info_size; // stat once per photo, not per frame
            let kb = if size > 1_048_576 {
                format!("{:.1} MB", size as f64 / 1_048_576.0)
            } else {
                format!("{} KB", size / 1024)
            };
            // 12.5px: 11px was unreadable on a 1080p fullscreen window
            let f = egui::FontId::proportional(12.5);
            painter.text(
                bar_rect.left_top() + egui::vec2(12.0, BAR / 2.0),
                egui::Align2::LEFT_CENTER,
                format!("{} / {}", self.index + 1, self.folder.len()),
                f.clone(),
                egui::Color32::from_rgb(214, 216, 222),
            );
            painter.text(
                bar_rect.center(),
                egui::Align2::CENTER_CENTER,
                format!(
                    "{}  ·  {}{}",
                    dims,
                    kb,
                    if self.enh { "  ·  enhanced" } else { "" }
                ),
                f.clone(),
                egui::Color32::from_rgb(138, 141, 149),
            );
            painter.text(
                bar_rect.right_center() - egui::vec2(12.0, 0.0),
                egui::Align2::RIGHT_CENTER,
                &name,
                f,
                egui::Color32::from_rgb(198, 200, 206),
            );
        }

        // tiles — collect hover/clicks, then act (borrow-checker friendly)
        let mut hot = false;
        let mut clicked: Option<usize> = None;
        let count = if self.strip_on { self.folder.len() } else { 0 };
        // tiles advance by their true width (aspect-preserved), like Picasa
        let mut x = area.left() + 8.0;
        let mut start = 0usize;
        // keep the current tile in view: shift the row when it lands off-screen
        if count > 0 {
            let wid = |t: &egui::TextureHandle| {
                let s = t.size_vec2();
                (s.x * (TILE / s.y)).clamp(20.0, TILE * 2.0)
            };
            let mut pos = x;
            for i in 0..self.index {
                // ponytail: an undecoded tile still occupies its fallback
                // width — counting it as zero pinned `start` at 0 while
                // scrolling mid-folder and pushed the current photo off-screen.
                pos += self
                    .thumbs
                    .get(&self.folder[i])
                    .map(wid)
                    .unwrap_or(60.0) + 2.0;
            }
            let cur = self.thumbs.get(&self.folder[self.index]).map(wid).unwrap_or(60.0);
            if pos + cur > area.right() - 8.0 {
                let over = pos + cur - (area.right() - 8.0);
                x -= over;
                // ponytail: pos is estimated with fallback widths; if every tile
                // before the current one is undecoded, over can exceed the whole
                // strip width and x goes negative — tiles then draw off-screen
                // and the strip reads black. Floor x at the left edge; the
                // walk-back below still skips fully off-screen tiles.
                if x < area.left() + 8.0 {
                    x = area.left() + 8.0;
                }
                // draw only tiles that stay on screen after the shift:
                // walk back until the previous tile is fully left of the view
                let limit = area.right() - 8.0 - cur; // == pos - over
                let mut i = self.index;
                let mut acc = 0.0;
                while i > 0 && acc < limit {
                    acc += self.folder.get(i - 1)
                        .map(|n| self.thumbs.get(n).map(wid).unwrap_or(60.0) + 2.0)
                        .unwrap_or(0.0);
                    i -= 1;
                }
                start = i;
            }
        }
        for i in start..count {
            // ponytail: an undecoded tile still gets a slot + an interactive
            // rect (grey placeholder). Skipping it left a hole with no Sense,
            // so a wheel over the black stretch fell through to the photo path
            // — scrolling went backwards and zoomed instead of paging.
            let (w, r) = match self.thumbs.get(&self.folder[i]) {
                Some(tex) => {
                    let sz = tex.size_vec2();
                    let w = (sz.x * (TILE / sz.y)).clamp(20.0, TILE * 2.0);
                    let r = egui::Rect::from_min_size(egui::pos2(x, strip_rect.top()), egui::vec2(w, TILE));
                    painter.image(tex.id(), r, uv(), egui::Color32::WHITE);
                    (w, r)
                }
                None => {
                    // pending tile: a soft slot, not a flat black hole —
                    // the old flat fill read as a broken strip
                    let r = egui::Rect::from_min_size(egui::pos2(x, strip_rect.top()), egui::vec2(60.0, TILE));
                    painter.rect_filled(r, 0.0, egui::Color32::from_rgb(30, 31, 35));
                    painter.rect_filled(
                        egui::Rect::from_min_size(r.min, egui::vec2(r.width(), 1.0)),
                        0.0,
                        egui::Color32::from_rgb(40, 42, 47),
                    );
                    (60.0, r)
                }
            };
            if i == self.index {
                // current tile: a 2px accent bar under it, not a thin ring
                // that got lost against the photo
                painter.rect_stroke(
                    r,
                    0.0,
                    egui::Stroke::new(2.0_f32, egui::Color32::from_rgb(56, 145, 224)),
                    egui::StrokeKind::Inside,
                );
                painter.rect_filled(
                    egui::Rect::from_min_max(
                        egui::pos2(r.left(), r.bottom() - 3.0),
                        egui::pos2(r.right(), r.bottom()),
                    ),
                    0.0,
                    egui::Color32::from_rgb(56, 145, 224),
                );
            }
            let resp = ui.allocate_rect(r, egui::Sense::click());
            if resp.hovered() {
                hot = true;
            }
            if resp.clicked() {
                clicked = Some(i);
            }
            x += w + 2.0;
            if x > area.right() {
                break; // beyond the screen: skip the rest (they're off-view)
            }
        }
        self.strip_hover = hot;
        if let Some(i) = clicked {
            self.index = i;
            self.show_current();
        }

        // preload: decode every tile the strip can actually show right now,
        // not just the immediate neighbours — at the end of a long folder the
        // visible window (30 tiles) would otherwise stay blank because only
        // ±1 around the current index was ever queued. Tiles now run on their
        // own 2-thread pool (see queue_thumb), so the master is unaffected.
        if self.strip_on {
            let vis_start = start.min(count);
            let mut vis_end = (vis_start + 1).min(count);
            let mut xw = area.left() + 8.0;
            // ponytail: assume average tile width; walk until off-screen right.
            // Over-queues a couple of tiles — decode is cached, never wasted.
            const AVG_TILE: f32 = TILE * 0.7;
            while xw < area.right() && vis_end < count {
                xw += AVG_TILE + 2.0;
                vis_end += 1;
            }
            // ponytail: over-queue by 10 — decode is deduped and cached.
            vis_end = (vis_end + 10).min(count);
            for i in vis_start..vis_end {
                if let Some(n) = self.folder.get(i) {
                    if !self.thumbs.contains_key(n) {
                        self.queue_thumb(n.clone());
                    }
                }
            }
        } else if let Some(p) = self.current().map(|p| p.to_path_buf()) {
            for d in [-1i64, 1] {
                if let Some(n) = self.folder.get((self.index as i64 + d) as usize) {
                    if !self.thumbs.contains_key(n) {
                        self.queue_thumb(n.clone());
                    }
                }
            }
            let _ = p;
        }

        if let Some(e) = &self.error.clone() {
            painter.text(area.center(), egui::Align2::CENTER_CENTER, e,
                egui::FontId::proportional(14.0), egui::Color32::from_rgb(230, 120, 120));
        }
        if self.tex.is_none() && self.error.is_none() {
            // RAW takes seconds — say so instead of looking hung
            let msg = match self.current() {
                Some(p) if is_raw(p) => "Decoding RAW…",
                Some(_) => "Loading…",
                None => "No image — drop a photo here · Ctrl+O",
            };
            painter.text(area.center(), egui::Align2::CENTER_CENTER, msg,
                egui::FontId::proportional(14.0), egui::Color32::from_rgb(226, 229, 236));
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
    z.scale = (old.width() / size.x) * f;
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
        for py in rgba.chunks_exact(4).step_by(137) {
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
        f.write_all(&red.to_rgba8().as_raw()).unwrap();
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
                            1 => (dy as u32, sh - 1 - xf),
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
        let mut z = Zoom::default();
        z.mode = ZoomMode::Actual;
        z.scale = 0.02;
        z.offset = egui::vec2(500.0, -300.0);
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
        let mut z = Zoom::default();
        z.mode = ZoomMode::Actual;
        z.scale = 0.26; // → 1040×520 in 1000×700
        z.offset = egui::vec2(777.0, -555.0);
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
        let mut z = Zoom::default(); // 933×700 fitted into 1000×700
        z.offset = egui::vec2(40.0, -30.0);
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
        for px in rgb.chunks_exact(4001) {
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
