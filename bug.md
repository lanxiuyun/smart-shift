# Bug 记录

按发现顺序编号追加。

---

## Bug 1：ChatGPT/Codex 输入法首字母被误切为英文

**日期**：2026-11-27

### 现象

在 ChatGPT 桌面端（进程 `ChatGPT.exe`，输入框为 WebView2/Chromium 控件）的中文输入框里，
输入拼音第一个字母（例如 `c`）时，smart-shift 会立即把输入法从中文切成英文；
切换动作取消拼音组合后又切回中文，形成约每 250ms 一次的来回切换死循环，无法正常输入。

日志特征：

```
Line     "c"
IME      current=chinese  target=english
Switch   applied  reason=mode_changed  after=english

Line     "和 Codex 一起工作"
IME      current=english  target=chinese
Switch   applied  reason=mode_changed  after=chinese
```

### 根因

该输入框为空时，UIA TextPattern 会把占位符当成真实的文档内容返回：

| 状态 | Line | doc_len_utf16 | line_index | cursor |
|------|------|---------------|------------|--------|
| 空（占位符） | `和 Codex 一起工作` | 13 | 1 | 12 |
| 输入 `c` | `c` | 1 | 0 | 1 |

输入首字母时，占位符被真实文本替换：

1. `document_len` 从 13 变成 1（占位符文本消失）；
2. UIA 报告的 `line_index` 从 1 跳回 0（占位符那一行消失）；
3. 光标偏移从 12 变成 1。

旧的 `classify_snapshot_transition_with_state` 看到「文档长度变化 + 行号变化 + 光标变化」，
判定为“跳行”并 Emit，随后把 `c` 分类成英文并切换输入法。切换取消拼音组合，
占位符重新出现又被分类为中文，于是形成死循环。

### 修复

在 `src-tauri/src/platform/windows.rs` 的 `classify_snapshot_transition_with_state` 中：

1. **文档长度变化 + 行文本被整体替换 + 当前光标落在行尾** → 视为在光标处编辑
   （占位符被首字符替换），返回 `Ignore`，不再触发切换。
2. **同一行内的文本变化**（行号未变）一律视为编辑，只有真正跳行（`line_index` 变化）
   或纯光标移动才 Emit。

新增回归测试（`src-tauri/src/platform/windows.rs`）：

- `ignores_placeholder_replaced_by_pinyin_preview_on_same_line`
- `ignores_placeholder_restored_after_pinyin_preview`
- `ignores_placeholder_replaced_by_first_typed_character`
- `ignores_placeholder_reappearing_after_text_cleared_at_caret`
- `ignores_placeholder_replaced_when_caret_was_at_placeholder_start`

同步更新 `docs/watcher-behavior.md` 的 Emit/Ignore 判定表。

### 验证

```bash
cd src-tauri && cargo test
```

109 项测试全部通过。实际环境中打开 Debug 后复测：输入 `c` 不再产生切换事件，
拼音组合可以正常继续。

### 备注

同类问题还可能出现在其他把占位符暴露为 UIA 文本的 WebView2/Electron 应用中。
核心原则：**文本变化不是光标跳转，编辑动作永远不触发输入法切换。**

---

## Bug 2：记事本 RichEdit 行文本丢失首字符，光标判定错位一格

**日期**：2026-11-27

### 现象

在 Windows 记事本（`Notepad.exe`，`RichEditD2DPT` 控件，`win32_edit` 文本来源）中，
光标放在 `Mixed line: |这里是中文` 的空格处时，smart-shift 判定为中文并切到中文输入法，
预期应为英文；日志中的行文本也明显异常：

```
Line     "ixed line: 这里是中文 and English in the same line."
         cursor_utf16=11  cursor_chars=11
```

真实行是 `Mixed line: 这里是中文 and English in the same line.`，首字母 `M` 丢失，
于是光标相对行首的偏移整体左移一位：本该读到空格/中文边界的位置，读到了后一个汉字。

### 根因

`edit_get_line` 使用 `EM_GETLINE` 读取行文本时，跳过了缓冲区第一个 `u16`：

```rust
Some(buffer[1..1 + copied].to_vec())
```

但 `EM_GETLINE` 的约定是：调用前把缓冲区第一个 word 设为最大长度，
**返回时该 word 会被复制的行文本覆盖**（MSDN: "The size in the first word is
overwritten by the copied line"）。文本实际从 `buffer[0]` 开始，
所以上面的写法丢掉了行首字符，并在末尾多读了一个未定义字符。

### 修复

`src-tauri/src/platform/windows.rs`：

- 新增 `edit_line_text_from_buffer`，按 `buffer[..copied]` 取完整行文本。
- `edit_get_line` 改为调用该函数。
- 新增回归测试 `edit_line_buffer_keeps_first_character`，验证 `Mixed line: ...`
  首字符不会丢失。

### 验证

```bash
cd src-tauri && cargo test
```

110 项测试全部通过。修复后记事本中同一位置会读到真实字符（空格），按紧邻优先规则判定为英文。

---

## Bug 3：混合中英文行内移动光标不触发事件

**日期**：2026-11-27

### 现象

在记事本中对已提交的混合行（例如 `ceecece 测测测cece测`、`cececece 测测测cece测`）
移动光标时，watcher 不产生任何事件，输入法不会随光标位置切换；
而同样的操作在纯中文行 `空行上面是英文，下面是中文。` 上正常。

### 根因

`looks_like_active_pinyin_composition` 会扫描**整行**：只要行内任意位置存在
“小写 ASCII 紧挨汉字”（例如 `测cece测`），就认为处于拼音组合中，
于是同一行内的所有光标移动都被 `Ignore`。

`ceecece 测测测cece测` 是已经提交的普通文本，并不是拼音组合；
而且 `win32_edit`（记事本/RichEdit）的文本缓冲区本来就不包含 IME 组合串，
这个兜底逻辑不应该作用于原生编辑控件。

### 修复

`src-tauri/src/platform/windows.rs`：

- `looks_like_active_pinyin_composition` 只检查**光标所在/紧邻的小写 ASCII 词块**，
  并要求该词块左右紧邻汉字；不再扫描整行。
- 对 `win32_edit` 来源跳过该兜底判定（原生控件不会把组合串写进文本）。
- 新增测试：
  - `rejects_active_pinyin_when_caret_is_outside_ascii_run`
  - `emits_cursor_move_inside_committed_mixed_line`
  - `emits_cursor_move_inside_committed_latin_run_next_to_cjk`

### 验证

```bash
cd src-tauri && cargo test
```

113 项测试全部通过。混合行内移动光标会正常触发分类事件。
