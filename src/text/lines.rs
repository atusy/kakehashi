//! Splitting text into lines as LSP counts them.

/// `text` as its lines, each paired with the line end that follows it: LF,
/// CRLF, or a lone CR. Never empty: the last line is what follows the final
/// line end, and is the only one with an empty line end of its own.
pub(crate) fn lsp_lines(text: &str) -> impl Iterator<Item = (&str, &str)> {
    let mut rest = Some(text);
    std::iter::from_fn(move || {
        let text = rest?;
        let Some(line_end) = text.find(['\n', '\r']) else {
            rest = None;
            return Some((text, ""));
        };
        let (line, behind) = text.split_at(line_end);
        let (line_break, behind) = behind.split_at(if behind.starts_with("\r\n") { 2 } else { 1 });
        rest = Some(behind);
        Some((line, line_break))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_ends_at_lf_crlf_and_a_lone_cr() {
        assert_eq!(
            lsp_lines("a\nb\r\nc\rd").collect::<Vec<_>>(),
            [("a", "\n"), ("b", "\r\n"), ("c", "\r"), ("d", "")]
        );
        assert_eq!(
            lsp_lines("\r\r\n").collect::<Vec<_>>(),
            [("", "\r"), ("", "\r\n"), ("", "")]
        );
        assert_eq!(lsp_lines("").collect::<Vec<_>>(), [("", "")]);
    }
}
