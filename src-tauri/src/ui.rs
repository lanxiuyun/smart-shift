use crate::acceptance::{
    char_offset_of_byte, current_char_display, line_with_cursor, AcceptancePage,
};
use crate::config::{self, AppConfig, Theme};
use crate::i18n::{fill, Language};
use crate::platform::windows::{set_launch_on_startup, WindowsImeController};
use crate::SharedState;
use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::group_box::{GroupBox, GroupBoxVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState, NumberInput, Textarea, TextareaState};
use gpui_kit::component::label::Label;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::separator::Separator;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme, IconName, Sizable, Size, ThemeMode};
use gpui_kit::*;
use gpui_kit::prelude::FluentBuilder as _;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows::core::PCWSTR;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    SetForegroundWindow, SetWindowTextW, ShowWindow, SW_HIDE, SW_SHOW,
};

const MENU_OPEN: &str = "smart-shift-open";
const MENU_TOGGLE: &str = "smart-shift-toggle";
const MENU_QUIT: &str = "smart-shift-quit";

const WINDOW_SIZE: (f32, f32) = (860., 760.);
const WINDOW_MIN_SIZE: (f32, f32) = (620., 480.);

struct TrayMenu {
    open: MenuItem,
    toggle: MenuItem,
    quit: MenuItem,
}

struct AppGlobals {
    shared: Arc<SharedState>,
    panel: Entity<Panel>,
    window: AnyWindowHandle,
    tray: Option<TrayIcon>,
    tray_menu: Option<TrayMenu>,
}

impl Global for AppGlobals {}

fn theme_mode(theme: Theme) -> ThemeMode {
    match theme {
        Theme::Dark => ThemeMode::Dark,
        Theme::Light => ThemeMode::Light,
    }
}

/// Outlined section card with a bold foreground title, shared by both tabs.
fn section_card(id: impl Into<ElementId>, title: impl IntoElement, cx: &App) -> GroupBox {
    GroupBox::new().id(id).outline().title(
        div()
            .text_size(px(13.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(cx.theme().foreground)
            .child(title),
    )
}

pub fn run(shared: Arc<SharedState>) -> Result<(), String> {
    let show_on_start = std::env::args().any(|arg| arg == "--show");
    let initial_theme = shared
        .app_config
        .read()
        .map(|config| config.theme)
        .unwrap_or_default();
    let initial_language = shared
        .app_config
        .read()
        .map(|config| config.language)
        .unwrap_or_default();
    let startup_error = Rc::new(RefCell::new(None::<String>));
    let startup_error_after_run = startup_error.clone();

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
        gpui_kit::init(cx);
        gpui_kit::component::Theme::change(theme_mode(initial_theme), None, cx);

        let mut show_on_start = show_on_start;
        let (tray, tray_menu) = match create_tray(initial_language) {
            Ok(result) => result,
            Err(error) => {
                let texts = initial_language.texts();
                shared.push_notice(fill(texts.tray_unavailable, "error", &error));
                show_on_start = true;
                (None, None)
            }
        };

        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(
                None,
                size(px(WINDOW_SIZE.0), px(WINDOW_SIZE.1)),
                cx,
            )),
            window_min_size: Some(size(px(WINDOW_MIN_SIZE.0), px(WINDOW_MIN_SIZE.1))),
            show: show_on_start,
            focus: show_on_start,
            app_id: Some("smart-shift".into()),
            ..Default::default()
        };

        let shared_for_window = shared.clone();
        let startup_error_for_window = startup_error.clone();
        let opened = gpui_kit::open_window(options, cx, move |window, cx| {
            window.on_window_should_close(cx, |window, cx| {
                let Some((shared, panel, has_tray)) = cx.try_global::<AppGlobals>().map(
                    |globals| (globals.shared.clone(), globals.panel.clone(), globals.tray.is_some()),
                ) else {
                    return true;
                };
                if shared.quit_requested.load(Ordering::Relaxed) || !has_tray {
                    true
                } else {
                    set_window_visible(window, false);
                    let _ = panel.update(cx, |panel, cx| {
                        panel.panel_visible = false;
                        cx.notify();
                    });
                    false
                }
            });
            cx.new(|cx| Panel::new(shared_for_window, window, cx, show_on_start))
        });

        match opened {
            Ok((window, panel)) => {
                let _ = window.update(cx, |_, window, _| {
                    set_window_title(window, "Smart Shift");
                });


                cx.set_global(AppGlobals {
                    shared: shared.clone(),
                    panel: panel.clone(),
                    window,
                    tray,
                    tray_menu,
                });

                // Drain tray menu / click events. Runs while the app lives,
                // even when the panel window is hidden or closed.
                cx.spawn(async move |cx| {
                    loop {
                        cx.background_executor()
                            .timer(Duration::from_millis(150))
                            .await;
                        let mut quit_requested = false;
                        cx.update(|cx| {
                            quit_requested = drain_tray_events(cx);
                        });
                        if quit_requested {
                            break;
                        }
                    }
                })
                .detach();
            }
            Err(error) => {
                eprintln!("failed to start the UI: {error}");
                *startup_error_for_window.borrow_mut() = Some(error.to_string());
                cx.quit();
            }
        }
    });

    if let Some(error) = startup_error_after_run.borrow_mut().take() {
        return Err(error);
    }
    Ok(())
}

