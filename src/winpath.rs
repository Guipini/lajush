//! Windows paths written the Windows way, run by a bash engine.
//!
//! In bash an unquoted `\` escapes the next character, so `cat C:\dir\f.txt`
//! would read `C:dirf.txt`. On Windows lajush knows a backslash before a path
//! character is a separator, and rewrites the command so bash keeps it.
//! Only the command string is rewritten, not script files the command runs.

//!
//! A word is a Windows path if it starts with a drive (`C:\`, also after `=`)
//! or a UNC `\\server`, or has a lone `\` before a letter, digit, `_`, `.` or
//! `@` (`sub\f.txt`, `.\run.cmd`, `dir\..\x`, `node_modules\@types`). A `\`
//! at the start of the word, or right after its first `=`, does not count:
//! `\echo` and `\builtin` skip aliases and `x=\a` assigns `a`. In such
//! a word every lone backslash is a separator and is doubled, except before
//! whitespace inside the word or a shell operator (`| & ; ( ) < >`), which
//! keep their bash meaning; before `$` it becomes a separator plus a literal
//! `$` (`C:\$Recycle.Bin`). Words that are not paths keep bash meaning
//! (`find -name \*.txt`, `echo \$HOME`).
//!
//! Inside `$( … )`, quoted or not, the inner command is treated the same
//! way, so `echo "$(cat sub\f.txt)"` works; the rest of that word stays as
//! written. A `$( … )` inside an unquoted heredoc body is not rewritten.
//!
//! Left alone: quoted words (apart from their `$( … )`), already escaped
//! `\\`, comments, heredoc bodies and other multi-line words, regex operands
//! of `=~`, `case` patterns, and words containing `${`, `$'`, `$"` or a
//! backtick.
//!
//! Deliberate differences from bash: unquoted `echo a\nb` prints `a\nb`,
//! `sed s/\./x/` receives `\.`, and `echo {a,b}\c` prints `a\c b\c`. Known
//! limits: a path inside backticks is not rewritten (they remove one more
//! level of backslashes); nor is one in a `$( … )` that spans lines;
//! `xcopy C:\a\ C:\b\` reads as one argument (`\ ` is an escaped space); a
//! bare `\\server`, `\Windows` or `--root=\Windows` keeps bash meaning;
//! `[[ $f == *\.txt ]]` patterns are rewritten like paths.

use brush_parser::Token;
use brush_parser::word::{WordPiece, WordPieceWithSource};
use std::borrow::Cow;

/// Returns `command` with the backslashes of unquoted Windows paths escaped
/// for bash, so they reach programs unchanged. On other platforms, or when
/// nothing needs changing, returns `command` as it is.
pub fn normalize(command: &str) -> Cow<'_, str> {
    if !cfg!(windows) || !command.contains('\\') {
        return Cow::Borrowed(command);
    }
    match rewrite(command) {
        Some(rewritten) => Cow::Owned(rewritten),
        None => Cow::Borrowed(command),
    }
}

/// Rewrites the Windows-path words of `command`; `None` if none changed or it
/// does not tokenize.
fn rewrite(command: &str) -> Option<String> {
    let tokens = brush_parser::tokenize_str(command).ok()?;
    let mut out = String::new();
    let mut copied_to = 0;
    let mut after_regex_operator = false;
    let mut case_state = CaseState::Outside;
    for token in tokens {
        let (text, span) = match token {
            Token::Operator(op, _) => {
                case_state = case_state.after_operator(&op);
                continue;
            }
            Token::Word(text, span) => (text, span),
        };
        // Regex operands (`[[ x =~ a\.b ]]`) and case patterns keep bash meaning.
        let pattern_word = std::mem::replace(&mut after_regex_operator, text == "=~") || case_state == CaseState::Patterns;
        case_state = case_state.after_word(&text);
        if pattern_word {
            continue;
        }
        let range = span.start.byte_offset..span.end.byte_offset;
        // Only splice where the span really holds the word's text.
        if command.get(range.clone()) != Some(text.as_str()) {
            continue;
        }
        if let Some(rewritten) = rewrite_word(&text) {
            out.push_str(&command[copied_to..range.start]);
            out.push_str(&rewritten);
            copied_to = range.end;
        }
    }
    if copied_to == 0 {
        return None;
    }
    out.push_str(&command[copied_to..]);
    Some(out)
}

