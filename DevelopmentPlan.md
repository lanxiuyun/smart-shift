# Smart Shift 开发计划

## 产品定位

Smart Shift 是一个 **Windows 平台的后台输入法自动切换工具**，面向中文用户，解决在编辑器/IDE/笔记软件中混合输入中英文时频繁手动切换输入法的痛点。

**核心体验**：
- 光标移动到中文段落 → 自动切中文输入法
- 光标移动到英文段落 → 自动切英文输入法
- **打字过程中绝不触发**，只在光标移动、焦点切换、鼠标点击时判断
- **IME 组合期间绝不触发**（拼音输入等）
- 启动后常驻系统托盘，无感运行

**目标用户**：程序员、文字工作者、需要在中文和英文/代码间频繁切换输入法的人。

**分发形态**：对外发布的 Windows 桌面应用，当前以 `.exe` 分发；安装包和自动更新后续再补。

---

## 架构决策（已确认）

| 决策项 | 结论 |
|--------|------|
| `command/` 命运 | **彻底废弃**。所有功能迁移到原生桌面应用，不再维护 CLI 版本 |
| 桌面框架 | **eframe/egui 原生 UI**。已移除 Tauri、Vue、Vite 和 WebView |
| 面板角色 | **混合常驻模式**。启动后进入托盘，egui 窗口作为状态/日志/配置面板 |
| 发布范围 | **对外发布**。需考虑兼容性、首次引导、安装包、文档 |
| 弱信号策略 | **紧邻优先 + 左侧优先**。中性字符只决定是否紧贴；右侧不紧贴不接管，左侧无信号时保持当前输入法 |
| Monaco 编辑器策略 | **VS Code 扩展 + Named Pipe**。UIA TextPattern 对 Monaco 不可用，扩展提供可靠文本提取 |
| IME 组合检测 | **三层信号 + 兜底**：候选窗可见（微信输入法类名白名单）、UIA TextEdit `GetActiveComposition`（`win32_edit` 来源）、IMM32 `GCS_COMPSTR`；都不可用时用“最近 3 秒拼音编辑 + 位置重叠”兜底 |

> 2026-11-27 更新：分类器已改为“紧邻优先 + 左侧优先”，右侧远处信号不接管，不再比较字符距离。下文旧条目中的“距离优先”描述属于历史记录。

---

## Phase 1：可运行应用（P0）

目标：原生桌面应用达到并超过原有 `command/` 的能力，可日常自用。

### 应用与托盘
- [x] **托盘集成**
  - `tray-icon` + muda 菜单，启动后默认不弹主窗口
  - 托盘菜单：Open（打开主窗口）、Pause / Resume、Quit
  - 关闭主窗口时隐藏到托盘，不退出应用
- [x] **watcher 事件推送**
  - 每次触发时通过 `WatcherEventSink` 推送事件到 `SharedState`，egui 请求重绘
  - 事件内容：行文本、current_mode、target_mode、切换结果、原因
- [x] **分类器策略修正**
  - 紧邻优先 + 左侧优先：中性字符只决定是否紧贴，右侧不紧贴不接管
  - 无信号返回 Ambiguous（NoSignal / NoNearbySignal），保持当前输入法
- [x] **优雅退出**
  - 应用退出时通知 watcher 线程停止，避免强制终止

### egui 面板
- [x] **状态面板**
  - 显示 watcher 状态（监听中 / 已暂停）
  - 显示当前 IME 模式
  - Pause / Resume 按钮
- [x] **日志与诊断入口**
  - 日志始终记录事件与逐轮 trace（JSONL，按日期轮转），不再需要 Debug 开关
  - 面板提供今日日志路径、打开日志文件夹、复制路径
  - 终端打印紧凑的切换事件镜像，供开发排查
- [x] **分类测试工具**
  - 输入文本 + 光标位置，查看分类结果（模式 + 原因）
- [x] **中英文界面切换**
  - 字符串集中管理，默认中文
  - 面板顶部切换语言，托盘菜单同步更新，语言写入配置
- [x] **算法验收页**
  - 3 组中英混排文本编辑器
  - 光标移动/点击实时显示当前行、行号、列、当前字符、目标模式与原因
  - 无信号/等距的歧义结果会说明实际 watcher 保持当前模式
