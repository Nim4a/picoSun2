//! Zero-crate EXIF parser (JPEG APP1 / TIFF) plus fast header-only RAW
//! metadata via `rawler` (never decodes the sensor image just for HUD info).

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Clone, Debug, PartialEq)]
pub struct ExifInfo {
    pub orientation: u16,
    pub camera: Option<String>,
    pub lens: Option<String>,
    pub focal_length: Option<String>,
    pub aperture: Option<String>,
    pub shutter: Option<String>,
    pub iso: Option<String>,
    pub date_taken: Option<String>,
}

impl Default for ExifInfo {
    fn default() -> Self {
        Self {
            orientation: 1,
            camera: None,
            lens: None,
            focal_length: None,
            aperture: None,
            shutter: None,
            iso: None,
            date_taken: None,
        }
    }
}

impl ExifInfo {
    fn exposure_parts(&self) -> Vec<String> {
        let mut parts = Vec::new();
        if let Some(f) = &self.focal_length {
            parts.push(f.clone());
        }
        if let Some(a) = &self.aperture {
            parts.push(a.clone());
        }
        if let Some(s) = &self.shutter {
            parts.push(s.clone());
        }
        if let Some(i) = &self.iso {
            parts.push(i.clone());
        }
        parts
    }

    pub fn hud_rows(&self) -> Vec<(&'static str, String)> {
        let mut rows = Vec::new();
        if let Some(c) = &self.camera {
            rows.push(("Camera", c.clone()));
        }
        if let Some(l) = &self.lens {
            rows.push(("Lens", l.clone()));
        }
        let shot = self.exposure_parts();
        if !shot.is_empty() {
            rows.push(("Exposure", shot.join("  ·  ")));
        }
        if let Some(d) = &self.date_taken {
            rows.push(("Taken", d.clone()));
        }
        rows
    }

    pub fn inline_summary(&self) -> Option<String> {
        let parts = self.exposure_parts();
        if parts.is_empty() {
            self.camera.clone()
        } else {
            Some(parts.join("  ·  "))
        }
    }
}

fn format_camera(make: Option<&str>, model: Option<&str>) -> Option<String> {
    let mk = make.map(str::trim).filter(|s| !s.is_empty());
    let md = model.map(str::trim).filter(|s| !s.is_empty());
    match (mk, md) {
        (Some(a), Some(b)) => {
            if b.to_ascii_lowercase().starts_with(&a.to_ascii_lowercase()) {
                Some(b.to_string())
            } else {
                Some(format!("{a} {b}"))
            }
        }
        (None, Some(b)) => Some(b.to_string()),
        (Some(a), None) => Some(a.to_string()),
        (None, None) => None,
    }
}

fn format_ratio_trim(n: u32, d: u32) -> Option<(f64, String)> {
    if d == 0 || n == 0 {
        return None;
    }
    let val = n as f64 / d as f64;
    let s = format!("{val:.1}");
    Some((val, s.trim_end_matches(".0").to_string()))
}

fn format_shutter(n: u32, d: u32) -> Option<String> {
    let (val, trimmed) = format_ratio_trim(n, d)?;
    if val >= 0.5 {
        Some(format!("{trimmed}s"))
    } else {
        let inv = (d as f64 / n as f64).round() as u64;
        if inv >= 2 {
            Some(format!("1/{inv}s"))
        } else {
            Some(format!("{val:.2}s"))
        }
    }
}

fn format_aperture(n: u32, d: u32) -> Option<String> {
    let (_, trimmed) = format_ratio_trim(n, d)?;
    Some(format!("f/{trimmed}"))
}

fn format_focal(n: u32, d: u32) -> Option<String> {
    let (_, trimmed) = format_ratio_trim(n, d)?;
    Some(format!("{trimmed}mm"))
}

