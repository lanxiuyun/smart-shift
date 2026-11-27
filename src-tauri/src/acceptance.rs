use crate::classifier;
use crate::context::LineContext;
use crate::i18n::{Language, Texts};
use eframe::egui;
use eframe::egui::{Color32, RichText};

#[derive(Clone, Copy, PartialEq, Eq)]
enum SampleKind {
    MixedProse,
    Code,
    WeakSignals,
}

impl SampleKind {
    const ALL: [Self; 3] = [Self::MixedProse, Self::Code, Self::WeakSignals];

    fn key(self) -> &'static str {
        match self {
            Self::MixedProse => "mixed-prose",
            Self::Code => "code",
            Self::WeakSignals => "weak-signals",
        }
    }

    fn title(self, texts: &Texts) -> &'static str {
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

struct SampleResult {
    line_text: String,
    line_number: usize,
    column: usize,
    current_char: Option<char>,
    mode: Option<String>,
    reason: Option<String>,
}

struct Sample {
    kind: SampleKind,
    text: String,
    result: SampleResult,
}

impl Sample {
    fn new(kind: SampleKind) -> Self {
        let text = kind.default_text().to_string();
        let result = classify_at(&text, 0);
        Self { kind, text, result }
    }

    fn reset(&mut self) {
        self.text = self.kind.default_text().to_string();
        self.result = classify_at(&self.text, 0);
    }

    fn ui(&mut self, ui: &mut egui::Ui, language: Language) {
        let texts = language.texts();

        card(ui, self.kind.title(texts), |ui| {
            let output = egui::TextEdit::multiline(&mut self.text)
                .id_salt(("acceptance-sample", self.kind.key()))
                .font(egui::TextStyle::Monospace)
                .desired_rows(6)
                .desired_width(f32::INFINITY)
                .show(ui);

            let focused = output.response.has_focus();
            if let Some(range) = output.cursor_range {
                let cursor = range.primary.index.0.min(self.text.chars().count());
                self.result = classify_at(&self.text, cursor);
            }

            draw_result(ui, &self.result, language, focused);
        });
    }
}

pub struct AcceptancePage {
    samples: Vec<Sample>,
}

impl AcceptancePage {
    pub fn new() -> Self {
        Self {
            samples: SampleKind::ALL.into_iter().map(Sample::new).collect(),
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, language: Language) {
        let texts = language.texts();
        card(ui, texts.acceptance_title, |ui| {
            ui.add(egui::Label::new(RichText::new(texts.acceptance_hint).small().weak()).wrap());
            ui.add_space(4.0);
            if ui.button(texts.acceptance_reset_samples).clicked() {
                for sample in &mut self.samples {
                    sample.reset();
                }
            }
        });

        for sample in &mut self.samples {
            sample.ui(ui, language);
        }
    }
}

fn classify_at(text: &str, cursor_chars: usize) -> SampleResult {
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

fn draw_result(ui: &mut egui::Ui, result: &SampleResult, language: Language, focused: bool) {
    let texts = language.texts();
    let mode_text = result
        .mode
        .as_deref()
        .map(|mode| language.mode_label(Some(mode)))
        .unwrap_or(texts.mode_ambiguous);
    let accent = match result.mode.as_deref() {
        Some("chinese") => Color32::from_rgb(176, 66, 48),
        Some("english") => Color32::from_rgb(35, 95, 155),
        _ => Color32::from_rgb(110, 116, 128),
    };

    egui::Frame::new()
        .fill(ui.visuals().extreme_bg_color)
        .corner_radius(egui::CornerRadius::same(6))
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());

            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(texts.target_mode).strong());
                ui.label(RichText::new(mode_text).strong().size(18.0).color(accent));
                if result.mode.is_none() {
                    ui.label(RichText::new(texts.acceptance_keep_current).small().weak());
                }
                if focused {
                    ui.label(RichText::new(texts.acceptance_testing).small().weak());
                }
            });

            if let Some(reason) = &result.reason {
                ui.add(
                    egui::Label::new(format!(
                        "{}{}{}",
                        texts.reason_label,
                        texts.label_separator,
                        language.reason_label(reason)
                    ))
                    .wrap(),
                );
            }

            ui.horizontal_wrapped(|ui| {
                ui.label(format!(
                    "{}{}{}",
                    texts.line_number_label, texts.label_separator, result.line_number
                ));
                ui.label(format!(
                    "{}{}{}",
                    texts.cursor_label, texts.label_separator, result.column
                ));
                ui.label(format!(
                    "{}{}{}",
                    texts.current_char_label,
                    texts.label_separator,
                    current_char_display(result.current_char, texts)
                ));
            });

            let line_preview = if result.line_text.is_empty() {
                texts.empty_line.to_string()
            } else {
                line_with_cursor(&result.line_text, result.column)
            };
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(texts.result_line_label).small().strong());
                ui.add(egui::Label::new(RichText::new(line_preview).monospace()).wrap());
            });
        });
}

fn current_char_display(ch: Option<char>, texts: &Texts) -> String {
    match ch {
        None => texts.start_of_line.to_string(),
        Some(' ') => "␠".to_string(),
        Some('\t') => "⇥".to_string(),
        Some('\r') => "␍".to_string(),
        Some(ch) => ch.to_string(),
    }
}

fn line_with_cursor(line: &str, column: usize) -> String {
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

fn card(ui: &mut egui::Ui, title: &str, contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::group(ui.style())
        .inner_margin(egui::Margin::same(12))
        .corner_radius(egui::CornerRadius::same(8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).strong().size(16.0));
            ui.add_space(4.0);
            contents(ui);
        });
    ui.add_space(10.0);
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
}
