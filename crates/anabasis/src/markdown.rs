//! Text of a service or of a file, made safe for a Markdown report that ends up in an issue or
//! in a pull request. Everything here goes through [`crate::redact`] first.

use std::sync::LazyLock;

use regex::Regex;

use crate::redact;

/// Zero-width space inserted to neutralize GitHub auto-links (`@user`, `#123`, `://`, `www.`).
pub(crate) const ZERO_WIDTH_SPACE: char = '\u{200B}';

static WWW_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(www)\.").expect("static regex"));

/// One redacted line of at most `max` characters.
fn one_line(text: &str, max: usize) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    redact::text(&redact::marked(&single_line, max), &[])
}

/// One redacted line of at most `max` characters, in which GitHub finds no URL to link.
pub(crate) fn unlinked_line(text: &str, max: usize) -> String {
    let no_scheme = one_line(text, max).replace("://", ":\u{200B}//");
    WWW_RE.replace_all(&no_scheme, "$1\u{200B}.").into_owned()
}

/// Free text for GitHub-Flavored Markdown: no mention, reference, link, HTML or formatting, and
/// `|` becomes `│` (U+2502), so that it cannot break the row of a table.
pub(crate) fn md_prose(text: &str, max: usize) -> String {
    let line = unlinked_line(text, max);
    let mut out = String::with_capacity(line.len());
    for c in line.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '@' | '#' => {
                out.push(c);
                out.push(ZERO_WIDTH_SPACE);
            }
            '|' => out.push('│'),
            '\\' | '`' | '*' | '_' | '[' | ']' | '~' => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
}

/// Text between backticks: without any of its own, nor a `|` that would split the row of a table.
pub(crate) fn md_code_inner(text: &str, max: usize) -> String {
    one_line(text, max).replace('`', "'").replace('|', "│")
}

pub(crate) fn md_inline_code(text: &str, max: usize) -> String {
    format!("`{}`", md_code_inner(text, max))
}

pub(crate) fn md_link(rel: &str) -> String {
    let clean = redact::text(rel, &[]).replace(['\r', '\n', ')', '(', ']', '[', '`', '|'], "");
    format!("[`{clean}`]({clean})")
}

pub(crate) fn md_cell(text: &str) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    redact::text(&single_line, &[]).replace('|', "\\|")
}
