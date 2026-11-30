use crate::classifier;
use crate::context::LineContext;
use crate::i18n::Texts;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SampleKind {
    MixedProse,
    Code,
    WeakSignals,
}

impl SampleKind {
    const ALL: [Self; 3] = [Self::MixedProse, Self::Code, Self::WeakSignals];

    pub(crate) fn title(self, texts: &Texts) -> &'static str {
        match self {
            Self::MixedProse => texts.acceptance_sample_mixed,
            Self::Code => texts.acceptance_sample_code,
            Self::WeakSignals => texts.acceptance_sample_weak,
        }
    }

    fn default_text(self) -> &'static str {
        match self {
            Self::MixedProse => {
                r#"今天我在写一个 Rust 项目，用来处理 Windows 输入法切换。
The watcher polls the foreground window and classifies the current line.
这一行同时包含中文 and English，光标落在不同位置时结果应该随之变化。
When the cursor is in this English sentence, the target mode should be English.

Mixed line: 这里是中文 and English in the same line.
空行上面是英文，下面是中文。"#
            }
            Self::Code => {
                r#"fn classify(line: &str, cursor: usize) -> Mode {
    // 光标放在这条中文注释里时，目标应该是中文。
    let ch = line.chars().nth(cursor.saturating_sub(1));
    if is_cjk(ch) {
        return Mode::Chinese;
    }
    // When the cursor is in this English comment, target English.
    let message = "中文 message mixed";
    Mode::English
}"#
            }
            Self::WeakSignals => {
                r#"// 空白行、标点和 URL 这类弱信号用于验证“保持当前模式”的策略。

------

1234567890

https://example.com/path?q=smart-shift

中文标点，应该偏向中文。
English punctuation: should bias English."#
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct SampleResult {
    pub(crate) line_text: String,
    pub(crate) line_number: usize,
    pub(crate) column: usize,
    pub(crate) current_char: Option<char>,
    pub(crate) mode: Option<String>,
    pub(crate) reason: Option<String>,
}

/// One read-only sample with a probe cursor placed by clicking in the UI.
/// The sample text itself is fixed; only the probe offset changes.
pub(crate) struct ProbeSample {
    kind: SampleKind,
    probe: usize,
    result: SampleResult,
}

impl ProbeSample {
    fn new(kind: SampleKind) -> Self {
        let text = kind.default_text();
        let result = classify_at(text, 0);
        Self {
            kind,
            probe: 0,
            result,
        }
    }

    pub(crate) fn kind(&self) -> SampleKind {
        self.kind
    }

    pub(crate) fn text(&self) -> &'static str {
        self.kind.default_text()
    }

    #[cfg(test)]
    pub(crate) fn probe(&self) -> usize {
        self.probe
    }

    pub(crate) fn result(&self) -> &SampleResult {
        &self.result
    }

    /// Move the probe to `offset` (clamped to text length). Returns whether it moved.
    pub(crate) fn set_probe(&mut self, offset: usize) -> bool {
        let offset = offset.min(self.text().chars().count());
        if offset == self.probe {
            return false;
        }
        self.probe = offset;
        self.result = classify_at(self.text(), offset);
        true
    }
}

pub(crate) struct AcceptancePage {
    samples: Vec<ProbeSample>,
}

impl AcceptancePage {
    pub(crate) fn new() -> Self {
        Self {
            samples: SampleKind::ALL.into_iter().map(ProbeSample::new).collect(),
        }
    }

    pub(crate) fn samples(&self) -> &[ProbeSample] {
        &self.samples
    }

    pub(crate) fn samples_mut(&mut self) -> &mut [ProbeSample] {
        &mut self.samples
    }
}

/// Convert a UTF-8 byte offset (as returned by the input's `selected_range`)
/// into a character offset for classification. Offsets that fall inside a
/// multi-byte character count up to (not through) that character.
pub(crate) fn char_offset_of_byte(text: &str, byte_offset: usize) -> usize {
    let mut count = 0usize;
    for (index, _) in text.char_indices() {
        if index >= byte_offset {
            break;
        }
        count += 1;
    }
    count
}

pub(crate) fn classify_at(text: &str, cursor_chars: usize) -> SampleResult {
    let (line_text, line_number, column) = line_at_cursor(text, cursor_chars);
    let current_char = column
        .checked_sub(1)
        .and_then(|index| line_text.chars().nth(index));

    match LineContext::new(line_text.clone(), column) {
        Ok(context) => {
            let decision = classifier::classify(&context);
            SampleResult {
                line_text: context.line().to_string(),
                line_number,
                column: context.cursor(),
                current_char,
                mode: decision.mode.map(|mode| mode.to_string()),
                reason: Some(decision.reason.to_string()),
            }
        }
        Err(_) => SampleResult {
            line_text,
            line_number,
            column,
            current_char,
            mode: None,
            reason: None,
        },
    }
}

fn line_at_cursor(text: &str, cursor_chars: usize) -> (String, usize, usize) {
    let cursor = cursor_chars.min(text.chars().count());
    let mut line_start = 0usize;
    let mut line_number = 1usize;

    for (index, ch) in text.chars().enumerate() {
        if index >= cursor {
            break;
        }
        if ch == '\n' {
            line_start = index + 1;
            line_number += 1;
        }
    }

    let mut line_text: String = text
        .chars()
        .skip(line_start)
        .take_while(|&ch| ch != '\n')
        .collect();
    if line_text.ends_with('\r') {
        line_text.pop();
    }

    let column = cursor
        .saturating_sub(line_start)
        .min(line_text.chars().count());
    (line_text, line_number, column)
}