fn drain_tray_events(cx: &mut App) -> bool {
    let mut quit_requested = false;
    while let Ok(event) = MenuEvent::receiver().try_recv() {
        match event.id.0.as_str() {
            MENU_OPEN => show_panel(cx),
            MENU_TOGGLE => {
                if let Some(shared) = cx
                    .try_global::<AppGlobals>()
                    .map(|globals| globals.shared.clone())
                {
                    shared.watcher_control.toggle_paused();
                }
                notify_panel(cx);
            }
            MENU_QUIT => quit_requested = true,
            _ => {}
        }
    }

    while !quit_requested {
        match TrayIconEvent::receiver().try_recv() {
            Ok(TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }) => show_panel(cx),
            Ok(_) => {}
            Err(_) => break,
        }
    }

    if quit_requested {
        if let Some(shared) = cx
            .try_global::<AppGlobals>()
            .map(|globals| globals.shared.clone())
        {
            shared.quit_requested.store(true, Ordering::Relaxed);
            shared.watcher_control.request_stop();
        }
        cx.quit();
    }
    quit_requested
}

fn show_panel(cx: &mut App) {
    let Some((window, panel)) = cx.try_global::<AppGlobals>().map(|globals| {
        (globals.window, globals.panel.clone())
    }) else {
        return;
    };
    let _ = window.update(cx, |_, window, _| {
        set_window_visible(window, true);
    });
    let _ = panel.update(cx, |panel, cx| {
        panel.refresh_runtime();
        panel.panel_visible = true;
        cx.notify();
    });
}

fn notify_panel(cx: &mut App) {
    let Some(panel) = cx
        .try_global::<AppGlobals>()
        .map(|globals| globals.panel.clone())
    else {
        return;
    };
    let _ = panel.update(cx, |_, cx| {
        cx.notify();
    });
}

fn set_window_visible(window: &Window, visible: bool) {
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return;
    };
    let hwnd = HWND(win32.hwnd.get() as *mut core::ffi::c_void);
    unsafe {
        let _ = ShowWindow(hwnd, if visible { SW_SHOW } else { SW_HIDE });
        if visible {
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

fn set_window_title(window: &Window, title: &str) {
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return;
    };
    let hwnd = HWND(win32.hwnd.get() as *mut core::ffi::c_void);
    let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let _ = SetWindowTextW(hwnd, PCWSTR::from_raw(wide.as_ptr()));
    }
}

struct Panel {
    shared: Arc<SharedState>,
    config_edit: AppConfig,
    ime_mode: Option<String>,
    poll_input: Entity<InputState>,
    app_input: Entity<InputState>,
    error: Option<String>,
    log_file_path: String,
    active_tab: usize,
    acceptance: AcceptancePage,
    sample_states: Vec<Entity<TextareaState>>,
    panel_visible: bool,
    _subscriptions: Vec<Subscription>,
}

