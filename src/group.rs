//! The name that lines in a row start with (`src/a.rs:` before each hit of a search, `src/` before each file of a listing), shown once above them.
//! Nothing is lost: the heading is the text that was taken off, and one line says so; `docs/mcp.md` ("What a reply shows") says why.

/// Longest output shown just as it is.
const PLAIN: usize = 4096;

/// Fewest hits in one file that get a heading.
const HITS: usize = 3;

/// Fewest names in one folder that get a heading.
const NAMES: usize = 4;

/// Fewest bytes to save.
const WORTH: usize = 400;

/// How many lines of context before a file's first hit are looked at to find its name.
const CONTEXT: usize = 20;

/// What tells a reader how to read the headings.
const NOTE: &str = "[each line under a heading was printed with that heading in front of it, up to the next blank line]\n";

/// The text with its headings, if they save enough. @param text: what a reply shows of a stream.
pub(crate) fn grouped(text: &str) -> Option<String> {
    if text.len() <= PLAIN {
        return None;
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut out = String::with_capacity(text.len());
    let (mut at, mut noted) = (0, false);
    while at < lines.len() {
        let Some((heading, count)) = hits(&lines[at..]).or_else(|| names(&lines[at..])) else {
            out.push_str(lines[at]);
            at += 1;
            continue;
        };
        if !noted {
            out.push_str(NOTE);
            noted = true;
        }
        out.push_str(heading);
        out.push('\n');
        for line in &lines[at..at + count] {
            out.push_str(if *line == "--\n" { line } else { &line[heading.len()..] });
        }
        at += count;
        if at < lines.len() {
            out.push('\n');
        }
    }
    (noted && out.len() + WORTH <= text.len()).then_some(out)
}

/// The heading of the hits in one file that `lines` start with, and how many lines they are: `name:12:text`, with the lines of context around them (`name-11-text`) and the `--` between them.
/// @param lines: the lines from here on.
fn hits<'a>(lines: &[&'a str]) -> Option<(&'a str, usize)> {
    let name = lines.iter().take(CONTEXT).find_map(|line| hit(line))?;
    if !of(lines[0], name) {
        return None;
    }
    let mut count = 0;
    let mut found = 0;
    for (i, line) in lines.iter().enumerate() {
        if of(line, name) {
            count = i + 1;
            found += 1;
        } else if *line != "--\n" {
            break;
        }
    }
    let heading = lines[..count].iter().find_map(|line| line.get(..=name.len()).filter(|h| h.ends_with(':')))?;
    (found >= HITS).then_some((heading, count))
}

/// The file a line is a hit in (`name:12:text`). @param line: the line.
fn hit(line: &str) -> Option<&str> {
    let name = line.get(..crate::output::file_named(line.as_bytes())?.len())?;
    of(line, name).then_some(name)
}

/// Whether a line is a hit in `name`, or context around one: the name, a `:` or `-`, a number, and the same mark again.
/// @param line: the line. @param name: the file.
fn of(line: &str, name: &str) -> bool {
    let Some(rest) = line.strip_prefix(name) else { return false };
    let Some(mark @ (':' | '-')) = rest.chars().next() else { return false };
    let number = rest[1..].bytes().take_while(u8::is_ascii_digit).count();
    number > 0 && rest[1 + number..].starts_with(mark)
}

/// The heading of the names in one folder that `lines` start with, and how many lines they are. @param lines: the lines from here on.
fn names<'a>(lines: &[&'a str]) -> Option<(&'a str, usize)> {
    let folder = folder(lines[0])?;
    let count = lines.iter().take_while(|line| self::folder(line) == Some(folder)).count();
    (count >= NAMES).then_some((folder, count))
}

