use unicode_normalization::UnicodeNormalization;

pub fn normalize_text(input: &str) -> String {
    // Remove controls before NFKC so they cannot hide a composition
    // boundary. Lowercasing can enable new compositions too, so normalize
    // once more before applying the remaining search folds.
    let input = input
        .chars()
        .filter(|ch| !ch.is_control())
        .collect::<String>();
    input
        .nfkc()
        .flat_map(char::to_lowercase)
        .collect::<String>()
        .nfkc()
        .filter_map(fold_char)
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn fold_char(ch: char) -> Option<char> {
    if ch.is_control() {
        return None;
    }
    if ('\u{3041}'..='\u{3096}').contains(&ch) {
        return char::from_u32(ch as u32 + 0x60);
    }
    Some(ch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_nfkc_case_and_kana() {
        assert_eq!(normalize_text(" ＡＢＣ かな ｶﾅ "), "abc カナ カナ");
        let j_caron = normalize_text("J\u{30c}");
        assert_eq!(j_caron, "\u{1f0}");
        assert_eq!(normalize_text(&j_caron), j_caron);
    }

    #[test]
    fn normalization_is_idempotent_across_controls() {
        // Fuzz regression: the NUL between "A" and the combining caron
        // must not defer composition to a second normalization pass.
        let normalized = normalize_text("A\u{0}\u{30c}");
        assert_eq!(normalized, "\u{1ce}");
        assert_eq!(normalize_text(&normalized), normalized);
    }
}
