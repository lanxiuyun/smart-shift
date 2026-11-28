# Smart Shift Watcher 行为手册

本文档描述 foreground watcher 在常见交互场景下的完整决策链，供开发者和高级用户参考。

---

## 一、核心流程（每轮轮询）

watcher 以固定间隔（默认 250ms）重复执行以下步骤：

1. **`capture_foreground_snapshot()`**
   - 获取前台窗口句柄、标题、进程名
   - 获取焦点控件句柄、类名
   - 获取光标位置和矩形
   - **读取当前 IME 模式**（作为 `current_mode`）
   - **提取当前行文本和光标位置**（多策略 fallback）

2. **`classify_snapshot_transition_with_state(previous, current)`**
   - 对比上一轮快照和本轮快照
   - 判定本轮是否 **Emit**（触发分类）、**Ignore**（静默跳过）或 **SuppressedTextEdit**（编辑抑制）

3. **若 Emit → `print_snapshot_decision()`**
   - `classify()` → 得到目标模式（Chinese / English / Ambiguous）和原因
   - `should_preserve_current_mode()` → 无信号或弱信号是否保持当前模式
   - `maybe_switch_watcher_mode()` → 若目标 ≠ 当前，执行 IME 切换

---

## 二、Emit / Ignore / Suppressed 判定表

| 条件 | 结果 | 说明 |
|------|------|------|
| 没有 previous（刚启动 / Resume 后） | **Emit** | 首次快照直接分类 |
| 前台窗口 `hwnd` / 焦点控件 / 控件类变化 | **Emit** | 应用切换或焦点切换 |
| 窗口标题变化 + 可见行被整体替换（非打字/组合/删除） | **Emit** | 切换标签或文档 |
| 窗口标题单独变化（正文、选区、行号都没变） | **Ignore** | 标题滞后追平；记事本用首行内容做标题，打字也会改标题 |
| 文本提取来源变化（其它条件不变） | **Ignore** | UIA / win32 提取抖动不能绕过打字/组合抑制 |
| 文档长度变化，行号变化 | **Emit** | 判定为换行跳转 |
| 文档长度没变，光标偏移/行号/选区变化 | **Emit** | 鼠标点击或键盘跳行 |
| 文本偏移、选区、行号都没变，仅系统 caret 矩形变化 | **Ignore** | IME 组合时 caret 矩形比文本滞后一轮，追平不算跳转 |
| 输入法候选/组合窗口可见（微信输入法 `WeType.NativeCandidate*`） | **不产生事件** | 组合进行中的快速信号，停顿多久都有效 |
| UIA TextEdit 模式报告存在组合（`GetActiveComposition`），仅限 `win32_edit` 来源 | **不产生事件** | 探针验证过的 RichEdit/记事本信号；仅在待 Emit 且光标贴拼音块时查询。Chromium/Electron 的 provider 会返回过期组合，已排除 |
| 光标紧贴拼音块（块内或边缘），最近 3 秒内有拼音类编辑，且输入法非英文模式 | **Ignore** | 前两条信号都不可用时的兜底判定；邻居字符不限（汉字/数字/空格/标点/emoji），所有来源生效 |
| 同一行文本变化，像打字（插入1字符、光标前移1） | **Ignore** | 用户正在打字 |
| 同一行文本变化，像 IME 组合（前缀匹配、插入小写 ASCII） | **Ignore** | 拼音输入中 |
| 同一行文本变化，但不是光标跳转（如占位符/提示文本整行替换） | **Ignore** | 文本变化不算光标跳转，避免 WebView2 占位符与拼音预览来回切换 |
| 在光标处插入空格，且新光标紧贴另一语言词块 | **Emit** | 打字触发切换的例外之一：按空格跨语言边界时按新位置重新分类 |
| 在光标处删除字符，且删除改变了光标处的语言、目标语言也不同 | **Emit** | 删除例外：只在删除让光标跨过语言边界时重新分类；删标点/同语言删除仍按编辑抑制。删除小写字母/撇号仅在附近已无拼音块时生效 |
| 弱信号行（空白）输入第一个字符 | **Ignore** | `looks_like_blank_line_input_edit` |
| 文档长度变化，像普通编辑，光标未跳行 | **Ignore** | 粘贴、删除等非跳转编辑 |
| 文档长度变化，行文本被替换且光标落在行尾 | **Ignore** | ChatGPT/Codex 占位符换成首字符时的行号跳动 |
| `SuppressedTextEdit` 后的换行跟随（新空白行、光标在0） | **Ignore** | 避免 Enter 后误触发 |

