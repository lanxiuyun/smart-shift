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
