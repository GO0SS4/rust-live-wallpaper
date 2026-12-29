use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, InvalidateRect, SetStretchBltMode, StretchDIBits, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, COLORONCOLOR, DIB_RGB_COLORS, SRCCOPY,
};
use windows_sys::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::RemoteDesktop::{
    WTSRegisterSessionNotification, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
};
use windows_sys::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_NOSOUND, NIIF_WARNING,
    NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetClientRect, GetCursorPos, GetMessageW, GetParent, GetWindowLongPtrW,
    IsWindow, KillTimer, LoadIconW, PostMessageW, PostQuitMessage, RegisterClassExW,
    RegisterWindowMessageW, SetForegroundWindow, SetParent, SetTimer, SetWindowLongPtrW,
    SetWindowPos, TrackPopupMenu, TranslateMessage, EVENT_OBJECT_CLOAKED, EVENT_OBJECT_HIDE,
    EVENT_OBJECT_SHOW, EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND,
    EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_SWITCHEND, GWLP_USERDATA, GWL_STYLE, IDI_APPLICATION,
    MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, MSG, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE,
    WM_ENDSESSION, WM_ERASEBKGND, WM_LBUTTONDBLCLK, WM_NCCREATE, WM_NULL, WM_PAINT,
    WM_QUERYENDSESSION, WM_RBUTTONUP, WM_TIMER, WM_WTSSESSION_CHANGE, WNDCLASSEXW, WS_CHILD,
    WS_CLIPSIBLINGS, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_OVERLAPPED, WS_POPUP, WTS_SESSION_LOCK,
    WTS_SESSION_UNLOCK,
};

use crate::config::{Config, DecoderMode};
use crate::ffmpeg::{self, PixelFormat, Player, RenderMode, RenderSpec, VideoProbe};
use crate::platform::{self, DesktopStatus, Target};
use crate::util::{
    log_line, message_box, set_wide_fixed, truncate_chars, wide, AppPaths, APP_NAME,
};

const CLASS_TRAY: &str = "RustLiveWallpaperTray";
const CLASS_RENDER: &str = "RustLiveWallpaperRender";
const TIMER_ID: usize = 1;
const RECHECK_TIMER_ID: usize = 2;
const TRAY_ICON_ID: u32 = 1;

/// Активный таймер: 2 мс при разрешении системного таймера 1 мс.
const ACTIVE_TIMER_MS: u32 = 2;
/// В простое/паузе просыпаемся 4 раза в секунду.
const IDLE_TIMER_MS: u32 = 250;
/// Задержка коалесценции событий WinEvent (Win+D, сворачивание, смена фокуса).
const RECHECK_DEBOUNCE_MS: u32 = 120;
/// Сколько секунд держать остановленный FFmpeg в памяти для мгновенного продолжения.
const PAUSE_GRACE: Duration = Duration::from_secs(30);

const WM_TRAYICON: u32 = WM_APP + 1;
const WM_APP_OPEN_DIALOG: u32 = WM_APP + 2;
const WM_APP_RECHECK: u32 = WM_APP + 3;

/// HWND служебного окна для WinEvent-хуков (обновляется при старте/остановке).
static RECHECK_HWND: AtomicIsize = AtomicIsize::new(0);

const CMD_TOGGLE_PAUSE: u32 = 1;
const CMD_RESTART: u32 = 2;
const CMD_CHOOSE_VIDEO: u32 = 3;
const CMD_AUTOSTART: u32 = 4;
const CMD_EXIT: u32 = 5;
const CMD_FREE_ON_PAUSE: u32 = 6;
/// ID пунктов подменю «Частота кадров»: CMD_FPS_BASE + fps.
const CMD_FPS_BASE: u32 = 100;
/// ID пунктов подменю «Разрядность цвета»: CMD_COLOR_BASE + bits (16/32).
const CMD_COLOR_BASE: u32 = 200;
const FPS_CHOICES: [u32; 6] = [15, 24, 25, 30, 50, 60];

struct Frame {
    data: Vec<u8>,
    width: i32,
    height: i32,
    bits_per_pixel: u16,
}

/// Следующий срок выдачи кадра. При отставании (занятый UI, диалог) пропущенные
/// слоты отбрасываются, но видео не ускоряется ради догона.
fn next_frame_deadline(due: Instant, now: Instant, period: Duration) -> Instant {
    let mut next = due + period;
    if next <= now {
        let period_nanos = period.as_nanos().max(1);
        let behind_nanos = (now - next).as_nanos();
        let skip = (behind_nanos / period_nanos + 1).min(u32::MAX as u128) as u32;
        next += period.saturating_mul(skip);
    }
    next
}

pub struct App {
    paths: AppPaths,
    config: Config,
    ffmpeg_exe: Option<PathBuf>,
    /// Кэш ffprobe для текущего файла: путь -> кодек/разрешение (None = не удалось).
    video_probe: Option<(PathBuf, Option<VideoProbe>)>,
    /// Последняя залогированная политика декодера (путь, режим).
    last_decoder_log: Option<(PathBuf, RenderMode)>,
    autostart_launch: bool,

    hwnd_tray: HWND,
    hwnd_render: Option<HWND>,
    workerw: Option<HWND>,
    target: Option<Target>,
    tray_icon: windows_sys::Win32::UI::WindowsAndMessaging::HICON,
    tray_added: bool,
    tray_retry_at: Instant,
    taskbar_created_msg: u32,
    current_timer_ms: u32,
    frame_period: Duration,
    event_hooks: Vec<HWINEVENTHOOK>,

    player: Option<Player>,
    displayed: Option<Frame>,
    next_frame_due: Option<Instant>,
    paused_at: Option<Instant>,
    prewarm_pending: bool,
    /// Текущий FFmpeg запущен только для предпрогрева на паузе и ещё не отдавал кадры в рендер.
    prewarm_only: bool,
    resume_started_at: Option<Instant>,
    resume_warm: bool,

    user_paused: bool,
    auto_paused: bool,
    auto_covered: bool,
    session_locked: bool,
    exiting: bool,
    render_shown: bool,
    desktop_reason: String,

    next_visibility_check: Instant,
    next_geometry_check: Instant,
    next_rebuild_at: Option<Instant>,
    rebuild_delay_ms: u64,
    next_restart_at: Option<Instant>,
    consecutive_failures: u32,
    last_notified_error: Option<String>,
    next_ffmpeg_resolve_at: Instant,
    first_frame_logged: bool,
}

