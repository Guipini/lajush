//! Edits JSON in place, keeping every byte it does not change.
//!
//! Agent clients keep their settings in JSON files that people also edit by
//! hand, some with comments and trailing commas (JSONC). `lajush install`
//! puts one member in such a file and `lajush uninstall` takes it out; both
//! change only that member's text, so layout, comments, a byte-order mark and
//! CRLF line ends stay as they were, and taking out what was put in gives
//! back the same bytes.

use std::ops::Range;

/// One member of an object: its key, and where its text is.
struct Member {
    key: String,
    /// The key's opening quote.
    start: usize,
    value: Range<usize>,
    /// The comma after the value, if there is one.
    comma: Option<usize>,
}

/// An object: its braces and its members, in order.
struct Object {
    open: usize,
    members: Vec<Member>,
}

impl Object {
    /// The member named `key`; an error if the object has it twice.
    fn member(&self, key: &str, what: &str) -> Result<Option<&Member>, String> {
        let mut found = self.members.iter().filter(|m| m.key == key);
        let first = found.next();
        if found.next().is_some() {
            return Err(format!("{what} has `{key}` twice"));
        }
        Ok(first)
    }
}

/// One element of an array, and the comma after it, if any.
struct Item {
    value: Range<usize>,
    comma: Option<usize>,
}

struct Scan<'a> {
    s: &'a [u8],
    i: usize,
}

