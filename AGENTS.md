# CLAUDE.md

Behavioral guidelines to reduce common LLM coding mistakes. Merge with project-specific instructions as needed.

**Tradeoff:** These guidelines bias toward caution over speed. For trivial tasks, use judgment.

## 1. Think Before Coding

**Don't assume. Don't hide confusion. Surface tradeoffs.**

Before implementing:
- State your assumptions explicitly. If uncertain, ask.
- If multiple interpretations exist, present them - don't pick silently.
- If a simpler approach exists, say so. Push back when warranted.
- If something is unclear, stop. Name what's confusing. Ask.

## 2. Simplicity First

**Minimum code that solves the problem. Nothing speculative.**

- No features beyond what was asked.
- No abstractions for single-use code.
- No "flexibility" or "configurability" that wasn't requested.
- No error handling for impossible scenarios.
- If you write 200 lines and it could be 50, rewrite it.

Ask yourself: "Would a senior engineer say this is overcomplicated?" If yes, simplify.

## 3. Surgical Changes

**Touch only what you must. Clean up only your own mess.**

When editing existing code:
- Don't "improve" adjacent code, comments, or formatting.
- Don't refactor things that aren't broken.
- Match existing style, even if you'd do it differently.
- If you notice unrelated dead code, mention it - don't delete it.

When your changes create orphans:
- Remove imports/variables/functions that YOUR changes made unused.
- Don't remove pre-existing dead code unless asked.

The test: Every changed line should trace directly to the user's request.

## 4. Goal-Driven Execution

**Define success criteria. Loop until verified.**

Transform tasks into verifiable goals:
- "Add validation" → "Write tests for invalid inputs, then make them pass"
- "Fix the bug" → "Write a test that reproduces it, then make it pass"
- "Refactor X" → "Ensure tests pass before and after"

For multi-step tasks, state a brief plan:
```
1. [Step] → verify: [check]
2. [Step] → verify: [check]
3. [Step] → verify: [check]
```

Strong success criteria let you loop independently. Weak criteria ("make it work") require constant clarification.

---

**These guidelines are working if:** fewer unnecessary changes in diffs, fewer rewrites due to overcomplication, and clarifying questions come before implementation rather than after mistakes.

## 5. File edits: built-in patch only

**Never edit source files with Python, sed, PowerShell, `Set-Content`, redirection, or other scripted text replacement.**

- Always use the built-in `apply_patch` / `virtual_apply_patch` tool to add, update, or delete files.
- If the patch tool fails, fix the patch format or path and retry. Do not fall back to scripts.
- Shell is for reading, listing, building, testing, and running commands - not for rewriting code.

User preference (2026-09-21): 改代码必须用内置补丁工具，禁止用 Python 做文本替换。

--- project-doc ---

# AGENTS.md

## Project Overview

`smart-shift` is a **Windows-first input method editor (IME) auto-switching tool** built as a native Rust desktop application with **GPUI (gpui-kit)**. It watches the active text input location, classifies the current cursor context as Chinese or English, and automatically switches the IME mode when the cursor moves to a context that needs a different mode.

The former Tauri + Vue shell has been removed. All UI, tray handling, configuration, and core logic now live in `src-tauri/` as one Rust application. The directory name is kept only for path compatibility; it is no longer a Tauri project.

**Core experience**:
- Cursor moves to a Chinese paragraph → auto-switch to Chinese IME
- Cursor moves to an English paragraph → auto-switch to English IME
- **Never triggers while typing**; only on cursor movement, focus change, or mouse click
- **Never triggers during IME composition** (pinyin input, etc.)
- Starts hidden in the system tray; the GPUI window is a status/log/configuration panel

**Target users**: Programmers, writers, and anyone who frequently switches between Chinese and English/code input.

**Distribution**: A Windows executable built with `cargo build --release`. Installer packaging is not currently configured.

---

## Architecture Decisions