impl Panel {
    fn new(
        shared: Arc<SharedState>,
        window: &mut Window,
        cx: &mut Context<Self>,
        show_on_start: bool,
    ) -> Self {
        let config_edit = shared
            .app_config
            .read()
            .map(|config| config.clone())
            .unwrap_or_default();
        let texts = config_edit.language.texts();
        let poll_value = config_edit.poll_interval_ms.to_string();

        let poll_input = cx.new(|cx| {
            let mut state = InputState::new(window, cx);
            state.set_value(poll_value, window, cx);
            state
        });
        let app_input = cx.new(|cx| InputState::new(window, cx).placeholder(texts.app_name_hint));

        // Read-only textareas host the acceptance samples; the probe cursor is
        // the textarea's native caret, updated on every state notification.
        let acceptance = AcceptancePage::new();
        let sample_states = acceptance
            .samples()
            .iter()
            .map(|sample| {
                let text = sample.text();
                cx.new(|cx| {
                    let mut state = TextareaState::new(window, cx).auto_grow(4, 18);
                    state.set_value(text.to_string(), window, cx);
                    state.set_readonly(true, cx);
                    state
                })
            })
            .collect::<Vec<_>>();

        let mut subscriptions = vec![cx.subscribe_in(
            &app_input,
            window,
            |this: &mut Self, _, event: &InputEvent, window: &mut Window, cx: &mut Context<Self>| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.add_app(window, cx);
                }
            },
        )];
        for (index, state) in sample_states.iter().enumerate() {
            subscriptions.push(cx.observe(
                state,
                move |this: &mut Self, state: Entity<TextareaState>, cx: &mut Context<Self>| {
                    this.sync_probe(index, &state, cx);
                },
            ));
        }

        let mut panel = Self {
            shared,
            config_edit,
            ime_mode: None,
            poll_input,
            app_input,
            error: None,
            log_file_path: String::new(),
            active_tab: 0,
            acceptance,
            sample_states,
            panel_visible: show_on_start,
            _subscriptions: subscriptions,
        };

        // Sample IME mode and today's log path once per second while visible.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let Some(panel) = this.upgrade() else {
                    break;
                };
                let _ = panel.update(cx, |panel, cx| {
                    if panel.panel_visible {
                        panel.refresh_runtime();
                        cx.notify();
                    }
                });
            }
        })
        .detach();

        panel.refresh_runtime();
        panel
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
    }

    /// Mirror the sample textarea's native caret into the probe offset.
    fn sync_probe(&mut self, index: usize, state: &Entity<TextareaState>, cx: &mut Context<Self>) {
        let byte_caret = {
            let state = state.read(cx);
            let range = state.selected_range();
            if state.is_selection_reversed() {
                range.start
            } else {
                range.end
            }
        };
        let text = self.acceptance.samples()[index].text();
        let offset = char_offset_of_byte(text, byte_caret);
        if self.acceptance.samples_mut()[index].set_probe(offset) {
            cx.notify();
        }
    }

    fn save_config_edit(&mut self, cx: &mut Context<Self>) {
        let poll_text = self.poll_input.read(cx).value().trim().to_string();
        match poll_text.parse::<u64>() {
            Ok(value) => self.config_edit.poll_interval_ms = value,
            Err(_) => {
                self.error = Some(
                    self.config_edit
                        .language
                        .texts()
                        .poll_interval_invalid
                        .to_string(),
                );
                cx.notify();
                return;
            }
        }

        match config::save_config(&self.config_edit) {
            Ok(()) => {
                if let Ok(mut shared_config) = self.shared.app_config.write() {
                    *shared_config = self.config_edit.clone();
                }
                self.error = match set_launch_on_startup(self.config_edit.launch_on_startup) {
                    Ok(()) => None,
                    Err(error) => Some(error),
                };
            }
            Err(error) => self.error = Some(error),
        }
        cx.notify();
    }

    fn set_language(&mut self, language: Language, cx: &mut Context<Self>) {
        if self.config_edit.language == language {
            return;
        }

        self.config_edit.language = language;
        self.save_config_edit(cx);

        let texts = language.texts();
        if let Some(globals) = cx.try_global::<AppGlobals>() {
            if let Some(menu) = &globals.tray_menu {
                menu.open.set_text(texts.tray_open);
                menu.toggle.set_text(texts.tray_toggle);
                menu.quit.set_text(texts.tray_quit);
            }
            if let Some(tray) = &globals.tray {
                let _ = tray.set_tooltip(Some(texts.tray_tooltip));
            }
        }

        self.refresh_runtime();
        cx.notify();
    }

    fn add_app(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.app_input.read(cx).value().trim().to_string();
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
        self.app_input.update(cx, |state, state_cx| {
            state.set_value(String::new(), window, state_cx);
        });
        cx.notify();
    }

    fn reset_config(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let language = self.config_edit.language;
        let theme = self.config_edit.theme;
        self.config_edit = AppConfig::default();
        self.config_edit.language = language;
        self.config_edit.theme = theme;
        let poll_value = self.config_edit.poll_interval_ms.to_string();
        self.poll_input.update(cx, |state, state_cx| {
            state.set_value(poll_value, window, state_cx);
        });
        self.save_config_edit(cx);
    }

    fn open_log_folder(&mut self, cx: &mut Context<Self>) {
        let texts = self.config_edit.language.texts();
        let dir = self.shared.event_logger.log_dir().to_path_buf();
        if let Err(error) = std::fs::create_dir_all(&dir) {
            self.error = Some(fill(texts.create_log_dir_failed, "error", error));
            cx.notify();
            return;
        }

        match std::process::Command::new("explorer").arg(&dir).spawn() {
            Ok(_) => self.error = None,
            Err(error) => {
                self.error = Some(fill(texts.open_log_folder_failed, "error", error))
            }
        }
        cx.notify();
    }
}

