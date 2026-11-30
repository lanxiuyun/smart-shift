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

---

## Bug 4：连续输入中文时概率性误切英文（caret 矩形滞后）

**日期**：2026-11-27

### 现象

在记事本里连续输入中文时，有概率突然切成英文，正在组合的拼音（如 `z'z'z`）
被直接提交为普通文本。复现与光标位置有关：把光标放到中文行中间、
输入 `z'z'z'z'z'z` 后停下，约一半概率在停止输入的瞬间被切成英文。

日志特征（console）：

```
Line     "中中中中z'z'z中"
IME      current=chinese  target=english
Switch   applied  reason=mode_changed  after=english
```

### 根因

逐轮快照 trace 抓到的误切现场（记事本 `RichEditD2DPT` + 微软拼音）：

```
prev: line="z'z'z'z'z'z中中中中中" cursor=11 sel=(546,546) doc=578 caret=[85,668,86,692]
cur:  line="z'z'z'z'z'z中中中中中" cursor=11 sel=(546,546) doc=578 caret=[99,668,100,692]
transition = Emit
```

1. 记事本的 RichEdit 会把 TSF 组合串写进文本缓冲区，所以 `win32_edit`
   读到的行文本里带着未提交的 `z'z'z`；但 `ImmGetCompositionStringW`
   （`GCS_COMPSTR`）在该 TSF 组合下返回空，`is_ime_composing()` 全程为 false。
2. 组合串增长的轮次被 `looks_like_text_edit` 正确判为 `SuppressedTextEdit`。
3. 组合更新时 `GetGUIThreadInfo` 的 caret 矩形**比文本滞后一轮**：文本先增长，
   下一轮 caret 矩形才追上。这一轮文本偏移、选区、行号全部没变，只有
   `caret_changed` 为 true，被当成光标跳转而 `Emit`；随后按光标左侧的 `z`
   分类为英文并切换，切换导致拼音被原样提交。
4. 概率性来源：只有轮询相位恰好落在“文本已更新、caret 矩形未更新”时才触发。

### 修复

`src-tauri/src/platform/windows.rs` 的 `classify_snapshot_transition`：

- caret 矩形不再作为光标跳转信号，删除 `caret_changed`；跳转判定只看文本偏移、
  选区与行号（`cursor_changed`）。文本位置完全没变时重新分类结果必然相同，
  手动切换输入法本来也不应触发。
- 文档长度变化分支同步收紧：行号变化或行文本不变且 `cursor_changed` 才 `Emit`。
- 新增回归测试 `ignores_caret_rect_only_change_while_composing_pinyin`，
  使用 trace 中的真实快照（doc_len=578、selection=(546,546)、cursor=11、
  caret 从 85 变为 99）。

### 验证

```bash
cd src-tauri && cargo test
```

125 项测试全部通过（修复前该回归测试为红）。记事本中连续输入中文、
行中输入拼音不再误切；混合行内移动光标仍正常触发分类。

---

## Bug 5：记事本首行输入中文时误切英文（窗口标题随首行内容变化）

**日期**：2026-11-27

### 现象

在记事本**未保存文档的第一行**输入中文时，每次按键都可能触发误切英文；
同样的输入放在其他行不会。console：

```
Window   0x50D9C  process=Notepad.exe  title="*Mixed lineeeeeeeeee z这里是中文 and Engl - Notepad"
Line     "Mixed lineeee:eeeeee z这里是中文 and English in the same line."
Text     source=win32_edit  doc_len_utf16=526  selection=(22, 22)  cursor_chars=22
```

### 根因

Windows 11 记事本会用未保存文档的**首行内容**作为窗口标题，且标题更新比正文
滞后一轮。用 PowerShell 读取窗口标题与 RichEdit 首行文本确认两者一致。

`classify_snapshot_transition` 最前面的 `foreground_title` 比较命中就直接
`Emit`，绕过了后面所有打字 / IME 组合抑制：

```
prev: line="…:eee 这里是中文…" cursor=18 doc=522 title="…:eee 这里是中文 and Engl - Notepad"
cur:  line="…:eee z这里是中文…" cursor=19 doc=523 title="…:eee z这里是中文 and Engli - Notepad"
```

