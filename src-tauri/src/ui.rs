use crate::acceptance::AcceptancePage;
use crate::config::{self, AppConfig};
use crate::i18n::{fill, Language, Texts};
use crate::platform::windows::{WatcherEvent, WindowsImeController};
use crate::SharedState;
use eframe::egui;
use eframe::egui::{Color32, RichText};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const MENU_OPEN: &str = "smart-shift-open";
const MENU_TOGGLE: &str = "smart-shift-toggle";
const MENU_QUIT: &str = "smart-shift-quit";

struct TrayMenu {
    open: MenuItem,
    toggle: MenuItem,
    quit: MenuItem,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Runtime,
    Config,
    Acceptance,
    Logs,
}

struct SmartShiftApp {
    shared: Arc<SharedState>,
    config_edit: AppConfig,
    ime_mode: Option<String>,
    new_app_name: String,
    error: Option<String>,
    log_file_path: String,
    last_poll: Instant,
    show_on_start: bool,
    tray: Option<TrayIcon>,
    tray_menu: Option<TrayMenu>,
    active_tab: Tab,
    acceptance: AcceptancePage,
}

pub fn run(shared: Arc<SharedState>) -> eframe::Result<()> {
    let show_on_start = std::env::args().any(|arg| arg == "--show");
    let icon = window_icon();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Smart Shift")
            .with_inner_size([860.0, 760.0])
            .with_min_inner_size([620.0, 480.0])
            .with_icon(Arc::new(icon))
            .with_visible(false),
        centered: true,
        ..Default::default()
    };

    eframe::run_native(
        "smart-shift",
        options,
        Box::new(move |cc| {
            Ok(Box::new(SmartShiftApp::new(cc, shared, show_on_start)) as Box<dyn eframe::App>)
        }),
    )
}

