//! jq's own functions: those written here, those the machine runs itself, and jq's definitions of the rest.

use std::fmt::Write as _;

use super::parse::Format;
use super::read;
use super::time;
use super::value::{
    Op, Res, Val, apply, compare, contains, delete_paths, equal, fault, get, has, items, mismatch, object, set_path, sort_order, split,
};

pub(super) use super::regex::Patterns;

/// A function of its input and the values of its arguments.
#[derive(Clone, Copy)]
pub(super) enum Function {
    Zero(fn(Val) -> Res),
    One(fn(Val, Val) -> Res),
    Two(fn(Val, Val, Val) -> Res),
    Three(fn(Val, Val, Val, Val) -> Res),
    /// Of the number it is called on.
    Number(fn(f64) -> f64),
    /// Of the two numbers that are its arguments.
    Numbers(fn(f64, f64) -> f64),
    /// Of the number it is called on, which it takes apart.
    Halves(fn(f64) -> (f64, f64)),
}

impl Function {
    /// @param input: what it is called on. @param arguments: as many values as it takes.
    #[inline]
    pub(super) fn call(self, input: Val, arguments: &mut [Val]) -> Res {
        let take = std::mem::take::<Val>;
        match (self, arguments) {
            (Function::Zero(run), _) => run(input),
            (Function::One(run), [one]) => run(input, take(one)),
            (Function::Two(run), [one, two]) => run(input, take(one), take(two)),
            (Function::Three(run), [one, two, three]) => run(input, take(one), take(two), take(three)),
            (Function::Number(run), _) => numeric(&input, run),
            (Function::Numbers(run), [one, two]) => numerics(one, two, run),
            (Function::Halves(run), _) => halves(&input, run),
            _ => Ok(Val::Null),
        }
    }

    fn arity(self) -> usize {
        match self {
            Function::Zero(_) | Function::Number(_) | Function::Halves(_) => 0,
            Function::One(_) => 1,
            Function::Two(_) | Function::Numbers(_) => 2,
            Function::Three(_) => 3,
        }
    }
}

/// What the machine does itself, as it needs more than values.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Special {
    Empty,
    Recurse,
    First,
    Last,
    Limit,
    Skip,
    Nth,
    IsEmpty,
    Any,
    All,
    Range,
    Path,
    GetPath,
    Delete,
    SortBy,
    GroupBy,
    UniqueBy,
    MinBy,
    MaxBy,
    Match,
    Environment,
    Input,
    Debug,
    Stderr,
    File,
    Folders,
    Module,
    Line,
    Halt,
    Localtime,
    Strptime,
    Strftime,
    Strflocaltime,
}

/// @param of: what a function was called on. @param what: jq's words for what is wrong with it.
fn unfit<T>(of: &Val, what: &str) -> Res<T> {
    fault(format!("{} {what}", of.named()))
}

/// @param map: an object. @returns its values.
fn values_of(map: std::rc::Rc<super::value::Map>) -> Vec<Val> {
    let mut values = Vec::with_capacity(map.len());
    for (_, value) in super::value::pairs(map) {
        values.push(value);
    }
    values
}

/// @param of: a value. @returns its items, as jq's `.[]` gives them.
fn each(of: Val) -> Res<Vec<Val>> {
    match of {
        Val::Arr(list) => Ok(items(list)),
        Val::Obj(map) => Ok(values_of(map)),
        of => fault(format!("Cannot iterate over {}", of.named())),
    }
}

/// @param of: a value. @param what: jq's words if it is no string.
fn string<'v>(of: &'v Val, what: &str) -> Res<&'v str> {
    of.text().map_or_else(|| fault(what), Ok)
}

/// @param of: a value. @returns it as jq's `tostring` gives it.
fn tostring(of: Val) -> Res {
    if of.text().is_some() { Ok(of) } else { Ok(Val::from(of.json())) }
}

/// @param of: a value. @returns how long it is.
fn length(of: Val) -> Res {
    Ok(match &of {
        Val::Null => Val::from(0),
        Val::Str(text) => Val::from(text.as_str().chars().count()),
        Val::Arr(list) => Val::from(list.len()),
        Val::Obj(map) => Val::from(map.len()),
        Val::Literal(literal) if !literal.is_zero() => return abs(of),
        Val::Num(_) | Val::Literal(_) => Val::Num(of.number().unwrap_or(f64::NAN).abs()),
        Val::Bool(_) => return unfit(&of, "has no length"),
    })
}

/// @param of: an object or array. @param sorted: whether in the order of the keys.
fn list_keys(of: &Val, sorted: bool) -> Res {
    match of {
        Val::Arr(list) => Ok(Val::from((0..list.len()).map(Val::from).collect::<Vec<_>>())),
        Val::Obj(map) => {
            let pairs = if sorted { map.sorted() } else { map.iter().collect() };
            let mut keys = Vec::with_capacity(pairs.len());
            for (key, _) in pairs {
                keys.push(Val::Str(key.clone()));
            }
            Ok(Val::from(keys))
        }
        of => unfit(of, "has no keys"),
    }
}

/// @param of: an object or array. @returns its keys in order.
fn keys(of: Val) -> Res {
    list_keys(&of, true)
}

/// @param of: an object or array. @returns its keys as they stand.
fn keys_unsorted(of: Val) -> Res {
    list_keys(&of, false)
}

/// @param of: an object or array. @returns an object for each pair in it.
fn to_entries(of: Val) -> Res {
    let mut entries = Vec::new();
    match of {
        Val::Arr(list) => {
            for (at, item) in items(list).into_iter().enumerate() {
                entries.push(object([("key", Val::from(at)), ("value", item)]));
            }
        }
        Val::Obj(map) => {
            for (key, value) in super::value::pairs(map) {
                entries.push(object([("key", Val::Str(key)), ("value", value)]));
            }
        }
        of => return unfit(&of, "has no keys"),
    }
    Ok(Val::from(entries))
}

/// @param of: what `to_entries` gives, or the like. @returns the object they make.
fn from_entries(of: Val) -> Res {
    let mut map = super::value::Map::default();
    for entry in each(of)? {
        let mut key = Val::Null;
        for name in ["key", "Key", "name", "Name"] {
            key = get(&entry, &Val::from(name))?;
            if key.truthy() {
                break;
            }
        }
        let value = Val::from("value");
        let value = if has(&entry, &value)? { get(&entry, &value)? } else { get(&entry, &Val::from("Value"))? };
        let Val::Str(key) = key else { return fault(format!("Cannot use {} as object key", key.named())) };
        map.insert(key, value);
    }
    Ok(Val::from(map))
}