正文只增加 1 个字符（本应 `SuppressedTextEdit`），但标题变化让它提前 `Emit`，
随后按光标左侧的 `z` 分类为英文并切换。

### 修复

- 窗口标题不再参与最前面的“窗口切换”判定。
- 新增 `title_switch`：只有「行文本被整体替换」且不像打字 / IME 组合 /
  普通编辑 / 删除 / 空白行输入时，标题变化才视为切换标签或文档。
- 标题单独变化（正文、选区、行号都没变，即标题滞后追平）→ `Ignore`。
- 新增删除判定 `looks_like_deletion`（Backspace/Delete/删除选区），避免
  在内容型标题窗口里删除字符被当成切换。
- 回归测试：
  - `ignores_title_change_while_typing_on_notepad_first_line`
  - `ignores_title_only_change`
  - `emits_title_change_when_visible_line_is_replaced`
  - `ignores_title_change_while_deleting`

### 验证

125 项测试全部通过。记事本首行连续输入中文/拼音、删除字符不再误切；
切换文档（可见行整体替换）仍会触发分类。

---

## Bug 6：拼音组合中按方向键误切英文（光标在组合串内移动）

**日期**：2026-11-27

### 现象

输入拼音尚未上屏时按 `←`（或 `→`），输入法立刻切成英文，拼音被原样提交。
与 Bug 4 不同，这次是**光标偏移真的变了**，不是 caret 矩形滞后。

### 根因

trace 现场：

```
prev: line="…eeeeee z这里是中文…" cursor=22 sel=(22,22) doc=596  ← 光标在组合末尾
cur:  line 不变                 cursor=21 sel=(21,21) doc=596  ← 按 ← 进入组合内部
transition = Emit
```

- 微软拼音在 RichEdit 中把组合串写进文本缓冲区，光标位于组合内部/边缘。
- `looks_like_active_pinyin_composition` 本可识别该状态，但 Bug 3 之后对
  `win32_edit` 来源跳过该兜底（当时假设“原生控件不会把组合串写进文本”，
  对 RichEdit/TSF 输入并不成立）。
- 纯文本上“活组合”与“已提交的 `测测测cece测`”完全同形，必须引入时间维度。

### 修复

- 分类器新增 `recent_text_edit`：同一窗口、同一来源下，行文本或文档长度在
  `RECENT_TEXT_EDIT_WINDOW`（3 秒）内变化过。
- `win32_edit` 来源的光标移动，只有 `recent_text_edit` 为 true 时才应用拼音
  组合兜底；其他来源保持原行为。这样“刚输入的拼音”按组合处理，
  “放置已久的已提交拉丁文本”仍正常触发切换。
- 保留原 3 参数入口 `classify_snapshot_transition_with_state`（recent=false），
  watcher 循环改调 4 参数版本。
- 回归测试：
  - `ignores_left_arrow_inside_freshly_typed_pinyin`
  - `emits_left_arrow_inside_parked_committed_latin_run`

### 权衡

输入后 3 秒内把光标移到本行较早的拼音样文本块（如 `测测测cece测` 的 `cece`），
不会触发切换；超过 3 秒恢复正常。这是区分“活组合”与“已提交文本”的代价。

### 验证

```bash
cd src-tauri && cargo test
```

125 项测试全部通过。记事本实测：

- 首行连续输入中文、行中输入 `z'z'z'z'z'z`、组合中按 `←`/`→` 均不再误切；
- 已提交混合行内移动光标仍正常切换；
- 打字、选词、换行不触发。

排查用的临时逐轮 trace（`trace.on`/`trace.log`）已移除。

---

## Bug 7：行首拼音紧邻数字时误切英文（组合串不贴汉字）

**日期**：2026-11-27

### 现象

在记事本的一行 `123 数字开头 mixed content` 的行首输入拼音 `z'z`，组合中
输入法被切成英文，`z'z` 直接上屏。与 Bug 6 同类，但组合串**右侧是数字**，
不是汉字。

日志特征：

```
Line     "123 数字开头 mixed content"      cursor_chars=0  line=8
Switch   skipped  reason=no_nearby_signal  (中文保持)

Line     "z'z123 数字开头 mixed content"   cursor_chars=0  line=8
IME      current=chinese  target=english  reason=neighbor_english_bias
Switch   applied  reason=mode_changed  after=english
```

