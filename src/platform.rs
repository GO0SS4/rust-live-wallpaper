use std::ffi::{c_void, OsString};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::ptr;

use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, RECT};
use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegGetValueW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ, RRF_RT_REG_SZ,
};
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_HIDEREADONLY, OFN_NOCHANGEDIR,
    OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::Shell::{
    SHQueryUserNotificationState, QUERY_USER_NOTIFICATION_STATE, QUNS_NOT_PRESENT,
    QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowExW, FindWindowW, GetClassNameW, GetLayeredWindowAttributes,
    GetSystemMetrics, GetWindowLongPtrW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId,
    IsIconic, IsWindowVisible, SendMessageTimeoutW, SetProcessDPIAware, GWL_EXSTYLE, LWA_ALPHA,
    SMTO_NORMAL, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WS_EX_LAYERED,
};

use crate::util::wide;

const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "RustLiveWallpaper";

/// Допустимый незакрытый остаток площади: 0.5% (например, 1–2 пикселя рамки).
const COVERAGE_THRESHOLD_PER_MILLE: i64 = 995;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

#[derive(Clone, Debug)]
pub struct DesktopStatus {
    pub covered: bool,
    pub reason: String,
}

pub fn enable_dpi_awareness() {
    unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) == 0 {
            SetProcessDPIAware();
        }
    }
}

pub fn compute_target(all_monitors: bool) -> Option<Target> {
    unsafe {
        if all_monitors {
            let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
            if w > 0 && h > 0 {
                return Some(Target { x, y, w, h });
            }
        }

        let w = GetSystemMetrics(SM_CXSCREEN);
        let h = GetSystemMetrics(SM_CYSCREEN);
        if w > 0 && h > 0 {
            Some(Target { x: 0, y: 0, w, h })
        } else {
            None
        }
    }
}

/// Превращает окно рабочего стола в отдельный WorkerW и возвращает окно,
/// в которое нужно встроить обои (WorkerW позади значков либо сам Progman).
pub fn find_workerw() -> Option<HWND> {
    unsafe {
        let progman_class = wide("Progman");
        let progman = FindWindowW(progman_class.as_ptr(), ptr::null());
        if progman.is_null() {
            return None;
        }

        // Просим Explorer создать слой WorkerW, отделённый от значков.
        // lParam = 1 обязателен на Windows 10 22H2 / Windows 11.
        let mut result: usize = 0;
        let _ = SendMessageTimeoutW(progman, 0x052C, 0x0D, 1, SMTO_NORMAL, 1000, &mut result);
        let _ = SendMessageTimeoutW(progman, 0x052C, 0x0D, 0, SMTO_NORMAL, 1000, &mut result);

        let mut worker: HWND = ptr::null_mut();
        let _ = EnumWindows(Some(enum_worker_proc), &mut worker as *mut HWND as LPARAM);

        if !worker.is_null() {
            Some(worker)
        } else {
            // Фолбэк: дочернее окно в самом Progman, в самом низу z-порядка.
            Some(progman)
        }
    }
}

unsafe extern "system" fn enum_worker_proc(top: HWND, lparam: LPARAM) -> BOOL {
    let defview_class = wide("SHELLDLL_DefView");
    let defview = FindWindowExW(top, ptr::null_mut(), defview_class.as_ptr(), ptr::null());
    if !defview.is_null() {
        let worker_class = wide("WorkerW");
        let worker = FindWindowExW(ptr::null_mut(), top, worker_class.as_ptr(), ptr::null());
        if !worker.is_null() {
            *(lparam as *mut HWND) = worker;
            return 0;
        }
    }
    1
}

struct OcclusionCtx {
    parent: HWND,
    tray: HWND,
    render: Option<HWND>,
    own_pid: u32,
    target: RECT,
    rects: Vec<RECT>,
    first_label: Option<String>,
}

fn target_rect(target: Target) -> RECT {
    RECT {
        left: target.x,
        top: target.y,
        right: target.x.saturating_add(target.w),
        bottom: target.y.saturating_add(target.h),
    }
}

fn intersect_rect(a: RECT, b: RECT) -> Option<RECT> {
    let out = RECT {
        left: a.left.max(b.left),
        top: a.top.max(b.top),
        right: a.right.min(b.right),
        bottom: a.bottom.min(b.bottom),
    };
    if out.right > out.left && out.bottom > out.top {
        Some(out)
    } else {
        None
    }
}