/// @param of: a list. @returns its sum.
fn add(of: Val) -> Res {
    let mut sum = Val::Null;
    for item in each(of)? {
        sum = apply(Op::Add, sum, item)?;
    }
    Ok(sum)
}

/// @param of: an array. @param depth: how deep to take arrays in it apart.
fn flatten(of: Val, depth: Val) -> Res {
    let zero = Val::Num(0.0);
    if compare(&depth, &zero).is_lt() {
        return fault("flatten depth must not be negative");
    }
    flat(of, depth)
}

/// @param of: an array. @returns it without arrays in it.
fn flatten_all(of: Val) -> Res {
    flat(of, Val::Num(-1.0))
}

/// @param of: an array. @param depth: how deep to take arrays in it apart; a negative depth has no end.
fn flat(of: Val, depth: Val) -> Res {
    let zero = Val::Num(0.0);
    let mut out = Vec::new();
    let mut open = vec![(each(of)?.into_iter(), depth)];
    while let Some((list, depth)) = open.last_mut() {
        match list.next() {
            Some(Val::Arr(inner)) if !equal(depth, &zero) => {
                let depth = apply(Op::Subtract, depth.clone(), Val::Num(1.0))?;
                open.push((items(inner).into_iter(), depth));
            }
            Some(item) => out.push(item),
            None => drop(open.pop()),
        }
    }
    Ok(Val::from(out))
}

/// @param of: a list or string. @returns it back to front. Of a string jq looks for as many items from behind as it is long.
fn reverse(of: Val) -> Res {
    if let Val::Arr(list) = of {
        let mut list = items(list);
        list.reverse();
        return Ok(Val::from(list));
    }
    let length = length(of.clone())?.number().unwrap_or(f64::NAN);
    if length <= 0.0 { Ok(Val::from(Vec::new())) } else { get(&of, &Val::Num(length - 1.0)) }
}

/// @param of: a list. @param between: what stands between its items.
fn join(of: Val, between: Val) -> Res {
    let mut joined = Val::Null;
    for item in each(of)? {
        joined = if matches!(joined, Val::Null) { Val::from("") } else { apply(Op::Add, joined, between.clone())? };
        let item = match item {
            Val::Null => Val::from(""),
            Val::Arr(_) | Val::Obj(_) | Val::Str(_) => item,
            item => tostring(item)?,
        };
        joined = apply(Op::Add, joined, item)?;
    }
    if joined.truthy() { Ok(joined) } else { Ok(Val::from("")) }
}

/// @param of: where to look. @param wanted: what for. @returns all places where it is, in characters inside a string as in jq 1.8.
fn indices(of: &Val, wanted: &Val) -> Res {
    match (of, wanted) {
        (Val::Arr(_), Val::Arr(_)) => get(of, wanted),
        (Val::Arr(_), wanted) => get(of, &Val::from(vec![wanted.clone()])),
        (Val::Str(text), Val::Str(wanted)) => {
            let (text, wanted) = (text.as_str(), wanted.as_str());
            let finder = memchr::memmem::Finder::new(wanted.as_bytes());
            let ascii = text.is_ascii();
            let mut found = Vec::new();
            let (mut from, mut counted, mut count) = (0, 0, 0);
            while !wanted.is_empty()
                && let Some(at) = finder.find(&text.as_bytes()[from..])
            {
                let at = from + at;
                count += if ascii { at - counted } else { text[counted..at].chars().count() };
                counted = at;
                found.push(Val::from(count));
                from = at + 1;
            }
            Ok(Val::from(found))
        }
        _ => get(of, wanted),
    }
}

/// @param of: where to look. @param wanted: what for. @returns all places where it is.
fn indices_of(of: Val, wanted: Val) -> Res {
    indices(&of, &wanted)
}

/// @param of: where to look. @param wanted: what for. @returns the first place where it is.
fn index(of: Val, wanted: Val) -> Res {
    get(&indices(&of, &wanted)?, &Val::Num(0.0))
}

/// @param of: where to look. @param wanted: what for. @returns the last place where it is, as `.[-1:][0]` finds it.
fn rindex(of: Val, wanted: Val) -> Res {
    let tail = get(&indices(&of, &wanted)?, &object([("start", Val::Num(-1.0)), ("end", Val::Null)]))?;
    get(&tail, &Val::Num(0.0))
}

/// @param of: a string. @param change: what to do to its letters.
fn recase(of: Val, change: fn(&mut str)) -> Res {
    let mut text = string(&of, "explode input must be a string")?.to_owned();
    change(&mut text);
    Ok(Val::from(text))
}

/// @param of: a string. @returns it with small letters, of ASCII alone.
fn downcase(of: Val) -> Res {
    recase(of, str::make_ascii_lowercase)
}

/// @param of: a string. @returns it with capital letters, of ASCII alone.
fn upcase(of: Val) -> Res {
    recase(of, str::make_ascii_uppercase)
}

/// @param of: a string. @param cut: takes white space, Unicode's too, off it. @returns what is left, or the very string if nothing was taken off.
fn cut_space(of: Val, cut: fn(&str) -> &str) -> Res {
    let text = string(&of, "trim input must be a string")?;
    let left = cut(text);
    if left.len() == text.len() { Ok(of) } else { Ok(Val::from(left)) }
}

/// @param of: a string. @returns it without white space at its ends.
fn trim(of: Val) -> Res {
    cut_space(of, str::trim)
}

/// @param of: a string. @returns it without white space at its start.
fn ltrim(of: Val) -> Res {
    cut_space(of, str::trim_start)
}

/// @param of: a string. @returns it without white space at its end.
fn rtrim(of: Val) -> Res {
    cut_space(of, str::trim_end)
}

/// @param of: a string. @returns the numbers of its characters.
fn explode(of: Val) -> Res {
    let mut codes = Vec::new();
    for one in string(&of, "explode input must be a string")?.chars() {
        codes.push(Val::from(one as u32 as usize));
    }
    Ok(Val::from(codes))
}

