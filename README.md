# picoSun2

A fast, minimal, offline AI-powered photo viewer for Windows. Built with Rust and egui.

[English](#picosun2) · [فارسی](#picosun2-فارسی)

![picoSun2](screenshot.png)

## Features

**Fast photo loading**
- Full resolution, no downscaling
- Multi-threaded RAW demosaic (26MP ARW in ~4s, was 12.4s)
- Per-folder cache in a hidden `.p2cache/` folder — cold reload drops from 8.9s to 0.5s
- No 71MB RGBA copy per upload, no 53MB clone per rotate/save
- Master texture LRU-4 instead of 8 — 285MB of VRAM instead of 570MB

**Offline AI Restoration & Upscaling (100% local, zero Python/cloud)**
- **Auto Colorize + Quality Restore (`C` / `Shift+C` / split-circle chip):** Automatically classifies monochrome, JPEG-noisy B&W, sepia, and single-tint photos vs. already-colored images (`3×3` block opponent-PCA + circular hue spread).
  - Monochrome/sepia photos are upscaled cleanly on GPU first, then colorized locally via `DDColor` (`ddcolor-tiny-512-mixed.onnx` + `onnxruntime.dll` C ABI + separable L-guided chroma upsampling), saving `<name>_colorized.<ext>` right beside the original.
  - Full-color photos (including selective color) skip re-colorization and are upscaled/enhanced only (`<name>_enhanced.<ext>`) without altering their natural colors.
- **AI Upscale (`U` / `Shift+U` / top-right chip):** Runs `upscayl-bin.exe` with the `4xLSDIRCompactC3` Vulkan model (`4×` for `≤960 px`, `2×` for larger photos, `Shift+U` forces `4×`, up to `16384 px`), saving `<name>_upscaled.<ext>` beside the original with zero UI blocking and no console window.

**Filmstrip**
- Bottom strip shows all photos in the folder
- Current photo gets a blue accent border and underline
- Thumbnails cached on disk (`.p2cache/<name>.t.png`, ~6KB each) — strip fills in **0.35s**, was 40s
- Soft placeholder slots for tiles still decoding
- Dedicated tile pool — thumbnails never starve the main photo decode

**Supported formats**
- Photos: JPG, PNG, GIF, WebP, BMP, TIFF, HEIC, AVIF, and 50+ more
- RAW: ARW, CR2, CR3, NEF, DNG, ORF, RAF, RW2, and 40+ more
- HDR: EXR, HDR, PFM, FITS
- Animated: GIF, APNG, WebP

**Navigation & Shortcuts**
- Arrow keys or wheel to page, hover left/right edge for quick `‹`/`›` arrows
- Ctrl+wheel or click-photo to zoom (`0` Fit, `1` 100%, `L` Lock zoom), drag to pan
- `R` / `Shift+R` to rotate, `Ctrl+H` to flip horizontally
- `E` toggles auto-enhance (auto levels + white balance), hold `\` for Before/After original comparison
- `I` toggles the EXIF metadata HUD (camera, lens, focal length, aperture, shutter, ISO, date); compact summary also sits in the bottom info bar
- `P` plays/pauses animated GIF/WebP/APNG; `,` / `.` steps frame-by-frame
- `S` starts/stops slideshow auto-advance
- `Ctrl+T` toggles the filmstrip, `F` / `F11` toggles fullscreen (or double-click / middle-click photo)
- `K` arms the colour picker with live hex loupe; click copies `#RRGGBB`
- `Ctrl+C` copies rendered image, `Ctrl+Shift+C` copies file path, `Ctrl+V` pastes image or path
- `Ctrl+O` opens file dialog, `Ctrl+E` reveals in Explorer, `Del` moves to Recycle Bin (with confirmation)
- `Ctrl+S` saves edits into the file, `Ctrl+Shift+S` opens Save As (a RAW, or a format this build cannot re-encode, saves `<name>_edited.jpg` beside it)
- Top-right chips: fullscreen toggle, close, auto colorize & enhance, AI upscale (next to auto-enhance), ↺/↻ rotate, sun auto-enhance
- `U` AI-upscales the photo (auto 4× for small photos, 2× for larger ones; `Shift+U` forces 4×) and saves `<name>_upscaled.<ext>` right next to the original without losing quality or blocking the UI
- `C` auto-detects monochrome/sepia vs. already-colored photos: monochrome/sepia photos are upscaled & colorized with AI (`<name>_colorized.<ext>`), while color photos are enhanced/upscaled only (`<name>_enhanced.<ext>`) without altering their natural colors

**Open with**
- Registered as OpenWith for all photo and RAW formats
- Never hijacks your default apps

## What's new in 2.5.0

- **Offline AI Upscaler (`U` / `Shift+U` / top-right chip):** Integrated `upscayl-bin.exe` with the `4xLSDIRCompactC3` Vulkan model (`2×` for larger photos, `4×` for `≤960 px` or `Shift+U`, max `16384 px`) — runs off the UI thread with `CREATE_NO_WINDOW`, preserves rotation/flip/enhance edits and alpha/format, and saves `<name>_upscaled.<ext>` right next to the source photo without clobbering existing files.
- **Automatic AI Colorize + Quality Restore (`C` / `Shift+C` / split-circle chip):** Automatically classifies monochrome, JPEG-noisy B&W, sepia, and single-tint photos vs. already-colored images (`3×3` block opponent-PCA + circular hue spread). Monochrome/sepia photos are upscaled for razor-sharp detail and colorized locally with `DDColor` (`ddcolor-tiny-512-mixed.onnx` via `onnxruntime.dll` C ABI + separable L-guided chroma upsampling, saving `<name>_colorized.<ext>`); full-color photos skip re-colorization and are enhanced/upscaled only (`<name>_enhanced.<ext>`).

## What's new in 2.4.1

- **Flicker-free photo crossfades & backdrop:** Fixed the brightness surge during photo transitions (switched crossfade tint from gamma-boosted unmultiplied RGBA to premultiplied alpha under `egui_glow`, clipped mismatched aspect ratios cleanly, eliminated premature 147px tile snaps on fast formats, and synchronized fullscreen backdrop crossfading).
- **Non-blocking OS, clipboard & save operations:** Moved Recycle Bin, Open/Save dialogs, clipboard copy/paste, and full-res file encoding off the UI thread with bounded EXIF worker pooling, and fixed extended-path `\\?\` Recycle Bin handling and UTF-8-safe EXIF dates.

## What's new in 2.4.0

- **EXIF HUD & Info Bar:** Zero-crate JPEG/TIFF + header-only RAW EXIF reader (`I` overlay + inline info bar summary: focal length, aperture, shutter, ISO).
- **Animated GIF / WebP / APNG playback:** Smooth frame-timed animation with `P` play/pause, `,`/`.` frame stepping, and non-destructive rotate/flip/enhance support.
- **Native Windows integration:** `Ctrl+O` Open File, `Ctrl+Shift+S` Save As, `Ctrl+E` Reveal in Explorer, and safe `Del` to Recycle Bin — zero new crates.
- **Clipboard & Productivity:** `Ctrl+C` / `Ctrl+Shift+C` / `Ctrl+V` (copy image/path, paste image or file path), `S` slideshow, `\` hold Before/After comparison, live `#RRGGBB` cursor loupe on `K`, hover edge arrows (`‹`/`›`), and toast feedback.
- **Performance & Rendering:** Fast formats (JPEG/PNG/WebP) skip full-frame `.png` disk caching (while still caching 147px `.t.png` thumbnails in the background), worker-to-UI delivery no longer waits on disk cache serialization, RGBA8 single-pass LUT+transform baking added, O(visible) zero-allocation filmstrip windowing, and mipmapped linear texture filtering.

## Speed & fixes (2.3.3)

- Neighbour prefetch: once a photo lands, its ±1 neighbours decode in the background, so paging the wheel is a texture upload instead of a decode.
- Enhance LUT cached per photo: rotating with enhance on no longer rescans the histogram on every keypress (5.2k×3.5k rotate+enhance: 123–185ms; the second enhance toggle 100ms).
- The master decode fills the filmstrip preview too — the tile queue no longer decodes the same frame twice on first view.
- A master that finishes after the wheel moved past it is kept in the texture cache (LRU-4) instead of being discarded — paging back is instant.

- Rotate/flip/enhance bake straight from the master into the screen texture in one blocked pass — a 26MP rotate+enhance went from ~980ms to ~270ms, the enhance toggle from ~190ms to ~105ms.
- The enhance histogram reads the photo's own bytes instead of building a 78MB RGB copy first; Ctrl+S encodes the master slice directly to JPEG.
- The in-session pixel cache is capped at 3 photos, so browsing a folder no longer grows memory ~78MB per opened RAW.
- Camera photos stored sideways (EXIF orientation) now open upright — the tag is read from the file itself and applied once in the decoder, for masters, thumbnails and saves alike.
- The colour picker reads the pixel actually under the cursor (it inverts the rotate/flip transform instead of sampling the unrotated master).
- A failed worker-pool build degrades to the global pool instead of panicking the session.
- Stale-cache cleanup now removes the freshness stamp together with the cached PNG.

## Install

Download `picoSun2-setup-2.5.0.exe` from the [latest release](https://github.com/Nim4a/picoSun2/releases/latest).

Or grab the portable `picoSun2-v2.5.0-portable.zip` (or standalone `picosun2.exe`) directly.

## Cache

The first time you open a photo, picoSun2 caches the decoded result as a PNG inside a hidden `.p2cache/` folder next to your photos. The next open is near-instant.

- One hidden folder per photo folder — your photo folder stays clean
- Two caches inside it: the full-resolution photo (`<name>.png`) and a 147px thumbnail (`<name>.t.png`)
- Stale entries are detected automatically (source file mtime + size check)
- Delete the `.p2cache/` folder anytime to reclaim space

## Build

Requires Rust and the w64devkit toolchain.

```
cargo build --release
```

The AI colorizer requires `ddcolor-tiny-512-mixed.onnx` inside `colorizer/` (included automatically in the release installer and portable zip; for local dev builds, download it from `https://huggingface.co/irhamtri/ddcolor-onnx/resolve/main/ddcolor-tiny-512-mixed.onnx`).

The installer requires NSIS:

```
cd installer && makensis picoSun2.nsi
```

## License

MIT

---

## picoSun2 (فارسی)

نمایشگر عکس سریع، مینیمال و مجهز به هوش مصنوعی آفلاین برای ویندوز. با Rust و egui ساخته شده.

![picoSun2](screenshot.png)

### قابلیت‌ها

**لودینگ سریع عکس**
- رزولوشن کامل، بدون کاهش اندازه
- دیموزایک RAW چندنخی (ARW ۲۶ مگاپیکسل در ~۴ ثانیه، قبلاً ۱۲.۴ ثانیه)
- کش هر فولدر در فولدر پنهان `.p2cache/` — لود مجدد از ۸.۹ ثانیه به ۰.۵ ثانیه
- بدون کپی ۷۱ مگابایتی RGBA در هر آپلود، بدون کلون ۵۳ مگابایتی در چرخش/ذخیره
- LRU-4 برای تکسچر اصلی به‌جای ۸ — ۲۸۵ مگابایت VRAM به‌جای ۵۷۰ مگابایت

**ترمیم، رنگ‌آمیزی و افزایش کیفیت آفلاین (۱۰۰٪ لوکال، بدون نیاز به پایتون یا اینترنت)**
- **رنگ‌آمیزی و افزایش کیفیت خودکار (`C` / `Shift+C` / دکمه دو‌نیمه رنگی):** به‌طور خودکار تشخیص می‌دهد عکس سیاه‌وسفید/سپیا/تک‌فام است یا رنگی:
  - اگر سیاه‌وسفید یا سپیا باشد، ابتدا روی GPU باکیفیت و بزرگ‌نمایی می‌شود و سپس به‌صورت محلی با مدل `DDColor` (`ddcolor-tiny-512-mixed.onnx` و `onnxruntime.dll`) و فیلتر هدایت‌شده لبه رنگ‌آمیزی می‌شود (`<name>_colorized.<ext>`).
  - اگر عکس از قبل رنگی باشد، رنگ‌های طبیعی آن دست‌نخورده می‌ماند و صرفاً کیفیت و وضوحش افزایش می‌یابد (`<name>_enhanced.<ext>`).
- **بزرگ‌نمایی هوشمند (`U` / `Shift+U` / دکمه Upscale):** اجرای محلی `upscayl-bin.exe` با مدل Vulkan `4xLSDIRCompactC3` (۴× برای عکس‌های کوچک و ۲× برای بزرگ‌تر، یا `Shift+U` برای ۴× تا سقف `16384 px`) و ذخیره کنار فایل اصلی (`<name>_upscaled.<ext>`) بدون افت کیفیت یا قفل شدن رابط کاربری.

**نوار پایین (فیلم‌استریپ)**
- نوار پایین همهٔ عکس‌های فولدر را نشان می‌دهد
- عکس فعلی کادر آبی و خط زیر آبی می‌گیرد
- تامبنیل‌ها روی دیسک کش می‌شوند (`.p2cache/<name>.t.png`، حدود ۶ کیلوبایت) — نوار در **۰.۳۵ ثانیه** پر می‌شود، قبلاً ۴۰ ثانیه
- برای تامبنیل‌های در حال decode، جای خالی نرم نمایش داده می‌شود
- pool اختصاصی تامبنیل — decode عکس اصلی هرگز گرسنه نمی‌ماند

**فرمت‌های پشتیبانی‌شده**
- عکس: JPG, PNG, GIF, WebP, BMP, TIFF, HEIC, AVIF و ۵۰+ فرمت دیگر
- RAW: ARW, CR2, CR3, NEF, DNG, ORF, RAF, RW2 و ۴۰+ فرمت دیگر
- HDR: EXR, HDR, PFM, FITS
- انیمیشن: GIF, APNG, WebP

**ناوبری و میانبرها**
- کلید جهت‌دار یا موس برای جابجایی، یا حرکت موس نزدیک لبهٔ چپ/راست برای دکمه‌های `‹`/`›`
- Ctrl+موس یا کلیک روی عکس برای زوم (`0` فیت، `1` صددرصد، `L` قفل زوم)، درگ برای پن
- `R` / `Shift+R` چرخش، `Ctrl+H` آینه افقی
- `E` روشن/خاموش کردن بهبود خودکار، نگه‌داشتن `\` برای مقایسهٔ قبل/بعد (اصلی)
- `I` نمایش/مخفی کردن کارت اطلاعات EXIF (دوربین، لنز، فاصله کانونی، دیافراگم، شاتر، ایزو، تاریخ) + خلاصه در نوار پایین
- `P` پخش/توقف انیمیشن GIF/WebP/APNG؛ `,` / `.` رفتن فریم به فریم
- `S` شروع/توقف اسلایدشو خودکار
- `Ctrl+T` نمایش/مخفی کردن نوار پایین، `F` / `F11` فول‌اسکرین (یا دابل‌کلیک / میانی موس)
- `K` انتخاب رنگ با لوپ زنده و کد هگز کنار کرسر؛ کلیک کد `#RRGGBB` را کپی می‌کند
- `Ctrl+C` کپی عکس، `Ctrl+Shift+C` کپی مسیر فایل، `Ctrl+V` پیست عکس یا مسیر
- `Ctrl+O` باز کردن فایل، `Ctrl+E` نمایش فایل در Explorer، `Del` انتقال ایمن به سطل زباله (با تأیید)
- `Ctrl+S` ذخیره، `Ctrl+Shift+S` ذخیره با نام جدید (برای RAW فایل `_edited.jpg` کنارش ذخیره می‌شود)
- دکمه‌های بالا-راست: تغییر وضعیت فول‌اسکرین، بستن، رنگ‌آمیزی و افزایش کیفیت خودکار (کنار Upscale)، بزرگ‌نمایی هوشمند Upscale (کنار بهبود خودکار)، ↺/↻ چرخش، خورشید بهبود خودکار
- `U` بزرگ‌نمایی باکیفیت عکس بدون افت کیفیت (به‌صورت خودکار ۴× برای عکس‌های کوچک و ۲× برای عکس‌های بزرگ‌تر؛ `Shift+U` برای ۴×) و ذخیره کنار عکس اصلی با نام `<name>_upscaled.<ext>` بدون کند شدن رابط کاربری
- `C` تشخیص خودکار عکس سیاه‌وسفید/سپیا از عکس رنگی: اگر عکس سیاه‌وسفید یا تک‌فام باشد هم رنگی و هم باکیفیت می‌شود (`<name>_colorized.<ext>`)، و اگر از قبل رنگی باشد صرفاً کیفیت و وضوحش افزایش می‌یابد (`<name>_enhanced.<ext>`) بدون تغییر رنگ‌های طبیعی عکس

**Open with**
- به‌عنوان OpenWith برای همهٔ فرمت‌های عکس و RAW ثبت می‌شود
- هرگز برنامهٔ پیش‌فرض شما را عوض نمی‌کند

## تغییرات نسخه ۲.۵.۰

- **بزرگ‌نمایی و ارتقای کیفیت آفلاین (`U` / `Shift+U` / دکمه بالا-راست):** اجرای محلی `upscayl-bin.exe` با مدل `4xLSDIRCompactC3` روی Vulkan (۲× برای عکس‌های بزرگ و ۴× برای `≤960 px` یا `Shift+U` تا سقف `16384 px`) در ترد پس‌زمینه بدون باز شدن کنسول، با حفظ ویرایش‌های چرخش/آینه/بهبود و ذخیره کنار عکس اصلی (`<name>_upscaled.<ext>`).
- **رنگ‌آمیزی + افزایش کیفیت خودکار (`C` / `Shift+C` / دکمه دو‌نیمه رنگی):** تشخیص هوشمند عکس‌های سیاه‌وسفید، قدیمی یا تک‌فام/سپیا از عکس‌های رنگی واقعی؛ عکس‌های سیاه‌وسفید/سپیا ابتدا باکیفیت شده و سپس به‌صورت کاملاً محلی با `DDColor` (`ddcolor-tiny-512-mixed.onnx` روی `onnxruntime.dll`) و فیلتر هدایت‌شده لبه رنگ‌آمیزی می‌شوند (`<name>_colorized.<ext>`)، و عکس‌های رنگی صرفاً افزایش کیفیت می‌گیرند (`<name>_enhanced.<ext>`) بدون تغییر رنگ طبیعی.

## تغییرات نسخه ۲.۴.۱

- **بارگذاری و جابه‌جایی بدون چشمک و تغییر روشنایی:** رفع جهش روشنایی هنگام تغییر عکس (اصلاح ترکیب آلفای premultiplied در رندر `egui_glow`، فید یکدست بین نسبت‌تصویرهای مختلف، حذف پرش لحظه‌ای به تامبنیل در فرمت‌های سریع و هم‌زمانی فید پس‌زمینهٔ فول‌اسکرین).
- **روانی کامل رابط کاربری و رفع خطاهای بومی:** انتقال ذخیره، کلیپ‌بورد و حذف به ترد پس‌زمینه با پول محدود EXIF و اصلاح مسیرهای `\\?\` برای سطل زباله و ایمن‌سازی UTF-8 در تاریخ EXIF.

## تغییرات نسخه ۲.۴.۰

- **نمایش EXIF و خلاصهٔ نوار پایین:** پارسر سبک EXIF بدون crate اضافه برای JPEG/TIFF و خواندن هدر RAW بدون دیموزایک (`I` و نوار پایین).
- **پخش کامل انیمیشن (GIF / WebP / APNG):** پخش خودکار با تایمینگ فریم، `P` توقف/پخش، `,`/`.` تک‌فریم و پشتیبانی از چرخش/آینه/بهبود روی انیمیشن.
- **یکپارچه‌سازی بومی ویندوز:** دیالوگ‌های `Ctrl+O` و `Ctrl+Shift+S`، نمایش در اکسپلورر (`Ctrl+E`) و انتقال به Recycle Bin (`Del` با تأیید) بدون اضافه کردن crate.
- **کلیپ‌بورد و ابزارهای حرفه‌ای:** کپی/پیست تصویر و مسیر (`Ctrl+C`/`Ctrl+Shift+C`/`Ctrl+V`)، اسلایدشو (`S`)، مقایسهٔ قبل/بعد (`\`)، لوپ رنگ زنده (`K`)، فلش‌های کناری (`‹`/`›`) و پیام‌های Toast.
- **سرعت و کیفیت رندر:** حذف کش سنگین PNG برای فرمت‌های سریع مثل JPEG (با حفظ تامبنیل سریع `.t.png` در پس‌زمینه)، ارسال فوری تصویر به UI پیش از ذخیره کش، مسیر یک‌پاس سریع برای RGBA8، فیلماستریپ O(visible) بدون تخصیص حافظه و فیلتر mipmap خطی روی تکسچر اصلی.

## سرعت و رفع اشکال (۲.۳.۳)

- prefetch همسایه‌ها: وقتی عکسی می‌نشیند، دو همسایه‌اش در پس‌زمینه دیکود می‌شوند؛ پس پیمایش با چرخ ماوس آپلود تکسچر است نه دیکود.
- کش LUT برای enhance هر عکس: چرخاندن با enhance روشن دیگر هیستوگرام را در هر کلید بازنمی‌خواند (چرخش+enhance روی ۵.۲k×۳.۵k: ۱۲۳–۱۸۵ms؛ سوئیچ دوبارهٔ enhance ۱۰۰ms).
- دیکود مستر پیش‌نمایش فیلم‌استریپ را هم پر می‌کند — صف تایل‌ها همان فریم را در اولین بازدید دو بار دیکود نمی‌کند.
- مستری که بعد از رفتن چرخ ماوس تمام شود، در کش تکسچر (LRU-4) می‌ماند به‌جای دور ریخته‌شدن — برگشت سریع است.

- چرخش/آینه/enhance مستقیم از مستر در یک پاس بلوکی داخل تکسچر صفحه بیک میشود — چرخش+enhance روی ۲۶ مگاپیکسل از ~۹۸۰ms به ~۲۷۰ms و کلید enhance از ~۱۹۰ms به ~۱۰۵ms رسید.
- هیستوگرام enhance بایتهای خود عکس را میخواند، نه یک کپی ۷۸ مگابایتی RGB؛ Ctrl+S هم برشِ مستر را مستقیم JPEG میکند.
- کش پیکسل سشن روی ۳ عکس کپ شد، پس گشتن در فولدر دیگر ~۷۸MB به ازای هر RAW بازشده حافظه نمیخورد.
- عکسهای دوربین که کج ذخیره شدهاند (جهت EXIF) حالا سرراست باز میشوند — تگ از خود فایل خوانده میشود و یکبار در دیکودر اعمال میشود؛ برای مستر، تامبنیل و ذخیره یکسان.
- قطرهچکان رنگ پیکسلی را میخواند که واقعاً زیر کرسر است (تبدیل چرخش/آینه را وارون میکند، به‌جای نمونهبرداری از مستر نچرخیده).
- اگر ساخت پول ورکرها fail شود، برنامه به پول سراسری برمیگردد به‌جای اینکه کل سشن panic کند.
- پاکسازی کش قدیمی حالا مُهر تازگی را همراه PNG کش پاک میکند.

### نصب

`picoSun2-setup-2.5.0.exe` را از [آخرین ریلیز](https://github.com/Nim4a/picoSun2/releases/latest) دانلود کنید.

یا مستقیماً `picoSun2-v2.5.0-portable.zip` (یا `picosun2.exe` قابل‌حمل) را بردارید.

### کش

بار اول که عکسی را باز می‌کنید، picoSun2 نتیجهٔ decode را به‌صورت PNG داخل فولدر پنهان `.p2cache/` کنار عکس‌های شما ذخیره می‌کند. باز کردن بعدی تقریباً فوری است.

- یک فولدر پنهان برای هر فولدر عکس — فولدر عکس‌های شما تمیز می‌ماند
- دو کش داخل آن: عکس با رزولوشن کامل (`<name>.png`) و تامبنیل ۱۴۷ پیکسلی (`<name>.t.png`)
- ورودی‌های قدیمی خودکار تشخیص داده می‌شوند (چک mtime و size فایل اصلی)
- هر وقت خواستید `.p2cache/` را پاک کنید تا فضا آزاد شود

### بیلد

نیاز به Rust و toolchain w64devkit دارد.

```
cargo build --release
```

برای بخش رنگ‌آمیزی خودکار، فایل مدل `ddcolor-tiny-512-mixed.onnx` باید داخل `colorizer/` باشد (در نصاب و بسته پرتابل به‌طور کامل همراه برنامه هست؛ برای بیلد سورس از `https://huggingface.co/irhamtri/ddcolor-onnx/resolve/main/ddcolor-tiny-512-mixed.onnx` دریافت کنید).

نصب‌کننده نیاز به NSIS دارد:

```
cd installer && makensis picoSun2.nsi
```

### لایسنس

MIT