impl Render for Panel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let language = self.config_edit.language;
        let texts = language.texts();
        let theme = cx.theme();
        let background = theme.background;
        let foreground = theme.foreground;
        let muted_foreground = theme.muted_foreground;
        let panel = cx.entity();

        // Header controls (language + theme) shown at the top-right of the content.
        let header_controls = h_flex()
            .items_center()
            .gap_1()
            .child(
                Button::new("lang-zh")
                    .label("中文")
                    .with_size(Size::Small)
                    .map(|button| {
                        if language == Language::Zh {
                            button.primary()
                        } else {
                            button.ghost()
                        }
                    })
                    .on_click({
                        let panel = panel.clone();
                        move |_, _, cx| {
                            panel.update(cx, |panel, cx| panel.set_language(Language::Zh, cx));
                        }
                    }),
            )
            .child(
                Button::new("lang-en")
                    .label("English")
                    .with_size(Size::Small)
                    .map(|button| {
                        if language == Language::En {
                            button.primary()
                        } else {
                            button.ghost()
                        }
                    })
                    .on_click({
                        let panel = panel.clone();
                        move |_, _, cx| {
                            panel.update(cx, |panel, cx| panel.set_language(Language::En, cx));
                        }
                    }),
            )
            .child(
                Button::new("theme-toggle")
                    .icon(match cx.theme().mode {
                        ThemeMode::Dark => IconName::Sun,
                        ThemeMode::Light => IconName::Moon,
                    })
                    .ghost()
                    .with_size(Size::Small)
                    .on_click({
                        let panel = panel.clone();
                        move |_, _, cx| {
                            let next = match cx.theme().mode {
                                ThemeMode::Dark => ThemeMode::Light,
                                ThemeMode::Light => ThemeMode::Dark,
                            };
                            panel.update(cx, |panel, cx| {
                                panel.config_edit.theme = match next {
                                    ThemeMode::Dark => Theme::Dark,
                                    ThemeMode::Light => Theme::Light,
                                };
                                panel.save_config_edit(cx);
                            });
                            gpui_kit::component::Theme::change(next, None, cx);
                            cx.refresh_windows();
                        }
                    }),
            );

        // Banners.
        let mut banners: Vec<AnyElement> = Vec::new();
        if let Some(error) = &self.error {
            banners.push(
                Alert::error("error-banner", error.clone())
                    .title(texts.error_title)
                    .banner()
                    .into_any_element(),
            );
        }
        for (index, notice) in self.shared.notices().into_iter().enumerate() {
            banners.push(
                Alert::warning(
                    SharedString::from(format!("notice-{index}")),
                    notice,
                )
                .title(texts.startup_check_failed_title)
                .banner()
                .into_any_element(),
            );
        }

        let tab_bar = TabBar::new("main-tabs")
            .segmented()
            .children(vec![
                Tab::new().label(texts.tab_runtime),
                Tab::new().label(texts.tab_acceptance),
            ])
            .selected_index(self.active_tab)
            .on_click({
                let panel = panel.clone();
                move |index: &usize, _, cx| {
                    panel.update(cx, |panel, cx| {
                        panel.active_tab = *index;
                        cx.notify();
                    });
                }
            });

        let header_block = h_flex()
            .items_center()
            .justify_between()
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(texts.eyebrow),
                    )
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(muted_foreground)
                            .child(texts.subtitle),
                    ),
            )
            .child(header_controls);

        let tab_content = if self.active_tab == 0 {
            self.render_runtime_tab(cx, panel.clone())
        } else {
            self.render_acceptance_tab(cx)
        };

        let mut content_children: Vec<AnyElement> = Vec::new();
        content_children.push(header_block.into_any_element());
        content_children.extend(banners);
        content_children.push(tab_bar.into_any_element());
        content_children.push(tab_content);

        v_flex()
            .size_full()
            .bg(background)
            .text_color(foreground)
            .child(
                div()
                    .id("main-scroll")
                    .flex_1()
                    .px_4()
                    .pt_3()
                    .pb_6()
                    .child(
                        v_flex()
                            .w_full()
                            .items_center()
                            .child(
                                v_flex()
                                    .w_full()
                                    .max_w(px(720.))
                                    .gap_4()
                                    .children(content_children),
                            ),
                    )
                    .overflow_y_scrollbar(),
            )
    }
}