/// @param of: numbers of characters. @returns the string of them.
fn implode(of: Val) -> Res {
    let Val::Arr(list) = of else { return fault("implode input must be an array") };
    let mut text = String::with_capacity(list.len());
    for item in list.iter() {
        let number = item.number().unwrap_or(f64::NAN);
        if number.is_nan() {
            return unfit(item, "can't be imploded, unicode codepoint needs to be numeric");
        }
        text.push(if number < 0.0 { '\u{FFFD}' } else { char::from_u32(number as u32).unwrap_or('\u{FFFD}') });
    }
    Ok(Val::from(text))
}

/// @param pairs: keys and what they belong to. Sorts them by the keys; what ties keeps its place.
pub(super) fn sort_pairs(pairs: &mut [(Val, Val)]) {
    // @param one: a pair. @param other: another.
    let order = |one: &(Val, Val), other: &(Val, Val)| sort_order(&one.0, &other.0);
    pairs.sort_by(order);
}

/// @param of: an array. @returns it in order.
fn sort(of: Val) -> Res {
    let Val::Arr(list) = of else { return unfit(&of, "cannot be sorted, as it is not an array") };
    let mut list = items(list);
    list.sort_by(sort_order);
    Ok(Val::from(list))
}

/// @param pairs: keys and what they belong to. @param least: whether the least is wanted, not the greatest.
pub(super) fn extreme(pairs: Vec<(Val, Val)>, least: bool) -> Val {
    let mut pairs = pairs.into_iter();
    let Some(mut best) = pairs.next() else { return Val::Null };
    for pair in pairs {
        if compare(&pair.0, &best.0).is_lt() == least {
            best = pair;
        }
    }
    best.1
}

/// @param of: an array. @param least: whether the least is wanted.
fn extreme_of(of: Val, least: bool) -> Res {
    let Val::Arr(list) = of else { return mismatch(&of, &of, "cannot be iterated over") };
    let mut pairs = Vec::with_capacity(list.len());
    for item in items(list) {
        pairs.push((item.clone(), item));
    }
    Ok(extreme(pairs, least))
}

/// @param of: an array. @returns the least of its items.
fn min(of: Val) -> Res {
    extreme_of(of, true)
}

/// @param of: an array. @returns the greatest of its items.
fn max(of: Val) -> Res {
    extreme_of(of, false)
}

/// @param of: a string. @returns the JSON in it.
fn fromjson(of: Val) -> Res {
    let text = match of.text() {
        Some(text) => text,
        None => return unfit(&of, "only strings can be parsed"),
    };
    match read::single(text.as_bytes()) {
        Ok(read) => Ok(read),
        Err(error) => fault(format!("{error} (while parsing '{text}')")),
    }
}

/// @param of: a number, or a string that says one.
fn tonumber(of: Val) -> Res {
    if of.number().is_some() {
        return Ok(of);
    }
    if of.text().is_some() {
        let read = fromjson(of.clone())?;
        if read.number().is_some() {
            return Ok(read);
        }
    }
    unfit(&of, "cannot be parsed as a number")
}

/// @param of: a boolean, or a string that says one.
fn toboolean(of: Val) -> Res {
    match &of {
        Val::Bool(_) => Ok(of),
        Val::Str(text) if text.as_str() == "true" => Ok(Val::Bool(true)),
        Val::Str(text) if text.as_str() == "false" => Ok(Val::Bool(false)),
        _ => unfit(&of, "cannot be parsed as a boolean"),
    }
}

/// @param of: a value. @returns it with the other sign. A number that jq keeps as written keeps its digits, as since jq 1.8.
pub(super) fn negate(of: Val) -> Res {
    if let Val::Literal(literal) = &of {
        return Ok(literal.negated());
    }
    match of.number() {
        Some(number) => Ok(Val::Num(-number)),
        None => unfit(&of, "cannot be negated"),
    }
}

/// @param of: a value. @param run: what to do with the number it is.
fn numeric(of: &Val, run: fn(f64) -> f64) -> Res {
    match of.number() {
        Some(number) => Ok(Val::Num(run(number))),
        None => unfit(of, "number required"),
    }
}

/// @param one: a value. @param other: another. @param run: what to do with the numbers they are.
fn numerics(one: &Val, other: &Val, run: fn(f64, f64) -> f64) -> Res {
    match (one.number(), other.number()) {
        (None, _) => unfit(one, "number required"),
        (_, None) => unfit(other, "number required"),
        (Some(one), Some(other)) => Ok(Val::Num(run(one, other))),
    }
}

/// @param of: a value. @param run: takes the number it is apart.
fn halves(of: &Val, run: fn(f64) -> (f64, f64)) -> Res {
    let Some(number) = of.number() else { return unfit(of, "number required") };
    let (one, other) = run(number);
    Ok(Val::from(vec![Val::Num(one), Val::Num(other)]))
}

/// @param number: a number. @returns the power of two it is of, as C's `logb` gives it.
fn logb(number: f64) -> f64 {
    if number == 0.0 {
        f64::NEG_INFINITY
    } else if number.is_infinite() {
        f64::INFINITY
    } else if number.is_nan() {
        number
    } else {
        f64::from(libm::ilogb(number))
    }
}

/// @param number: a number. @param by: how many powers of two to move it.
fn scaled(number: f64, by: f64) -> f64 {
    libm::scalbn(number, by.clamp(-100_000.0, 100_000.0) as i32)
}

/// @param number: a number. @returns it between 1 and 2, as C's `significand` gives it.
fn significand(number: f64) -> f64 {
    if number == 0.0 || !number.is_finite() { number } else { libm::scalbn(number, -libm::ilogb(number)) }
}

/// @param number: a number. @returns ten to its power.
fn exp10(number: f64) -> f64 {
    10f64.powf(number)
}

/// @param number: a number. @returns a part below one, and the power of two it is to be taken with.
fn frexp(number: f64) -> (f64, f64) {
    let (part, power) = libm::frexp(number);
    (part, f64::from(power))
}

/// @param number: a number. @returns what stands behind its point, and what before.
fn modf(number: f64) -> (f64, f64) {
    let whole = number.trunc();
    (if number.is_infinite() { 0f64.copysign(number) } else { (number - whole).copysign(number) }, whole)
}

/// @param number: a number. @returns the logarithm of its gamma, and the sign of that.
fn lgamma_r(number: f64) -> (f64, f64) {
    let (value, sign) = libm::lgamma_r(number);
    (value, f64::from(sign))
}

/// @param one: a number. @param other: another. @returns what is left after dividing them.
fn fmod(one: f64, other: f64) -> f64 {
    one % other
}