> 空格例外：只有“确实在光标处插入了空格（可多个）且新光标紧贴另一语言”时才会触发，
> 且分类结果与当前输入法一致时不产生事件。其余字符输入、删除、换行仍然一律忽略。
>
> 删除例外：只有删除让光标**跨过语言边界**（删除前后光标处语言不同）才重新分类；
> 是否需要写 IME 由切换路径决定（已匹配时正常跳过）。删标点、同语言内删除都不触发；
> 删除小写字母/撇号只在附近已无拼音块时生效（否则无法与组合编辑区分，保持抑制）。
>
> 拼音兜底：优先用组合状态信号——候选/组合窗口可见（微信输入法已验证），或 UIA TextEdit
> 模式报告存在组合（仅 `win32_edit`/RichEdit 来源，记事本 `RichEditD2DPT` 已验证；
> Chromium/Electron 的 provider 会返回过期组合，不采用）。命中任一信号就完全不切换，
> 停顿多久都安全。两者都不可用时退回按“最近 3 秒内有**拼音类编辑**（变化的片段只由
> 小写字母/撇号组成）+ 光标紧贴的拼音块与该编辑位置重叠 + 输入法非英文模式”判定。
> 提交汉字、粘贴等非拼音编辑会立即清空窗口；IME 提交去掉分隔撇号（`e'e'e` → `eee`）
> 也视为组合结束并清空窗口；行内其它位置的拼音输入不会影响当前光标。
>
> Chromium/TSF 模式读数兜底：微信输入法在 Chrome/Chromium 里手动切换后，IMM32 读数
> 可能滞后（读成 english 而实际是中文）。`uia_text_pattern` 来源且最近 3 秒内发生过
> 组合时，若目标为英文、读数也是英文，仍会重写一次英文模式以纠正读数。
> 因此已提交文本（即使左右都是汉字，如 `这三个bug好像`）在光标移动时会立即触发分类。

---

## 三、分类决策流程

### Step 1: `classify()` — 纯逻辑，无平台依赖

基于 `LineContext`（整行文本 + 光标字符位置）：

| 光标所在字符 | 结果 |
|--------------|------|
| CJK 汉字 | `Chinese` / `CurrentCharChinese` |
| ASCII 字母 | `English` / `CurrentCharEnglish` |
| 空白 / 标点 / 括号 / 数字 / 符号 / 其他字符 | 先看紧邻字符，再看左侧最近词块 |

中性字符（空白、标点、括号、数字、符号、emoji 等）不参与语言判断，但决定光标是否“紧贴”某个词块：

1. 光标左侧紧邻的中文/英文 → 左侧语言
2. 否则，光标右侧紧邻的中文/英文 → 右侧语言
3. 否则，取左侧最近的中文/英文
4. 否则 → 保持当前输入法（右侧远处的中文/英文不接管）

- 中性字符的数量和种类不影响结果；只有“有没有”分隔符影响光标是否紧贴。
- 左右都紧贴且语言不同（中间没有分隔符）时，左侧字符优先；例如 `中文|English` → 中文。
- 纯空白 / 纯符号行 → `NoSignal`，保持当前输入法。
- 光标左侧没有语言、右侧语言又不紧贴 → `NoNearbySignal`，保持当前输入法。

### Step 2: `should_preserve_current_mode()` — 无信号/弱信号保护

```rust
decision.mode.is_none()
```