impl Scan<'_> {
    fn error<T>(&self, what: &str) -> Result<T, String> {
        let line = 1 + self.s[..self.i.min(self.s.len())].iter().filter(|&&b| b == b'\n').count();
        Err(format!("not valid JSON: {what} on line {line}"))
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    /// Skips white space and comments.
    fn space(&mut self) -> Result<(), String> {
        loop {
            match self.peek() {
                Some(b' ' | b'\t' | b'\n' | b'\r') => self.i += 1,
                Some(b'/') if self.s.get(self.i + 1) == Some(&b'/') => {
                    while self.peek().is_some_and(|b| b != b'\n') {
                        self.i += 1;
                    }
                }
                Some(b'/') if self.s.get(self.i + 1) == Some(&b'*') => {
                    let Some(end) = self.s[self.i + 2..].windows(2).position(|w| w == b"*/") else {
                        return self.error("a comment that never ends");
                    };
                    self.i += 2 + end + 2;
                }
                _ => return Ok(()),
            }
        }
    }

    /// A string starting here: its text.
    fn string(&mut self) -> Result<String, String> {
        self.i += 1;
        let mut units: Vec<u16> = Vec::new();
        let mut out = String::new();
        loop {
            let Some(b) = self.peek() else { return self.error("a string that never ends") };
            if b != b'\\' && !units.is_empty() {
                match String::from_utf16(&units) {
                    Ok(text) => out.push_str(&text),
                    Err(_) => return self.error("a lone surrogate escape"),
                }
                units.clear();
            }
            match b {
                b'"' => {
                    self.i += 1;
                    return Ok(out);
                }
                b'\\' => {
                    let Some(e) = self.s.get(self.i + 1).copied() else { return self.error("a string that never ends") };
                    self.i += 2;
                    let c = match e {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let hex = self.s.get(self.i..self.i + 4).and_then(|h| std::str::from_utf8(h).ok());
                            let Some(unit) = hex.and_then(|h| u16::from_str_radix(h, 16).ok()) else {
                                return self.error("a bad \\u escape");
                            };
                            self.i += 4;
                            units.push(unit);
                            continue;
                        }
                        _ => return self.error("a bad escape"),
                    };
                    if !units.is_empty() {
                        match String::from_utf16(&units) {
                            Ok(text) => out.push_str(&text),
                            Err(_) => return self.error("a lone surrogate escape"),
                        }
                        units.clear();
                    }
                    out.push(c);
                }
                0..0x20 => return self.error("a control character in a string"),
                _ => {
                    let len = match b {
                        0xf0.. => 4,
                        0xe0.. => 3,
                        0xc0.. => 2,
                        _ => 1,
                    };
                    let Some(text) = self.s.get(self.i..self.i + len).and_then(|c| std::str::from_utf8(c).ok()) else {
                        return self.error("text that is not UTF-8");
                    };
                    out.push_str(text);
                    self.i += len;
                }
            }
        }
    }

    /// The value starting here: where it is, and its members if it is an object.
    fn value(&mut self) -> Result<(Range<usize>, Option<Object>), String> {
        let start = self.i;
        match self.peek() {
            Some(b'{') => {
                let object = self.object()?;
                Ok((start..self.i, Some(object)))
            }
            Some(b'[') => {
                self.array()?;
                Ok((start..self.i, None))
            }
            Some(b'"') => {
                self.string()?;
                Ok((start..self.i, None))
            }
            Some(b't' | b'f' | b'n') => {
                for word in [&b"true"[..], &b"false"[..], &b"null"[..]] {
                    if self.s[self.i..].starts_with(word) {
                        self.i += word.len();
                        return Ok((start..self.i, None));
                    }
                }
                self.error("an unknown word")
            }
            Some(b'-' | b'0'..=b'9') => {
                self.i += usize::from(self.peek() == Some(b'-'));
                let digits = |scan: &mut Self| {
                    let from = scan.i;
                    while scan.peek().is_some_and(|b| b.is_ascii_digit()) {
                        scan.i += 1;
                    }
                    scan.i > from
                };
                if !digits(self) {
                    return self.error("a bad number");
                }
                if self.peek() == Some(b'.') {
                    self.i += 1;
                    if !digits(self) {
                        return self.error("a bad number");
                    }
                }
                if matches!(self.peek(), Some(b'e' | b'E')) {
                    self.i += 1;
                    if matches!(self.peek(), Some(b'+' | b'-')) {
                        self.i += 1;
                    }
                    if !digits(self) {
                        return self.error("a bad number");
                    }
                }
                Ok((start..self.i, None))
            }
            _ => self.error("a missing value"),
        }
    }

    /// The array starting here: its elements, in order.
    fn array(&mut self) -> Result<Vec<Item>, String> {
        self.i += 1;
        let mut items = Vec::new();
        loop {
            self.space()?;
            if self.peek() == Some(b']') {
                self.i += 1;
                return Ok(items);
            }
            let (value, _) = self.value()?;
            self.space()?;
            let comma = match self.peek() {
                Some(b',') => {
                    self.i += 1;
                    Some(self.i - 1)
                }
                Some(b']') => None,
                _ => return self.error("an array without `,` or `]`"),
            };
            items.push(Item { value, comma });
        }
    }

    fn object(&mut self) -> Result<Object, String> {
        let open = self.i;
        self.i += 1;
        let mut members = Vec::new();
        loop {
            self.space()?;
            match self.peek() {
                Some(b'}') => {
                    self.i += 1;
                    return Ok(Object { open, members });
                }
                Some(b'"') => {}
                _ => return self.error("an object member without a quoted name"),
            }
            let start = self.i;
            let key = self.string()?;
            self.space()?;
            if self.peek() != Some(b':') {
                return self.error("a member without `:`");
            }
            self.i += 1;
            self.space()?;
            let (value, _) = self.value()?;
            self.space()?;
            let comma = match self.peek() {
                Some(b',') => {
                    self.i += 1;
                    Some(self.i - 1)
                }
                Some(b'}') => None,
                _ => return self.error("an object without `,` or `}`"),
            };
            members.push(Member { key, start, value, comma });
        }
    }
}

/// The whole document's top object, checking that nothing else follows it.
fn root(text: &str) -> Result<Object, String> {
    let mut scan = Scan { s: text.as_bytes(), i: if text.starts_with('\u{feff}') { 3 } else { 0 } };
    scan.space()?;
    if scan.peek() != Some(b'{') {
        return scan.error("a file that is not one object");
    }
    let object = scan.object()?;
    scan.space()?;
    if scan.i != text.len() {
        return scan.error("text after the object");
    }
    Ok(object)
}

/// The object that is the value at `at`, or `None` if that value is not an object.
fn object_at(text: &str, at: usize) -> Result<Option<Object>, String> {
    let mut scan = Scan { s: text.as_bytes(), i: at };
    Ok(scan.value()?.1)
}

/// The elements of the array at `at`, or `None` if the value there is not an array.
fn array_at(text: &str, at: usize) -> Result<Option<Vec<Item>>, String> {
    let mut scan = Scan { s: text.as_bytes(), i: at };
    if scan.peek() != Some(b'[') {
        return Ok(None);
    }
    scan.array().map(Some)
}