/// @param number: a number. @param by: how many powers of two to move it; unlike `ldexp` it takes no part of one.
fn scalb(number: f64, by: f64) -> f64 {
    if by.is_finite() && by.fract() != 0.0 { f64::NAN } else { scaled(number, by) }
}

/// @param order: which of the functions. @param number: a number. @returns Bessel's function of the first kind.
fn jn(order: f64, number: f64) -> f64 {
    libm::jn(order as i32, number)
}

/// @param order: which of the functions. @param number: a number. @returns Bessel's function of the second kind.
fn yn(order: f64, number: f64) -> f64 {
    libm::yn(order as i32, number)
}

/// @param _: not used. @param one: a number. @param two: what it is taken with. @param three: what is added.
fn fma(_: Val, one: Val, two: Val, three: Val) -> Res {
    match (one.number(), two.number(), three.number()) {
        (Some(one), Some(two), Some(three)) => Ok(Val::Num(one.mul_add(two, three))),
        (None, ..) => unfit(&one, "number required"),
        (_, None, _) => unfit(&two, "number required"),
        _ => unfit(&three, "number required"),
    }
}

/// @param one: a character. @returns what stands for it in a field of TSV, if not itself.
fn tsv_escape(one: char) -> Option<&'static str> {
    match one {
        '\t' => Some("\\t"),
        '\r' => Some("\\r"),
        '\n' => Some("\\n"),
        '\\' => Some("\\\\"),
        _ => None,
    }
}

/// @param one: a character. @returns what stands for it in a field of CSV, if not itself.
fn csv_escape(one: char) -> Option<&'static str> {
    (one == '"').then_some("\"\"")
}

/// @param one: a character. @returns what stands for it in quotes of a shell, if not itself.
fn shell_escape(one: char) -> Option<&'static str> {
    (one == '\'').then_some("'\\''")
}

/// @param one: a character. @returns what stands for it in HTML, if not itself.
fn html_escape(one: char) -> Option<&'static str> {
    match one {
        '&' => Some("&amp;"),
        '<' => Some("&lt;"),
        '>' => Some("&gt;"),
        '\'' => Some("&apos;"),
        '"' => Some("&quot;"),
        _ => None,
    }
}

/// @param out: where to write. @param text: a string. @param escape: what to write for a character, if not itself; every format has `\0` for a NUL.
fn escaped(out: &mut String, text: &str, escape: fn(char) -> Option<&'static str>) {
    let mut from = 0;
    for (at, one) in text.char_indices() {
        if let Some(instead) = if one == '\0' { Some("\\0") } else { escape(one) } {
            out.push_str(&text[from..at]);
            out.push_str(instead);
            from = at + one.len_utf8();
        }
    }
    out.push_str(&text[from..]);
}

/// @param of: an array. @param tabs: whether as TSV, not CSV.
fn row(of: &Val, tabs: bool) -> Res {
    let Val::Arr(list) = of else {
        return unfit(of, if tabs { "cannot be tsv-formatted, only array" } else { "cannot be csv-formatted, only array" });
    };
    let mut out = String::new();
    for (at, item) in list.iter().enumerate() {
        if at > 0 {
            out.push(if tabs { '\t' } else { ',' });
        }
        match item {
            Val::Null => {}
            Val::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
            Val::Num(_) | Val::Literal(_) if item.number().is_some_and(f64::is_nan) => {}
            Val::Num(_) | Val::Literal(_) => out.push_str(&item.json()),
            Val::Str(text) if tabs => escaped(&mut out, text.as_str(), tsv_escape),
            Val::Str(text) => {
                out.push('"');
                escaped(&mut out, text.as_str(), csv_escape);
                out.push('"');
            }
            Val::Arr(_) | Val::Obj(_) => return unfit(item, "is not valid in a csv row"),
        }
    }
    Ok(Val::from(out))
}

/// @param of: a value, or an array of them. @returns it as words for a shell.
fn quoted(of: &Val) -> Res {
    let one = [of.clone()];
    let list = if let Val::Arr(list) = of { &list[..] } else { &one[..] };
    let mut out = String::new();
    for (at, item) in list.iter().enumerate() {
        if at > 0 {
            out.push(' ');
        }
        match item {
            Val::Arr(_) | Val::Obj(_) => return unfit(item, "can not be escaped for shell"),
            Val::Str(text) => {
                out.push('\'');
                escaped(&mut out, text.as_str(), shell_escape);
                out.push('\'');
            }
            item => out.push_str(&item.json()),
        }
    }
    Ok(Val::from(out))
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// @param bytes: what to write in base 64.
fn base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        // @param at: one of the three bytes.
        let byte = |at: usize| u32::from(chunk.get(at).copied().unwrap_or(0));
        let code = byte(0) << 16 | byte(1) << 8 | byte(2);
        for digit in 0..4 {
            out.push(if digit > chunk.len() { '=' } else { char::from(BASE64[(code >> (18 - digit * 6) & 0x3F) as usize]) });
        }
    }
    out
}

/// @param of: a string in base 64. @returns what it stands for.
fn unbase64(of: &Val) -> Res {
    let text = of.text().unwrap_or_default();
    let mut out = Vec::with_capacity(text.len() / 4 * 3 + 2);
    let (mut code, mut count) = (0u32, 0);
    for byte in text.bytes() {
        let digit = match byte {
            b'=' => break,
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return unfit(of, "is not valid base64 data"),
        };
        code = code << 6 | u32::from(digit);
        count += 1;
        if count == 4 {
            out.extend_from_slice(&code.to_be_bytes()[1..]);
            (code, count) = (0, 0);
        }
    }
    match count {
        3 => out.extend_from_slice(&(code >> 2).to_be_bytes()[2..]),
        2 => out.push((code >> 4) as u8),
        1 => return unfit(of, "trailing base64 byte found"),
        _ => {}
    }
    Ok(Val::from(read::lossy(&out)))
}

/// @param of: a string with `%XX` in it. @returns what it stands for.
fn unescaped(of: &Val) -> Res {
    let text = of.text().unwrap_or_default().as_bytes();
    let mut out = Vec::with_capacity(text.len());
    let mut at = 0;
    while at < text.len() {
        if text[at] != b'%' {
            out.push(text[at]);
            at += 1;
            continue;
        }
        let &[high, low, ..] = &text[at + 1..] else { return unfit(of, "is not a valid uri encoding") };
        let (Some(high), Some(low)) = (char::from(high).to_digit(16), char::from(low).to_digit(16)) else {
            return unfit(of, "is not a valid uri encoding");
        };
        out.push((high << 4 | low) as u8);
        at += 3;
    }
    match String::from_utf8(out) {
        Ok(text) => Ok(Val::from(text)),
        Err(_) => unfit(of, "is not a valid uri encoding"),
    }
}