### 根因

- 拼音组合 `z'z` 插入行首，微软拼音把光标报在组合起点（`cursor_chars=0`），
  组合内部的光标/选区变化在相同行文本下触发 `Emit`。
- Bug 6 的 3 秒编辑近邻信号已经生效，但兜底函数
  `looks_like_active_pinyin_composition` 还要求拼音块**左右紧邻汉字**；
  这里右侧是 `1`（数字，中性字符），判定为 false，于是走到分类器，
  按光标右侧的 `z` 判定英文并切换。

### 修复

`src-tauri/src/platform/windows.rs`：

- 抽出 `pinyin_run_at_caret(line_text, cursor_chars)`，返回光标紧贴的
  小写 ASCII / 撇号块范围。
- 「最近 3 秒内有文本编辑 + 光标紧贴拼音块 → 按活组合处理」规则**适用于所有来源**，
  且**邻居字符不限**：汉字、数字、空格、标点、emoji 都可以（组合块本身只由
  小写字母和撇号组成，邻居不参与判定）。
- 非 `win32_edit` 来源仍额外保留原来的「拼音块左右贴汉字」无条件兜底
  （该无条件兜底已在 Bug 8 中移除）。
- 回归测试：
  - `ignores_caret_move_inside_fresh_pinyin_next_to_digits`
  - `emits_caret_move_inside_parked_pinyin_next_to_digits`
  - `ignores_caret_move_inside_fresh_pinyin_next_to_space`
  - `ignores_caret_move_inside_fresh_pinyin_next_to_emoji`
  - `ignores_caret_move_inside_fresh_pinyin_next_to_space_for_uia_source`

### 验证

```bash
cd src-tauri && cargo test
```

130 项测试全部通过。行首/数字/空格/emoji 旁的拼音输入不再误切；放置已久
（超过 3 秒）的文本光标移动仍会正常触发分类。



---

## Bug 8：已提交的短英文词夹在汉字之间时移动光标不触发事件

**日期**：2026-11-28

### 现象

在 UIA/Chromium 类应用（聊天输入框、未装扩展的 VS Code 等）中，
把光标移进/移出 `嗯，这三个bug好像都修好了。` 的 `bug`（3 个字母、左右都是汉字）
不产生任何事件，输入法不会切换；而同一句里前后有空格的 `event` 却正常触发。

同一句话在记事本（`win32_edit`）里逐字移动光标时事件正常，说明问题只出在
非原生来源的兜底逻辑。

### 根因

`looks_like_active_pinyin_composition` 对非 `win32_edit` 来源**无条件生效**：
只要光标紧贴的小写 ASCII 块左右有汉字就 `Ignore`，不检查是否真的处于组合状态。
该启发式原本用于“扩展报告 composing=false 但文本里确实还有拼音”的场景，
但已提交的混合文本与活组合在纯文本上完全同形，导致已提交的 `bug`、`ces`
等短英文词把光标移动全部吞掉。

### 修复

- 删除 `looks_like_active_pinyin_composition` 及其 4 个单元测试。
- 光标移动的唯一组合判定改为：**最近 3 秒内有文本编辑 + 光标紧贴拼音块**
  （所有来源一致，邻居字符不限）。
- `ignores_transition_when_cursor_moves_inside_pinyin_composition`
  改为传 `recent_text_edit = true`，保持“活组合不触发”的语义。
- 新增回归测试 `emits_parked_three_letter_word_between_cjk_for_uia_source`
  （parked → `Emit`，recent → `Ignore`）。

### 权衡

组合中停顿超过 3 秒再按方向键，在 UIA 应用里会被当作已提交文本而触发切换；
与 Bug 6 的权衡一致。

### 验证

```bash
cd src-tauri && cargo test
```

127 项测试全部通过。已提交短英文词内移动光标恢复触发；活组合（3 秒内输入）
仍不触发。

---

## Bug 9：3 秒组合窗口被粘贴/提交中文刷新，已提交文本要等 3 秒才响应光标

**日期**：2026-11-28

