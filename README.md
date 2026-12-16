# picoSun2

A fast, minimal photo viewer for Windows. Built with Rust and egui.

[English](#picosun2) · [فارسی](#picosun2-فارسی)

![picoSun2](screenshot.png)

## Features

**Fast photo loading**
- Full resolution, no downscaling
- Multi-threaded RAW demosaic (26MP ARW in ~4s, was 12.4s)
- Per-folder cache in a hidden `.p2cache/` folder — cold reload drops from 8.9s to 0.5s
- No 71MB RGBA copy per upload, no 53MB clone per rotate/save
- Master texture LRU-4 instead of 8 — 285MB of VRAM instead of 570MB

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

**Navigation**
- Arrow keys or wheel to page
- Ctrl+wheel to zoom, drag to pan
- R to rotate, Ctrl+H to flip
- E toggles auto-enhance (auto levels + white balance)
- Ctrl+T toggles the filmstrip
- F for fullscreen
- K arms the colour picker, Ctrl+S saves the current view — rotate, flip and
  enhance are written into the file (a RAW, or a format this build cannot
  re-encode, saves a rotated `<name>_edited.jpg` beside it)
- Top-right chips do the same with the mouse: sun = auto-enhance, ↺/↻ = rotate

**Open with**
- Registered as OpenWith for all photo and RAW formats
- Never hijacks your default apps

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

Download `picoSun2-setup-2.3.3.exe` from the [latest release](https://github.com/Nim4a/picoSun2/releases/latest).

Or grab the portable `picosun2.exe` directly.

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

The installer requires NSIS:

```
cd installer && makensis picoSun2.nsi
```

## License

MIT

---

## picoSun2 (فارسی)

نمایشگر عکس سریع و مینیمال برای ویندوز. با Rust و egui ساخته شده.

![picoSun2](screenshot.png)

### قابلیت‌ها

**لودینگ سریع عکس**
- رزولوشن کامل، بدون کاهش اندازه
- دیموزایک RAW چندنخی (ARW ۲۶ مگاپیکسل در ~۴ ثانیه، قبلاً ۱۲.۴ ثانیه)
- کش هر فولدر در فولدر پنهان `.p2cache/` — لود مجدد از ۸.۹ ثانیه به ۰.۵ ثانیه
- بدون کپی ۷۱ مگابایتی RGBA در هر آپلود، بدون کلون ۵۳ مگابایتی در چرخش/ذخیره
- LRU-4 برای تکسچر اصلی به‌جای ۸ — ۲۸۵ مگابایت VRAM به‌جای ۵۷۰ مگابایت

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

**ناوبری**
- کلید جهت‌دار یا موس برای جابجایی
- Ctrl+موس برای زوم، درگ برای پن
- R چرخش، Ctrl+H آینه افقی
- E روشن/خاموش کردن بهبود خودکار (تراز خودکار + تعادل سفیدی)
- Ctrl+T نمایش/مخفی کردن نوار پایین
- F فول‌اسکرین
- K انتخاب رنگ، Ctrl+S ذخیرهٔ نمای فعلی — چرخش، آینه و بهبود داخل خود
  فایل نوشته میشود (برای RAW یا فرمتی که این ساخت نمیتواند بازنویسی
  کند، یک فایل `_edited.jpg` چرخیده کنارش ذخیره میشود)
- دکمههای گوشهٔ بالا-راست همان کار را با موس میکنند: خورشید = بهبود خودکار،
  ↺/↻ = چرخش

**Open with**
- به‌عنوان OpenWith برای همهٔ فرمت‌های عکس و RAW ثبت می‌شود
- هرگز برنامهٔ پیش‌فرض شما را عوض نمی‌کند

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

`picoSun2-setup-2.3.3.exe` را از [آخرین ریلیز](https://github.com/Nim4a/picoSun2/releases/latest) دانلود کنید.

یا مستقیماً `picosun2.exe` قابل‌حمل را بردارید.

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

نصب‌کننده نیاز به NSIS دارد:

```
cd installer && makensis picoSun2.nsi
```

### لایسنس

MIT
