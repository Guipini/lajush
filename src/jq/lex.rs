//! jq's words: what its grammar is written in.

use super::read;
use super::value::Val;

#[derive(Clone)]
pub(super) enum Word {
    /// An operator, a bracket or a keyword.
    Sign(&'static str),
    Name(String),
    Field(String),
    Variable(String),
    Literal(Val),
    Format(String),
    /// Around a string and its `\(...)`; its text stands between.
    Quote,
    Text(Val),
    Open,
    Close,
    Unquote,
    Invalid,
    End,
}

/// A word and where it starts.
pub(super) struct Token {
    pub(super) word: Word,
    pub(super) at: usize,
}

const KEYWORDS: [&str; 19] = [
    "as", "import", "include", "module", "def", "if", "then", "else", "elif", "and", "or", "end", "reduce", "foreach", "try", "catch",
    "label", "break", "$__loc__",
];

/// Longer signs before the ones that start them.
const SIGNS: [&str; 32] = [
    "?//", "//=", "!=", "==", "//", "|=", "+=", "-=", "*=", "/=", "%=", "<=", ">=", "..", ".", "?", "=", ";", ",", ":", "|", "+", "-", "*",
    "/", "%", "$", "<", ">", "[", "{", "(",
];

impl Word {
    /// The word as jq's syntax errors name it.
    pub(super) fn named(&self) -> String {
        match self {
            Word::Sign(sign) if sign.len() == 1 => format!("'{sign}'"),
            Word::Sign(sign) => (*sign).to_owned(),
            Word::Name(_) => "IDENT".to_owned(),
            Word::Field(_) => "FIELD".to_owned(),
            Word::Variable(_) => "BINDING".to_owned(),
            Word::Literal(_) => "LITERAL".to_owned(),
            Word::Format(_) => "FORMAT".to_owned(),
            Word::Quote => "QQSTRING_START".to_owned(),
            Word::Text(_) => "QQSTRING_TEXT".to_owned(),
            Word::Open => "QQSTRING_INTERP_START".to_owned(),
            Word::Close => "QQSTRING_INTERP_END".to_owned(),
            Word::Unquote => "QQSTRING_END".to_owned(),
            Word::Invalid => "INVALID_CHARACTER".to_owned(),
            Word::End => "end of file".to_owned(),
        }
    }

    /// @param sign: operator, bracket or keyword. @returns whether this is it.
    pub(super) fn is(&self, sign: &str) -> bool {
        matches!(self, Word::Sign(this) if *this == sign)
    }
}

/// @param text: a filter. @param at: where a name may start. @param spaces: whether `::` may part it. @returns its end.
fn name_end(text: &[u8], mut at: usize, spaces: bool) -> usize {
    let mut end = at;
    loop {
        if !matches!(text.get(at), Some(byte) if byte.is_ascii_alphabetic() || *byte == b'_') {
            return end;
        }
        while matches!(text.get(at), Some(byte) if byte.is_ascii_alphanumeric() || *byte == b'_') {
            at += 1;
        }
        end = at;
        if !spaces || !text[at..].starts_with(b"::") {
            return end;
        }
        at += 2;
    }
}

/// @param text: a filter. @param at: where space may stand. @returns its end; a return is space only before a new line.
fn space_end(text: &[u8], mut at: usize) -> usize {
    loop {
        match text[at..] {
            [b' ' | b'\n' | b'\t', ..] => at += 1,
            [b'\r', b'\n', ..] => at += 2,
            _ => return at,
        }
    }
}

/// @param text: a filter. @param at: where a comment starts. @returns the end of its line, or of the last line that a backslash adds.
fn comment_end(text: &[u8], mut at: usize) -> usize {
    while let Some(far) = memchr::memchr(b'\n', &text[at..]) {
        let line = &text[at..at + far];
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        at += far;
        if line.iter().rev().take_while(|byte| **byte == b'\\').count() % 2 == 0 {
            return at;
        }
        at += 1;
    }
    text.len()
}

/// @param text: a filter. @param at: where digits may stand. @returns their end.
fn digits_end(text: &[u8], mut at: usize) -> usize {
    while matches!(text.get(at), Some(byte) if byte.is_ascii_digit()) {
        at += 1;
    }
    at
}

/// @param text: a filter. @param at: where a number may start. @returns its end, `at` if there is none.
fn number_end(text: &[u8], at: usize) -> usize {
    let whole = digits_end(text, at);
    let mut end = whole;
    if text.get(whole) == Some(&b'.') {
        end = digits_end(text, whole + 1);
        if whole == at && end == whole + 1 {
            return at;
        }
    }
    if end > at && matches!(text.get(end), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(text.get(end + 1), Some(b'+' | b'-')));
        let last = digits_end(text, end + 1 + sign);
        if last > end + 1 + sign {
            end = last;
        }
    }
    end
}

