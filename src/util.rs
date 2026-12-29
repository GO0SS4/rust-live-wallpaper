use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MB_TOPMOST,
};

pub const APP_NAME: &str = "Rust Live Wallpaper";
pub const APP_DIR: &str = "RustLiveWallpaper";

#[derive(Clone, Debug)]
pub struct AppPaths {
    pub config: PathBuf,
    pub ffmpeg_log: PathBuf,
    pub app_log: PathBuf,
}

impl AppPaths {
    pub fn discover() -> Self {
        let data_dir = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| PathBuf::from("."))
            .join(APP_DIR);

        let _ = fs::create_dir_all(&data_dir);

        Self {
            config: data_dir.join("config.json"),
            ffmpeg_log: data_dir.join("ffmpeg.log"),
            app_log: data_dir.join("wallpaper.log"),
        }
    }
}

/// UTF-16 строка с завершающим нулём для Win32 Wide API.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Копирует строку в фиксированный буфер Win32 с завершающим нулём.
pub fn set_wide_fixed(dst: &mut [u16], src: &str) {
    if dst.is_empty() {
        return;
    }

    let max = dst.len() - 1;
    let mut written = 0;
    for unit in src.encode_utf16() {
        if written >= max {
            break;
        }
        dst[written] = unit;
        written += 1;
    }
    dst[written] = 0;
}

/// Обрезает строку по границе символов, чтобы она поместилась в лимит UTF-16.
pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

pub fn log_line(paths: &AppPaths, message: impl AsRef<str>) {
    if let Ok(meta) = fs::metadata(&paths.app_log) {
        if meta.len() > 1_000_000 {
            let _ = fs::remove_file(&paths.app_log);
        }
    }

    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&paths.app_log)
    {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(file, "[{secs}] {}", message.as_ref());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_is_nul_terminated() {
        let w = wide("обои");
        assert_eq!(w.last(), Some(&0));
        assert_eq!(w.len(), 5);
    }

    #[test]
    fn fixed_buffer_truncates_and_terminates() {
        let mut buf = [1u16; 5];
        set_wide_fixed(&mut buf, "abcdef");
        assert_eq!(buf, [b'a' as u16, b'b' as u16, b'c' as u16, b'd' as u16, 0]);
    }

    #[test]
    fn truncate_respects_char_boundaries() {
        assert_eq!(truncate_chars("привет", 3), "пр…");
        assert_eq!(truncate_chars("abc", 10), "abc");
    }
}

pub fn message_box(owner: HWND, text: &str, title: &str, error: bool) {
    let text_w = wide(text);
    let title_w = wide(title);
    let style = MB_OK
        | MB_SETFOREGROUND
        | MB_TOPMOST
        | if error {
            MB_ICONERROR
        } else {
            MB_ICONINFORMATION
        };

    unsafe {
        MessageBoxW(owner, text_w.as_ptr(), title_w.as_ptr(), style);
    }
}