`mode` 为 `None` 表示分类器无法确定语言，包括：
- `line_text.trim().is_empty()`（空白或纯空格）
- 整行只有中性字符（例如纯数字、纯符号、纯标点）
- 光标左侧没有语言信号，且右侧语言不紧贴（例如代码行首缩进）

**若满足 → target_mode = current_mode，不调用 IME 写入。**

---

## 四、四个典型场景推演

### 场景 A：切换应用到别的应用，点击空白行

**用户状态**：当前中文输入法，切换到另一个应用（如 Notepad），点击空白区域。

| 步骤 | 状态 |
|------|------|
| 应用切换 | `foreground_hwnd` 变化 → **Emit** |
| 文本提取 | 空白行，`line_text = ""` |
| `classify()` | `NoSignal` / `Ambiguous` |
| `should_preserve_current_mode()` | **true**（无信号） |
| 切换行为 | `target_mode = current_mode = Chinese`，不写入 IME |
| **结果** | **保持中文** |

> 无信号保护优先于任何默认语言。应用切换不会强制空白行改变输入法。

---

### 场景 B：应用未切换，点击中文行

**用户状态**：在 VS Code 中，从英文行跳转到中文注释行。

| 步骤 | 状态 |
|------|------|
| 光标跳转 | 行号变化 → **Emit** |
| 文本提取 | `"这是一个测试"` |
| `classify()` | `CurrentCharChinese` / `Chinese` |
| `should_preserve_current_mode()` | **false**（非弱信号） |
| `maybe_switch_watcher_mode` | 当前英文 → `switch_to(Chinese)` |
| **结果** | **切换为中文** |

若当前已是中文：
- `maybe_switch_watcher_mode` → `SkippedAlreadyMatched`
- **结果：保持中文，无 IME 写入**

---

### 场景 C：应用未切换，点击英文行

**用户状态**：在 VS Code 中，从中文行跳转到代码行 `const x = 1;`。

| 步骤 | 状态 |
|------|------|
| 光标跳转 | 行号变化 → **Emit** |
| 文本提取 | `"const x = 1;"` |
| `classify()` | `CurrentCharEnglish` / `English` |
| `should_preserve_current_mode()` | **false** |
| `maybe_switch_watcher_mode` | 当前中文 → `switch_to(English)` |
| **结果** | **切换为英文** |

若当前已是英文：
- `maybe_switch_watcher_mode` → `SkippedAlreadyMatched`
- **结果：保持英文，无 IME 写入**

---

### 场景 D：应用未切换，点击空白行

**用户状态**：在编辑器内，从任意行跳转到空白行。

| 步骤 | 状态 |
|------|------|
| 光标跳转 | 行号变化 → **Emit** |
| 文本提取 | `line_text = ""` |
| `classify()` | `NoSignal` / `Ambiguous` |
| `should_preserve_current_mode()` | **true**（无信号） |
| 切换行为 | `target_mode = current_mode`，不写入 IME |
| **结果** | **保持当前模式**（中文环境保持中文，英文环境保持英文） |

> 空白行是"透明"的：不主动切换，继承当前输入法状态。

### 场景 E：中英文之间隔着空格

**用户状态**：中文段落中点击英文词 `Windows` 前面。

| 光标位置 | 判定 |
|----------|------|
| `处理\| Windows`（汉字后、空格前） | 当前字符是汉字 → **中文** |
| `处理 \|Windows`（空格后、W 前） | 光标紧贴右侧 `W` → **英文** |
| `中  E`（光标在空格区，左右都不紧贴） | 左侧优先 → **中文** |
| `中   E`（光标在空格区，左右都不紧贴） | 左侧优先 → **中文** |
| `中文   \|  english`（光标在空格区） | 左侧优先 → **中文** |
| `中文 (\|) english`（括号和空格都是中性分隔符） | 左侧优先 → **中文** |
| `中文 \|english`（光标紧贴 `e`） | 右侧优先 → **英文** |
| `    \|// 中文注释`（行首缩进，未进入注释正文） | 左侧无语言、右侧不紧贴 → **保持当前模式** |
| `    // \|中文注释`（紧贴中文正文） | 右侧紧贴中文 → **中文** |