fn rect_area(rect: RECT) -> i64 {
    let w = (rect.right - rect.left).max(0) as i64;
    let h = (rect.bottom - rect.top).max(0) as i64;
    w * h
}

/// Проверяет, закрывают ли перечисленные прямоугольники (в координатах экрана)
/// целевую область хотя бы на 99.5%. Используется разбиение по координатам границ.
fn coverage_complete(target: RECT, occluders: &[RECT]) -> bool {
    let total = rect_area(target);
    if total <= 0 {
        return false;
    }

    let clipped: Vec<RECT> = occluders
        .iter()
        .filter_map(|rect| intersect_rect(*rect, target))
        .collect();
    if clipped.is_empty() {
        return false;
    }

    let mut xs = Vec::with_capacity(clipped.len() * 2 + 2);
    let mut ys = Vec::with_capacity(clipped.len() * 2 + 2);
    xs.push(target.left);
    xs.push(target.right);
    ys.push(target.top);
    ys.push(target.bottom);

    for rect in &clipped {
        xs.push(rect.left);
        xs.push(rect.right);
        ys.push(rect.top);
        ys.push(rect.bottom);
    }
    xs.sort_unstable();
    xs.dedup();
    ys.sort_unstable();
    ys.dedup();

    let mut covered = 0i64;
    for xi in 0..xs.len().saturating_sub(1) {
        for yi in 0..ys.len().saturating_sub(1) {
            let cell = RECT {
                left: xs[xi],
                top: ys[yi],
                right: xs[xi + 1],
                bottom: ys[yi + 1],
            };
            let cell_covered = clipped.iter().any(|rect| {
                cell.left >= rect.left
                    && cell.right <= rect.right
                    && cell.top >= rect.top
                    && cell.bottom <= rect.bottom
            });
            if cell_covered {
                covered += rect_area(cell);
            }
        }
    }

    covered.saturating_mul(1000) >= total.saturating_mul(COVERAGE_THRESHOLD_PER_MILLE)
}

fn is_shell_class(class_name: &str) -> bool {
    matches!(
        class_name,
        "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
    )
}

unsafe fn window_class(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let len = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
    if len > 0 {
        String::from_utf16_lossy(&buf[..len as usize])
    } else {
        String::new()
    }
}

unsafe fn window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 160];
    let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
    if len > 0 {
        String::from_utf16_lossy(&buf[..len as usize])
    } else {
        String::new()
    }
}

unsafe fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let hr = DwmGetWindowAttribute(
        hwnd,
        DWMWA_CLOAKED as u32,
        &mut cloaked as *mut u32 as *mut c_void,
        size_of::<u32>() as u32,
    );
    hr >= 0 && cloaked != 0
}

unsafe fn is_transparent_layered(hwnd: HWND) -> bool {
    let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
    if ex_style & WS_EX_LAYERED == 0 {
        return false;
    }

    let mut key: u32 = 0;
    let mut alpha: u8 = 0;
    let mut flags: u32 = 0;
    if GetLayeredWindowAttributes(hwnd, &mut key, &mut alpha, &mut flags) == 0 {
        return false;
    }

    // Полупрозрачные оверлеи (виджеты, затемнение, HUD) не должны ставить видео на паузу.
    flags & LWA_ALPHA != 0 && alpha < 160
}

unsafe extern "system" fn enum_occluders_proc(top: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam as *mut OcclusionCtx);

    // Всё, что ниже фонового WorkerW/Progman, рабочий стол уже не перекрывает.
    if top == ctx.parent {
        return 0;
    }

    if top == ctx.tray || Some(top) == ctx.render {
        return 1;
    }

    let mut pid: u32 = 0;
    GetWindowThreadProcessId(top, &mut pid);
    if pid == ctx.own_pid {
        return 1;
    }

    if IsWindowVisible(top) == 0 || IsIconic(top) != 0 {
        return 1;
    }

    // Win+D, свёрнутые UWP-приложения, окна других виртуальных рабочих столов.
    if is_cloaked(top) {
        return 1;
    }

    let class_name = window_class(top);
    if is_shell_class(&class_name) {
        return 1;
    }

    if is_transparent_layered(top) {
        return 1;
    }

    let mut rect: RECT = zeroed();
    if GetWindowRect(top, &mut rect) == 0 {
        return 1;
    }
    let Some(clipped) = intersect_rect(rect, ctx.target) else {
        return 1;
    };

    if ctx.first_label.is_none() {
        let title = window_title(top);
        let label = if title.is_empty() {
            class_name
        } else {
            format!("{class_name} «{title}»")
        };
        ctx.first_label = Some(label);
    }
    ctx.rects.push(clipped);
    1
}

