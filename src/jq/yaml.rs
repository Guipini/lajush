//! YAML in and out of jq's values, for `yq`. It is read as kislyuk's yq does: YAML 1.2 with the merge keys of 1.1.

use std::collections::HashMap;

use yaml_rust2::Event;
use yaml_rust2::parser::{Parser, Tag};
use yaml_rust2::scanner::{Marker, TScalarStyle};

use super::read::number;
use super::stack::roomy;
use super::value::{Map, Str, Val};
use super::write;

/// How deep collections may stand in one another, as in JSON.
const DEEPEST: usize = 10_000;
/// How much longer than its text a document may become through aliases, as in yq.
const EXPANSION: usize = 1024;
/// The longest key that YAML reads without a `?` before it.
const LONGEST: usize = 1024;

/// What the tags of YAML itself start with.
const OWN: &str = "tag:yaml.org,2002:";

/// A key whose value is still to come.
enum Key {
    Text(Str),
    /// `<<`: the pairs of the value belong to the mapping that has it.
    Merge,
}

enum Items {
    List(Vec<Val>),
    /// The pairs it has, those it gets from others, and the key at hand.
    Pairs(Map, Map, Option<Key>),
}

/// A collection that is being read.
struct Open {
    items: Items,
    anchor: usize,
    size: usize,
}

/// Puts the values of one text together.
#[derive(Default)]
struct Reader {
    open: Vec<Open>,
    /// What the anchors of the document stand for, and how large that is.
    anchors: HashMap<usize, (Val, usize)>,
    documents: Vec<Val>,
    /// The largest size a value may have.
    most: usize,
}

/// @param text: YAML. @returns its documents, up to an error if there is one.
pub(super) fn read(text: &str) -> (Vec<Val>, Option<String>) {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let mut parser = Parser::new_from_str(text);
    let mut reader = Reader { most: text.len().saturating_mul(EXPANSION), ..Reader::default() };
    loop {
        let error = match parser.next_token() {
            Ok((Event::StreamEnd, _)) => return (reader.documents, None),
            Ok((event, mark)) => match reader.take(event) {
                Ok(()) => continue,
                Err(what) => located(&what, &mark),
            },
            Err(error) => error.to_string(),
        };
        return (reader.documents, Some(error));
    }
}

/// @param what: an error. @param mark: where it is. @returns its message, in the words of the parser.
fn located(what: &str, mark: &Marker) -> String {
    format!("{what} at byte {} line {} column {}", mark.index(), mark.line(), mark.col() + 1)
}

impl Reader {
    /// @param event: what comes next in the text.
    fn take(&mut self, event: Event) -> Result<(), String> {
        match event {
            Event::DocumentStart => self.anchors.clear(),
            Event::SequenceStart(anchor, _) => return self.start(Items::List(Vec::new()), anchor),
            Event::MappingStart(anchor, _) => return self.start(Items::Pairs(Map::default(), Map::default(), None), anchor),
            Event::Scalar(text, style, anchor, tag) => {
                let plain = style == TScalarStyle::Plain;
                let merge = plain && tag.is_none() && text == "<<";
                let size = text.len() + 1;
                let value = scalar(text, plain, tag.as_ref())?;
                return self.place(value, size, anchor, merge);
            }
            Event::Alias(anchor) => {
                let (value, size) = self.anchors.get(&anchor).cloned().ok_or("found an alias to what it stands in")?;
                return self.place(value, size, 0, false);
            }
            Event::SequenceEnd | Event::MappingEnd => {
                let Some(open) = self.open.pop() else { return Ok(()) };
                let value = match open.items {
                    Items::List(items) => Val::from(items),
                    Items::Pairs(own, merged, _) => {
                        let mut all = merged;
                        if all.is_empty() {
                            all = own;
                        } else {
                            add(&mut all, &own);
                        }
                        Val::from(all)
                    }
                };
                return self.place(value, open.size, open.anchor, false);
            }
            _ => {}
        }
        Ok(())
    }

    /// @param items: a collection without any yet. @param anchor: its anchor, or 0.
    fn start(&mut self, items: Items, anchor: usize) -> Result<(), String> {
        if self.open.len() == DEEPEST {
            return Err("exceeds the depth limit".to_owned());
        }
        self.open.push(Open { items, anchor, size: 1 });
        Ok(())
    }