impl App {
    pub fn new(
        config: Config,
        paths: AppPaths,
        ffmpeg_exe: Option<PathBuf>,
        autostart_launch: bool,
    ) -> Self {
        let now = Instant::now();
        let fps = config.fps.max(1) as u64;
        let frame_period = Duration::from_nanos(1_000_000_000 / fps);

        Self {
            paths,
            config,
            ffmpeg_exe,
            video_probe: None,
            last_decoder_log: None,
            autostart_launch,
            hwnd_tray: ptr::null_mut(),
            hwnd_render: None,
            workerw: None,
            target: None,
            tray_icon: ptr::null_mut(),
            tray_added: false,
            tray_retry_at: now,
            taskbar_created_msg: 0,
            // Пока плеер не запущен, просыпаемся редко (фон/пауза).
            current_timer_ms: IDLE_TIMER_MS,
            frame_period,
            event_hooks: Vec::new(),
            player: None,
            displayed: None,
            next_frame_due: None,
            paused_at: None,
            prewarm_pending: false,
            prewarm_only: false,
            resume_started_at: None,
            resume_warm: false,
            user_paused: false,
            auto_paused: false,
            auto_covered: false,
            session_locked: false,
            exiting: false,
            render_shown: false,
            desktop_reason: "not checked yet".to_string(),
            next_visibility_check: now,
            next_geometry_check: now,
            next_rebuild_at: None,
            rebuild_delay_ms: 500,
            next_restart_at: None,
            consecutive_failures: 0,
            last_notified_error: None,
            next_ffmpeg_resolve_at: now,
            first_frame_logged: false,
        }
    }