impl SmartShiftApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        shared: Arc<SharedState>,
        show_on_start: bool,
    ) -> Self {
        cc.egui_ctx.set_theme(egui::Theme::Light);
        let mut visuals = egui::Visuals::light();
        visuals.panel_fill = Color32::from_rgb(247, 244, 239);
        visuals.window_fill = visuals.panel_fill;
        cc.egui_ctx.set_visuals(visuals);
        cc.egui_ctx.style_mut_of(egui::Theme::Light, |style| {
            style.spacing.item_spacing = egui::vec2(8.0, 6.0);
            style.spacing.button_padding = egui::vec2(10.0, 5.0);
        });

        shared.set_ui_context(cc.egui_ctx.clone());

        let config_edit = shared
            .app_config
            .read()
            .map(|config| config.clone())
            .unwrap_or_default();

        let mut app = Self {
            shared,
            config_edit,
            ime_mode: None,
            new_app_name: String::new(),
            error: None,
            log_file_path: String::new(),
            last_poll: Instant::now(),
            show_on_start,
            tray: None,
            tray_menu: None,
            active_tab: if show_on_start {
                Tab::Acceptance
            } else {
                Tab::Runtime
            },
            acceptance: AcceptancePage::new(),
        };

        match create_tray(app.config_edit.language) {
            Ok((tray, tray_menu)) => {
                app.tray = Some(tray);
                app.tray_menu = Some(tray_menu);
            }
            Err(error) => {
                let texts = app.config_edit.language.texts();
                app.error = Some(fill(texts.tray_unavailable, "error", error));
                app.show_on_start = true;
            }
        }

        app.refresh_runtime();
        app
    }

    fn refresh_runtime(&mut self) {
        self.ime_mode = WindowsImeController::new()
            .current_mode()
            .map(|mode| mode.to_string())
            .ok();

        let texts = self.config_edit.language.texts();
        self.log_file_path = self
            .shared
            .event_logger
            .current_log_path()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|_| texts.log_file_unavailable.to_string());

        self.last_poll = Instant::now();
    }

    fn save_config_edit(&mut self) {
        match config::save_config(&self.config_edit) {
            Ok(()) => {
                if let Ok(mut shared_config) = self.shared.app_config.write() {
                    *shared_config = self.config_edit.clone();
                }
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
    }

    fn add_app(&mut self) {
        let name = self.new_app_name.trim().to_string();
        if name.is_empty()
            || self
                .config_edit
                .blacklist
                .iter()
                .any(|item| item.eq_ignore_ascii_case(&name))
        {
            return;
        }

        self.config_edit.blacklist.push(name);
        self.new_app_name.clear();
    }

    fn open_log_folder(&mut self) {
        let texts = self.config_edit.language.texts();
        let dir = self.shared.event_logger.log_dir().to_path_buf();
        if let Err(error) = std::fs::create_dir_all(&dir) {
            self.error = Some(fill(texts.create_log_dir_failed, "error", error));
            return;
        }

        match std::process::Command::new("explorer").arg(&dir).spawn() {
            Ok(_) => self.error = None,
            Err(error) => self.error = Some(fill(texts.open_log_folder_failed, "error", error)),
        }
    }

    fn set_language(&mut self, language: Language) {
        if self.config_edit.language == language {
            return;
        }

        self.config_edit.language = language;
        self.save_config_edit();

        let texts = language.texts();
        if let Some(menu) = &self.tray_menu {
            menu.open.set_text(texts.tray_open);
            menu.toggle.set_text(texts.tray_toggle);
            menu.quit.set_text(texts.tray_quit);
        }
        if let Some(tray) = &self.tray {
            let _ = tray.set_tooltip(Some(texts.tray_tooltip));
        }

        self.refresh_runtime();
        self.shared.request_repaint();
    }

    fn open_panel(&mut self, context: &egui::Context) {
        self.refresh_runtime();
        context.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        context.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    fn handle_tray_events(&mut self, context: &egui::Context) {
        while let Ok(event) = MenuEvent::receiver().try_recv() {
            match event.id.0.as_str() {
                MENU_OPEN => self.open_panel(context),
                MENU_TOGGLE => {
                    self.shared.watcher_control.toggle_paused();
                }
                MENU_QUIT => {
                    self.shared.quit_requested.store(true, Ordering::Relaxed);
                    self.shared.watcher_control.request_stop();
                    context.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                _ => {}
            }
        }

        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                self.open_panel(context);
            }
        }
    }

    fn draw_runtime(&mut self, ui: &mut egui::Ui) {
        let language = self.config_edit.language;
        let texts = language.texts();
        card(ui, texts.runtime_title, |ui| {
            let paused = self.shared.watcher_control.is_paused();
            let debug = self.shared.debug_mode.load(Ordering::Relaxed);

            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(texts.watcher_label).strong());
                let (label, color) = if paused {
                    (texts.status_paused, Color32::from_rgb(154, 90, 0))
                } else {
                    (texts.status_running, Color32::from_rgb(15, 107, 67))
                };
                ui.label(RichText::new(label).strong().color(color));
                ui.add_space(14.0);
                ui.label(RichText::new(texts.current_ime_label).strong());
                ui.label(RichText::new(language.mode_label(self.ime_mode.as_deref())).monospace());
            });

            ui.horizontal_wrapped(|ui| {
                if ui
                    .button(if paused {
                        texts.resume_watcher
                    } else {
                        texts.pause_watcher
                    })
                    .clicked()
                {
                    self.shared.watcher_control.toggle_paused();
                }

                if ui
                    .button(if debug {
                        texts.debug_on
                    } else {
                        texts.debug_off
                    })
                    .clicked()
                {
                    let enabled = !debug;
                    self.shared.debug_mode.store(enabled, Ordering::Relaxed);
                    self.config_edit.debug_mode = enabled;
                    self.save_config_edit();
                }

                if ui.button(texts.refresh).clicked() {
                    self.refresh_runtime();
                }
            });
        });
    }

    fn draw_config(&mut self, ui: &mut egui::Ui) {
        let texts = self.config_edit.language.texts();
        card(ui, texts.configuration_title, |ui| {
            ui.horizontal(|ui| {
                ui.label(texts.poll_interval);
                ui.add(
                    egui::DragValue::new(&mut self.config_edit.poll_interval_ms)
                        .range(50..=1000)
                        .speed(5.0),
                );
            });
            ui.checkbox(&mut self.config_edit.auto_start, texts.auto_start_watcher);
            ui.checkbox(&mut self.config_edit.whitelist_mode, texts.whitelist_mode);

            ui.add_space(4.0);
            ui.label(RichText::new(texts.app_list).strong());
            ui.horizontal(|ui| {
                let response = ui.add(
                    egui::TextEdit::singleline(&mut self.new_app_name)
                        .hint_text(texts.app_name_hint)
                        .desired_width(260.0),
                );
                let add = ui.button(texts.add).clicked()
                    || (response.lost_focus()
                        && ui.input(|input| input.key_pressed(egui::Key::Enter)));
                if add {
                    self.add_app();
                }
            });

            let mut remove = None;
            ui.horizontal_wrapped(|ui| {
                for (index, name) in self.config_edit.blacklist.iter().enumerate() {
                    if ui.button(format!("{name} ×")).clicked() {
                        remove = Some(index);
                    }
                }
            });
            if let Some(index) = remove {
                self.config_edit.blacklist.remove(index);
            }

            if self.config_edit.blacklist.is_empty() {
                let message = if self.config_edit.whitelist_mode {
                    texts.no_whitelist_apps
                } else {
                    texts.no_blacklist_apps
                };
                ui.label(RichText::new(message).small().weak());
            }

            ui.horizontal(|ui| {
                if ui.button(texts.save).clicked() {
                    self.save_config_edit();
                }
                if ui.button(texts.reset).clicked() {
                    let language = self.config_edit.language;
                    self.config_edit = AppConfig::default();
                    self.config_edit.language = language;
                    self.save_config_edit();
                }
            });

            ui.label(RichText::new(texts.configuration_hint).small().weak());
        });
    }

    fn draw_logs(&mut self, ui: &mut egui::Ui) {
        let language = self.config_edit.language;
        let texts = language.texts();
        card(ui, texts.logs_title, |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui.button(texts.open_log_folder).clicked() {
                    self.open_log_folder();
                }
                if ui.button(texts.clear_live).clicked() {
                    self.shared.clear_watcher_events();
                }
                if ui.button(texts.refresh).clicked() {
                    self.refresh_runtime();
                }
            });

            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(texts.today_file).small().strong());
                ui.add(
                    egui::Label::new(RichText::new(&self.log_file_path).monospace().small()).wrap(),
                );
            });

            ui.add_space(6.0);
            ui.label(RichText::new(texts.vscode_events_title).strong());
            let vscode_events = self.shared.vscode_events();
            egui::Frame::new()
                .fill(ui.visuals().faint_bg_color)
                .corner_radius(egui::CornerRadius::same(6))
                .inner_margin(egui::Margin::same(6))
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("vscode-events")
                        .max_height(150.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            if vscode_events.is_empty() {
                                ui.label(RichText::new(texts.no_extension_events).small().weak());
                            }
                            for event in &vscode_events {
                                ui.add(
                                    egui::Label::new(RichText::new(event).monospace().small())
                                        .wrap(),
                                );
                            }
                        });
                });

            ui.add_space(8.0);
            let watcher_events = self.shared.watcher_events();
            ui.horizontal(|ui| {
                ui.label(RichText::new(texts.event_log_title).strong());
                ui.label(
                    RichText::new(fill(texts.event_count, "count", watcher_events.len()))
                        .small()
                        .weak(),
                );
            });

            egui::Frame::new()
                .fill(ui.visuals().faint_bg_color)
                .corner_radius(egui::CornerRadius::same(6))
                .inner_margin(egui::Margin::same(6))
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("watcher-events")
                        .max_height(360.0)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            if watcher_events.is_empty() {
                                ui.label(RichText::new(texts.no_live_events).small().weak());
                            }
                            for event in &watcher_events {
                                draw_event(ui, event, language);
                            }
                        });
                });
        });
    }
}

