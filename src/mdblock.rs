//! A marked block of text at the end of a file: `lajush install` puts it in, and `lajush uninstall` gives every other byte back.

/// The lines a block starts and ends with.
pub struct Marks(&'static str, &'static str);

/// Marks for Markdown, such as the `AGENTS.md` that holds the rule for agents.
pub const MARKDOWN: Marks = Marks("<!-- lajush:start -->", "<!-- lajush:end -->");
/// Marks for TOML.
pub const TOML: Marks = Marks("# lajush:start", "# lajush:end");

fn newline(text: &str) -> &'static str {
    if text.contains("\r\n") { "\r\n" } else { "\n" }
}

/// @param text: the file. @param marks: the lines to look for. @returns where the block is, from its start mark to its end mark.
/// The end leaves out that line's line end. It is an error if the marks are not one pair in order.
fn find(text: &str, marks: &Marks) -> Result<Option<(usize, usize)>, String> {
    let Marks(start_mark, end_mark) = marks;
    let mut starts = Vec::new();
    let mut ends = Vec::new();
    let mut at = 0;
    while at < text.len() {
        let end = text[at..].find('\n').map_or(text.len(), |i| at + i);
        let line = text[at..end].strip_suffix('\r').unwrap_or(&text[at..end]);
        let line = line.trim_start_matches('\u{feff}').trim();
        if line == *start_mark {
            starts.push(at + text[at..].len() - text[at..].trim_start_matches('\u{feff}').len());
        } else if line == *end_mark {
            ends.push(at + text[at..end].strip_suffix('\r').unwrap_or(&text[at..end]).len());
        }
        at = end + 1;
    }
    match (starts.as_slice(), ends.as_slice()) {
        ([], []) => Ok(None),
        ([start], [end]) if start < end => Ok(Some((*start, *end))),
        _ => Err(format!("the lajush markers ({start_mark} … {end_mark}) are not one pair in order; fix them by hand")),
    }
}

/// @param text: the file. @param marks: its marks. @param body: what its block is to hold, lines separated by `\n`.
/// @returns the new text, which is `text` itself when nothing needed to change; a new block goes at the end.
pub fn set_block(text: &str, marks: &Marks, body: &str) -> Result<String, String> {
    let nl = newline(text);
    let lines: Vec<&str> = body.lines().collect();
    let new = [marks.0, &lines.join(nl), marks.1].join(nl);
    if let Some((start, end)) = find(text, marks)? {
        let mut out = text.to_owned();
        out.replace_range(start..end, &new);
        return Ok(out);
    }
    Ok(if text.is_empty() {
        format!("{new}{nl}")
    } else if text.ends_with('\n') {
        format!("{text}{nl}{new}{nl}")
    } else {
        // No line end at the end: none after the block either, so taking it
        // out gives back the same bytes.
        format!("{text}{nl}{nl}{new}")
    })
}

/// @param text: the file. @param marks: its marks. @returns the text without the block, or `text` itself when there is none.
/// If the block ran to the end of the file, the blank line [`set_block`] put before it goes too.
pub fn remove_block(text: &str, marks: &Marks) -> Result<String, String> {
    let Some((start, end)) = find(text, marks)? else { return Ok(text.to_owned()) };
    let nl = newline(text);
    let line_end = if text[end..].starts_with(nl) { end + nl.len() } else { end };
    let mut out = text.to_owned();
    out.replace_range(start..line_end, "");
    if line_end == text.len() {
        let doubled = format!("{nl}{nl}");
        if out.ends_with(&doubled) {
            // One line end for the blank line, and the one install added when
            // the file had none at its end.
            let cut = if line_end == end { 2 * nl.len() } else { nl.len() };
            out.truncate(out.len() - cut);
        }
    }
    Ok(out)
}

/// @param text: the file. @param marks: its marks. @returns whether it has a block.
pub fn has_block(text: &str, marks: &Marks) -> Result<bool, String> {
    Ok(find(text, marks)?.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &str = "Use lajush.\nIt is fast.";

    /// @param text: a file. @returns it with the block, once taking it out has given the file back.
    fn round_trip(text: &str) -> String {
        let with = set_block(text, &MARKDOWN, BODY).unwrap();
        assert!(has_block(&with, &MARKDOWN).unwrap(), "{with:?}");
        assert_eq!(set_block(&with, &MARKDOWN, BODY).unwrap(), with, "a second time changes nothing");
        assert_eq!(remove_block(&with, &MARKDOWN).unwrap(), text, "taking it out gives back the text\nwith: {with:?}");
        with
    }

    #[test]
    fn adds_a_block_and_takes_it_out_unchanged() {
        assert_eq!(round_trip(""), "<!-- lajush:start -->\nUse lajush.\nIt is fast.\n<!-- lajush:end -->\n");
        assert_eq!(round_trip("# Mine\n"), "# Mine\n\n<!-- lajush:start -->\nUse lajush.\nIt is fast.\n<!-- lajush:end -->\n");
        round_trip("# Mine\n\n");
        assert_eq!(round_trip("# Mine"), "# Mine\n\n<!-- lajush:start -->\nUse lajush.\nIt is fast.\n<!-- lajush:end -->");
        let crlf = round_trip("\u{feff}# Mine\r\n");
        assert!(crlf.ends_with("\r\n<!-- lajush:start -->\r\nUse lajush.\r\nIt is fast.\r\n<!-- lajush:end -->\r\n"), "{crlf:?}");
    }

    #[test]
    fn replaces_a_block_with_other_text_and_keeps_what_is_around_it() {
        let text = "a\n<!-- lajush:start -->\nold\n<!-- lajush:end -->\nb\n";
        let with = set_block(text, &MARKDOWN, BODY).unwrap();
        assert_eq!(with, "a\n<!-- lajush:start -->\nUse lajush.\nIt is fast.\n<!-- lajush:end -->\nb\n");
        assert_eq!(remove_block(&with, &MARKDOWN).unwrap(), "a\nb\n");
        assert_eq!(remove_block("no block\n", &MARKDOWN).unwrap(), "no block\n");
        assert!(!has_block("no block\n", &MARKDOWN).unwrap());
    }

    #[test]
    fn marks_a_toml_file_with_comments() {
        let with = set_block("a = 1\n", &TOML, "b = 2").unwrap();
        assert_eq!(with, "a = 1\n\n# lajush:start\nb = 2\n# lajush:end\n");
        assert!(has_block(&with, &TOML).unwrap() && !has_block(&with, &MARKDOWN).unwrap());
        assert_eq!(remove_block(&with, &TOML).unwrap(), "a = 1\n");
    }

    #[test]
    fn refuses_markers_that_are_not_one_pair() {
        for bad in [
            "<!-- lajush:start -->\n",
            "<!-- lajush:end -->\n<!-- lajush:start -->\n",
            "<!-- lajush:start -->\n<!-- lajush:end -->\n<!-- lajush:start -->\n<!-- lajush:end -->\n",
        ] {
            assert!(set_block(bad, &MARKDOWN, BODY).is_err(), "{bad:?}");
            assert!(remove_block(bad, &MARKDOWN).is_err(), "{bad:?}");
        }
    }
}
