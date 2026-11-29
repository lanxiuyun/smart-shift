use crate::classifier::{classify, Decision};
use crate::config::AppConfig;
use crate::context::LineContext;
use crate::ime::InputMode;
use crate::logger::EventLogger;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};
use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::mem::size_of;
use std::ptr::null_mut;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, HWND as WinHwnd};

use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};

use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ,
};

use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationTextEditPattern,
    IUIAutomationTextPattern, IUIAutomationTextRange, TextPatternRangeEndpoint_End,
    TextPatternRangeEndpoint_Start, TextUnit_Line, UIA_TextEditPatternId, UIA_TextPatternId,
};

use windows::core::PCWSTR;
use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

const STYLE_RESET: &str = "\x1b[0m";
const STYLE_BOLD: &str = "\x1b[1m";
const COLOR_DIM: &str = "\x1b[2m";
const COLOR_RED: &str = "\x1b[31m";
const COLOR_GREEN: &str = "\x1b[32m";
const COLOR_YELLOW: &str = "\x1b[33m";
const COLOR_CYAN: &str = "\x1b[36m";

/// How long after a pinyin-style line edit the caret is still treated as sitting
/// in live IME composition rather than parked committed text. Only edits whose
/// changed span is lowercase ASCII / apostrophe refresh this window: pasting and
/// committing CJK end the composition and must not delay normal caret handling.
const RECENT_PINYIN_EDIT_WINDOW: Duration = Duration::from_millis(3000);

/// How long after an IME composition the reported mode is treated as suspect for
/// Chromium/TSF apps: WeType can keep reporting "english" after a manual toggle,
/// so a matching target is rewritten instead of skipped.
const RECENT_COMPOSITION_WINDOW: Duration = Duration::from_millis(3000);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppAdapter {
    ChromiumUia,
}

pub struct WindowsImeController;

pub struct WindowsSingleInstance {
    handle: HANDLE,
}

pub struct TrayRuntimeControl {
    stop_requested: AtomicBool,
    paused: AtomicBool,
}

impl TrayRuntimeControl {
    pub fn new() -> Self {
        Self {
            stop_requested: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        }
    }

    #[allow(dead_code)]
    pub fn request_stop(&self) {
        self.stop_requested.store(true, Ordering::Relaxed);
    }

    pub fn stop_requested(&self) -> bool {
        self.stop_requested.load(Ordering::Relaxed)
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn toggle_paused(&self) -> bool {
        let new_state = !self.is_paused();
        self.paused.store(new_state, Ordering::Relaxed);
        new_state
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }
}

impl WindowsSingleInstance {
    pub fn acquire(name: &str) -> Result<Self, String> {
        let mutex_name = wide_null(name);
        let handle = unsafe { CreateMutexW(null_mut(), 0, PCWSTR(mutex_name.as_ptr())) };
        if handle.is_null() {
            return Err(format!("CreateMutexW failed: {}", unsafe {
                GetLastError().0
            }));
        }
        let last_error = unsafe { GetLastError() };
        if last_error == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Err("smart-shift is already running".to_string());
        }

        Ok(Self { handle })
    }
}

impl Drop for WindowsSingleInstance {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

impl WindowsImeController {
    pub fn new() -> Self {
        Self
    }

    pub fn current_mode(&self) -> Result<InputMode, String> {
        let target_hwnd = current_ime_target_hwnd()?;
        read_ime_mode(target_hwnd)
    }

