//! awk's values: numbers, strings and strings from input that look like
//! numbers, with gawk's conversions between them and its `printf`.

use crate::cfmt::Spec;
use std::cmp::Ordering;
use std::rc::Rc;

/// A scalar value.
#[derive(Clone, Debug)]
pub(super) enum Value {
    /// Never assigned: both `""` and `0`.
    Uninit,
    Num(f64),
    Str(Rc<str>),
    /// Input (a field, `getline var`, `-v`, `split`): gawk's "strnum" when
    /// it looks like a number, compared as one, else a string. Whether it
    /// does is looked at only where that matters ([`Value::number`]), so a
    /// field that is only printed is never parsed (perf put that parse at
    /// about a tenth of `{print $2,$1}`).
    Input(Rc<str>),
}

impl Value {
    pub(super) fn str(s: &str) -> Value {
        Value::Str(Rc::from(s))
    }

    /// A value from input (a field, `getline var`, `-v`, `split`): a number
    /// if it looks like one.
    pub(super) fn input(s: Rc<str>) -> Value {
        Value::Input(s)
    }

    pub(super) fn num(&self) -> f64 {
        match self {
            Value::Uninit => 0.0,
            Value::Num(n) => *n,
            Value::Str(s) => str_to_num(s),
            Value::Input(s) => looks_numeric(s).unwrap_or_else(|| str_to_num(s)),
        }
    }

    /// The number, when this is one for comparing and sorting: never
    /// assigned (0), a number, or input that looks like one.
    pub(super) fn number(&self) -> Option<f64> {
        match self {
            Value::Uninit => Some(0.0),
            Value::Num(n) => Some(*n),
            Value::Str(_) => None,
            Value::Input(s) => looks_numeric(s),
        }
    }

    /// gawk's `typeof`.
    pub(super) fn type_name(&self) -> &'static str {
        match self {
            Value::Uninit => "untyped",
            Value::Num(_) => "number",
            Value::Str(_) => "string",
            Value::Input(s) if looks_numeric(s).is_some() => "strnum",
            Value::Input(_) => "string",
        }
    }

    /// The string, a number converted with `convfmt`.
    pub(super) fn text(&self, convfmt: &str) -> Rc<str> {
        match self {
            Value::Uninit => Rc::from(""),
            Value::Num(n) => Rc::from(num_to_str(*n, convfmt)),
            Value::Str(s) | Value::Input(s) => s.clone(),
        }
    }

    pub(super) fn truthy(&self) -> bool {
        match self {
            Value::Uninit => false,
            Value::Num(n) => *n != 0.0,
            Value::Str(s) => !s.is_empty(),
            Value::Input(s) => looks_numeric(s).map_or(!s.is_empty(), |n| n != 0.0),
        }
    }
}

/// How two values compare: as numbers when both are, else as strings.
pub(super) fn compare(a: &Value, b: &Value, convfmt: &str) -> Option<Ordering> {
    if let (Some(x), Some(y)) = (a.number(), b.number()) {
        return x.partial_cmp(&y);
    }
    Some(a.text(convfmt).as_bytes().cmp(b.text(convfmt).as_bytes()))
}

/// The number at the start of `s`, as `strtod` reads it (decimal only, as
/// gawk reads data); 0 if none.
pub(super) fn str_to_num(s: &str) -> f64 {
    let t = s.trim_start_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    let b = t.as_bytes();
    let mut i = 0;
    if matches!(b.first(), Some(b'+' | b'-')) {
        i += 1;
    }
    let rest = &t[i..];
    if rest.len() >= 3 && i == 1 {
        let word = rest[..3].to_ascii_lowercase();
        if word == "inf" {
            return if b[0] == b'-' { f64::NEG_INFINITY } else { f64::INFINITY };
        }
        if word == "nan" {
            return if b[0] == b'-' { -f64::NAN } else { f64::NAN };
        }
    }
    let digits = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    let mut any = i > digits;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        let frac = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        any |= i > frac;
    }
    if !any {
        return 0.0;
    }
    if i < b.len() && matches!(b[i], b'e' | b'E') {
        let mut j = i + 1;
        if j < b.len() && matches!(b[j], b'+' | b'-') {
            j += 1;
        }
        if j < b.len() && b[j].is_ascii_digit() {
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            i = j;
        }
    }
    t[..i].parse().unwrap_or(0.0)
}