    /// @param value: a value that has been read. @param size: how large it is. @param anchor: its anchor, or 0. @param merge: whether it is `<<`.
    fn place(&mut self, value: Val, size: usize, anchor: usize, merge: bool) -> Result<(), String> {
        if anchor > 0 {
            self.anchors.insert(anchor, (value.clone(), size));
        }
        let Some(open) = self.open.last_mut() else {
            self.documents.push(value);
            return Ok(());
        };
        open.size = open.size.saturating_add(size);
        if open.size > self.most {
            return Err("detected unsafe YAML entity expansion".to_owned());
        }
        match &mut open.items {
            Items::List(items) => items.push(value),
            Items::Pairs(own, merged, key) => match key.take() {
                None if merge => *key = Some(Key::Merge),
                None => *key = Some(Key::Text(key_text(&value)?)),
                Some(Key::Text(name)) => own.insert(name, value),
                Some(Key::Merge) => merge_into(merged, &value)?,
            },
        }
        Ok(())
    }
}

/// @param to: gets the pairs. @param from: has them.
fn add(to: &mut Map, from: &Map) {
    for (key, value) in from.iter() {
        to.insert(key.clone(), value.clone());
    }
}

/// @param merged: what a mapping gets from others. @param value: what stands behind `<<`; of several mappings, the first one with a key counts.
fn merge_into(merged: &mut Map, value: &Val) -> Result<(), String> {
    let one = std::slice::from_ref(value);
    let sources = if let Val::Arr(sources) = value { sources.as_slice() } else { one };
    for source in sources.iter().rev() {
        let Val::Obj(pairs) = source else {
            return Err(format!("expected a mapping or list of mappings for merging, but found {}", source.kind()));
        };
        add(merged, pairs);
    }
    Ok(())
}

/// @param key: a key of a mapping. @returns it as the string an object needs.
fn key_text(key: &Val) -> Result<Str, String> {
    match key {
        Val::Str(text) => Ok(text.clone()),
        Val::Arr(_) | Val::Obj(_) => Err(format!("found an unhashable key, an {}", key.kind())),
        other => Ok(Str::from(other.json())),
    }
}

/// @param text: a scalar. @param plain: whether it stands without quotes. @param tag: its tag. @returns its value.
fn scalar(text: String, plain: bool, tag: Option<&Tag>) -> Result<Val, String> {
    let Some(tag) = tag else {
        return Ok(if plain { resolved(text) } else { Val::from(text) });
    };
    let name = format!("{}{}", tag.handle, tag.suffix);
    let value = match name.strip_prefix(OWN) {
        Some("null") => Some(Val::Null),
        Some("bool") => match text.to_ascii_lowercase().as_str() {
            "yes" | "true" | "on" => Some(Val::Bool(true)),
            "no" | "false" | "off" => Some(Val::Bool(false)),
            _ => None,
        },
        Some(kind @ ("int" | "float")) => match resolved(text.replace('_', "")) {
            value @ (Val::Num(_) | Val::Literal(_)) if kind == "float" || value.number().is_some_and(|number| number.fract() == 0.0) => {
                Some(value)
            }
            _ => None,
        },
        _ => return Ok(Val::from(text)),
    };
    value.ok_or_else(|| format!("{text:?} does not fit its tag {name}"))
}

/// @param text: a scalar without quotes and tag. @returns the value it means in YAML 1.2.
fn resolved(text: String) -> Val {
    let unsigned = text.strip_prefix(['-', '+']).unwrap_or(&text);
    let read = match text.as_str() {
        "" | "~" | "null" | "Null" | "NULL" => Some(Val::Null),
        "true" | "True" | "TRUE" => Some(Val::Bool(true)),
        "false" | "False" | "FALSE" => Some(Val::Bool(false)),
        ".nan" | ".NaN" | ".NAN" => Some(Val::Num(f64::NAN)),
        _ if matches!(unsigned, ".inf" | ".Inf" | ".INF") => {
            Some(Val::Num(if text.starts_with('-') { f64::NEG_INFINITY } else { f64::INFINITY }))
        }
        _ if unsigned.starts_with(|first: char| first.is_ascii_digit() || first == '.') => number(text.as_bytes()).or_else(|| radix(&text)),
        _ => None,
    };
    read.unwrap_or_else(|| Val::from(text))
}