    pub fn switch_to(&self, mode: InputMode) -> Result<(), String> {
        let target_hwnd = current_ime_target_hwnd()?;
        write_ime_mode(target_hwnd, mode)
    }
}

#[derive(Clone, serde::Serialize)]
pub struct WatcherEvent {
    pub line_text: String,
    pub source: String,
    pub current_mode: Option<String>,
    pub target_mode: Option<String>,
    pub switched: bool,
    pub preserved: bool,
    pub reason: String,
    pub error: Option<String>,
    pub window_title: Option<String>,
    pub process_name: Option<String>,
    pub focus_class: Option<String>,
    pub ime_error: Option<String>,
    pub caret: Option<String>,
    pub doc_len: Option<usize>,
    pub selection_start: Option<usize>,
    pub selection_end: Option<usize>,
    pub line_number: Option<usize>,
    pub cursor_utf16: Option<usize>,
    pub cursor_chars: Option<usize>,
}

pub struct ForegroundWatcher {
    interval: Duration,
    app_config: Arc<RwLock<AppConfig>>,
    event_logger: Option<Arc<EventLogger>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SnapshotTransition {
    Emit,
    Ignore,
    SuppressedTextEdit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatcherSwitchOutcome {
    Applied,
    SkippedAlreadyMatched,
    SkippedUnknownCurrentMode,
}

impl ForegroundWatcher {
    pub fn new(
        interval_ms: u64,
        app_config: Arc<RwLock<AppConfig>>,
        event_logger: Option<Arc<EventLogger>>,
    ) -> Self {
        Self {
            interval: Duration::from_millis(interval_ms.max(50)),
            app_config,
            event_logger,
        }
    }

    #[allow(dead_code)]
    pub fn run(&self) -> Result<(), String> {
        self.run_until(|| false)
    }

    #[allow(dead_code)]
    pub fn run_until_stopped(&self, stop_signal: &AtomicBool) -> Result<(), String> {
        self.run_until(|| stop_signal.load(Ordering::Relaxed))
    }

    pub fn run_until_controlled(&self, control: &TrayRuntimeControl) -> Result<(), String> {
        println!(
            "{}smart-shift watcher started{}  polling={}ms",
            STYLE_BOLD,
            STYLE_RESET,
            self.interval.as_millis(),
        );

        let mut last_snapshot: Option<ForegroundSnapshot> = None;
        let mut last_error: Option<String> = None;
        let mut suppressed_text_edit = false;
        let mut last_pinyin_edit: Option<(Instant, (usize, usize))> = None;
        let mut last_composition_at: Option<Instant> = None;
        let mut was_composing = false;
        let mut was_paused = false;

        while !control.stop_requested() {
            if control.is_paused() {
                was_paused = true;
                thread::sleep(self.interval);
                continue;
            }

            if was_paused {
                last_snapshot = None;
                last_error = None;
                suppressed_text_edit = false;
                last_pinyin_edit = None;
                last_composition_at = None;
                was_composing = false;
                was_paused = false;
            }

            match capture_foreground_snapshot() {
                Ok(snapshot) => {
                    last_error = None;

                    if is_self_process(&snapshot.process_name) {
                        last_snapshot = Some(snapshot);
                        thread::sleep(self.interval);
                        continue;
                    }

                    // Extension debug lines are stored as their own log records.
                    let extension_events = take_vscode_recent_events();
                    if !extension_events.is_empty() {
                        if let Some(logger) = self.event_logger.as_deref() {
                            for event in extension_events {
                                let _ = logger.append_extension_event(&event);
                            }
                        }
                    }

                    // Check blacklist / whitelist
                    if let Ok(cfg) = self.app_config.read() {
                        if !cfg.is_app_allowed(&snapshot.process_name) {
                            last_snapshot = Some(snapshot);
                            thread::sleep(self.interval);
                            continue;
                        }
                    }

                    // Track when the visible line was last edited by pinyin-style
                    // typing. RichEdit exposes the live composition string, so a
                    // caret move inside a pinyin block is only distinguishable from
                    // parked committed text by how recently that pinyin changed.
                    // Pastes and CJK commits do not count: they end the composition,
                    // so moving the caret afterwards must work immediately.
                    let same_window = last_snapshot.as_ref().is_some_and(|previous| {
                        previous.foreground_hwnd == snapshot.foreground_hwnd
                            && previous.focus_hwnd == snapshot.focus_hwnd
                    });
                    let pinyin_span = same_window
                        .then(|| {
                            last_snapshot.as_ref().and_then(|previous| {
                                pinyin_edit_span(
                                    &previous.text_snapshot,
                                    &snapshot.text_snapshot,
                                )
                            })
                        })
                        .flatten();
                    let line_changed = same_window
                        && last_snapshot.as_ref().is_some_and(|previous| {
                            previous.text_snapshot.line_text != snapshot.text_snapshot.line_text
                                || previous.text_snapshot.document_len_utf16
                                    != snapshot.text_snapshot.document_len_utf16
                        });
                    if !same_window {
                        last_pinyin_edit = None;
                    } else if let Some(span) = pinyin_span {
                        last_pinyin_edit = Some((Instant::now(), span));
                    } else if line_changed {
                        // A non-pinyin edit (CJK commit, paste, deletion elsewhere)
                        // ends the composition: drop the window so parked text
                        // responds immediately.
                        last_pinyin_edit = None;
                    }
                    let recent_pinyin_edit = last_pinyin_edit
                        .filter(|(at, _)| at.elapsed() <= RECENT_PINYIN_EDIT_WINDOW)
                        .map(|(_, span)| span);

                    // Skip IME switching while the user is composing. IMM32 cannot
                    // see TSF compositions, but the IME's candidate window is only
                    // visible during composition, no matter how long the user pauses.
                    let composing = is_ime_composing(snapshot.focus_hwnd as HWND)
                        || snapshot.text_snapshot.source == "vscode_extension_composing"
                        || is_ime_composition_ui_visible();
                    if composing {
                        last_composition_at = Some(Instant::now());
                        // Record only the start of a composition, not every
                        // keystroke: a broken composition shows up at the next
                        // non-composing poll, whose `prev` is the last live state.
                        if !was_composing {
                            if let (Some(logger), Some(previous)) =
                                (self.event_logger.as_deref(), last_snapshot.as_ref())
                            {
                                append_poll_trace(
                                    logger,
                                    Some(previous),
                                    &snapshot,
                                    None,
                                    recent_pinyin_edit,
                                    false,
                                );
                            }
                            was_composing = true;
                        }
                        last_snapshot = Some(snapshot);
                        thread::sleep(self.interval);
                        continue;
                    }
                    was_composing = false;

                    let mut transition = classify_snapshot_transition(
                        last_snapshot.as_ref(),
                        &snapshot,
                        suppressed_text_edit,
                        recent_pinyin_edit,
                    );
                    // UIA's TextEdit pattern is an IME-agnostic composition
                    // signal: when the focused control reports an active
                    // composition, a pending Emit is a text-heuristic false
                    // positive. Only consulted for the ambiguous case, so normal
                    // caret movement pays no cross-process UIA cost.
                    let mut uia_composition_blocked = false;
                    if transition == SnapshotTransition::Emit
                        && uia_composition_check_needed(&snapshot)
                        && is_uia_composition_active(snapshot.focus_hwnd as HWND)
                    {
                        transition = SnapshotTransition::Ignore;
                        uia_composition_blocked = true;
                    }
                    // Trace only decision-relevant polls. Focusing another window
                    // produces a burst of transient snapshots (empty line, missing
                    // text, UIA source flapping) that carry no diagnostic value.
                    let state_changed = last_snapshot
                        .as_ref()
                        .map_or(true, |previous| trace_state_changed(previous, &snapshot));
                    let near_miss = is_near_miss(&snapshot);
                    let trace_poll = match transition {
                        SnapshotTransition::Emit => true,
                        SnapshotTransition::SuppressedTextEdit => near_miss,
                        SnapshotTransition::Ignore => {
                            uia_composition_blocked || (state_changed && near_miss)
                        }
                    };
                    if trace_poll {
                        if let Some(logger) = self.event_logger.as_deref() {
                            append_poll_trace(
                                logger,
                                last_snapshot.as_ref(),
                                &snapshot,
                                Some(transition),
                                recent_pinyin_edit,
                                uia_composition_blocked,
                            );
                        }
                    }
                    if transition == SnapshotTransition::Emit {
                        // Chromium/TSF IMEs can report a stale mode after a
                        // manual toggle. Shortly after a composition, rewrite an
                        // "already english" result so the IME actually changes.
                        let force_english_rewrite = snapshot.text_snapshot.source
                            == "uia_text_pattern"
                            && last_composition_at
                                .is_some_and(|at| at.elapsed() <= RECENT_COMPOSITION_WINDOW);
                        print_snapshot(
                            &snapshot,
                            self.event_logger.as_deref(),
                            force_english_rewrite,
                        );
                    }
                    suppressed_text_edit = transition == SnapshotTransition::SuppressedTextEdit;
                    last_snapshot = Some(snapshot);
                }
                Err(error) => {
                    if last_error.as_ref() != Some(&error) {
                        println!();
                        println!("{}! watcher warning:{} {error}", COLOR_RED, STYLE_RESET);
                        last_error = Some(error);
                    }
                }
            }
            thread::sleep(self.interval);
        }

        Ok(())
    }

    #[allow(dead_code)]
    fn run_until<F>(&self, should_stop: F) -> Result<(), String>
    where
        F: Fn() -> bool,
    {
        println!(
            "{}smart-shift watcher started{}  polling={}ms",
            STYLE_BOLD,
            STYLE_RESET,
            self.interval.as_millis(),
        );

        let mut last_snapshot: Option<ForegroundSnapshot> = None;
        let mut last_error: Option<String> = None;
        let mut suppressed_text_edit = false;

        while !should_stop() {
            match capture_foreground_snapshot() {
                Ok(snapshot) => {
                    last_error = None;

                    if is_self_process(&snapshot.process_name) {
                        last_snapshot = Some(snapshot);
                        thread::sleep(self.interval);
                        continue;
                    }

                    // Extension debug lines are stored as their own log records.
                    let extension_events = take_vscode_recent_events();
                    if !extension_events.is_empty() {
                        if let Some(logger) = self.event_logger.as_deref() {
                            for event in extension_events {
                                let _ = logger.append_extension_event(&event);
                            }
                        }
                    }

                    // Skip IME switching if the user is actively composing
                    let composing = is_ime_composing(snapshot.focus_hwnd as HWND)
                        || snapshot.text_snapshot.source == "vscode_extension_composing"
                        || is_ime_composition_ui_visible();
                    if composing {
                        last_snapshot = Some(snapshot);
                        thread::sleep(self.interval);
                        continue;
                    }

                    let transition = classify_snapshot_transition_with_state(
                        last_snapshot.as_ref(),
                        &snapshot,
                        suppressed_text_edit,
                    );
                    if transition == SnapshotTransition::Emit {
                        print_snapshot(&snapshot, self.event_logger.as_deref(), false);
                    }
                    suppressed_text_edit = transition == SnapshotTransition::SuppressedTextEdit;
                    last_snapshot = Some(snapshot);
                }
                Err(error) => {
                    if last_error.as_ref() != Some(&error) {
                        println!();
                        println!("{}! watcher warning:{} {error}", COLOR_RED, STYLE_RESET);
                        last_error = Some(error);
                    }
                }
            }
            thread::sleep(self.interval);
        }

        Ok(())
    }
}

fn wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[allow(dead_code)]
pub fn show_error_dialog(title: &str, message: &str) {
    let title = wide_null(title);
    let message = wide_null(message);
    unsafe {
        let _ = MessageBoxW(
            None,
            PCWSTR(message.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}

const AUTOSTART_RUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const AUTOSTART_VALUE_NAME: &str = "smart-shift";

/// Registry Run value: a quoted executable path with no arguments, so boot
/// launches keep the panel hidden in the tray instead of opening the window.
fn format_autostart_value(exe_path: &str) -> String {
    format!("\"{exe_path}\"")
}

/// Registers or removes the per-user HKCU Run entry that launches smart-shift
/// at Windows startup. Writes the current executable path every time it is
/// enabled, so a moved or updated binary refreshes the entry on the next save.
pub fn set_launch_on_startup(enabled: bool) -> Result<(), String> {
    let subkey = wide_null(AUTOSTART_RUN_SUBKEY);
    let name = wide_null(AUTOSTART_VALUE_NAME);
    unsafe {
        if enabled {
            let exe = std::env::current_exe()
                .map_err(|e| format!("failed to locate the current executable: {e}"))?;
            let mut data = Vec::new();
            for unit in wide_null(&format_autostart_value(&exe.display().to_string())) {
                data.extend_from_slice(&unit.to_le_bytes());
            }
            let mut hkey = HKEY::default();
            let status = RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                Some(0),
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                None,
                &mut hkey,
                None,
            );
            if status.is_err() {
                return Err(format!("failed to open the registry Run key: {status:?}"));
            }
            let status = RegSetValueExW(hkey, PCWSTR(name.as_ptr()), Some(0), REG_SZ, Some(&data));
            let _ = RegCloseKey(hkey);
            if status.is_err() {
                return Err(format!(
                    "failed to write the registry Run value: {status:?}"
                ));
            }
            Ok(())
        } else {
            let mut hkey = HKEY::default();
            let status = RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                Some(0),
                KEY_WRITE,
                &mut hkey,
            );
            if status.is_err() {
                // The Run key or its path is gone; the entry is already absent.
                return Ok(());
            }
            let status = RegDeleteValueW(hkey, PCWSTR(name.as_ptr()));
            let _ = RegCloseKey(hkey);
            if status.is_err() && status != ERROR_FILE_NOT_FOUND {
                return Err(format!(
                    "failed to remove the registry Run value: {status:?}"
                ));
            }
            Ok(())
        }
    }
}

fn classify_snapshot_transition_with_state(
    previous: Option<&ForegroundSnapshot>,
    current: &ForegroundSnapshot,
    suppressed_text_edit: bool,
) -> SnapshotTransition {
    classify_snapshot_transition(previous, current, suppressed_text_edit, None)
}

/// `recent_pinyin_edit` is the span of the last pinyin-style edit when it
/// happened within `RECENT_PINYIN_EDIT_WINDOW`; the caret sits in live IME
/// composition only when its pinyin run overlaps that span. RichEdit controls
/// expose the composition string in their text buffer, so position + recency is
/// what separates live pinyin from parked committed text elsewhere on the line.
fn classify_snapshot_transition(
    previous: Option<&ForegroundSnapshot>,
    current: &ForegroundSnapshot,
    suppressed_text_edit: bool,
    recent_pinyin_edit: Option<(usize, usize)>,
) -> SnapshotTransition {
    let Some(previous) = previous else {
        return SnapshotTransition::Emit;
    };

    if previous.foreground_hwnd != current.foreground_hwnd
        || previous.focus_hwnd != current.focus_hwnd
        || previous.focus_class != current.focus_class
    {
        return SnapshotTransition::Emit;
    }

    let previous_text = &previous.text_snapshot;
    let current_text = &current.text_snapshot;
    let cursor_changed = previous_text.selection_start_utf16 != current_text.selection_start_utf16
        || previous_text.selection_end_utf16 != current_text.selection_end_utf16
        || previous_text.line_index != current_text.line_index
        || previous_text.line_cursor_utf16 != current_text.line_cursor_utf16
        || previous_text.line_cursor_chars != current_text.line_cursor_chars;

    // A text-source change is not a relocation: extraction can flip between
    // win32_edit and UIA while an IME edit is in flight, and an unconditional
    // Emit would bypass typing/composition suppression and switch mid-pinyin.
    // App and window switches already Emit through the handle checks above.

    // Window titles can be derived from document content and updated a poll later:
    // Notepad names an unsaved document's first line after its text, so every
    // keystroke on that line changes the title. A title change only signals a
    // document switch when the visible line was replaced rather than edited in
    // place; otherwise it must not re-classify the caret context.
    let title_switch = previous.foreground_title != current.foreground_title
        && previous_text.line_text != current_text.line_text
        && !looks_like_typing(previous_text, current_text)
        && !looks_like_ime_composition(previous_text, current_text)
        && !looks_like_text_edit(previous_text, current_text)
        && !looks_like_deletion(previous_text, current_text)
        && !looks_like_blank_line_input_edit(previous_text, current_text);

    if previous_text.document_len_utf16 != current_text.document_len_utf16 {
        if whitespace_insertion_switches_mode(previous_text, current_text, current.ime_mode) {
            return SnapshotTransition::Emit;
        }

        if deletion_switches_mode(previous_text, current_text) {
            return SnapshotTransition::Emit;
        }

        if looks_like_text_edit(previous_text, current_text) {
            return SnapshotTransition::SuppressedTextEdit;
        }

        if title_switch {
            return SnapshotTransition::Emit;
        }

        // The ChatGPT/Codex composer exposes its placeholder as a text line while
        // empty. Typing the first character replaces that line and also shifts the
        // reported line index, which would otherwise look like a line relocation.
        // A caret that ends up at the end of replaced text is an edit at the caret,
        // not a move to another line.
        if previous_text.line_text != current_text.line_text
            && caret_at_line_end(current_text)
        {
            return SnapshotTransition::Ignore;
        }

        if previous_text.line_index != current_text.line_index {
            return SnapshotTransition::Emit;
        }

        // Chromium UIA can report fluctuating document lengths due to ghost character
        // noise even when no actual edit occurred. If the line text is unchanged and
        // the cursor has moved, treat it as a genuine cursor relocation.
        if previous_text.line_text == current_text.line_text && cursor_changed {
            return SnapshotTransition::Emit;
        }

        return SnapshotTransition::Ignore;
    }

    if suppressed_text_edit && looks_like_newline_followup(previous_text, current_text) {
        return SnapshotTransition::Ignore;
    }

    if previous_text.line_text != current_text.line_text {
        if whitespace_insertion_switches_mode(previous_text, current_text, current.ime_mode) {
            return SnapshotTransition::Emit;
        }

        // Detect typing: if line text changed in a way consistent with inserting
        // a character at the cursor position, suppress the switch.
        if looks_like_typing(previous_text, current_text) {
            return SnapshotTransition::Ignore;
        }

        // Detect IME composition: if the previous line text is a prefix of the current
        // line text and the inserted part is lowercase ASCII (pinyin input), suppress.
        if looks_like_ime_composition(previous_text, current_text) {
            return SnapshotTransition::Ignore;
        }

        if looks_like_blank_line_input_edit(previous_text, current_text) {
            return SnapshotTransition::Ignore;
        }

        if title_switch {
            return SnapshotTransition::Emit;
        }

        // A text mutation on the same line is an edit (typing, IME composition
        // preview, or a placeholder/tooltip replacing the line), never a cursor
        // relocation. WebView2/Chromium keeps document_len constant in these
        // cases, so the length checks above cannot classify them as edits.
        if previous_text.line_index == current_text.line_index {
            return SnapshotTransition::Ignore;
        }

        return if cursor_changed {
            SnapshotTransition::Emit
        } else {
            SnapshotTransition::Ignore
        };
    }

    // Only a text-position change is a relocation. The system caret rect from
    // GetGUIThreadInfo lags behind IME composition updates; treating that
    // catch-up as a cursor move re-classified live pinyin and switched to English.
    if cursor_changed {
        // Safety net: if the caret touches a pinyin block that is being typed right
        // now, suppress switching even when only the cursor moved (Microsoft Pinyin
        // keeps the caret inside the composition and Left/Right moves it, and
        // selection ranges can change mid-composition). Recency is the only signal:
        // a parked lowercase run is ordinary committed text even when CJK surrounds
        // it, and the neighbouring character does not matter (CJK, digit, space,
        // punctuation, emoji). This replaces the old unconditional CJK-adjacency
        // heuristic, which swallowed deliberate cursor moves inside committed
        // mixed lines (e.g. "这三个bug好像").
        // IME composition only exists while the IME is in Chinese mode; in English
        // mode the same lowercase text is committed input, so moves must emit.
        // Suppress only when the caret's pinyin run overlaps the span that was
        // just edited: pinyin typed elsewhere on the line must not swallow moves.
        if current.ime_mode != Some(InputMode::English) {
            if let (Some(span), Some(run)) = (
                recent_pinyin_edit,
                pinyin_run_at_caret(&current_text.line_text, current_text.line_cursor_chars),
            ) {
                if span_touches_run(span, run) {
                    return SnapshotTransition::Ignore;
                }
            }
        }

        // Detect UIA lag where cursor jumps from end-of-line to start but line_index didn't update.
        // This happens in some editors when moving across a newline; ignoring prevents
        // re-classifying the old line content after the cursor has already left.
        if previous_text.line_index == current_text.line_index
            && previous_text.line_text == current_text.line_text
            && previous_text.line_cursor_chars == previous_text.line_text.chars().count()
            && current_text.line_cursor_chars == 0
        {
            return SnapshotTransition::Ignore;
        }
        SnapshotTransition::Emit
    } else {
        SnapshotTransition::Ignore
    }
}

fn looks_like_text_edit(previous: &TextSnapshot, current: &TextSnapshot) -> bool {
    let document_delta = current.document_len_utf16 as isize - previous.document_len_utf16 as isize;
    let selection_start_delta =
        current.selection_start_utf16 as isize - previous.selection_start_utf16 as isize;
    let selection_end_delta =
        current.selection_end_utf16 as isize - previous.selection_end_utf16 as isize;

    selection_start_delta == document_delta && selection_end_delta == document_delta
}

fn caret_at_line_end(snapshot: &TextSnapshot) -> bool {
    snapshot.line_cursor_chars == snapshot.line_text.chars().count()
}

/// Typing a space at a language seam is an intentional exception to "edits never
/// trigger": after the space the caret sits next to the other language, so the
/// decision is re-evaluated as if the caret had been moved there.
fn whitespace_insertion_switches_mode(
    previous: &TextSnapshot,
    current: &TextSnapshot,
    current_mode: Option<InputMode>,
) -> bool {
    if !is_whitespace_insertion_at_caret(previous, current) {
        return false;
    }

    match classify_snapshot(current) {
        Ok(decision) => decision.mode.is_some() && decision.mode != current_mode,
        Err(_) => false,
    }
}

fn is_whitespace_insertion_at_caret(previous: &TextSnapshot, current: &TextSnapshot) -> bool {
    if previous.line_index != current.line_index {
        return false;
    }

    let prev_chars: Vec<char> = previous.line_text.chars().collect();
    let curr_chars: Vec<char> = current.line_text.chars().collect();
    if curr_chars.len() <= prev_chars.len() {
        return false;
    }

    let inserted_len = curr_chars.len() - prev_chars.len();
    let insert_at = previous.line_cursor_chars;
    if insert_at > prev_chars.len()
        || current.line_cursor_chars != insert_at + inserted_len
        || curr_chars[..insert_at] != prev_chars[..insert_at]
        || curr_chars[insert_at + inserted_len..] != prev_chars[insert_at..]
    {
        return false;
    }

    curr_chars[insert_at..insert_at + inserted_len]
        .iter()
        .all(|ch| ch.is_whitespace())
}

/// Deleting at the caret is normally an edit and never triggers. The exception,
/// symmetric to the whitespace rule: the deletion must change the language at
/// the caret (the caret crosses a language boundary). Whether that needs an IME
/// write is decided by the switch path, which also handles a stale Chromium/TSF
/// mode readback. Deleting a punctuator or character that leaves the caret
/// language unchanged stays an edit. Deleting lowercase ASCII / apostrophes stays
/// suppressed while a pinyin run still touches the caret (indistinguishable from
/// editing a composition); once that run is gone the deletion may re-classify.
fn deletion_switches_mode(previous: &TextSnapshot, current: &TextSnapshot) -> bool {
    if !is_caret_deletion(previous, current) {
        return false;
    }

    let Ok(previous_decision) = classify_snapshot(previous) else {
        return false;
    };
    let Ok(current_decision) = classify_snapshot(current) else {
        return false;
    };

    current_decision.mode.is_some() && current_decision.mode != previous_decision.mode
}

fn is_caret_deletion(previous: &TextSnapshot, current: &TextSnapshot) -> bool {
    if previous.line_index != current.line_index {
        return false;
    }

    let prev_chars: Vec<char> = previous.line_text.chars().collect();
    let curr_chars: Vec<char> = current.line_text.chars().collect();
    if curr_chars.len() >= prev_chars.len() {
        return false;
    }

    let common_prefix_len = prev_chars
        .iter()
        .zip(curr_chars.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let max_suffix = (prev_chars.len() - common_prefix_len).min(curr_chars.len() - common_prefix_len);
    let common_suffix_len = if max_suffix > 0 {
        prev_chars[prev_chars.len() - max_suffix..]
            .iter()
            .zip(curr_chars[curr_chars.len() - max_suffix..].iter())
            .rev()
            .take_while(|(a, b)| a == b)
            .count()
    } else {
        0
    };

    let removed = &prev_chars[common_prefix_len..prev_chars.len() - common_suffix_len];
    if removed.is_empty() {
        return false;
    }

    let is_pinyin_char = |ch: char| ch.is_ascii_lowercase() || ch == '\'';
    // A lowercase deletion is only ambiguous while a pinyin run still touches
    // the caret. If the run is gone (e.g. deleting the last letter next to CJK),
    // it cannot be a composition edit and may re-classify like a caret move.
    if removed.iter().all(|&ch| is_pinyin_char(ch))
        && pinyin_run_at_caret(&current.line_text, current.line_cursor_chars).is_some()
    {
        return false;
    }

    // Backspace leaves the caret after the removed span (start + len), Delete
    // before it; both land on the removal point. Deleting a selection also
    // collapses to the removal point.
    let deletion_at = common_prefix_len;
    let prev_caret = previous.line_cursor_chars;
    let caret_at_deletion = current.line_cursor_chars == deletion_at;
    let caret_at_edge = prev_caret == deletion_at + removed.len()
        || prev_caret == deletion_at
        || previous.selection_start_utf16 != previous.selection_end_utf16;
    caret_at_deletion && caret_at_edge
}

fn looks_like_newline_followup(previous: &TextSnapshot, current: &TextSnapshot) -> bool {
    if current.line_index != previous.line_index + 1 {
        return false;
    }

    if current.line_cursor_utf16 != 0 || current.line_cursor_chars != 0 {
        return false;
    }

    if !current.line_text.trim().is_empty() {
        return false;
    }

    let previous_line_len_utf16 = previous.line_text.encode_utf16().count();
    let previous_line_len_chars = previous.line_text.chars().count();

    previous.line_cursor_utf16 == previous_line_len_utf16
        && previous.line_cursor_chars == previous_line_len_chars
        && current.selection_start_utf16 >= previous.selection_start_utf16
        && current.selection_end_utf16 >= previous.selection_end_utf16
}

fn looks_like_blank_line_input_edit(previous: &TextSnapshot, current: &TextSnapshot) -> bool {
    previous.line_index == current.line_index
        && is_weak_signal_line(previous)
        && !current.line_text.trim().is_empty()
        && current.selection_start_utf16 >= previous.selection_start_utf16
        && current.selection_end_utf16 >= previous.selection_end_utf16
        && current.line_cursor_utf16 >= previous.line_cursor_utf16
        && current.line_cursor_chars >= previous.line_cursor_chars
}

/// Detect if the line text change looks like typing (inserting a character at cursor position).
/// This prevents IME switching when the user is actively typing.
fn looks_like_typing(previous: &TextSnapshot, current: &TextSnapshot) -> bool {
    // Must be on the same line
    if previous.line_index != current.line_index {
        return false;
    }

    let prev_chars: Vec<char> = previous.line_text.chars().collect();
    let curr_chars: Vec<char> = current.line_text.chars().collect();

    // Current line should be exactly 1 character longer than previous
    if curr_chars.len() != prev_chars.len() + 1 {
        return false;
    }

    // Cursor should have moved forward by exactly 1 character
    if current.line_cursor_chars != previous.line_cursor_chars + 1 {
        return false;
    }

    // The insertion point should be at the previous cursor position
    let insert_pos = previous.line_cursor_chars;
    if insert_pos > prev_chars.len() {
        return false;
    }

    // Check that the new line is the old line with a character inserted at cursor position
    // Before insertion: prev_chars[..insert_pos] + prev_chars[insert_pos..]
    // After insertion:  curr_chars[..insert_pos] + curr_chars[insert_pos] + curr_chars[insert_pos+1..]
    // So: curr_chars[..insert_pos] == prev_chars[..insert_pos]
    //     curr_chars[insert_pos+1..] == prev_chars[insert_pos..]
    let prefix_matches = curr_chars[..insert_pos] == prev_chars[..insert_pos];
    let suffix_matches = curr_chars[insert_pos + 1..] == prev_chars[insert_pos..];

    prefix_matches && suffix_matches
}

/// Detect if the line change looks like deleting a span at the caret
/// (Backspace/Delete or removing a selection). Used to keep edits from being
/// mistaken for document switches when the window title follows content.
fn looks_like_deletion(previous: &TextSnapshot, current: &TextSnapshot) -> bool {
    if previous.line_index != current.line_index {
        return false;
    }

    let prev_chars: Vec<char> = previous.line_text.chars().collect();
    let curr_chars: Vec<char> = current.line_text.chars().collect();
    if curr_chars.len() >= prev_chars.len() {
        return false;
    }

    let common_prefix_len = prev_chars
        .iter()
        .zip(curr_chars.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let max_suffix = (prev_chars.len() - common_prefix_len).min(curr_chars.len() - common_prefix_len);
    let common_suffix_len = if max_suffix > 0 {
        prev_chars[prev_chars.len() - max_suffix..]
            .iter()
            .zip(curr_chars[curr_chars.len() - max_suffix..].iter())
            .rev()
            .take_while(|(a, b)| a == b)
            .count()
    } else {
        0
    };

    let removed_len = prev_chars.len() - common_prefix_len - common_suffix_len;
    if removed_len == 0 {
        return false;
    }

    // Backspace leaves the caret after the removed span, Delete leaves it before.
    previous.line_cursor_chars == common_prefix_len + removed_len
        || previous.line_cursor_chars == common_prefix_len
        || previous.selection_start_utf16 != previous.selection_end_utf16
}

/// Character span (in the current line) of a pinyin-style edit: the changed
/// region is confined to lowercase ASCII / apostrophe characters, as happens
/// when typing pinyin, revising the composition, or backspacing inside it.
/// Pastes and CJK commits do not count. The span lets the watcher suppress
/// caret moves only inside the pinyin block that is actually being typed,
/// instead of anywhere on the line.
fn pinyin_edit_span(
    previous: &TextSnapshot,
    current: &TextSnapshot,
) -> Option<(usize, usize)> {
    if previous.line_index != current.line_index || previous.line_text == current.line_text {
        return None;
    }

    let prev_chars: Vec<char> = previous.line_text.chars().collect();
    let curr_chars: Vec<char> = current.line_text.chars().collect();

    let common_prefix_len = prev_chars
        .iter()
        .zip(curr_chars.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let max_suffix = (prev_chars.len() - common_prefix_len).min(curr_chars.len() - common_prefix_len);
    let common_suffix_len = if max_suffix > 0 {
        prev_chars[prev_chars.len() - max_suffix..]
            .iter()
            .zip(curr_chars[curr_chars.len() - max_suffix..].iter())
            .rev()
            .take_while(|(a, b)| a == b)
            .count()
    } else {
        0
    };

    let prev_changed = &prev_chars[common_prefix_len..prev_chars.len() - common_suffix_len];
    let curr_changed = &curr_chars[common_prefix_len..curr_chars.len() - common_suffix_len];
    if prev_changed.is_empty() && curr_changed.is_empty() {
        return None;
    }

    let is_pinyin_char = |ch: char| ch.is_ascii_lowercase() || ch == '\'';
    if !prev_changed.iter().all(|&ch| is_pinyin_char(ch))
        || !curr_changed.iter().all(|&ch| is_pinyin_char(ch))
    {
        return None;
    }

    // An IME commit strips the separator apostrophes: "e'e'e'e" -> "eeee".
    // That ends the composition; it must not extend the live-pinyin window
    // (Chrome's address bar showed a 3 s dead zone after Enter for this reason).
    if prev_changed.contains(&'\'')
        && !curr_changed.is_empty()
        && !curr_changed.contains(&'\'')
    {
        return None;
    }

    Some((
        common_prefix_len,
        common_prefix_len + curr_changed.len(),
    ))
}

/// True when the pinyin run at the caret overlaps the recently edited span.
/// A zero-length span (backspace inside the composition) counts as a point.
fn span_touches_run(span: (usize, usize), run: (usize, usize)) -> bool {
    if span.0 == span.1 {
        run.0 <= span.0 && span.0 <= run.1
    } else {
        run.0 < span.1 && run.1 > span.0
    }
}

/// Detect if the line text change looks like IME composition (pinyin input)
/// or IME commit (pinyin replaced by CJK characters).
///
/// Composition cases (current longer than previous):
/// - "变成中文" → "变成ces中文" (inserted "ces" before "中文")
/// - Also handles IME composition preview where the cursor stays at the insertion
///   start (e.g. Microsoft Pinyin in VS Code).
///
/// Commit case (pinyin replaced by CJK):
/// - "变成ces中文" → "变成测试中文" ("ces" replaced by "测试")
fn looks_like_ime_composition(previous: &TextSnapshot, current: &TextSnapshot) -> bool {
    // Must be on the same line
    if previous.line_index != current.line_index {
        return false;
    }

    let prev_chars: Vec<char> = previous.line_text.chars().collect();
    let curr_chars: Vec<char> = current.line_text.chars().collect();

    let prev_len = prev_chars.len();
    let curr_len = curr_chars.len();

    // Case 1-3: insertion (current longer than previous)
    if curr_len > prev_len {
        let inserted_count = curr_len - prev_len;
        let cursor = current.line_cursor_chars;
        let prev_cursor = previous.line_cursor_chars;

        // Case 1: cursor moved to end of insertion (normal typing / some IMEs)
        if cursor == prev_cursor + inserted_count {
            let insert_start = prev_cursor;
            if insert_start <= prev_len
                && curr_chars[..insert_start] == prev_chars[..insert_start]
                && curr_chars[cursor..] == prev_chars[insert_start..]
            {
                let inserted = &curr_chars[insert_start..cursor];
                return !inserted.is_empty()
                    && inserted.iter().all(|&ch| ch.is_ascii_lowercase() || ch == '\'');
            }
        }

        // Case 2: cursor stayed at insertion start (IME composition preview)
        if cursor == prev_cursor {
            if cursor <= prev_len
                && curr_chars[..cursor] == prev_chars[..cursor]
                && curr_chars[cursor + inserted_count..] == prev_chars[cursor..]
            {
                let inserted = &curr_chars[cursor..cursor + inserted_count];
                return !inserted.is_empty()
                    && inserted.iter().all(|&ch| ch.is_ascii_lowercase() || ch == '\'');
            }
        }

        // Case 3: cursor is inside the inserted block (some IMEs place cursor
        // within the composition string rather than at start or end).
        if cursor > prev_cursor && cursor < prev_cursor + inserted_count {
            let insert_start = prev_cursor;
            if insert_start <= prev_len
                && curr_chars[..insert_start] == prev_chars[..insert_start]
                && curr_chars[prev_cursor + inserted_count..] == prev_chars[insert_start..]
            {
                let inserted = &curr_chars[insert_start..prev_cursor + inserted_count];
                return !inserted.is_empty()
                    && inserted.iter().all(|&ch| ch.is_ascii_lowercase() || ch == '\'');
            }
        }
    }

    // Case 4: IME commit — pinyin replaced by CJK characters.
    // For example: "ces" → "测试", "ce'shi" → "测试", "ces" → "测试一下"
    let common_prefix_len = prev_chars
        .iter()
        .zip(curr_chars.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let max_suffix = (prev_len - common_prefix_len).min(curr_len - common_prefix_len);
    let common_suffix_len = if max_suffix > 0 {
        prev_chars[prev_len - max_suffix..]
            .iter()
            .zip(curr_chars[curr_len - max_suffix..].iter())
            .rev()
            .take_while(|(a, b)| a == b)
            .count()
    } else {
        0
    };

    if common_prefix_len + common_suffix_len <= prev_len
        && common_prefix_len + common_suffix_len <= curr_len
    {
        let prev_changed = &prev_chars[common_prefix_len..prev_len - common_suffix_len];
        let curr_changed = &curr_chars[common_prefix_len..curr_len - common_suffix_len];

        let left_is_cjk = common_prefix_len > 0
            && is_cjk(prev_chars[common_prefix_len - 1]);
        let right_is_cjk = common_suffix_len > 0
            && is_cjk(prev_chars[prev_len - common_suffix_len]);

        if !prev_changed.is_empty()
            && prev_changed.iter().all(|&ch| ch.is_ascii_lowercase() || ch == '\'')
            && !curr_changed.is_empty()
            && curr_changed.iter().all(|&ch| is_cjk(ch))
            && (left_is_cjk || right_is_cjk)
        {
            return true;
        }
    }

    false
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF
            | 0x3400..=0x4DBF
            | 0x20000..=0x2A6DF
            | 0x2A700..=0x2B73F
            | 0x2B740..=0x2B81F
            | 0x2B820..=0x2CEAF
            | 0xF900..=0xFAFF
            | 0x2F800..=0x2FA1F
    )
}

/// Character span of the lowercase ASCII / apostrophe run touching the caret.
fn pinyin_run_at_caret(line_text: &str, cursor_chars: usize) -> Option<(usize, usize)> {
    let chars: Vec<char> = line_text.chars().collect();
    let cursor = cursor_chars.min(chars.len());

    let is_pinyin_char = |ch: char| ch.is_ascii_lowercase() || ch == '\'';

    let mut start = cursor;
    while start > 0 && is_pinyin_char(chars[start - 1]) {
        start -= 1;
    }
    let mut end = cursor;
    while end < chars.len() && is_pinyin_char(chars[end]) {
        end += 1;
    }

    if start == end {
        None
    } else {
        Some((start, end))
    }
}

fn is_weak_signal_line(snapshot: &TextSnapshot) -> bool {
    snapshot.line_text.trim().is_empty() || is_placeholder_only_uia_line(snapshot)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ForegroundSnapshot {
    foreground_hwnd: isize,
    foreground_title: String,
    process_name: String,
    thread_id: u32,
    focus_hwnd: isize,
    focus_class: String,
    ime_mode: Option<InputMode>,
    ime_error: Option<String>,
    caret_hwnd: isize,
    caret_left: i32,
    caret_top: i32,
    caret_right: i32,
    caret_bottom: i32,
    text_snapshot: TextSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TextSnapshot {
    source: &'static str,
    document_len_utf16: usize,
    selection_start_utf16: usize,
    selection_end_utf16: usize,
    line_index: usize,
    line_cursor_utf16: usize,
    line_cursor_chars: usize,
    line_text: String,
    attempts: Vec<TextReadAttempt>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TextReadAttempt {
    source: &'static str,
    result: TextReadResult,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TextReadResult {
    Unsupported(&'static str),
    Failed(&'static str),
}

fn capture_foreground_snapshot() -> Result<ForegroundSnapshot, String> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_null() {
        return Err("GetForegroundWindow returned null".to_string());
    }

    let title = window_title(hwnd);
    let mut process_id = 0u32;
    let thread_id = unsafe { GetWindowThreadProcessId(hwnd, &mut process_id) };
    if thread_id == 0 {
        return Err("GetWindowThreadProcessId failed".to_string());
    }

    let mut gui_info = GUITHREADINFO::default();
    gui_info.cbSize = size_of::<GUITHREADINFO>() as u32;
    let ok = unsafe { GetGUIThreadInfo(thread_id, &mut gui_info) };
    if ok == 0 {
        return Err("GetGUIThreadInfo failed".to_string());
    }

    let focus_hwnd = gui_info.hwndFocus;
    let focus_class = if focus_hwnd.is_null() {
        String::new()
    } else {
        class_name(focus_hwnd)
    };
    let process_name = process_name(process_id).unwrap_or_default();

    let text_snapshot = capture_text_snapshot(focus_hwnd, &focus_class, &process_name, &title);
    let ime_target_hwnd = resolve_ime_target_hwnd(hwnd, focus_hwnd);
    let (ime_mode, ime_error) = match read_ime_mode(ime_target_hwnd) {
        Ok(mode) => (Some(mode), None),
        Err(error) => (None, Some(error)),
    };

    Ok(ForegroundSnapshot {
        foreground_hwnd: hwnd as isize,
        foreground_title: title,
        process_name,
        thread_id,
        focus_hwnd: focus_hwnd as isize,
        focus_class: focus_class.clone(),
        ime_mode,
        ime_error,
        caret_hwnd: gui_info.hwndCaret as isize,
        caret_left: gui_info.rcCaret.left,
        caret_top: gui_info.rcCaret.top,
        caret_right: gui_info.rcCaret.right,
        caret_bottom: gui_info.rcCaret.bottom,
        text_snapshot,
    })
}

fn current_ime_target_hwnd() -> Result<HWND, String> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_null() {
        return Err("GetForegroundWindow returned null".to_string());
    }

    let mut process_id = 0u32;
    let thread_id = unsafe { GetWindowThreadProcessId(hwnd, &mut process_id) };
    if thread_id == 0 {
        return Err("GetWindowThreadProcessId failed".to_string());
    }

    let mut gui_info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..GUITHREADINFO::default()
    };
    let ok = unsafe { GetGUIThreadInfo(thread_id, &mut gui_info) };
    if ok == 0 {
        return Err("GetGUIThreadInfo failed".to_string());
    }

    Ok(resolve_ime_target_hwnd(hwnd, gui_info.hwndFocus))
}

fn resolve_ime_target_hwnd(foreground_hwnd: HWND, focus_hwnd: HWND) -> HWND {
    if focus_hwnd.is_null() {
        foreground_hwnd
    } else {
        focus_hwnd
    }
}

fn read_ime_mode(target_hwnd: HWND) -> Result<InputMode, String> {
    let is_open = read_ime_open_status(target_hwnd)?;
    if !is_open {
        return Ok(InputMode::English);
    }

    match read_ime_conversion_status_via_default_window(target_hwnd)
        .or_else(|_| read_ime_conversion_status(target_hwnd))
    {
        Ok(conversion_mode) => Ok(input_mode_from_conversion_status(conversion_mode)),
        Err(_) => Ok(InputMode::Chinese),
    }
}

fn write_ime_mode(target_hwnd: HWND, mode: InputMode) -> Result<(), String> {
    let desired_open = ime_open_status_for_mode(mode);
    let desired_conversion_mode = ime_conversion_status_for_mode(mode);
    let mut last_error = None;

    match with_ime_context(target_hwnd, |himc| {
        let set_ok = unsafe { ImmSetOpenStatus(himc, desired_open as i32) };
        if set_ok == 0 {
            return Err(format!(
                "ImmSetOpenStatus failed for hwnd=0x{:X} mode={mode}",
                target_hwnd as isize
            ));
        }

        Ok(())
    }) {
        Ok(()) => {
            if verify_ime_mode(target_hwnd, mode).is_ok() {
                return Ok(());
            }
        }
        Err(error) => last_error = Some(error),
    }

    match write_ime_conversion_status_via_default_window(target_hwnd, desired_conversion_mode) {
        Ok(()) => {
            if verify_ime_mode(target_hwnd, mode).is_ok() {
                return Ok(());
            }
        }
        Err(error) => last_error = Some(error),
    }

    match write_ime_conversion_status(target_hwnd, desired_conversion_mode) {
        Ok(()) => {
            if verify_ime_mode(target_hwnd, mode).is_ok() {
                return Ok(());
            }
        }
        Err(error) => last_error = Some(error),
    }

    match write_ime_open_status_via_default_window(target_hwnd, desired_open) {
        Ok(()) => {
            if verify_ime_mode(target_hwnd, mode).is_ok() {
                Ok(())
            } else {
                Err(format!(
                    "IME mode verification failed after WM_IME_CONTROL for hwnd=0x{:X}",
                    target_hwnd as isize
                ))
            }
        }
        Err(error) => {
            if verify_ime_mode(target_hwnd, mode).is_ok() {
                Ok(())
            } else {
                let context = last_error
                    .map(|previous| format!("; previous_error={previous}"))
                    .unwrap_or_default();
                Err(format!("{error}{context}"))
            }
        }
    }
}

fn read_ime_open_status(target_hwnd: HWND) -> Result<bool, String> {
    if let Ok(is_open) = with_ime_context(target_hwnd, |himc| {
        Ok(unsafe { ImmGetOpenStatus(himc) != 0 })
    }) {
        return Ok(is_open);
    }

    read_ime_open_status_via_default_window(target_hwnd)
}

fn read_ime_open_status_via_default_window(target_hwnd: HWND) -> Result<bool, String> {
    let default_ime_hwnd = unsafe { ImmGetDefaultIMEWnd(target_hwnd) };
    if default_ime_hwnd.is_null() {
        return Err(format!(
            "ImmGetContext returned null and ImmGetDefaultIMEWnd returned null for hwnd=0x{:X}",
            target_hwnd as isize
        ));
    }

    let result = unsafe { SendMessageW(default_ime_hwnd, WM_IME_CONTROL, IMC_GETOPENSTATUS, 0) };
    Ok(result != 0)
}

fn write_ime_open_status_via_default_window(
    target_hwnd: HWND,
    desired_open: bool,
) -> Result<(), String> {
    let default_ime_hwnd = unsafe { ImmGetDefaultIMEWnd(target_hwnd) };
    if default_ime_hwnd.is_null() {
        return Err(format!(
            "ImmGetContext returned null and ImmGetDefaultIMEWnd returned null for hwnd=0x{:X}",
            target_hwnd as isize
        ));
    }

    let result = unsafe {
        SendMessageW(
            default_ime_hwnd,
            WM_IME_CONTROL,
            IMC_SETOPENSTATUS,
            desired_open as isize,
        )
    };
    if result == 0 {
        return Err(format!(
            "WM_IME_CONTROL IMC_SETOPENSTATUS failed for hwnd=0x{:X}",
            target_hwnd as isize
        ));
    }

    Ok(())
}

fn read_ime_conversion_status_via_default_window(target_hwnd: HWND) -> Result<Dword, String> {
    let default_ime_hwnd = unsafe { ImmGetDefaultIMEWnd(target_hwnd) };
    if default_ime_hwnd.is_null() {
        return Err(format!(
            "ImmGetDefaultIMEWnd returned null for hwnd=0x{:X}",
            target_hwnd as isize
        ));
    }

    let result =
        unsafe { SendMessageW(default_ime_hwnd, WM_IME_CONTROL, IMC_GETCONVERSIONMODE, 0) };
    Ok(result as Dword)
}

fn write_ime_conversion_status_via_default_window(
    target_hwnd: HWND,
    desired_conversion_mode: Dword,
) -> Result<(), String> {
    let default_ime_hwnd = unsafe { ImmGetDefaultIMEWnd(target_hwnd) };
    if default_ime_hwnd.is_null() {
        return Err(format!(
            "ImmGetDefaultIMEWnd returned null for hwnd=0x{:X}",
            target_hwnd as isize
        ));
    }

    let result = unsafe {
        SendMessageW(
            default_ime_hwnd,
            WM_IME_CONTROL,
            IMC_SETCONVERSIONMODE,
            desired_conversion_mode as LPARAM,
        )
    };
    if result == 0 {
        return Err(format!(
            "WM_IME_CONTROL IMC_SETCONVERSIONMODE failed for hwnd=0x{:X}",
            target_hwnd as isize
        ));
    }

    Ok(())
}

fn read_ime_conversion_status(target_hwnd: HWND) -> Result<Dword, String> {
    with_ime_context(target_hwnd, |himc| {
        let mut conversion = 0u32;
        let mut sentence = 0u32;
        let ok = unsafe { ImmGetConversionStatus(himc, &mut conversion, &mut sentence) };
        if ok == 0 {
            return Err(format!(
                "ImmGetConversionStatus failed for hwnd=0x{:X}",
                target_hwnd as isize
            ));
        }

        Ok(conversion)
    })
}

fn write_ime_conversion_status(
    target_hwnd: HWND,
    desired_conversion_mode: Dword,
) -> Result<(), String> {
    with_ime_context(target_hwnd, |himc| {
        let mut conversion = 0u32;
        let mut sentence = 0u32;
        let get_ok = unsafe { ImmGetConversionStatus(himc, &mut conversion, &mut sentence) };
        if get_ok == 0 {
            return Err(format!(
                "ImmGetConversionStatus failed for hwnd=0x{:X}",
                target_hwnd as isize
            ));
        }

        let next_conversion =
            (conversion & !IME_CMODE_NATIVE) | (desired_conversion_mode & IME_CMODE_NATIVE);
        let set_ok = unsafe { ImmSetConversionStatus(himc, next_conversion, sentence) };
        if set_ok == 0 {
            return Err(format!(
                "ImmSetConversionStatus failed for hwnd=0x{:X}",
                target_hwnd as isize
            ));
        }

        Ok(())
    })
}

fn verify_ime_mode(target_hwnd: HWND, expected_mode: InputMode) -> Result<(), String> {
    match read_ime_mode(target_hwnd) {
        Ok(mode) if mode == expected_mode => Ok(()),
        Ok(mode) => Err(format!(
            "IME mode verification failed for hwnd=0x{:X}: expected={expected_mode} actual={mode}",
            target_hwnd as isize
        )),
        Err(error) => Err(format!("IME mode verification read failed: {error}")),
    }
}

fn with_ime_context<T, F>(target_hwnd: HWND, operation: F) -> Result<T, String>
where
    F: FnOnce(*mut c_void) -> Result<T, String>,
{
    let himc = unsafe { ImmGetContext(target_hwnd) };
    if himc.is_null() {
        return Err(format!(
            "ImmGetContext returned null for hwnd=0x{:X}",
            target_hwnd as isize
        ));
    }

    let result = operation(himc);
    let release_ok = unsafe { ImmReleaseContext(target_hwnd, himc) };
    if release_ok == 0 {
        return Err(format!(
            "ImmReleaseContext failed for hwnd=0x{:X}",
            target_hwnd as isize
        ));
    }

    result
}

/// Check if the IME is currently in composition state (user is typing pinyin, etc.)
/// Uses ImmGetCompositionStringW with GCS_COMPSTR to detect active composition.
fn is_ime_composing(target_hwnd: HWND) -> bool {
    with_ime_context(target_hwnd, |himc| {
        // GetCompositionString returns the byte count of the composition string.
        // If > 0, IME is actively composing.
        let comp_len = unsafe {
            ImmGetCompositionStringW(himc, GCS_COMPSTR, null_mut(), 0)
        };
        Ok(comp_len > 0)
    }).unwrap_or(false)
}

/// Window classes of IME candidate/composition UI. Their visibility is a cheap
/// "composition in progress" fast path for IMEs whose candidate window is a
/// separate top-level window (WeType); it needs no COM. UIA's TextEdit pattern
/// (`is_uia_composition_active`) is the IME-agnostic fallback. Add new prefixes
/// here after probing an IME.
const IME_CANDIDATE_WINDOW_CLASS_PREFIXES: &[&str] = &["WeType.NativeCandidate"];

fn is_ime_candidate_window_class(class_name: &str) -> bool {
    IME_CANDIDATE_WINDOW_CLASS_PREFIXES
        .iter()
        .any(|prefix| class_name.starts_with(prefix))
}

fn is_ime_composition_ui_visible() -> bool {
    let mut found = false;
    unsafe {
        EnumWindows(
            Some(enum_ime_candidate_window),
            &mut found as *mut bool as LPARAM,
        );
    }
    found
}

unsafe extern "system" fn enum_ime_candidate_window(hwnd: HWND, lparam: LPARAM) -> Bool {
    if IsWindowVisible(hwnd) == 0 {
        return 1;
    }

    let mut buffer = [0u16; 128];
    let written = GetClassNameW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32);
    if written <= 0 {
        return 1;
    }

    let class_name = String::from_utf16_lossy(&buffer[..written as usize]);
    if is_ime_candidate_window_class(&class_name) {
        *(lparam as *mut bool) = true;
        return 0; // stop enumeration
    }

    1
}

/// Ask the focused text control through UIA's TextEdit pattern whether it has an
/// active composition. This is IME-agnostic: any TSF text control that implements
/// the pattern reports the live composition string, no matter which IME or how
/// long the user pauses. Controls without the pattern return `false` and fall
/// back to the text heuristics. Verified on Notepad/RichEditD2DPT + WeType:
/// `GetActiveComposition().GetText()` returns the pinyin while composing and an
/// empty string after commit.
fn is_uia_composition_active(hwnd: HWND) -> bool {
    if hwnd.is_null() {
        return false;
    }

    let com_initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
    let active = unsafe {
        CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
            .ok()
            .and_then(|automation| {
                focused_uia_element(&automation, hwnd)
                    .ok()
                    .and_then(|element| {
                        element
                            .GetCurrentPatternAs::<IUIAutomationTextEditPattern>(
                                UIA_TextEditPatternId,
                            )
                            .ok()
                    })
                    .and_then(|pattern| pattern.GetActiveComposition().ok())
                    .and_then(|range| range.GetText(-1).ok())
                    .map(|text| !text.to_string().is_empty())
            })
            .unwrap_or(false)
    };

    if com_initialized {
        unsafe { CoUninitialize() };
    }
    active
}

/// The UIA composition probe is only needed when the text alone is ambiguous:
/// Chinese-mode caret touching a pinyin run that the time heuristics might
/// mistake for committed text. This keeps cross-process UIA calls out of normal
/// caret movement.
///
/// Limited to `win32_edit` (RichEdit verified with an IME probe). Chromium's
/// TextEdit provider keeps reporting a non-empty composition range after the
/// composition is committed, which swallowed every caret move in ZCode/Electron
/// editors (2026-11-28 Bug 12). Those sources rely on the candidate-window check
/// and the text heuristics instead.
fn uia_composition_check_needed(snapshot: &ForegroundSnapshot) -> bool {
    snapshot.text_snapshot.source == "win32_edit"
        && snapshot.ime_mode != Some(InputMode::English)
        && pinyin_run_at_caret(
            &snapshot.text_snapshot.line_text,
            snapshot.text_snapshot.line_cursor_chars,
        )
        .is_some()
}

fn ime_open_status_for_mode(mode: InputMode) -> bool {
    match mode {
        InputMode::Chinese => true,
        InputMode::English => false,
    }
}

fn ime_conversion_status_for_mode(mode: InputMode) -> Dword {
    match mode {
        InputMode::Chinese => IME_CMODE_NATIVE,
        InputMode::English => 0,
    }
}

#[cfg(test)]
fn input_mode_from_open_status(is_open: bool) -> InputMode {
    if is_open {
        InputMode::Chinese
    } else {
        InputMode::English
    }
}

fn input_mode_from_conversion_status(conversion_mode: Dword) -> InputMode {
    if conversion_mode & IME_CMODE_NATIVE != 0 {
        InputMode::Chinese
    } else {
        InputMode::English
    }
}

fn capture_text_snapshot(
    hwnd: HWND,
    class_name: &str,
    process_name: &str,
    foreground_title: &str,
) -> TextSnapshot {
    if is_self_process(process_name) {
        return TextSnapshot {
            source: "unsupported",
            document_len_utf16: 0,
            selection_start_utf16: 0,
            selection_end_utf16: 0,
            line_index: 0,
            line_cursor_utf16: 0,
            line_cursor_chars: 0,
            line_text: String::new(),
            attempts: vec![TextReadAttempt {
                source: "self_process",
                result: TextReadResult::Unsupported("self_process"),
            }],
        };
    }

    let mut attempts = Vec::new();

    // VS Code extension via Named Pipe (highest priority for Monaco editors)
    match capture_vscode_extension_text(process_name) {
        Ok(mut snapshot) => {
            snapshot.attempts = attempts;
            return snapshot;
        }
        Err(result) => attempts.push(TextReadAttempt {
            source: "vscode_extension",
            result,
        }),
    }

    match capture_win32_edit_text(hwnd, class_name) {
        Ok(mut snapshot) => {
            snapshot.attempts = attempts;
            return snapshot;
        }
        Err(result) => attempts.push(TextReadAttempt {
            source: "win32_edit",
            result,
        }),
    }

    match capture_app_adapter_text(hwnd, class_name, process_name, foreground_title) {
        Ok(mut snapshot) => {
            snapshot.attempts = attempts;
            return snapshot;
        }
        Err(result) => attempts.push(TextReadAttempt {
            source: "app_adapter",
            result,
        }),
    }

    match capture_uia_text(hwnd) {
        Ok(mut snapshot) => {
            snapshot.attempts = attempts;
            return snapshot;
        }
        Err(result) => attempts.push(TextReadAttempt {
            source: "uia_text_pattern",
            result,
        }),
    }

    TextSnapshot {
        source: "unsupported",
        document_len_utf16: 0,
        selection_start_utf16: 0,
        selection_end_utf16: 0,
        line_index: 0,
        line_cursor_utf16: 0,
        line_cursor_chars: 0,
        line_text: String::new(),
        attempts,
    }
}

fn capture_win32_edit_text(hwnd: HWND, class_name: &str) -> Result<TextSnapshot, TextReadResult> {
    if hwnd.is_null() || !is_supported_edit_class(class_name) {
        return Err(TextReadResult::Unsupported("unsupported_control_class"));
    }

    let (selection_start_utf16, selection_end_utf16) = match edit_selection(hwnd) {
        Some(value) => value,
        None => return Err(TextReadResult::Failed("selection_read_failed")),
    };
    let line_index = match edit_line_from_char(hwnd, selection_start_utf16) {
        Some(value) => value,
        None => return Err(TextReadResult::Failed("line_from_char_failed")),
    };
    let line_start_utf16 = match edit_line_index(hwnd, line_index) {
        Some(value) => value,
        None => return Err(TextReadResult::Failed("line_index_failed")),
    };
    let line_len_utf16 = match edit_line_length(hwnd, line_start_utf16) {
        Some(value) => value,
        None => return Err(TextReadResult::Failed("line_length_failed")),
    };
    if selection_start_utf16 < line_start_utf16 {
        return Err(TextReadResult::Failed("line_range_out_of_bounds"));
    }

    let line_utf16 = match edit_get_line(hwnd, line_index, line_len_utf16) {
        Some(value) => value,
        None => return Err(TextReadResult::Failed("line_read_failed")),
    };
    let line_text = String::from_utf16_lossy(&line_utf16);
    let line_cursor_utf16 = selection_start_utf16 - line_start_utf16;
    let line_cursor_chars = match utf16_units_to_char_index(&line_utf16, line_cursor_utf16) {
        Some(value) => value,
        None => return Err(TextReadResult::Failed("cursor_utf16_to_char_failed")),
    };
    let document_len_utf16 = match window_text_utf16(hwnd) {
        Some(value) => value.len(),
        None => return Err(TextReadResult::Failed("document_length_read_failed")),
    };

    Ok(TextSnapshot {
        source: "win32_edit",
        document_len_utf16,
        selection_start_utf16,
        selection_end_utf16,
        line_index,
        line_cursor_utf16,
        line_cursor_chars,
        line_text,
        attempts: Vec::new(),
    })
}

fn capture_uia_text(hwnd: HWND) -> Result<TextSnapshot, TextReadResult> {
    if hwnd.is_null() {
        return Err(TextReadResult::Unsupported("missing_focus_hwnd"));
    }

    read_uia_text(hwnd, None)
        .map_err(|_| TextReadResult::Unsupported("uia_text_pattern_unavailable"))
}

fn capture_app_adapter_text(
    hwnd: HWND,
    class_name: &str,
    process_name: &str,
    foreground_title: &str,
) -> Result<TextSnapshot, TextReadResult> {
    let Some(adapter) = app_adapter_for_context(class_name, process_name, foreground_title) else {
        return Err(TextReadResult::Unsupported("no_app_adapter"));
    };

    read_uia_text(hwnd, Some(adapter))
        .map(|mut snapshot| {
            snapshot.source = "app_adapter";
            snapshot
        })
        .map_err(|_| TextReadResult::Unsupported("app_adapter_unavailable"))
}

fn app_adapter_for_context(
    class_name: &str,
    process_name: &str,
    _foreground_title: &str,
) -> Option<AppAdapter> {
    match (class_name, process_name) {
        ("Chrome_WidgetWin_1", process_name)
            if matches_known_chromium_editor_process(process_name) =>
        {
            Some(AppAdapter::ChromiumUia)
        }
        _ => None,
    }
}

fn matches_known_chromium_editor_process(process_name: &str) -> bool {
    process_name.eq_ignore_ascii_case("Code.exe")
        || process_name.eq_ignore_ascii_case("Cursor.exe")
        || process_name.eq_ignore_ascii_case("Obsidian.exe")
}

fn read_uia_text(
    hwnd: HWND,
    adapter: Option<AppAdapter>,
) -> Result<TextSnapshot, windows::core::Error> {
    let com_initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };

    let result = unsafe {
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
        let element = focused_uia_element(&automation, hwnd)?;
        let pattern: IUIAutomationTextPattern = element.GetCurrentPatternAs(UIA_TextPatternId)?;
        let selection = pattern.GetSelection()?;
        if selection.Length()? <= 0 {
            return Err(windows::core::Error::from_thread());
        }

        let selected_range = selection.GetElement(0)?;
        let document_range = pattern.DocumentRange()?;
        uia_range_to_line_snapshot(&document_range, &selected_range, adapter)
    };

    if com_initialized {
        unsafe { CoUninitialize() };
    }

    result
}

fn focused_uia_element(
    automation: &IUIAutomation,
    hwnd: HWND,
) -> Result<IUIAutomationElement, windows::core::Error> {
    match unsafe { automation.GetFocusedElement() } {
        Ok(element) => Ok(element),
        Err(_) => unsafe { automation.ElementFromHandle(WinHwnd(hwnd)) },
    }
}

fn uia_range_to_line_snapshot(
    document_range: &IUIAutomationTextRange,
    selected_range: &IUIAutomationTextRange,
    adapter: Option<AppAdapter>,
) -> Result<TextSnapshot, windows::core::Error> {
    let line_range = unsafe { selected_range.Clone()? };
    unsafe { line_range.ExpandToEnclosingUnit(TextUnit_Line)? };

    let document_prefix = unsafe { document_range.Clone()? };
    unsafe {
        document_prefix.MoveEndpointByRange(
            TextPatternRangeEndpoint_End,
            selected_range,
            TextPatternRangeEndpoint_Start,
        )?
    };

    let mut line_text =
        normalize_uia_text_for_adapter(unsafe { line_range.GetText(-1)? }.to_string(), adapter);

    let document_text_raw = unsafe { document_range.GetText(-1)? }.to_string();
    let document_text = normalize_uia_text_for_adapter(document_text_raw.clone(), adapter);
    let document_prefix_text = normalize_uia_text_for_adapter(
        unsafe { document_prefix.GetText(-1)? }.to_string(),
        adapter,
    );

    // VS Code (Chromium) UIA may fail to expand TextUnit_Line correctly, returning
    // just a single character instead of the full line. Detect this and manually
    // extract the line from the document text using newline boundaries.
    if adapter.is_some() && line_text.chars().count() <= 2 {
        let cursor_offset = document_prefix_text.chars().count();

        if let Some(extracted_line) = extract_line_from_document(&document_text, cursor_offset) {
            line_text = extracted_line;
        }
    }
    let line_index = uia_line_index(document_range, &line_range)?;
    let line_prefix = unsafe { line_range.Clone()? };
    unsafe {
        line_prefix.MoveEndpointByRange(
            TextPatternRangeEndpoint_End,
            selected_range,
            TextPatternRangeEndpoint_Start,
        )?
    };
    let line_prefix_text =
        normalize_uia_text_for_adapter(unsafe { line_prefix.GetText(-1)? }.to_string(), adapter);
    let document_len_utf16 = document_text.encode_utf16().count();
    let selection_start_utf16 = document_prefix_text.encode_utf16().count();
    let selection_end_utf16 = selection_start_utf16;
    let line_prefix_utf16 = line_prefix_text.encode_utf16().count();
    let line_prefix_chars = line_prefix_text.chars().count();

    // Logical line extraction for wrapped text (non-adapter UIA only).
    // UIA TextUnit_Line returns physical visible lines; for editors with soft wrap,
    // we prefer the logical line (between \n boundaries) so the classifier sees
    // the full line context rather than a fragment.
    let mut final_values = (line_text, line_prefix_chars, line_prefix_utf16);
    if adapter.is_none() && document_text.contains('\n') {
        let cursor_offset = document_prefix_text.chars().count();
        if let Some(values) = logical_line_at_char_offset(&document_text, cursor_offset) {
            final_values = values;
        }
    }
    let (final_line_text, final_cursor_chars, final_cursor_utf16) = final_values;

    Ok(TextSnapshot {
        source: "uia_text_pattern",
        document_len_utf16,
        selection_start_utf16,
        selection_end_utf16,
        line_index,
        line_cursor_utf16: final_cursor_utf16,
        line_cursor_chars: final_cursor_chars,
        line_text: final_line_text,
        attempts: Vec::new(),
    })
}

fn normalize_uia_text_for_adapter(text: String, adapter: Option<AppAdapter>) -> String {
    match adapter {
        Some(AppAdapter::ChromiumUia) => text
            .chars()
            .filter(|ch| !is_chromium_uia_ghost_char(*ch))
            .collect(),
        None => text,
    }
}

fn is_chromium_uia_ghost_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}' | '\u{FEFF}' | '\u{FFFC}'
    )
}

/// Manually extract a line from document text using newline boundaries.
/// Used as a fallback when UIA TextUnit_Line expansion fails (e.g., VS Code).
fn extract_line_from_document(document_text: &str, cursor_char_offset: usize) -> Option<String> {
    let chars: Vec<char> = document_text.chars().collect();
    let total = chars.len();

    if cursor_char_offset > total {
        return None;
    }

    // Search backwards for line start (after last newline, or document start)
    let line_start = chars[..cursor_char_offset]
        .iter()
        .rposition(|&ch| ch == '\n')
        .map(|pos| pos + 1)
        .unwrap_or(0);

    // Search forwards for line end (at next newline, or document end)
    let line_end = chars[cursor_char_offset..]
        .iter()
        .position(|&ch| ch == '\n')
        .map(|pos| cursor_char_offset + pos)
        .unwrap_or(total);

    if line_start >= line_end {
        // Empty line (cursor right after a newline)
        return Some(String::new());
    }

    Some(chars[line_start..line_end].iter().collect())
}

fn logical_line_at_char_offset(
    document_text: &str,
    cursor_char_offset: usize,
) -> Option<(String, usize, usize)> {
    let chars: Vec<char> = document_text.chars().collect();
    if cursor_char_offset > chars.len() {
        return None;
    }

    let line_start = chars[..cursor_char_offset]
        .iter()
        .rposition(|&ch| ch == '\n')
        .map(|pos| pos + 1)
        .unwrap_or(0);
    let line_end = chars[cursor_char_offset..]
        .iter()
        .position(|&ch| ch == '\n')
        .map(|pos| cursor_char_offset + pos)
        .unwrap_or(chars.len());
    let logical_line: String = chars[line_start..line_end].iter().collect();
    let cursor_in_line = cursor_char_offset.saturating_sub(line_start);
    let cursor_in_line_utf16 = utf16_len_of_char_prefix(&logical_line, cursor_in_line);

    Some((logical_line, cursor_in_line, cursor_in_line_utf16))
}

const VSCODE_PIPE_PATH: &str = r"\\.\pipe\smart-shift-vscode";

static VSCODE_RECENT_EVENTS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();

fn store_vscode_recent_events(events: Vec<String>) {
    let mut guard = VSCODE_RECENT_EVENTS.get_or_init(|| Mutex::new(Vec::new())).lock().unwrap();
    *guard = events;
}

fn take_vscode_recent_events() -> Vec<String> {
    let mut guard = VSCODE_RECENT_EVENTS.get_or_init(|| Mutex::new(Vec::new())).lock().unwrap();
    std::mem::take(&mut *guard)
}

/// Response from VS Code extension's Named Pipe
#[derive(serde::Deserialize)]
struct VsCodeLineResponse {
    line: String,
    cursor: usize,
    #[serde(rename = "lineNumber")]
    line_number: usize,
    #[allow(dead_code)]
    #[serde(rename = "totalLines")]
    total_lines: usize,
    #[serde(default)]
    composing: bool,
    #[serde(default, rename = "recent_events")]
    recent_events: Vec<String>,
    #[serde(rename = "documentOffset")]
    document_offset: usize,
    #[serde(rename = "documentLength")]
    document_length: usize,
}

static VSCODE_PIPE: OnceLock<Mutex<Option<std::fs::File>>> = OnceLock::new();

/// Try to read current line from VS Code extension via Named Pipe.
/// Reuses a cached pipe connection to avoid reconnect overhead on every poll.
/// We attempt the pipe regardless of process name: if the extension is running,
/// it is the most reliable source for Monaco editors (VS Code, Cursor, VSCodium, etc.).
fn capture_vscode_extension_text(_process_name: &str) -> Result<TextSnapshot, TextReadResult> {
    let (tx, rx) = std::sync::mpsc::channel();

    std::thread::spawn(move || {
        let result = (|| {
            // Take cached connection or create a new one
            let mut pipe = {
                let mut guard = VSCODE_PIPE.get_or_init(|| Mutex::new(None)).lock().unwrap();
                guard.take()
            };
            if pipe.is_none() {
                pipe = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(VSCODE_PIPE_PATH)
                    .ok();
            }
            let Some(ref mut p) = pipe else {
                return Err(TextReadResult::Failed("pipe_connect_failed"));
            };

            p.write_all(b"GET_LINE\n")
                .map_err(|e| {
                    log::warn!("vscode_extension pipe write failed: {}", e);
                    TextReadResult::Failed("pipe_write_failed")
                })?;

            let mut response = String::new();
            let mut buf = [0u8; 4096];
            loop {
                match p.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        response.push_str(&String::from_utf8_lossy(&buf[..n]));
                        if response.contains('\n') {
                            break;
                        }
                    }
                    Err(e) => {
                        log::warn!("vscode_extension pipe read failed: {}", e);
                        return Err(TextReadResult::Failed("pipe_read_failed"));
                    }
                }
            }

            // Put connection back into cache for reuse
            {
                let mut guard = VSCODE_PIPE.get_or_init(|| Mutex::new(None)).lock().unwrap();
                *guard = pipe;
            }

            let response = response.trim();
            let response_chars = response.chars().count();
            log::info!(
                "vscode_extension pipe raw response (bytes={}): {}{}",
                response.len(),
                truncate_chars(response, 200),
                if response_chars > 200 { "..." } else { "" }
            );

            // Check for error response
            if response.contains("\"error\"") {
                return Err(TextReadResult::Failed("vscode_no_editor"));
            }

            let vs_response: VsCodeLineResponse =
                serde_json::from_str(response).map_err(|e| {
                    log::warn!("vscode_extension pipe parse failed: {} raw={}", e, response);
                    TextReadResult::Failed("pipe_parse_failed")
                })?;

            let line_text = vs_response.line;
            let cursor_chars = vs_response.cursor;

            // Defensive: if extension reports empty line in a completely empty document,
            // treat it as a failure so we can fallback to app_adapter.
            if line_text.is_empty() && vs_response.document_length == 0 {
                log::warn!(
                    "vscode_extension returned empty line for empty document (line={})",
                    vs_response.line_number
                );
                return Err(TextReadResult::Failed("vscode_empty_doc"));
            }

            let line_cursor_utf16 = utf16_len_of_char_prefix(&line_text, cursor_chars);

            // Cache extension events for frontend display
            if !vs_response.recent_events.is_empty() {
                store_vscode_recent_events(vs_response.recent_events);
            }

            // If IME is composing, mark source so the watcher skips switching
            // instead of falling back to unreliable adapters.
            if vs_response.composing {
                return Ok(TextSnapshot {
                    source: "vscode_extension_composing",
                    document_len_utf16: vs_response.document_length,
                    selection_start_utf16: vs_response.document_offset,
                    selection_end_utf16: vs_response.document_offset,
                    line_index: vs_response.line_number,
                    line_cursor_utf16,
                    line_cursor_chars: cursor_chars,
                    line_text,
                    attempts: Vec::new(),
                });
            }

            Ok(TextSnapshot {
                source: "vscode_extension",
                document_len_utf16: vs_response.document_length,
                selection_start_utf16: vs_response.document_offset,
                selection_end_utf16: vs_response.document_offset,
                line_index: vs_response.line_number,
                line_cursor_utf16,
                line_cursor_chars: cursor_chars,
                line_text,
                attempts: Vec::new(),
            })
        })();
        let _ = tx.send(result);
    });

    match rx.recv_timeout(Duration::from_millis(150)) {
        Ok(result) => result,
        Err(_) => Err(TextReadResult::Failed("pipe_timeout")),
    }
}

fn uia_line_index(
    document_range: &IUIAutomationTextRange,
    line_range: &IUIAutomationTextRange,
) -> Result<usize, windows::core::Error> {
    let walker = unsafe { document_range.Clone()? };
    unsafe {
        walker.MoveEndpointByRange(
            TextPatternRangeEndpoint_End,
            document_range,
            TextPatternRangeEndpoint_Start,
        )?;
        walker.ExpandToEnclosingUnit(TextUnit_Line)?;
    }

    let mut line_index = 0usize;
    loop {
        let comparison = unsafe {
            walker.CompareEndpoints(
                TextPatternRangeEndpoint_Start,
                line_range,
                TextPatternRangeEndpoint_Start,
            )?
        };
        if comparison >= 0 {
            return Ok(line_index);
        }

        let moved = unsafe { walker.Move(TextUnit_Line, 1)? };
        if moved == 0 {
            return Ok(line_index);
        }
        line_index += moved as usize;
    }
}

fn print_snapshot(
    snapshot: &ForegroundSnapshot,
    event_logger: Option<&EventLogger>,
    force_english_rewrite: bool,
) {
    println!();
    println!("{}smart-shift event{}", STYLE_BOLD, STYLE_RESET);
    println!(
        "{}Window{}   {}  {}  \"{}\"",
        COLOR_DIM,
        STYLE_RESET,
        if snapshot.process_name.is_empty() {
            "unknown"
        } else {
            &snapshot.process_name
        },
        snapshot.focus_class,
        snapshot.foreground_title
    );

    if snapshot.text_snapshot.source != "unsupported" {
        let edit = &snapshot.text_snapshot;
        println!(
            "{}Line{}     \"{}\"",
            COLOR_CYAN, STYLE_RESET, edit.line_text
        );

        print_snapshot_decision(snapshot, event_logger, force_english_rewrite);
    } else {
        println!("{}Line{}     unsupported", COLOR_YELLOW, STYLE_RESET);
        println!(
            "{}Switch{}   skipped  reason=text_unsupported",
            COLOR_YELLOW, STYLE_RESET
        );

        emit_watcher_event(
            event_logger,
            WatcherEvent {
                line_text: String::new(),
                source: "unsupported".to_string(),
                current_mode: snapshot.ime_mode.map(|m| format!("{}", m)),
                target_mode: None,
                switched: false,
                preserved: false,
                reason: "text_unsupported".to_string(),
                error: None,
                window_title: Some(snapshot.foreground_title.clone()),
                process_name: Some(snapshot.process_name.clone()),
                focus_class: Some(snapshot.focus_class.clone()),
                ime_error: snapshot.ime_error.clone(),
                caret: Some(format!("hwnd=0x{:X} rect=({}, {}, {}, {})", snapshot.caret_hwnd, snapshot.caret_left, snapshot.caret_top, snapshot.caret_right, snapshot.caret_bottom)),
                doc_len: None,
                selection_start: None,
                selection_end: None,
                line_number: None,
                cursor_utf16: None,
                cursor_chars: None,
            },
        );
    }
}

fn print_snapshot_decision(
    snapshot: &ForegroundSnapshot,
    event_logger: Option<&EventLogger>,
    force_english_rewrite: bool,
) {
    let edit = &snapshot.text_snapshot;
    let current_mode = snapshot.ime_mode;
    match classify_snapshot(edit) {
        Ok(decision) => {
            if should_preserve_current_mode(&decision) {
                println!(
                    "{}IME{}      current={}  target={}",
                    COLOR_CYAN,
                    STYLE_RESET,
                    format_mode(current_mode),
                    format_mode(current_mode)
                );
                println!(
                    "{}Switch{}   skipped  reason={}",
                    COLOR_YELLOW, STYLE_RESET, decision.reason
                );

                emit_watcher_event(
                    event_logger,
                    WatcherEvent {
                        line_text: edit.line_text.clone(),
                        source: edit.source.to_string(),
                        current_mode: current_mode.map(|m| format!("{}", m)),
                        target_mode: current_mode.map(|m| format!("{}", m)),
                        switched: false,
                        preserved: true,
                        reason: format!("{}", decision.reason),
                        error: None,
                        window_title: Some(snapshot.foreground_title.clone()),
                        process_name: Some(snapshot.process_name.clone()),
                        focus_class: Some(snapshot.focus_class.clone()),
                        ime_error: snapshot.ime_error.clone(),
                        caret: Some(format!("hwnd=0x{:X} rect=({}, {}, {}, {})", snapshot.caret_hwnd, snapshot.caret_left, snapshot.caret_top, snapshot.caret_right, snapshot.caret_bottom)),
                        doc_len: Some(edit.document_len_utf16),
                        selection_start: Some(edit.selection_start_utf16),
                        selection_end: Some(edit.selection_end_utf16),
                        line_number: Some(edit.line_index),
                        cursor_utf16: Some(edit.line_cursor_utf16),
                        cursor_chars: Some(edit.line_cursor_chars),
                    },
                );
                return;
            }

            let Some(target_mode) = decision.mode else {
                return;
            };

            println!(
                "{}IME{}      current={}  target={}",
                COLOR_CYAN,
                STYLE_RESET,
                format_mode(current_mode),
                format_mode(Some(target_mode))
            );
            let switch_result =
                print_watcher_switch(target_mode, force_english_rewrite && target_mode == InputMode::English);
            let (switched, error) = match switch_result {
                Ok(WatcherSwitchOutcome::Applied) => (true, None),
                Ok(WatcherSwitchOutcome::SkippedAlreadyMatched)
                | Ok(WatcherSwitchOutcome::SkippedUnknownCurrentMode) => (false, None),
                Err(error) => (false, Some(error)),
            };

            emit_watcher_event(
                event_logger,
                WatcherEvent {
                    line_text: edit.line_text.clone(),
                    source: edit.source.to_string(),
                    current_mode: current_mode.map(|m| format!("{}", m)),
                    target_mode: Some(format!("{}", target_mode)),
                    switched,
                    preserved: false,
                    reason: format!("{}", decision.reason),
                    error,
                    window_title: Some(snapshot.foreground_title.clone()),
                    process_name: Some(snapshot.process_name.clone()),
                    focus_class: Some(snapshot.focus_class.clone()),
                    ime_error: snapshot.ime_error.clone(),
                    caret: Some(format!("hwnd=0x{:X} rect=({}, {}, {}, {})", snapshot.caret_hwnd, snapshot.caret_left, snapshot.caret_top, snapshot.caret_right, snapshot.caret_bottom)),
                    doc_len: Some(edit.document_len_utf16),
                    selection_start: Some(edit.selection_start_utf16),
                    selection_end: Some(edit.selection_end_utf16),
                    line_number: Some(edit.line_index),
                    cursor_utf16: Some(edit.line_cursor_utf16),
                    cursor_chars: Some(edit.line_cursor_chars),
                },
            );
        }
        Err((cursor, text_len)) => {
            println!(
                "{}IME{}      current={}  target=unknown",
                COLOR_CYAN,
                STYLE_RESET,
                format_mode(current_mode)
            );
            println!(
                "{}Switch{}   skipped  reason=classification_unavailable",
                COLOR_YELLOW, STYLE_RESET
            );

            emit_watcher_event(
                event_logger,
                WatcherEvent {
                    line_text: edit.line_text.clone(),
                    source: edit.source.to_string(),
                    current_mode: current_mode.map(|m| format!("{}", m)),
                    target_mode: None,
                    switched: false,
                    preserved: false,
                    reason: "classification_unavailable".to_string(),
                    error: Some(format!("cursor={cursor} text_len={text_len}")),
                    window_title: Some(snapshot.foreground_title.clone()),
                    process_name: Some(snapshot.process_name.clone()),
                    focus_class: Some(snapshot.focus_class.clone()),
                    ime_error: snapshot.ime_error.clone(),
                    caret: Some(format!("hwnd=0x{:X} rect=({}, {}, {}, {})", snapshot.caret_hwnd, snapshot.caret_left, snapshot.caret_top, snapshot.caret_right, snapshot.caret_bottom)),
                    doc_len: Some(edit.document_len_utf16),
                    selection_start: Some(edit.selection_start_utf16),
                    selection_end: Some(edit.selection_end_utf16),
                    line_number: Some(edit.line_index),
                    cursor_utf16: Some(edit.line_cursor_utf16),
                    cursor_chars: Some(edit.line_cursor_chars),
                },
            );
        }
    }
}

fn classify_snapshot(snapshot: &TextSnapshot) -> Result<Decision, (usize, usize)> {
    let context = LineContext::new(snapshot.line_text.clone(), snapshot.line_cursor_chars)?;
    Ok(classify(&context))
}

fn should_preserve_current_mode(decision: &Decision) -> bool {
    decision.mode.is_none()
}

fn is_placeholder_only_uia_line(snapshot: &TextSnapshot) -> bool {
    snapshot.source == "uia_text_pattern"
        && !snapshot.line_text.trim().is_empty()
        && snapshot
            .line_text
            .chars()
            .all(|ch| ch.is_whitespace() || !ch.is_alphanumeric())
}

/// True when the current snapshot classifies to a different mode than the IME
/// is in: the "should have switched but did not" case that makes a poll worth
/// recording. Empty or language-neutral lines are never near misses.
fn is_near_miss(snapshot: &ForegroundSnapshot) -> bool {
    match classify_snapshot(&snapshot.text_snapshot) {
        Ok(decision) => decision
            .mode
            .is_some_and(|mode| Some(mode) != snapshot.ime_mode),
        Err(_) => false,
    }
}

/// Fields that make a poll worth tracing: anything that can influence the
/// transition decision. Caret rect is included in the trace payload but not
/// here, because it can toggle with caret blinking and would flood the log.
fn trace_state_changed(previous: &ForegroundSnapshot, current: &ForegroundSnapshot) -> bool {
    previous.foreground_hwnd != current.foreground_hwnd
        || previous.focus_hwnd != current.focus_hwnd
        || previous.focus_class != current.focus_class
        || previous.foreground_title != current.foreground_title
        || previous.ime_mode != current.ime_mode
        || previous.text_snapshot.source != current.text_snapshot.source
        || previous.text_snapshot.line_text != current.text_snapshot.line_text
        || previous.text_snapshot.line_index != current.text_snapshot.line_index
        || previous.text_snapshot.document_len_utf16 != current.text_snapshot.document_len_utf16
        || previous.text_snapshot.selection_start_utf16
            != current.text_snapshot.selection_start_utf16
        || previous.text_snapshot.selection_end_utf16 != current.text_snapshot.selection_end_utf16
        || previous.text_snapshot.line_cursor_chars != current.text_snapshot.line_cursor_chars
}

fn trace_snapshot_value(snapshot: &ForegroundSnapshot) -> serde_json::Value {
    let text = &snapshot.text_snapshot;
    serde_json::json!({
        "ime": snapshot.ime_mode.map(|mode| mode.to_string()),
        "fg": snapshot.foreground_hwnd,
        "focus": snapshot.focus_hwnd,
        "class": snapshot.focus_class,
        "title": snapshot.foreground_title,
        "caret": [
            snapshot.caret_left,
            snapshot.caret_top,
            snapshot.caret_right,
            snapshot.caret_bottom
        ],
        "source": text.source,
        "line": text.line_text,
        "line_index": text.line_index,
        "cursor_chars": text.line_cursor_chars,
        "cursor_utf16": text.line_cursor_utf16,
        "sel_start": text.selection_start_utf16,
        "sel_end": text.selection_end_utf16,
        "doc_len": text.document_len_utf16,
    })
}

fn append_poll_trace(
    logger: &EventLogger,
    previous: Option<&ForegroundSnapshot>,
    current: &ForegroundSnapshot,
    transition: Option<SnapshotTransition>,
    recent_pinyin_edit: Option<(usize, usize)>,
    uia_composition: bool,
) {
    // Raw IMM32 mode readings, for diagnosing TSF IMEs (WeType in Chromium)
    // whose per-window mode does not follow the document context.
    let focus_hwnd = current.focus_hwnd as HWND;
    let ime_open = read_ime_open_status(focus_hwnd).ok();
    let ime_conv_imc = read_ime_conversion_status(focus_hwnd).ok();
    let ime_conv_wnd = read_ime_conversion_status_via_default_window(focus_hwnd).ok();

    let trace = serde_json::json!({
        "process": current.process_name,
        "class": current.focus_class,
        "transition": transition
            .map(|value| format!("{value:?}"))
            .unwrap_or_else(|| "composing_skip".to_string()),
        "recent_pinyin_edit": recent_pinyin_edit,
        "uia_composition": uia_composition,
        "ime_open": ime_open,
        "ime_conv_imc": ime_conv_imc,
        "ime_conv_wnd": ime_conv_wnd,
        "prev": previous.map(trace_snapshot_value),
        "cur": trace_snapshot_value(current),
    });
    let _ = logger.append_trace(&trace);
}

fn emit_watcher_event(event_logger: Option<&EventLogger>, event: WatcherEvent) {
    if let Some(event_logger) = event_logger {
        let _ = event_logger.append_event(&event);
    }
}

fn print_watcher_switch(
    target_mode: InputMode,
    force: bool,
) -> Result<WatcherSwitchOutcome, String> {
    let controller = WindowsImeController::new();
    let current_mode = controller.current_mode().ok();

    match maybe_switch_watcher_mode(&controller, current_mode, target_mode, force) {
        Ok(outcome) => {
            let switch_summary = match outcome {
                WatcherSwitchOutcome::Applied => "applied  reason=mode_changed",
                WatcherSwitchOutcome::SkippedAlreadyMatched => "skipped  reason=already_matched",
                WatcherSwitchOutcome::SkippedUnknownCurrentMode => {
                    "skipped  reason=current_mode_unknown"
                }
            };

            match outcome {
                WatcherSwitchOutcome::Applied
                | WatcherSwitchOutcome::SkippedAlreadyMatched
                | WatcherSwitchOutcome::SkippedUnknownCurrentMode => {
                    match controller.current_mode() {
                        Ok(mode) => println!(
                            "{}Switch{}   {switch_summary}  after={}",
                            switch_color(outcome),
                            STYLE_RESET,
                            format_mode(Some(mode))
                        ),
                        Err(error) => {
                            println!(
                                "{}Switch{}   {switch_summary}  after=unknown",
                                COLOR_YELLOW, STYLE_RESET
                            );
                            println!("{}         read_error={error}{}", COLOR_DIM, STYLE_RESET);
                        }
                    }
                }
            };

            Ok(outcome)
        }
        Err(error) => {
            match controller.current_mode() {
                Ok(mode) => println!(
                    "{}Switch{}   failed  reason=apply_failed  after={}",
                    COLOR_RED,
                    STYLE_RESET,
                    format_mode(Some(mode))
                ),
                Err(error) => {
                    println!(
                        "{}Switch{}   failed  reason=apply_failed  after=unknown",
                        COLOR_RED, STYLE_RESET
                    );
                    println!("{}         read_error={error}{}", COLOR_DIM, STYLE_RESET);
                }
            }
            println!("{}         switch_error={error}{}", COLOR_DIM, STYLE_RESET);

            Err(error)
        }
    }
}

fn format_mode(mode: Option<InputMode>) -> String {
    match mode {
        Some(InputMode::Chinese) => format!("{COLOR_GREEN}chinese{STYLE_RESET}"),
        Some(InputMode::English) => format!("{COLOR_CYAN}english{STYLE_RESET}"),
        None => format!("{COLOR_YELLOW}unknown{STYLE_RESET}"),
    }
}

fn switch_color(outcome: WatcherSwitchOutcome) -> &'static str {
    match outcome {
        WatcherSwitchOutcome::Applied => COLOR_GREEN,
        WatcherSwitchOutcome::SkippedAlreadyMatched
        | WatcherSwitchOutcome::SkippedUnknownCurrentMode => COLOR_YELLOW,
    }
}

#[cfg(test)]
fn tray_command_id(wparam: Wparam) -> usize {
    wparam & 0xFFFF
}

#[cfg(test)]
fn tray_callback_event(lparam: Lparam) -> UINT {
    (lparam as usize & 0xFFFF) as UINT
}

fn maybe_switch_watcher_mode(
    controller: &WindowsImeController,
    current_mode: Option<InputMode>,
    target_mode: InputMode,
    force: bool,
) -> Result<WatcherSwitchOutcome, String> {
    match current_mode {
        Some(mode) if mode == target_mode => {
            if force {
                // Chromium/TSF IMEs can keep reporting "english" after a manual
                // toggle or our own write; rewriting the target resyncs the IME.
                controller.switch_to(target_mode)?;
                Ok(WatcherSwitchOutcome::Applied)
            } else {
                Ok(WatcherSwitchOutcome::SkippedAlreadyMatched)
            }
        }
        Some(_) => {
            controller.switch_to(target_mode)?;
            Ok(WatcherSwitchOutcome::Applied)
        }
        None => Ok(WatcherSwitchOutcome::SkippedUnknownCurrentMode),
    }
}

fn window_title(hwnd: HWND) -> String {
    let text = window_text_utf16(hwnd).unwrap_or_default();
    String::from_utf16_lossy(&text)
}

fn process_name(process_id: u32) -> Result<String, String> {
    if process_id == 0 {
        return Err("missing_process_id".to_string());
    }

    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process_id) };
    if process.is_null() {
        return Err(format!("OpenProcess failed for pid={process_id}"));
    }

