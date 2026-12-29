use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW};

const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
const FFMPEG_FLAGS: u32 = CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS | CREATE_NEW_PROCESS_GROUP;

/// Конкретный режим декодирования, выбранный для текущего запуска FFmpeg.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderMode {
    /// Программный декодер с ограничением потоков: ~190 МБ вместо ~390 МБ на 1080p.
    SoftwareLowMem,
    /// Аппаратное декодирование `-hwaccel auto` с ограничением потоков фильтра.
    HardwareAuto,
}

impl RenderMode {
    pub fn label(self) -> &'static str {
        match self {
            RenderMode::SoftwareLowMem => "software (threads=2, filter_threads=1)",
            RenderMode::HardwareAuto => "hardware (-hwaccel auto, threads=2, filter_threads=1)",
        }
    }
}

/// Формат кадра, который FFmpeg пишет в pipe и который затем рисует GDI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    /// 32 бита: bgr0 (BGRA с нулевой альфой), максимум качества.
    Bgra32,
    /// 16 бит: rgb555le, нативно соответствует 16-битному BI_RGB GDI.
    Rgb555,
}

impl PixelFormat {
    pub fn from_bits(bits: u16) -> Self {
        if bits == 16 {
            Self::Rgb555
        } else {
            Self::Bgra32
        }
    }

    pub fn bits(self) -> u16 {
        match self {
            Self::Bgra32 => 32,
            Self::Rgb555 => 16,
        }
    }

    pub fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Bgra32 => 4,
            Self::Rgb555 => 2,
        }
    }

    fn ffmpeg_name(self) -> &'static str {
        match self {
            Self::Bgra32 => "bgr0",
            Self::Rgb555 => "rgb555le",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoProbe {
    pub codec: String,
    pub width: u32,
    pub height: u32,
}

impl VideoProbe {
    /// Гибридное правило: software только для лёгких кодеков до 1080p включительно.
    pub fn prefers_software_low_mem(&self) -> bool {
        let lightweight_codec = matches!(
            self.codec.as_str(),
            "h264" | "mpeg4" | "mpeg2video" | "vp8" | "mjpeg"
        );
        let max_pixels = 1920u64 * 1088;
        lightweight_codec && (self.width as u64).saturating_mul(self.height as u64) <= max_pixels
    }
}

#[derive(Clone, Debug)]
pub struct RenderSpec {
    pub ffmpeg: PathBuf,
    pub video: PathBuf,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub decoder: RenderMode,
    pub pixel_format: PixelFormat,
    pub log_path: PathBuf,
}

impl RenderSpec {
    fn frame_bytes(&self) -> usize {
        self.width as usize * self.height as usize * self.pixel_format.bytes_per_pixel()
    }

    fn filter(&self) -> String {
        format!(
            "scale={w}:{h}:force_original_aspect_ratio=increase:flags=fast_bilinear,crop={w}:{h},setsar=1,fps={fps},format={fmt}",
            w = self.width,
            h = self.height,
            fps = self.fps,
            fmt = self.pixel_format.ffmpeg_name()
        )
    }

    fn log_command(&self, mode: RenderMode) -> String {
        // Без -re: темп задаёт рендерер (1 кадр за период fps), а FFmpeg
        // блокируется на переполненном pipe. Это даёт мгновенное продолжение
        // после паузы без догоняющего ускорения по wall-clock.
        let mut parts: Vec<String> = vec![
            self.ffmpeg.to_string_lossy().into_owned(),
            "-stream_loop -1".into(),
        ];
        if mode == RenderMode::HardwareAuto {
            parts.push("-hwaccel auto".into());
        }
        parts.push("-filter_threads 1 -threads 2".into());
        parts.push(format!("-i \"{}\"", self.video.display()));
        parts.push(format!(
            "-an -sn -dn -vf \"{}\" -f rawvideo -pix_fmt {} pipe:1",
            self.filter(),
            self.pixel_format.ffmpeg_name()
        ));
        parts.join(" ")
    }
}

enum RunOutcome {
    Stopped,
    Exited,
}

/// Ищет рабочий FFmpeg: явный путь, переменная RLW_FFMPEG, файл рядом с exe, PATH.
pub fn resolve_ffmpeg(explicit: Option<&str>, exe_dir: &Path) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();

    if let Some(path) = explicit {
        candidates.push(PathBuf::from(path));
    }
    if let Some(path) = std::env::var_os("RLW_FFMPEG") {
        candidates.push(PathBuf::from(path));
    }
    candidates.push(exe_dir.join("ffmpeg.exe"));
    candidates.push(exe_dir.join("bin").join("ffmpeg.exe"));
    candidates.push(PathBuf::from("ffmpeg"));

    for candidate in candidates {
        let looks_like_path = candidate.components().count() > 1
            || candidate
                .extension()
                .map(|e| e.eq_ignore_ascii_case("exe"))
                .unwrap_or(false);
        if looks_like_path && !candidate.is_file() {
            continue;
        }

        let ok = Command::new(&candidate)
            .arg("-version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);

        if ok {
            return Some(candidate);
        }
    }

    None
}

/// Ищет ffprobe: переменная RLW_FFPROBE, сосед ffmpeg.exe, затем PATH.
pub fn resolve_ffprobe(ffmpeg: &Path) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();

    if let Some(path) = std::env::var_os("RLW_FFPROBE") {
        candidates.push(PathBuf::from(path));
    }

    let ffmpeg_is_path = ffmpeg.components().count() > 1
        || ffmpeg
            .extension()
            .map(|e| e.eq_ignore_ascii_case("exe"))
            .unwrap_or(false);
    if ffmpeg_is_path {
        if let Some(parent) = ffmpeg.parent() {
            if !parent.as_os_str().is_empty() {
                candidates.push(parent.join("ffprobe.exe"));
            }
        }
    }
    candidates.push(PathBuf::from("ffprobe"));

    // Не запускаем отдельный `ffprobe -version`: на Windows запуск консольного
    // процесса из GUI-приложения может занимать заметное время. Если кандидат
    // не запустится, probe_video() просто вернёт None.
    for candidate in candidates {
        let looks_like_path = candidate.components().count() > 1
            || candidate
                .extension()
                .map(|e| e.eq_ignore_ascii_case("exe"))
                .unwrap_or(false);
        if looks_like_path && !candidate.is_file() {
            continue;
        }
        return Some(candidate);
    }

    None
}

