use crate::context::LineContext;
use crate::ime::InputMode;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CharKind {
    Chinese,
    English,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionReason {
    CurrentCharChinese,
    CurrentCharEnglish,
    NeighborChineseBias,
    NeighborEnglishBias,
    NoSignal,
    NoNearbySignal,
}

impl fmt::Display for DecisionReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CurrentCharChinese => write!(f, "current_char_chinese"),
            Self::CurrentCharEnglish => write!(f, "current_char_english"),
            Self::NeighborChineseBias => write!(f, "neighbor_chinese_bias"),
            Self::NeighborEnglishBias => write!(f, "neighbor_english_bias"),
            Self::NoSignal => write!(f, "no_signal"),
            Self::NoNearbySignal => write!(f, "no_nearby_signal"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decision {
    pub mode: Option<InputMode>,
    pub reason: DecisionReason,
}

pub fn classify(context: &LineContext) -> Decision {
    match classify_char(context.current_char()) {
        CharKind::Chinese => {
            return Decision {
                mode: Some(InputMode::Chinese),
                reason: DecisionReason::CurrentCharChinese,
            };
        }
        CharKind::English => {
            return Decision {
                mode: Some(InputMode::English),
                reason: DecisionReason::CurrentCharEnglish,
            };
        }
        CharKind::Other => {}
    }

    let chars: Vec<char> = context.line().chars().collect();
    let cursor = context.cursor().min(chars.len());

    if let Some(kind) = chars.get(cursor).and_then(|&ch| signal_kind(ch)) {
        return neighbor_decision(kind);
    }

    let left = (0..cursor.saturating_sub(1))
        .rev()
        .find_map(|index| signal_at(&chars, index));
    let right = (cursor..chars.len()).find_map(|index| signal_at(&chars, index));

    match left {
        Some(kind) => neighbor_decision(kind),
        None if right.is_some() => ambiguous(DecisionReason::NoNearbySignal),
        None => ambiguous(DecisionReason::NoSignal),
    }
}

fn neighbor_decision(kind: CharKind) -> Decision {
    match kind {
        CharKind::Chinese => Decision {
            mode: Some(InputMode::Chinese),
            reason: DecisionReason::NeighborChineseBias,
        },
        CharKind::English => Decision {
            mode: Some(InputMode::English),
            reason: DecisionReason::NeighborEnglishBias,
        },
        CharKind::Other => ambiguous(DecisionReason::NoSignal),
    }
}

fn ambiguous(reason: DecisionReason) -> Decision {
    Decision { mode: None, reason }
}

fn signal_at(chars: &[char], index: usize) -> Option<CharKind> {
    chars.get(index).and_then(|&ch| signal_kind(ch))
}

fn signal_kind(ch: char) -> Option<CharKind> {
    match classify_char(Some(ch)) {
        CharKind::Other => None,
        kind => Some(kind),
    }
}

fn classify_char(ch: Option<char>) -> CharKind {
    match ch {
        Some(value) if is_cjk(value) => CharKind::Chinese,
        Some(value) if value.is_ascii_alphabetic() => CharKind::English,
        Some(_) | None => CharKind::Other,
    }
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF
            | 0x3400..=0x4DBF
            | 0x20000..=0x2A6DF
            | 0x2A700..=0x2B73F
            | 0x2B740..=0x2B81F
            | 0x2B820..=0x2CEAF
            | 0xF900..=0xFAFF
            | 0x2F800..=0x2FA1F
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(line: &str, cursor: usize) -> LineContext {
        LineContext::new(line.to_string(), cursor).unwrap()
    }

    #[test]
    fn picks_chinese_when_cursor_is_after_chinese_char() {
        let decision = classify(&context("abc中文", 4));
        assert_eq!(decision.mode, Some(InputMode::Chinese));
    }

    #[test]
    fn picks_english_when_cursor_is_after_english_char() {
        let decision = classify(&context("中文abc", 3));
        assert_eq!(decision.mode, Some(InputMode::English));
    }

    #[test]
    fn uses_neighbor_bias_for_punctuation_gap() {
        let decision = classify(&context("中文 () 中文", 3));
        assert_eq!(decision.mode, Some(InputMode::Chinese));
    }

    #[test]
    fn right_adjacent_signal_wins_across_space() {
        let decision = classify(&context("中文 Windows", 3));
        assert_eq!(decision.mode, Some(InputMode::English));
        assert_eq!(decision.reason, DecisionReason::NeighborEnglishBias);
    }

    #[test]
    fn right_adjacent_chinese_wins_across_space() {
        let decision = classify(&context("English 中文", 8));
        assert_eq!(decision.mode, Some(InputMode::Chinese));
        assert_eq!(decision.reason, DecisionReason::NeighborChineseBias);
    }

    #[test]
    fn neutral_gap_length_does_not_change_left_bias() {
        for line in ["中  E", "中   E"] {
            let decision = classify(&context(line, 2));
            assert_eq!(decision.mode, Some(InputMode::Chinese));
            assert_eq!(decision.reason, DecisionReason::NeighborChineseBias);
        }
    }

    #[test]
    fn neutral_gap_between_languages_follows_left_language() {
        let decision = classify(&context("English   中文", 8));
        assert_eq!(decision.mode, Some(InputMode::English));
        assert_eq!(decision.reason, DecisionReason::NeighborEnglishBias);
    }

    #[test]
    fn space_before_english_keeps_left_language() {
        let decision = classify(&context("中文     english", 5));
        assert_eq!(decision.mode, Some(InputMode::Chinese));
        assert_eq!(decision.reason, DecisionReason::NeighborChineseBias);
    }

    #[test]
    fn parentheses_around_cursor_stay_chinese() {
        let decision = classify(&context("中文 () english", 4));
        assert_eq!(decision.mode, Some(InputMode::Chinese));
        assert_eq!(decision.reason, DecisionReason::NeighborChineseBias);
    }

    #[test]
    fn no_separator_prefers_left_char() {
        let decision = classify(&context("中文english", 2));
        assert_eq!(decision.mode, Some(InputMode::Chinese));
        assert_eq!(decision.reason, DecisionReason::CurrentCharChinese);
    }

    #[test]
    fn leading_neutral_gap_preserves_current_mode() {
        let in_gap = classify(&context("   english", 0));
        assert_eq!(in_gap.mode, None);
        assert_eq!(in_gap.reason, DecisionReason::NoNearbySignal);

        let at_word_start = classify(&context("   english", 3));
        assert_eq!(at_word_start.mode, Some(InputMode::English));
        assert_eq!(at_word_start.reason, DecisionReason::NeighborEnglishBias);
    }

    #[test]
    fn leading_code_indent_does_not_take_comment_language() {
        let line = "    // 光标放在这条中文注释里时，目标应该是中文。";

        let in_indent = classify(&context(line, 1));
        assert_eq!(in_indent.mode, None);
        assert_eq!(in_indent.reason, DecisionReason::NoNearbySignal);

        let at_comment = classify(&context(line, 7));
        assert_eq!(at_comment.mode, Some(InputMode::Chinese));
        assert_eq!(at_comment.reason, DecisionReason::NeighborChineseBias);
    }

    #[test]
    fn neutral_digits_do_not_participate() {
        let decision = classify(&context("中文 123 english", 4));
        assert_eq!(decision.mode, Some(InputMode::Chinese));
        assert_eq!(decision.reason, DecisionReason::NeighborChineseBias);
    }

    #[test]
    fn punctuation_gap_follows_left_language() {
        let line = "Mixed line: 这里是中文 and English in the same line.";

        let after_colon = classify(&context(line, 11));
        assert_eq!(after_colon.mode, Some(InputMode::English));
        assert_eq!(after_colon.reason, DecisionReason::NeighborEnglishBias);

        let before_chinese = classify(&context(line, 12));
        assert_eq!(before_chinese.mode, Some(InputMode::Chinese));
        assert_eq!(before_chinese.reason, DecisionReason::NeighborChineseBias);
    }

    #[test]
    fn pure_symbols_have_no_signal() {
        let decision = classify(&context("1235!@#\\~", 4));
        assert_eq!(decision.mode, None);
        assert_eq!(decision.reason, DecisionReason::NoSignal);
    }

    #[test]
    fn neutral_only_line_has_no_signal() {
        let decision = classify(&context("   ", 1));
        assert_eq!(decision.mode, None);
        assert_eq!(decision.reason, DecisionReason::NoSignal);
    }
}
