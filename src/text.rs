//! Text from outside (file, process and window names) on its way to a terminal.

/// Stands in for a control character.
pub const REPLACEMENT: &str = "\u{fffd}";

/// `s` with its control characters made harmless, so that a name cannot carry
/// an escape sequence into the terminal it is printed on. Newlines stay.
pub fn printable(s: &str) -> String {
    s.split_inclusive(|c: char| c.is_control() && c != '\n')
        .map(|part| match part.chars().next_back() {
            Some(c) if c.is_control() && c != '\n' => {
                format!("{}{REPLACEMENT}", &part[..part.len() - c.len_utf8()])
            }
            _ => part.to_string(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_characters_are_replaced() {
        assert_eq!(printable("plain é日\nx"), "plain é日\nx");
        assert_eq!(
            printable("a\x1b]52;c;QQ==\x07b\u{9b}m\x7f"),
            "a\u{fffd}]52;c;QQ==\u{fffd}b\u{fffd}m\u{fffd}"
        );
    }
}