/// Follows `path` from the top object: the objects found, outermost first
/// (the top object included), stopping where a key is missing. An error if a
/// value on the path is there but is not an object.
fn walk(text: &str, path: &[&str]) -> Result<Vec<Object>, String> {
    let mut found = vec![root(text)?];
    for (depth, key) in path.iter().enumerate() {
        let what = if depth == 0 { "the file".to_owned() } else { format!("`{}`", path[depth - 1]) };
        let Some(member) = found.last().expect("the top object").member(key, &what)? else { break };
        let Some(object) = object_at(text, member.value.start)? else {
            return Err(format!("`{key}` is not an object"));
        };
        found.push(object);
    }
    Ok(found)
}

fn newline(text: &str) -> &'static str {
    if text.contains("\r\n") { "\r\n" } else { "\n" }
}

/// The white space an entry of the object or array opened at `open` starts
/// with, for one put first in it.
fn lead(text: &str, open: usize, empty: bool) -> String {
    let after = &text[open + 1..];
    if !empty {
        let len = after.len() - after.trim_start_matches([' ', '\t', '\r', '\n']).len();
        return after[..len].to_owned();
    }
    // An empty object: a new line, indented one step past the brace's line.
    let line = text[..open].rfind('\n').map_or(0, |i| i + 1);
    let indent: String = text[line..].chars().take_while(|c| matches!(c, ' ' | '\t')).collect();
    format!("{}{indent}{}", newline(text), step(text))
}

/// One step of indentation: what the top object's first member is indented
/// by, or two spaces.
fn step(text: &str) -> String {
    let Ok(top) = root(text) else { return "  ".to_owned() };
    let Some(first) = top.members.first() else { return "  ".to_owned() };
    let before = &text[..first.start];
    match before.rfind('\n') {
        Some(i) if before[i + 1..].chars().all(|c| matches!(c, ' ' | '\t')) && i + 1 < before.len() => before[i + 1..].to_owned(),
        _ => "  ".to_owned(),
    }
}

/// `members` (each `"key": value`) put first in `object`: the edit to make.
fn put_first(text: &str, object: &Object, members: &[String]) -> (Range<usize>, String) {
    put_first_at(text, object.open, object.members.is_empty(), members)
}

/// `entries` (members or elements) put first in the object or array opened
/// at `open`: the edit to make.
fn put_first_at(text: &str, open: usize, empty: bool, entries: &[String]) -> (Range<usize>, String) {
    let lead = lead(text, open, empty);
    let mut add = String::new();
    for (n, entry) in entries.iter().enumerate() {
        add.push_str(&lead);
        add.push_str(entry);
        if n + 1 < entries.len() || !empty {
            add.push(',');
        }
    }
    (open + 1..open + 1, add)
}

/// Where the text of entry `index` of the object or array opened at `open`
/// is, with one comma: each entry given by where its value ends and the
/// comma after it.
fn cut(open: usize, entries: &[(usize, Option<usize>)], index: usize) -> Range<usize> {
    let (end, comma) = entries[index];
    let before = || entries[index - 1].1.expect("a comma between entries");
    match (comma, index) {
        // Up to and with its comma, from the end of what comes before it.
        (Some(comma), 0) => open + 1..comma + 1,
        (Some(comma), _) => before() + 1..comma + 1,
        // The last entry: from the comma before it, if any.
        (None, 0) => open + 1..end,
        (None, _) => before()..end,
    }
}

/// The text of a member named `key` holding `value` (JSON text).
fn member_text(key: &str, value: &str) -> String {
    format!("{}: {value}", serde_json::Value::from(key))
}

/// `{"k": v, ...}` from `fields`.
fn object_text(fields: &[(&str, String)]) -> String {
    let inner: Vec<String> = fields.iter().map(|(k, v)| member_text(k, v)).collect();
    format!("{{{}}}", inner.join(", "))
}