    let mut buffer = vec![0u16; 260];
    let mut size = buffer.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut size) };
    let close_ok = unsafe { CloseHandle(process) };
    if close_ok == 0 {
        return Err(format!("CloseHandle failed for pid={process_id}"));
    }
    if ok == 0 {
        return Err(format!(
            "QueryFullProcessImageNameW failed for pid={process_id}"
        ));
    }

    buffer.truncate(size as usize);
    let path = String::from_utf16_lossy(&buffer);
    Ok(path
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or_default()
        .to_string())
}

fn class_name(hwnd: HWND) -> String {
    let mut buffer = vec![0u16; 256];
    let written = unsafe { GetClassNameW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32) };
    if written <= 0 {
        return String::new();
    }

    String::from_utf16_lossy(&buffer[..written as usize])
}

fn window_text_utf16(hwnd: HWND) -> Option<Vec<u16>> {
    let message_length = unsafe { SendMessageW(hwnd, WM_GETTEXTLENGTH, 0, 0) };
    let length = if message_length >= 0 {
        message_length as i32
    } else {
        unsafe { GetWindowTextLengthW(hwnd) }
    };
    if length < 0 {
        return None;
    }

    let mut buffer = vec![0u16; length as usize + 1];
    let written = unsafe {
        SendMessageW(
            hwnd,
            WM_GETTEXT,
            buffer.len(),
            buffer.as_mut_ptr() as LPARAM,
        )
    };
    if written < 0 {
        return None;
    }

    buffer.truncate(written as usize);
    Some(buffer)
}