/// @param format: what stands behind the `@`. @param of: a value. @returns it in that format.
pub(super) fn format(format: &Format, of: Val) -> Res {
    match format {
        Format::Text => tostring(of),
        Format::Json => Ok(Val::from(of.json())),
        Format::Csv => row(&of, false),
        Format::Tsv => row(&of, true),
        Format::Sh => quoted(&of),
        Format::Html => {
            let of = tostring(of)?;
            let mut out = String::new();
            escaped(&mut out, of.text().unwrap_or_default(), html_escape);
            Ok(Val::from(out))
        }
        Format::Uri => {
            let of = tostring(of)?;
            let text = of.text().unwrap_or_default();
            let mut out = String::with_capacity(text.len());
            for byte in text.bytes() {
                if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
                    out.push(char::from(byte));
                } else {
                    let _ = write!(out, "%{byte:02X}");
                }
            }
            Ok(Val::from(out))
        }
        Format::Urid => unescaped(&tostring(of)?),
        Format::Base64 => Ok(Val::from(base64(tostring(of)?.text().unwrap_or_default().as_bytes()))),
        Format::Base64d => unbase64(&tostring(of)?),
        Format::Unknown(name) => fault(format!("{name} is not a valid format")),
    }
}

/// @param of: a value. @param name: a format, without its `@`.
fn format_by_name(of: Val, name: Val) -> Res {
    match name.text() {
        Some(name) => format(&Format::of(name), of),
        None => unfit(&name, "is not a valid format"),
    }
}

/// @param of: a value. @param part: what it may start with. @returns whether both are strings and it does.
fn starts(of: &Val, part: &Val) -> bool {
    matches!((of.text(), part.text()), (Some(of), Some(part)) if of.starts_with(part))
}

/// @param of: a value. @param part: what it may end with. @returns whether both are strings and it does.
fn ends(of: &Val, part: &Val) -> bool {
    matches!((of.text(), part.text()), (Some(of), Some(part)) if of.ends_with(part))
}

/// @param of: a value. @param part: what to take off its start.
fn trim_start(of: Val, part: &Val) -> Val {
    if starts(&of, part) { Val::from(&of.text().unwrap_or_default()[part.text().map_or(0, str::len)..]) } else { of }
}

/// @param of: a value. @param part: what to take off its end.
fn trim_end(of: Val, part: &Val) -> Val {
    if !ends(&of, part) {
        return of;
    }
    let text = of.text().unwrap_or_default();
    Val::from(&text[..text.len() - part.text().map_or(0, str::len)])
}

/// @param of: a value. @param key: a key or index. @returns whether it has that.
fn has_key(of: Val, key: Val) -> Res {
    Ok(Val::Bool(has(&of, &key)?))
}

/// @param key: a key or index. @param of: a value. @returns whether it has that.
fn is_in(key: Val, of: Val) -> Res {
    has_key(of, key)
}

/// @param of: where to look. @param part: what for.
fn holds(of: Val, part: Val) -> Res {
    if of.kind() != part.kind() || (matches!(of, Val::Bool(_)) && !equal(&of, &part)) {
        return mismatch(&of, &part, "cannot have their containment checked");
    }
    Ok(Val::Bool(contains(&of, &part)?))
}

/// @param part: what to look for. @param of: where.
fn inside(part: Val, of: Val) -> Res {
    holds(of, part)
}

/// @param of: a value. @returns the opposite of what it counts as.
fn not(of: Val) -> Res {
    Ok(Val::Bool(!of.truthy()))
}

/// @param of: a value. @returns the name of its type.
fn kind(of: Val) -> Res {
    Ok(Val::from(of.kind()))
}

/// @param of: a value. @returns the JSON of it, as a string.
fn tojson(of: Val) -> Res {
    Ok(Val::from(of.json()))
}

/// @param of: a string. @param part: what it may start with.
fn startswith(of: Val, part: Val) -> Res {
    if of.text().is_none() || part.text().is_none() {
        return fault("startswith() requires string inputs");
    }
    Ok(Val::Bool(starts(&of, &part)))
}

/// @param of: a string. @param part: what it may end with.
fn endswith(of: Val, part: Val) -> Res {
    if of.text().is_none() || part.text().is_none() {
        return fault("endswith() requires string inputs");
    }
    Ok(Val::Bool(ends(&of, &part)))
}

/// @param of: a value. @param part: what to take off its start.
fn ltrimstr(of: Val, part: Val) -> Res {
    Ok(trim_start(of, &part))
}

/// @param of: a value. @param part: what to take off its end.
fn rtrimstr(of: Val, part: Val) -> Res {
    Ok(trim_end(of, &part))
}

/// @param of: a string. @param part: what to take off both its ends.
fn trimstr(of: Val, part: Val) -> Res {
    if of.text().is_none() || part.text().is_none() {
        return fault("startswith() requires string inputs");
    }
    Ok(trim_end(trim_start(of, &part), &part))
}

/// @param of: a string. @param separator: what stands between its parts.
fn split_text(of: Val, separator: Val) -> Res {
    match (of.text(), separator.text()) {
        (Some(of), Some(separator)) => Ok(split(of, separator)),
        _ => fault("split input and separator must be strings"),
    }
}

/// @param of: a string. @returns how many bytes it has.
fn utf8bytelength(of: Val) -> Res {
    match of.text() {
        Some(text) => Ok(Val::from(text.len())),
        None => unfit(&of, "only strings have UTF-8 byte length"),
    }
}

/// @param of: a value. @param path: a path in it. @param value: what to put there.
fn setpath(of: Val, path: Val, value: Val) -> Res {
    match &path {
        Val::Arr(keys) => set_path(of, keys, value),
        _ => fault("Path must be specified as an array"),
    }
}

/// @param of: a value. @param paths: paths in it. @returns it without what they lead to.
fn delpaths(of: Val, paths: Val) -> Res {
    delete_paths(of, &paths)
}

/// @param _: not used.
fn infinite(_: Val) -> Res {
    Ok(Val::Num(f64::INFINITY))
}

