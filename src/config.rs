use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Политика выбора декодера.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DecoderMode {
    /// До 1080p и лёгкие кодеки — программный декодер с ограничением потоков,
    /// выше 1080p / HEVC / AV1 / VP9 — аппаратный `-hwaccel auto`.
    Hybrid,
    /// Всегда `-hwaccel auto` (с откатом на программный при ошибке до первого кадра).
    Hardware,
    /// Всегда программный декодер `-threads 2 -filter_threads 1`.
    Software,
}

impl Default for DecoderMode {
    fn default() -> Self {
        Self::Hybrid
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Путь к видеофайлу.
    pub video: Option<String>,
    /// Верхний предел кадров в секунду.
    pub fps: u32,
    /// Политика декодирования: hybrid / hardware / software.
    pub decoder: DecoderMode,
    /// Разрядность цвета кадра: 32 (bgr0, максимум качества) или 16 (rgb555le, экономия памяти).
    pub color_bits: u16,
    /// Останавливать FFmpeg на паузе (0 МБ декодера) вместо тёплого удержания.
    pub free_decoder_on_pause: bool,
    /// Рисовать обои на всех мониторах одним полотном.
    pub all_monitors: bool,
    /// Явный путь к ffmpeg / ffmpeg.exe.
    pub ffmpeg: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            video: None,
            fps: 30,
            decoder: DecoderMode::Hybrid,
            color_bits: 32,
            free_decoder_on_pause: false,
            all_monitors: false,
            ffmpeg: None,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Self {
        let mut cfg: Config = fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        cfg.sanitize();
        cfg
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let json = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, json)?;
        fs::rename(&tmp, path)
    }

    pub fn sanitize(&mut self) {
        self.fps = self.fps.clamp(5, 60);
        self.color_bits = if self.color_bits == 16 { 16 } else { 32 };
        self.video = self.video.take().filter(|v| !v.trim().is_empty());
        self.ffmpeg = self.ffmpeg.take().filter(|v| !v.trim().is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_config_path(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "rlw-config-{tag}-{}-{nanos}.json",
            std::process::id()
        ))
    }

    #[test]
    fn sanitize_clamps_fps_and_drops_empty_paths() {
        let mut cfg = Config {
            video: Some("   ".into()),
            fps: 500,
            decoder: DecoderMode::Software,
            color_bits: 15,
            free_decoder_on_pause: true,
            all_monitors: true,
            ffmpeg: Some(String::new()),
        };
        cfg.sanitize();
        assert_eq!(cfg.fps, 60);
        assert_eq!(cfg.color_bits, 32);
        assert_eq!(cfg.video, None);
        assert_eq!(cfg.ffmpeg, None);

        cfg.fps = 1;
        cfg.sanitize();
        assert_eq!(cfg.fps, 5);
    }

    #[test]
    fn save_and_load_roundtrip() {
        let path = temp_config_path("roundtrip");
        let cfg = Config {
            video: Some(r"C:\videos\demo.mp4".into()),
            fps: 24,
            decoder: DecoderMode::Hardware,
            color_bits: 16,
            free_decoder_on_pause: true,
            all_monitors: true,
            ffmpeg: Some(r"C:\tools\ffmpeg.exe".into()),
        };
        cfg.save(&path).unwrap();
        assert_eq!(Config::load(&path), cfg);
        let serialized = fs::read_to_string(&path).unwrap();
        assert!(serialized.contains(r#""decoder": "hardware""#));
        assert!(serialized.contains(r#""color_bits": 16"#));
        assert!(serialized.contains(r#""free_decoder_on_pause": true"#));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn missing_fields_and_old_hwaccel_config_fall_back_to_hybrid() {
        let path = temp_config_path("partial");
        fs::write(&path, r#"{"fps": 25, "hwaccel": true}"#).unwrap();
        let cfg = Config::load(&path);
        assert_eq!(cfg.fps, 25);
        assert_eq!(cfg.video, None);
        assert_eq!(cfg.decoder, DecoderMode::Hybrid);
        assert_eq!(cfg.color_bits, 32);
        assert!(!cfg.free_decoder_on_pause);
        let _ = fs::remove_file(&path);

        let missing = temp_config_path("missing");
        assert_eq!(Config::load(&missing), Config::default());
    }
}