/// Продвинутое определение видимости рабочего стола.
///
/// В отличие от старой проверки по foreground-окну:
/// - окна, скрытые Win+D / DWM cloaking, не считаются перекрытием;
/// - свёрнутые, невидимые, полупрозрачные окна и окна оболочки игнорируются;
/// - учитывается суммарное покрытие целевой области всеми окнами выше WorkerW;
/// - эксклюзивный D3D-fullscreen, презентация и заблокированный экран ловятся через
///   SHQueryUserNotificationState и WTS.
pub fn desktop_status(
    parent: HWND,
    tray_hwnd: HWND,
    render_hwnd: Option<HWND>,
    target: Target,
) -> DesktopStatus {
    unsafe {
        let mut quns: QUERY_USER_NOTIFICATION_STATE = 0;
        let quns_ok = SHQueryUserNotificationState(&mut quns) >= 0;

        if quns_ok
            && matches!(
                quns,
                QUNS_NOT_PRESENT | QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE
            )
        {
            return DesktopStatus {
                covered: true,
                reason: format!("shell state QUNS={quns} (fullscreen/presentation/locked)"),
            };
        }

        let mut ctx = OcclusionCtx {
            parent,
            tray: tray_hwnd,
            render: render_hwnd,
            own_pid: GetCurrentProcessId(),
            target: target_rect(target),
            rects: Vec::new(),
            first_label: None,
        };

        let _ = EnumWindows(
            Some(enum_occluders_proc),
            &mut ctx as *mut OcclusionCtx as LPARAM,
        );

        if coverage_complete(ctx.target, &ctx.rects) {
            let label = ctx
                .first_label
                .unwrap_or_else(|| "неизвестное окно".to_string());
            return DesktopStatus {
                covered: true,
                reason: format!(
                    "fully occluded by {label} (+{} windows, quns={quns})",
                    ctx.rects.len().saturating_sub(1)
                ),
            };
        }

        DesktopStatus {
            covered: false,
            reason: format!(
                "desktop visible (quns={quns}, occluders above desktop={})",
                ctx.rects.len()
            ),
        }
    }
}

pub fn open_file_dialog(owner: HWND) -> Option<PathBuf> {
    unsafe {
        let filter = dialog_filter();
        let title = wide("Выберите видео для живых обоев");
        let mut file_buf = vec![0u16; 32768];

        let mut ofn: OPENFILENAMEW = zeroed();
        ofn.lStructSize = size_of::<OPENFILENAMEW>() as u32;
        ofn.hwndOwner = owner;
        ofn.lpstrFilter = filter.as_ptr();
        ofn.nFilterIndex = 1;
        ofn.lpstrFile = file_buf.as_mut_ptr();
        ofn.nMaxFile = file_buf.len() as u32;
        ofn.lpstrTitle = title.as_ptr();
        ofn.Flags = OFN_EXPLORER
            | OFN_FILEMUSTEXIST
            | OFN_PATHMUSTEXIST
            | OFN_NOCHANGEDIR
            | OFN_HIDEREADONLY;

        if GetOpenFileNameW(&mut ofn) == 0 {
            return None;
        }

        let len = file_buf.iter().position(|&c| c == 0).unwrap_or(0);
        if len == 0 {
            return None;
        }

        Some(PathBuf::from(OsString::from_wide(&file_buf[..len])))
    }
}

fn dialog_filter() -> Vec<u16> {
    let mut out = Vec::new();
    let entries = [
        "Видеофайлы",
        "*.mp4;*.mkv;*.avi;*.mov;*.webm;*.wmv;*.m4v;*.flv;*.ts;*.mts;*.m2ts;*.mpg;*.mpeg;*.3gp;*.ogv;*.vob;*.asf;*.rm;*.rmvb",
        "Все файлы",
        "*.*",
    ];
    for entry in entries {
        out.extend(entry.encode_utf16());
        out.push(0);
    }
    out.push(0);
    out
}