impl eframe::App for SmartShiftApp {
    fn logic(&mut self, context: &egui::Context, _frame: &mut eframe::Frame) {
        if self.show_on_start {
            self.show_on_start = false;
            context.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            context.send_viewport_cmd(egui::ViewportCommand::Focus);
        }

        self.handle_tray_events(context);

        if context.input(|input| input.viewport().close_requested()) {
            if self.shared.quit_requested.load(Ordering::Relaxed) || self.tray.is_none() {
                self.shared.watcher_control.request_stop();
            } else {
                context.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                context.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            }
        }

        let visible = context.input(|input| input.viewport().visible().unwrap_or(true));
        if visible && self.last_poll.elapsed() >= Duration::from_secs(1) {
            self.refresh_runtime();
        }

        context.request_repaint_after(Duration::from_millis(200));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let language = self.config_edit.language;
        let texts = language.texts();
        let mut pending_language = None;

        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("main-scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(texts.eyebrow)
                                .small()
                                .strong()
                                .color(Color32::from_rgb(140, 74, 47)),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .selectable_label(language == Language::En, "English")
                                .clicked()
                            {
                                pending_language = Some(Language::En);
                            }
                            if ui
                                .selectable_label(language == Language::Zh, "中文")
                                .clicked()
                            {
                                pending_language = Some(Language::Zh);
                            }
                        });
                    });
                    ui.heading(RichText::new("Smart Shift").size(30.0));
                    ui.label(texts.subtitle);
                    ui.add_space(8.0);

                    if let Some(error) = &self.error {
                        banner(
                            ui,
                            Color32::from_rgb(254, 226, 226),
                            Color32::from_rgb(153, 27, 27),
                            Some(texts.error_title),
                            &[error.clone()],
                        );
                        ui.add_space(8.0);
                    }

                    let notices = self.shared.notices();
                    if !notices.is_empty() {
                        banner(
                            ui,
                            Color32::from_rgb(255, 241, 214),
                            Color32::from_rgb(154, 90, 0),
                            Some(texts.startup_check_failed_title),
                            &notices,
                        );
                        ui.add_space(8.0);
                    }

                    ui.horizontal_wrapped(|ui| {
                        ui.selectable_value(&mut self.active_tab, Tab::Runtime, texts.tab_runtime);
                        ui.selectable_value(&mut self.active_tab, Tab::Config, texts.tab_config);
                        ui.selectable_value(
                            &mut self.active_tab,
                            Tab::Acceptance,
                            texts.tab_acceptance,
                        );
                        ui.selectable_value(&mut self.active_tab, Tab::Logs, texts.tab_logs);
                    });
                    ui.separator();
                    ui.add_space(4.0);

                    match self.active_tab {
                        Tab::Runtime => self.draw_runtime(ui),
                        Tab::Config => self.draw_config(ui),
                        Tab::Acceptance => self.acceptance.ui(ui, language),
                        Tab::Logs => self.draw_logs(ui),
                    }
                    ui.add_space(12.0);
                });
        });

        if let Some(language) = pending_language {
            self.set_language(language);
        }
    }
}