fn edit_selection(hwnd: HWND) -> Option<(usize, usize)> {
    let packed = unsafe { SendMessageW(hwnd, EM_GETSEL, 0, 0) };
    if packed < 0 {
        return None;
    }

    let packed = packed as u32;
    let start = (packed & 0xFFFF) as usize;
    let end = ((packed >> 16) & 0xFFFF) as usize;
    Some((start, end))
}

fn edit_line_from_char(hwnd: HWND, char_index_utf16: usize) -> Option<usize> {
    let result = unsafe { SendMessageW(hwnd, EM_LINEFROMCHAR, char_index_utf16, 0) };
    if result < 0 {
        return None;
    }
    Some(result as usize)
}

fn edit_line_index(hwnd: HWND, line_index: usize) -> Option<usize> {
    let result = unsafe { SendMessageW(hwnd, EM_LINEINDEX, line_index, 0) };
    if result < 0 {
        return None;
    }
    Some(result as usize)
}

fn edit_line_length(hwnd: HWND, char_index_utf16: usize) -> Option<usize> {
    let result = unsafe { SendMessageW(hwnd, EM_LINELENGTH, char_index_utf16, 0) };
    if result < 0 {
        return None;
    }
    Some(result as usize)
}

fn edit_get_line(hwnd: HWND, line_index: usize, line_len_utf16: usize) -> Option<Vec<u16>> {
    let mut buffer = vec![0u16; line_len_utf16.saturating_add(1)];
    let max_len = u16::try_from(line_len_utf16).ok()?;
    buffer[0] = max_len;

    let copied =
        unsafe { SendMessageW(hwnd, EM_GETLINE, line_index, buffer.as_mut_ptr() as LPARAM) };
    if copied < 0 {
        return None;
    }

    edit_line_text_from_buffer(&buffer, copied as usize)
}