### 现象

Bug 8 修复后，在文档里连续粘贴多行句子，然后把光标移进其中一行已提交的
`这三个bug好像`，要等大约 3 秒事件才会重新出现；在那之前左右移动光标
完全没有反应。用户疑问：是否必须等 3 秒才生效。

### 根因

Bug 6–8 的 `recent_text_edit` 由**任意**行文本变化或文档长度变化刷新：

- 粘贴整句、提交中文、删除字符都会刷新窗口，连续编辑时窗口被不断延长；
- 源文本早已是已提交内容，却被当成“可能仍在组合”。

另外，英文输入法模式下不可能存在拼音组合，却同样被这条规则抑制，
导致英文输入后 3 秒内移动光标也没有事件。

### 修复

`src-tauri/src/platform/windows.rs`：

- 新增 `looks_like_pinyin_edit`：只有行变化片段**只由小写字母/撇号组成**时
  （拼音增长、组合内修订、组合内退格）才刷新
  `RECENT_PINYIN_EDIT_WINDOW`（3 秒）。粘贴含汉字的文本、CJK 提交、
  普通编辑都不再延长窗口。
- 分类器增加输入法模式门：`ime_mode == English` 时不做组合抑制
  （英文模式不可能在组合拼音）。
- 回归测试：
  - `detects_pinyin_typing_edits_only`
  - `emits_caret_move_inside_run_when_ime_is_english`
- 原 `ignores_transition_when_cursor_moves_inside_pinyin_composition`
  补充 `ime_mode = Chinese`。

### 验证

```bash
cd src-tauri && cargo test
```

129 项测试全部通过。粘贴/提交中文后已提交文本内移动光标立即触发；
只有真正拼音编辑后的 3 秒窗口仍保护活组合。

### 补充：窗口按编辑位置生效，非拼音编辑立即清空

上一条修复后发现：输入 `试一下bug修复` 时，`xiufu` 的拼音输入也会刷新整行窗口，
随后把光标移回 `bug`（已提交）仍会被抑制 3 秒。窗口需要**绑定到编辑位置**：

- `pinyin_edit_span` 返回本次拼音编辑在行内的字符范围；只有光标紧贴的拼音块
  与该范围重叠时才抑制（`span_touches_run`，退格产生的零长度范围按点处理）。
  行内其它位置刚输入过拼音不再影响当前光标。
- 任何**非拼音类**的行变化（提交汉字、粘贴、在别处删除）都会立即清空窗口，
  因为组合已经结束。
- 新增测试 `pinyin_span_only_covers_the_edited_run`。

130 项测试全部通过。

---

## Bug 10：组合输入中文本来源抖动导致误切英文

**日期**：2026-11-28

### 现象

在记事本里输入拼音组合（`zhong'ween`）时，输入法被切成英文，拼音原样上屏。
事件日志：

```
01:08:37 win32_edit  line# 12  cursor_chars=5  doc_len=481
Line     "zhong'ween"
IME      current=chinese  target=english
Switch   applied  reason=mode_changed  after=english
```

逐轮 trace 显示，同一窗口内文本提取来源会在 `win32_edit` 与
`uia_text_pattern` 之间偶发抖动（RichEdit 在 IME 编辑期间 `EM_GETLINE` /
`EM_GETSEL` 可能短暂失败，回退到 UIA）。

### 根因

`classify_snapshot_transition` 顶部：

```rust
if previous_text.source != current_text.source {
    return SnapshotTransition::Emit;
}
```

来源变化被当作窗口切换强制 `Emit`，**绕过所有打字 / IME 组合抑制**。
来源抖动一旦落在组合输入期间，就会拿缓冲区里的拼音去分类，判定英文并切换，
切换导致组合被原样提交。

### 修复

- 删除“来源变化强制 Emit”。来源抖动不是光标跳转；应用/窗口切换仍由
  `foreground_hwnd` / `focus_hwnd` 检查触发。
- 新增回归测试 `ignores_source_flip_while_typing_pinyin`
  （`uia_text_pattern` → `win32_edit`，组合文本只增长 1 字符且光标不动 → `Ignore`）。

### 验证

```bash
cd src-tauri && cargo test
```