impl Panel {
    fn render_runtime_tab(&self, cx: &App, panel: Entity<Self>) -> AnyElement {
        let language = self.config_edit.language;
        let texts = language.texts();
        let theme = cx.theme();
        let muted_foreground = theme.muted_foreground;
        let mono_font = theme.mono_font_family.clone();
        let paused = self.shared.watcher_control.is_paused();
        let status_color = if paused {
            theme.warning
        } else {
            theme.success
        };
        let status_text = if paused {
            texts.status_paused
        } else {
            texts.status_running
        };

        let compatibility_notice = Alert::warning("compatibility-notice", texts.unsupported_apps)
            .title(texts.compatibility_title)
            .with_size(Size::Small)
            .into_any_element();

        // Runtime card.
        let runtime_card = section_card("runtime-card", texts.runtime_title, cx).child(
            h_flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    h_flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(Label::new(texts.watcher_label))
                        .child(div().w(px(10.)).h(px(10.)).rounded_full().bg(status_color))
                        .child(
                            div()
                                .text_size(px(14.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(status_color)
                                .child(status_text),
                        )
                        .child(div().w(px(12.)))
                        .child(Label::new(texts.current_ime_label))
                        .child(
                            Tag::secondary()
                                .child(language.mode_label(self.ime_mode.as_deref()).to_string()),
                        ),
                )
                .child(
                    Button::new("pause-toggle")
                        .label(if paused {
                            texts.resume_watcher
                        } else {
                            texts.pause_watcher
                        })
                        .on_click({
                            let panel = panel.clone();
                            move |_, _, cx| {
                                panel.update(cx, |panel, cx| {
                                    panel.shared.watcher_control.toggle_paused();
                                    cx.notify();
                                });
                            }
                        }),
                ),
        );

        // Configuration card.
        let mut chip_row_children: Vec<AnyElement> = Vec::new();
        for (index, name) in self.config_edit.blacklist.iter().enumerate() {
            chip_row_children.push(
                Button::new(SharedString::from(format!("app-{index}")))
                    .label(format!("{name} ×"))
                    .with_size(Size::Small)
                    .outline()
                    .on_click({
                        let panel = panel.clone();
                        move |_, _, cx| {
                            panel.update(cx, |panel, cx| {
                                panel.config_edit.blacklist.remove(index);
                                cx.notify();
                            });
                        }
                    })
                    .into_any_element(),
            );
        }
        let empty_message = if self.config_edit.whitelist_mode {
            texts.no_whitelist_apps
        } else {
            texts.no_blacklist_apps
        };

        let config_card = section_card("config-card", texts.configuration_title, cx).child(
            v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .child(Label::new(texts.poll_interval))
                        .child(div().w(px(140.)).child(NumberInput::new(&self.poll_input))),
                )
                .child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .child(texts.auto_start_watcher)
                        .child(
                            Switch::new("auto-start")
                                .checked(self.config_edit.auto_start)
                                .on_click({
                                    let panel = panel.clone();
                                    move |checked: &bool, _, cx| {
                                        panel.update(cx, |panel, cx| {
                                            panel.config_edit.auto_start = *checked;
                                            cx.notify();
                                        });
                                    }
                                }),
                        ),
                )
                .child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .child(texts.launch_on_startup)
                        .child(
                            Switch::new("launch-startup")
                                .checked(self.config_edit.launch_on_startup)
                                .on_click({
                                    let panel = panel.clone();
                                    move |checked: &bool, _, cx| {
                                        panel.update(cx, |panel, cx| {
                                            panel.config_edit.launch_on_startup = *checked;
                                            cx.notify();
                                        });
                                    }
                                }),
                        ),
                )
                .child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .child(texts.whitelist_mode)
                        .child(
                            Switch::new("whitelist-mode")
                                .checked(self.config_edit.whitelist_mode)
                                .on_click({
                                    let panel = panel.clone();
                                    move |checked: &bool, _, cx| {
                                        panel.update(cx, |panel, cx| {
                                            panel.config_edit.whitelist_mode = *checked;
                                            cx.notify();
                                        });
                                    }
                                }),
                        ),
                )
                .child(Separator::horizontal())
                .child(texts.app_list)
                .child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(Input::new(&self.app_input).w(px(260.)))
                        .child(
                            Button::new("add-app")
                                .label(texts.add)
                                .with_size(Size::Small)
                                .on_click({
                                    let panel = panel.clone();
                                    move |_, window, cx| {
                                        panel.update(cx, |panel, cx| {
                                            panel.add_app(window, cx)
                                        });
                                    }
                                }),
                        ),
                )
                .child(
                    h_flex()
                        .flex_wrap()
                        .gap_1()
                        .children(chip_row_children),
                )
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(muted_foreground)
                        .child(empty_message),
                )
                .child(
                    h_flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(muted_foreground)
                                .child(texts.configuration_hint),
                        )
                        .child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    Button::new("reset-config")
                                        .label(texts.reset)
                                        .with_size(Size::Small)
                                        .on_click({
                                            let panel = panel.clone();
                                            move |_, window, cx| {
                                                panel.update(cx, |panel, cx| {
                                                    panel.reset_config(window, cx)
                                                });
                                            }
                                        }),
                                )
                                .child(
                                    Button::new("save-config")
                                        .label(texts.save)
                                        .primary()
                                        .with_size(Size::Small)
                                        .on_click({
                                            let panel = panel.clone();
                                            move |_, _, cx| {
                                                panel.update(cx, |panel, cx| {
                                                    panel.save_config_edit(cx)
                                                });
                                            }
                                        }),
                                ),
                        ),
                ),
        );

        // Logs card.
        let log_path = self.log_file_path.clone();
        let logs_card = section_card("logs-card", texts.logs_title, cx).child(v_flex()
                .gap_2()
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(muted_foreground)
                        .child(texts.logs_hint),
                )
                .child(
                    h_flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(
                            Button::new("open-log-folder")
                                .label(texts.open_log_folder)
                                .with_size(Size::Small)
                                .on_click({
                                    let panel = panel.clone();
                                    move |_, _, cx| {
                                        panel.update(cx, |panel, cx| {
                                            panel.open_log_folder(cx)
                                        });
                                    }
                                }),
                        )
                        .child(
                            Button::new("copy-log-path")
                                .label(texts.copy_log_path)
                                .with_size(Size::Small)
                                .on_click({
                                    let path = log_path.clone();
                                    move |_, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            path.clone(),
                                        ));
                                    }
                                }),
                        ),
                )
                .child(
                    h_flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(texts.today_file),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_family(mono_font.clone())
                                .text_color(muted_foreground)
                                .child(log_path),
                        ),
                ),
        );

        v_flex()
            .gap_4()
            .children(vec![
                compatibility_notice,
                runtime_card.into_any_element(),
                config_card.into_any_element(),
                logs_card.into_any_element(),
            ])
            .into_any_element()
    }

    fn render_acceptance_tab(&self, cx: &App) -> AnyElement {
        let texts = self.config_edit.language.texts();
        let hint_card = section_card("acceptance-hint", texts.acceptance_title, cx).child(
            div()
                .text_size(px(13.))
                .text_color(cx.theme().muted_foreground)
                .child(texts.acceptance_hint),
        );

        let mut sample_cards = vec![hint_card.into_any_element()];
        for index in 0..self.acceptance.samples().len() {
            sample_cards.push(self.render_sample(index, cx));
        }

        v_flex().gap_4().children(sample_cards).into_any_element()
    }

    fn render_sample(&self, index: usize, cx: &App) -> AnyElement {
        let language = self.config_edit.language;
        let texts = language.texts();
        let theme = cx.theme();
        let muted_foreground = theme.muted_foreground;
        let inner_background = theme.muted;
        let mono_font = theme.mono_font_family.clone();

        let sample = &self.acceptance.samples()[index];
        let result = sample.result();
        let mode_label = result
            .mode
            .as_deref()
            .map(|mode| language.mode_label(Some(mode)).to_string())
            .unwrap_or_else(|| texts.mode_ambiguous.to_string());
        let mode_color = match result.mode.as_deref() {
            Some("chinese") => theme.danger,
            Some("english") => theme.info,
            _ => muted_foreground,
        };

        let line_preview = if result.line_text.is_empty() {
            texts.empty_line.to_string()
        } else {
            line_with_cursor(&result.line_text, result.column)
        };

        let result_panel = v_flex()
            .gap_2()
            .p_3()
            .rounded_md()
            .bg(inner_background)
            .child(
                h_flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(texts.target_mode))
                    .child(
                        div()
                            .text_size(px(18.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(mode_color)
                            .child(mode_label),
                    )
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(muted_foreground)
                            .child(texts.acceptance_keep_current),
                    ),
            )
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(muted_foreground)
                    .child(format!(
                        "{}{}{}",
                        texts.reason_label,
                        texts.label_separator,
                        result
                            .reason
                            .as_deref()
                            .map(|reason| language.reason_label(reason))
                            .unwrap_or(texts.mode_unknown),
                    )),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .items_center()
                    .gap_3()
                    .text_size(px(13.))
                    .child(
                        div().child(format!(
                            "{}{}{}",
                            texts.line_number_label,
                            texts.label_separator,
                            result.line_number
                        )),
                    )
                    .child(
                        div().child(format!(
                            "{}{}{}",
                            texts.cursor_label,
                            texts.label_separator,
                            result.column
                        )),
                    )
                    .child(
                        div().child(format!(
                            "{}{}{}",
                            texts.current_char_label,
                            texts.label_separator,
                            current_char_display(result.current_char, texts),
                        )),
                    ),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(texts.result_line_label),
                    )
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_family(mono_font.clone())
                            .child(line_preview),
                    ),
            );

        section_card(SharedString::from(format!("sample-{index}")), sample.kind().title(texts), cx)
            .child(
                v_flex()
                    .gap_2()
                    .child(Textarea::new(&self.sample_states[index]))
                    .child(result_panel),
            )
            .into_any_element()
    }
}

fn create_tray(language: Language) -> Result<(Option<TrayIcon>, Option<TrayMenu>), String> {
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

    Ok((
        Some(tray),
        Some(TrayMenu {
            open,
            toggle,
            quit,
        }),
    ))
}

fn load_rgba(bytes: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
    let image = image::load_from_memory(bytes).map_err(|error| error.to_string())?;
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    Ok((rgba.into_raw(), width, height))
}