    fn start(&mut self) -> Result<(), String> {
        let hinst = unsafe { GetModuleHandleW(ptr::null()) };
        if hinst.is_null() {
            return Err("Не удалось получить HINSTANCE программы".to_string());
        }

        self.tray_icon = unsafe { LoadIconW(ptr::null_mut(), IDI_APPLICATION) };
        register_window_classes(hinst)?;

        let class_w = wide(CLASS_TRAY);
        let title_w = wide(APP_NAME);
        let self_ptr = ptr::from_mut(self).cast::<c_void>();
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class_w.as_ptr(),
                title_w.as_ptr(),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                hinst,
                self_ptr,
            )
        };
        if hwnd.is_null() {
            return Err(format!(
                "Не удалось создать служебное окно (код {})",
                unsafe { GetLastError() }
            ));
        }
        self.hwnd_tray = hwnd;

        // WinEvent-хуки: мгновенная реакция на Win+D, сворачивание/разворачивание,
        // смену foreground-окна и DWM-cloaking (Show Desktop, виртуальные столы).
        RECHECK_HWND.store(hwnd as isize, Ordering::Release);
        self.install_desktop_hooks();

        let taskbar_msg = wide("TaskbarCreated");
        self.taskbar_created_msg = unsafe { RegisterWindowMessageW(taskbar_msg.as_ptr()) };

        self.add_tray();
        unsafe {
            SetTimer(hwnd, TIMER_ID, self.current_timer_ms, None);
        }

        if !self.create_render_window() {
            log_line(&self.paths, "Окно обоев пока не создано; повторю попытку");
        }

        let missing = self
            .config
            .video
            .as_ref()
            .map(|v| !Path::new(v).is_file())
            .unwrap_or(false);

        if self.config.video.is_none() {
            self.update_tooltip();
            if !self.autostart_launch {
                unsafe {
                    PostMessageW(self.hwnd_tray, WM_APP_OPEN_DIALOG, 0, 0);
                }
            }
        } else if missing {
            let path = self.config.video.clone().unwrap_or_default();
            self.notify_error_once(
                "missing-video",
                "Видео не найдено",
                &format!("Файл не найден:\n{path}\nВыберите другое видео в меню трея."),
            );
            if !self.autostart_launch {
                unsafe {
                    PostMessageW(self.hwnd_tray, WM_APP_OPEN_DIALOG, 0, 0);
                }
            }
        }

        log_line(
            &self.paths,
            format!(
                "started: video={:?}, fps={}, decoder={:?}, all_monitors={}, ffmpeg={:?}",
                self.config.video,
                self.config.fps,
                self.config.decoder,
                self.config.all_monitors,
                self.ffmpeg_exe
            ),
        );

        Ok(())
    }

    // ------------------------------------------------------------------
    // Окно обоев
    // ------------------------------------------------------------------

    fn create_render_window(&mut self) -> bool {
        if self.exiting {
            return false;
        }

        let Some(workerw) = platform::find_workerw() else {
            self.schedule_rebuild();
            return false;
        };
        let Some(target) = platform::compute_target(self.config.all_monitors) else {
            self.schedule_rebuild();
            return false;
        };

        let hinst = unsafe { GetModuleHandleW(ptr::null()) };
        let class_w = wide(CLASS_RENDER);
        let title_w = wide(APP_NAME);
        let self_ptr = ptr::from_mut(self).cast::<c_void>();

        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                class_w.as_ptr(),
                title_w.as_ptr(),
                WS_POPUP,
                target.x,
                target.y,
                target.w,
                target.h,
                ptr::null_mut(),
                ptr::null_mut(),
                hinst,
                self_ptr,
            )
        };
        if hwnd.is_null() {
            log_line(
                &self.paths,
                format!("CreateWindowExW(render) failed: {}", unsafe {
                    GetLastError()
                }),
            );
            self.schedule_rebuild();
            return false;
        }

        unsafe {
            WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION);
            // После SetParent окно ещё не имеет WS_CHILD, поэтому GetParent()
            // до смены стиля вернёт владельца (NULL), а не нового родителя.
            windows_sys::Win32::Foundation::SetLastError(0);
            SetParent(hwnd, workerw);
            let parent_error = GetLastError();
            SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_CHILD | WS_CLIPSIBLINGS) as isize);
            let now_parent = GetParent(hwnd);

            if now_parent != workerw {
                log_line(
                    &self.paths,
                    format!(
                        "SetParent(render={hwnd:?} -> WorkerW={workerw:?}) failed: parent={now_parent:?}, error={parent_error}",
                    ),
                );
                WTSUnRegisterSessionNotification(hwnd);
                DestroyWindow(hwnd);
                self.schedule_rebuild();
                self.notify_error_once(
                    "attach",
                    "Не удалось показать обои",
                    "Windows не разрешила встроить окно в рабочий стол. Запустите программу без прав администратора.",
                );
                return false;
            }
        }
        self.hwnd_render = Some(hwnd);
        self.workerw = Some(workerw);
        self.target = Some(target);
        self.render_shown = false;
        platform::position_child_window(hwnd, workerw, target);

        self.next_rebuild_at = None;
        self.rebuild_delay_ms = 500;
        self.next_restart_at = None;
        self.consecutive_failures = 0;

        log_line(
            &self.paths,
            format!(
                "render window attached: target={}x{} at {},{} workerw={:?}",
                target.w, target.h, target.x, target.y, workerw
            ),
        );

        // Сначала узнаём, виден ли рабочий стол, и только потом запускаем декодер.
        self.prewarm_pending = self.should_pause();
        self.refresh_auto_state();
        self.ensure_playback();
        true
    }

    fn schedule_rebuild(&mut self) {
        if self.exiting {
            return;
        }
        let delay = self.rebuild_delay_ms;
        self.next_rebuild_at = Some(Instant::now() + Duration::from_millis(delay));
        self.rebuild_delay_ms = (self.rebuild_delay_ms * 2).min(5000);
    }

    fn on_render_destroyed(&mut self, hwnd: HWND) {
        if self.hwnd_render != Some(hwnd) {
            return;
        }

        unsafe {
            WTSUnRegisterSessionNotification(hwnd);
        }

        self.hwnd_render = None;
        self.workerw = None;
        self.target = None;
        self.render_shown = false;
        self.stop_player();
        self.schedule_rebuild();
        log_line(&self.paths, "render window destroyed");
    }

    fn check_geometry(&mut self) {
        let Some(new_target) = platform::compute_target(self.config.all_monitors) else {
            return;
        };
        if self.target == Some(new_target) {
            return;
        }

        log_line(
            &self.paths,
            format!(
                "geometry changed: {}x{} at {},{}",
                new_target.w, new_target.h, new_target.x, new_target.y
            ),
        );

        self.stop_player();
        self.target = Some(new_target);
        self.next_restart_at = None;
        self.consecutive_failures = 0;

        if let (Some(hwnd), Some(workerw)) = (self.hwnd_render, self.workerw) {
            platform::position_child_window(hwnd, workerw, new_target);
            unsafe {
                InvalidateRect(hwnd, ptr::null(), 0);
            }
        }

        self.prewarm_pending = self.should_pause();
        self.ensure_playback();
    }

    // ------------------------------------------------------------------
    // Воспроизведение
    // ------------------------------------------------------------------

    fn should_pause(&self) -> bool {
        self.user_paused || self.auto_paused || self.session_locked
    }

    fn stop_player(&mut self) {
        if let Some(mut player) = self.player.take() {
            player.stop();
        }
        self.next_restart_at = None;
        self.paused_at = None;
        self.next_frame_due = None;
        self.prewarm_pending = false;
        self.prewarm_only = false;
        self.sync_timer();
    }

    /// Активное воспроизведение: точный таймер 2 мс + timeBeginPeriod(1) для
    /// равномерной выдачи кадров. Пауза/простой: 250 мс без повышения разрешения таймера.
    fn sync_timer(&mut self) {
        if self.hwnd_tray.is_null() {
            return;
        }

        let active = self.player.is_some() && !self.should_pause();
        let desired = if active {
            ACTIVE_TIMER_MS
        } else {
            IDLE_TIMER_MS
        };

        if desired == self.current_timer_ms {
            return;
        }

        let was_active = self.current_timer_ms == ACTIVE_TIMER_MS;
        self.current_timer_ms = desired;

        unsafe {
            if active {
                timeBeginPeriod(1);
            }
            SetTimer(self.hwnd_tray, TIMER_ID, desired, None);
            if !active && was_active {
                timeEndPeriod(1);
            }
        }
    }

    /// Мягкая пауза: FFmpeg не убивается, а перестаёт читаться и блокируется на pipe.
    /// Процесс не жжёт CPU, а после снятия паузы кадры уже готовы — возобновление мгновенное.
    /// Через PAUSE_GRACE секунд паузы процесс всё же останавливается, чтобы освободить память.
    fn pause_playback(&mut self) {
        if self.config.free_decoder_on_pause {
            // Режим экономии: на паузе декодер полностью останавливается и
            // освобождает память; снятие паузы запустит его заново.
            if self.player.is_some() {
                log_line(
                    &self.paths,
                    "pause: stopping decoder (free_decoder_on_pause enabled)",
                );
            }
            self.stop_player();
            self.next_frame_due = None;
            return;
        }

        if self.player.is_some() {
            if self.paused_at.is_none() {
                self.paused_at = Some(Instant::now());
            }
        } else {
            // Нет тёплого FFmpeg (старт под закрытым рабочим столом или после
            // длинной паузы) — запустим его заранее, чтобы первый кадр был готов
            // к моменту возврата на рабочий стол.
            self.prewarm_pending = true;
        }
        self.next_frame_due = None;
        self.sync_timer();
    }

    /// Снятие паузы. Если FFmpeg ещё жив (короткая пауза) — продолжаем с того же места
    /// без перезапуска и без догоняющего ускорения. Если уже остановлен — запускаем заново.
    fn resume_playback(&mut self) {
        self.paused_at = None;
        self.prewarm_pending = false;
        self.next_frame_due = None;
        self.next_restart_at = None;
        self.consecutive_failures = 0;
        self.resume_started_at = Some(Instant::now());
        self.resume_warm = self
            .player
            .as_ref()
            .map(|p| !p.is_finished())
            .unwrap_or(false);

        if let Some(player) = self.player.as_ref() {
            if player.is_finished() {
                // Мёртвый процесс уберёт handle_player_exit; новый стартует следом.
                self.prewarm_only = false;
                self.sync_timer();
                return;
            }
        }

        // Тёплый процесс перестаёт быть «только предпрогревом» и начинает отдавать кадры.
        self.prewarm_only = false;
        self.sync_timer();
        self.ensure_playback();
    }

    fn install_desktop_hooks(&mut self) {
        let events = [
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_MINIMIZESTART,
            EVENT_SYSTEM_MINIMIZEEND,
            EVENT_SYSTEM_SWITCHEND,
            EVENT_OBJECT_CLOAKED,
            EVENT_OBJECT_UNCLOAKED,
            EVENT_OBJECT_SHOW,
            EVENT_OBJECT_HIDE,
        ];

        for event in events {
            let hook = unsafe {
                SetWinEventHook(
                    event,
                    event,
                    ptr::null_mut(),
                    Some(win_event_proc),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                )
            };
            if hook.is_null() {
                log_line(&self.paths, format!("SetWinEventHook({event}) failed"));
            } else {
                self.event_hooks.push(hook);
            }
        }

        log_line(
            &self.paths,
            format!(
                "desktop WinEvent hooks installed: {}",
                self.event_hooks.len()
            ),
        );
    }

    fn remove_desktop_hooks(&mut self) {
        RECHECK_HWND.store(0, Ordering::Release);
        for hook in self.event_hooks.drain(..) {
            unsafe {
                UnhookWinEvent(hook);
            }
        }
    }

    /// Возвращает (режим декодера, причина) по настройке и результату ffprobe.
    /// В гибридном режиме лёгкие кодеки до 1080p идут в программный декодер
    /// с ограничением потоков, всё остальное — в `-hwaccel auto`.
    fn select_render_mode(
        &mut self,
        video: &Path,
        ffmpeg_exe: &Path,
    ) -> (RenderMode, &'static str) {
        match self.config.decoder {
            DecoderMode::Software => (RenderMode::SoftwareLowMem, "forced by config/--sw"),
            DecoderMode::Hardware => (RenderMode::HardwareAuto, "forced by config/--hwaccel"),
            DecoderMode::Hybrid => {
                let probe = self.probe_for(video, ffmpeg_exe);
                match probe {
                    Some(info) if info.prefers_software_low_mem() => (
                        RenderMode::SoftwareLowMem,
                        "hybrid: lightweight codec up to 1080p -> software",
                    ),
                    Some(_) => (
                        RenderMode::HardwareAuto,
                        "hybrid: >1080p or heavy codec -> hardware",
                    ),
                    None => (
                        RenderMode::HardwareAuto,
                        "hybrid: ffprobe unavailable/failed -> hardware",
                    ),
                }
            }
        }
    }

    fn probe_for(&mut self, video: &Path, ffmpeg_exe: &Path) -> Option<VideoProbe> {
        if let Some((cached_path, cached)) = self.video_probe.as_ref() {
            if cached_path == video {
                return cached.clone();
            }
        }

        let probe = ffmpeg::resolve_ffprobe(ffmpeg_exe)
            .and_then(|ffprobe| ffmpeg::probe_video(&ffprobe, video));

        if let Some(info) = probe.as_ref() {
            log_line(
                &self.paths,
                format!(
                    "ffprobe: codec={}, {}x{}",
                    info.codec, info.width, info.height
                ),
            );
        } else {
            log_line(
                &self.paths,
                format!(
                    "ffprobe failed for {}; hybrid falls back to hardware decode",
                    video.display()
                ),
            );
        }

        self.video_probe = Some((video.to_path_buf(), probe.clone()));
        probe
    }

    fn ensure_playback(&mut self) {
        if self.exiting || self.hwnd_render.is_none() || self.player.is_some() {
            return;
        }

        let paused = self.should_pause();
        // На паузе запускаем только предпрогрев (один раз до следующей паузы),
        // чтобы не крутить FFmpeg постоянно, пока рабочий стол закрыт.
        if paused && (self.config.free_decoder_on_pause || !self.prewarm_pending) {
            return;
        }

        let now = Instant::now();
        if let Some(at) = self.next_restart_at {
            if now < at {
                return;
            }
        }

        let Some(video_cfg) = self.config.video.clone() else {
            return;
        };
        let video = PathBuf::from(&video_cfg);
        if !video.is_file() {
            self.next_restart_at = Some(now + Duration::from_secs(5));
            self.notify_error_once(
                "missing-video",
                "Видео не найдено",
                &format!("Файл не найден:\n{video_cfg}\nВыберите другое видео в меню трея."),
            );
            return;
        }

        if self.ffmpeg_exe.is_none() {
            if now >= self.next_ffmpeg_resolve_at {
                let exe_dir = std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(Path::to_path_buf))
                    .unwrap_or_else(|| PathBuf::from("."));
                self.ffmpeg_exe = ffmpeg::resolve_ffmpeg(self.config.ffmpeg.as_deref(), &exe_dir);
                self.next_ffmpeg_resolve_at = now + Duration::from_secs(10);
            }

            if self.ffmpeg_exe.is_none() {
                self.next_restart_at = Some(self.next_ffmpeg_resolve_at);
                self.notify_error_once(
                    "ffmpeg-missing",
                    "FFmpeg не найден",
                    "FFmpeg не найден. Установите его (например: winget install Gyan.FFmpeg), положите ffmpeg.exe рядом с программой или укажите путь через --ffmpeg.",
                );
                return;
            }
        }

        let Some(target) = self.target else {
            return;
        };
        let Some(ffmpeg_exe) = self.ffmpeg_exe.clone() else {
            return;
        };

        let (decoder, policy_reason) = self.select_render_mode(&video, &ffmpeg_exe);
        if self.last_decoder_log.as_ref() != Some(&(video.clone(), decoder)) {
            log_line(
                &self.paths,
                format!(
                    "decoder policy for {}: {} ({})",
                    video.display(),
                    decoder.label(),
                    policy_reason
                ),
            );
            self.last_decoder_log = Some((video.clone(), decoder));
        }

        let spec = RenderSpec {
            ffmpeg: ffmpeg_exe,
            video,
            width: target.w.max(1) as u32,
            height: target.h.max(1) as u32,
            fps: self.config.fps,
            decoder,
            pixel_format: PixelFormat::from_bits(self.config.color_bits),
            log_path: self.paths.ffmpeg_log.clone(),
        };

        match Player::start(spec) {
            Ok(player) => {
                self.player = Some(player);
                self.next_restart_at = None;
                self.prewarm_pending = false;
                self.prewarm_only = paused;
                // Активный FFmpeg на паузе живёт ограниченное время (PAUSE_GRACE),
                // затем заменяется свежим предпрогретым процессом с меньшим числом
                // накопленных буферов (но без обещания «лёгкости»).
                self.paused_at = paused.then(Instant::now);
                self.next_frame_due = None;
                self.sync_timer();
            }
            Err(err) => {
                log_line(&self.paths, format!("Player::start failed: {err}"));
                self.next_restart_at = Some(now + Duration::from_secs(2));
                self.notify_error_once("player-start", "Ошибка запуска FFmpeg", &err);
            }
        }
    }

    /// Забирает ровно один кадр не чаще одного раза за frame_period.
    /// FFmpeg работает без -re и может декодировать с опережением, поэтому темп
    /// воспроизведения целиком определяется здесь: без догоняющего ускорения после
    /// паузы и с равномерной выдачей кадров.
    fn poll_player_frames(&mut self, now: Instant) {
        if self.should_pause() {
            return;
        }
        let Some(target) = self.target else {
            return;
        };

        let due = match self.next_frame_due {
            Some(due) => due,
            None => {
                self.next_frame_due = Some(now);
                now
            }
        };
        if now < due {
            return;
        }

        let bits_per_pixel = self
            .player
            .as_ref()
            .map(|p| p.pixel_format().bits())
            .unwrap_or(32);
        let Some(buf) = self.player.as_ref().and_then(|p| p.poll_frame()) else {
            // Кадр ещё не готов (старт/подгрузка) — попробуем на следующем тике,
            // не сдвигая расписание.
            return;
        };

        // Планируем следующий кадр без догоняющего ускорения.
        self.next_frame_due = Some(next_frame_deadline(due, now, self.frame_period));

        if let Some(old) = self.displayed.take() {
            if let Some(player) = self.player.as_ref() {
                player.recycle(old.data);
            }
        }

        self.displayed = Some(Frame {
            data: buf,
            width: target.w.max(1),
            height: target.h.max(1),
            bits_per_pixel,
        });

        self.consecutive_failures = 0;
        self.last_notified_error = None;
        if !self.first_frame_logged {
            self.first_frame_logged = true;
            log_line(&self.paths, "first frame received; wallpaper visible");
        }

        if let Some(started) = self.resume_started_at.take() {
            log_line(
                &self.paths,
                format!(
                    "playback resumed: first new frame in {} ms ({})",
                    started.elapsed().as_millis(),
                    if self.resume_warm {
                        "warm FFmpeg, position preserved"
                    } else {
                        "cold start"
                    }
                ),
            );
        }

        if let Some(hwnd) = self.hwnd_render {
            if !self.render_shown {
                self.render_shown = true;
                unsafe {
                    // SWP_SHOWWINDOW надёжно показывает дочернее окно (WS_VISIBLE).
                    SetWindowPos(
                        hwnd,
                        ptr::null_mut(),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                }
            }
            unsafe {
                InvalidateRect(hwnd, ptr::null(), 0);
            }
        }
    }

    fn handle_player_exit(&mut self) {
        let finished = self
            .player
            .as_ref()
            .map(|p| p.is_finished())
            .unwrap_or(false);
        if !finished {
            return;
        }

        let Some(mut player) = self.player.take() else {
            return;
        };
        let frames = player.frames_delivered();
        let result = player.finish();
        drop(player);
        self.paused_at = None;
        self.next_frame_due = None;
        self.prewarm_only = false;

        if self.should_pause() {
            // Если предпрогретый процесс умер на паузе, не перезапускаем его
            // до возврата на рабочий стол.
            self.prewarm_pending = false;
            self.resume_started_at = None;
            self.sync_timer();
            return;
        }

        let now = Instant::now();
        let mut delay_ms = 150u64;

        match result {
            Ok(()) => {
                log_line(
                    &self.paths,
                    format!("FFmpeg exited after {frames} frames; restarting"),
                );
                if frames == 0 {
                    self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                    delay_ms = 1000;
                } else {
                    self.consecutive_failures = 0;
                }
            }
            Err(err) => {
                log_line(&self.paths, format!("FFmpeg error: {err}"));

                if err.starts_with("Не удалось запустить FFmpeg") {
                    self.ffmpeg_exe = None;
                    self.next_ffmpeg_resolve_at = now + Duration::from_secs(10);
                    delay_ms = 1000;
                } else if frames == 0 {
                    self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                    let shift = self.consecutive_failures.min(4);
                    delay_ms = 500u64.saturating_mul(1u64 << shift).min(8000);
                } else {
                    self.consecutive_failures = 0;
                    delay_ms = 250;
                }

                let text = format!("{err}\nЛог FFmpeg: {}", self.paths.ffmpeg_log.display());
                self.notify_error_once("player", "Ошибка воспроизведения", &text);
            }
        }

        self.next_restart_at = Some(now + Duration::from_millis(delay_ms));
        self.sync_timer();
    }

    fn set_video(&mut self, path: PathBuf) {
        let path = std::path::absolute(&path).unwrap_or(path);
        if !path.is_file() {
            message_box(
                self.hwnd_tray,
                &format!("Файл не найден:\n{}", path.display()),
                APP_NAME,
                true,
            );
            return;
        }

        self.config.video = Some(path.to_string_lossy().into_owned());
        self.save_config();

        self.video_probe = None;
        self.user_paused = false;
        self.stop_player();
        self.consecutive_failures = 0;
        self.last_notified_error = None;
        self.next_restart_at = None;
        self.next_ffmpeg_resolve_at = Instant::now();

        if self.ffmpeg_exe.is_none() {
            let exe_dir = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(Path::to_path_buf))
                .unwrap_or_else(|| PathBuf::from("."));
            self.ffmpeg_exe = ffmpeg::resolve_ffmpeg(self.config.ffmpeg.as_deref(), &exe_dir);
        }

        self.prewarm_pending = self.should_pause();
        self.update_tooltip();
        self.refresh_auto_state();
        self.ensure_playback();

        log_line(&self.paths, format!("video selected: {}", path.display()));
    }

    fn open_video_dialog(&mut self) {
        if let Some(path) = platform::open_file_dialog(self.hwnd_tray) {
            self.set_video(path);
        }
    }

    fn toggle_user_pause(&mut self) {
        if self.config.video.is_none() {
            return;
        }

        self.user_paused = !self.user_paused;
        if self.user_paused {
            self.pause_playback();
        } else {
            self.resume_playback();
        }

        self.update_tooltip();
        log_line(&self.paths, format!("user_paused={}", self.user_paused));
    }

    fn restart_playback(&mut self) {
        if self.config.video.is_none() {
            return;
        }
        self.stop_player();
        self.next_restart_at = None;
        self.consecutive_failures = 0;
        self.last_notified_error = None;
        self.prewarm_pending = self.should_pause();
        self.ensure_playback();
    }

    /// Меняет частоту кадров из трея: сохраняет конфиг и перезапускает декодер
    /// (фильтр `fps=N` задаётся FFmpeg при старте).
    fn set_fps(&mut self, fps: u32) {
        if !(5..=60).contains(&fps) || self.config.fps == fps {
            return;
        }

        self.config.fps = fps;
        self.frame_period = Duration::from_nanos(1_000_000_000 / fps as u64);
        self.save_config();

        self.stop_player();
        self.consecutive_failures = 0;
        self.last_notified_error = None;
        self.next_restart_at = None;
        self.prewarm_pending = self.should_pause();
        self.ensure_playback();

        log_line(&self.paths, format!("fps changed: {fps}"));
    }

    /// Переключает разрядность цвета кадра: 32 бита (bgr0) или 16 бит (rgb555le).
    /// 16-битный режим примерно вдвое уменьшает буферы FFmpeg и кадров приложения.
    fn set_color_bits(&mut self, bits: u16) {
        let bits = if bits == 16 { 16 } else { 32 };
        if self.config.color_bits == bits {
            return;
        }

        self.config.color_bits = bits;
        self.save_config();

        self.stop_player();
        self.consecutive_failures = 0;
        self.last_notified_error = None;
        self.next_restart_at = None;
        self.prewarm_pending = self.should_pause();
        self.ensure_playback();

        log_line(&self.paths, format!("color bits changed: {bits}"));
    }

    /// Включает/выключает полную остановку декодера на паузе.
    fn toggle_free_decoder_on_pause(&mut self) {
        let enabled = !self.config.free_decoder_on_pause;
        self.config.free_decoder_on_pause = enabled;
        self.save_config();
        log_line(&self.paths, format!("free_decoder_on_pause={enabled}"));

        if self.should_pause() {
            if enabled {
                self.stop_player();
            } else {
                self.prewarm_pending = true;
                self.ensure_playback();
            }
        }
    }

    // ------------------------------------------------------------------
    // Автопауза (полноэкранные приложения, блокировка, презентация)
    // ------------------------------------------------------------------

    fn refresh_auto_state(&mut self) {
        if self.exiting {
            return;
        }

        let status = match (self.workerw, self.target) {
            (Some(workerw), Some(target)) => {
                platform::desktop_status(workerw, self.hwnd_tray, self.hwnd_render, target)
            }
            _ => DesktopStatus {
                covered: false,
                reason: "no render window/target".to_string(),
            },
        };

        self.auto_covered = status.covered;
        self.desktop_reason = status.reason;
        self.apply_auto_pause();
    }

    fn apply_auto_pause(&mut self) {
        let want_pause = self.auto_covered || self.session_locked;
        if want_pause == self.auto_paused {
            return;
        }

        self.auto_paused = want_pause;
        let reason = if self.session_locked {
            "session locked".to_string()
        } else {
            self.desktop_reason.clone()
        };

        if want_pause {
            self.pause_playback();
        } else {
            self.resume_playback();
        }

        self.update_tooltip();
        log_line(
            &self.paths,
            format!("auto_paused={} ({reason})", self.auto_paused),
        );
    }

    fn on_session_change(&mut self, event: u32) {
        match event {
            WTS_SESSION_LOCK => {
                self.session_locked = true;
                self.apply_auto_pause();
            }
            WTS_SESSION_UNLOCK => {
                self.session_locked = false;
                self.refresh_auto_state();
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------------
    // Таймер
    // ------------------------------------------------------------------

    fn on_timer(&mut self) {
        if self.exiting {
            return;
        }
        let now = Instant::now();

        if !self.tray_added && now >= self.tray_retry_at {
            self.add_tray();
        }

        if self.hwnd_render.is_none() {
            if self.next_rebuild_at.map_or(true, |t| now >= t) {
                self.create_render_window();
            }
            return;
        }

        if let Some(workerw) = self.workerw {
            if unsafe { IsWindow(workerw) } == 0 {
                if let Some(hwnd) = self.hwnd_render {
                    log_line(&self.paths, "WorkerW disappeared; recreating render window");
                    unsafe {
                        DestroyWindow(hwnd);
                    }
                }
                return;
            }
        }

        if now >= self.next_geometry_check {
            self.next_geometry_check = now + Duration::from_secs(1);
            self.check_geometry();
        }

        if now >= self.next_visibility_check {
            self.next_visibility_check = now + Duration::from_millis(1200);
            self.refresh_auto_state();
        }

        self.handle_player_exit();
        self.ensure_playback();

        if self.should_pause() {
            // Короткая пауза = мгновенное продолжение на тёплом FFmpeg.
            // Долгая: активный декодер заменяем свежим предпрогретым, чтобы
            // сбросить накопленные буферы; возврат на рабочий стол остаётся
            // мгновенным, но сам FFmpeg с hwaccel всё равно занимает сотни МБ.
            if let Some(paused_at) = self.paused_at {
                if now.duration_since(paused_at) >= PAUSE_GRACE {
                    if self.prewarm_only {
                        // Это уже свежий предпрогретый процесс — оставляем его ради
                        // мгновенного возврата (память при этом не «лёгкая»).
                        self.paused_at = None;
                        log_line(
                            &self.paths,
                            "pause grace elapsed; keeping prewarmed FFmpeg for instant resume",
                        );
                    } else {
                        log_line(
                            &self.paths,
                            "pause grace elapsed; recycling FFmpeg to release decoder buffers",
                        );
                        self.stop_player();
                        self.prewarm_pending = true;
                        self.ensure_playback();
                    }
                }
            }
        } else {
            self.poll_player_frames(now);
        }
    }

    // ------------------------------------------------------------------
    // Отрисовка
    // ------------------------------------------------------------------

    fn on_paint(&self, hwnd: HWND) {
        unsafe {
            let mut ps = zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            if !hdc.is_null() {
                if let Some(frame) = self.displayed.as_ref() {
                    let mut rc: RECT = zeroed();
                    GetClientRect(hwnd, &mut rc);
                    let dw = rc.right - rc.left;
                    let dh = rc.bottom - rc.top;
                    if dw > 0 && dh > 0 && frame.width > 0 && frame.height > 0 {
                        let mut bmi: BITMAPINFO = zeroed();
                        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
                        bmi.bmiHeader.biWidth = frame.width;
                        bmi.bmiHeader.biHeight = -frame.height; // top-down DIB
                        bmi.bmiHeader.biPlanes = 1;
                        bmi.bmiHeader.biBitCount = frame.bits_per_pixel;
                        bmi.bmiHeader.biCompression = BI_RGB;
                        bmi.bmiHeader.biSizeImage = frame.data.len() as u32;

                        SetStretchBltMode(hdc, COLORONCOLOR);
                        StretchDIBits(
                            hdc,
                            0,
                            0,
                            dw,
                            dh,
                            0,
                            0,
                            frame.width,
                            frame.height,
                            frame.data.as_ptr() as *const c_void,
                            &bmi,
                            DIB_RGB_COLORS,
                            SRCCOPY,
                        );
                    }
                }
            }
            EndPaint(hwnd, &ps);
        }
    }

    // ------------------------------------------------------------------
    // Трей и меню
    // ------------------------------------------------------------------

    fn tray_nid(&self, flags: u32) -> NOTIFYICONDATAW {
        let mut nid: NOTIFYICONDATAW = unsafe { zeroed() };
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = self.hwnd_tray;
        nid.uID = TRAY_ICON_ID;
        nid.uFlags = flags;
        nid.uCallbackMessage = WM_TRAYICON;
        nid.hIcon = self.tray_icon;
        nid
    }

    fn add_tray(&mut self) {
        if self.tray_added || self.hwnd_tray.is_null() {
            return;
        }

        let mut nid = self.tray_nid(NIF_MESSAGE | NIF_ICON | NIF_TIP);
        let tip = self.tooltip_text();
        set_wide_fixed(&mut nid.szTip, &tip);

        let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) } != 0;
        self.tray_added = ok;
        if ok {
            log_line(&self.paths, "tray icon added");
        } else {
            self.tray_retry_at = Instant::now() + Duration::from_secs(2);
        }
    }

    fn remove_tray(&mut self) {
        if !self.tray_added {
            return;
        }
        let nid = self.tray_nid(0);
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &nid);
        }
        self.tray_added = false;
    }

    fn update_tooltip(&mut self) {
        if self.hwnd_tray.is_null() {
            return;
        }
        let mut nid = self.tray_nid(NIF_TIP);
        let tip = self.tooltip_text();
        set_wide_fixed(&mut nid.szTip, &tip);
        unsafe {
            Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    fn tooltip_text(&self) -> String {
        let mut text = match &self.config.video {
            Some(video) => {
                let name = Path::new(video)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| video.clone());
                format!("{APP_NAME} — {name}")
            }
            None => format!("{APP_NAME} — видео не выбрано"),
        };

        let state = if self.user_paused {
            Some("пауза")
        } else if self.session_locked {
            Some("экран заблокирован")
        } else if self.auto_paused {
            Some("пауза: приложение на весь экран")
        } else {
            None
        };

        if let Some(state) = state {
            text.push_str(" (");
            text.push_str(state);
            text.push(')');
        }

        truncate_chars(&text, 120)
    }

    fn show_balloon(&self, title: &str, text: &str) {
        if !self.tray_added {
            return;
        }
        let mut nid = self.tray_nid(NIF_INFO);
        set_wide_fixed(&mut nid.szInfoTitle, &truncate_chars(title, 60));
        let flat = text.replace(['\r', '\n'], " ");
        set_wide_fixed(&mut nid.szInfo, &truncate_chars(&flat, 250));
        nid.dwInfoFlags = NIIF_WARNING | NIIF_NOSOUND;
        unsafe {
            Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    fn notify_error_once(&mut self, key: &str, title: &str, text: &str) {
        if self.last_notified_error.as_deref() == Some(key) {
            return;
        }
        self.last_notified_error = Some(key.to_string());
        log_line(&self.paths, format!("ERROR [{key}]: {text}"));
        self.show_balloon(title, text);
    }

    fn on_taskbar_created(&mut self) {
        log_line(&self.paths, "TaskbarCreated received; re-adding tray icon");
        self.tray_added = false;
        self.add_tray();
    }

    fn show_menu(&mut self) {
        let menu = unsafe { CreatePopupMenu() };
        if menu.is_null() {
            return;
        }

        let has_video = self.config.video.is_some();

        unsafe {
            append_menu(menu, MF_STRING | MF_GRAYED, 0, APP_NAME);
            if let Some(video) = self.config.video.as_ref() {
                let name = Path::new(video)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| video.clone());
                append_menu(menu, MF_STRING | MF_GRAYED, 0, &truncate_chars(&name, 48));
            }
            append_menu(menu, MF_SEPARATOR, 0, "");

            let mut pause_flags = MF_STRING;
            if self.user_paused {
                pause_flags |= MF_CHECKED;
            }
            if !has_video {
                pause_flags |= MF_GRAYED;
            }
            append_menu(
                menu,
                pause_flags,
                CMD_TOGGLE_PAUSE,
                if self.user_paused {
                    "Продолжить воспроизведение"
                } else {
                    "Пауза"
                },
            );

            let mut restart_flags = MF_STRING;
            if !has_video {
                restart_flags |= MF_GRAYED;
            }
            append_menu(menu, restart_flags, CMD_RESTART, "Перезапустить видео");
            append_menu(menu, MF_STRING, CMD_CHOOSE_VIDEO, "Выбрать видео…");

            let fps_menu = CreatePopupMenu();
            if !fps_menu.is_null() {
                let mut choices = FPS_CHOICES.to_vec();
                if !choices.contains(&self.config.fps) {
                    choices.push(self.config.fps);
                    choices.sort_unstable();
                }
                for fps in choices {
                    let mut flags = MF_STRING;
                    if fps == self.config.fps {
                        flags |= MF_CHECKED;
                    }
                    append_menu(fps_menu, flags, CMD_FPS_BASE + fps, &format!("{fps} к/с"));
                }
                append_submenu(menu, fps_menu, "Частота кадров");
            }

            let color_menu = CreatePopupMenu();
            if !color_menu.is_null() {
                for (bits, label) in [
                    (32u32, "32 бита (максимум качества)"),
                    (16u32, "16 бит (экономия памяти)"),
                ] {
                    let mut flags = MF_STRING;
                    if self.config.color_bits as u32 == bits {
                        flags |= MF_CHECKED;
                    }
                    append_menu(color_menu, flags, CMD_COLOR_BASE + bits, label);
                }
                append_submenu(menu, color_menu, "Разрядность цвета");
            }

            let mut free_decoder_flags = MF_STRING;
            if self.config.free_decoder_on_pause {
                free_decoder_flags |= MF_CHECKED;
            }
            append_menu(
                menu,
                free_decoder_flags,
                CMD_FREE_ON_PAUSE,
                "Освобождать декодер на паузе",
            );
            append_menu(menu, MF_SEPARATOR, 0, "");

            let mut autostart_flags = MF_STRING;
            if platform::autostart_enabled() {
                autostart_flags |= MF_CHECKED;
            }
            append_menu(
                menu,
                autostart_flags,
                CMD_AUTOSTART,
                "Запускать при входе в Windows",
            );
            append_menu(menu, MF_SEPARATOR, 0, "");
            append_menu(menu, MF_STRING, CMD_EXIT, "Выход");
        }

        let mut pt = POINT { x: 0, y: 0 };
        unsafe {
            GetCursorPos(&mut pt);
            SetForegroundWindow(self.hwnd_tray);
        }

        let cmd = unsafe {
            TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
                pt.x,
                pt.y,
                0,
                self.hwnd_tray,
                ptr::null(),
            )
        } as u32;

        unsafe {
            PostMessageW(self.hwnd_tray, WM_NULL, 0, 0);
            DestroyMenu(menu);
        }

        match cmd {
            CMD_TOGGLE_PAUSE => self.toggle_user_pause(),
            CMD_RESTART => self.restart_playback(),
            CMD_CHOOSE_VIDEO => self.open_video_dialog(),
            CMD_FREE_ON_PAUSE => self.toggle_free_decoder_on_pause(),
            CMD_AUTOSTART => self.toggle_autostart(),
            CMD_EXIT => self.request_exit(),
            other if other >= CMD_FPS_BASE && other < CMD_FPS_BASE + 1000 => {
                self.set_fps(other - CMD_FPS_BASE);
            }
            other if other >= CMD_COLOR_BASE && other < CMD_COLOR_BASE + 100 => {
                self.set_color_bits((other - CMD_COLOR_BASE) as u16);
            }
            _ => {}
        }
    }

    fn toggle_autostart(&mut self) {
        let enable = !platform::autostart_enabled();
        match platform::set_autostart(enable) {
            Ok(()) => {
                log_line(&self.paths, format!("autostart={enable}"));
            }
            Err(err) => {
                log_line(&self.paths, format!("autostart error: {err}"));
                message_box(self.hwnd_tray, &err, APP_NAME, true);
            }
        }
    }

    // ------------------------------------------------------------------
    // Завершение
    // ------------------------------------------------------------------

    fn request_exit(&mut self) {
        if self.exiting {
            return;
        }
        self.exiting = true;

        self.remove_desktop_hooks();
        self.stop_player();
        self.remove_tray();

        if let Some(hwnd) = self.hwnd_render {
            unsafe {
                DestroyWindow(hwnd);
            }
        }
        if !self.hwnd_tray.is_null() {
            let hwnd = self.hwnd_tray;
            unsafe {
                DestroyWindow(hwnd);
            }
            self.hwnd_tray = ptr::null_mut();
        }
    }

    fn cleanup(&mut self) {
        self.remove_desktop_hooks();
        self.stop_player();
        if self.current_timer_ms == ACTIVE_TIMER_MS {
            self.current_timer_ms = IDLE_TIMER_MS;
            unsafe {
                timeEndPeriod(1);
            }
        }
        self.remove_tray();

        if let Some(hwnd) = self.hwnd_render.take() {
            unsafe {
                DestroyWindow(hwnd);
            }
        }
        if !self.hwnd_tray.is_null() {
            let hwnd = self.hwnd_tray;
            self.hwnd_tray = ptr::null_mut();
            unsafe {
                DestroyWindow(hwnd);
            }
        }
    }

    fn save_config(&mut self) {
        if let Err(err) = self.config.save(&self.paths.config) {
            log_line(&self.paths, format!("config save error: {err}"));
        }
    }
}