---

## 五、空白行开始打字的边界

你在空白行（当前保持中文）开始输入字母 `a`：

| 轮询 | 变化 | 判定 |
|------|------|------|
| 1 | `""` → `"a"` | `looks_like_blank_line_input_edit()` → **Ignore** |
| 2 | `"a"` → `"ab"` | `looks_like_typing()` → **Ignore** |
| 3 | `"ab"` → `"abc"` | `looks_like_typing()` → **Ignore** |
| 按空格 | `"abc"` → `"abc "` | `looks_like_typing()` → **Ignore** |
| 按回车 | 换到新空白行 | 行号变 → **Emit**，新行弱信号 → **保持当前模式** |

只有在**真正跳转到已有明确英文信号的行**时，才会按该行内容切换为英文。

---

## 六、IME 读取与写入的 Fallback 链

### 读取当前模式
1. `ImmGetOpenStatus(himc)` → 若关闭则 `English`
2. 若打开 → `WM_IME_CONTROL IMC_GETCONVERSIONMODE`（Default IME Window）
3. 失败 → `ImmGetConversionStatus(himc)`
4. 失败 → 默认 `Chinese`

### 写入目标模式
1. `ImmSetOpenStatus(himc)` → `verify_ime_mode`
2. 失败 → `WM_IME_CONTROL IMC_SETCONVERSIONMODE` → `verify_ime_mode`
3. 失败 → `ImmSetConversionStatus(himc, 保留 sentence 只改 NATIVE bit)` → `verify_ime_mode`
4. 失败 → `WM_IME_CONTROL IMC_SETOPENSTATUS` → `verify_ime_mode`
5. 全部失败 → 报错

---

## 七、相关文件

- `src-tauri/src/classifier.rs` — 纯逻辑分类器
- `src-tauri/src/context.rs` — 行上下文构建
- `src-tauri/src/platform/windows.rs` — watcher 主循环、触发判定、IME 控制
- `src-tauri/src/ime.rs` — `InputMode` 枚举

---

## 八、日志与排查

日志目录：`%LOCALAPPDATA%\smart-shift\logs`

**日志文件是唯一诊断依据**（用户报 bug 时附上当天文件）；UI 只显示路径，终端是开发视图。

- `YYYY-MM-DD.log`：JSONL，每天一个文件，启动时清理 7 天前的日志。
  - `kind: "event"`：每次 watcher **Emit** 一条，字段见
    `logger.rs::watcher_event_value`。详情字段（窗口/光标/选区/文档长度等）始终写入。
  - `kind: "trace"`：逐轮快照，**始终开启**，但只记“决策相关”的轮次：
    `Emit` 始终记录；`SuppressedTextEdit` / `Ignore` 只在**近失**（按当前位置分类的目标
    语言 ≠ 当前输入法，即“本该切但没切”）时记录；组合期间只在**组合开始时**记一条
    （不逐键记录——组合被打断时，下一个非组合轮次的 `prev` 就是最后的现场）。
    空行、无文本、无语言信号、同语言内的光标移动不写，避免聚焦切换等抖动刷屏。
    含 `prev` / `cur` 快照、`transition`、`composing`、`recent_pinyin_edit` 等。
  - `kind: "extension"`：VS Code 扩展的调试行。
- `error.log`：UI 启动失败等不可恢复错误。
- 终端：只打印实际切换/保持的 Emit 块（窗口、行、IME、Switch），不打印逐轮 trace。
- 概览页的日志卡片：当天文件路径、「打开日志目录」「复制日志路径」。

没有调试开关、也没有抓取按钮：日志默认就记录全部有意义的信息。用户遇到问题时
直接复现一次，然后把当天日志文件发出来即可。

排查“光标移动了但没有触发事件”：复现 → 在当天日志里找 `kind: "trace"` 对应时间段的
`prev` / `cur` / `transition`。

caret 矩形不参与“状态变化”判定（会随光标闪烁抖动），但仍会写进 trace 的 `cur` 快照，
需要时可直接查看。
