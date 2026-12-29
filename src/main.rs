#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod config;
mod ffmpeg;
mod platform;
mod util;

use std::ffi::OsString;
use std::path::PathBuf;
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
use windows_sys::Win32::System::Threading::CreateMutexW;

use crate::config::{Config, DecoderMode};
use crate::util::{log_line, message_box, wide, AppPaths, APP_NAME};

const USAGE: &str = "\
Rust Live Wallpaper — лёгкие живые обои для Windows на видео.

Использование:
  rust-live-wallpaper.exe [параметры]

Параметры:
  --video <путь>       видеофайл (сохраняется в конфиг)
  --ffmpeg <путь>      путь к ffmpeg.exe (или команда из PATH)
  --fps <5..60>        предел кадров в секунду (по умолчанию 30)
  --color-bits <16|32> разрядность цвета: 32 — максимум качества, 16 — экономия памяти
  --hybrid             гибридный декодер (по умолчанию): software до 1080p для
                       H.264/MPEG-4/VP8/MJPEG, hardware для 4K/HEVC/AV1/VP9
  --sw                 всегда программный декодер (threads=2, filter_threads=1)
  --hwaccel            всегда аппаратный декодер (-hwaccel auto)
  --all-monitors       рисовать обои на всех мониторах одним полотном
  --primary-only       только основной монитор (по умолчанию)
  --autostart          тихий запуск из автозагрузки (без диалогов)
  --help               показать эту справку

Управление: правый клик по значку в трее.
Двойной клик по значку — пауза/продолжить.
";

#[derive(Default)]
struct Cli {
    video: Option<PathBuf>,
    ffmpeg: Option<String>,
    fps: Option<u32>,
    color_bits: Option<u16>,
    decoder: Option<DecoderMode>,
    all_monitors: Option<bool>,
    autostart: bool,
    help: bool,
}

fn parse_args() -> Result<Cli, String> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let mut cli = Cli::default();
    let mut i = 0usize;

    while i < args.len() {
        let arg = args[i].to_string_lossy().into_owned();
        i += 1;

        let next_value = |i: &mut usize, name: &str| -> Result<OsString, String> {
            if *i >= args.len() {
                return Err(format!("Для {name} не указано значение"));
            }
            let value = args[*i].clone();
            *i += 1;
            Ok(value)
        };

        match arg.as_str() {
            "--video" | "-v" => {
                let value = next_value(&mut i, "--video")?;
                let path = PathBuf::from(value);
                cli.video = Some(std::path::absolute(&path).unwrap_or(path));
            }
            "--ffmpeg" => {
                let value = next_value(&mut i, "--ffmpeg")?;
                cli.ffmpeg = Some(value.to_string_lossy().into_owned());
            }
            "--fps" => {
                let value = next_value(&mut i, "--fps")?;
                let text = value
                    .to_str()
                    .ok_or_else(|| "Некорректное значение --fps".to_string())?;
                let fps: u32 = text
                    .parse()
                    .map_err(|_| format!("Некорректное значение --fps: {text}"))?;
                if !(5..=60).contains(&fps) {
                    return Err("--fps должен быть в диапазоне 5..60".to_string());
                }
                cli.fps = Some(fps);
            }
            "--color-bits" => {
                let value = next_value(&mut i, "--color-bits")?;
                let text = value
                    .to_str()
                    .ok_or_else(|| "Некорректное значение --color-bits".to_string())?;
                let bits: u16 = match text {
                    "16" => 16,
                    "32" => 32,
                    _ => return Err("--color-bits должен быть 16 или 32".to_string()),
                };
                cli.color_bits = Some(bits);
            }
            "--sw" | "--no-hwaccel" => cli.decoder = Some(DecoderMode::Software),
            "--hwaccel" => cli.decoder = Some(DecoderMode::Hardware),
            "--hybrid" => cli.decoder = Some(DecoderMode::Hybrid),
            "--all-monitors" => cli.all_monitors = Some(true),
            "--primary-only" => cli.all_monitors = Some(false),
            "--autostart" => cli.autostart = true,
            "--help" | "-h" => cli.help = true,
            other => return Err(format!("Неизвестный аргумент: {other}")),
        }
    }

    Ok(cli)
}

fn run(paths: AppPaths) -> Result<(), String> {
    let cli = parse_args()?;

    if cli.help {
        message_box(ptr::null_mut(), USAGE, APP_NAME, false);
        return Ok(());
    }

    // Один экземпляр на пользовательскую сессию.
    let mutex_name = wide(r"Local\RustLiveWallpaper.SingleInstance");
    let mutex = unsafe { CreateMutexW(ptr::null(), 0, mutex_name.as_ptr()) };
    if mutex.is_null() {
        return Err(format!(
            "Не удалось создать объект единственного экземпляра (код {})",
            unsafe { GetLastError() }
        ));
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            CloseHandle(mutex);
        }
        if !cli.autostart {
            message_box(
                ptr::null_mut(),
                "Rust Live Wallpaper уже запущен.\nУправление — через значок в области уведомлений (трее).",
                APP_NAME,
                false,
            );
        }
        return Ok(());
    }

    let result = run_with_mutex(paths, cli);
    unsafe {
        CloseHandle(mutex);
    }
    result
}

fn run_with_mutex(paths: AppPaths, cli: Cli) -> Result<(), String> {
    let mut config = Config::load(&paths.config);
    let original = config.clone();

    if let Some(fps) = cli.fps {
        config.fps = fps;
    }
    if let Some(color_bits) = cli.color_bits {
        config.color_bits = color_bits;
    }
    if let Some(decoder) = cli.decoder {
        config.decoder = decoder;
    }
    if let Some(all_monitors) = cli.all_monitors {
        config.all_monitors = all_monitors;
    }
    if let Some(ffmpeg) = cli.ffmpeg {
        config.ffmpeg = Some(ffmpeg);
    }
    if let Some(video) = cli.video {
        config.video = Some(video.to_string_lossy().into_owned());
    }
    config.sanitize();

    if config != original {
        if let Err(err) = config.save(&paths.config) {
            log_line(&paths, format!("config save error: {err}"));
        }
    }

    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    let ffmpeg_exe = ffmpeg::resolve_ffmpeg(config.ffmpeg.as_deref(), &exe_dir);

    // Если автозагрузка включена, обновляем путь к exe (актуально после переноса программы).
    if platform::autostart_enabled() {
        if let Err(err) = platform::set_autostart(true) {
            log_line(&paths, format!("autostart path refresh error: {err}"));
        }
    }

    let app = app::App::new(config, paths, ffmpeg_exe, cli.autostart);
    app::run(app)
}

fn main() {
    platform::enable_dpi_awareness();
    let paths = AppPaths::discover();

    if let Err(err) = run(paths.clone()) {
        log_line(&paths, format!("fatal: {err}"));
        message_box(
            ptr::null_mut(),
            &format!("Не удалось запустить {APP_NAME}:\n\n{err}"),
            APP_NAME,
            true,
        );
    }
}