fn same_json(a: &str, b: &str) -> bool {
    match (serde_json::from_str::<serde_json::Value>(a), serde_json::from_str::<serde_json::Value>(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn apply(text: &str, mut edits: Vec<(Range<usize>, String)>) -> String {
    edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
    let mut out = text.to_owned();
    for (range, with) in edits {
        out.replace_range(range, &with);
    }
    out
}

/// Makes member `name` of the object at `path` (keys from the top object)
/// an object holding `fields` (each a key and its value as JSON text), making
/// the objects on the path that are missing. If `name` is already there, only
/// the keys in `fields` change: anything else in it (an `env`, say) stays.
/// Returns the new text, which is `text` itself when nothing needed to change.
pub fn set_entry(text: &str, path: &[&str], name: &str, fields: &[(&str, String)]) -> Result<String, String> {
    let found = walk(text, path)?;
    let container = found.last().expect("the top object");
    if found.len() <= path.len() {
        // Make the missing part of the path, with the entry inside.
        let mut value = object_text(fields);
        value = format!("{{{}}}", member_text(name, &value));
        for key in path[found.len()..].iter().rev() {
            value = format!("{{{}}}", member_text(key, &value));
        }
        let edit = put_first(text, container, &[member_text(path[found.len() - 1], &value)]);
        return Ok(apply(text, vec![edit]));
    }
    let what = path.last().map_or("the file".to_owned(), |k| format!("`{k}`"));
    let Some(entry) = container.member(name, &what)? else {
        let edit = put_first(text, container, &[member_text(name, &object_text(fields))]);
        return Ok(apply(text, vec![edit]));
    };
    let Some(entry_object) = object_at(text, entry.value.start)? else {
        return Err(format!("`{name}` in {what} is not an object"));
    };
    let mut edits = Vec::new();
    let mut missing = Vec::new();
    for (key, value) in fields {
        match entry_object.member(key, &format!("`{name}`"))? {
            Some(m) if same_json(&text[m.value.clone()], value) => {}
            Some(m) => edits.push((m.value.clone(), value.clone())),
            None => missing.push(member_text(key, value)),
        }
    }
    if !missing.is_empty() {
        edits.push(put_first(text, &entry_object, &missing));
    }
    Ok(apply(text, edits))
}

/// Takes member `name` out of the object at `path`, then takes out each
/// object on the path that this leaves empty, from the innermost out, but
/// never the first `keep` of them (the top object never goes). Returns the
/// new text, which is `text` itself when `name` is not there.
pub fn remove_entry(text: &str, path: &[&str], name: &str, keep: usize) -> Result<String, String> {
    let mut keys: Vec<&str> = path.to_vec();
    keys.push(name);
    let mut out = text.to_owned();
    while let Some((&key, parent_path)) = keys.split_last() {
        let found = walk(&out, parent_path)?;
        if found.len() <= parent_path.len() {
            break;
        }
        let parent = found.last().expect("the top object");
        let Some(index) = parent.members.iter().position(|m| m.key == key) else { break };
        if parent.members.iter().filter(|m| m.key == key).count() > 1 {
            return Err(format!("`{key}` is there twice"));
        }
        let entries: Vec<_> = parent.members.iter().map(|m| (m.value.end, m.comma)).collect();
        let range = cut(parent.open, &entries, index);
        let emptied = parent.members.len() == 1;
        out.replace_range(range, "");
        keys.pop();
        if !emptied || keys.len() <= keep || keys.is_empty() {
            break;
        }
    }
    Ok(out)
}

/// The array at `path` (keys from the top object; the last names the
/// array): where its bracket is and its elements, or `None` if it is not
/// there. An error if a value on the path is there but of another kind.
fn items_at(text: &str, path: &[&str]) -> Result<Option<(usize, Vec<Item>)>, String> {
    let (key, objects) = path.split_last().expect("a path that names an array");
    let found = walk(text, objects)?;
    if found.len() <= objects.len() {
        return Ok(None);
    }
    let what = objects.last().map_or("the file".to_owned(), |k| format!("`{k}`"));
    let Some(member) = found.last().expect("the top object").member(key, &what)? else { return Ok(None) };
    let Some(items) = array_at(text, member.value.start)? else {
        return Err(format!("`{key}` is not an array"));
    };
    Ok(Some((member.value.start, items)))
}

/// The indexes of the elements `ours` picks. Each element is read as plain
/// JSON, so one with a comment or a trailing comma inside is never picked.
fn picked(text: &str, items: &[Item], ours: &impl Fn(&serde_json::Value) -> bool) -> Vec<usize> {
    let value = |i: &Item| serde_json::from_str::<serde_json::Value>(&text[i.value.clone()]).ok();
    items.iter().enumerate().filter(|(_, i)| value(i).is_some_and(|v| ours(&v))).map(|(n, _)| n).collect()
}

fn ends(items: &[Item]) -> Vec<(usize, Option<usize>)> {
    items.iter().map(|i| (i.value.end, i.comma)).collect()
}

/// Makes the array at `path` (keys from the top object; the last names the
/// array) hold `item` (JSON text) as the one element `ours` picks: the first
/// element it picks is replaced, and any more are taken out; if there is
/// none, `item` goes first. Makes the array, and the objects on the path,
/// where missing. Returns the new text, which is `text` itself when nothing
/// needed to change.
pub fn set_item(text: &str, path: &[&str], ours: impl Fn(&serde_json::Value) -> bool, item: &str) -> Result<String, String> {
    let (_, objects) = path.split_last().expect("a path that names an array");
    let mut out = text.to_owned();
    while let Some((open, items)) = items_at(&out, path)? {
        let picked = picked(&out, &items, &ours);
        match picked.as_slice() {
            [] => return Ok(apply(&out, vec![put_first_at(&out, open, items.is_empty(), &[item.to_owned()])])),
            [one] if same_json(&out[items[*one].value.clone()], item) => return Ok(out),
            [one] => return Ok(apply(&out, vec![(items[*one].value.clone(), item.to_owned())])),
            [.., last] => {
                let range = cut(open, &ends(&items), *last);
                out.replace_range(range, "");
            }
        }
    }
    // The array is missing: make it, and the objects missing before it.
    let found = walk(&out, objects)?;
    let missing = &path[found.len() - 1..];
    let mut value = format!("[{item}]");
    for k in missing[1..].iter().rev() {
        value = format!("{{{}}}", member_text(k, &value));
    }
    let edit = put_first(&out, found.last().expect("the top object"), &[member_text(missing[0], &value)]);
    Ok(apply(&out, vec![edit]))
}

/// Takes every element `ours` picks out of the array at `path`. If that
/// leaves the array empty, the array goes too, and then each object on the
/// path left empty, from the innermost out, but never the first `keep`
/// levels of `path` (as [`array_depth_present`] counts them). Returns the new
/// text, which is `text` itself when no element is picked.
pub fn remove_items(text: &str, path: &[&str], ours: impl Fn(&serde_json::Value) -> bool, keep: usize) -> Result<String, String> {
    let (key, objects) = path.split_last().expect("a path that names an array");
    let mut out = text.to_owned();
    while let Some((open, items)) = items_at(&out, path)? {
        let Some(&last) = picked(&out, &items, &ours).last() else { break };
        out.replace_range(cut(open, &ends(&items), last), "");
        if items.len() == 1 {
            if path.len() > keep {
                return remove_entry(&out, objects, key, keep);
            }
            break;
        }
    }
    Ok(out)
}

/// Whether the array at `path` has an element `ours` picks.
pub fn has_item(text: &str, path: &[&str], ours: impl Fn(&serde_json::Value) -> bool) -> Result<bool, String> {
    Ok(items_at(text, path)?.is_some_and(|(_, items)| !picked(text, &items, &ours).is_empty()))
}

/// How many levels of `path` (objects, then the array it ends with), from
/// the outermost, `text` has.
pub fn array_depth_present(text: &str, path: &[&str]) -> Result<usize, String> {
    let (_, objects) = path.split_last().expect("a path that names an array");
    let depth = walk(text, objects)?.len() - 1;
    Ok(depth + usize::from(depth == objects.len() && items_at(text, path)?.is_some()))
}

/// How many objects of `path`, from the outermost, `text` has.
pub fn depth_present(text: &str, path: &[&str]) -> Result<usize, String> {
    Ok(walk(text, path)?.len() - 1)
}

/// @param text: the file. @param path: a member's place. @param literal: JSON text.
/// @returns whether the member is there and is written as `literal`.
pub fn is_literal(text: &str, path: &[&str], literal: &str) -> Result<bool, String> {
    let (key, objects) = path.split_last().expect("a path that names a member");
    let found = walk(text, objects)?;
    if found.len() <= objects.len() {
        return Ok(false);
    }
    let holder = found.last().expect("the top object");
    let what = objects.last().map_or_else(|| "the file".to_owned(), |name| format!("`{name}`"));
    let Some(member) = holder.member(key, &what)? else { return Ok(false) };
    Ok(&text[member.value.clone()] == literal)
}

/// Whether the top object has no members.
pub fn is_empty(text: &str) -> Result<bool, String> {
    Ok(root(text)?.members.is_empty())
}

/// Checks that `text` is one JSON object (comments and trailing commas allowed).
pub fn check(text: &str) -> Result<(), String> {
    root(text).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields() -> Vec<(&'static str, String)> {
        vec![("command", r#""C:\\a b\\lajush.exe""#.to_owned()), ("args", r#"["mcp"]"#.to_owned())]
    }

    /// Puts the entry in and takes it out: the text comes back byte for byte.
    fn round_trip(text: &str, path: &[&str]) -> String {
        let keep = depth_present(text, path).unwrap();
        let with = set_entry(text, path, "lajush", &fields()).unwrap();
        check(&with).unwrap();
        let value: serde_json::Value = serde_json::from_str(&strip(&with)).unwrap_or(serde_json::Value::Null);
        if !text.contains("//") && !text.contains(",\n}") && !text.contains(",\r\n}") {
            let mut entry = &value;
            for key in path {
                entry = &entry[key];
            }
            assert_eq!(entry["lajush"]["command"], r"C:\a b\lajush.exe", "{with}");
            assert_eq!(entry["lajush"]["args"][0], "mcp", "{with}");
        }
        assert_eq!(set_entry(&with, path, "lajush", &fields()).unwrap(), with, "a second time changes nothing");
        let without = remove_entry(&with, path, "lajush", keep).unwrap();
        assert_eq!(without, text, "taking it out gives back the text\nwith:\n{with}");
        with
    }

    fn strip(text: &str) -> String {
        text.trim_start_matches('\u{feff}').to_owned()
    }

    #[test]
    fn puts_an_entry_in_and_takes_it_out_unchanged() {
        let with = round_trip("{\n  \"mcpServers\": {\n    \"other\": {\"command\": \"x\"}\n  }\n}\n", &["mcpServers"]);
        assert!(with.contains("{\n    \"lajush\": {\"command\": "), "{with}");
        round_trip("{\n  \"theme\": \"dark\"\n}\n", &["mcpServers"]);
        round_trip("{}", &["mcpServers"]);
        round_trip("{\"mcpServers\": {}}", &["mcpServers"]);
        round_trip("{\n  \"mcpServers\": {}\n}\n", &["mcpServers"]);
        round_trip("{\"a\":1,\"mcpServers\":{\"o\":{}}}", &["mcpServers"]);
        round_trip("\u{feff}{\r\n\t\"mcpServers\": {\r\n\t\t\"o\": {}\r\n\t}\r\n}\r\n", &["mcpServers"]);
        round_trip("{\n  \"mcp\": {\"enabled\": true}\n}\n", &["mcp", "servers"]);
        round_trip("{\n  \"x\": 1\n}\n", &["mcp", "servers"]);
    }

    #[test]
    fn keeps_comments_and_trailing_commas() {
        let text = "{\n  // servers\n  \"mcpServers\": {\n    /* one */ \"o\": {\"command\": \"x\",},\n  },\n}\n";
        let with = round_trip(text, &["mcpServers"]);
        assert!(with.contains("\"lajush\"") && with.contains("// servers") && with.contains("/* one */"), "{with}");
    }

    #[test]
    fn changes_only_the_top_level_member_of_that_name() {
        let text =
            "{\n  \"projects\": {\n    \"D:/p\": {\"mcpServers\": {\"lajush\": {\"command\": \"old\"}}}\n  },\n  \"mcpServers\": {}\n}\n";
        let with = round_trip(text, &["mcpServers"]);
        assert!(with.contains("{\"mcpServers\": {\"lajush\": {\"command\": \"old\"}}}"), "{with}");
    }

    #[test]
    fn updates_only_the_fields_it_owns() {
        let text = "{\"mcpServers\": {\"lajush\": {\"command\": \"old.exe\", \"env\": {\"LAJUSH_MAX_CALLS\": \"4\"}}}}";
        let with = set_entry(text, &["mcpServers"], "lajush", &fields()).unwrap();
        let value: serde_json::Value = serde_json::from_str(&with).unwrap();
        let entry = &value["mcpServers"]["lajush"];
        assert_eq!(entry["command"], r"C:\a b\lajush.exe");
        assert_eq!(entry["args"], serde_json::json!(["mcp"]));
        assert_eq!(entry["env"]["LAJUSH_MAX_CALLS"], "4", "{with}");
        // The same fields laid out differently are already right.
        let spaced = "{\"mcpServers\": {\"lajush\": {\"command\" : \"C:\\\\a b\\\\lajush.exe\", \"args\": [ \"mcp\" ]}}}";
        assert_eq!(set_entry(spaced, &["mcpServers"], "lajush", &fields()).unwrap(), spaced);
    }

    #[test]
    fn takes_out_an_entry_wherever_it_is() {
        let text = "{\"mcpServers\": {\"a\": 1, \"lajush\": {}, \"b\": 2}}";
        assert_eq!(remove_entry(text, &["mcpServers"], "lajush", 0).unwrap(), "{\"mcpServers\": {\"a\": 1, \"b\": 2}}");
        let last = "{\"mcpServers\": {\"a\": 1, \"lajush\": {}}}";
        assert_eq!(remove_entry(last, &["mcpServers"], "lajush", 0).unwrap(), "{\"mcpServers\": {\"a\": 1}}");
        // An emptied object goes unless kept; the top object stays.
        let only = "{\"x\": 1, \"mcpServers\": {\"lajush\": {}}}";
        assert_eq!(remove_entry(only, &["mcpServers"], "lajush", 0).unwrap(), "{\"x\": 1}");
        assert_eq!(remove_entry(only, &["mcpServers"], "lajush", 1).unwrap(), "{\"x\": 1, \"mcpServers\": {}}");
        assert_eq!(remove_entry("{\"mcpServers\": {\"lajush\": {}}}", &["mcpServers"], "lajush", 0).unwrap(), "{}");
        assert_eq!(remove_entry(text, &["nothing"], "lajush", 0).unwrap(), text);
        assert!(remove_entry("{\"mcpServers\": {\"lajush\": 1, \"lajush\": 2}}", &["mcpServers"], "lajush", 0).is_err());
    }

    #[test]
    fn tells_an_empty_object() {
        assert!(is_empty("{ /* nothing */ }").unwrap());
        assert!(!is_empty("{\"a\": 1}").unwrap());
        assert_eq!(depth_present("{\"mcp\": {}}", &["mcp", "servers"]).unwrap(), 1);
        assert!(check("{\"a\": [1, 2,],}").is_ok());
    }

    #[test]
    fn refuses_what_it_cannot_edit_safely() {
        for bad in [
            "{\"mcpServers\": ",
            "{\"mcpServers\": {}} x",
            "[]",
            "{\"a\": 1 \"b\": 2}",
            "{\"a\": tru}",
            "{/* open",
            "{\"a\": \"\\x\"}",
            "{\"mcpServers\": null}",
            "{\"mcpServers\": []}",
            "{\"mcpServers\": {}, \"mcpServers\": {}}",
            "{\"mcpServers\": {\"lajush\": {}, \"lajush\": {}}}",
            "{\"mcpServers\": {\"lajush\": \"x\"}}",
        ] {
            assert!(set_entry(bad, &["mcpServers"], "lajush", &fields()).is_err(), "{bad}");
        }
    }

    #[test]
    fn reads_strings_with_escapes_and_braces() {
        let text = "{\"a\": \"}{\\\"\\u00e9\\ud83d\\ude00\", \"m\\u0063pServers\": {}}";
        let with = set_entry(text, &["mcpServers"], "lajush", &fields()).unwrap();
        assert!(with.starts_with("{\"a\": \"}{\\\"\\u00e9\\ud83d\\ude00\", \"m\\u0063pServers\": {\n"), "{with}");
    }

    const HOOKS: &[&str] = &["hooks", "PreToolUse"];

    fn hook() -> String {
        r#"{"id": "lajush", "run": "x"}"#.to_owned()
    }

    fn ours(v: &serde_json::Value) -> bool {
        v["id"] == "lajush"
    }

    /// Puts the element in and takes it out: the text comes back byte for byte.
    fn item_round_trip(text: &str) -> String {
        let keep = array_depth_present(text, HOOKS).unwrap();
        let with = set_item(text, HOOKS, ours, &hook()).unwrap();
        check(&with).unwrap();
        assert!(has_item(&with, HOOKS, ours).unwrap(), "{with}");
        assert_eq!(set_item(&with, HOOKS, ours, &hook()).unwrap(), with, "a second time changes nothing");
        assert_eq!(remove_items(&with, HOOKS, ours, keep).unwrap(), text, "taking it out gives back the text\nwith:\n{with}");
        with
    }

    #[test]
    fn puts_an_element_in_and_takes_it_out_unchanged() {
        let with = item_round_trip("{\n}\n");
        assert_eq!(with, "{\n  \"hooks\": {\"PreToolUse\": [{\"id\": \"lajush\", \"run\": \"x\"}]}\n}\n");
        let with = item_round_trip("{\n  \"hooks\": {\n    \"PreToolUse\": [\n      {\"id\": \"other\"}\n    ]\n  }\n}\n");
        assert!(with.contains("[\n      {\"id\": \"lajush\", \"run\": \"x\"},\n      {\"id\": \"other\"}"), "{with}");
        item_round_trip("{\"hooks\": {\"PreToolUse\": []}}");
        item_round_trip("{\"hooks\": {\"Stop\": []}}");
        item_round_trip("{\n  // mine\n  \"hooks\": {\"PreToolUse\": [/* a */ {\"id\": \"other\"},],},\n}\n");
        let with =
            item_round_trip("\u{feff}{\r\n  \"hooks\": {\r\n    \"PreToolUse\": [\r\n      {\"id\": \"other\"}\r\n    ]\r\n  }\r\n}\r\n");
        assert!(with.contains("[\r\n      {\"id\": \"lajush\", \"run\": \"x\"},\r\n      {\"id\": \"other\"}"), "{with:?}");
    }

    #[test]
    fn without_the_array_nothing_is_taken_out() {
        for text in ["{\"a\": 1}", "{\"hooks\": {}}", "{\"hooks\": {\"PreToolUse\": [{\"id\": \"other\"}]}}"] {
            assert_eq!(remove_items(text, HOOKS, ours, 0).unwrap(), text);
            assert!(!has_item(text, HOOKS, ours).unwrap(), "{text}");
        }
        assert_eq!(array_depth_present("{\"hooks\": {}}", HOOKS).unwrap(), 1);
        assert_eq!(array_depth_present("{\"hooks\": {\"PreToolUse\": []}}", HOOKS).unwrap(), 2);
    }

    #[test]
    fn replaces_its_element_and_keeps_only_one() {
        let text = "{\"hooks\": {\"PreToolUse\": [{\"id\": \"lajush\", \"run\": \"old\"}, {\"id\": \"other\"}, {\"id\": \"lajush\"}]}}";
        let with = set_item(text, HOOKS, ours, &hook()).unwrap();
        assert_eq!(with, "{\"hooks\": {\"PreToolUse\": [{\"id\": \"lajush\", \"run\": \"x\"}, {\"id\": \"other\"}]}}");
        assert_eq!(remove_items(text, HOOKS, ours, 2).unwrap(), "{\"hooks\": {\"PreToolUse\": [ {\"id\": \"other\"}]}}");
        let only = "{\"hooks\": {\"PreToolUse\": [{\"id\": \"lajush\"}]}, \"x\": 1}";
        assert_eq!(remove_items(only, HOOKS, ours, 0).unwrap(), "{ \"x\": 1}");
        assert!(!has_item(&remove_items(only, HOOKS, ours, 0).unwrap(), HOOKS, ours).unwrap());
    }

    #[test]
    fn refuses_a_path_of_the_wrong_kind() {
        for bad in ["{\"hooks\": {\"PreToolUse\": {}}}", "{\"hooks\": []}", "{\"hooks\": {\"PreToolUse\": [1 2]}}"] {
            assert!(set_item(bad, HOOKS, ours, &hook()).is_err(), "{bad}");
            assert!(remove_items(bad, HOOKS, ours, 0).is_err(), "{bad}");
        }
    }
}