/// @param _: not used.
fn nan(_: Val) -> Res {
    Ok(Val::Num(f64::NAN))
}

/// @param of: a value. @returns whether it is an infinite number.
fn isinfinite(of: Val) -> Res {
    Ok(Val::Bool(of.number().is_some_and(f64::is_infinite)))
}

/// @param of: a value. @returns whether it is no number, for one that is.
fn isnan(of: Val) -> Res {
    Ok(Val::Bool(of.number().is_some_and(f64::is_nan)))
}

/// @param of: a value. @returns whether it is a number with all its digits.
fn isnormal(of: Val) -> Res {
    Ok(Val::Bool(of.number().is_some_and(f64::is_normal)))
}

/// @param of: a value. @returns whether it is a number that has an end.
fn isfinite(of: Val) -> Res {
    Ok(Val::Bool(!of.number().is_none_or(f64::is_infinite)))
}

/// @param of: a number. @returns it without its sign.
fn abs(of: Val) -> Res {
    let below = match &of {
        Val::Literal(literal) => literal.is_negative(),
        _ => compare(&of, &Val::Num(0.0)).is_lt(),
    };
    if below { negate(of) } else { Ok(of) }
}

/// @param _: not used. @returns that lajush does have it.
fn yes(_: Val) -> Res {
    Ok(Val::Bool(true))
}

/// @param _: not used. @returns that there is none.
fn none(_: Val) -> Res {
    Ok(Val::Null)
}

/// @param _: not used. @returns the names of all functions, with how many arguments they take.
fn builtins(_: Val) -> Res {
    let mut known: Vec<(&str, usize)> = WRITTEN.to_vec();
    for (name, function) in FUNCTIONS {
        known.push((name, function.arity()));
    }
    for (name, arity, _) in SPECIALS {
        known.push((name, *arity));
    }
    for (name, arity, _) in LIBRARY {
        known.push((name, *arity));
    }
    let mut names = Vec::new();
    for (name, arity) in known {
        if !name.starts_with('_') {
            names.push(format!("{name}/{arity}"));
        }
    }
    names.sort();
    Ok(Val::from(names.into_iter().map(Val::from).collect::<Vec<_>>()))
}

use Function::{Halves, Number, Numbers, One, Three, Two, Zero};

/// Functions of values.
static FUNCTIONS: &[(&str, Function)] = &[
    ("length", Zero(length)),
    ("not", Zero(not)),
    ("keys", Zero(keys)),
    ("keys_unsorted", Zero(keys_unsorted)),
    ("has", One(has_key)),
    ("in", One(is_in)),
    ("contains", One(holds)),
    ("inside", One(inside)),
    ("type", Zero(kind)),
    ("tostring", Zero(tostring)),
    ("tonumber", Zero(tonumber)),
    ("toboolean", Zero(toboolean)),
    ("tojson", Zero(tojson)),
    ("fromjson", Zero(fromjson)),
    ("to_entries", Zero(to_entries)),
    ("from_entries", Zero(from_entries)),
    ("add", Zero(add)),
    ("flatten", Zero(flatten_all)),
    ("flatten", One(flatten)),
    ("reverse", Zero(reverse)),
    ("join", One(join)),
    ("indices", One(indices_of)),
    ("index", One(index)),
    ("rindex", One(rindex)),
    ("_strindices", One(indices_of)),
    ("startswith", One(startswith)),
    ("endswith", One(endswith)),
    ("ltrimstr", One(ltrimstr)),
    ("rtrimstr", One(rtrimstr)),
    ("trimstr", One(trimstr)),
    ("trim", Zero(trim)),
    ("ltrim", Zero(ltrim)),
    ("rtrim", Zero(rtrim)),
    ("split", One(split_text)),
    ("explode", Zero(explode)),
    ("implode", Zero(implode)),
    ("ascii_downcase", Zero(downcase)),
    ("ascii_upcase", Zero(upcase)),
    ("utf8bytelength", Zero(utf8bytelength)),
    ("sort", Zero(sort)),
    ("min", Zero(min)),
    ("max", Zero(max)),
    ("error", Zero(Err)),
    ("format", One(format_by_name)),
    ("setpath", Two(setpath)),
    ("delpaths", One(delpaths)),
    ("_negate", Zero(negate)),
    ("infinite", Zero(infinite)),
    ("nan", Zero(nan)),
    ("isinfinite", Zero(isinfinite)),
    ("isnan", Zero(isnan)),
    ("isnormal", Zero(isnormal)),
    ("isfinite", Zero(isfinite)),
    ("abs", Zero(abs)),
    ("have_decnum", Zero(yes)),
    ("have_literal_numbers", Zero(yes)),
    ("now", Zero(time::now)),
    ("gmtime", Zero(time::gmtime)),
    ("mktime", Zero(time::mktime)),
    ("builtins", Zero(builtins)),
    ("get_prog_origin", Zero(none)),
    ("get_jq_origin", Zero(none)),
    ("floor", Number(f64::floor)),
    ("ceil", Number(f64::ceil)),
    ("round", Number(f64::round)),
    ("trunc", Number(f64::trunc)),
    ("rint", Number(f64::round_ties_even)),
    ("nearbyint", Number(f64::round_ties_even)),
    ("sqrt", Number(f64::sqrt)),
    ("cbrt", Number(f64::cbrt)),
    ("fabs", Number(f64::abs)),
    ("exp", Number(f64::exp)),
    ("exp2", Number(f64::exp2)),
    ("exp10", Number(exp10)),
    ("pow10", Number(exp10)),
    ("expm1", Number(f64::exp_m1)),
    ("log", Number(f64::ln)),
    ("log2", Number(f64::log2)),
    ("log10", Number(f64::log10)),
    ("log1p", Number(f64::ln_1p)),
    ("logb", Number(logb)),
    ("significand", Number(significand)),
    ("sin", Number(f64::sin)),
    ("cos", Number(f64::cos)),
    ("tan", Number(f64::tan)),
    ("asin", Number(f64::asin)),
    ("acos", Number(f64::acos)),
    ("atan", Number(f64::atan)),
    ("sinh", Number(f64::sinh)),
    ("cosh", Number(f64::cosh)),
    ("tanh", Number(f64::tanh)),
    ("asinh", Number(libm::asinh)),
    ("acosh", Number(libm::acosh)),
    ("atanh", Number(libm::atanh)),
    ("erf", Number(libm::erf)),
    ("erfc", Number(libm::erfc)),
    ("gamma", Number(libm::lgamma)),
    ("lgamma", Number(libm::lgamma)),
    ("tgamma", Number(libm::tgamma)),
    ("j0", Number(libm::j0)),
    ("j1", Number(libm::j1)),
    ("y0", Number(libm::y0)),
    ("y1", Number(libm::y1)),
    ("frexp", Halves(frexp)),
    ("modf", Halves(modf)),
    ("lgamma_r", Halves(lgamma_r)),
    ("pow", Numbers(f64::powf)),
    ("atan2", Numbers(f64::atan2)),
    ("hypot", Numbers(f64::hypot)),
    ("fmod", Numbers(fmod)),
    ("fmin", Numbers(f64::min)),
    ("fmax", Numbers(f64::max)),
    ("fdim", Numbers(libm::fdim)),
    ("copysign", Numbers(f64::copysign)),
    ("remainder", Numbers(libm::remainder)),
    ("drem", Numbers(libm::remainder)),
    ("nextafter", Numbers(libm::nextafter)),
    ("nexttoward", Numbers(libm::nextafter)),
    ("ldexp", Numbers(scaled)),
    ("scalb", Numbers(scalb)),
    ("scalbln", Numbers(scaled)),
    ("jn", Numbers(jn)),
    ("yn", Numbers(yn)),
    ("fma", Three(fma)),
];