/// Where the scan is inside a `case … esac`, to leave its patterns alone.
#[derive(Clone, Copy, PartialEq)]
enum CaseState {
    Outside,
    /// Right after `case`: the next word is the subject.
    Subject,
    /// After the subject: only `in` continues the `case`.
    AwaitIn,
    /// Pattern words, up to `)`.
    Patterns,
    /// Commands of one branch, up to `;;`.
    Body,
}

impl CaseState {
    fn after_word(self, word: &str) -> Self {
        match (self, word) {
            (Self::Outside, "case") => Self::Subject,
            (Self::Subject, _) => Self::AwaitIn,
            (Self::AwaitIn, "in") => Self::Patterns,
            (Self::AwaitIn, _) => Self::Outside,
            (Self::Patterns | Self::Body, "esac") => Self::Outside,
            (state, _) => state,
        }
    }

    fn after_operator(self, op: &str) -> Self {
        match (self, op) {
            (Self::Patterns, ")") => Self::Body,
            (Self::Body, ";;" | ";&" | ";;&") => Self::Patterns,
            (state, _) => state,
        }
    }
}

/// A character that, after a lone backslash, shows the word is a path.
fn starts_path_component(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '.' | '@')
}

/// Rewrites one unquoted word if it is a Windows path; `None` otherwise. @param word: the word as written.
fn rewrite_word(word: &str) -> Option<String> {
    // Heredoc bodies (and multi-line words) stay exactly as written.
    if word.contains('\n') {
        return None;
    }
    if word.contains("$(") {
        return rewrite_substitutions(word);
    }
    let expansion = ["${", "$'", "$\""].iter().any(|e| word.contains(e));
    if expansion || word.contains(['\'', '"', '`', '\n']) {
        return None;
    }
    // `\\server\share…`; a bare `\\r` or `\\n` is an escaped backslash in bash.
    let unc = word.strip_prefix(r"\\").filter(|rest| rest.starts_with(|c: char| c.is_ascii_alphanumeric()) && has_path_separator(rest));
    let body = unc.unwrap_or(word);
    if unc.is_none() && !has_drive_prefix(body) && !has_path_separator(body) {
        return None;
    }
    let mut out = String::with_capacity(word.len() + 8);
    if unc.is_some() {
        out.push_str(r"\\\\");
    }
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            // Already escaped for bash: keep the pair.
            Some('\\') => {
                chars.next();
                out.push_str(r"\\");
            }
            // A trailing `\ ` (as in `cd C:\dir\ && …`) is a separator, then the space.
            Some(' ') if chars.clone().nth(1).is_none() => out.push_str(r"\\"),
            // `\ ` inside the word and shell operators keep their bash meaning.
            Some(n @ (' ' | '\t' | '|' | '&' | ';' | '(' | ')' | '<' | '>')) => {
                chars.next();
                out.push('\\');
                out.push(n);
            }
            // A separator before a literal `$`, as in `C:\$Recycle.Bin`.
            Some('$') => out.push_str(r"\\\"),
            // Before anything else, or at the end, it is a separator.
            _ => out.push_str(r"\\"),
        }
    }
    Some(out)
}

/// Rewrites the Windows paths inside each `$( … )` of `word`, quoted or not,
/// leaving the rest of the word as written; `None` if nothing changed.
/// The inner command gets the same treatment as a whole command, so nested
/// substitutions are handled too.
fn rewrite_substitutions(word: &str) -> Option<String> {
    let pieces = brush_parser::word::parse(word, &brush_parser::ParserOptions::default()).ok()?;
    let mut substitutions = Vec::new();
    collect_substitutions(&pieces, &mut substitutions);
    let mut out = String::new();
    let mut copied_to = 0;
    for (start, end, inner) in substitutions {
        if end < start + 3 || word.get(start..start + 2) != Some("$(") {
            continue;
        }
        let inner_range = start + 2..end - 1;
        // Only splice where the offsets really hold the inner text.
        if word.get(inner_range.clone()) != Some(inner) {
            continue;
        }
        if let Cow::Owned(rewritten) = normalize(inner) {
            out.push_str(&word[copied_to..inner_range.start]);
            out.push_str(&rewritten);
            copied_to = inner_range.end;
        }
    }
    if copied_to == 0 {
        return None;
    }
    out.push_str(&word[copied_to..]);
    Some(out)
}