pub(crate) fn current_char_display(ch: Option<char>, texts: &Texts) -> String {
    match ch {
        None => texts.start_of_line.to_string(),
        Some(' ') => "␠".to_string(),
        Some('\t') => "⇥".to_string(),
        Some('\r') => "␍".to_string(),
        Some(ch) => ch.to_string(),
    }
}

pub(crate) fn line_with_cursor(line: &str, column: usize) -> String {
    let column = column.min(line.chars().count());
    let mut preview = String::new();

    for (index, ch) in line.chars().enumerate() {
        if index == column {
            preview.push('│');
        }
        preview.push(ch);
    }
    if column >= line.chars().count() {
        preview.push('│');
    }

    preview
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_at_cursor_tracks_line_and_column() {
        let text = "中文行\nEnglish line\n\n最后";

        let (line, number, column) = line_at_cursor(text, 2);
        assert_eq!(line, "中文行");
        assert_eq!(number, 1);
        assert_eq!(column, 2);

        let (line, number, column) = line_at_cursor(text, 4);
        assert_eq!(line, "English line");
        assert_eq!(number, 2);
        assert_eq!(column, 0);

        let (line, number, column) = line_at_cursor(text, 17);
        assert_eq!(line, "");
        assert_eq!(number, 3);
        assert_eq!(column, 0);
    }

    #[test]
    fn classify_at_uses_current_line_and_character() {
        let text = "中文行\nEnglish line";

        let chinese = classify_at(text, 2);
        assert_eq!(chinese.mode.as_deref(), Some("chinese"));

        let english_start = text.chars().position(|ch| ch == 'E').expect("English line");
        let english = classify_at(text, english_start + 2);
        assert_eq!(english.mode.as_deref(), Some("english"));
    }

    #[test]
    fn blank_line_has_no_signal() {
        let result = classify_at("first\n\nthird", 6);
        assert_eq!(result.line_text, "");
        assert_eq!(result.mode, None);
        assert_eq!(result.reason.as_deref(), Some("no_signal"));
    }

    #[test]
    fn mixed_space_prefers_nearer_token() {
        let result = classify_at(
            "今天我在写一个 Rust 项目，用来处理 Windows 输入法切换。",
            21,
        );
        assert_eq!(result.mode.as_deref(), Some("english"));
    }

    #[test]
    fn neutral_gap_prefers_left_language() {
        let result = classify_at("中  E", 2);
        assert_eq!(result.mode.as_deref(), Some("chinese"));
        assert_eq!(result.reason.as_deref(), Some("neighbor_chinese_bias"));
    }

    #[test]
    fn acceptance_examples_follow_neutral_boundary_rule() {
        let spaced = classify_at("中文     english", 5);
        assert_eq!(spaced.mode.as_deref(), Some("chinese"));

        let parenthesized = classify_at("中文 () english", 4);
        assert_eq!(parenthesized.mode.as_deref(), Some("chinese"));

        let adjacent = classify_at("中文 english", 3);
        assert_eq!(adjacent.mode.as_deref(), Some("english"));
    }

    #[test]
    fn leading_code_indent_preserves_current_mode() {
        let line = "    // 光标放在这条中文注释里时，目标应该是中文。";

        let in_indent = classify_at(line, 1);
        assert_eq!(in_indent.mode, None);
        assert_eq!(in_indent.reason.as_deref(), Some("no_nearby_signal"));

        let at_comment = classify_at(line, 7);
        assert_eq!(at_comment.mode.as_deref(), Some("chinese"));
    }

    #[test]
    fn line_preview_marks_cursor_position() {
        assert_eq!(line_with_cursor("abc", 0), "│abc");
        assert_eq!(line_with_cursor("abc", 1), "a│bc");
        assert_eq!(line_with_cursor("abc", 3), "abc│");
    }

    #[test]
    fn char_offset_of_byte_handles_cjk_and_bounds() {
        let text = "中文ab行";
        // '中' = 3 bytes, '文' = 3 bytes, 'a' = 1, 'b' = 1, '行' = 3
        assert_eq!(char_offset_of_byte(text, 0), 0);
        assert_eq!(char_offset_of_byte(text, 3), 1);
        assert_eq!(char_offset_of_byte(text, 6), 2);
        assert_eq!(char_offset_of_byte(text, 7), 3);
        assert_eq!(char_offset_of_byte(text, 11), 5);
        // Beyond the end and inside a multi-byte char clamp safely.
        assert_eq!(char_offset_of_byte(text, 999), 5);
        assert_eq!(char_offset_of_byte(text, 4), 2);
        assert_eq!(char_offset_of_byte("", 0), 0);
    }

    #[test]
    fn probe_sample_reclassifies_on_probe_move() {
        let mut sample = ProbeSample::new(SampleKind::MixedProse);
        assert_eq!(sample.probe(), 0);
        assert_eq!(sample.result().mode.as_deref(), Some("chinese"));

        // Probe at the start of the second (English) line.
        let english_start = sample
            .text()
            .chars()
            .position(|ch| ch == 'T')
            .expect("second line start");
        assert!(sample.set_probe(english_start));
        assert_eq!(sample.probe(), english_start);
        assert_eq!(sample.result().mode.as_deref(), Some("english"));

        // Clamping beyond the end and no-op moves are handled.
        assert!(sample.set_probe(10_000));
        assert_eq!(sample.probe(), sample.text().chars().count());
        assert!(!sample.set_probe(sample.probe()));
    }
}