/// Out-of-context WinEvent-хук: не выполняет тяжёлую работу, а лишь просит
/// UI-поток перепроверить видимость рабочего стола (с коалесценцией через таймер).
unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    _hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if matches!(
        event,
        EVENT_OBJECT_SHOW | EVENT_OBJECT_HIDE | EVENT_OBJECT_CLOAKED | EVENT_OBJECT_UNCLOAKED
    ) && id_object != 0
    {
        return;
    }

    let tray = RECHECK_HWND.load(Ordering::Relaxed) as HWND;
    if !tray.is_null() {
        PostMessageW(tray, WM_APP_RECHECK, 0, 0);
    }
}

unsafe fn append_menu(
    menu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
    flags: u32,
    id: u32,
    text: &str,
) {
    let text_w = wide(text);
    AppendMenuW(menu, flags, id as usize, text_w.as_ptr());
}

unsafe fn append_submenu(
    menu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
    submenu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
    text: &str,
) {
    let text_w = wide(text);
    AppendMenuW(menu, MF_POPUP, submenu as usize, text_w.as_ptr());
}

fn register_window_classes(hinst: windows_sys::Win32::Foundation::HINSTANCE) -> Result<(), String> {
    let icon = unsafe { LoadIconW(ptr::null_mut(), IDI_APPLICATION) };

    for (name, class_icon) in [(CLASS_TRAY, icon), (CLASS_RENDER, ptr::null_mut())] {
        let class_w = wide(name);
        let mut wc: WNDCLASSEXW = unsafe { zeroed() };
        wc.cbSize = size_of::<WNDCLASSEXW>() as u32;
        wc.style = 0;
        wc.lpfnWndProc = Some(wnd_proc);
        wc.cbClsExtra = 0;
        wc.cbWndExtra = 0;
        wc.hInstance = hinst;
        wc.hIcon = class_icon;
        wc.hCursor = ptr::null_mut();
        wc.hbrBackground = ptr::null_mut();
        wc.lpszMenuName = ptr::null();
        wc.lpszClassName = class_w.as_ptr();
        wc.hIconSm = class_icon;

        let atom = unsafe { RegisterClassExW(&wc) };
        if atom == 0 {
            let err = unsafe { GetLastError() };
            if err != 1410 {
                return Err(format!("RegisterClassExW({name}) failed: {err}"));
            }
        }
    }

    Ok(())
}