- [x] **弱信号分类**
  - 无语言信号、或只有右侧远处信号时返回 Ambiguous
  - 分类器不再默认中文/英文，watcher 对 Ambiguous 保持当前输入法

### 构建
- [x] `cargo check` 编译通过
- [x] `cargo build --release` 产出可用 exe
- [x] Windows GUI subsystem，无控制台黑窗
- [x] 单实例保护（命名互斥体）

---

## Phase 2：稳定可用（P1）

目标：从"能跑"进化到"可以放心长期驻留"，具备对外发布的基础条件。

### 可靠性
- [x] **日志落盘**
  - watcher 事件写入本地日志文件（按日期轮转，保留最近 7 天）
  - 错误日志单独记录
  - 前端可一键打开日志文件夹
- [x] **启动自检**
  - 启动时检测 IME 读取链路是否可用
  - 检测 UIA / Win32 API 调用权限
  - 自检失败时给出明确提示（而非静默失败）
- [x] **watcher 线程守护**
  - watcher panic 时自动重启
  - 连续 panic 超过阈值则暂停并通知用户

### 配置
- [x] **配置持久化**（本地 JSON，兼容旧 Tauri 配置）
  - 轮询间隔（默认 250ms，范围 50-1000ms）
  - 启动时是否自动开始监听
  - 黑名单 / 白名单模式
  - 界面语言（中文 / 英文）
- [x] **应用级规则**
  - 黑名单：在指定应用中禁用 watcher（如游戏全屏应用）
  - 白名单模式：只在指定应用中启用

### Bug 修复
- [x] 修复「VS Code/Cursor 中文输入时误切英文」（IME 组合检测）
- [x] 修复「VS Code/Cursor UIA TextPattern 返回单字符」（VS Code 扩展）
- [x] 修复 UIA 逻辑行提取把字符偏移当字节偏移导致的 CJK panic
- [x] 修复「空白行输入一个字母后自动切回英文」（2026-11-28 验收：空行输入抑制在多轮会话中均生效，且有单测覆盖）
- [x] 修复「光标在换行符时，下一行空白/英语错误切换」（2026-11-28 验收：行尾压换行符跟随本行语言，未被下一行带跑；下一行行首跟随下行语言）
- [x] 修复「长文本换行后的光标追踪偏差」（2026-11-28 验收：折行跨可见行正确触发，含同段内语言边界的字符级微移）
- [x] 修复「组合期间概率性误切英文」（2026-11-28：caret 矩形滞后、记事本标题跟随首行、来源抖动、组合串末尾 U+200B 等；组合检测改为候选窗 + UIA TextEdit + IMM32 三层信号，详见 bug.md Bug 4–13）
- [x] 修复「删除/提交跨越语言边界时的切换判定」（2026-11-28：删除例外、无信号与零宽空格提交、Chrome 模式读数滞后 force 重写，详见 bug.md Bug 14–16）

---

## Phase 3：可交付应用（P2）

目标：达到可以对外发布、给非技术用户安装使用的水平。

### 安装与分发
- [x] 应用图标和版本信息
- [ ] Windows 安装包（`.msi`）
- [ ] 自动更新机制（方案待定）
- [ ] 数字签名（可选，后期考虑）

### 首次体验
- [ ] 首次启动引导页
  - 说明 Smart Shift 是做什么的
  - 演示如何在不同编辑器中使用
  - 引导用户测试一次分类功能
- [ ] 权限说明（为何需要读取前台窗口）

### 编辑器兼容性
- [x] VS Code / Cursor / Obsidian 适配（通过 VS Code 扩展）
- [x] 浏览器输入框适配（Chrome、Edge）（2026-11-28 Chrome 输入框实测通过，走 UIA TextPattern 路径；Edge 未单独验证，同为 Chromium）
- [ ] Office / WPS 适配
- [ ] 更多 Electron 应用适配

### 系统级功能
- [ ] 开机自启选项（注册表 / 启动文件夹）
- [ ] 系统热键：手动强制切换 Pause/Resume

---

## Phase 4：长期优化（P3）