131 项测试全部通过。修复后用户无法再复现该误切。

---

## Bug 11：拼音组合停顿超过 3 秒后按方向键仍会切换

**日期**：2026-11-28

### 现象

用微信输入法在记事本里打拼音（如 `jin'tian'chi'shen'm`），组合和候选窗保持打开，
**停顿几秒后**按 `←` 调整拼音位置，输入法被切成英文，整段拼音原样上屏。
日志现场（12:24:42）：`Line "让我试一下是否bug真的修好了zhen'd'xiu'hao'lme"`，
`current=chinese target=english switched=true`，光标就在拼音末尾。

### 根因

- Bug 6–9 依赖“最近 3 秒内有拼音类编辑”来猜组合状态；停顿超过 3 秒窗口过期，
  而 TSF 组合仍然活着（拼音还在文本缓冲区里），光标移动被当成跳转。
- `ImmGetCompositionStringW` 对微信输入法这类 TSF IME 返回空，`is_ime_composing` 无效。
- 纯文本上“停住的活组合”和“已提交文本”完全同形，时间窗口无法根治。

### 证据

窗口枚举探针（临时脚本，150ms 采样 90 秒）显示微信输入法的候选窗是独立可见窗口：

```
proc=wetype_renderer class=WeType.NativeCandidate.Direct2D.v2  title=WeType Native Candidate
proc=wetype_renderer class=WeType.NativeCandidate.Decoration.v2 title=WeType Candidate Shadow and Emoji
```

它在 16–17 秒的长组合期间持续可见，提交后 0.2 秒内消失——是可靠的“组合进行中”信号。

### 修复

`src-tauri/src/platform/windows.rs`：

- 新增 `is_ime_composition_ui_visible()`：`EnumWindows` + `IsWindowVisible` 检查顶层窗口
  类名前缀白名单 `IME_CANDIDATE_WINDOW_CLASS_PREFIXES`（当前为
  `WeType.NativeCandidate`，其它 IME 可探针确认后追加）。
- watcher 的组合跳过条件增加该检查：候选/组合窗口可见时完全不切换，停顿多久都安全，
  不再受 3 秒窗口限制。
- 时间窗口保留为“检测不到候选窗口的 IME”的兜底。
- 回归测试 `detects_we_type_candidate_window_classes`。

### 验证

```bash
cd src-tauri && cargo test
```

132 项测试全部通过。探针证据 + 用户实测：组合中停顿后按 `←` 不再切换；
已提交文本移动光标仍立即触发。

### 补充：UIA TextEdit 通用组合信号

候选窗白名单只认微信输入法。为了对所有 TSF 输入法通用，接入 Windows UIA 的
TextEdit 模式：`IUIAutomationTextEditPattern::GetActiveComposition()`。

探针（临时 `examples/uia_composition_probe.rs`，200ms 采样）验证：

```
class=RichEditD2DPT pattern=yes comp_len=2   text="ji"
class=RichEditD2DPT pattern=yes comp_len=19  text="jin'tian'chi'shen'm"   ← 停顿期间持续非空
class=Chrome_WidgetWin_1 pattern=no                                        ← 不支持该模式的控件
```

实现：

- `is_uia_composition_active(hwnd)`：查询焦点控件的 TextEdit 模式，组合范围文本非空
  即视为组合中。
- 仅在「待 Emit + 光标紧贴拼音块 + 输入法非英文模式」（`uia_composition_check_needed`）
  时查询，命中则把 Emit 降级为 `Ignore`；常规光标移动不产生跨进程 UIA 开销。
- 与候选窗检查互补：候选窗是免 COM 的快速路径；UIA 是通用路径。
- 回归测试 `uia_composition_check_only_for_chinese_pinyin_run`。

136 项测试全部通过。

---

## Bug 12：ZCode/Chromium 中方向键移动被 UIA 组合信号误拦

**日期**：2026-11-28

### 现象

在 ZCode 输入框里，字符串 `测试在中文字符串中abcdefg移动光标` 的 `abcdefg` 附近
移动光标不产生事件；记事本同场景正常。用户必须点击该行后才恢复触发。

### 根因