/// @param text: a scalar. @returns the number in it if it is one of hexadecimal or octal digits.
fn radix(text: &str) -> Option<Val> {
    let (digits, base) = match (text.strip_prefix("0x"), text.strip_prefix("0o")) {
        (Some(digits), _) => (digits, 16),
        (_, Some(digits)) => (digits, 8),
        _ => return None,
    };
    if digits.is_empty() || !digits.chars().all(|digit| digit.is_digit(base)) {
        return None;
    }
    let exact = u128::from_str_radix(digits, base).ok().and_then(|exact| number(exact.to_string().as_bytes()));
    exact.or_else(|| {
        let mut rough = 0.0;
        for digit in digits.chars() {
            rough = rough * f64::from(base) + f64::from(digit.to_digit(base).unwrap_or(0));
        }
        Some(Val::Num(rough))
    })
}

/// Writes a document.
struct Writer {
    out: String,
    sort_keys: bool,
}

/// @param of: a value. @param sort_keys: `-S`.
/// @returns it as a YAML document with a newline at its end, or `None` if it nests too deep.
pub(super) fn write(of: &Val, sort_keys: bool) -> Option<String> {
    let mut writer = Writer { out: String::new(), sort_keys };
    if holds(of) {
        writer.collection(of, 0)?
    } else {
        writer.leaf(of)
    }
    writer.out.push('\n');
    Some(writer.out)
}

/// @param of: a value. @returns whether it is a collection with something in it.
fn holds(of: &Val) -> bool {
    match of {
        Val::Arr(items) => !items.is_empty(),
        Val::Obj(map) => !map.is_empty(),
        _ => false,
    }
}

impl Writer {
    /// @param level: how deep the next line stands.
    fn line(&mut self, level: usize) {
        self.out.push('\n');
        self.out.extend(std::iter::repeat_n("  ", level));
    }

    /// @param of: what stands behind a dash or a colon. @param compact: whether a collection starts on the same line. @param level: how deep the line stands.
    fn behind(&mut self, of: &Val, compact: bool, level: usize) -> Option<()> {
        if !holds(of) {
            self.out.push(' ');
            self.leaf(of);
            return Some(());
        }
        if compact {
            self.out.push(' ');
        } else {
            self.line(level + 1);
        }
        roomy(|| self.collection(of, level + 1))?
    }

    /// @param of: a collection that is not empty. @param level: how deep its lines stand.
    fn collection(&mut self, of: &Val, level: usize) -> Option<()> {
        match of {
            Val::Arr(items) => {
                for (place, item) in items.iter().enumerate() {
                    if place > 0 {
                        self.line(level);
                    }
                    self.out.push('-');
                    self.behind(item, true, level)?;
                }
            }
            Val::Obj(map) => {
                let pairs = if self.sort_keys { map.sorted() } else { map.iter().collect() };
                for (place, (key, value)) in pairs.into_iter().enumerate() {
                    if place > 0 {
                        self.line(level);
                    }
                    let long = key.as_str().len() > LONGEST;
                    if long {
                        self.out.push_str("? ");
                    }
                    self.text(key.as_str());
                    if long {
                        self.line(level);
                    }
                    self.out.push(':');
                    self.behind(value, false, level)?;
                }
            }
            leaf => self.leaf(leaf),
        }
        Some(())
    }

    /// @param of: a value that is no collection, or an empty one.
    fn leaf(&mut self, of: &Val) {
        match of {
            Val::Str(text) => self.text(text.as_str()),
            other => self.out.push_str(&other.json()),
        }
    }

    /// @param text: a string to write, in quotes if it needs them.
    fn text(&mut self, text: &str) {
        if !quoted(text) {
            self.out.push_str(text);
            return;
        }
        let ascii = text.contains(|one: char| one > '\u{1F}' && unseen(one));
        let mut out = Vec::new();
        write::json(&mut out, &write::Layout { ascii, ..write::Layout::default() }, &Val::from(text));
        self.out.push_str(&String::from_utf8_lossy(&out));
    }
}