/// Читает кодек и разрешение первого видеопотока через ffprobe (CSV: codec,width,height).
pub fn probe_video(ffprobe: &Path, video: &Path) -> Option<VideoProbe> {
    let output = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name,width,height",
            "-of",
            "csv=p=0",
        ])
        .arg(video)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let first_line = text.lines().find(|line| !line.trim().is_empty())?;
    let mut parts = first_line.split(',');
    let codec = parts.next()?.trim().to_ascii_lowercase();
    let width: u32 = parts.next()?.trim().parse().ok()?;
    let height: u32 = parts.next()?.trim().parse().ok()?;
    if codec.is_empty() || width == 0 || height == 0 {
        return None;
    }

    Some(VideoProbe {
        codec,
        width,
        height,
    })
}

pub struct Player {
    ready_rx: Receiver<Vec<u8>>,
    recycle_tx: SyncSender<Vec<u8>>,
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    join: Option<JoinHandle<Result<(), String>>>,
    frame_bytes: usize,
    pixel_format: PixelFormat,
    frames: Arc<AtomicU64>,
}

impl Player {
    pub fn start(spec: RenderSpec) -> Result<Self, String> {
        let frame_bytes = spec.frame_bytes();
        if frame_bytes == 0 {
            return Err("Нулевой размер кадра".to_string());
        }
        let pixel_format = spec.pixel_format;

        let (ready_tx, ready_rx) = sync_channel::<Vec<u8>>(1);
        let (recycle_tx, recycle_rx) = sync_channel::<Vec<u8>>(2);
        let stop = Arc::new(AtomicBool::new(false));
        let child: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
        let frames = Arc::new(AtomicU64::new(0));

        let thread_stop = Arc::clone(&stop);
        let thread_child = Arc::clone(&child);
        let thread_frames = Arc::clone(&frames);

        let join = thread::Builder::new()
            .name("rlw-ffmpeg".to_string())
            .spawn(move || {
                let mut mode = spec.decoder;
                let mut software_retry_used = mode == RenderMode::SoftwareLowMem;

                loop {
                    if thread_stop.load(Ordering::Acquire) {
                        return Ok(());
                    }

                    let before = thread_frames.load(Ordering::Relaxed);
                    let result = run_once(
                        &spec,
                        mode,
                        &ready_tx,
                        &recycle_rx,
                        &thread_stop,
                        &thread_child,
                        &thread_frames,
                    );

                    match result {
                        Ok(RunOutcome::Stopped) => return Ok(()),
                        Ok(RunOutcome::Exited) => return Ok(()),
                        Err(err) => {
                            if thread_stop.load(Ordering::Acquire) {
                                return Ok(());
                            }

                            let after = thread_frames.load(Ordering::Relaxed);
                            if mode == RenderMode::HardwareAuto
                                && !software_retry_used
                                && after == before
                            {
                                // Некоторые драйверы/видео ломаются на -hwaccel auto:
                                // один раз пробуем программное декодирование.
                                software_retry_used = true;
                                mode = RenderMode::SoftwareLowMem;
                                let _ = append_note(
                                    &spec.log_path,
                                    "\n[rlw] hardware decode failed before first frame; retrying in software\n",
                                );
                                continue;
                            }

                            return Err(err);
                        }
                    }
                }
            })
            .map_err(|e| format!("Не удалось создать поток чтения FFmpeg: {e}"))?;

        Ok(Self {
            ready_rx,
            recycle_tx,
            stop,
            child,
            join: Some(join),
            frame_bytes,
            pixel_format,
            frames,
        })
    }