pub fn run(mut app: App) -> Result<(), String> {
    app.start()?;

    let mut msg: MSG = unsafe { zeroed() };
    loop {
        let ret = unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) };
        if ret == 0 {
            break;
        }
        if ret == -1 {
            log_line(&app.paths, "GetMessageW failed");
            break;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    app.cleanup();
    Ok(())
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        let create =
            &*(lparam as *const windows_sys::Win32::UI::WindowsAndMessaging::CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    let app_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut App;
    if app_ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let app = &mut *app_ptr;

    if app.taskbar_created_msg != 0 && msg == app.taskbar_created_msg && hwnd == app.hwnd_tray {
        app.on_taskbar_created();
        return 0;
    }

    match msg {
        WM_TIMER if hwnd == app.hwnd_tray && wparam == TIMER_ID => {
            app.on_timer();
            0
        }
        WM_TIMER if hwnd == app.hwnd_tray && wparam == RECHECK_TIMER_ID => {
            unsafe {
                KillTimer(hwnd, RECHECK_TIMER_ID);
            }
            app.refresh_auto_state();
            0
        }
        WM_APP_RECHECK if hwnd == app.hwnd_tray => {
            // Перезапуск одноразового таймера коалесцирует лавину событий Win+D.
            unsafe {
                SetTimer(hwnd, RECHECK_TIMER_ID, RECHECK_DEBOUNCE_MS, None);
            }
            0
        }
        WM_TRAYICON if hwnd == app.hwnd_tray => {
            let event = lparam as u32;
            if event == WM_RBUTTONUP {
                app.show_menu();
            } else if event == WM_LBUTTONDBLCLK {
                app.toggle_user_pause();
            }
            0
        }
        WM_APP_OPEN_DIALOG if hwnd == app.hwnd_tray => {
            app.open_video_dialog();
            0
        }
        WM_PAINT if Some(hwnd) == app.hwnd_render => {
            app.on_paint(hwnd);
            0
        }
        WM_ERASEBKGND if Some(hwnd) == app.hwnd_render => 1,
        WM_WTSSESSION_CHANGE if Some(hwnd) == app.hwnd_render => {
            app.on_session_change(wparam as u32);
            0
        }
        WM_DESTROY => {
            if Some(hwnd) == app.hwnd_render {
                app.on_render_destroyed(hwnd);
            } else if hwnd == app.hwnd_tray {
                PostQuitMessage(0);
            }
            0
        }
        WM_CLOSE => {
            app.request_exit();
            0
        }
        WM_QUERYENDSESSION => 1,
        WM_ENDSESSION => {
            if wparam != 0 {
                app.request_exit();
            }
            0
        }
        WM_DISPLAYCHANGE if hwnd == app.hwnd_tray => {
            app.next_geometry_check = Instant::now();
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_deadline_stays_on_grid_when_on_time() {
        let due = Instant::now();
        let period = Duration::from_millis(40);
        let now = due + Duration::from_millis(10);
        assert_eq!(next_frame_deadline(due, now, period), due + period);
    }

    #[test]
    fn frame_deadline_skips_missed_slots_without_catchup() {
        let due = Instant::now();
        let period = Duration::from_millis(40);
        let now = due + Duration::from_millis(170);
        // Слоты 40, 80, 120, 160 мс пропущены; следующий — 200 мс, а не «догон» назад.
        assert_eq!(
            next_frame_deadline(due, now, period),
            due + Duration::from_millis(200)
        );
    }

    #[test]
    fn frame_deadline_recovers_after_long_stall() {
        let due = Instant::now();
        let period = Duration::from_millis(33);
        let now = due + Duration::from_secs(10);
        let next = next_frame_deadline(due, now, period);
        assert!(next > now);
        assert!(next <= now + period);
    }
}