/// @param one: a character. @returns whether it does not print, or ends a line in YAML 1.1.
fn unseen(one: char) -> bool {
    one.is_control() || matches!(one, '\u{2028}' | '\u{2029}' | '\u{FEFF}')
}

/// @param text: a string. @returns whether YAML, 1.1 or 1.2, would read something else without quotes.
fn quoted(text: &str) -> bool {
    const FIRST: [char; 12] = ['&', '*', '?', '|', '-', '<', '>', '=', '!', '%', '@', '.'];
    const INSIDE: [char; 11] = [':', '{', '}', '[', ']', ',', '#', '`', '"', '\'', '\\'];
    /// What else YAML 1.1 takes for a boolean.
    const WORDS: [&str; 6] = ["y", "n", "yes", "no", "on", "off"];
    // @param one: a character.
    let special = |one: char| INSIDE.contains(&one) || unseen(one);
    let digits = text.strip_prefix('+').unwrap_or(text);
    text.starts_with(FIRST)
        || text.starts_with(' ')
        || text.ends_with(' ')
        || text.contains(special)
        || !matches!(resolved(text.to_owned()), Val::Str(_))
        || WORDS.iter().any(|word| text.eq_ignore_ascii_case(word))
        || (digits.starts_with(|first: char| first.is_ascii_digit()) && old_number(digits))
}

/// @param digits: a string that starts with a digit. @returns whether YAML 1.1 takes it for a number or a date.
fn old_number(digits: &str) -> bool {
    let bytes = digits.as_bytes();
    let date = bytes.len() > 9 && bytes[4] == b'-' && bytes[7] == b'-' && bytes[..4].iter().all(u8::is_ascii_digit);
    let plain = digits.replace('_', "");
    let binary = plain.strip_prefix("0b").is_some_and(|rest| rest.bytes().all(|digit| matches!(digit, b'0' | b'1')));
    date || binary || plain.starts_with("0x") || number(plain.as_bytes()).is_some()
}

#[cfg(test)]
mod tests {
    use super::super::stack::enter;
    use super::{Val, read, write};

    /// @param text: YAML. @returns its documents as JSON, and the error if there is one.
    fn json(text: &str) -> (Vec<String>, Option<String>) {
        let (documents, error) = read(text);
        (documents.iter().map(Val::json).collect(), error)
    }

    #[test]
    fn values_go_through_yaml_and_back() {
        let (docs, error) = read("a: 1\nb: [x, 2.5]\nc: ~\n");
        assert_eq!((docs.len(), error), (1, None));
        assert_eq!(write(&docs[0], false).unwrap(), "a: 1\nb:\n  - x\n  - 2.5\nc: null\n");
    }