fn card(ui: &mut egui::Ui, title: &str, contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::group(ui.style())
        .inner_margin(egui::Margin::same(12))
        .corner_radius(egui::CornerRadius::same(8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).strong().size(16.0));
            ui.add_space(4.0);
            contents(ui);
        });
    ui.add_space(10.0);
}

fn banner(
    ui: &mut egui::Ui,
    fill: Color32,
    text_color: Color32,
    title: Option<&str>,
    lines: &[String],
) {
    egui::Frame::new()
        .fill(fill)
        .corner_radius(egui::CornerRadius::same(6))
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if let Some(title) = title {
                ui.label(RichText::new(title).strong().color(text_color));
            }
            for line in lines {
                ui.add(egui::Label::new(RichText::new(line).color(text_color)).wrap());
            }
        });
}

fn draw_event(ui: &mut egui::Ui, event: &WatcherEvent, language: Language) {
    let texts = language.texts();
    let accent = if event.switched {
        Color32::from_rgb(28, 140, 92)
    } else if event.preserved {
        Color32::from_rgb(212, 122, 36)
    } else {
        Color32::from_rgb(100, 116, 139)
    };

    egui::Frame::new()
        .fill(ui.visuals().extreme_bg_color)
        .corner_radius(egui::CornerRadius::same(6))
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(format!("[{}]", language.source_label(&event.source)))
                        .small()
                        .weak(),
                );
                let line = if event.line_text.is_empty() {
                    texts.empty_line
                } else {
                    &event.line_text
                };
                ui.add(egui::Label::new(RichText::new(line).strong()).wrap());
            });

            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(format!(
                        "{} -> {}",
                        language.mode_label(event.current_mode.as_deref()),
                        language.mode_label(event.target_mode.as_deref())
                    ))
                    .small(),
                );
                ui.label(
                    RichText::new(language.reason_label(&event.reason))
                        .small()
                        .color(accent),
                );
                if event.switched {
                    ui.label(RichText::new(texts.switched).small().strong().color(accent));
                }
                if event.preserved {
                    ui.label(
                        RichText::new(texts.preserved)
                            .small()
                            .strong()
                            .color(accent),
                    );
                }
            });

            if let Some(error) = &event.error {
                let message = fill(texts.error_prefix, "error", error);
                ui.add(
                    egui::Label::new(
                        RichText::new(message)
                            .small()
                            .color(Color32::from_rgb(153, 27, 27)),
                    )
                    .wrap(),
                );
            }

            if event.debug {
                draw_event_debug(ui, event, texts);
            }
        });
    ui.add_space(6.0);
}