| Decision | Conclusion |
|----------|------------|
| `command/` fate | **Abandoned**. All functionality is in the desktop app; no separate CLI maintained |
| Desktop UI | **Native GPUI via `gpui-kit` 0.11 (gpui-component 0.11 + gpui-pre 0.3.14)**. No webview, Vue, Vite, or Tauri |
| Tray | **`tray-icon` 0.27 + muda menu**. Created on the GPUI main thread (gpui pumps the Win32 message loop there) |
| Frontend role | **Hybrid resident mode**. Starts hidden; window serves as status/log/configuration panel |
| Release scope | **Public release**. Needs compatibility, onboarding, installer, docs |
| Weak-signal strategy | **Adjacent-first with left bias**. Neutral separators only determine whether a token is touching; the right side takes over only when adjacent, otherwise the left language wins, and no left signal keeps the current mode |
| Monaco editor strategy | **VS Code extension + Named Pipe**. UIA TextPattern is broken for Monaco; extension provides reliable text extraction |
| Configuration | **JSON file** at `%LOCALAPPDATA%\smart-shift\config.json`; imports the old Tauri config once when present |

Do not reintroduce Tauri, Vue, or Vite. A root `package.json` is allowed only as a thin cargo-script wrapper; it must not add frontend dependencies. The only real Node project is `vscode-extension/`.

---

## Technology Stack