Bug 11 补充加入的 UIA TextEdit 组合检查对**所有来源**生效。Chromium/Electron 的
TextEdit provider 在组合提交后仍返回非空的 `GetActiveComposition`（假阳性），
把本应 Emit 的光标移动降级为 Ignore。

日志现场（17:30:19.988–17:30:22.911）：

```
Ignore  uia_composition=true   cur 17→16  line="测试在中文字符串中abcdefg光标"
Ignore  uia_composition=true   cur 16→15
...
Ignore  uia_composition=true   cur 11→10
Emit    uia_composition=false  cur 9→8
```

同一时刻候选窗检测判定为“非组合”（否则会走 composing_skip），说明 UIA 信号与
实际组合状态不符。

### 修复

- `uia_composition_check_needed` 增加 `source == "win32_edit"` 条件：UIA 组合检查
  只用于探针验证过的 RichEdit（记事本）；Chromium/UIA 来源继续用候选窗 + 文本启发式。
- 回归测试补充 `uia_text_pattern` 来源返回 false 的断言。

### 验证

```bash
cd src-tauri && cargo test
```

136 项测试全部通过。ZCode 中 `abcdefg` 附近移动光标恢复触发；记事本行为不变。

---

## Bug 13：Chrome 地址栏按 Enter 提交后，光标移动要等约 3 秒

**日期**：2026-11-28

### 现象

在 Chrome 地址栏输入中文组合（如 `中中中中中e'e'e'e'e'e'e`），按 Enter 上屏后，
光标移动前约 3 秒不触发事件；ZCode 和记事本同一操作正常。

### 根因

Enter 提交会把组合串里的分隔撇号去掉：

```
prev: "中中中中中e'e'e'e'e'e'e"  (18 字符)
cur:  "中中中中中eeeeeee"        (12 字符)
recent_pinyin_edit = [6, 11]      ← 被误判为“仍在输入拼音”
```

变化片段仍然全部由小写字母/撇号组成，`pinyin_edit_span` 误将其当作拼音编辑，
刷新了 3 秒窗口；之后光标在同一拼音块内移动被 `span_touches_run` 抑制，
直到窗口过期（日志 17:49:39.094–17:49:42.175）。

### 修复

`pinyin_edit_span` 识别“提交去撇号”：旧变化片段含 `'`、新变化片段非空且不含 `'`
时返回 `None`，表示组合结束；循环随即清空拼音窗口。普通输入/删除撇号仍按组合处理。

回归测试在 `detects_pinyin_typing_edits_only` 中补充三条断言。

### 验证

```bash
cd src-tauri && cargo test
```

136 项测试全部通过。Chrome 地址栏按 Enter 提交后，光标移动立即触发；组合中输入/
删除撇号仍不会切换。

---

## Bug 14：Delete/Backspace 删除后光标进入另一种语言时不切换

**日期**：2026-11-28

### 现象

在地址栏/记事本里逐个退格删除汉字（如 `中中中中中eeeeeee`），当光标最终落到
英文区域时，输入法仍保持中文，不触发切换。用户预期删除后应像移动光标一样重新分类。

### 根因

“删除字符”被整体归类为编辑抑制（`looks_like_text_edit` / 同行文本变化），
删除引起的语言上下文变化不会重新分类。

### 修复

新增与空格例外对称的删除例外（`deletion_switches_mode` + `is_caret_deletion`）：

- 同一行、文本变短、删除片段在光标处（Backspace 在片段尾、Delete 在片段头，
  或删除选区）；
- 删除片段不能全是小写字母/撇号（与拼音组合编辑无法区分，保持抑制）；
- 删除后的分类结果与当前 IME 不同时才 Emit（同语言删除保持安静）。

回归测试：

- `emits_when_deleting_cjk_reveals_english_context`
- `suppresses_deletion_within_chinese_text`
- `suppresses_lowercase_deletion_at_caret`

### 验证

```bash
cd src-tauri && cargo test
```

139 项测试全部通过。删除汉字后光标落到英文区域会切英文；中文段落内删除、
删除小写字母仍不触发。

> 说明：这改变了此前“删除一律不触发”的规则，`AGENTS.md` 与
> `docs/watcher-behavior.md` 已同步为“删除例外”。