fn draw_event_debug(ui: &mut egui::Ui, event: &WatcherEvent, texts: &Texts) {
    let mut lines = Vec::new();
    if let Some(value) = &event.window_title {
        lines.push(fill(texts.debug_window, "value", value));
    }
    if let Some(value) = &event.process_name {
        lines.push(fill(texts.debug_process, "value", value));
    }
    if let Some(value) = &event.focus_class {
        lines.push(fill(texts.debug_focus_class, "value", value));
    }
    if let Some(value) = &event.caret {
        lines.push(fill(texts.debug_caret, "value", value));
    }
    if let Some(value) = event.doc_len {
        lines.push(fill(texts.debug_doc_len, "value", value));
    }
    if let (Some(start), Some(end)) = (event.selection_start, event.selection_end) {
        let message = fill(texts.debug_selection, "start", start);
        lines.push(fill(&message, "end", end));
    }
    if let Some(value) = event.line_number {
        lines.push(fill(texts.debug_line, "value", value));
    }
    if let Some(value) = event.cursor_utf16 {
        lines.push(fill(texts.debug_cursor_utf16, "value", value));
    }
    if let Some(value) = event.cursor_chars {
        lines.push(fill(texts.debug_cursor_chars, "value", value));
    }
    if let Some(value) = &event.ime_error {
        lines.push(fill(texts.debug_ime_error, "value", value));
    }

    if lines.is_empty() {
        return;
    }

    ui.indent("event-debug", |ui| {
        for line in lines {
            ui.add(egui::Label::new(RichText::new(line).small().weak()).wrap());
        }
    });
}

fn create_tray(language: Language) -> Result<(TrayIcon, TrayMenu), String> {
    let texts = language.texts();
    let (rgba, width, height) = load_rgba(include_bytes!("../icons/32x32.png"))
        .map_err(|error| fill(texts.icon_decode_failed, "error", error))?;
    let icon = tray_icon::Icon::from_rgba(rgba, width, height)
        .map_err(|error| fill(texts.invalid_tray_icon, "error", error))?;

    let menu = Menu::new();
    let open = MenuItem::with_id(MENU_OPEN, texts.tray_open, true, None);
    let toggle = MenuItem::with_id(MENU_TOGGLE, texts.tray_toggle, true, None);
    let separator = PredefinedMenuItem::separator();
    let quit = MenuItem::with_id(MENU_QUIT, texts.tray_quit, true, None);
    menu.append_items(&[&open, &toggle, &separator, &quit])
        .map_err(|error| fill(texts.tray_menu_failed, "error", error))?;

    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip(texts.tray_tooltip)
        .with_icon(icon)
        .build()
        .map_err(|error| fill(texts.tray_create_failed, "error", error))?;

    Ok((tray, TrayMenu { open, toggle, quit }))
}

fn window_icon() -> egui::IconData {
    match load_rgba(include_bytes!("../icons/128x128.png")) {
        Ok((rgba, width, height)) => egui::IconData {
            rgba,
            width,
            height,
        },
        Err(_) => egui::IconData::default(),
    }
}

fn load_rgba(bytes: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
    let image = image::load_from_memory(bytes).map_err(|error| error.to_string())?;
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    Ok((rgba.into_raw(), width, height))
}