/// The folder of a line that is one path and nothing else, with its `/` or `\`. @param line: the line.
fn folder(line: &str) -> Option<&str> {
    let path = line.trim_end_matches(['\r', '\n']);
    let name = path.strip_suffix(['/', '\\']).unwrap_or(path);
    let end = name.rfind(['/', '\\'])? + 1;
    let plain = end < name.len() && !path.contains(|c: char| c.is_whitespace() || c.is_control());
    plain.then(|| &line[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What was printed, from what is shown: the note taken away, and each heading put back in front of its lines.
    /// @param shown: the text with headings.
    fn printed(shown: &str) -> String {
        let (before, rest) = shown.split_once(NOTE).expect("a note");
        let mut out = before.to_owned();
        let mut heading: Option<&str> = None;
        let mut lines = rest.split_inclusive('\n').peekable();
        while let Some(line) = lines.next() {
            let bare = line.trim_end_matches('\n');
            match heading {
                Some(_) if bare.is_empty() => heading = None,
                Some(_) if line == "--\n" => out.push_str(line),
                Some(h) => {
                    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
                    let context = h.ends_with(':') && line[digits..].starts_with('-');
                    out.push_str(if context { &h[..h.len() - 1] } else { h });
                    out.push_str(if context { "-" } else { "" });
                    out.push_str(line);
                }
                None if lines.peek().is_some() && opens(bare) => heading = Some(bare),
                None => out.push_str(line),
            }
        }
        out
    }

    /// Whether a line outside a group is a heading: the tests' other lines never look like one. @param line: the line.
    fn opens(line: &str) -> bool {
        line.ends_with(['/', '\\']) || line.ends_with(".rs:")
    }

    /// @param n: how many hits. @param name: the file they are in.
    fn found(name: &str, n: usize) -> String {
        (0..n).map(|i| format!("{name}:{}:    let x = \"{i}\"; // a: b\n", i * 7 + 1)).collect()
    }

    #[test]
    fn hits_stand_under_their_file() {
        let text = format!("{}{}{}", found("src/deep/folder/a.rs", 60), found("b.rs", 2), found("C:\\work\\src\\c.rs", 60));
        let shown = grouped(&text).unwrap();
        let start = format!("{NOTE}src/deep/folder/a.rs:\n1:    let x = \"0\"; // a: b\n8:");
        assert!(shown.starts_with(&start), "{shown}");
        assert!(shown.contains("\n\nb.rs:1:    let x") && shown.contains("b\nC:\\work\\src\\c.rs:\n1:"), "{shown}");
        assert!(shown.len() * 5 < text.len() * 4, "{} of {}", shown.len(), text.len());
        assert_eq!(printed(&shown), text);
    }

    #[test]
    fn context_and_its_marks_stay_with_the_hits() {
        // @param name: the file. @param n: the number of the first line.
        let block = |name: &str, n: usize| format!("{name}-{}-before\n{name}:{}:hit\n{name}-{}-\n", n, n + 1, n + 2);
        let mut text = String::new();
        for name in ["crates/one/src/lib.rs", "crates/two/src/lib.rs"] {
            text.push_str(&(0..40).map(|i| block(name, i * 10 + 5)).collect::<Vec<_>>().join("--\n"));
            text.push_str(if name.contains("one") { "--\n" } else { "" });
        }
        let shown = grouped(&text).unwrap();
        assert!(shown.starts_with(&format!("{NOTE}crates/one/src/lib.rs:\n5-before\n6:hit\n7-\n--\n15-before\n")), "{shown}");
        assert_eq!(shown.matches("crates/").count(), 2);
        assert_eq!(printed(&shown), text);
    }

    #[test]
    fn names_stand_under_their_folder() {
        let mut text = String::from("./src\n");
        for folder in ["./src/some/folder", "./src/another/folder"] {
            text.push_str(&format!("{folder}\n"));
            text.push_str(&(0..80).map(|i| format!("{folder}/file{i}{}\n", if i == 9 { "/" } else { ".rs" })).collect::<String>());
        }
        let shown = grouped(&text).unwrap();
        assert!(shown.starts_with(&format!("./src\n./src/some/folder\n{NOTE}./src/some/folder/\nfile0.rs\nfile1.rs\n")), "{shown}");
        assert!(shown.contains("\nfile9/\n") && shown.contains("\n\n./src/another/folder\n./src/another/folder/\nfile0.rs\n"), "{shown}");
        assert!(shown.len() * 2 < text.len(), "{} of {}", shown.len(), text.len());
        assert!(shown.ends_with("\nfile79.rs\n"), "{shown}");
    }

    #[test]
    fn everything_else_comes_as_it_is() {
        let short = found("src/deep/folder/a.rs", 20);
        let two: String = (0..200).map(|i| found(&format!("src/f{i}.rs"), 2)).collect();
        let log: String = (0..300).map(|i| format!("10.0.0.{}:8080: GET /a/b/{i}\n", i % 3)).collect();
        let clock: String = (0..300).map(|i| format!("2026-12-22 10:{:02}:07 did a/b\n", i % 60)).collect();
        let code = "fn a() {\n    let p = \"a/b/c\";\n}\n// see a/b/c.rs:12: there\n".repeat(100);
        let spaced: String = (0..300).map(|i| format!("a/folder/with a name {i}\n")).collect();
        let little = format!("{}{}", found("a.rs", 3), "text\n".repeat(1000));
        for text in [short, two, log, clock, code, spaced, little, String::new(), "x".repeat(9000), "/\n".repeat(3000)] {
            assert_eq!(grouped(&text), None, "{}", &text[..text.len().min(200)]);
        }
    }

    #[test]
    fn a_line_without_an_end_and_odd_letters_come_through() {
        let text = format!("{}src/é/ü.rs:9:…", found("src/é/ü.rs", 200));
        let shown = grouped(&text).unwrap();
        assert!(shown.ends_with("b\n9:…"), "{shown}");
        assert_eq!(printed(&shown), text);
    }
}