fn format_date(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    // EXIF dates look like "YYYY:MM:DD HH:MM:SS" — use char-safe taking so
    // non-ASCII strings with multibyte chars near byte 16 never panic.
    let mut head: String = s.chars().take(16).collect();
    if head.as_bytes().get(..10).is_some_and(|p| p.is_ascii() && p[4] == b':' && p[7] == b':') {
        head.replace_range(4..5, "-");
        head.replace_range(7..8, "-");
        return Some(head);
    }
    Some(s.to_string())
}

fn rd16(b: &[u8], off: usize, le: bool) -> Option<u16> {
    let s = b.get(off..off + 2)?;
    let v = [s[0], s[1]];
    Some(if le { u16::from_le_bytes(v) } else { u16::from_be_bytes(v) })
}

fn rd32(b: &[u8], off: usize, le: bool) -> Option<u32> {
    let s = b.get(off..off + 4)?;
    let v = [s[0], s[1], s[2], s[3]];
    Some(if le { u32::from_le_bytes(v) } else { u32::from_be_bytes(v) })
}

fn read_ascii(t: &[u8], eo: usize, le: bool) -> Option<String> {
    if rd16(t, eo + 2, le)? != 2 {
        return None;
    }
    let count = rd32(t, eo + 4, le)? as usize;
    if count == 0 || count > 256 {
        return None;
    }
    let raw = if count <= 4 {
        t.get(eo + 8..eo + 8 + count)?
    } else {
        let ptr = rd32(t, eo + 8, le)? as usize;
        t.get(ptr..ptr + count)?
    };
    let end = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
    let s = String::from_utf8_lossy(&raw[..end]).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

fn read_rational(t: &[u8], eo: usize, le: bool) -> Option<(u32, u32)> {
    if rd16(t, eo + 2, le)? != 5 || rd32(t, eo + 4, le)? < 1 {
        return None;
    }
    let ptr = rd32(t, eo + 8, le)? as usize;
    let n = rd32(t, ptr, le)?;
    let d = rd32(t, ptr + 4, le)?;
    Some((n, d))
}

fn read_short_or_long(t: &[u8], eo: usize, le: bool) -> Option<u32> {
    let ty = rd16(t, eo + 2, le)?;
    let count = rd32(t, eo + 4, le)?;
    if count == 0 {
        return None;
    }
    match ty {
        3 => rd16(t, eo + 8, le).map(|v| v as u32),
        4 => rd32(t, eo + 8, le),
        _ => None,
    }
}

pub fn parse_tiff_exif(t: &[u8]) -> Option<ExifInfo> {
    if t.len() < 8 {
        return None;
    }
    let le = match t.get(0..4)? {
        b"II*\0" => true,
        b"MM\0*" => false,
        _ => return None,
    };
    let ifd0 = rd32(t, 4, le)? as usize;
    let n0 = rd16(t, ifd0, le)? as usize;
    let mut info = ExifInfo::default();
    let mut make: Option<String> = None;
    let mut model: Option<String> = None;
    let mut date_ifd0: Option<String> = None;
    let mut exif_ifd_off: Option<usize> = None;

    for i in 0..n0 {
        let eo = ifd0 + 2 + i * 12;
        if eo + 12 > t.len() {
            break;
        }
        let tag = rd16(t, eo, le)?;
        match tag {
            0x010F => make = read_ascii(t, eo, le),
            0x0110 => model = read_ascii(t, eo, le),
            0x0112 => {
                if let Some(v) = read_short_or_long(t, eo, le) {
                    if (1..=8).contains(&(v as u16)) {
                        info.orientation = v as u16;
                    }
                }
            }
            0x0132 => date_ifd0 = read_ascii(t, eo, le).and_then(|s| format_date(&s)),
            0x8769 => {
                if let Some(off) = rd32(t, eo + 8, le) {
                    exif_ifd_off = Some(off as usize);
                }
            }
            _ => {}
        }
    }

    let mut date_orig: Option<String> = None;
    if let Some(eoff) = exif_ifd_off {
        if let Some(ne) = rd16(t, eoff, le) {
            for i in 0..ne as usize {
                let eo = eoff + 2 + i * 12;
                if eo + 12 > t.len() {
                    break;
                }
                let Some(tag) = rd16(t, eo, le) else { break };
                match tag {
                    0x829A => {
                        if let Some((n, d)) = read_rational(t, eo, le) {
                            info.shutter = format_shutter(n, d);
                        }
                    }
                    0x829D => {
                        if let Some((n, d)) = read_rational(t, eo, le) {
                            info.aperture = format_aperture(n, d);
                        }
                    }
                    0x8827 => {
                        if let Some(iso) = read_short_or_long(t, eo, le) {
                            if iso > 0 {
                                info.iso = Some(format!("ISO {iso}"));
                            }
                        }
                    }
                    0x9003 => date_orig = read_ascii(t, eo, le).and_then(|s| format_date(&s)),
                    0x920A => {
                        if let Some((n, d)) = read_rational(t, eo, le) {
                            info.focal_length = format_focal(n, d);
                        }
                    }
                    0xA434 => info.lens = read_ascii(t, eo, le),
                    _ => {}
                }
            }
        }
    }

    info.camera = format_camera(make.as_deref(), model.as_deref());
    info.date_taken = date_orig.or(date_ifd0);
    Some(info)
}

pub fn read_jpeg_exif(path: &Path) -> ExifInfo {
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return ExifInfo::default(),
    };
    let mut head = [0u8; 2];
    if f.read_exact(&mut head).is_err() || &head != b"\xff\xd8" {
        return ExifInfo::default();
    }
    loop {
        let mut m = [0u8; 2];
        if f.read_exact(&mut m).is_err() || m[0] != 0xFF {
            return ExifInfo::default();
        }
        let mut len = [0u8; 2];
        if f.read_exact(&mut len).is_err() {
            return ExifInfo::default();
        }
        let seglen = u16::from_be_bytes(len) as u64;
        if seglen < 2 {
            return ExifInfo::default();
        }
        if m[1] == 0xE1 {
            let mut seg = vec![0u8; (seglen - 2) as usize];
            if f.read_exact(&mut seg).is_err() {
                return ExifInfo::default();
            }
            if seg.starts_with(b"Exif\0\0") {
                return parse_tiff_exif(&seg[6..]).unwrap_or_default();
            }
            continue;
        }
        if m[1] == 0xDA {
            return ExifInfo::default();
        }
        if f.seek(SeekFrom::Current((seglen - 2) as i64)).is_err() {
            return ExifInfo::default();
        }
    }
}