pub fn autostart_enabled() -> bool {
    let subkey = wide(RUN_SUBKEY);
    let value = wide(RUN_VALUE);
    let mut data = [0u16; 2048];
    let mut size = (data.len() * size_of::<u16>()) as u32;

    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            ptr::null_mut(),
            data.as_mut_ptr() as *mut c_void,
            &mut size,
        )
    };
    status == 0
}

pub fn set_autostart(enabled: bool) -> Result<(), String> {
    let subkey = wide(RUN_SUBKEY);
    let value = wide(RUN_VALUE);

    if !enabled {
        return unsafe {
            let mut key: HKEY = ptr::null_mut();
            let status = RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                ptr::null(),
                0,
                KEY_SET_VALUE,
                ptr::null(),
                &mut key,
                ptr::null_mut(),
            );
            if status != 0 {
                return Err(format!(
                    "Не удалось открыть раздел автозагрузки (код {status})"
                ));
            }
            let _ = RegDeleteValueW(key, value.as_ptr());
            RegCloseKey(key);
            Ok(())
        };
    }

    let exe = std::env::current_exe()
        .map_err(|e| format!("Не удалось определить путь к программе: {e}"))?;
    let command = format!("\"{}\" --autostart", exe.display());
    let command_w = wide(&command);

    unsafe {
        let mut key: HKEY = ptr::null_mut();
        let status = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            ptr::null(),
            0,
            KEY_SET_VALUE,
            ptr::null(),
            &mut key,
            ptr::null_mut(),
        );
        if status != 0 {
            return Err(format!(
                "Не удалось открыть раздел автозагрузки (код {status})"
            ));
        }

        let bytes = command_w.len() * size_of::<u16>();
        let status = RegSetValueExW(
            key,
            value.as_ptr(),
            0,
            REG_SZ,
            command_w.as_ptr() as *const u8,
            bytes as u32,
        );
        RegCloseKey(key);

        if status != 0 {
            Err(format!("Не удалось записать автозагрузку (код {status})"))
        } else {
            Ok(())
        }
    }
}

/// Позиционирует дочернее окно обоев внутри родителя (WorkerW/Progman)
/// в координатах экрана из Target.
pub fn position_child_window(child: HWND, parent: HWND, target: Target) {
    unsafe {
        let mut origin = POINT { x: 0, y: 0 };
        ClientToScreen(parent, &mut origin);
        let _ = windows_sys::Win32::UI::WindowsAndMessaging::SetWindowPos(
            child,
            1isize as HWND, // HWND_BOTTOM
            target.x - origin.x,
            target.y - origin.y,
            target.w,
            target.h,
            windows_sys::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE
                | windows_sys::Win32::UI::WindowsAndMessaging::SWP_FRAMECHANGED,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn full_single_window_covers_target() {
        let target = r(0, 0, 1920, 1080);
        assert!(coverage_complete(target, &[r(0, 0, 1920, 1080)]));
        // Окно с невидимой рамкой за пределами экрана.
        assert!(coverage_complete(target, &[r(-8, -8, 1928, 1088)]));
    }

    #[test]
    fn tiled_windows_cover_target() {
        let target = r(0, 0, 100, 100);
        assert!(coverage_complete(
            target,
            &[r(0, 0, 50, 100), r(50, 0, 100, 100)]
        ));
        assert!(coverage_complete(
            target,
            &[r(0, 0, 100, 50), r(0, 50, 100, 100)]
        ));
    }

    #[test]
    fn one_visible_window_keeps_wallpaper_running() {
        let target = r(0, 0, 1920, 1080);
        assert!(!coverage_complete(target, &[r(100, 100, 900, 700)]));
        assert!(!coverage_complete(target, &[]));
    }

    #[test]
    fn small_gap_threshold_is_respected() {
        let target = r(0, 0, 1000, 1000);
        // 99.5% площади — считаем перекрытым (щель 5 px).
        assert!(coverage_complete(target, &[r(0, 0, 1000, 995)]));
        // 99.4% — обои ещё видны, не ставим паузу.
        assert!(!coverage_complete(target, &[r(0, 0, 1000, 994)]));
    }

    #[test]
    fn offscreen_or_non_intersecting_windows_are_ignored() {
        let target = r(0, 0, 100, 100);
        assert!(!coverage_complete(
            target,
            &[r(200, 0, 300, 100), r(100, 0, 150, 100)]
        ));
    }
}