    /// kislyuk's yq 3 gives the same values.
    #[test]
    fn merge_keys_give_their_pairs() {
        for (text, want) in [
            ("a: &x\n  k: 1\n  j: 2\nb:\n  <<: *x\n  k: 3\n", r#"{"a":{"k":1,"j":2},"b":{"k":3,"j":2}}"#),
            ("b:\n  k: 3\n  <<: {a: 1, k: 2}\n  z: 1\n", r#"{"b":{"a":1,"k":3,"z":1}}"#),
            ("x: {<<: [{a: 1, b: 2}, {a: 3, c: 4}], d: 5}\n", r#"{"x":{"a":1,"c":4,"b":2,"d":5}}"#),
            ("x: {<<: {a: 1}, <<: {a: 2, b: 1}}\n", r#"{"x":{"a":2,"b":1}}"#),
            ("x: {\"<<\": {a: 1}}\n", r#"{"x":{"<<":{"a":1}}}"#),
            ("a: 1\na: 2\nb: 3\n", r#"{"a":2,"b":3}"#),
        ] {
            assert_eq!(json(text), (vec![want.to_owned()], None), "{text}");
        }
        let (docs, error) = json("--- 1\n--- {<<: 1}\n");
        assert_eq!(
            (docs, error.unwrap().as_str()),
            (vec!["1".to_owned()], "expected a mapping or list of mappings for merging, but found number at byte 15 line 2 column 10")
        );
    }

    #[test]
    fn scalars_follow_the_core_schema_and_their_tags() {
        for (text, want) in [
            (
                "[0x1F, 0o17, 010, +5, 1_000, .5, .inf, .NAN, 0b11, 12:30:45, 1.2.3, 0x, -0x1]",
                r#"[31,15,10,5,"1_000",0.5,1.7976931348623157e+308,null,"0b11","12:30:45","1.2.3","0x","-0x1"]"#,
            ),
            (
                "[yes, no, on, True, FALSE, tRue, Null, NULL, ~, '', 2024-01-01]",
                r#"["yes","no","on",true,false,"tRue",null,null,null,"","2024-01-01"]"#,
            ),
            ("[!!str 1, !!int \"5\", !!bool yes, !!null x, !!int 0x10, !foo 1, !!binary aGk=]", r#"["1",5,true,null,16,"1","aGk="]"#),
            ("0xffffffffffffffffffffffffffffffffffffffff", "1.461501637330903e+48"),
            ("{1: a, true: b, ~: c, 1.5: d}", r#"{"1":"a","true":"b","null":"c","1.5":"d"}"#),
        ] {
            assert_eq!(json(text), (vec![want.to_owned()], None), "{text}");
        }
        for (text, want) in [
            ("!!int foo", "\"foo\" does not fit its tag tag:yaml.org,2002:int at byte 6 line 1 column 7"),
            ("[a]: 1", "found an unhashable key, an array at byte 2 line 1 column 3"),
            ("&a [*a]", "found an alias to what it stands in at byte 4 line 1 column 5"),
        ] {
            assert_eq!(json(text), (Vec::new(), Some(want.to_owned())), "{text}");
        }
    }

    #[test]
    fn deep_and_growing_documents_end() {
        let deep = format!("{}x", "- ".repeat(9_999));
        let (docs, error) = read(&deep);
        assert_eq!((docs.len(), error), (1, None));
        assert_eq!(enter(|| write(&docs[0], false)).unwrap(), format!("{deep}\n"));
        let (docs, error) = read(&format!("{}x", "- ".repeat(200_000)));
        assert!(docs.is_empty() && error.unwrap().starts_with("exceeds the depth limit"));
        let mut laughs = "a0: &a0 [x, x, x, x, x, x, x, x, x]\n".to_owned();
        for level in 1..30 {
            let before = format!("*a{}, ", level - 1);
            laughs += &format!("a{level}: &a{level} [{}]\n", before.repeat(9));
        }
        assert!(read(&laughs).1.unwrap().starts_with("detected unsafe YAML entity expansion"));
    }

    #[test]
    fn strings_get_the_quotes_they_need() {
        for text in ["a b", "1.2.3", "12abc", "é", "a-b", "x.y", "a/b", "ok?"] {
            assert_eq!(write(&Val::from(text), false).unwrap(), format!("{text}\n"));
        }
        for text in [
            "",
            " a",
            "a ",
            "true",
            "Null",
            "~",
            "1",
            "1.5",
            "0o17",
            "0x1F",
            "0b11",
            "1_000",
            "2024-01-01",
            "+.inf",
            ".5",
            "y",
            "NO",
            "- a",
            "a: b",
            "a #b",
            "\t",
            "\u{85}",
            "it's",
            "-",
            "+1_0",
        ] {
            let written = write(&Val::from(text), false).unwrap();
            assert!(written.starts_with('"'), "{written}");
            assert_eq!(json(&written), (vec![Val::from(text).json()], None));
        }
        let long = "k".repeat(2_000);
        let (docs, _) = read(&format!("? {long}\n: [1]\n"));
        let written = write(&docs[0], false).unwrap();
        assert_eq!(written, format!("? {long}\n:\n  - 1\n"));
        assert_eq!(json(&written), (vec![docs[0].json()], None));
        let (docs, _) = read("{b: 1, a: {d: 1, c: 2}}");
        assert_eq!(write(&docs[0], true).unwrap(), "a:\n  c: 2\n  d: 1\nb: 1\n");
    }
}