pub fn read_exif_info(path: &Path, is_raw_file: bool) -> ExifInfo {
    if is_raw_file {
        return read_raw_exif(path).unwrap_or_default();
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "jpg" | "jpeg" | "jpe" | "jfif" => read_jpeg_exif(path),
        "tif" | "tiff" => {
            if let Ok(mut f) = std::fs::File::open(path) {
                let mut buf = vec![0u8; 65536];
                if let Ok(n) = f.read(&mut buf) {
                    return parse_tiff_exif(&buf[..n]).unwrap_or_default();
                }
            }
            ExifInfo::default()
        }
        _ => ExifInfo::default(),
    }
}

fn read_raw_exif(path: &Path) -> Option<ExifInfo> {
    let src = rawler::rawsource::RawSource::new(path).ok()?;
    let dec = rawler::get_decoder(&src).ok()?;
    let meta = dec
        .raw_metadata(&src, &rawler::decoders::RawDecodeParams::default())
        .ok()?;
    let ex = &meta.exif;
    let lens = meta
        .lens
        .as_ref()
        .and_then(|l| format_camera(Some(&l.lens_make), Some(&l.lens_model)))
        .or_else(|| ex.lens_model.clone());
    let iso = ex
        .iso_speed_ratings
        .map(|v| v as u32)
        .or(ex.iso_speed)
        .or(ex.recommended_exposure_index)
        .filter(|&v| v > 0)
        .map(|v| format!("ISO {v}"));
    Some(ExifInfo {
        orientation: ex.orientation.unwrap_or(1).clamp(1, 8),
        camera: format_camera(Some(&meta.make), Some(&meta.model)),
        lens,
        focal_length: ex.focal_length.as_ref().and_then(|r| format_focal(r.n, r.d)),
        aperture: ex.fnumber.as_ref().and_then(|r| format_aperture(r.n, r.d)),
        shutter: ex.exposure_time.as_ref().and_then(|r| format_shutter(r.n, r.d)),
        iso,
        date_taken: ex
            .date_time_original
            .as_deref()
            .or(ex.create_date.as_deref())
            .or(ex.modify_date.as_deref())
            .and_then(format_date),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_entry(buf: &mut Vec<u8>, tag: u16, ty: u16, count: u32, val4: [u8; 4], le: bool) {
        if le {
            buf.extend_from_slice(&tag.to_le_bytes());
            buf.extend_from_slice(&ty.to_le_bytes());
            buf.extend_from_slice(&count.to_le_bytes());
        } else {
            buf.extend_from_slice(&tag.to_be_bytes());
            buf.extend_from_slice(&ty.to_be_bytes());
            buf.extend_from_slice(&count.to_be_bytes());
        }
        buf.extend_from_slice(&val4);
    }

    #[test]
    fn parses_camera_lens_and_exposure_from_tiff_subifd() {
        // Build little-endian TIFF with IFD0 (Make, Model, Orientation=6, ExifIFD)
        // and Exif Sub-IFD (ExposureTime=1/250, FNumber=28/10, ISO=400, Focal=35/1, Date, Lens)
        let mut t = Vec::new();
        t.extend_from_slice(b"II*\0");
        t.extend_from_slice(&8u32.to_le_bytes()); // IFD0 offset = 8

        let ifd0_entries = 4u16;
        let ifd0_size = 2 + (ifd0_entries as usize) * 12 + 4;
        let mut heap_off = 8 + ifd0_size;

        let make = b"SONY\0";
        let make_off = heap_off as u32;
        heap_off += make.len();
        let model = b"ILCE-7RM5\0";
        let model_off = heap_off as u32;
        heap_off += model.len();

        let exif_ifd_off = heap_off;
        let exif_entries = 6u16;
        let exif_size = 2 + (exif_entries as usize) * 12 + 4;
        let mut exif_heap = exif_ifd_off + exif_size;

        let exp_off = exif_heap as u32;
        exif_heap += 8;
        let fnum_off = exif_heap as u32;
        exif_heap += 8;
        let focal_off = exif_heap as u32;
        exif_heap += 8;
        let date = b"2026:12:20 14:30:05\0";
        let date_off = exif_heap as u32;
        exif_heap += date.len();
        let lens = b"FE 35mm F1.4 GM\0";
        let lens_off = exif_heap as u32;

        // Write IFD0
        t.extend_from_slice(&ifd0_entries.to_le_bytes());
        push_entry(&mut t, 0x010F, 2, make.len() as u32, make_off.to_le_bytes(), true);
        push_entry(&mut t, 0x0110, 2, model.len() as u32, model_off.to_le_bytes(), true);
        push_entry(&mut t, 0x0112, 3, 1, [6, 0, 0, 0], true);
        push_entry(&mut t, 0x8769, 4, 1, (exif_ifd_off as u32).to_le_bytes(), true);
        t.extend_from_slice(&0u32.to_le_bytes());
        t.extend_from_slice(make);
        t.extend_from_slice(model);

        // Write ExifIFD
        t.extend_from_slice(&exif_entries.to_le_bytes());
        push_entry(&mut t, 0x829A, 5, 1, exp_off.to_le_bytes(), true);
        push_entry(&mut t, 0x829D, 5, 1, fnum_off.to_le_bytes(), true);
        push_entry(&mut t, 0x8827, 3, 1, [400u16.to_le_bytes()[0], 400u16.to_le_bytes()[1], 0, 0], true);
        push_entry(&mut t, 0x9003, 2, date.len() as u32, date_off.to_le_bytes(), true);
        push_entry(&mut t, 0x920A, 5, 1, focal_off.to_le_bytes(), true);
        push_entry(&mut t, 0xA434, 2, lens.len() as u32, lens_off.to_le_bytes(), true);
        t.extend_from_slice(&0u32.to_le_bytes());
        t.extend_from_slice(&1u32.to_le_bytes());
        t.extend_from_slice(&250u32.to_le_bytes());
        t.extend_from_slice(&28u32.to_le_bytes());
        t.extend_from_slice(&10u32.to_le_bytes());
        t.extend_from_slice(&35u32.to_le_bytes());
        t.extend_from_slice(&1u32.to_le_bytes());
        t.extend_from_slice(date);
        t.extend_from_slice(lens);

        let info = parse_tiff_exif(&t).expect("parsed");
        assert_eq!(info.orientation, 6);
        assert_eq!(info.camera.as_deref(), Some("SONY ILCE-7RM5"));
        assert_eq!(info.lens.as_deref(), Some("FE 35mm F1.4 GM"));
        assert_eq!(info.shutter.as_deref(), Some("1/250s"));
        assert_eq!(info.aperture.as_deref(), Some("f/2.8"));
        assert_eq!(info.focal_length.as_deref(), Some("35mm"));
        assert_eq!(info.iso.as_deref(), Some("ISO 400"));
        assert_eq!(info.date_taken.as_deref(), Some("2026-12-20 14:30"));
        assert_eq!(info.hud_rows().len(), 4);
    }

    #[test]
    fn camera_name_avoids_duplicate_brand() {
        assert_eq!(
            format_camera(Some("Canon"), Some("Canon EOS R5")).as_deref(),
            Some("Canon EOS R5")
        );
        assert_eq!(
            format_camera(Some("Sony"), Some("ILCE-7RM5")).as_deref(),
            Some("Sony ILCE-7RM5")
        );
    }

    #[test]
    fn raw_sample_metadata_reads_without_decoding_sensor() {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/sample.arw");
        if !p.exists() {
            return;
        }
        let t0 = std::time::Instant::now();
        let info = read_exif_info(&p, true);
        let ms = t0.elapsed().as_millis();
        eprintln!("sample.arw exif ({ms}ms): {info:?}");
        assert!(info.camera.is_some());
    }

    #[test]
    fn exposure_formatters_handle_edge_values() {
        assert_eq!(format_shutter(0, 100), None);
        assert_eq!(format_shutter(1, 0), None);
        assert_eq!(format_shutter(1, 250).as_deref(), Some("1/250s"));
        assert_eq!(format_shutter(2, 1).as_deref(), Some("2s"));
        assert_eq!(format_shutter(5, 10).as_deref(), Some("0.5s"));
        assert_eq!(format_shutter(4, 10).as_deref(), Some("1/3s"));

        assert_eq!(format_aperture(28, 10).as_deref(), Some("f/2.8"));
        assert_eq!(format_aperture(40, 10).as_deref(), Some("f/4"));
        assert_eq!(format_focal(50, 1).as_deref(), Some("50mm"));
    }

    #[test]
    fn format_date_handles_multibyte_without_panic() {
        assert_eq!(
            format_date("2026:12:20 14:30:05").as_deref(),
            Some("2026-12-20 14:30")
        );
        // Multibyte char crossing byte index 16 used to panic on s[..16]
        assert_eq!(format_date("2026:12:20 14:3ü").as_deref(), Some("2026-12-20 14:3ü"));
        assert_eq!(format_date("2026:12:20 14:🚀extra").as_deref(), Some("2026-12-20 14:🚀e"));
        assert_eq!(format_date("   "), None);
    }
}