### 补充：删除最后一个小写字母落到汉字旁时也要切换

`中中中中eeeee中中中` 逐个退格：删到英文区域会切英文（正确），但继续退格删掉
最后一个 `e`、光标落回汉字旁时没有切回中文。原因是删除的是小写字母，被
“与拼音编辑无法区分”的规则整段挡掉。

修正：删除小写字母/撇号时，只有**光标附近仍存在拼音块**才抑制；若删完该段后
已无拼音块（如最后一个小写字母被删、旁边是汉字），按普通删除例外重新分类。

新增测试：

- `emits_when_deleting_last_latin_letter_next_to_cjk`
- `suppresses_lowercase_deletion_inside_pinyin_run`

141 项测试全部通过。

---

## Bug 15：回车提交第一个英文候选时误切英文（删除例外过宽）

**日期**：2026-11-28

### 现象

在 ZCode 里打中文时，拼音组合的候选列表第一个是英文词（如 `bug`），按回车提交
这个候选后，输入法被切成英文。用户预期：只有光标移到英文处/在英文处移动光标
才切换，提交动作不应切换。

### 根因

微信输入法在 Chromium 组合串末尾会带一个**零宽空格（U+200B）**。回车提交候选时
这个字符被移除，在 watcher 看来就是“在光标处删除了一个字符”。Bug 14 的删除例外
只检查“删除后的目标语言 != 当前 IME”，没有检查“删除是否改变了光标处的语言”。
日志现场（19:36:42.516）：

```
prev line “...weishenm\u200b”  caret 169  doc 177
cur  line “...weishenm”        caret 169  doc 176
Emit chinese -> english  current_char_english
```

删除前后光标左侧都是同一段小写字母（英文），语言并没有变化，但仍然触发了切换。

### 修复

`deletion_switches_mode` 增加“语言必须发生变化”的条件：

```rust
current_decision.mode.is_some()
    && current_decision.mode != previous_decision.mode
    && current_decision.mode != current_mode
```

只有删除让光标跨过语言边界（删除前后分类结果不同）才重新分类；删标点、删除
零宽空格、同语言内删除都保持编辑抑制。

回归测试：

- `ignores_ime_commit_removing_zero_width_space`（提交去零宽空格）
- `suppresses_deletion_that_keeps_caret_language`（同语言删除）

### 验证

```bash
cd src-tauri && cargo test
```

143 项测试全部通过。回车提交英文候选不再切换；`中中中中eeeee中中中` 退格跨越
语言边界仍按新位置切换。用户确认修复。

---

## Bug 16：Chrome 里删除回退到英文区域不切换（模式读数滞后）

**日期**：2026-11-28

### 现象

Chrome 输入框里（微信输入法）输入 `中中中eeeceeee测试测试eee测试一下`，退格删掉
`测试一下` 回到 `eee` 处，输入法没有切换成英文。ZCode/记事本同场景正常。

### 根因

日志显示删除期间 `current_mode` 一直是 `english`，所以删除例外（要求
`target != current_mode`）没有 Emit，即使 Emit 了切换也会被 `already_matched` 跳过。

但同一时段微信输入法明明在组合（`ce'shi` → 测试），原始读数（新 trace 字段）为：

```
ime_open=True  ime_conv_imc=None  ime_conv_wnd=0  → 读成 english
```

即 Chromium/TSF 场景下，微信输入法**手动切换后的模式读数会滞后**，watcher 以为
已经是英文，实际仍是中文。

### 修复

- 删除例外不再比较 `current_mode`，只按“删除是否改变光标处语言”决定 Emit；
  是否真的切换交给切换路径（已匹配时正常跳过）。
- 新增 `force` 重写：`uia_text_pattern` 来源且 3 秒内发生过组合时，若目标为英文、
  读数也是英文，则仍重写一次英文模式，纠正滞后的读数。参数贯穿
  `print_snapshot` / `print_snapshot_decision` / `print_watcher_switch` /
  `maybe_switch_watcher_mode`。

### 验证

```bash
cd src-tauri && cargo test
```

143 项测试全部通过。Chrome 删除回退到英文区域会重写英文模式；其他来源/超过
3 秒窗口时行为不变。