/// What the machine does, by name and number of arguments.
static SPECIALS: &[(&str, usize, Special)] = &[
    ("empty", 0, Special::Empty),
    ("recurse", 0, Special::Recurse),
    ("first", 1, Special::First),
    ("last", 1, Special::Last),
    ("limit", 2, Special::Limit),
    ("skip", 2, Special::Skip),
    ("nth", 2, Special::Nth),
    ("isempty", 1, Special::IsEmpty),
    ("any", 2, Special::Any),
    ("all", 2, Special::All),
    ("range", 1, Special::Range),
    ("range", 2, Special::Range),
    ("range", 3, Special::Range),
    ("path", 1, Special::Path),
    ("getpath", 1, Special::GetPath),
    ("del", 1, Special::Delete),
    ("sort_by", 1, Special::SortBy),
    ("group_by", 1, Special::GroupBy),
    ("unique_by", 1, Special::UniqueBy),
    ("min_by", 1, Special::MinBy),
    ("max_by", 1, Special::MaxBy),
    ("_match_impl", 3, Special::Match),
    ("env", 0, Special::Environment),
    ("input", 0, Special::Input),
    ("debug", 0, Special::Debug),
    ("stderr", 0, Special::Stderr),
    ("input_filename", 0, Special::File),
    ("get_search_list", 0, Special::Folders),
    ("modulemeta", 0, Special::Module),
    ("input_line_number", 0, Special::Line),
    ("halt", 0, Special::Halt),
    ("halt_error", 1, Special::Halt),
    ("localtime", 0, Special::Localtime),
    ("strptime", 1, Special::Strptime),
    ("strftime", 1, Special::Strftime),
    ("strflocaltime", 1, Special::Strflocaltime),
];

