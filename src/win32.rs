//! Native Windows OS helpers (zero new crates): Open/Save dialogs,
//! Recycle Bin delete (`SHFileOperationW`), and Reveal in Explorer.

use std::path::{Path, PathBuf};

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_zz(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0u16, 0u16]).collect()
}

fn from_wide_z(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

#[repr(C)]
struct OpenFileNameW {
    l_struct_size: u32,
    hwnd_owner: isize,
    h_instance: isize,
    lpstr_filter: *const u16,
    lpstr_custom_filter: *mut u16,
    n_max_cust_filter: u32,
    n_filter_index: u32,
    lpstr_file: *mut u16,
    n_max_file: u32,
    lpstr_file_title: *mut u16,
    n_max_file_title: u32,
    lpstr_initial_dir: *const u16,
    lpstr_title: *const u16,
    flags: u32,
    n_file_offset: u16,
    n_file_extension: u16,
    lpstr_def_ext: *const u16,
    l_cust_data: isize,
    lpfn_hook: isize,
    lp_template_name: *const u16,
    pv_reserved: *mut core::ffi::c_void,
    dw_reserved: u32,
    flags_ex: u32,
}

#[repr(C)]
struct ShFileOpStructW {
    hwnd: isize,
    w_func: u32,
    p_from: *const u16,
    p_to: *const u16,
    f_flags: u16,
    f_any_operations_aborted: i32,
    h_name_mappings: *mut core::ffi::c_void,
    lpsz_progress_title: *const u16,
}

#[link(name = "comdlg32")]
unsafe extern "system" {
    fn GetOpenFileNameW(lpofn: *mut OpenFileNameW) -> i32;
    fn GetSaveFileNameW(lpofn: *mut OpenFileNameW) -> i32;
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn SHFileOperationW(lp_file_op: *mut ShFileOpStructW) -> i32;
}

const OFN_OVERWRITEPROMPT: u32 = 0x0000_0002;
const OFN_NOCHANGEDIR: u32 = 0x0000_0008;
const OFN_PATHMUSTEXIST: u32 = 0x0000_0800;
const OFN_FILEMUSTEXIST: u32 = 0x0000_1000;
const OFN_EXPLORER: u32 = 0x0008_0000;

const FO_DELETE: u32 = 0x0003;
const FOF_SILENT: u16 = 0x0004;
const FOF_NOCONFIRMATION: u16 = 0x0010;
const FOF_ALLOWUNDO: u16 = 0x0040;
const FOF_WANTNUKEWARNING: u16 = 0x4000;

fn strip_extended_prefix(path: &Path) -> String {
    let s = path.to_string_lossy();
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

fn build_ofn(
    filter: &[u16],
    filter_index: u32,
    file_buf: &mut [u16],
    init_dir: Option<&Vec<u16>>,
    title: &[u16],
    def_ext: Option<&Vec<u16>>,
    flags: u32,
) -> OpenFileNameW {
    OpenFileNameW {
        l_struct_size: std::mem::size_of::<OpenFileNameW>() as u32,
        hwnd_owner: 0,
        h_instance: 0,
        lpstr_filter: filter.as_ptr(),
        lpstr_custom_filter: std::ptr::null_mut(),
        n_max_cust_filter: 0,
        n_filter_index: filter_index,
        lpstr_file: file_buf.as_mut_ptr(),
        n_max_file: file_buf.len() as u32,
        lpstr_file_title: std::ptr::null_mut(),
        n_max_file_title: 0,
        lpstr_initial_dir: init_dir.map_or(std::ptr::null(), |v| v.as_ptr()),
        lpstr_title: title.as_ptr(),
        flags,
        n_file_offset: 0,
        n_file_extension: 0,
        lpstr_def_ext: def_ext.map_or(std::ptr::null(), |v| v.as_ptr()),
        l_cust_data: 0,
        lpfn_hook: 0,
        lp_template_name: std::ptr::null(),
        pv_reserved: std::ptr::null_mut(),
        dw_reserved: 0,
        flags_ex: 0,
    }
}

pub fn open_file_dialog(initial_dir: Option<&Path>) -> Option<PathBuf> {
    let filter: Vec<u16> = "Images & RAW\0*.jpg;*.jpeg;*.jpe;*.jfif;*.png;*.webp;*.gif;*.bmp;*.tif;*.tiff;*.ico;*.tga;*.qoi;*.avif;*.arw;*.cr2;*.cr3;*.crw;*.nef;*.nrw;*.dng;*.raf;*.orf;*.rw2;*.srw;*.pef\0All Files\0*.*\0\0"
        .encode_utf16()
        .collect();
    let title = wide_z("Open Photo — picoSun2");
    let init_dir = initial_dir
        .filter(|d| d.is_dir())
        .map(|d| wide_z(&strip_extended_prefix(d)));
    let mut file_buf = vec![0u16; 32768];
    let mut ofn = build_ofn(
        &filter,
        1,
        &mut file_buf,
        init_dir.as_ref(),
        &title,
        None,
        OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
    );
    let ok = unsafe { GetOpenFileNameW(&mut ofn) };
    if ok != 0 {
        let s = from_wide_z(&file_buf);
        if !s.is_empty() {
            return Some(PathBuf::from(s));
        }
    }
    None
}

pub fn save_file_dialog(suggested: &Path) -> Option<PathBuf> {
    let filter: Vec<u16> = "JPEG (*.jpg)\0*.jpg;*.jpeg\0PNG (*.png)\0*.png\0WebP (*.webp)\0*.webp\0All Files\0*.*\0\0"
        .encode_utf16()
        .collect();
    let title = wide_z("Save Photo As — picoSun2");
    let def_ext = wide_z("jpg");
    let init_dir = suggested
        .parent()
        .filter(|d| d.is_dir())
        .map(|d| wide_z(&strip_extended_prefix(d)));
    let mut file_buf = vec![0u16; 32768];
    let fname: Vec<u16> = suggested
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .encode_utf16()
        .collect();
    let copy_len = fname.len().min(file_buf.len() - 1);
    file_buf[..copy_len].copy_from_slice(&fname[..copy_len]);

    let ext_lower = suggested
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    let filter_index = match ext_lower.as_str() {
        "png" => 2,
        "webp" => 3,
        _ => 1,
    };

    let mut ofn = build_ofn(
        &filter,
        filter_index,
        &mut file_buf,
        init_dir.as_ref(),
        &title,
        Some(&def_ext),
        OFN_EXPLORER | OFN_PATHMUSTEXIST | OFN_OVERWRITEPROMPT | OFN_NOCHANGEDIR,
    );
    let ok = unsafe { GetSaveFileNameW(&mut ofn) };
    if ok != 0 {
        let s = from_wide_z(&file_buf);
        if !s.is_empty() {
            return Some(PathBuf::from(s));
        }
    }
    None
}

pub fn move_to_recycle_bin(path: &Path) -> Result<(), String> {
    // SHFileOperationW fails on canonicalized `\\?\` extended-length paths;
    // FOF_WANTNUKEWARNING ensures Windows warns rather than silently nuking
    // on drives without a Recycle Bin.
    let cleaned = strip_extended_prefix(path);
    let from = wide_zz(&cleaned);
    let mut op = ShFileOpStructW {
        hwnd: 0,
        w_func: FO_DELETE,
        p_from: from.as_ptr(),
        p_to: std::ptr::null(),
        f_flags: FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_WANTNUKEWARNING,
        f_any_operations_aborted: 0,
        h_name_mappings: std::ptr::null_mut(),
        lpsz_progress_title: std::ptr::null(),
    };
    let rc = unsafe { SHFileOperationW(&mut op) };
    if rc != 0 || op.f_any_operations_aborted != 0 {
        return Err(format!("Recycle Bin error (code {rc})"));
    }
    Ok(())
}

pub fn explorer_select_arg(path: &Path) -> String {
    format!("/select,\"{}\"", strip_extended_prefix(path))
}

pub fn reveal_in_explorer(path: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("explorer.exe")
        .raw_arg(explorer_select_arg(path))
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Explorer failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win32_struct_sizes_match_win64_abi() {
        if cfg!(target_arch = "x86_64") {
            assert_eq!(std::mem::size_of::<OpenFileNameW>(), 152);
            assert_eq!(std::mem::size_of::<ShFileOpStructW>(), 56);
        }
    }

    #[test]
    fn wide_zz_ends_with_double_nul() {
        let v = wide_zz("C:\\a\\b.jpg");
        assert!(v.len() >= 3);
        assert_eq!(v[v.len() - 1], 0);
        assert_eq!(v[v.len() - 2], 0);
        assert_ne!(v[v.len() - 3], 0);
    }

    #[test]
    fn explorer_select_strips_extended_prefix_and_quotes_spaces() {
        let p = Path::new(r"\\?\Z:\My Photos\shot 01.jpg");
        assert_eq!(
            explorer_select_arg(p),
            r#"/select,"Z:\My Photos\shot 01.jpg""#
        );
    }

    #[test]
    fn recycle_bin_path_strips_extended_prefix() {
        let p = Path::new(r"\\?\Z:\My Photos\shot 01.jpg");
        assert_eq!(strip_extended_prefix(p), r"Z:\My Photos\shot 01.jpg");
    }
}