/// @param text: a filter. @param at: a backslash in a string. @returns the end of the escapes there.
fn escapes_end(text: &[u8], mut at: usize) -> usize {
    while text.get(at) == Some(&b'\\') {
        match text.get(at + 1) {
            None | Some(b'(') => break,
            Some(b'u') => {
                let from = at + 2;
                at = from;
                while at < from + 4 && matches!(text.get(at), Some(byte) if byte.is_ascii_alphanumeric()) {
                    at += 1;
                }
            }
            Some(_) => {
                at += 2;
                while matches!(text.get(at), Some(byte) if byte & 0xC0 == 0x80) {
                    at += 1;
                }
            }
        }
    }
    at
}

/// @param filter: a filter. @returns its words, and jq's message for each broken literal with its place.
/// An error at the end has the place of the piece before it, space or not.
pub(super) fn words(filter: &str) -> (Vec<Token>, Vec<(usize, String)>) {
    let text = filter.as_bytes();
    let mut tokens = Vec::new();
    let mut broken = Vec::new();
    let mut open: Vec<u8> = Vec::new();
    let mut at = 0;
    let mut last = 0;
    while let Some(&byte) = text.get(at) {
        let from = at;
        last = from;
        if open.last() == Some(&b'"') {
            let word = match byte {
                b'"' => {
                    open.pop();
                    at += 1;
                    Word::Unquote
                }
                b'\\' if text.get(at + 1) == Some(&b'(') => {
                    open.push(b'\\');
                    at += 2;
                    Word::Open
                }
                b'\\' => {
                    at = escapes_end(text, at);
                    if at == from {
                        at = text.len();
                        Word::Invalid
                    } else {
                        let quoted = format!("\"{}\"", &filter[from..at]);
                        let read = read::single(quoted.as_bytes());
                        Word::Text(read.unwrap_or_else(|error| {
                            broken.push((from, format!("{error} (while parsing '{quoted}')")));
                            Val::Null
                        }))
                    }
                }
                _ => {
                    at += memchr::memchr2(b'"', b'\\', &text[at..]).unwrap_or(text.len() - at);
                    Word::Text(Val::from(&filter[from..at]))
                }
            };
            tokens.push(Token { word, at: from });
            continue;
        }
        let number = number_end(text, at);
        let word = match byte {
            b' ' | b'\n' | b'\t' | b'\r' if space_end(text, at) > at => {
                at = space_end(text, at);
                continue;
            }
            b'#' => {
                at = comment_end(text, at);
                continue;
            }
            b'"' => {
                open.push(b'"');
                at += 1;
                Word::Quote
            }
            b')' | b']' | b'}' => {
                at += 1;
                match (byte, open.pop()) {
                    (b')', Some(b'(')) => Word::Sign(")"),
                    (b']', Some(b'[')) => Word::Sign("]"),
                    (b'}', Some(b'{')) => Word::Sign("}"),
                    (b')', Some(b'\\')) => Word::Close,
                    (_, other) => {
                        open.extend(other);
                        Word::Invalid
                    }
                }
            }
            _ if number > at => {
                at = number;
                Word::Literal(read::number(&text[from..at]).unwrap_or_default())
            }
            b'.' if name_end(text, at + 1, false) > at + 1 => {
                at = name_end(text, at + 1, false);
                Word::Field(filter[from + 1..at].to_owned())
            }
            b'@' | b'$' | b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let start = at + usize::from(byte == b'@' || byte == b'$');
                let end = if byte == b'@' {
                    start + text[start..].iter().take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'_').count()
                } else {
                    name_end(text, start, true)
                };
                at = end.max(from + 1);
                let name = &filter[start..at.max(start)];
                match (KEYWORDS.iter().find(|keyword| **keyword == &filter[from..at]), byte) {
                    (Some(keyword), _) => Word::Sign(keyword),
                    (None, b'@') if name.is_empty() => Word::Invalid,
                    (None, b'@') => Word::Format(name.to_owned()),
                    (None, b'$') if name.is_empty() => Word::Sign("$"),
                    (None, b'$') => Word::Variable(name.to_owned()),
                    (None, _) => Word::Name(name.to_owned()),
                }
            }
            _ => match SIGNS.iter().find(|sign| text[at..].starts_with(sign.as_bytes())) {
                Some(sign) => {
                    at += sign.len();
                    if matches!(byte, b'(' | b'[' | b'{') {
                        open.push(byte);
                    }
                    Word::Sign(sign)
                }
                None => {
                    at += 1;
                    while !filter.is_char_boundary(at) {
                        at += 1;
                    }
                    Word::Invalid
                }
            },
        };
        tokens.push(Token { word, at: from });
    }
    tokens.push(Token { word: Word::End, at: last });
    (tokens, broken)
}