fn edit_line_text_from_buffer(buffer: &[u16], copied: usize) -> Option<Vec<u16>> {
    // EM_GETLINE overwrites the length word at buffer[0] with the copied line.
    if copied > buffer.len() {
        return None;
    }

    Some(buffer[..copied].to_vec())
}

fn utf16_units_to_char_index(utf16_slice: &[u16], utf16_units: usize) -> Option<usize> {
    if utf16_units > utf16_slice.len() {
        return None;
    }

    let prefix = String::from_utf16_lossy(&utf16_slice[..utf16_units]);
    Some(prefix.chars().count())
}

fn utf16_len_of_char_prefix(text: &str, char_count: usize) -> usize {
    text.chars().take(char_count).map(char::len_utf16).sum()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

static SELF_PROCESS_NAME: OnceLock<String> = OnceLock::new();

fn self_process_name() -> &'static str {
    SELF_PROCESS_NAME.get_or_init(|| {
        std::env::current_exe()
            .ok()
            .and_then(|path| {
                path.file_name()
                    .map(|name| name.to_string_lossy().to_string())
            })
            .unwrap_or_else(|| "smart-shift.exe".to_string())
    })
}

fn is_self_process(process_name: &str) -> bool {
    process_name.eq_ignore_ascii_case(self_process_name())
}

fn is_supported_edit_class(class_name: &str) -> bool {
    matches!(
        class_name,
        "Edit" | "RichEdit20W" | "RichEdit50W" | "RICHEDIT50W" | "RichEditD2DPT"
    )
}

type Bool = i32;
type Dword = u32;
type Hwnd = *mut c_void;
type HWND = Hwnd;
type Handle = *mut c_void;
type HANDLE = Handle;
type Lparam = isize;
type Wparam = usize;
type Lresult = isize;
type LPARAM = Lparam;
type WPARAM = Wparam;
type LRESULT = Lresult;
type UINT = u32;
type WNDENUMPROC = Option<unsafe extern "system" fn(HWND, LPARAM) -> Bool>;

const WM_GETTEXT: UINT = 0x000D;
const WM_GETTEXTLENGTH: UINT = 0x000E;
const WM_IME_CONTROL: UINT = 0x0283;
#[cfg(test)]
const WM_LBUTTONUP: UINT = 0x0202;
#[cfg(test)]
const WM_RBUTTONUP: UINT = 0x0205;
const EM_GETSEL: UINT = 0x00B0;
const EM_GETLINE: UINT = 0x00C4;
const EM_LINEFROMCHAR: UINT = 0x00C9;
const EM_LINEINDEX: UINT = 0x00BB;
const EM_LINELENGTH: UINT = 0x00C1;
const IMC_GETCONVERSIONMODE: WPARAM = 0x0001;
const IMC_SETCONVERSIONMODE: WPARAM = 0x0002;
const IMC_GETOPENSTATUS: WPARAM = 0x0005;
const IMC_SETOPENSTATUS: WPARAM = 0x0006;
const IME_CMODE_NATIVE: Dword = 0x0001;
const PROCESS_QUERY_LIMITED_INFORMATION: Dword = 0x1000;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(non_snake_case)]
struct GUITHREADINFO {
    cbSize: Dword,
    flags: Dword,
    hwndActive: HWND,
    hwndFocus: HWND,
    hwndCapture: HWND,
    hwndMenuOwner: HWND,
    hwndMoveSize: HWND,
    hwndCaret: HWND,
    rcCaret: Rect,
}

impl Default for GUITHREADINFO {
    fn default() -> Self {
        Self {
            cbSize: 0,
            flags: 0,
            hwndActive: null_mut(),
            hwndFocus: null_mut(),
            hwndCapture: null_mut(),
            hwndMenuOwner: null_mut(),
            hwndMoveSize: null_mut(),
            hwndCaret: null_mut(),
            rcCaret: Rect::default(),
        }
    }
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetForegroundWindow() -> HWND;
    fn GetWindowTextLengthW(hWnd: HWND) -> i32;
    fn GetWindowThreadProcessId(hWnd: HWND, lpdwProcessId: *mut Dword) -> Dword;
    fn GetGUIThreadInfo(idThread: Dword, lpgui: *mut GUITHREADINFO) -> Bool;
    fn GetClassNameW(hWnd: HWND, lpClassName: *mut u16, nMaxCount: i32) -> i32;
    fn SendMessageW(hWnd: HWND, Msg: UINT, wParam: WPARAM, lParam: LPARAM) -> LRESULT;
    fn EnumWindows(lpEnumFunc: WNDENUMPROC, lParam: LPARAM) -> Bool;
    fn IsWindowVisible(hWnd: HWND) -> Bool;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateMutexW(lpMutexAttributes: *mut c_void, bInitialOwner: Bool, lpName: PCWSTR) -> HANDLE;
    fn CloseHandle(hObject: HANDLE) -> Bool;
    fn OpenProcess(dwDesiredAccess: Dword, bInheritHandle: Bool, dwProcessId: Dword) -> HANDLE;
    fn QueryFullProcessImageNameW(
        hProcess: HANDLE,
        dwFlags: Dword,
        lpExeName: *mut u16,
        lpdwSize: *mut Dword,
    ) -> Bool;
}

#[link(name = "imm32")]
unsafe extern "system" {
    fn ImmGetDefaultIMEWnd(hWnd: HWND) -> HWND;
    fn ImmGetContext(hWnd: HWND) -> *mut c_void;
    fn ImmGetOpenStatus(hIMC: *mut c_void) -> Bool;
    fn ImmGetConversionStatus(
        hIMC: *mut c_void,
        lpfdwConversion: *mut Dword,
        lpfdwSentence: *mut Dword,
    ) -> Bool;
    fn ImmReleaseContext(hWnd: HWND, hIMC: *mut c_void) -> Bool;
    fn ImmSetConversionStatus(hIMC: *mut c_void, fdwConversion: Dword, fdwSentence: Dword) -> Bool;
    fn ImmSetOpenStatus(hIMC: *mut c_void, fOpen: Bool) -> Bool;
    fn ImmGetCompositionStringW(
        hIMC: *mut c_void,
        dwIndex: Dword,
        lpBuf: *mut c_void,
        dwBufLen: Dword,
    ) -> i32;
}

const GCS_COMPSTR: Dword = 0x0008;

#[cfg(test)]
mod tests {
    use super::{
        app_adapter_for_context, edit_line_text_from_buffer, extract_line_from_document,
        format_autostart_value,
        ime_conversion_status_for_mode, ime_open_status_for_mode, input_mode_from_conversion_status,
        input_mode_from_open_status, is_self_process, logical_line_at_char_offset,
        looks_like_ime_composition, maybe_switch_watcher_mode, normalize_uia_text_for_adapter,
        resolve_ime_target_hwnd, self_process_name, truncate_chars, utf16_len_of_char_prefix,
        utf16_units_to_char_index, AppAdapter, ForegroundSnapshot, TextReadAttempt, TextSnapshot,
        TrayRuntimeControl, WatcherSwitchOutcome, Wparam, IME_CMODE_NATIVE, WM_LBUTTONUP,
        WM_RBUTTONUP,
    };
    use crate::ime::InputMode;
    use std::ptr::null_mut;

    fn snapshot(line_text: &str) -> ForegroundSnapshot {
        ForegroundSnapshot {
            foreground_hwnd: 1,
            foreground_title: "title".to_string(),
            process_name: "smart-shift-tests.exe".to_string(),
            thread_id: 1,
            focus_hwnd: 2,
            focus_class: "Edit".to_string(),
            ime_mode: Some(InputMode::English),
            ime_error: None,
            caret_hwnd: 3,
            caret_left: 10,
            caret_top: 20,
            caret_right: 11,
            caret_bottom: 30,
            text_snapshot: TextSnapshot {
                source: "win32_edit",
                document_len_utf16: line_text.encode_utf16().count(),
                selection_start_utf16: 0,
                selection_end_utf16: 0,
                line_index: 0,
                line_cursor_utf16: 0,
                line_cursor_chars: 0,
                line_text: line_text.to_string(),
                attempts: Vec::<TextReadAttempt>::new(),
            },
        }
    }

    fn uia_snapshot(line_text: &str) -> ForegroundSnapshot {
        let mut snapshot = snapshot(line_text);
        snapshot.text_snapshot.source = "uia_text_pattern";
        snapshot
    }

    #[test]
    fn selects_chromium_adapter_for_chrome_widget() {
        assert_eq!(
            app_adapter_for_context("Chrome_WidgetWin_1", "Obsidian.exe", "note.md - Obsidian"),
            Some(AppAdapter::ChromiumUia)
        );
    }

    #[test]
    fn does_not_select_adapter_for_unknown_chrome_widget_process() {
        assert_eq!(
            app_adapter_for_context(
                "Chrome_WidgetWin_1",
                "chrome.exe",
                "Example - Google Chrome"
            ),
            None
        );
    }

    #[test]
    fn does_not_select_adapter_for_plain_edit_control() {
        assert_eq!(
            app_adapter_for_context("Edit", "notepad.exe", "Untitled - Notepad"),
            None
        );
    }

    #[test]
    fn chromium_adapter_strips_invisible_uia_ghost_chars() {
        assert_eq!(
            normalize_uia_text_for_adapter(
                "\u{FFFC}he\u{200B}l\u{FEFF}lo\u{2060}".to_string(),
                Some(AppAdapter::ChromiumUia)
            ),
            "hello"
        );
    }

    #[test]
    fn chromium_adapter_preserves_visible_markdown_text() {
        assert_eq!(
            normalize_uia_text_for_adapter(
                "## heading []".to_string(),
                Some(AppAdapter::ChromiumUia)
            ),
            "## heading []"
        );
    }

    #[test]
    fn utf16_offsets_match_ascii_char_count() {
        let data: Vec<u16> = "hello".encode_utf16().collect();
        assert_eq!(utf16_units_to_char_index(&data, 3), Some(3));
    }

    #[test]
    fn utf16_offsets_handle_cjk_and_surrogates() {
        let text = "中a🙂";
        let data: Vec<u16> = text.encode_utf16().collect();
        assert_eq!(utf16_units_to_char_index(&data, 1), Some(1));
        assert_eq!(utf16_units_to_char_index(&data, 2), Some(2));
        assert_eq!(utf16_units_to_char_index(&data, 4), Some(3));
    }

    #[test]
    fn utf16_prefix_handles_cjk_and_surrogates() {
        let text = "今天a🙂";
        assert_eq!(utf16_len_of_char_prefix(text, 0), 0);
        assert_eq!(utf16_len_of_char_prefix(text, 2), 2);
        assert_eq!(utf16_len_of_char_prefix(text, 3), 3);
        assert_eq!(utf16_len_of_char_prefix(text, 4), 5);
        assert_eq!(utf16_len_of_char_prefix(text, 99), 5);
    }

    #[test]
    fn truncate_chars_handles_cjk_boundaries() {
        assert_eq!(truncate_chars("今天abc", 2), "今天");
        assert_eq!(truncate_chars("abc", 10), "abc");
    }

    #[test]
    fn edit_line_buffer_keeps_first_character() {
        // EM_GETLINE overwrites the length word at buffer[0] with the copied
        // line, so the text starts at offset 0 (MSDN: "The size in the first
        // word is overwritten by the copied line").
        let text = "Mixed line: 这里是中文 and English in the same line.";
        let mut buffer: Vec<u16> = text.encode_utf16().collect();
        let copied = buffer.len();
        buffer.push(0);

        let line = edit_line_text_from_buffer(&buffer, copied).unwrap();
        assert_eq!(String::from_utf16_lossy(&line), text);
    }

    #[test]
    fn logical_line_extraction_handles_cjk_cursor_offsets() {
        let text = "这一行同时包含中文 and English，光标落在不同位置时结果应该随之变化。\nSecond line";
        let line_text = "这一行同时包含中文 and English，光标落在不同位置时结果应该随之变化。";

        let (line, cursor, cursor_utf16) =
            logical_line_at_char_offset(text, 10).expect("first logical line");
        assert_eq!(line, line_text);
        assert_eq!(cursor, 10);
        assert_eq!(cursor_utf16, 10);

        let second_line_start = text.chars().position(|ch| ch == 'S').expect("second line");
        let (line, cursor, cursor_utf16) =
            logical_line_at_char_offset(text, second_line_start).expect("second logical line");
        assert_eq!(line, "Second line");
        assert_eq!(cursor, 0);
        assert_eq!(cursor_utf16, 0);
    }

    #[test]
    fn detects_current_process_name() {
        let name = self_process_name();
        assert!(is_self_process(name));
        assert!(is_self_process(&name.to_uppercase()));
        assert!(!is_self_process("notepad.exe"));
    }

    #[test]
    fn self_process_text_snapshot_skips_text_extraction() {
        let snapshot =
            super::capture_text_snapshot(null_mut(), "Edit", self_process_name(), "Smart Shift");

        assert_eq!(snapshot.source, "unsupported");
        assert_eq!(snapshot.attempts.len(), 1);
        assert_eq!(snapshot.attempts[0].source, "self_process");
    }

    #[test]
    fn autostart_value_is_quoted_path_without_arguments() {
        assert_eq!(
            format_autostart_value(r"C:\Apps\smart-shift.exe"),
            r#""C:\Apps\smart-shift.exe""#
        );
    }