- **UI**: gpui-kit 0.11 (GPUI on Direct3D 11 + DirectWrite; CJK falls back via the system font collection)
- **Tray**: tray-icon 0.27 (muda menus)
- **Windows resources**: winresource (exe icon and file metadata)
- **Core engine**: Rust 2021, Win32 FFI, Windows UI Automation
- **VS Code extension**: TypeScript, Named Pipe IPC
- **Windows bindings**: `windows` 0.62 (must stay aligned with wgpu's Windows version)
- **Root scripts**: pnpm (command wrappers only, no dependencies)
- **Platform**: Windows only

---

## Project Structure

```
.
├── src-tauri/                    # Rust desktop application (legacy directory name)
│   ├── src/
│   │   ├── main.rs               # Entry point (GUI subsystem on Windows release)
│   │   ├── lib.rs                # Startup, SharedState, watcher thread
│   │   ├── ui.rs                 # GPUI app (Render view), tray menu, window show/hide, theming
│   │   ├── acceptance.rs         # Acceptance samples: pure probe-classification logic + tests
│   │   ├── config.rs             # AppConfig + JSON persistence + legacy migration
│   │   ├── i18n.rs               # Chinese/English UI strings
│   │   ├── classifier.rs         # Chinese/English classification logic
│   │   ├── context.rs            # Line/cursor context helpers
│   │   ├── ime.rs                # InputMode enum (Chinese/English)
│   │   ├── diagnostics.rs        # Startup IME/UIA checks
│   │   ├── logger.rs             # JSONL event log + per-poll trace + error log + retention
│   │   └── platform/
│   │       ├── mod.rs
│   │       └── windows.rs        # Win32 watcher, IME control, UIA/Win32 extraction
│   ├── icons/                    # Window/tray icons (embedded at compile time)
│   ├── build.rs                  # Embeds the Windows icon and version metadata
│   ├── Cargo.toml
│   └── Cargo.lock
├── vscode-extension/             # VS Code/Cursor extension for Monaco text extraction
├── command/                      # (LEGACY) Old standalone CLI — not part of the build
├── docs/
│   └── watcher-behavior.md
├── package.json                  # pnpm scripts wrapping cargo commands
├── DevelopmentPlan.md
└── README.md
```

---

## Build and Development Commands

All application commands run from `src-tauri/`.

From the repository root, the same commands are available through pnpm:

```bash
pnpm dev   # cargo watch: rebuild and relaunch the dev instance on Rust source changes
pnpm build # cargo build --release --manifest-path src-tauri/Cargo.toml
pnpm test  # cargo test --manifest-path src-tauri/Cargo.toml
```

`pnpm dev` requires cargo-watch (`cargo install cargo-watch`). It watches `src-tauri/src`,
`Cargo.toml`, and `build.rs`, kills the previous `smart-shift.exe`, rebuilds, and relaunches
`--show`; a failed build leaves the watcher running. For a one-off run without the watcher,
use `cargo run --manifest-path src-tauri/Cargo.toml -- --show`.

No `pnpm install` is required for these root scripts.

```bash
cd src-tauri

# Run hidden in the system tray (normal behavior)
cargo run

# Run and open the control panel immediately (development)
cargo run -- --show

# Type-check
cargo check

# Run unit tests
cargo test

# Release build
cargo build --release
```

Release executable: `src-tauri/target/release/smart-shift.exe`.

### VS Code Extension (`vscode-extension/` directory)

```bash
cd vscode-extension
npm install
npm run compile
npx vsce package --allow-missing-repository --allow-star-activation

# Install to Cursor (Windows)
"cursor" --install-extension smart-shift-vscode-0.1.0.vsix --force
```

**Agent workflow**: After every change to `vscode-extension/src/extension.ts`, the agent must:
1. Run `cd vscode-extension && npm run compile && npx vsce package --allow-missing-repository --allow-star-activation`
2. Install the new `.vsix` to Cursor.
3. Ask the user to reload the window (`Developer: Reload Window`).

The extension provides a **Webview Monitor Panel** (`Smart Shift Monitor`). If it shows a Service Worker error, ensure the HTML includes `<meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline';">`.

---

## Code Style Guidelines

### Rust

- Edition 2021; standard naming (`PascalCase` types, `snake_case` functions/variables).
- Platform code uses `unsafe` Win32 FFI, wrapped in safe abstractions where practical.
- Use `Result<_, String>` for UI/platform boundary errors.
- Keep the engine independent of GPUI where possible; `ui.rs` is the only UI-aware module.
- Do not add dependencies without a concrete need. Keep `windows` at 0.62 (gpui-pre 0.3.14 uses the same version).

### GPUI (gpui-kit)

- `gpui-kit` is the umbrella crate: `gpui_kit::*` re-exports GPUI itself, components live under `gpui_kit::component::*`, and `gpui_kit::init(cx)` must run before opening windows.
- The app root is a `Render` view (`Panel` in `ui.rs`). State changes end with `cx.notify()`.
- `gpui_kit::open_window` wraps the root view in `base::Root` and returns `(AnyWindowHandle, Entity<V>)`; use `AnyWindowHandle::update` for window-level operations.
- The window starts hidden (`WindowOptions::show = false`) unless `--show`. Re-show it with `ShowWindow(SW_SHOW)` + `SetForegroundWindow` through the raw HWND (`raw-window-handle`), because GPUI has no public runtime `hide()`.
- Close interception: `window.on_window_should_close` returns `false` to veto; the panel hides to tray instead. Real exit only happens through the tray Quit.
- Theme switching uses `Theme::change(ThemeMode::Dark/Light, None, cx)` from gpui-component; the chosen mode persists in `config.theme`.
- Timers: `cx.spawn` + `cx.background_executor().timer(...)` loops (tray drain every 150 ms, runtime refresh every 1 s). They keep running while the window is hidden.
- Acceptance samples are read-only; the probe cursor is placed by clicking per-character spans (char-level wrapping is a known tradeoff, no text editing in the UI).

---

## Testing Instructions

The project uses standard `cargo test` with inline `#[cfg(test)]` modules. There is no frontend test framework.

Tests exist in:
- `src-tauri/src/classifier.rs` — CJK detection, neighbor bias, fallback
- `src-tauri/src/platform/windows.rs` — 70+ tests covering snapshot transitions, adapter selection, ghost-character stripping, UTF-16 conversion, IME mapping, watcher switch logic, tray control, Named Pipe protocol, composition detection, and typing suppression
- `src-tauri/src/logger.rs` — JSONL logging and tail reads
- `src-tauri/src/acceptance.rs` — line/cursor mapping for the acceptance page

Run all tests:

```bash
cd src-tauri && cargo test
```

Or from the repository root: `pnpm test`.

---

## Architecture and Module Divisions

### Four Layers

1. **Rule layer** (`classifier.rs` + `context.rs`): pure logic, platform-agnostic.
2. **Platform layer** (`platform/windows.rs`): Win32/UIA interaction, IME control, text extraction, watcher loop.
3. **Integration layer** (`lib.rs`): startup, single-instance mutex, config load, watcher thread with panic guard, `SharedState`.
4. **UI layer** (`ui.rs`): GPUI app, tray menu, panel window, close-to-tray behavior.

The engine writes its own log records through `EventLogger` and never imports GPUI or tray types. The UI does not display watcher events; the daily JSONL file is the diagnostic source of truth (events plus per-poll traces, always on), and the terminal prints a compact mirror of switch events.

### Text Snapshot Sources (Priority Order)

1. **`vscode_extension`**: VS Code extension via Named Pipe (`\\.\pipe\smart-shift-vscode`). Highest priority for Monaco editors (VS Code, Cursor, Obsidian).
2. **`win32_edit`**: Win32 Edit/RichEdit controls via `EM_*` messages.
3. **`app_adapter`**: Chromium/Electron adapter with ghost-character cleanup.
4. **`uia_text_pattern`**: Windows UI Automation `TextPattern` fallback.

### IME Composition Detection

The watcher uses `ImmGetCompositionStringW` with `GCS_COMPSTR`. When composition is detected, IME switching is skipped to avoid interrupting pinyin/Japanese input.

### IME Switch Path (fallback chain)

1. Default IME window conversion mode (`IMC_GETCONVERSIONMODE` / `IMC_SETCONVERSIONMODE`)
2. Direct HIMC conversion status (`ImmGetConversionStatus` / `ImmSetConversionStatus`)
3. IMM open status (`ImmGetOpenStatus` / `ImmSetOpenStatus`)
4. Default IME window open status (`IMC_GETOPENSTATUS` / `IMC_SETOPENSTATUS`)
5. Verification readback after each write

### Event Flow

```
ForegroundWatcher::run_until_controlled
  └── capture_foreground_snapshot
        └── is_ime_composing / candidate-window visible? → skip if true
              └── classify_snapshot_transition
                    └── looks_like_typing? → suppress if true
                          └── classify_snapshot / should_preserve_current_mode / maybe_switch_watcher_mode
                                └── emit_watcher_event
                                      └── EventLogger::append_event   (kind="event")
                                            └── daily JSONL file
                                └── trace (Emit always; Suppressed/Ignore only near-miss;
                                      composition start only, not every keystroke)
                                      └── EventLogger::append_trace   (kind="trace")
```

---

## Key Development Conventions

### Trigger Rules

The watcher polls on an interval and must **only emit on cursor/focus relocation**, not during typing.

**Should trigger:**
- Foreground window changed
- Focused input control changed
- Cursor moved within the same input control
- Selection changed within the same input control
- Mouse click moved the insertion point
- Long wrapped text moved to another visible line while document length stayed the same
- Cursor moved to another line even if the reported document length changes
- UIA editor cursor moved to another UIA line, even if the reported document length changes

**Should NOT trigger:**
- Typing characters
- Deleting characters (except the deletion exception below)
- Pressing `Enter` to create a new blank line
- IME commit that changes document length without a line relocation
- Manual IME mode toggle by itself (e.g., pressing `Shift`)
- **IME composition** (pinyin input, Japanese IME, etc.)
- **The Smart Shift process itself** (the acceptance page must not feed back into the watcher)

**Space exception:** inserting whitespace at the caret is the only typing action that may trigger a
switch. When the new caret is directly adjacent to a language token on the right and the resulting
mode differs from the current IME mode, the watcher re-classifies as if the caret had been moved
there. All other text input remains suppressed.

**Deletion exception:** deleting at the caret normally stays suppressed, but when the deletion
changes the language at the caret (the caret crosses a language boundary) and the new context needs
the other language, the watcher re-classifies as if the caret had been moved there. Deleting a
punctuator or any deletion that leaves the caret language unchanged stays an edit. Deleting lowercase
ASCII or apostrophes is suppressed only while a pinyin run still touches the caret (indistinguishable
from editing a composition); once that run is gone the deletion may re-classify.


### Ambiguity and Weak Signal Protection

Chinese and English characters are language tokens. Whitespace, punctuation, brackets, digits, symbols, emoji, and other unmapped characters are neutral separators. Neutral separators never vote for a language, but they determine whether a token is touching the caret:

- Left character is Chinese/English → use that language.
- Otherwise, right character is Chinese/English → use that language.
- Otherwise, nearest Chinese/English on the left → use that language.
- Otherwise → `mode = None`: `NoSignal` when the line has no language at all, `NoNearbySignal` when language exists only to the right and is not adjacent.

Separator count and type do not matter. At a direct language-language boundary with no separator, the left character wins. The watcher preserves the current IME for every `mode = None` decision (`should_preserve_current_mode` checks `decision.mode.is_none()`).

### UIA Line Semantics

For UIA `TextPattern`, `line_index` and cursor offsets follow `TextUnit_Line`, not raw newline characters. This matters for Electron/Chromium editors where rendered Markdown lines differ from source newlines.

### App Adapter Selection

Chromium/Electron adapters are selected by **control class plus process name**, not class alone.

### VS Code Extension Protocol

Named Pipe: `\\.\pipe\smart-shift-vscode`

**Requests:** `GET_LINE`, `PING`

**Responses:**
```json
{
  "line": "const x = 1;",
  "cursor": 5,
  "lineNumber": 10,
  "totalLines": 100,
  "composing": false
}
```

---

## UI Behavior

- **Startup**: hidden in the tray by default. `cargo run -- --show` opens the panel immediately for development.
- **Tray menu**: `Open`, `Pause / Resume`, `Quit`.
- **Close button**: hides the window while the tray exists; exits if tray creation failed.
- **Quit**: sets `quit_requested`, stops the watcher, and closes the viewport.
- **Panel tabs**: Overview and Acceptance. Overview holds watcher status, an app policy card with independent blacklist/whitelist modes and counts, configuration (poll interval, auto start, launch on startup), and the log card (clickable today's file, open folder, copy path). Startup always opens on Overview, including `--show`. There is no debug switch and no live log view: the log file always records events plus per-poll traces, and the terminal is the developer view.
- **Acceptance page**: three read-only mixed Chinese/English samples. Clicking any character places the probe cursor and updates the current line preview, line number, line offset, current character, target mode, and classifier reason in real time. The page shows the raw classifier decision; the watcher still preserves the current mode on weak-signal blank lines.
- **Overview refresh**: the log file path is refreshed once per second only while the window is visible.
- **Configuration**: saved to JSON automatically on every change. Poll interval changes take effect after restart.
- **Launch on startup**: `launch_on_startup` registers/removes `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\smart-shift` (quoted exe path, no arguments, so boot launches stay hidden in the tray) when toggled via `set_launch_on_startup` in `platform/windows.rs`.
- **Language**: Chinese is the default. The header switch updates the panel and tray menu immediately and persists in config.
- **Theme**: dark by default. The header sun/moon button toggles dark/light immediately and persists in config.

**Config format** (`%LOCALAPPDATA%\smart-shift\config.json`):
```json
{
  "poll_interval_ms": 250,
  "auto_start": true,
  "launch_on_startup": false,
  "blacklist": [],
  "whitelist": [],
  "whitelist_mode": false,
  "language": "zh",
  "theme": "dark"
}
```

Legacy migration reads `%APPDATA%\com.lanxiuyun.smart-shift\config.json` (Tauri store format, key `app_config`) once when the new file does not exist.

---

## Security Considerations

- The engine uses extensive `unsafe` Win32 FFI; correctness depends on COM initialization and HWND lifetime management.
- Single-instance protection uses the named mutex `smart-shift-tauri`, intentionally kept so an installed Tauri build and this build cannot run simultaneously.
- There is no webview or CSP anymore; do not add remote content loading to the native panel.
- The app reads foreground window text and IME state. Keep network access out of the core loop.

---

## Important Notes for Agents

- **Do not reintroduce Tauri or Vue.** The UI is native GPUI.
- `src-tauri/` is a legacy folder name, not an indication that Tauri remains.
- The root `package.json` is only a pnpm-to-cargo wrapper; do not add frontend dependencies to it.
- When modifying watcher behavior, **add or update unit tests** in `src-tauri/src/platform/windows.rs`.
- Be careful with UIA lines, wrapped visible lines, and raw newline-delimited lines; they are not interchangeable.
- Microsoft Pinyin compatibility requires the conversion-mode path (`IME_CMODE_NATIVE`), not only IMM open status.
- The classifier uses adjacent-first, left-bias resolution; neutral separators only affect adjacency. `NoSignal` and `NoNearbySignal` must preserve the current mode, never force Chinese.
- Never slice a `&str` by a character count. Convert character offsets to UTF-16 with `utf16_len_of_char_prefix` (or use `char_indices`) before taking lengths; CJK text makes byte and character offsets diverge.
- `WatcherEvent` is written on every watcher trigger (Emit); when adding fields, update the logger (`logger.rs`). Debug mode additionally writes per-poll `kind:"trace"` records with `prev`/`cur` snapshots (file only, no console output); the UI does not render watcher events.
- Keep the `windows` crate at 0.62; gpui-pre 0.3.14 uses the same version.
- `build.rs` embeds `icons/icon.ico` and version metadata with winresource. Keep `icon.ico`, `32x32.png`, and `128x128.png` in sync when changing the app icon.
- `tray-icon` must be created on the GPUI main thread; inside `ui::run` (the `Application::run` closure) is the correct place.
- GPUI windows created with `show: false` appear on first `activate_window()`; after a runtime `ShowWindow(SW_HIDE)` they are re-shown by the raw-HWND helper in `ui.rs`.
- The VS Code extension must be installed separately for Monaco editor support.
- IME composition detection uses `ImmGetCompositionStringW` with `GCS_COMPSTR`.