/// The byte range and inner text of every `$( … )` among `pieces`, also
/// inside double quotes.
fn collect_substitutions<'a>(pieces: &'a [WordPieceWithSource], found: &mut Vec<(usize, usize, &'a str)>) {
    for p in pieces {
        match &p.piece {
            WordPiece::CommandSubstitution(inner) => found.push((p.start_index, p.end_index, inner)),
            WordPiece::DoubleQuotedSequence(inner) | WordPiece::GettextDoubleQuotedSequence(inner) => {
                collect_substitutions(inner, found);
            }
            _ => {}
        }
    }
}

/// True if `word`, or its part after the first `=`, starts with a drive such
/// as `C:\` (but not the already escaped `C:\\`).
fn has_drive_prefix(word: &str) -> bool {
    let is_drive = |s: &str| {
        let b = s.as_bytes();
        b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' && b.get(3) != Some(&b'\\')
    };
    is_drive(word) || word.split_once('=').is_some_and(|(_, value)| is_drive(value))
}

/// True if `word` has a lone backslash that starts a path component.
///
/// A backslash at the very start, or right after the first `=`, does not
/// count: `\echo`, `\builtin` and `\ls` are bash's way to skip aliases, and
/// `x=\a` assigns `a`. `\Windows\System32` still has one.
fn has_path_separator(word: &str) -> bool {
    let mut chars = word.chars().peekable();
    let mut first = true;
    let mut seen_equals = false;
    while let Some(c) = chars.next() {
        let at_start = std::mem::replace(&mut first, false);
        if c == '=' && !seen_equals {
            seen_equals = true;
            first = true;
        }
        if c == '\\' {
            if at_start {
                chars.next();
                continue;
            }
            match chars.next() {
                Some(n) if starts_path_component(n) => return true,
                _ => {} // `\\` pair or another escape: skip both characters
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::normalize;
    use std::borrow::Cow;

    fn n(cmd: &str) -> String {
        normalize(cmd).into_owned()
    }

    // Windows only: elsewhere a backslash is bash's.
    #[cfg(windows)]
    #[test]
    fn windows_paths_keep_their_backslashes() {
        for (input, expected) in [
            (r"cat C:\a\b.txt", r"cat C:\\a\\b.txt"),
            (r"cat sub\f.txt", r"cat sub\\f.txt"),
            (r"cmd /c .\build.cmd", r"cmd /c .\\build.cmd"),
            (r"cat dir\..\x", r"cat dir\\..\\x"),
            (r"cat \\srv\share\f", r"cat \\\\srv\\share\\f"),
            (r"cmd --file=C:\x", r"cmd --file=C:\\x"),
            (r"echo hi >C:\x", r"echo hi >C:\\x"),
            (r"ls C:\dir\*.txt", r"ls C:\\dir\\*.txt"),
            (r"cd C:\dir\ && cat f", r"cd C:\\dir\\ && cat f"),
            (r"cat C:\Program\ Files\x", r"cat C:\\Program\ Files\\x"),
            (r"cat C:\a C:\b", r"cat C:\\a C:\\b"),
            (r"cat node_modules\@types\x.d.ts", r"cat node_modules\\@types\\x.d.ts"),
            (r"cat C:\a\-old C:\a\#x C:\a\~x", r"cat C:\\a\\-old C:\\a\\#x C:\\a\\~x"),
            (r"cat C:\données\été.txt", r"cat C:\\données\\été.txt"),
            (r"cat src\été.txt", r"cat src\\été.txt"),
            (r"cat $HOME\sub\f.txt", r"cat $HOME\\sub\\f.txt"),
            (r"dir C:\$Recycle.Bin", r"dir C:\\\$Recycle.Bin"),
            (r"cat C:\a\(x", r"cat C:\\a\(x"),
            (r"(cat C:\x)", r"(cat C:\\x)"),
            (r"cd C:\", r"cd C:\"),
            (r"cd C:\ && pwd", r"cd C:\\ && pwd"),
            (r"ls C:\-x C:\@x", r"ls C:\\-x C:\\@x"),
            (r"dir \Windows\System32", r"dir \\Windows\\System32"),
            (r"echo $(cat sub\f.txt)", r"echo $(cat sub\\f.txt)"),
            (r#"echo "$(cat sub\f.txt)""#, r#"echo "$(cat sub\\f.txt)""#),
            (r#"echo "got: $(cat é\f.txt) ok""#, r#"echo "got: $(cat é\\f.txt) ok""#),
            (r"x=$(cat sub\f.txt); echo $x", r"x=$(cat sub\\f.txt); echo $x"),
            (r"echo $(echo $(cat sub\f.txt))", r"echo $(echo $(cat sub\\f.txt))"),
            (r"echo a$(cat C:\x)b", r"echo a$(cat C:\\x)b"),
            (r"echo $((1+2)) sub\f.txt", r"echo $((1+2)) sub\\f.txt"),
        ] {
            assert_eq!(n(input), expected, "{input}");
        }
    }

    // Windows only: elsewhere a backslash is bash's.
    #[cfg(windows)]
    #[test]
    fn rewrite_uses_byte_offsets_across_non_ascii_and_lines() {
        assert_eq!(n(r"é cat C:\a\b"), r"é cat C:\\a\\b");
        assert_eq!(n("echo ok\ncat C:\\a\\b"), "echo ok\ncat C:\\\\a\\\\b");
        assert_eq!(n("cat a \\\n  sub\\f.txt"), "cat a \\\n  sub\\\\f.txt");
    }

    // Windows only: elsewhere a backslash is bash's.
    #[cfg(windows)]
    #[test]
    fn in_only_starts_case_patterns_right_after_the_subject() {
        assert_eq!(n(r"grep -rn case src; for f in C:\a\x; do cat $f; done"), r"grep -rn case src; for f in C:\\a\\x; do cat $f; done");
    }

    #[test]
    fn bash_escapes_and_quoted_or_escaped_words_are_unchanged() {
        for cmd in [
            r"cat 'C:\a'",
            r#"cat "C:\a""#,
            r"cat C:/a/b",
            r"echo a\ b",
            r"cat C:\\dir\\f.txt",
            r"cat \\\\srv\\share",
            r"echo hi # see C:\x",
            "cat <<EOF\nsee C:\\x here\nEOF",
            r"echo $'C:\x41'",
            r"cat 'C:\x",
            r"find . -name \*.txt",
            r"grep a\|b f",
            r"echo \$HOME",
            r"echo '$(cat sub\f.txt)'",
            r#"echo "$(printf 'a\nb')""#,
            r"echo $(\echo hi)",
            r"echo $(grep a\|b f)",
            "cat > s.sh <<'EOF'\necho $(cat sub\\f.txt)\nEOF",
            r"echo `cat sub\f.txt`",
            r#"echo "\$(cat sub\f.txt)""#,
            "git commit -m \"$(cat <<'EOF'\nFix sub\\f.txt\nEOF\n)\"",
            r"[[ a.b =~ a\.b ]] && echo yes",
            r"case a.b in a\.b) echo yes;; x\y|C:\z) echo 2;; esac",
            r"echo ${x//\//_}",
            r"echo `cat a\b`",
            r"echo \#hash",
            r"echo a\",
            r"tr -d \\r",
            r"awk -F \\t '{print $1}' f",
            r"cut -d \\t -f1 f",
            r"echo -e \\n",
            r"echo -e \\nfoo\\nbar",
            r"net view \\server",
            r"grep -rn case src; for f in a b; do echo $f; done",
            r"\echo hi",
            r"x=\a; echo $x",
            r"\builtin printf .",
            r"echo ok; \ls -la",
            r#"\builtin printf . >> "$M" && IFS= \builtin read -r -d '' x || { \builtin echo no; \builtin exit 126; }; eval "\builtin unset -v x; $y""#,
            "cat <<\\EOF\nbody\nEOF",
        ] {
            assert_eq!(n(cmd), cmd, "{cmd}");
        }
    }

    #[test]
    fn commands_without_backslashes_are_not_copied() {
        assert!(matches!(normalize("ls -la && echo done"), Cow::Borrowed(_)));
    }
}