    pub fn pixel_format(&self) -> PixelFormat {
        self.pixel_format
    }

    pub fn poll_frame(&self) -> Option<Vec<u8>> {
        self.ready_rx.try_recv().ok()
    }

    pub fn recycle(&self, mut buf: Vec<u8>) {
        if buf.len() != self.frame_bytes {
            return;
        }
        buf.resize(self.frame_bytes, 0);
        let _ = self.recycle_tx.try_send(buf);
    }

    pub fn frames_delivered(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }

    pub fn is_finished(&self) -> bool {
        self.join.as_ref().map(|h| h.is_finished()).unwrap_or(true)
    }

    /// Забирает результат потока. Вызывать только после is_finished() == true
    /// либо после stop().
    pub fn finish(&mut self) -> Result<(), String> {
        match self.join.take() {
            Some(handle) => handle
                .join()
                .unwrap_or_else(|_| Err("Поток чтения FFmpeg аварийно завершился".to_string())),
            None => Ok(()),
        }
    }

    /// Останавливает FFmpeg и дожидается завершения потока чтения.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);

        if let Some(mut child) = self.child.lock().ok().and_then(|mut g| g.take()) {
            let _ = child.kill();
            let _ = child.wait();
        }

        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop();
    }
}

fn kill_managed(child_slot: &Mutex<Option<Child>>) {
    if let Ok(mut guard) = child_slot.lock() {
        if let Some(mut child) = guard.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_once(
    spec: &RenderSpec,
    mode: RenderMode,
    ready: &SyncSender<Vec<u8>>,
    recycle: &Receiver<Vec<u8>>,
    stop: &AtomicBool,
    child_slot: &Mutex<Option<Child>>,
    frames: &AtomicU64,
) -> Result<RunOutcome, String> {
    let stderr = match File::create(&spec.log_path) {
        Ok(file) => Stdio::from(file),
        Err(_) => Stdio::null(),
    };

    let mut command = Command::new(&spec.ffmpeg);
    command
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-nostdin")
        .arg("-nostats")
        .arg("-stream_loop")
        .arg("-1");

    if mode == RenderMode::HardwareAuto {
        command.arg("-hwaccel").arg("auto");
    }

    command
        .arg("-filter_threads")
        .arg("1")
        .arg("-threads")
        .arg("2")
        .arg("-i")
        .arg(&spec.video)
        .arg("-an")
        .arg("-sn")
        .arg("-dn")
        .arg("-vf")
        .arg(spec.filter())
        .arg("-f")
        .arg("rawvideo")
        .arg("-pix_fmt")
        .arg(spec.pixel_format.ffmpeg_name())
        .arg("pipe:1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(stderr)
        .creation_flags(FFMPEG_FLAGS);

    let _ = append_note(
        &spec.log_path,
        &format!("\n[rlw] {}\n", spec.log_command(mode)),
    );

    let mut child = command.spawn().map_err(|e| {
        format!(
            "Не удалось запустить FFmpeg ({}): {e}",
            spec.ffmpeg.display()
        )
    })?;

    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Не удалось открыть поток кадров FFmpeg".to_string());
    };

    if let Ok(mut guard) = child_slot.lock() {
        *guard = Some(child);
    } else {
        kill_managed(child_slot);
        return Err("Внутренняя ошибка: мьютекс процесса FFmpeg".to_string());
    }

    if stop.load(Ordering::Acquire) {
        kill_managed(child_slot);
        return Ok(RunOutcome::Stopped);
    }

    let frame_bytes = spec.frame_bytes();
    let mut delivered = 0u64;
    let mut read_error: Option<String> = None;

    loop {
        if stop.load(Ordering::Acquire) {
            kill_managed(child_slot);
            return Ok(RunOutcome::Stopped);
        }

        let mut buf = match recycle.try_recv() {
            Ok(buf) if buf.len() == frame_bytes => buf,
            _ => vec![0u8; frame_bytes],
        };

        if let Err(err) = stdout.read_exact(&mut buf) {
            // Закрытый pipe — это штатный конец вывода FFmpeg, а не ошибка чтения.
            if !matches!(
                err.kind(),
                std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::BrokenPipe
            ) {
                read_error = Some(err.to_string());
            }
            break;
        }

        if stop.load(Ordering::Acquire) {
            kill_managed(child_slot);
            return Ok(RunOutcome::Stopped);
        }

        delivered += 1;
        frames.fetch_add(1, Ordering::Relaxed);

        loop {
            if stop.load(Ordering::Acquire) {
                kill_managed(child_slot);
                return Ok(RunOutcome::Stopped);
            }

            match ready.try_send(buf) {
                Ok(()) => break,
                Err(TrySendError::Full(returned)) => {
                    buf = returned;
                    thread::sleep(Duration::from_millis(2));
                }
                Err(TrySendError::Disconnected(_)) => {
                    kill_managed(child_slot);
                    return Ok(RunOutcome::Stopped);
                }
            }
        }
    }

    drop(stdout);

    let status = {
        let mut guard = match child_slot.lock() {
            Ok(g) => g,
            Err(_) => return Err("Внутренняя ошибка: мьютекс процесса FFmpeg".to_string()),
        };

        let mut status = None;
        if let Some(child) = guard.as_mut() {
            if read_error.is_none() {
                // При штатном EOF даём процессу шанс завершиться самому.
                for _ in 0..30 {
                    match child.try_wait() {
                        Ok(Some(s)) => {
                            status = Some(s);
                            break;
                        }
                        Ok(None) => thread::sleep(Duration::from_millis(10)),
                        Err(_) => break,
                    }
                }
            }

            if status.is_none() {
                let _ = child.kill();
                status = child.wait().ok();
            }
        }
        guard.take();
        status
    };

    if stop.load(Ordering::Acquire) {
        return Ok(RunOutcome::Stopped);
    }

    if let Some(err) = read_error {
        return Err(format!("Ошибка чтения кадров FFmpeg: {err}"));
    }

    let code = status
        .and_then(|s| s.code())
        .map(|c| c.to_string())
        .unwrap_or_else(|| "нет кода".to_string());

    if delivered == 0 {
        let tail = log_tail(&spec.log_path, 500);
        return if tail.is_empty() {
            Err(format!("FFmpeg завершился без кадров (код {code})"))
        } else {
            Err(format!("FFmpeg завершился без кадров (код {code}): {tail}"))
        };
    }

    match status {
        Some(s) if s.success() => Ok(RunOutcome::Exited),
        _ => Err(format!(
            "FFmpeg аварийно завершился после {delivered} кадров (код {code})"
        )),
    }
}

fn append_note(path: &Path, text: &str) -> std::io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_spec() -> RenderSpec {
        RenderSpec {
            ffmpeg: PathBuf::from("ffmpeg"),
            video: PathBuf::from(r"C:\video\clip.mp4"),
            width: 1920,
            height: 1080,
            fps: 30,
            decoder: RenderMode::HardwareAuto,
            pixel_format: PixelFormat::Bgra32,
            log_path: std::env::temp_dir().join("rlw-test-ffmpeg.log"),
        }
    }

    #[test]
    fn frame_buffer_size_is_bgra() {
        assert_eq!(sample_spec().frame_bytes(), 1920 * 1080 * 4);
    }

    #[test]
    fn rgb555_halves_frame_size_and_changes_filter() {
        let mut spec = sample_spec();
        spec.pixel_format = PixelFormat::Rgb555;
        assert_eq!(spec.frame_bytes(), 1920 * 1080 * 2);
        assert!(spec.filter().ends_with("format=rgb555le"));
        assert!(spec
            .log_command(RenderMode::SoftwareLowMem)
            .contains("-pix_fmt rgb555le"));
        assert_eq!(PixelFormat::from_bits(16), PixelFormat::Rgb555);
        assert_eq!(PixelFormat::from_bits(32), PixelFormat::Bgra32);
    }

    #[test]
    fn filter_covers_target_and_caps_fps() {
        let filter = sample_spec().filter();
        assert_eq!(
            filter,
            "scale=1920:1080:force_original_aspect_ratio=increase:flags=fast_bilinear,crop=1920:1080,setsar=1,fps=30,format=bgr0"
        );
    }

    #[test]
    fn hybrid_policy_picks_software_for_1080p_h264() {
        let probe = VideoProbe {
            codec: "h264".into(),
            width: 1920,
            height: 1080,
        };
        assert!(probe.prefers_software_low_mem());

        let small_vp8 = VideoProbe {
            codec: "vp8".into(),
            width: 1280,
            height: 720,
        };
        assert!(small_vp8.prefers_software_low_mem());

        // Портретное 1080p по площади тоже считается лёгким.
        let portrait = VideoProbe {
            codec: "h264".into(),
            width: 1080,
            height: 1920,
        };
        assert!(portrait.prefers_software_low_mem());
    }

    #[test]
    fn hybrid_policy_picks_hardware_for_4k_or_heavy_codecs() {
        for probe in [
            VideoProbe {
                codec: "h264".into(),
                width: 3840,
                height: 2160,
            },
            VideoProbe {
                codec: "hevc".into(),
                width: 1920,
                height: 1080,
            },
            VideoProbe {
                codec: "av1".into(),
                width: 1280,
                height: 720,
            },
            VideoProbe {
                codec: "vp9".into(),
                width: 1920,
                height: 1080,
            },
        ] {
            assert!(!probe.prefers_software_low_mem());
        }
    }

    #[test]
    fn command_respects_render_mode() {
        let spec = sample_spec();
        let hw = spec.log_command(RenderMode::HardwareAuto);
        assert!(hw.contains("-hwaccel auto"));
        assert!(hw.contains("-filter_threads 1 -threads 2"));

        let sw = spec.log_command(RenderMode::SoftwareLowMem);
        assert!(!sw.contains("-hwaccel"));
        assert!(sw.contains("-filter_threads 1 -threads 2"));
    }

    #[test]
    fn log_tail_ignores_service_notes() {
        let path =
            std::env::temp_dir().join(format!("rlw-ffmpeg-log-test-{}.log", std::process::id()));
        fs::write(&path, "[rlw] cmd\nsome error\n\n").unwrap();
        assert_eq!(log_tail(&path, 500), "some error");
        let _ = fs::remove_file(path);
    }
}

fn log_tail(path: &Path, max_bytes: usize) -> String {
    let Ok(bytes) = fs::read(path) else {
        return String::new();
    };

    let text = String::from_utf8_lossy(&bytes);

    // Служебные строки [rlw] не являются ошибками FFmpeg.
    let cleaned: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("[rlw]"))
        .collect();
    let joined = cleaned.join(" | ");

    if joined.len() <= max_bytes {
        joined
    } else {
        let mut start = joined.len() - max_bytes;
        while !joined.is_char_boundary(start) {
            start += 1;
        }
        format!("…{}", &joined[start..])
    }
}
