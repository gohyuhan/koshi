//! Reading a yes-or-no answer from the terminal koshi was typed in.

use std::io::IsTerminal;

use koshi_link::remote_client::prompt_line;

/// True for `y` and `yes` in any letter case, once `answer_text` is trimmed of
/// surrounding whitespace. False for every other answer, an empty one
/// included.
///
/// Example — `" YES\n"` is true, and `"yep"` is false.
pub(crate) fn is_yes_answer(answer_text: &str) -> bool {
    matches!(
        answer_text.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    )
}

/// Print `prompt_text` on standard error and read one line from standard input
/// through [`prompt_line`], then answer that line with [`is_yes_answer`].
///
/// False for standard input that cannot be read, and for standard input that
/// ends before a line arrives.
pub(crate) fn read_yes_answer(prompt_text: &str) -> bool {
    prompt_line(prompt_text).is_ok_and(|answer_line| is_yes_answer(&answer_line))
}

/// True for an empty `answer_line`, the line Enter alone gives, and for every
/// answer [`is_yes_answer`] takes. False for every other answer, a line of
/// spaces or tabs included.
///
/// Example — `""` is true, and `" "` and `"yep"` are false.
fn is_default_yes_answer(answer_line: &str) -> bool {
    answer_line.is_empty() || is_yes_answer(answer_line)
}

/// Print `prompt_text` on standard error and read one line from standard input
/// through [`prompt_line`], then answer that line with
/// [`is_default_yes_answer`]: Enter alone is a yes.
///
/// `None`, with nothing printed, when standard input or standard error is not a
/// terminal. `Some(false)` for standard input that cannot be read, and for
/// standard input that ends before a line arrives.
pub(crate) fn read_default_yes_answer(prompt_text: &str) -> Option<bool> {
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return None;
    }
    Some(prompt_line(prompt_text).is_ok_and(|answer_line| is_default_yes_answer(&answer_line)))
}

#[cfg(test)]
mod tests;