    #[test]
    fn ignores_plain_text_changes() {
        let previous = snapshot("abc");
        let mut current = snapshot("abcd");
        current.text_snapshot.selection_start_utf16 = 1;
        current.text_snapshot.selection_end_utf16 = 1;
        current.text_snapshot.line_cursor_utf16 = 1;
        current.text_snapshot.line_cursor_chars = 1;
        current.caret_left = 20;
        current.caret_right = 21;

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::SuppressedTextEdit
        );
    }

    #[test]
    fn emits_for_cursor_move_without_text_change() {
        let previous = snapshot("abc");
        let mut current = snapshot("abc");
        current.text_snapshot.selection_start_utf16 = 1;
        current.text_snapshot.selection_end_utf16 = 1;
        current.text_snapshot.line_cursor_utf16 = 1;
        current.text_snapshot.line_cursor_chars = 1;
        current.caret_left = 20;
        current.caret_right = 21;

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Emit
        );
    }

    #[test]
    fn emits_for_focus_change() {
        let previous = snapshot("abc");
        let mut current = snapshot("xyz");
        current.focus_hwnd = 99;

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Emit
        );
    }

    #[test]
    fn ignores_ime_mode_change_without_relocation() {
        let previous = snapshot("abc");
        let mut current = snapshot("abc");
        current.ime_mode = Some(InputMode::Chinese);

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Ignore
        );
    }

    #[test]
    fn ignores_ime_error_change_without_relocation() {
        let previous = snapshot("abc");
        let mut current = snapshot("abc");
        current.ime_mode = None;
        current.ime_error = Some("ImmGetContext returned null".to_string());

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Ignore
        );
    }

    #[test]
    fn emits_cursor_move_after_suppressed_text_change_when_baseline_updates() {
        let previous = snapshot("abc");
        let mut typed = snapshot("abcd");
        typed.text_snapshot.selection_start_utf16 = 1;
        typed.text_snapshot.selection_end_utf16 = 1;
        typed.text_snapshot.line_cursor_utf16 = 1;
        typed.text_snapshot.line_cursor_chars = 1;
        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &typed, false),
            super::SnapshotTransition::SuppressedTextEdit
        );

        let mut moved = typed.clone();
        moved.text_snapshot.selection_start_utf16 = 2;
        moved.text_snapshot.selection_end_utf16 = 2;
        moved.text_snapshot.line_cursor_utf16 = 2;
        moved.text_snapshot.line_cursor_chars = 2;
        moved.caret_left = 30;
        moved.caret_right = 31;

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&typed), &moved, false),
            super::SnapshotTransition::Emit
        );
    }

    #[test]
    fn emits_when_cursor_moves_to_another_line_with_different_text() {
        let previous = snapshot("first line");
        let mut current = snapshot("second line");
        current.text_snapshot.document_len_utf16 = previous.text_snapshot.document_len_utf16;
        current.text_snapshot.line_index = 1;
        current.text_snapshot.selection_start_utf16 = 3;
        current.text_snapshot.selection_end_utf16 = 3;
        current.text_snapshot.line_cursor_utf16 = 3;
        current.text_snapshot.line_cursor_chars = 3;
        current.caret_top = 40;
        current.caret_bottom = 50;

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Emit
        );
    }

    #[test]
    fn emits_for_wrapped_line_move_when_document_length_is_unchanged() {
        let previous = snapshot("wrapped line segment a");
        let mut current = snapshot("wrapped line segment b");
        current.text_snapshot.line_index = 1;
        current.text_snapshot.selection_start_utf16 = 124;
        current.text_snapshot.selection_end_utf16 = 124;
        current.text_snapshot.line_cursor_utf16 = 54;
        current.text_snapshot.line_cursor_chars = 54;
        current.text_snapshot.document_len_utf16 = previous.text_snapshot.document_len_utf16;

        let mut previous = previous;
        previous.text_snapshot.selection_start_utf16 = 122;
        previous.text_snapshot.selection_end_utf16 = 122;
        previous.text_snapshot.line_cursor_utf16 = 52;
        previous.text_snapshot.line_cursor_chars = 52;

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Emit
        );
    }

    #[test]
    fn still_ignores_same_line_text_edits() {
        let previous = snapshot("abc");
        let mut current = snapshot("abcd");
        current.text_snapshot.selection_start_utf16 = 4;
        current.text_snapshot.selection_end_utf16 = 4;
        current.text_snapshot.line_cursor_utf16 = 4;
        current.text_snapshot.line_cursor_chars = 4;
        current.caret_left = 40;
        current.caret_right = 41;

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Ignore
        );
    }

    #[test]
    fn ignores_same_line_text_change_when_document_length_is_unchanged() {
        let previous = uia_snapshot("");
        let mut current = uia_snapshot("a");
        current.text_snapshot.document_len_utf16 = previous.text_snapshot.document_len_utf16;
        current.text_snapshot.selection_start_utf16 = 1;
        current.text_snapshot.selection_end_utf16 = 1;
        current.text_snapshot.line_cursor_utf16 = 1;
        current.text_snapshot.line_cursor_chars = 1;
        current.caret_left = 20;
        current.caret_right = 21;

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Ignore
        );
    }

    #[test]
    fn ignores_placeholder_replaced_by_pinyin_preview_on_same_line() {
        // Codex/WebView2 keeps document_len constant while the composer swaps
        // between its placeholder and the pinyin preview "c".
        let mut previous = uia_snapshot("和 Codex 一起工作");
        previous.text_snapshot.document_len_utf16 = 11;

        let mut current = uia_snapshot("c");
        current.text_snapshot.document_len_utf16 = 11;
        current.text_snapshot.selection_start_utf16 = 1;
        current.text_snapshot.selection_end_utf16 = 1;
        current.text_snapshot.line_cursor_utf16 = 1;
        current.text_snapshot.line_cursor_chars = 1;
        current.caret_left = 20;
        current.caret_right = 21;

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Ignore
        );
    }

    #[test]
    fn ignores_placeholder_restored_after_pinyin_preview() {
        let mut previous = uia_snapshot("c");
        previous.text_snapshot.document_len_utf16 = 11;
        previous.text_snapshot.selection_start_utf16 = 1;
        previous.text_snapshot.selection_end_utf16 = 1;
        previous.text_snapshot.line_cursor_utf16 = 1;
        previous.text_snapshot.line_cursor_chars = 1;
        previous.caret_left = 20;
        previous.caret_right = 21;

        let mut current = uia_snapshot("和 Codex 一起工作");
        current.text_snapshot.document_len_utf16 = 11;

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Ignore
        );
    }

    #[test]
    fn ignores_placeholder_replaced_by_first_typed_character() {
        // Reported by the ChatGPT/Codex composer: the placeholder is a separate
        // text line (line 1, caret at its end), and typing "c" replaces it while
        // the reported line index moves back to 0.
        let mut previous = uia_snapshot("和 Codex 一起工作");
        previous.text_snapshot.document_len_utf16 = 13;
        previous.text_snapshot.selection_start_utf16 = 12;
        previous.text_snapshot.selection_end_utf16 = 12;
        previous.text_snapshot.line_index = 1;
        previous.text_snapshot.line_cursor_utf16 = 12;
        previous.text_snapshot.line_cursor_chars = 12;

        let mut current = uia_snapshot("c");
        current.text_snapshot.document_len_utf16 = 1;
        current.text_snapshot.selection_start_utf16 = 1;
        current.text_snapshot.selection_end_utf16 = 1;
        current.text_snapshot.line_index = 0;
        current.text_snapshot.line_cursor_utf16 = 1;
        current.text_snapshot.line_cursor_chars = 1;

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Ignore
        );
    }

    #[test]
    fn ignores_placeholder_reappearing_after_text_cleared_at_caret() {
        let mut previous = uia_snapshot("c");
        previous.text_snapshot.document_len_utf16 = 1;
        previous.text_snapshot.selection_start_utf16 = 1;
        previous.text_snapshot.selection_end_utf16 = 1;
        previous.text_snapshot.line_index = 0;
        previous.text_snapshot.line_cursor_utf16 = 1;
        previous.text_snapshot.line_cursor_chars = 1;

        let mut current = uia_snapshot("和 Codex 一起工作");
        current.text_snapshot.document_len_utf16 = 13;
        current.text_snapshot.selection_start_utf16 = 12;
        current.text_snapshot.selection_end_utf16 = 12;
        current.text_snapshot.line_index = 1;
        current.text_snapshot.line_cursor_utf16 = 12;
        current.text_snapshot.line_cursor_chars = 12;

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Ignore
        );
    }

    #[test]
    fn ignores_placeholder_replaced_when_caret_was_at_placeholder_start() {
        let mut previous = uia_snapshot("和 Codex 一起工作");
        previous.text_snapshot.document_len_utf16 = 13;
        previous.text_snapshot.selection_start_utf16 = 0;
        previous.text_snapshot.selection_end_utf16 = 0;
        previous.text_snapshot.line_index = 1;
        previous.text_snapshot.line_cursor_utf16 = 0;
        previous.text_snapshot.line_cursor_chars = 0;

        let mut current = uia_snapshot("c");
        current.text_snapshot.document_len_utf16 = 1;
        current.text_snapshot.selection_start_utf16 = 1;
        current.text_snapshot.selection_end_utf16 = 1;
        current.text_snapshot.line_index = 0;
        current.text_snapshot.line_cursor_utf16 = 1;
        current.text_snapshot.line_cursor_chars = 1;

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Ignore
        );
    }

    #[test]
    fn emits_for_line_change_even_when_document_length_changes() {
        let previous = snapshot("first line");
        let mut current = snapshot("second line");
        current.text_snapshot.document_len_utf16 = previous.text_snapshot.document_len_utf16 + 1;
        current.text_snapshot.line_index = 1;
        current.text_snapshot.selection_start_utf16 = 11;
        current.text_snapshot.selection_end_utf16 = 11;
        current.text_snapshot.line_cursor_utf16 = 0;
        current.text_snapshot.line_cursor_chars = 0;
        current.caret_top = 40;
        current.caret_bottom = 50;

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Emit
        );
    }

    #[test]
    fn ignores_newline_text_edit_even_when_line_changes() {
        let mut previous = snapshot("first line");
        previous.text_snapshot.selection_start_utf16 = previous.text_snapshot.document_len_utf16;
        previous.text_snapshot.selection_end_utf16 = previous.text_snapshot.document_len_utf16;
        previous.text_snapshot.line_cursor_utf16 = previous.text_snapshot.document_len_utf16;
        previous.text_snapshot.line_cursor_chars = previous.text_snapshot.line_text.chars().count();

        let mut current = snapshot("");
        current.text_snapshot.document_len_utf16 = previous.text_snapshot.document_len_utf16 + 2;
        current.text_snapshot.line_index = 1;
        current.text_snapshot.selection_start_utf16 = previous.text_snapshot.document_len_utf16 + 2;
        current.text_snapshot.selection_end_utf16 = previous.text_snapshot.document_len_utf16 + 2;
        current.text_snapshot.line_cursor_utf16 = 0;
        current.text_snapshot.line_cursor_chars = 0;
        current.caret_top = 40;
        current.caret_bottom = 50;

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::SuppressedTextEdit
        );
    }

    #[test]
    fn emits_uia_line_move_when_document_length_changes() {
        let previous = uia_snapshot("  ## PasteDrop");
        let mut current = uia_snapshot("publish to juejin, linux do, hello github, ruan");
        current.text_snapshot.document_len_utf16 = previous.text_snapshot.document_len_utf16 - 3;
        current.text_snapshot.line_index = 10;
        current.text_snapshot.selection_start_utf16 = 93;
        current.text_snapshot.selection_end_utf16 = 93;
        current.text_snapshot.line_cursor_utf16 = 6;
        current.text_snapshot.line_cursor_chars = 6;

        let mut previous = previous;
        previous.text_snapshot.line_index = 9;
        previous.text_snapshot.selection_start_utf16 = 84;
        previous.text_snapshot.selection_end_utf16 = 84;
        previous.text_snapshot.line_cursor_utf16 = 9;
        previous.text_snapshot.line_cursor_chars = 9;

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Emit
        );
    }

    #[test]
    fn still_ignores_uia_same_line_text_edits() {
        let previous = uia_snapshot("abc");
        let mut current = uia_snapshot("abcd");
        current.text_snapshot.selection_start_utf16 = 4;
        current.text_snapshot.selection_end_utf16 = 4;
        current.text_snapshot.line_cursor_utf16 = 4;
        current.text_snapshot.line_cursor_chars = 4;

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Ignore
        );
    }

    #[test]
    fn ignores_followup_cursor_move_after_newline_text_edit() {
        let mut previous = snapshot("让我测试看看");
        previous.text_snapshot.selection_start_utf16 = previous.text_snapshot.document_len_utf16;
        previous.text_snapshot.selection_end_utf16 = previous.text_snapshot.document_len_utf16;
        previous.text_snapshot.line_cursor_utf16 = previous.text_snapshot.document_len_utf16;
        previous.text_snapshot.line_cursor_chars = previous.text_snapshot.line_text.chars().count();

        let mut intermediate = previous.clone();
        intermediate.text_snapshot.document_len_utf16 += 2;

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &intermediate, false),
            super::SnapshotTransition::Ignore
        );

        let mut current = snapshot("");
        current.text_snapshot.document_len_utf16 = intermediate.text_snapshot.document_len_utf16;
        current.text_snapshot.line_index = 1;
        current.text_snapshot.selection_start_utf16 =
            previous.text_snapshot.selection_start_utf16 + 2;
        current.text_snapshot.selection_end_utf16 = previous.text_snapshot.selection_end_utf16 + 2;
        current.text_snapshot.line_cursor_utf16 = 0;
        current.text_snapshot.line_cursor_chars = 0;
        current.caret_top = 40;
        current.caret_bottom = 50;

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&intermediate), &current, true),
            super::SnapshotTransition::Ignore
        );
    }

    #[test]
    fn emits_for_cursor_move_when_document_len_fluctuates_from_uia_noise() {
        // Simulates Chromium UIA ghost-char noise: line text is unchanged, but
        // document_len_utf16 fluctuates slightly between polls.
        let previous = uia_snapshot("hello world");
        let mut current = uia_snapshot("hello world");
        current.text_snapshot.document_len_utf16 = previous.text_snapshot.document_len_utf16 + 1;
        current.text_snapshot.selection_start_utf16 = 3;
        current.text_snapshot.selection_end_utf16 = 3;
        current.text_snapshot.line_cursor_utf16 = 3;
        current.text_snapshot.line_cursor_chars = 3;
        current.caret_left = 30;
        current.caret_right = 31;

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Emit
        );
    }

    #[test]
    fn detects_ime_composition_when_cursor_moves_to_end() {
        let previous = TextSnapshot {
            source: "test",
            document_len_utf16: 10,
            selection_start_utf16: 4,
            selection_end_utf16: 4,
            line_index: 0,
            line_cursor_utf16: 4,
            line_cursor_chars: 4,
            line_text: "变成中文".to_string(),
            attempts: Vec::new(),
        };
        let current = TextSnapshot {
            source: "test",
            document_len_utf16: 11,
            selection_start_utf16: 5,
            selection_end_utf16: 5,
            line_index: 0,
            line_cursor_utf16: 5,
            line_cursor_chars: 5,
            line_text: "变成中文c".to_string(),
            attempts: Vec::new(),
        };
        assert!(looks_like_ime_composition(&previous, &current));
    }

    #[test]
    fn detects_ime_composition_when_cursor_stays_at_start() {
        // Microsoft Pinyin in VS Code keeps cursor at composition start during preview.
        let previous = TextSnapshot {
            source: "test",
            document_len_utf16: 10,
            selection_start_utf16: 4,
            selection_end_utf16: 4,
            line_index: 0,
            line_cursor_utf16: 4,
            line_cursor_chars: 4,
            line_text: "变成中文".to_string(),
            attempts: Vec::new(),
        };
        let current = TextSnapshot {
            source: "test",
            document_len_utf16: 10,
            selection_start_utf16: 4,
            selection_end_utf16: 4,
            line_index: 0,
            line_cursor_utf16: 4,
            line_cursor_chars: 4,
            line_text: "变成中文c".to_string(),
            attempts: Vec::new(),
        };
        assert!(looks_like_ime_composition(&previous, &current));
    }

    #[test]
    fn detects_ime_composition_in_middle_of_line() {
        let previous = TextSnapshot {
            source: "test",
            document_len_utf16: 10,
            selection_start_utf16: 2,
            selection_end_utf16: 2,
            line_index: 0,
            line_cursor_utf16: 2,
            line_cursor_chars: 2,
            line_text: "变成中文".to_string(),
            attempts: Vec::new(),
        };
        let current = TextSnapshot {
            source: "test",
            document_len_utf16: 13,
            selection_start_utf16: 5,
            selection_end_utf16: 5,
            line_index: 0,
            line_cursor_utf16: 5,
            line_cursor_chars: 5,
            line_text: "变成ces中文".to_string(),
            attempts: Vec::new(),
        };
        assert!(looks_like_ime_composition(&previous, &current));
    }

    #[test]
    fn rejects_ime_composition_for_non_ascii_insertion() {
        let previous = TextSnapshot {
            source: "test",
            document_len_utf16: 10,
            selection_start_utf16: 4,
            selection_end_utf16: 4,
            line_index: 0,
            line_cursor_utf16: 4,
            line_cursor_chars: 4,
            line_text: "变成中文".to_string(),
            attempts: Vec::new(),
        };
        let current = TextSnapshot {
            source: "test",
            document_len_utf16: 10,
            selection_start_utf16: 4,
            selection_end_utf16: 4,
            line_index: 0,
            line_cursor_utf16: 4,
            line_cursor_chars: 4,
            line_text: "变成中文好".to_string(),
            attempts: Vec::new(),
        };
        assert!(!looks_like_ime_composition(&previous, &current));
    }

    #[test]
    fn classifies_supported_snapshot_line() {
        let mut snapshot = snapshot("hello world");
        snapshot.text_snapshot.line_cursor_chars = 1;

        let decision = super::classify_snapshot(&snapshot.text_snapshot).unwrap();

        assert_eq!(decision.mode, Some(InputMode::English));
    }

    #[test]
    fn reports_unavailable_classification_for_invalid_cursor() {
        let mut snapshot = snapshot("abc");
        snapshot.text_snapshot.line_cursor_chars = 4;

        assert_eq!(
            super::classify_snapshot(&snapshot.text_snapshot),
            Err((4, 3))
        );
    }

    #[test]
    fn preserves_mode_for_blank_line() {
        let snapshot = snapshot("");
        let decision = super::classify_snapshot(&snapshot.text_snapshot).unwrap();

        assert_eq!(decision.reason, crate::classifier::DecisionReason::NoSignal);
        assert!(super::should_preserve_current_mode(&decision));
    }

    #[test]
    fn preserves_mode_for_uia_placeholder_only_line() {
        let snapshot = uia_snapshot("## --- []");
        let decision = super::classify_snapshot(&snapshot.text_snapshot).unwrap();

        assert_eq!(decision.reason, crate::classifier::DecisionReason::NoSignal);
        assert!(super::should_preserve_current_mode(&decision));
    }

    #[test]
    fn preserves_mode_for_win32_placeholder_only_line() {
        let snapshot = snapshot("## --- []");
        let decision = super::classify_snapshot(&snapshot.text_snapshot).unwrap();

        assert_eq!(decision.reason, crate::classifier::DecisionReason::NoSignal);
        assert!(super::should_preserve_current_mode(&decision));
    }

    #[test]
    fn neutral_gap_prefers_left_language() {
        let mut snapshot = snapshot("中  E");
        snapshot.text_snapshot.line_cursor_chars = 2;
        snapshot.text_snapshot.line_cursor_utf16 = 2;
        let decision = super::classify_snapshot(&snapshot.text_snapshot).unwrap();

        assert_eq!(decision.mode, Some(InputMode::Chinese));
        assert_eq!(
            decision.reason,
            crate::classifier::DecisionReason::NeighborChineseBias
        );
        assert!(!super::should_preserve_current_mode(&decision));
    }

    #[test]
    fn does_not_preserve_mode_for_non_blank_line() {
        let mut snapshot = snapshot("hello world");
        snapshot.text_snapshot.line_cursor_chars = 1;
        let decision = super::classify_snapshot(&snapshot.text_snapshot).unwrap();

        assert!(!super::should_preserve_current_mode(&decision));
    }

    #[test]
    fn chinese_mode_opens_ime() {
        assert!(ime_open_status_for_mode(InputMode::Chinese));
    }

    #[test]
    fn english_mode_closes_ime() {
        assert!(!ime_open_status_for_mode(InputMode::English));
    }

    #[test]
    fn chinese_mode_sets_native_conversion() {
        assert_eq!(
            ime_conversion_status_for_mode(InputMode::Chinese),
            IME_CMODE_NATIVE
        );
    }

    #[test]
    fn english_mode_clears_native_conversion() {
        assert_eq!(ime_conversion_status_for_mode(InputMode::English), 0);
    }

    #[test]
    fn open_status_true_maps_to_chinese_mode() {
        assert_eq!(input_mode_from_open_status(true), InputMode::Chinese);
    }

    #[test]
    fn open_status_false_maps_to_english_mode() {
        assert_eq!(input_mode_from_open_status(false), InputMode::English);
    }

    #[test]
    fn native_conversion_maps_to_chinese_mode() {
        assert_eq!(
            input_mode_from_conversion_status(IME_CMODE_NATIVE),
            InputMode::Chinese
        );
    }

    #[test]
    fn non_native_conversion_maps_to_english_mode() {
        assert_eq!(input_mode_from_conversion_status(0), InputMode::English);
    }

    #[test]
    fn ime_target_prefers_focus_hwnd() {
        let foreground = 1usize as *mut std::ffi::c_void;
        let focus = 2usize as *mut std::ffi::c_void;

        assert_eq!(resolve_ime_target_hwnd(foreground, focus), focus);
    }

    #[test]
    fn ime_target_falls_back_to_foreground_hwnd() {
        let foreground = 1usize as *mut std::ffi::c_void;

        assert_eq!(resolve_ime_target_hwnd(foreground, null_mut()), foreground);
    }

    #[test]
    fn watcher_skips_switch_when_mode_already_matches() {
        let controller = super::WindowsImeController::new();

        let outcome =
            maybe_switch_watcher_mode(&controller, Some(InputMode::Chinese), InputMode::Chinese, false);

        assert_eq!(outcome, Ok(WatcherSwitchOutcome::SkippedAlreadyMatched));
    }

    #[test]
    fn watcher_skips_switch_when_current_mode_is_unknown() {
        let controller = super::WindowsImeController::new();

        let outcome = maybe_switch_watcher_mode(&controller, None, InputMode::English, false);

        assert_eq!(outcome, Ok(WatcherSwitchOutcome::SkippedUnknownCurrentMode));
    }

    #[test]
    fn tray_runtime_control_toggles_pause_state() {
        let control = TrayRuntimeControl::new();

        assert!(!control.is_paused());
        assert!(control.toggle_paused());
        assert!(control.is_paused());
        assert!(!control.toggle_paused());
        assert!(!control.is_paused());
    }

    #[test]
    fn tray_command_id_uses_low_word() {
        assert_eq!(
            super::tray_command_id(Wparam::from(1001u16) << 16 | Wparam::from(42u16)),
            42
        );
    }

    #[test]
    fn tray_callback_event_uses_low_word() {
        assert_eq!(
            super::tray_callback_event((7isize << 16) | WM_RBUTTONUP as isize),
            WM_RBUTTONUP
        );
        assert_eq!(
            super::tray_callback_event((3isize << 16) | WM_LBUTTONUP as isize),
            WM_LBUTTONUP
        );
    }

    // --- extract_line_from_document tests ---

    #[test]
    fn extract_line_from_document_first_line() {
        let doc = "<script>\n\"这是一个用来测试的文件\"\n\n</script>";
        // Cursor at position 3 in first line: "<sc|ript>"
        let result = extract_line_from_document(doc, 3);
        assert_eq!(result, Some("<script>".to_string()));
    }

    #[test]
    fn extract_line_from_document_middle_line() {
        let doc = "<script>\n\"这是一个用来测试的文件\"\n\n</script>";
        // Cursor at position 5 in second line (offset 9 + 5 = 14): "这是|一个用来测试的文件"
        let result = extract_line_from_document(doc, 11);
        assert_eq!(result, Some("\"这是一个用来测试的文件\"".to_string()));
    }

    #[test]
    fn extract_line_from_document_empty_line() {
        let doc = "<script>\n\"这是一个用来测试的文件\"\n\n</script>";
        // Cursor on the empty third line (offset after second \n)
        let chars: Vec<char> = doc.chars().collect();
        let empty_line_offset = chars.iter().position(|&c| c == '\n').unwrap() + 1
            + chars[chars.iter().position(|&c| c == '\n').unwrap() + 1..]
                .iter()
                .position(|&c| c == '\n')
                .unwrap()
            + 1;
        let result = extract_line_from_document(doc, empty_line_offset);
        assert_eq!(result, Some("".to_string()));
    }

    #[test]
    fn extract_line_from_document_last_line() {
        let doc = "<script>\n\"这是一个用来测试的文件\"\n\n</script>";
        // Cursor in last line: "</script>" - use char offset
        let chars: Vec<char> = doc.chars().collect();
        let last_line_start = chars.iter().rposition(|&c| c == '\n').unwrap() + 1;
        let result = extract_line_from_document(doc, last_line_start + 3);
        assert_eq!(result, Some("</script>".to_string()));
    }

    #[test]
    fn extract_line_from_document_single_line() {
        let doc = "hello world";
        let result = extract_line_from_document(doc, 5);
        assert_eq!(result, Some("hello world".to_string()));
    }

    #[test]
    fn extract_line_from_document_cursor_at_start() {
        let doc = "line1\nline2";
        let result = extract_line_from_document(doc, 0);
        assert_eq!(result, Some("line1".to_string()));
    }

    #[test]
    fn extract_line_from_document_cursor_at_end() {
        let doc = "line1\nline2";
        let result = extract_line_from_document(doc, doc.chars().count());
        assert_eq!(result, Some("line2".to_string()));
    }

    #[test]
    fn extract_line_from_document_out_of_bounds() {
        let doc = "hello";
        let result = extract_line_from_document(doc, 100);
        assert_eq!(result, None);
    }

    #[test]
    fn vscode_extension_skips_non_vscode_processes() {
        // Should fail for non-VS Code processes
        let result = super::capture_vscode_extension_text("notepad.exe");
        assert!(result.is_err());
    }

    #[test]
    fn vscode_extension_tries_for_code_exe() {
        // Should attempt connection for Code.exe.
        // When the extension pipe server is not running: pipe_connect_failed.
        // When the extension is active but has no editor: vscode_no_editor.
        let result = super::capture_vscode_extension_text("Code.exe");
        assert!(result.is_err());
    }

    #[test]
    fn vscode_extension_tries_for_cursor_exe() {
        // Should attempt connection for Cursor.exe.
        let result = super::capture_vscode_extension_text("Cursor.exe");
        assert!(result.is_err());
    }

    #[test]
    fn vscode_line_response_parses_correctly() {
        let json = r#"{"line": "const x = 1;", "cursor": 5, "lineNumber": 10, "totalLines": 100, "documentOffset": 50, "documentLength": 200}"#;
        let response: super::VsCodeLineResponse = serde_json::from_str(json).unwrap();
        assert_eq!(response.line, "const x = 1;");
        assert_eq!(response.cursor, 5);
        assert_eq!(response.line_number, 10);
        assert_eq!(response.total_lines, 100);
        assert_eq!(response.document_offset, 50);
        assert_eq!(response.document_length, 200);
    }

    #[test]
    fn vscode_line_response_handles_unicode() {
        let json = r#"{"line": "const 中文 = \"测试\";", "cursor": 8, "lineNumber": 3, "totalLines": 50, "documentOffset": 20, "documentLength": 100}"#;
        let response: super::VsCodeLineResponse = serde_json::from_str(json).unwrap();
        assert_eq!(response.line, "const 中文 = \"测试\";");
        assert_eq!(response.cursor, 8);
        assert_eq!(response.document_offset, 20);
        assert_eq!(response.document_length, 100);
    }

    #[test]
    fn detects_ime_composition_when_cursor_is_inside_insertion() {
        // Some IMEs place the cursor inside the composition string.
        let previous = TextSnapshot {
            source: "test",
            document_len_utf16: 10,
            selection_start_utf16: 2,
            selection_end_utf16: 2,
            line_index: 0,
            line_cursor_utf16: 2,
            line_cursor_chars: 2,
            line_text: "变成中文".to_string(),
            attempts: Vec::new(),
        };
        let current = TextSnapshot {
            source: "test",
            document_len_utf16: 13,
            selection_start_utf16: 4,
            selection_end_utf16: 4,
            line_index: 0,
            line_cursor_utf16: 4,
            line_cursor_chars: 4,
            line_text: "变成ces中文".to_string(),
            attempts: Vec::new(),
        };
        assert!(looks_like_ime_composition(&previous, &current));
    }

    #[test]
    fn ignores_transition_when_cursor_moves_inside_pinyin_composition() {
        // Cursor moves inside a pinyin block without line_text changing.
        let mut previous = snapshot("变成ces中文");
        previous.text_snapshot.source = "vscode_extension";
        previous.text_snapshot.line_cursor_chars = 4;
        previous.text_snapshot.line_cursor_utf16 = 4;
        previous.text_snapshot.selection_start_utf16 = 4;
        previous.text_snapshot.selection_end_utf16 = 4;
        previous.ime_mode = Some(InputMode::Chinese);

        let mut current = snapshot("变成ces中文");
        current.text_snapshot.source = "vscode_extension";
        current.text_snapshot.line_cursor_chars = 5;
        current.text_snapshot.line_cursor_utf16 = 5;
        current.text_snapshot.selection_start_utf16 = 5;
        current.text_snapshot.selection_end_utf16 = 5;
        current.ime_mode = Some(InputMode::Chinese);

        assert_eq!(
            super::classify_snapshot_transition(Some(&previous), &current, false, Some((2, 5))),
            super::SnapshotTransition::Ignore
        );
    }

    #[test]
    fn detects_pinyin_typing_edits_only() {
        let text = |line: &str| snapshot(line).text_snapshot;
        // Pinyin growth and backspace inside the composition count as live pinyin.
        assert_eq!(
            super::pinyin_edit_span(&text("变成中文"), &text("变成ces中文")),
            Some((2, 5))
        );
        assert!(super::pinyin_edit_span(&text("变成ces中文"), &text("变成ce中文")).is_some());
        // A CJK commit ends the composition.
        assert!(super::pinyin_edit_span(&text("变成ces中文"), &text("变成测试中文")).is_none());
        // Pasting ordinary text (with CJK) must not extend the window.
        assert!(super::pinyin_edit_span(&text(""), &text("嗯，这三个bug好像都修好了。")).is_none());
        assert!(super::pinyin_edit_span(&text("abc"), &text("abc")).is_none());
        // An IME commit strips separator apostrophes and ends the composition.
        assert!(
            super::pinyin_edit_span(
                &text("中中中中中e'e'e'e'e'e'e"),
                &text("中中中中中eeeeeee")
            )
            .is_none()
        );
        // Typing or deleting an apostrophe inside a composition stays live.
        assert!(super::pinyin_edit_span(&text("中e"), &text("中e'")).is_some());
        assert!(super::pinyin_edit_span(&text("中e'"), &text("中e")).is_some());
    }

    #[test]
    fn pinyin_span_only_covers_the_edited_run() {
        // "试一下bug修复": pinyin edited at 修复 ([6, 8)) must not cover "bug" ([3, 6)).
        assert!(!super::span_touches_run((6, 8), (3, 6)));
        assert!(super::span_touches_run((5, 8), (5, 8)));
        // Backspace inside the composition is a zero-length span at the caret.
        assert!(super::span_touches_run((6, 6), (5, 8)));
        assert!(!super::span_touches_run((9, 9), (5, 8)));
    }

    #[test]
    fn ignores_source_flip_while_typing_pinyin() {
        // UIA fallback can take over for one poll while the IME edit is in
        // flight. The source flip must not bypass composition suppression.
        let mut previous = snapshot("zhong'wee");
        previous.text_snapshot.source = "uia_text_pattern";
        previous.text_snapshot.document_len_utf16 = 480;
        previous.text_snapshot.line_index = 12;
        previous.text_snapshot.selection_start_utf16 = 208;
        previous.text_snapshot.selection_end_utf16 = 208;
        previous.text_snapshot.line_cursor_utf16 = 5;
        previous.text_snapshot.line_cursor_chars = 5;
        previous.ime_mode = Some(InputMode::Chinese);

        let mut current = snapshot("zhong'ween");
        current.text_snapshot.source = "win32_edit";
        current.text_snapshot.document_len_utf16 = 481;
        current.text_snapshot.line_index = 12;
        current.text_snapshot.selection_start_utf16 = 208;
        current.text_snapshot.selection_end_utf16 = 208;
        current.text_snapshot.line_cursor_utf16 = 5;
        current.text_snapshot.line_cursor_chars = 5;
        current.ime_mode = Some(InputMode::Chinese);

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Ignore
        );
    }

    #[test]
    fn detects_near_miss_for_trace_filter() {
        // Caret inside an English run while the IME is Chinese: should have
        // switched, so the poll is worth tracing.
        let mut chinese_ime = snapshot("中文abc中文");
        chinese_ime.text_snapshot.line_cursor_chars = 3;
        chinese_ime.ime_mode = Some(InputMode::Chinese);
        assert!(super::is_near_miss(&chinese_ime));

        // Same position with the matching IME mode is not interesting.
        let mut matched = snapshot("中文abc中文");
        matched.text_snapshot.line_cursor_chars = 3;
        matched.ime_mode = Some(InputMode::English);
        assert!(!super::is_near_miss(&matched));

        // Empty lines and weak-signal positions are not near misses.
        let mut blank = snapshot("");
        blank.ime_mode = Some(InputMode::Chinese);
        assert!(!super::is_near_miss(&blank));
    }

    #[test]
    fn traces_only_changed_polls() {
        let base = snapshot("abc");
        assert!(!super::trace_state_changed(&base, &base));

        let mut moved = base.clone();
        moved.text_snapshot.line_cursor_chars = 2;
        moved.text_snapshot.selection_start_utf16 = 2;
        moved.text_snapshot.selection_end_utf16 = 2;
        assert!(super::trace_state_changed(&base, &moved));

        // Caret blinking must not flood the trace.
        let mut caret_only = base.clone();
        caret_only.caret_left = 99;
        assert!(!super::trace_state_changed(&base, &caret_only));

        let mut ime = base.clone();
        ime.ime_mode = Some(InputMode::Chinese);
        assert!(super::trace_state_changed(&base, &ime));
    }

    #[test]
    fn uia_composition_check_only_for_chinese_pinyin_run() {
        let mut composing = snapshot("这三个bug好像");
        composing.text_snapshot.line_cursor_chars = 4;
        composing.text_snapshot.line_cursor_utf16 = 4;
        composing.text_snapshot.selection_start_utf16 = 4;
        composing.text_snapshot.selection_end_utf16 = 4;
        composing.ime_mode = Some(InputMode::Chinese);
        assert!(super::uia_composition_check_needed(&composing));

        let mut english = composing.clone();
        english.ime_mode = Some(InputMode::English);
        assert!(!super::uia_composition_check_needed(&english));

        let mut outside = composing.clone();
        outside.text_snapshot.line_cursor_chars = 7;
        outside.text_snapshot.line_cursor_utf16 = 7;
        assert!(!super::uia_composition_check_needed(&outside));

        // Chromium's TextEdit provider reports stale compositions after commit,
        // so the UIA check stays limited to verified native edit controls.
        let mut chromium = composing.clone();
        chromium.text_snapshot.source = "uia_text_pattern";
        assert!(!super::uia_composition_check_needed(&chromium));
    }

    #[test]
    fn detects_we_type_candidate_window_classes() {
        assert!(super::is_ime_candidate_window_class(
            "WeType.NativeCandidate.Direct2D.v2"
        ));
        assert!(super::is_ime_candidate_window_class(
            "WeType.NativeCandidate.Decoration.v2"
        ));
        assert!(!super::is_ime_candidate_window_class("Notepad"));
        assert!(!super::is_ime_candidate_window_class(
            "Windows.UI.Core.CoreWindow"
        ));
    }

    #[test]
    fn emits_caret_move_inside_run_when_ime_is_english() {
        // English mode cannot be composing pinyin, so recency must not suppress.
        let mut previous = snapshot("嗯，这三个bug好像都修好了。");
        previous.text_snapshot.line_cursor_chars = 6;
        previous.text_snapshot.line_cursor_utf16 = 6;
        previous.text_snapshot.selection_start_utf16 = 66;
        previous.text_snapshot.selection_end_utf16 = 66;
        previous.ime_mode = Some(InputMode::English);

        let mut current = previous.clone();
        current.text_snapshot.line_cursor_chars = 7;
        current.text_snapshot.line_cursor_utf16 = 7;
        current.text_snapshot.selection_start_utf16 = 67;
        current.text_snapshot.selection_end_utf16 = 67;

        assert_eq!(
            super::classify_snapshot_transition(Some(&previous), &current, false, Some((5, 8))),
            super::SnapshotTransition::Emit
        );
    }

    #[test]
    fn ignores_caret_rect_only_change_while_composing_pinyin() {
        // Notepad/RichEdit + Microsoft Pinyin: the composition text grows first and
        // GetGUIThreadInfo reports the caret rect one poll later. Text offsets,
        // selection and line index are unchanged, so the caret rect catch-up is not
        // a relocation; treating it as one classified the live pinyin as English
        // and the switch committed "z'z'z" raw.
        let mut previous = snapshot("z'z'z'z'z'z中中中中中");
        previous.text_snapshot.document_len_utf16 = 578;
        previous.text_snapshot.selection_start_utf16 = 546;
        previous.text_snapshot.selection_end_utf16 = 546;
        previous.text_snapshot.line_index = 27;
        previous.text_snapshot.line_cursor_utf16 = 11;
        previous.text_snapshot.line_cursor_chars = 11;
        previous.caret_left = 85;
        previous.caret_right = 86;
        previous.ime_mode = Some(InputMode::Chinese);

        let mut current = previous.clone();
        current.caret_left = 99;
        current.caret_right = 100;

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Ignore
        );
    }

    #[test]
    fn ignores_left_arrow_inside_freshly_typed_pinyin() {
        // Notepad/RichEdit exposes the live composition "… z这里是中文…". Pressing
        // Left moves the caret from the composition end into the run; the text is
        // still being typed, so this must not re-classify to English.
        let mut previous = snapshot("Mixed lineeee:eeeeee z这里是中文 and English in the same line.");
        previous.text_snapshot.document_len_utf16 = 596;
        previous.text_snapshot.selection_start_utf16 = 22;
        previous.text_snapshot.selection_end_utf16 = 22;
        previous.text_snapshot.line_cursor_utf16 = 22;
        previous.text_snapshot.line_cursor_chars = 22;
        previous.ime_mode = Some(InputMode::Chinese);

        let mut current = previous.clone();
        current.text_snapshot.selection_start_utf16 = 21;
        current.text_snapshot.selection_end_utf16 = 21;
        current.text_snapshot.line_cursor_utf16 = 21;
        current.text_snapshot.line_cursor_chars = 21;

        assert_eq!(
            super::classify_snapshot_transition(Some(&previous), &current, false, Some((21, 22))),
            super::SnapshotTransition::Ignore
        );
    }

    #[test]
    fn emits_left_arrow_inside_parked_committed_latin_run() {
        // The same caret move on text that has been parked (no recent edit) is a
        // real relocation inside a committed mixed line and must re-classify.
        let mut previous = snapshot("Mixed lineeee:eeeeee z这里是中文 and English in the same line.");
        previous.text_snapshot.document_len_utf16 = 596;
        previous.text_snapshot.selection_start_utf16 = 22;
        previous.text_snapshot.selection_end_utf16 = 22;
        previous.text_snapshot.line_cursor_utf16 = 22;
        previous.text_snapshot.line_cursor_chars = 22;
        previous.ime_mode = Some(InputMode::Chinese);

        let mut current = previous.clone();
        current.text_snapshot.selection_start_utf16 = 21;
        current.text_snapshot.selection_end_utf16 = 21;
        current.text_snapshot.line_cursor_utf16 = 21;
        current.text_snapshot.line_cursor_chars = 21;

        assert_eq!(
            super::classify_snapshot_transition(Some(&previous), &current, false, None),
            super::SnapshotTransition::Emit
        );
    }

    #[test]
    fn ignores_caret_move_inside_fresh_pinyin_next_to_digits() {
        // Pinyin composed at the start of "123 数字开头 mixed content": the run is
        // not CJK-adjacent, so only the recent-edit signal identifies live pinyin.
        let mut previous = snapshot("z'z123 数字开头 mixed content");
        previous.text_snapshot.document_len_utf16 = 648;
        previous.text_snapshot.line_index = 8;
        previous.text_snapshot.selection_start_utf16 = 306;
        previous.text_snapshot.selection_end_utf16 = 306;
        previous.text_snapshot.line_cursor_utf16 = 1;
        previous.text_snapshot.line_cursor_chars = 1;
        previous.ime_mode = Some(InputMode::Chinese);

        let mut current = previous.clone();
        current.text_snapshot.selection_start_utf16 = 305;
        current.text_snapshot.selection_end_utf16 = 305;
        current.text_snapshot.line_cursor_utf16 = 0;
        current.text_snapshot.line_cursor_chars = 0;

        assert_eq!(
            super::classify_snapshot_transition(Some(&previous), &current, false, Some((0, 3))),
            super::SnapshotTransition::Ignore
        );
    }

    #[test]
    fn emits_caret_move_inside_parked_pinyin_next_to_digits() {
        // The same position without a recent edit is parked text and must emit.
        let mut previous = snapshot("z'z123 数字开头 mixed content");
        previous.text_snapshot.document_len_utf16 = 648;
        previous.text_snapshot.line_index = 8;
        previous.text_snapshot.selection_start_utf16 = 306;
        previous.text_snapshot.selection_end_utf16 = 306;
        previous.text_snapshot.line_cursor_utf16 = 1;
        previous.text_snapshot.line_cursor_chars = 1;
        previous.ime_mode = Some(InputMode::Chinese);

        let mut current = previous.clone();
        current.text_snapshot.selection_start_utf16 = 305;
        current.text_snapshot.selection_end_utf16 = 305;
        current.text_snapshot.line_cursor_utf16 = 0;
        current.text_snapshot.line_cursor_chars = 0;

        assert_eq!(
            super::classify_snapshot_transition(Some(&previous), &current, false, None),
            super::SnapshotTransition::Emit
        );
    }

    #[test]
    fn ignores_caret_move_inside_fresh_pinyin_next_to_space() {
        // The character after the composition may be a space.
        let mut previous = snapshot("z'z 123 数字开头");
        previous.text_snapshot.document_len_utf16 = 640;
        previous.text_snapshot.selection_start_utf16 = 301;
        previous.text_snapshot.selection_end_utf16 = 301;
        previous.text_snapshot.line_cursor_utf16 = 1;
        previous.text_snapshot.line_cursor_chars = 1;
        previous.ime_mode = Some(InputMode::Chinese);

        let mut current = previous.clone();
        current.text_snapshot.selection_start_utf16 = 300;
        current.text_snapshot.selection_end_utf16 = 300;
        current.text_snapshot.line_cursor_utf16 = 0;
        current.text_snapshot.line_cursor_chars = 0;

        assert_eq!(
            super::classify_snapshot_transition(Some(&previous), &current, false, Some((0, 3))),
            super::SnapshotTransition::Ignore
        );
    }

    #[test]
    fn ignores_caret_move_inside_fresh_pinyin_next_to_emoji() {
        // The character after the composition may be an emoji.
        let mut previous = snapshot("z'z🙂 123 数字开头");
        previous.text_snapshot.document_len_utf16 = 642;
        previous.text_snapshot.selection_start_utf16 = 301;
        previous.text_snapshot.selection_end_utf16 = 301;
        previous.text_snapshot.line_cursor_utf16 = 1;
        previous.text_snapshot.line_cursor_chars = 1;
        previous.ime_mode = Some(InputMode::Chinese);

        let mut current = previous.clone();
        current.text_snapshot.selection_start_utf16 = 300;
        current.text_snapshot.selection_end_utf16 = 300;
        current.text_snapshot.line_cursor_utf16 = 0;
        current.text_snapshot.line_cursor_chars = 0;

        assert_eq!(
            super::classify_snapshot_transition(Some(&previous), &current, false, Some((0, 3))),
            super::SnapshotTransition::Ignore
        );
    }

    #[test]
    fn ignores_caret_move_inside_fresh_pinyin_next_to_space_for_uia_source() {
        // The recent-edit rule is not limited to win32_edit: UIA/Chromium sources
        // hit the same composition-next-to-space case, where the CJK-adjacency
        // fallback does not apply.
        let mut previous = snapshot("z'z 123 数字开头");
        previous.text_snapshot.source = "uia_text_pattern";
        previous.text_snapshot.document_len_utf16 = 640;
        previous.text_snapshot.selection_start_utf16 = 301;
        previous.text_snapshot.selection_end_utf16 = 301;
        previous.text_snapshot.line_cursor_utf16 = 1;
        previous.text_snapshot.line_cursor_chars = 1;
        previous.ime_mode = Some(InputMode::Chinese);

        let mut current = previous.clone();
        current.text_snapshot.selection_start_utf16 = 300;
        current.text_snapshot.selection_end_utf16 = 300;
        current.text_snapshot.line_cursor_utf16 = 0;
        current.text_snapshot.line_cursor_chars = 0;

        assert_eq!(
            super::classify_snapshot_transition(Some(&previous), &current, false, Some((0, 3))),
            super::SnapshotTransition::Ignore
        );
    }

    #[test]
    fn emits_parked_three_letter_word_between_cjk_for_uia_source() {
        // "这三个bug好像" in a UIA/Chromium app: the word is CJK-adjacent but has
        // been parked, so moving the caret into it must re-classify. The old
        // unconditional CJK-adjacency fallback swallowed every move here.
        let mut previous = snapshot("嗯，这三个bug好像都修好了。");
        previous.text_snapshot.source = "uia_text_pattern";
        previous.text_snapshot.document_len_utf16 = 332;
        previous.text_snapshot.selection_start_utf16 = 66;
        previous.text_snapshot.selection_end_utf16 = 66;
        previous.text_snapshot.line_index = 1;
        previous.text_snapshot.line_cursor_utf16 = 6;
        previous.text_snapshot.line_cursor_chars = 6;
        previous.ime_mode = Some(InputMode::Chinese);

        let mut current = previous.clone();
        current.text_snapshot.selection_start_utf16 = 67;
        current.text_snapshot.selection_end_utf16 = 67;
        current.text_snapshot.line_cursor_utf16 = 7;
        current.text_snapshot.line_cursor_chars = 7;

        assert_eq!(
            super::classify_snapshot_transition(Some(&previous), &current, false, None),
            super::SnapshotTransition::Emit
        );
        assert_eq!(
            super::classify_snapshot_transition(Some(&previous), &current, false, Some((5, 8))),
            super::SnapshotTransition::Ignore
        );
    }

    #[test]
    fn ignores_title_change_while_typing_on_notepad_first_line() {
        // Windows 11 Notepad derives an unsaved document's title from its first
        // line, so every keystroke there changes foreground_title. That change
        // must not bypass typing suppression and re-classify live pinyin.
        let mut previous = snapshot("Mixed lineeee:eee 这里是中文 and English in the same line.");
        previous.foreground_title =
            "Mixed lineeee:eee 这里是中文 and Engl - Notepad".to_string();
        previous.text_snapshot.document_len_utf16 = 522;
        previous.text_snapshot.selection_start_utf16 = 18;
        previous.text_snapshot.selection_end_utf16 = 18;
        previous.text_snapshot.line_cursor_utf16 = 18;
        previous.text_snapshot.line_cursor_chars = 18;
        previous.ime_mode = Some(InputMode::Chinese);

        let mut current = snapshot("Mixed lineeee:eee z这里是中文 and English in the same line.");
        current.foreground_title =
            "Mixed lineeee:eee z这里是中文 and Engli - Notepad".to_string();
        current.text_snapshot.document_len_utf16 = 523;
        current.text_snapshot.selection_start_utf16 = 19;
        current.text_snapshot.selection_end_utf16 = 19;
        current.text_snapshot.line_cursor_utf16 = 19;
        current.text_snapshot.line_cursor_chars = 19;
        current.ime_mode = Some(InputMode::Chinese);

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::SuppressedTextEdit
        );
    }

    #[test]
    fn ignores_title_only_change() {
        // The title update can arrive a poll after the edit; with text, selection
        // and line unchanged it is not a relocation.
        let mut previous = snapshot("中中中中中");
        previous.foreground_title = "旧标题 - Notepad".to_string();
        previous.text_snapshot.document_len_utf16 = 567;

        let mut current = previous.clone();
        current.foreground_title = "新标题 - Notepad".to_string();

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Ignore
        );
    }

    #[test]
    fn emits_title_change_when_visible_line_is_replaced() {
        // Switching to another tab/document changes the title and replaces the
        // visible line; that is a real relocation, not an edit at the caret.
        let mut previous = snapshot("const value = 42;");
        previous.foreground_title = "a.ts - Notepad".to_string();
        previous.text_snapshot.document_len_utf16 = 500;
        previous.text_snapshot.selection_start_utf16 = 14;
        previous.text_snapshot.selection_end_utf16 = 14;
        previous.text_snapshot.line_cursor_utf16 = 14;
        previous.text_snapshot.line_cursor_chars = 14;

        let mut current = snapshot("中文第一行");
        current.foreground_title = "b.md - Notepad".to_string();
        current.text_snapshot.document_len_utf16 = 800;
        current.text_snapshot.selection_start_utf16 = 5;
        current.text_snapshot.selection_end_utf16 = 5;
        current.text_snapshot.line_cursor_utf16 = 5;
        current.text_snapshot.line_cursor_chars = 5;

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Emit
        );
    }

    #[test]
    fn ignores_title_change_while_deleting() {
        // Deleting a span in a content-titled Notepad document also changes the
        // title; deletion must stay an edit.
        let mut previous = snapshot("abc中文def");
        previous.foreground_title = "abc中文def - Notepad".to_string();
        previous.text_snapshot.document_len_utf16 = 520;
        previous.text_snapshot.selection_start_utf16 = 7;
        previous.text_snapshot.selection_end_utf16 = 7;
        previous.text_snapshot.line_cursor_utf16 = 7;
        previous.text_snapshot.line_cursor_chars = 7;

        let mut current = snapshot("abc中def");
        current.foreground_title = "abc中def - Notepad".to_string();
        current.text_snapshot.document_len_utf16 = 519;
        current.text_snapshot.selection_start_utf16 = 6;
        current.text_snapshot.selection_end_utf16 = 6;
        current.text_snapshot.line_cursor_utf16 = 6;
        current.text_snapshot.line_cursor_chars = 6;

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::SuppressedTextEdit
        );
    }

    #[test]
    fn emits_cursor_move_inside_committed_mixed_line() {
        // Notepad (win32_edit) with a committed mixed line: moving the caret in
        // the leading ASCII token must still emit and re-classify.
        let mut previous = snapshot("ceecece 测测测cece测");
        previous.text_snapshot.line_cursor_chars = 4;
        previous.text_snapshot.line_cursor_utf16 = 4;
        previous.text_snapshot.selection_start_utf16 = 4;
        previous.text_snapshot.selection_end_utf16 = 4;

        let mut current = snapshot("ceecece 测测测cece测");
        current.text_snapshot.line_cursor_chars = 6;
        current.text_snapshot.line_cursor_utf16 = 6;
        current.text_snapshot.selection_start_utf16 = 6;
        current.text_snapshot.selection_end_utf16 = 6;
        current.caret_left = 20;
        current.caret_right = 21;

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Emit
        );
    }

    #[test]
    fn emits_cursor_move_inside_committed_latin_run_next_to_cjk() {
        // Native edit controls never expose IME composition in their text, so a
        // committed "测测测cece测" line must not be treated as composing.
        let mut previous = snapshot("测测测cece测");
        previous.text_snapshot.line_cursor_chars = 5;
        previous.text_snapshot.line_cursor_utf16 = 5;
        previous.text_snapshot.selection_start_utf16 = 5;
        previous.text_snapshot.selection_end_utf16 = 5;

        let mut current = snapshot("测测测cece测");
        current.text_snapshot.line_cursor_chars = 6;
        current.text_snapshot.line_cursor_utf16 = 6;
        current.text_snapshot.selection_start_utf16 = 6;
        current.text_snapshot.selection_end_utf16 = 6;
        current.caret_left = 20;
        current.caret_right = 21;

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Emit
        );
    }

    #[test]
    fn emits_when_space_inserted_before_english_word() {
        let mut previous = snapshot("测试测试cecece");
        previous.text_snapshot.selection_start_utf16 = 4;
        previous.text_snapshot.selection_end_utf16 = 4;
        previous.text_snapshot.line_cursor_utf16 = 4;
        previous.text_snapshot.line_cursor_chars = 4;
        previous.ime_mode = Some(InputMode::Chinese);

        let mut current = snapshot("测试测试 cecece");
        current.text_snapshot.document_len_utf16 = 11;
        current.text_snapshot.selection_start_utf16 = 5;
        current.text_snapshot.selection_end_utf16 = 5;
        current.text_snapshot.line_cursor_utf16 = 5;
        current.text_snapshot.line_cursor_chars = 5;
        current.ime_mode = Some(InputMode::Chinese);

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Emit
        );
    }

    #[test]
    fn emits_when_deleting_cjk_reveals_english_context() {
        // "中abc" with the caret after 中: Backspace removes the CJK character
        // and the caret now sits before the English run.
        let mut previous = snapshot("中abc");
        previous.text_snapshot.document_len_utf16 = 4;
        previous.text_snapshot.selection_start_utf16 = 1;
        previous.text_snapshot.selection_end_utf16 = 1;
        previous.text_snapshot.line_cursor_utf16 = 1;
        previous.text_snapshot.line_cursor_chars = 1;
        previous.ime_mode = Some(InputMode::Chinese);

        let mut current = snapshot("abc");
        current.text_snapshot.document_len_utf16 = 3;
        current.text_snapshot.selection_start_utf16 = 0;
        current.text_snapshot.selection_end_utf16 = 0;
        current.text_snapshot.line_cursor_utf16 = 0;
        current.text_snapshot.line_cursor_chars = 0;
        current.ime_mode = Some(InputMode::Chinese);

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Emit
        );
    }

    #[test]
    fn suppresses_deletion_within_chinese_text() {
        // Deleting inside Chinese text keeps the same language: no switch.
        let mut previous = snapshot("中中中");
        previous.text_snapshot.document_len_utf16 = 3;
        previous.text_snapshot.selection_start_utf16 = 3;
        previous.text_snapshot.selection_end_utf16 = 3;
        previous.text_snapshot.line_cursor_utf16 = 3;
        previous.text_snapshot.line_cursor_chars = 3;
        previous.ime_mode = Some(InputMode::Chinese);

        let mut current = snapshot("中中");
        current.text_snapshot.document_len_utf16 = 2;
        current.text_snapshot.selection_start_utf16 = 2;
        current.text_snapshot.selection_end_utf16 = 2;
        current.text_snapshot.line_cursor_utf16 = 2;
        current.text_snapshot.line_cursor_chars = 2;
        current.ime_mode = Some(InputMode::Chinese);

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::SuppressedTextEdit
        );
    }

    #[test]
    fn suppresses_lowercase_deletion_at_caret() {
        // Deleting lowercase ASCII is indistinguishable from editing a pinyin
        // composition, so it stays an edit even if the context is English.
        let mut previous = snapshot("中abc");
        previous.text_snapshot.document_len_utf16 = 4;
        previous.text_snapshot.selection_start_utf16 = 4;
        previous.text_snapshot.selection_end_utf16 = 4;
        previous.text_snapshot.line_cursor_utf16 = 4;
        previous.text_snapshot.line_cursor_chars = 4;
        previous.ime_mode = Some(InputMode::Chinese);

        let mut current = snapshot("中ab");
        current.text_snapshot.document_len_utf16 = 3;
        current.text_snapshot.selection_start_utf16 = 3;
        current.text_snapshot.selection_end_utf16 = 3;
        current.text_snapshot.line_cursor_utf16 = 3;
        current.text_snapshot.line_cursor_chars = 3;
        current.ime_mode = Some(InputMode::Chinese);

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::SuppressedTextEdit
        );
    }

    #[test]
    fn suppresses_deletion_that_keeps_caret_language() {
        // "bug，" with the caret before the comma: Delete removes the comma but
        // the caret language stays English, so it stays an edit (Bug 15).
        let mut previous = snapshot("bug，");
        previous.text_snapshot.document_len_utf16 = 4;
        previous.text_snapshot.selection_start_utf16 = 3;
        previous.text_snapshot.selection_end_utf16 = 3;
        previous.text_snapshot.line_cursor_utf16 = 3;
        previous.text_snapshot.line_cursor_chars = 3;
        previous.ime_mode = Some(InputMode::Chinese);

        let mut current = snapshot("bug");
        current.text_snapshot.document_len_utf16 = 3;
        current.text_snapshot.selection_start_utf16 = 3;
        current.text_snapshot.selection_end_utf16 = 3;
        current.text_snapshot.line_cursor_utf16 = 3;
        current.text_snapshot.line_cursor_chars = 3;
        current.ime_mode = Some(InputMode::Chinese);

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Ignore
        );
    }

    #[test]
    fn ignores_ime_commit_removing_zero_width_space() {
        // WeType leaves a trailing zero-width space in the Chromium composition.
        // Committing the first candidate (e.g. "bug") removes it, which looks
        // like a caret deletion; the caret language is English before and after,
        // so it must not switch (Bug 15).
        let mut previous = snapshot("比如bug\u{200b}");
        previous.text_snapshot.document_len_utf16 = 177;
        previous.text_snapshot.selection_start_utf16 = 176;
        previous.text_snapshot.selection_end_utf16 = 176;
        previous.text_snapshot.line_index = 3;
        previous.text_snapshot.line_cursor_utf16 = 5;
        previous.text_snapshot.line_cursor_chars = 5;
        previous.ime_mode = Some(InputMode::Chinese);

        let mut current = snapshot("比如bug");
        current.text_snapshot.document_len_utf16 = 176;
        current.text_snapshot.selection_start_utf16 = 176;
        current.text_snapshot.selection_end_utf16 = 176;
        current.text_snapshot.line_index = 3;
        current.text_snapshot.line_cursor_utf16 = 5;
        current.text_snapshot.line_cursor_chars = 5;
        current.ime_mode = Some(InputMode::Chinese);

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Ignore
        );
    }

    #[test]
    fn emits_when_deleting_last_latin_letter_next_to_cjk() {
        // "中e" with the caret after e: Backspace removes the last letter and the
        // caret lands after 中. No pinyin run remains, so it is a relocation.
        let mut previous = snapshot("中e");
        previous.text_snapshot.document_len_utf16 = 2;
        previous.text_snapshot.selection_start_utf16 = 2;
        previous.text_snapshot.selection_end_utf16 = 2;
        previous.text_snapshot.line_cursor_utf16 = 2;
        previous.text_snapshot.line_cursor_chars = 2;
        previous.ime_mode = Some(InputMode::English);

        let mut current = snapshot("中");
        current.text_snapshot.document_len_utf16 = 1;
        current.text_snapshot.selection_start_utf16 = 1;
        current.text_snapshot.selection_end_utf16 = 1;
        current.text_snapshot.line_cursor_utf16 = 1;
        current.text_snapshot.line_cursor_chars = 1;
        current.ime_mode = Some(InputMode::English);

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Emit
        );
    }

    #[test]
    fn suppresses_lowercase_deletion_inside_pinyin_run() {
        // "中zhon" -> "中zho": a pinyin run still touches the caret, so this is
        // a composition edit and must stay suppressed.
        let mut previous = snapshot("中zhon");
        previous.text_snapshot.document_len_utf16 = 5;
        previous.text_snapshot.selection_start_utf16 = 5;
        previous.text_snapshot.selection_end_utf16 = 5;
        previous.text_snapshot.line_cursor_utf16 = 5;
        previous.text_snapshot.line_cursor_chars = 5;
        previous.ime_mode = Some(InputMode::Chinese);

        let mut current = snapshot("中zho");
        current.text_snapshot.document_len_utf16 = 4;
        current.text_snapshot.selection_start_utf16 = 4;
        current.text_snapshot.selection_end_utf16 = 4;
        current.text_snapshot.line_cursor_utf16 = 4;
        current.text_snapshot.line_cursor_chars = 4;
        current.ime_mode = Some(InputMode::Chinese);

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::SuppressedTextEdit
        );
    }

    #[test]
    fn emits_when_space_inserted_before_chinese_word() {
        let mut previous = snapshot("cece测试测试");
        previous.text_snapshot.selection_start_utf16 = 4;
        previous.text_snapshot.selection_end_utf16 = 4;
        previous.text_snapshot.line_cursor_utf16 = 4;
        previous.text_snapshot.line_cursor_chars = 4;
        previous.ime_mode = Some(InputMode::English);

        let mut current = snapshot("cece 测试测试");
        current.text_snapshot.document_len_utf16 = 9;
        current.text_snapshot.selection_start_utf16 = 5;
        current.text_snapshot.selection_end_utf16 = 5;
        current.text_snapshot.line_cursor_utf16 = 5;
        current.text_snapshot.line_cursor_chars = 5;
        current.ime_mode = Some(InputMode::English);

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Emit
        );
    }

    #[test]
    fn emits_when_multiple_spaces_inserted_at_seam() {
        let mut previous = snapshot("测试测试cecece");
        previous.text_snapshot.selection_start_utf16 = 4;
        previous.text_snapshot.selection_end_utf16 = 4;
        previous.text_snapshot.line_cursor_utf16 = 4;
        previous.text_snapshot.line_cursor_chars = 4;
        previous.ime_mode = Some(InputMode::Chinese);

        let mut current = snapshot("测试测试   cecece");
        current.text_snapshot.document_len_utf16 = 13;
        current.text_snapshot.selection_start_utf16 = 7;
        current.text_snapshot.selection_end_utf16 = 7;
        current.text_snapshot.line_cursor_utf16 = 7;
        current.text_snapshot.line_cursor_chars = 7;
        current.ime_mode = Some(InputMode::Chinese);

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::Emit
        );
    }

    #[test]
    fn suppresses_space_insertion_when_mode_already_matches() {
        let mut previous = snapshot("hello");
        previous.text_snapshot.selection_start_utf16 = 5;
        previous.text_snapshot.selection_end_utf16 = 5;
        previous.text_snapshot.line_cursor_utf16 = 5;
        previous.text_snapshot.line_cursor_chars = 5;
        previous.ime_mode = Some(InputMode::English);

        let mut current = snapshot("hello ");
        current.text_snapshot.document_len_utf16 = 6;
        current.text_snapshot.selection_start_utf16 = 6;
        current.text_snapshot.selection_end_utf16 = 6;
        current.text_snapshot.line_cursor_utf16 = 6;
        current.text_snapshot.line_cursor_chars = 6;
        current.ime_mode = Some(InputMode::English);

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::SuppressedTextEdit
        );
    }

    #[test]
    fn suppresses_letter_insertion_at_language_seam() {
        let mut previous = snapshot("测试测试cecece");
        previous.text_snapshot.selection_start_utf16 = 4;
        previous.text_snapshot.selection_end_utf16 = 4;
        previous.text_snapshot.line_cursor_utf16 = 4;
        previous.text_snapshot.line_cursor_chars = 4;
        previous.ime_mode = Some(InputMode::Chinese);

        let mut current = snapshot("测试测试xcecece");
        current.text_snapshot.document_len_utf16 = 11;
        current.text_snapshot.selection_start_utf16 = 5;
        current.text_snapshot.selection_end_utf16 = 5;
        current.text_snapshot.line_cursor_utf16 = 5;
        current.text_snapshot.line_cursor_chars = 5;
        current.ime_mode = Some(InputMode::Chinese);

        assert_eq!(
            super::classify_snapshot_transition_with_state(Some(&previous), &current, false),
            super::SnapshotTransition::SuppressedTextEdit
        );
    }

    #[test]
    fn detects_ime_commit_pinyin_to_cjk_shorter() {
        // "ces" (3 chars) → "测试" (2 chars)
        let previous = TextSnapshot {
            source: "test",
            document_len_utf16: 13,
            selection_start_utf16: 5,
            selection_end_utf16: 5,
            line_index: 0,
            line_cursor_utf16: 5,
            line_cursor_chars: 5,
            line_text: "变成ces中文".to_string(),
            attempts: Vec::new(),
        };
        let current = TextSnapshot {
            source: "test",
            document_len_utf16: 12,
            selection_start_utf16: 4,
            selection_end_utf16: 4,
            line_index: 0,
            line_cursor_utf16: 4,
            line_cursor_chars: 4,
            line_text: "变成测试中文".to_string(),
            attempts: Vec::new(),
        };
        assert!(looks_like_ime_composition(&previous, &current));
    }

    #[test]
    fn detects_ime_commit_pinyin_to_cjk_longer() {
        // "ces" (3 chars) → "测试一下" (4 chars)
        let previous = TextSnapshot {
            source: "test",
            document_len_utf16: 13,
            selection_start_utf16: 5,
            selection_end_utf16: 5,
            line_index: 0,
            line_cursor_utf16: 5,
            line_cursor_chars: 5,
            line_text: "变成ces中文".to_string(),
            attempts: Vec::new(),
        };
        let current = TextSnapshot {
            source: "test",
            document_len_utf16: 14,
            selection_start_utf16: 6,
            selection_end_utf16: 6,
            line_index: 0,
            line_cursor_utf16: 6,
            line_cursor_chars: 6,
            line_text: "变成测试一下中文".to_string(),
            attempts: Vec::new(),
        };
        assert!(looks_like_ime_composition(&previous, &current));
    }

    #[test]
    fn detects_ime_commit_pinyin_with_apostrophe() {
        // "ce'shi" (6 chars) → "测试" (2 chars)
        let previous = TextSnapshot {
            source: "test",
            document_len_utf16: 16,
            selection_start_utf16: 8,
            selection_end_utf16: 8,
            line_index: 0,
            line_cursor_utf16: 8,
            line_cursor_chars: 8,
            line_text: "变成ce'shi中文".to_string(),
            attempts: Vec::new(),
        };
        let current = TextSnapshot {
            source: "test",
            document_len_utf16: 12,
            selection_start_utf16: 4,
            selection_end_utf16: 4,
            line_index: 0,
            line_cursor_utf16: 4,
            line_cursor_chars: 4,
            line_text: "变成测试中文".to_string(),
            attempts: Vec::new(),
        };
        assert!(looks_like_ime_composition(&previous, &current));
    }

    #[test]
    fn rejects_normal_edit_as_ime_commit() {
        // Manual edit in English context: "abc hello def" → "abc 你好 def"
        // "hello" is surrounded by spaces (not CJK), so it should NOT be detected as IME commit.
        let previous = TextSnapshot {
            source: "test",
            document_len_utf16: 13,
            selection_start_utf16: 8,
            selection_end_utf16: 8,
            line_index: 0,
            line_cursor_utf16: 8,
            line_cursor_chars: 8,
            line_text: "abc hello def".to_string(),
            attempts: Vec::new(),
        };
        let current = TextSnapshot {
            source: "test",
            document_len_utf16: 11,
            selection_start_utf16: 6,
            selection_end_utf16: 6,
            line_index: 0,
            line_cursor_utf16: 6,
            line_cursor_chars: 6,
            line_text: "abc 你好 def".to_string(),
            attempts: Vec::new(),
        };
        assert!(!looks_like_ime_composition(&previous, &current));
    }
}
