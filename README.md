# Smart Shift

Windows 输入法自动切换工具：光标进入中文段落时切到中文，进入英文/代码段落时切到英文。只在光标移动、焦点切换或鼠标点击时判断，打字和输入法组合期间不会触发。

当前版本是 **Rust + GPUI (gpui-kit)** 原生桌面应用，已移除 Tauri、Vue 和 Vite。根目录只保留一个用于包装 cargo 命令的 `package.json`，不包含前端依赖。程序启动后常驻系统托盘，主窗口用于查看状态、配置和实时日志。

## 功能

- 基于光标上下文自动切换中英文输入法
- 监听前台窗口、焦点控件、光标/选区变化
- 输入法组合状态检测，避免打断拼音输入
- 按光标紧邻中英文、否则左侧最近的词块判断；分隔符只影响紧贴关系，右侧不紧贴不主动切换，无信号保持当前输入法
- 系统托盘：打开面板、暂停/恢复、退出
- 中英文界面切换，默认中文
- 深色/浅色主题切换，默认深色
- 算法验收页：3 组中英混排文本，点击任意字符放置探针，实时显示目标模式与原因
- 关闭窗口时隐藏到托盘，不退出程序
- 应用黑名单/白名单
- 分类器测试工具
- VS Code / Cursor / Obsidian 的 Monaco 编辑器支持（需安装配套 VS Code 扩展）
- JSONL 事件日志，按日期落盘，保留 7 天

## 构建与运行

需要 Rust 1.95+、Windows 和 pnpm。根目录脚本不需要 `pnpm install`。

```bash
# 仓库根目录
pnpm dev   # 监听 Rust 改动，自动重编译并重启开发实例
pnpm build # 发布构建
pnpm test  # Rust 测试
```

`pnpm dev` 需要先安装 cargo-watch：`cargo install cargo-watch`。改动 `src-tauri/src`、`Cargo.toml` 或 `build.rs` 后会停掉旧实例、增量编译并重新打开开发面板（约 6～10 秒），编译失败时保持监听，下次改对后自动启动。

也可以直接使用 cargo：

```bash
cd src-tauri

# 开发：直接打开控制面板
cargo run -- --show

# 正常运行：启动后隐藏到系统托盘
cargo run

# 运行测试
cargo test

# 发布构建
cargo build --release
```

发布产物：`src-tauri/target/release/smart-shift.exe`。

## 使用

- 启动后默认不弹窗，从系统托盘图标打开“打开面板”。
- 托盘菜单可 `Pause / Resume` 和 `Quit`。
- 点击窗口关闭按钮会隐藏到托盘；只有托盘 `Quit` 才退出。
- 配置保存于 `%LOCALAPPDATA%\smart-shift\config.json`。
- 界面语言可在面板顶部切换，并会保存到配置（`language` 为 `zh` 或 `en`）。
- 日志保存于 `%LOCALAPPDATA%\smart-shift\logs\`，面板中可直接打开。
- 首次运行会自动读取旧的 Tauri 配置 `%APPDATA%\com.lanxiuyun.smart-shift\config.json`。

## VS Code / Cursor 扩展

Monaco 编辑器（VS Code、Cursor、Obsidian）通过 Named Pipe 提供文本。先构建并安装扩展：

```bash
cd vscode-extension
npm install
npm run compile
npx vsce package --allow-missing-repository --allow-star-activation
"cursor" --install-extension smart-shift-vscode-0.1.0.vsix --force
```

安装后执行 `Developer: Reload Window`。

## 开发说明

- `src-tauri/` 是保留的历史目录名，当前不含 Tauri 依赖。
- `cargo run -- --show` 仅用于开发时直接显示面板；正常启动应隐藏到托盘。
- 修改 watcher 行为时，请同步补充 `src-tauri/src/platform/windows.rs` 中的单元测试。
- 构建要求 `windows` crate 保持在 0.62，与 gpui-pre 0.3.14 使用同一版本。
- 首次构建较慢（GPUI 依赖树较大），增量构建正常速度。
