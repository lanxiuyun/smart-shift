mod acceptance;
mod classifier;
mod config;
mod context;
mod diagnostics;
mod i18n;
mod ime;
mod logger;
mod platform;
mod ui;

use crate::logger::EventLogger;
use crate::platform::windows::{ForegroundWatcher, TrayRuntimeControl, WindowsSingleInstance};
use std::panic;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

pub struct SharedState {
    pub watcher_control: Arc<TrayRuntimeControl>,
    pub event_logger: Arc<EventLogger>,
    pub debug_mode: Arc<AtomicBool>,
    pub capture_until: Arc<AtomicU64>,
    pub app_config: Arc<RwLock<config::AppConfig>>,
    pub quit_requested: AtomicBool,
    notices: Mutex<Vec<String>>,
    ui_context: Mutex<Option<eframe::egui::Context>>,
}

impl SharedState {
    pub fn set_ui_context(&self, context: eframe::egui::Context) {
        if let Ok(mut guard) = self.ui_context.lock() {
            *guard = Some(context);
        }
    }

    pub fn request_repaint(&self) {
        let context = self.ui_context.lock().ok().and_then(|guard| guard.clone());
        if let Some(context) = context {
            context.request_repaint();
        }
    }

    /// Start a timed diagnostic capture: while active the watcher writes the
    /// per-poll trace even when debug details are off. Used by the "capture
    /// diagnostic log" button so a user can reproduce a bug once and send the
    /// resulting file without understanding any debug switch.
    pub fn start_capture(&self, duration: Duration) {
        let deadline = now_millis().saturating_add(duration.as_millis() as u64);
        self.capture_until.store(deadline, Ordering::Relaxed);
    }

    pub fn stop_capture(&self) {
        self.capture_until.store(0, Ordering::Relaxed);
    }

    pub fn capture_remaining(&self) -> Option<Duration> {
        let deadline = self.capture_until.load(Ordering::Relaxed);
        let now = now_millis();
        if deadline > now {
            Some(Duration::from_millis(deadline - now))
        } else {
            None
        }
    }

    pub fn push_notice(&self, message: impl Into<String>) {
        if let Ok(mut notices) = self.notices.lock() {
            notices.push(message.into());
        }
    }

    pub fn notices(&self) -> Vec<String> {
        self.notices
            .lock()
            .map(|notices| notices.clone())
            .unwrap_or_default()
    }
}

pub fn run() {
    let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .try_init();

    let _instance = match WindowsSingleInstance::acquire("smart-shift-tauri") {
        Ok(instance) => instance,
        Err(error) => {
            eprintln!("smart-shift is already running: {error}");
            platform::windows::show_error_dialog("Smart Shift", &error);
            return;
        }
    };

    let event_logger = Arc::new(EventLogger::new(
        EventLogger::default_log_dir()
            .unwrap_or_else(|_| std::env::temp_dir().join("smart-shift").join("logs")),
    ));

    let config = config::load_config();
    let startup_check = diagnostics::run_startup_checks(config.language);

    let watcher_control = Arc::new(TrayRuntimeControl::new());
    if !config.auto_start {
        watcher_control.set_paused(true);
    }

    let debug_mode = Arc::new(AtomicBool::new(config.debug_mode));
    let capture_until = Arc::new(AtomicU64::new(0));
    let app_config = Arc::new(RwLock::new(config.clone()));
    let poll_interval_ms = config.poll_interval_ms;

    let shared = Arc::new(SharedState {
        watcher_control: watcher_control.clone(),
        event_logger: event_logger.clone(),
        debug_mode: debug_mode.clone(),
        capture_until: capture_until.clone(),
        app_config: app_config.clone(),
        quit_requested: AtomicBool::new(false),
        notices: Mutex::new(startup_check.errors),
        ui_context: Mutex::new(None),
    });

    let _ = event_logger.cleanup_old_logs(7);

    let watcher_shared = shared.clone();
    let watcher_logger = event_logger.clone();
    thread::spawn(move || {
        let mut consecutive_panics = 0u32;
        const PANIC_THRESHOLD: u32 = 5;

        loop {
            let debug_mode = debug_mode.clone();
            let capture_until = capture_until.clone();
            let app_config = app_config.clone();
            let event_logger = watcher_logger.clone();
            let watcher_control = watcher_control.clone();

            let result = panic::catch_unwind(panic::AssertUnwindSafe(move || {
                let watcher = ForegroundWatcher::new(
                    poll_interval_ms,
                    debug_mode,
                    app_config,
                    Some(event_logger),
                    capture_until,
                );
                watcher.run_until_controlled(&watcher_control)
            }));

            match result {
                Ok(Ok(())) => break,
                Ok(Err(error)) => {
                    eprintln!("watcher error: {error}");
                    consecutive_panics = 0;
                    thread::sleep(Duration::from_secs(1));
                }
                Err(_) => {
                    consecutive_panics += 1;
                    eprintln!(
                        "watcher panic #{}/{}, restarting...",
                        consecutive_panics, PANIC_THRESHOLD
                    );
                    if consecutive_panics >= PANIC_THRESHOLD {
                        eprintln!("watcher panic threshold reached, pausing");
                        watcher_shared.watcher_control.set_paused(true);
                        watcher_shared.push_notice(
                            "Watcher stopped after repeated panics. Check the log files.",
                        );
                        watcher_shared.request_repaint();
                        break;
                    }
                    thread::sleep(Duration::from_secs(2));
                }
            }
        }
    });

    let result = ui::run(shared.clone());
    shared.watcher_control.request_stop();

    if let Err(error) = result {
        let message = format!("failed to start the UI: {error}");
        eprintln!("{message}");
        let _ = event_logger.append_error(&message);
        platform::windows::show_error_dialog("Smart Shift", &message);
    }
}
