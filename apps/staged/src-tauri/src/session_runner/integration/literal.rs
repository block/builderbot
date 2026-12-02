//! Text that is shown as it is written, for the two places a session says
//! where kept work is and how to get it back: a shell, which is given the
//! commands, and the session's transcript, which the chat pane renders as
//! Markdown.
//!
//! A file name can hold anything but a NUL, so nothing here assumes one is
//! tame.

/// `path` as one word of a shell command line: as it is when it has
/// nothing a shell reads, and in single quotes otherwise.
///
/// The shells are `sh` and zsh, with `extendedglob` set or not. `=` is not
/// among the plain characters: zsh reads a word that starts with one as the
/// path of a command (`=eq.txt` is `eq.txt not found`).
pub(super) fn shell_word(path: &str) -> String {
    let plain = !path.is_empty()
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_./-+@%,:".contains(c));
    if plain {
        path.to_string()
    } else {
        quoted(path)
    }
}

/// `word` in single quotes, for a word a shell would read as more than
/// itself. A revision with a `^` is one: zsh with `extendedglob` set reads
/// `<commit>^3` as a pattern and stops at `no matches found`.
pub(super) fn quoted(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

/// `text` as a Markdown code span, which shows every character of it as it
/// is: `__init__` is not bold in one, and a `*` is a `*`.
///
/// The delimiter is one backtick longer than the longest run in the text,
/// so no backtick of the text's closes it. A span cannot hold a line break:
/// one is shown as a space, and two end the paragraph and the span with it.
/// So a text with a control character is written the way git writes such a
/// name, in double quotes with the character escaped (`"new\nline.txt"`).
pub(super) fn code_span(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let text = if text.chars().any(char::is_control) {
        format!("{text:?}")
    } else {
        text.to_string()
    };
    let ticks = "`".repeat(longest_run_of_backticks(&text) + 1);
    // A space each side keeps a backtick at either end apart from the
    // delimiter. Markdown takes one space off each end of a span that has
    // one at both and is not all spaces, so the padding is not shown, and a
    // text that has them itself is padded to keep its own.
    let spaces_both_ends =
        text.starts_with(' ') && text.ends_with(' ') && !text.chars().all(|c| c == ' ');
    let pad = if text.starts_with('`') || text.ends_with('`') || spaces_both_ends {
        " "
    } else {
        ""
    };
    format!("{ticks}{pad}{text}{pad}{ticks}")
}

/// `text` as a Markdown code block of its own, between the paragraphs
/// around it, which shows every character of it as it is, line breaks and
/// runs of spaces included: what a command needs to be copied out whole.
///
/// The fence is longer than any run of backticks in the text, so no line of
/// the text closes it.
pub(super) fn code_block(text: &str) -> String {
    let fence = "`".repeat(longest_run_of_backticks(text).max(2) + 1);
    format!("\n\n{fence}\n{text}\n{fence}\n\n")
}

fn longest_run_of_backticks(text: &str) -> usize {
    text.split(|c| c != '`').map(str::len).max().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_word_a_shell_reads_is_quoted() {
        assert_eq!(shell_word("src/a-b_c.txt"), "src/a-b_c.txt");
        assert_eq!(shell_word("a b"), "'a b'");
        assert_eq!(shell_word("it's"), r"'it'\''s'");
        assert_eq!(shell_word("~home"), "'~home'");
        // zsh: a command's path.
        assert_eq!(shell_word("=eq.txt"), "'=eq.txt'");
        assert_eq!(shell_word("a=b"), "'a=b'");
        // zsh with extendedglob: a pattern.
        assert_eq!(shell_word("a^b"), "'a^b'");
        assert_eq!(shell_word("a#b"), "'a#b'");
        assert_eq!(shell_word(""), "''");
    }

    #[test]
    fn a_code_span_is_delimited_past_the_backticks_it_holds() {
        assert_eq!(code_span("src/__init__.py"), "`src/__init__.py`");
        assert_eq!(code_span("a`b"), "``a`b``");
        assert_eq!(code_span("a``b`c"), "```a``b`c```");
        assert_eq!(code_span("`a"), "`` `a ``");
        assert_eq!(code_span("a`"), "`` a` ``");
        assert_eq!(code_span(" a "), "`  a  `");
        assert_eq!(code_span(" a"), "` a`");
        assert_eq!(code_span("  "), "`  `");
        assert_eq!(code_span("new\nline.txt"), r#"`"new\nline.txt"`"#);
        assert_eq!(code_span("tab\tbed"), r#"`"tab\tbed"`"#);
    }

    #[test]
    fn a_code_block_is_fenced_past_the_backticks_it_holds() {
        assert_eq!(code_block("git status"), "\n\n```\ngit status\n```\n\n");
        assert_eq!(
            code_block("echo '\n```\n'"),
            "\n\n````\necho '\n```\n'\n````\n\n"
        );
        assert_eq!(code_block("a ```` b"), "\n\n`````\na ```` b\n`````\n\n");
    }
}