- [ ] **事件驱动架构**
  - 评估从轮询改为基于 Win32/UI Automation 事件订阅的方案，降低 CPU 占用
- [ ] **性能优化**
  - 减少不必要的 UIA COM 初始化开销
  - 适配结果缓存
- [ ] **诊断工具**
  - 内置「兼容性检测」功能：检测当前焦点应用是否支持文本读取
  - 导出诊断报告，方便用户反馈问题

---

## 废弃 `command/` 的迁移 checklist

- [x] 确认所有核心逻辑已复制到 `src-tauri/src/`
- [x] 确认 `command/` 中的测试已迁移到 `src-tauri/src/platform/windows.rs`
- [ ] 从仓库中删除 `command/` 文件夹（或移入 archive 分支）
- [x] 更新根目录 `README.md`，说明这是 egui 原生应用
- [x] 更新构建说明，移除 `command/` 和 Tauri 相关脚本
- [x] 移除 Tauri/Vue 前端、`tauri.conf.json` 和 capabilities

---

## 历史记录：Tauri Phase 1（已废弃）

> 以下内容记录 Tauri 时期的实现，保留用于追溯。当前实现已迁移到 eframe/egui。

### 已完成的改动

1. **核心模块迁移**：将 `command/src/` 下的 `classifier.rs`、`context.rs`、`ime.rs`、`platform/windows.rs` 迁移到 `src-tauri/src/`，并移除其中与 CLI/Win32 托盘相关的代码。

2. **分类器策略修正**：将弱信号默认策略从 `DefaultEnglish` 改为 `DefaultChinese`，空白行/纯符号行默认保持中文输入法。

3. **watcher 事件推送**：`ForegroundWatcher` 持有 `tauri::AppHandle`，每次触发时 emit `watcher-event` 事件到前端。定义了 `WatcherEvent` 结构体统一事件格式。

4. **Tauri 托盘集成**：
   - `Cargo.toml` 开启 `tray-icon` feature
   - 使用 `TrayIconBuilder` 创建托盘图标和右键菜单（Open / Pause/Resume / Quit）
   - 关闭主窗口时隐藏到托盘（`CloseRequested` + `prevent_close`）
   - 启动后默认不弹主窗口

5. **优雅退出**：托盘 "Quit" 菜单先调用 `TrayRuntimeControl::request_stop()` 通知 watcher 线程退出循环，再执行 `app.exit(0)`。

6. **前端控制面板**（`src/App.vue`）：
   - 状态面板：显示 watcher 状态和当前 IME 模式
   - 实时事件日志：监听 `watcher-event`，最多保留 100 条
   - 分类测试工具：输入文本 + 光标位置查看分类结果
   - 每 1 秒轮询一次状态和 IME 模式

7. **Tauri Commands**：`get_watcher_status`、`toggle_watcher_pause`、`test_classify`、`get_current_ime_mode`。

### 下一步行动

1. 补 Windows 安装包/签名
2. 修复已知 Bug（空白行输入字母误切换、换行符光标切换）
3. 补首次启动引导和诊断报告导出

---

## 技术栈迁移（2026-11）

- 移除 `tauri`、`tauri-plugin-store`、`tauri-plugin-opener`、`tauri.conf.json`、capabilities 和 `build.rs`。
- 移除 Vue/Vite 前端、根目录 `package.json`、`pnpm-lock.yaml` 和 TypeScript 配置。
- 根目录 `package.json` 重新加入，仅用于包装 `pnpm dev/build/test` 到 cargo 命令，不引入前端依赖。
- 使用 eframe/egui 重写控制面板，托盘改用 `tray-icon` + muda。
- 新增 `WatcherEventSink`，让 watcher 与 UI 解耦。
- 配置改为 `%LOCALAPPDATA%\smart-shift\config.json`，首次启动迁移旧 Tauri 配置。
- `windows` 升级到 0.62，与 eframe 0.37 的 wgpu 依赖对齐。
- `cargo run -- --show` 用于开发时直接打开面板；默认仍启动到托盘。
- 新增 `i18n.rs`，界面与托盘支持中英文，默认中文。
- 分类器改为“距离优先 + Ambiguous 保持当前模式”，修复中英文空格边界误判。