/// The number `s` is, if all of it (but surrounding blanks) is one.
pub(super) fn looks_numeric(s: &str) -> Option<f64> {
    let t = s.trim_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    let b = t.as_bytes();
    if b.is_empty() {
        return None;
    }
    let mut i = usize::from(matches!(b[0], b'+' | b'-'));
    if b.len() == i + 3 && i == 1 {
        let word = t[1..].to_ascii_lowercase();
        if word == "inf" || word == "nan" {
            return Some(str_to_num(t));
        }
    }
    let start = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    let mut any = i > start;
    // A whole string of digits (with an optional sign) is the common
    // field: add it up directly instead of paying for the float parser
    // (F23: the parse was most of a field's number cost). At most 18
    // digits fit in a `u64`, and the `u64` to `f64` step rounds the exact
    // integer the same way the parser does, so longer strings fall
    // through to the parser below.
    if i == b.len() && any {
        let digits = &b[start..i];
        if digits.len() <= 18 {
            let mut n: u64 = 0;
            for &d in digits {
                n = n * 10 + u64::from(d - b'0');
            }
            let n = n as f64;
            return Some(if b[0] == b'-' { -n } else { n });
        }
    }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        let frac = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        any |= i > frac;
    }
    if !any {
        return None;
    }
    if i < b.len() && matches!(b[i], b'e' | b'E') {
        i += 1;
        if i < b.len() && matches!(b[i], b'+' | b'-') {
            i += 1;
        }
        let exp = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp {
            return None;
        }
    }
    (i == b.len()).then(|| t.parse().unwrap_or(0.0))
}

/// A number as text: an integer in full, anything else through `fmt`
/// (`CONVFMT` or `OFMT`).
pub(super) fn num_to_str(n: f64, fmt: &str) -> String {
    if n.is_nan() {
        return if n.is_sign_negative() { "-nan".into() } else { "+nan".into() };
    }
    if n.is_infinite() {
        return if n < 0.0 { "-inf".into() } else { "+inf".into() };
    }
    if n == n.trunc() {
        if n == 0.0 {
            return if n.is_sign_negative() { "-0".into() } else { "0".into() };
        }
        return format!("{n:.0}");
    }
    format(fmt, &[Value::Num(n)], fmt).unwrap_or_else(|_| format!("{n}"))
}

/// Why `printf` failed: gawk's fatal message.
pub(super) struct FormatError(pub(super) String);

