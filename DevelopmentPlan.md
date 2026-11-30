# Smart Shift 开发计划（活路线图）

> 只记录**当前定位、架构决策与未完成计划**。已完成的工作见 git 历史，Bug 记录见 `bug.md`，
> 验收状态与验收方法见 `docs/acceptance.md`，watcher 行为细节见 `docs/watcher-behavior.md`，开发者约定见 `AGENTS.md`。

## 产品定位

Windows 平台的后台输入法自动切换工具：光标进入中文/英文上下文时自动切换输入法，
**打字与 IME 组合期间绝不触发**，常驻托盘无感运行。面向程序员、文字工作者等
频繁切换输入法的人。当前以 `.exe` 分发；安装包、自动更新、签名后续再补。

## 当前架构决策

| 决策项 | 结论 |
|--------|------|
| 桌面框架 | eframe/egui 原生 UI；已移除 Tauri、Vue、WebView |
| 面板角色 | 混合常驻：启动进托盘，egui 窗口作状态/日志/配置面板 |
| 分类器 | 紧邻优先 + 左侧优先；无信号保持当前输入法 |
| IME 组合检测 | 候选窗 + UIA TextEdit + IMM32 三层信号；均不可用时 3 秒拼音编辑窗口兜底 |
| Monaco 编辑器 | VS Code 扩展 + Named Pipe |
| 配置 | `%LOCALAPPDATA%\smart-shift\config.json` |
| 构建形态 | 单一 Rust 应用（`src-tauri/` 仅为路径兼容）；`command/` 彻底废弃 |

## 兼容性现状

- [x] 记事本等 Win32 Edit / RichEdit 输入框
- [x] VS Code / Cursor / Obsidian（VS Code 扩展）
- [x] Chrome 输入框（UIA TextPattern 路径；Edge 未单独验证，同为 Chromium）
- [ ] 企业微信（暂不支持）
- [ ] Office / WPS
- [ ] 更多 Electron 应用

## Phase 3：可交付应用（P2）

- [ ] Windows 安装包（`.msi`）
- [ ] 自动更新机制（方案待定）
- [ ] 数字签名（可选，后期考虑）
- [ ] 首次启动引导页
  - 说明 Smart Shift 是做什么的
  - 演示如何在不同编辑器中使用
  - 引导用户测试一次分类功能
- [ ] 权限说明（为何需要读取前台窗口）
- [ ] 开机自启选项（注册表 / 启动文件夹）
- [ ] 系统热键：手动强制切换 Pause / Resume

## Phase 4：长期优化（P3）

- [ ] **事件驱动架构**：评估用 Win32 / UI Automation 事件订阅替代轮询，降低 CPU 占用
- [ ] **性能优化**：减少不必要的 UIA COM 初始化开销、适配结果缓存
- [ ] **诊断工具**：内置兼容性检测（当前焦点应用能否读取文本），支持导出诊断报告

## 收尾

- [ ] 从仓库删除 `command/` 文件夹（或移入 archive 分支）