/// jq's own definitions of the rest, from jq 1.7.1 and for `add(f)` from 1.8.1, under the licence in `docs/licenses/jq.txt`.
static LIBRARY: &[(&str, usize, &str)] = &[
    ("recurse", 1, "def recurse(f): def r: ., (f | r); r;"),
    ("recurse", 2, "def recurse(f; cond): def r: ., (f | select(cond) | r); r;"),
    ("paths", 0, "def paths: path(recurse)|select(length > 0);"),
    ("paths", 1, "def paths(node_filter): path(recurse|select(node_filter))|select(length > 0);"),
    ("add", 1, "def add(f): reduce f as $x (null; . + $x);"),
    ("fromdateiso8601", 0, "def fromdateiso8601: strptime(\"%Y-%m-%dT%H:%M:%SZ\")|mktime;"),
    ("todateiso8601", 0, "def todateiso8601: strftime(\"%Y-%m-%dT%H:%M:%SZ\");"),
    ("fromdate", 0, "def fromdate: fromdateiso8601;"),
    ("todate", 0, "def todate: todateiso8601;"),
    ("match", 2, "def match(re; mode): _match_impl(re; mode; false)|.[];"),
    (
        "match",
        1,
        "def match($val): ($val|type) as $vt | if $vt == \"string\" then match($val; null)
         elif $vt == \"array\" and ($val | length) > 1 then match($val[0]; $val[1])
         elif $vt == \"array\" and ($val | length) > 0 then match($val[0]; null)
         else error( $vt + \" not a string or array\") end;",
    ),
    ("test", 2, "def test(re; mode): _match_impl(re; mode; true);"),
    (
        "test",
        1,
        "def test($val): ($val|type) as $vt | if $vt == \"string\" then test($val; null)
         elif $vt == \"array\" and ($val | length) > 1 then test($val[0]; $val[1])
         elif $vt == \"array\" and ($val | length) > 0 then test($val[0]; null)
         else error( $vt + \" not a string or array\") end;",
    ),
    (
        "capture",
        2,
        "def capture(re; mods): match(re; mods) |
         reduce ( .captures | .[] | select(.name != null) | { (.name) : .string } ) as $pair ({}; . + $pair);",
    ),
    (
        "capture",
        1,
        "def capture($val): ($val|type) as $vt | if $vt == \"string\" then capture($val; null)
         elif $vt == \"array\" and ($val | length) > 1 then capture($val[0]; $val[1])
         elif $vt == \"array\" and ($val | length) > 0 then capture($val[0]; null)
         else error( $vt + \" not a string or array\") end;",
    ),
    (
        "scan",
        2,
        "def scan($re; $flags): match($re; \"g\" + $flags) |
         if (.captures|length > 0) then [ .captures | .[] | .string ] else .string end;",
    ),
    ("scan", 1, "def scan($re): scan($re; null);"),
    ("_nwise", 1, "def _nwise($n): def n: if length <= $n then . else .[0:$n] , (.[$n:] | n) end; n;"),
    ("_nwise", 2, "def _nwise(a; $n): a | _nwise($n);"),
    (
        "splits",
        2,
        "def splits($re; flags): . as $s
         | [ match($re; \"g\" + flags) | (.offset, .offset + .length) ]
         | [0] + . +[$s|length] | _nwise(2) | $s[.[0]:.[1] ] ;",
    ),
    ("splits", 1, "def splits($re): splits($re; null);"),
    ("split", 2, "def split($re; flags): [ splits($re; flags) ];"),
    (
        "sub",
        3,
        "def sub($re; s; $flags): . as $in
         | (reduce match($re; $flags) as $edit ({result: [], previous: 0};
             $in[ .previous: ($edit | .offset) ] as $gap
             | [reduce ( $edit | .captures | .[] | select(.name != null) | { (.name) : .string } ) as $pair ({}; . + $pair) | s ] as $inserts
             | reduce range(0; $inserts|length) as $ix (.; .result[$ix] += $gap + $inserts[$ix])
             | .previous = ($edit | .offset + .length ) )
           | .result[] + $in[.previous:] )
         // $in;",
    ),
    ("sub", 2, "def sub($re; s): sub($re; s; \"\");"),
    ("gsub", 3, "def gsub($re; s; flags): sub($re; s; flags + \"g\");"),
    ("gsub", 2, "def gsub($re; s): sub($re; s; \"g\");"),
    ("while", 2, "def while(cond; update): def _while: if cond then ., (update | _while) else empty end; _while;"),
    ("until", 2, "def until(cond; next): def _until: if cond then . else (next|_until) end; _until;"),
    ("repeat", 1, "def repeat(exp): def _repeat: exp, _repeat; _repeat;"),
    ("inputs", 0, "def inputs: try repeat(input) catch if .==\"break\" then empty else error end;"),
    (
        "combinations",
        0,
        "def combinations: if length == 0 then [] else .[0][] as $x | (.[1:] | combinations) as $y | [$x] + $y end;",
    ),
    ("combinations", 1, "def combinations(n): . as $dot | [range(n) | $dot] | combinations;"),
    ("transpose", 0, "def transpose: [range(0; map(length)|max // 0) as $i | [.[][$i]]];"),
    (
        "truncate_stream",
        1,
        "def truncate_stream(stream): . as $n | null | stream | . as $input
         | if (.[0]|length) > $n then setpath([0];$input[0][$n:]) else empty end;",
    ),
    (
        "fromstream",
        1,
        "def fromstream(i): {x: null, e: false} as $init | foreach i as $i ($init
         ; if .e then $init else . end
         | if $i|length == 2
           then setpath([\"e\"]; $i[0]|length==0) | setpath([\"x\"]+$i[0]; $i[1])
           else setpath([\"e\"]; $i[0]|length==1) end
         ; if .e then .x else empty end);",
    ),
    (
        "tostream",
        0,
        "def tostream: path(def r: (.[]?|r), .; r) as $p | getpath($p) | reduce path(.[]?) as $q ([$p, .]; [$p+$q]);",
    ),
    (
        "bsearch",
        1,
        "def bsearch($target): if length == 0 then -1
         elif length == 1 then if $target == .[0] then 0 elif $target < .[0] then -1 else -2 end
         else . as $in | [0, length-1, null]
         | until( .[0] > .[1] ;
             if .[2] != null then (.[1] = -1)
             else ( ( (.[1] + .[0]) / 2 ) | floor ) as $mid | $in[$mid] as $monkey
             | if $monkey == $target then (.[2] = $mid)
               elif .[0] == .[1] then (.[1] = -1)
               elif $monkey < $target then (.[0] = ($mid + 1))
               else (.[1] = ($mid - 1)) end end )
         | if .[2] == null then if $in[ .[0] ] < $target then (-2 -.[0]) else (-1 -.[0]) end else .[2] end end;",
    ),
    (
        "walk",
        1,
        "def walk(f): def w: if type == \"object\" then map_values(w) elif type == \"array\" then map(w) else . end | f; w;",
    ),
    ("pick", 1, "def pick(pathexps): . as $in | reduce path(pathexps) as $a (null; setpath($a; $in|getpath($a)) );"),
    ("debug", 1, "def debug(msgs): (msgs | debug | empty), .;"),
    ("INDEX", 2, "def INDEX(stream; idx_expr): reduce stream as $row ({}; .[$row|idx_expr|tostring] = $row);"),
    ("INDEX", 1, "def INDEX(idx_expr): INDEX(.[]; idx_expr);"),
    ("JOIN", 2, "def JOIN($idx; idx_expr): [.[] | [., $idx[idx_expr]]];"),
    ("JOIN", 3, "def JOIN($idx; stream; idx_expr): stream | [., $idx[idx_expr]];"),
    ("JOIN", 4, "def JOIN($idx; stream; idx_expr; join_expr): stream | [., $idx[idx_expr]] | join_expr;"),
    ("IN", 1, "def IN(s): any(s == .; .);"),
    ("IN", 2, "def IN(src; s): any(src == s; .);"),
];

/// What the parser writes out where it stands; see `parse::Parser::written`.
static WRITTEN: &[(&str, usize)] = &[
    ("map", 1),
    ("map_values", 1),
    ("select", 1),
    ("with_entries", 1),
    ("error", 1),
    ("halt_error", 0),
    ("unique", 0),
    ("first", 0),
    ("last", 0),
    ("nth", 1),
    ("any", 0),
    ("any", 1),
    ("all", 0),
    ("all", 1),
    ("values", 0),
    ("nulls", 0),
    ("booleans", 0),
    ("numbers", 0),
    ("strings", 0),
    ("arrays", 0),
    ("objects", 0),
    ("iterables", 0),
    ("scalars", 0),
    ("normals", 0),
    ("finites", 0),
];

/// @param name: name of a function. @param arity: how many arguments it is called with.
pub(super) fn function(name: &str, arity: usize) -> Option<Function> {
    for (known, function) in FUNCTIONS {
        if *known == name && function.arity() == arity {
            return Some(*function);
        }
    }
    None
}

/// @param name: name of a function. @param arity: how many arguments it is called with.
pub(super) fn special(name: &str, arity: usize) -> Option<Special> {
    for (known, takes, special) in SPECIALS {
        if *known == name && *takes == arity {
            return Some(*special);
        }
    }
    None
}

/// @param name: name of a function. @param arity: how many arguments it is called with. @returns its name and jq's definition.
pub(super) fn library(name: &str, arity: usize) -> Option<(&'static str, &'static str)> {
    for (known, takes, definition) in LIBRARY {
        if *known == name && *takes == arity {
            return Some((known, definition));
        }
    }
    None
}