/// gawk's `format_tree`: `fmt` filled from `args`.
pub(super) fn format(fmt: &str, args: &[Value], convfmt: &str) -> Result<String, FormatError> {
    let chars: Vec<char> = fmt.chars().collect();
    let mut out = String::new();
    let mut next = 0;
    let mut i = 0;
    let ran_out = |at: usize| {
        FormatError(format!("not enough arguments to satisfy format string\n\t`{fmt}'\n\t{}^ ran out for this one", " ".repeat(at)))
    };
    while i < chars.len() {
        let c = chars[i];
        if c != '%' {
            out.push(c);
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        if chars.get(i) == Some(&'%') {
            out.push('%');
            i += 1;
            continue;
        }
        let mut spec = Spec::default();
        while let Some(&f) = chars.get(i) {
            match f {
                '-' => spec.left = true,
                '+' => spec.plus = true,
                ' ' => spec.space = true,
                '#' => spec.alt = true,
                '0' => spec.zero = true,
                _ => break,
            }
            i += 1;
        }
        if chars.get(i) == Some(&'*') {
            let Some(arg) = args.get(next) else { return Err(ran_out(i)) };
            next += 1;
            let w = arg.num().trunc();
            if w < 0.0 {
                spec.left = true;
            }
            spec.width = w.abs() as usize;
            i += 1;
        } else {
            while let Some(d) = chars.get(i).and_then(|c| c.to_digit(10)) {
                spec.width = spec.width * 10 + d as usize;
                i += 1;
            }
        }
        if chars.get(i) == Some(&'.') {
            i += 1;
            if chars.get(i) == Some(&'*') {
                let Some(arg) = args.get(next) else { return Err(ran_out(i)) };
                next += 1;
                let p = arg.num().trunc();
                spec.precision = (p >= 0.0).then_some(p as usize);
                i += 1;
            } else {
                let mut p = 0;
                while let Some(d) = chars.get(i).and_then(|c| c.to_digit(10)) {
                    p = p * 10 + d as usize;
                    i += 1;
                }
                spec.precision = Some(p);
            }
        }
        // Length modifiers mean nothing to awk.
        while matches!(chars.get(i), Some('h' | 'l' | 'L' | 'q' | 'j' | 'z' | 't')) {
            i += 1;
        }
        let Some(&conv) = chars.get(i) else {
            out.extend(&chars[start..]);
            break;
        };
        if !"cdiouxXeEfFgGs".contains(conv) {
            out.extend(&chars[start..=i]);
            i += 1;
            continue;
        }
        let Some(arg) = args.get(next) else { return Err(ran_out(i)) };
        next += 1;
        i += 1;
        let piece = match conv {
            'c' => {
                let text = match arg {
                    Value::Num(n) => {
                        let code = n.trunc();
                        let c = if (0.0..1_114_112.0).contains(&code) { char::from_u32(code as u32) } else { None };
                        c.map(String::from).unwrap_or_default()
                    }
                    other => other.text(convfmt).chars().next().map(String::from).unwrap_or_default(),
                };
                spec.pad(text, false, 0)
            }
            'd' | 'i' => spec.int(arg.num()),
            'o' | 'u' | 'x' | 'X' => spec.unsigned(arg.num(), conv),
            'e' | 'E' | 'f' | 'F' | 'g' | 'G' => spec.float(arg.num(), conv),
            _ => {
                let text = arg.text(convfmt);
                let text: String = match spec.precision {
                    Some(p) => text.chars().take(p).collect(),
                    None => text.to_string(),
                };
                spec.pad(text, false, 0)
            }
        };
        out.push_str(&piece);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Input is a strnum only when the whole of it looks like a number, as
    /// gawk's `typeof` says, though that is decided only when asked.
    #[test]
    fn input_is_a_number_only_when_the_whole_of_it_looks_like_one() {
        let i = |s: &str| Value::input(Rc::from(s));
        for (s, kind, number, truthy) in [
            (" 12 ", "strnum", 12.0, true),
            ("1e3", "strnum", 1000.0, true),
            ("0", "strnum", 0.0, false),
            ("-0.0", "strnum", 0.0, false),
            ("12abc", "string", 12.0, true),
            ("abc", "string", 0.0, true),
            ("", "string", 0.0, false),
        ] {
            let v = i(s);
            assert_eq!((v.type_name(), v.num(), v.truthy()), (kind, number, truthy), "{s:?}");
            assert_eq!(v.number().is_some(), kind == "strnum", "{s:?}");
        }
        // As numbers when both look like one, else as text.
        assert_eq!(compare(&i("10"), &i(" 9"), ""), Some(Ordering::Greater));
        assert_eq!(compare(&i("10"), &i("9x"), ""), Some(Ordering::Less));
        assert_eq!(compare(&i("10"), &Value::Uninit, ""), Some(Ordering::Greater));
    }

    fn f(fmt: &str, args: &[Value]) -> String {
        format(fmt, args, "%.6g").unwrap_or_else(|e| e.0)
    }

    #[test]
    fn numbers_print_as_gawk_prints_them() {
        assert_eq!(num_to_str(1.0 / 3.0, "%.6g"), "0.333333");
        assert_eq!(num_to_str(1e6, "%.6g"), "1000000");
        assert_eq!(num_to_str(1e20, "%.6g"), "100000000000000000000");
        assert_eq!(num_to_str(0.1 + 0.2, "%.6g"), "0.3");
        assert_eq!(num_to_str(2.5, "%.6g"), "2.5");
        assert_eq!(num_to_str(1.23456, "%.2g"), "1.2");
        assert_eq!(num_to_str(1e-5, "%.6g"), "1e-05");
    }

    #[test]
    fn strings_read_as_strtod_reads_them() {
        assert_eq!(str_to_num("3x"), 3.0);
        assert_eq!(str_to_num("0x10"), 0.0);
        assert_eq!(str_to_num(" 1e2 "), 100.0);
        assert_eq!(str_to_num(".5"), 0.5);
        assert_eq!(str_to_num("e5"), 0.0);
        assert_eq!(looks_numeric(" 12 "), Some(12.0));
        assert_eq!(looks_numeric("1e"), None);
        assert_eq!(looks_numeric("."), None);
        assert_eq!(looks_numeric("0x11"), None);
        // Whole digit strings add up directly (F23 fast path), with the
        // same values the float parser gives, including the sign of -0.
        assert_eq!(looks_numeric("007"), Some(7.0));
        assert_eq!(looks_numeric("+42"), Some(42.0));
        assert_eq!(looks_numeric("-42"), Some(-42.0));
        assert!(looks_numeric("-0").unwrap().is_sign_negative());
        assert_eq!(looks_numeric("123456789012345678"), Some(123456789012345678.0));
        // Past 18 digits it falls back to the parser, which rounds the
        // same way; the values agree with a straight parse.
        assert_eq!(looks_numeric("1234567890123456789"), Some("1234567890123456789".parse().unwrap()));
        assert_eq!(looks_numeric("999999999999999999999999999999"), Some("999999999999999999999999999999".parse().unwrap()));
        assert_eq!(looks_numeric("12 "), Some(12.0));
        assert_eq!(Value::input(Rc::from("123")).num(), 123.0);
    }

    #[test]
    fn printf_matches_c() {
        let n = |v: f64| Value::Num(v);
        let s = Value::str;
        assert_eq!(f("%s|%5s|%-5s|%.2s", &[s("abc"), s("abc"), s("abc"), s("abc")]), "abc|  abc|abc  |ab");
        assert_eq!(f("%d|%5d|%-5d|%05d|%+d|% d", &[n(42.0), n(42.0), n(42.0), n(42.0), n(42.0), n(42.0)]), "42|   42|42   |00042|+42| 42");
        assert_eq!(
            f("%x %X %o %c %c %e %g %G", &[n(255.0), n(255.0), n(8.0), n(65.0), s("hello"), n(1234.5), n(0.0001), n(1e20)]),
            "ff FF 10 A h 1.234500e+03 0.0001 1E+20"
        );
        assert_eq!(f("%5.1f%%", &[n(99.44)]), " 99.4%");
        assert_eq!(f("%*d|%-*d|", &[n(4.0), n(7.0), n(3.0), n(8.0)]), "   7|8  |");
        assert_eq!(f("%i %u", &[n(-3.9), n(3.0)]), "-3 3");
        assert_eq!(f("%d %d", &[Value::input("0x11".into()), n(1e3)]), "0 1000");
        assert_eq!(f("%03d-%s", &[n(7.0), s("z")]), "007-z");
        assert_eq!(f("%.4f", &[n(2f64.sqrt())]), "1.4142");
        assert_eq!(f("%s\n", &[]), "not enough arguments to satisfy format string\n\t`%s\n'\n\t ^ ran out for this one");
    }
}
