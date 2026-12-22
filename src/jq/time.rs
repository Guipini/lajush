//! jq's dates: `gmtime`, `mktime`, `strptime`, `strftime` and their local kin, as the GNU C library does them under jq.

use std::fmt::Write as _;

use jiff::Timestamp;
use jiff::tz::TimeZone;

use super::value::{Res, Val, fault};

const DAY: i64 = 86_400;
/// How many days of a common year stand before each month.
const BEFORE: [i64; 13] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334, 365];
const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const MONTHS: [&str; 12] =
    ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];

/// A date taken apart, as C's `struct tm` has it but for the year, which is whole here.
#[derive(Clone, Copy, Default)]
struct Parts {
    year: i64,
    /// From 0.
    month: i64,
    day: i64,
    hour: i64,
    minute: i64,
    second: i64,
    weekday: i64,
    /// From 0.
    yearday: i64,
}

/// @param year: a year. @returns whether it has a 29 February.
fn leap(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

/// @param year: a year. @param month: from 0, below 13. @returns how many days of the year stand before the month.
fn days_before(year: i64, month: i64) -> i64 {
    BEFORE[month as usize] + i64::from(month > 1 && leap(year))
}

/// @param year: a year. @returns the days from 1970 to its start.
fn days_to(year: i64) -> i64 {
    let past = year - 1;
    365 * (year - 1970) + (past.div_euclid(4) - past.div_euclid(100) + past.div_euclid(400)) - 477
}

/// @param days: days since 1970. @returns the weekday, Sunday first.
fn weekday(days: i64) -> i64 {
    (days + 4).rem_euclid(7)
}

/// @param value: a number. @returns it as C casts it to an `int`.
fn int(value: f64) -> i64 {
    let whole = value.trunc();
    if (-2_147_483_648.0..=2_147_483_647.0).contains(&whole) { whole as i64 } else { i64::from(i32::MIN) }
}

impl Parts {
    /// @param seconds: seconds since 1970. @returns their parts, if C has room for the year.
    fn of(seconds: i64) -> Option<Self> {
        let (days, rest) = (seconds.div_euclid(DAY), seconds.rem_euclid(DAY));
        let mut year = 1970 + (days as f64 / 365.2425).floor() as i64;
        while days_to(year) > days {
            year -= 1;
        }
        while days_to(year + 1) <= days {
            year += 1;
        }
        i32::try_from(year - 1900).ok()?;
        let yearday = days - days_to(year);
        let month = (1..12).rev().find(|month| days_before(year, *month) <= yearday).unwrap_or(0);
        Some(Parts {
            year,
            month,
            day: yearday - days_before(year, month) + 1,
            hour: rest / 3600,
            minute: rest / 60 % 60,
            second: rest % 60,
            weekday: weekday(days),
            yearday,
        })
    }

    /// @returns the seconds since 1970, with every part that is too large carried over.
    fn seconds(&self) -> i64 {
        let year = self.year + self.month.div_euclid(12);
        let days = days_to(year) + days_before(year, self.month.rem_euclid(12)) + self.day - 1;
        days * DAY + self.hour * 3600 + self.minute * 60 + self.second
    }

    /// @param fraction: what to add to the seconds.
    fn value(&self, fraction: f64) -> Vec<Val> {
        let numbers = [self.year, self.month, self.day, self.hour, self.minute, self.second, self.weekday, self.yearday];
        let mut values: Vec<Val> = numbers.iter().map(|number| Val::Num(*number as f64)).collect();
        values[5] = Val::Num(self.second as f64 + fraction);
        values
    }

    /// @param values: an array as [`Parts::value`] gives it. @returns its parts, if all are numbers.
    fn from(values: &[Val]) -> Option<Self> {
        let mut numbers = [0; 8];
        for (at, number) in numbers.iter_mut().enumerate() {
            *number = int(values.get(at)?.number()?);
        }
        let [year, month, day, hour, minute, second, weekday, yearday] = numbers;
        Some(Parts { year, month, day, hour, minute, second, weekday, yearday })
    }
}

/// @param of: seconds since 1970. @param zone: whose time to give. @param name: jq's name of the function.
fn parted(of: &Val, zone: Option<&TimeZone>, name: &str) -> Res {
    let Some(seconds) = of.number() else { return fault(format!("{name}() requires numeric inputs")) };
    let whole = if seconds.is_nan() || seconds.abs() >= 9.3e18 { i64::MIN } else { seconds as i64 };
    let offset = zone.map_or(0, |zone| offset(zone, whole).0);
    match whole.checked_add(offset).and_then(Parts::of) {
        Some(parts) => Ok(Val::from(parts.value(seconds - seconds.floor()))),
        None => fault("error converting number of seconds since epoch to datetime"),
    }
}

/// @param zone: a time zone. @param seconds: seconds since 1970. @returns the seconds it is ahead then, and its name.
fn offset(zone: &TimeZone, seconds: i64) -> (i64, String) {
    let limits = (Timestamp::MIN.as_second(), Timestamp::MAX.as_second());
    let at = Timestamp::from_second(seconds.clamp(limits.0, limits.1)).unwrap_or(Timestamp::UNIX_EPOCH);
    let info = zone.to_offset_info(at);
    (i64::from(info.offset().seconds()), info.abbreviation().to_owned())
}

/// @param zone: a time zone. @param parts: a time there. @returns the seconds since 1970 then.
fn instant(zone: &TimeZone, parts: &Parts) -> i64 {
    let seconds = parts.seconds();
    let limits = (Timestamp::MIN.as_second(), Timestamp::MAX.as_second());
    let Some(here) = Timestamp::from_second(seconds).ok().filter(|_| (limits.0..=limits.1).contains(&seconds)) else {
        return seconds - offset(zone, seconds).0;
    };
    let there = zone.to_ambiguous_timestamp(TimeZone::UTC.to_datetime(here)).compatible();
    there.map_or_else(|_| seconds - offset(zone, seconds).0, Timestamp::as_second)
}

/// @param of: seconds since 1970. @returns their parts in UTC.
pub(super) fn gmtime(of: Val) -> Res {
    parted(&of, None, "gmtime")
}

/// @param of: seconds since 1970. @param zone: the local time zone. @returns their parts there.
pub(super) fn localtime(of: &Val, zone: &TimeZone) -> Res {
    parted(of, Some(zone), "localtime")
}

/// @param of: the parts of a time in UTC. @returns its seconds since 1970. C has no way to tell the second before 1970 from a failure.
pub(super) fn mktime(of: Val) -> Res {
    let Val::Arr(values) = &of else { return fault("mktime requires array inputs") };
    match Parts::from(values) {
        Some(parts) if parts.seconds() == -1 => fault("invalid gmtime representation"),
        Some(parts) => Ok(Val::Num(parts.seconds() as f64)),
        None => fault("mktime requires parsed datetime inputs"),
    }
}

/// @param _: not used. @returns the seconds since 1970, to the microsecond.
pub(super) fn now(_: Val) -> Res {
    Ok(Val::Num(Timestamp::now().as_microsecond() as f64 / 1_000_000.0))
}

/// @param of: seconds or parts of a time. @param format: how to write them. @param zone: the local time zone.
/// @param local: whether the time is a local one, not one in UTC. The C library fails for a text of no length, and jq has room for 100 bytes more than the format.
pub(super) fn write(of: &Val, format: &Val, zone: &TimeZone, local: bool) -> Res {
    let name = if local { "strflocaltime/1" } else { "strftime/1" };
    let parted = match of {
        Val::Num(_) | Val::Literal(_) if local => localtime(of, zone)?,
        Val::Num(_) | Val::Literal(_) => gmtime(of.clone())?,
        Val::Arr(_) => of.clone(),
        _ => return fault(format!("{name} requires parsed datetime inputs")),
    };
    let Some(format) = format.text() else { return fault(format!("{name} requires a string format")) };
    let Val::Arr(values) = &parted else { return Ok(parted) };
    let Some(parts) = Parts::from(values) else { return fault(format!("{name} requires parsed datetime inputs")) };
    let instant = match of.number() {
        Some(seconds) if local => seconds as i64,
        _ => instant(zone, &parts),
    };
    let (ahead, zone) = if local { offset(zone, instant) } else { (0, "UTC".to_owned()) };
    let mut out = String::new();
    Writer { parts, instant, ahead, zone }.run(format, false, &mut out);
    if out.is_empty() || out.len() >= format.len() + 100 {
        return fault(format!("{name}: unknown system failure"));
    }
    Ok(Val::from(out))
}

/// What `strftime` writes from.
struct Writer {
    parts: Parts,
    instant: i64,
    /// How many seconds the zone is ahead of UTC.
    ahead: i64,
    zone: String,
}

/// The flags, the width and the letter case of one `%` conversion.
#[derive(Clone, Copy, Default)]
struct Shape {
    pad: Option<u8>,
    width: usize,
    upper: bool,
    change: bool,
}

impl Shape {
    /// @param out: where to write. @param text: a text to put in shape.
    fn text(self, out: &mut String, text: &str) {
        let missing = self.width.saturating_sub(text.len());
        out.extend(std::iter::repeat_n(if self.pad == Some(b'0') { '0' } else { ' ' }, missing));
        if self.upper { out.push_str(&text.to_ascii_uppercase()) } else { out.push_str(text) }
    }

    /// @param out: where to write. @param number: a number to put in shape. @param digits: how many it has at least. @param pad: what fills them up.
    /// Without its zeros it still is as wide as asked for.
    fn number(self, out: &mut String, number: i64, digits: usize, pad: u8) {
        let pad = self.pad.unwrap_or(pad);
        let sign = if number < 0 { "-" } else { "" };
        let text = number.unsigned_abs().to_string();
        let missing = digits.max(self.width).saturating_sub(sign.len() + text.len());
        match pad {
            b'0' => {
                out.push_str(sign);
                out.extend(std::iter::repeat_n('0', missing));
            }
            _ => {
                let missing = if pad == b'-' { self.width.saturating_sub(sign.len() + text.len()) } else { missing };
                out.extend(std::iter::repeat_n(' ', missing));
                out.push_str(sign);
            }
        }
        out.push_str(&text);
    }
}

impl Writer {
    /// @returns the year and the number of the ISO 8601 week.
    fn week(&self) -> (i64, i64) {
        // @param yearday: day of a year. @returns the days since the Monday of its first ISO week.
        let since = |yearday: i64| yearday - (yearday - self.parts.weekday + 382).rem_euclid(7) + 3;
        let year = self.parts.year;
        let days = since(self.parts.yearday);
        if days < 0 {
            let days = since(self.parts.yearday + 365 + i64::from(leap(year - 1)));
            return (year - 1, days / 7 + 1);
        }
        let next = since(self.parts.yearday - 365 - i64::from(leap(year)));
        if next >= 0 { (year + 1, next / 7 + 1) } else { (year, days / 7 + 1) }
    }

    /// @param format: how to write the time. @param upper: whether in capitals. @param out: where to write.
    /// What the C library does not know stays as it stands.
    fn run(&self, format: &str, upper: bool, out: &mut String) {
        let mut rest = format;
        while let Some(at) = rest.find('%') {
            out.push_str(&rest[..at]);
            let spec = &rest[at + 1..];
            let mut shape = Shape { upper, ..Shape::default() };
            let mut end = 0;
            for flag in spec.bytes() {
                match flag {
                    b'_' | b'-' | b'0' => shape.pad = Some(flag),
                    b'^' => shape.upper = true,
                    b'#' => shape.change = true,
                    _ => break,
                }
                end += 1;
            }
            let digits = spec[end..].bytes().take_while(u8::is_ascii_digit).count();
            shape.width = spec[end..end + digits].parse::<usize>().unwrap_or(0).min(format.len() + 100);
            end += digits;
            let modifier = spec[end..].bytes().next().filter(|byte| matches!(byte, b'E' | b'O'));
            end += usize::from(modifier.is_some());
            let one = spec[end..].chars().next();
            let fits = match (modifier, one) {
                (_, None) => false,
                (Some(b'E'), Some(one)) => "CcxXyY%".contains(one),
                (Some(_), Some(one)) => "deHkIlmMSuUVwWyBb%".contains(one),
                (None, Some(_)) => true,
            };
            end += one.map_or(0, char::len_utf8);
            if !fits || !one.is_some_and(|one| self.convert(one, shape, out)) {
                out.push_str(&rest[at..at + 1 + end]);
            }
            rest = &spec[end..];
        }
        out.push_str(rest);
    }

    /// @param one: letter of the conversion. @param shape: its flags. @param out: where to write. @returns whether there is such a conversion.
    fn convert(&self, one: char, shape: Shape, out: &mut String) -> bool {
        let parts = &self.parts;
        // @param names: names by number. @param at: which one. @param length: how much of it.
        let named = |names: &[&'static str], at: i64, length: usize| {
            usize::try_from(at).ok().and_then(|at| names.get(at)).map_or("?", |name| &name[..length.min(name.len())])
        };
        // @param format: what the conversion stands for. @param out: where to write.
        let whole = |format: &str, out: &mut String| {
            let mut text = String::new();
            self.run(format, shape.upper, &mut text);
            shape.text(out, &text);
        };
        let hour = if parts.hour > 12 {
            parts.hour - 12
        } else if parts.hour == 0 {
            12
        } else {
            parts.hour
        };
        let half = if parts.hour > 11 { "PM" } else { "AM" };
        let raised = Shape { upper: shape.upper || shape.change, ..shape };
        match one {
            '%' => shape.text(out, "%"),
            'n' => shape.text(out, "\n"),
            't' => shape.text(out, "\t"),
            'a' => raised.text(out, named(&DAYS, parts.weekday, 3)),
            'A' => raised.text(out, named(&DAYS, parts.weekday, 9)),
            'b' | 'h' => raised.text(out, named(&MONTHS, parts.month, 3)),
            'B' => raised.text(out, named(&MONTHS, parts.month, 9)),
            'c' => whole("%a %b %e %H:%M:%S %Y", out),
            'D' | 'x' => whole("%m/%d/%y", out),
            'F' => whole("%Y-%m-%d", out),
            'r' => whole("%I:%M:%S %p", out),
            'R' => whole("%H:%M", out),
            'T' | 'X' => whole("%H:%M:%S", out),
            'C' => shape.number(out, parts.year.div_euclid(100), 2, b'0'),
            'd' => shape.number(out, parts.day, 2, b'0'),
            'e' => shape.number(out, parts.day, 2, b'_'),
            'g' => shape.number(out, self.week().0.rem_euclid(100), 2, b'0'),
            'G' => shape.number(out, self.week().0, 1, b'0'),
            'H' => shape.number(out, parts.hour, 2, b'0'),
            'I' => shape.number(out, hour, 2, b'0'),
            'j' => shape.number(out, parts.yearday + 1, 3, b'0'),
            'k' => shape.number(out, parts.hour, 2, b'_'),
            'l' => shape.number(out, hour, 2, b'_'),
            'm' => shape.number(out, parts.month + 1, 2, b'0'),
            'M' => shape.number(out, parts.minute, 2, b'0'),
            'p' if shape.change => shape.text(out, &half.to_ascii_lowercase()),
            'p' => shape.text(out, half),
            'P' => Shape { upper: false, ..shape }.text(out, &half.to_ascii_lowercase()),
            's' => shape.number(out, self.instant, 1, b'0'),
            'S' => shape.number(out, parts.second, 2, b'0'),
            'u' => shape.number(out, (parts.weekday - 1).rem_euclid(7) + 1, 1, b'0'),
            'U' => shape.number(out, (parts.yearday - parts.weekday + 7) / 7, 2, b'0'),
            'V' => shape.number(out, self.week().1, 2, b'0'),
            'w' => shape.number(out, parts.weekday, 1, b'0'),
            'W' => shape.number(out, (parts.yearday - (parts.weekday - 1).rem_euclid(7) + 7) / 7, 2, b'0'),
            'y' => shape.number(out, parts.year.rem_euclid(100), 2, b'0'),
            'Y' => shape.number(out, parts.year, 1, b'0'),
            'z' => {
                shape.text(out, if self.ahead < 0 { "-" } else { "+" });
                let minutes = self.ahead.abs() / 60;
                shape.number(out, minutes / 60 * 100 + minutes % 60, 4, b'0');
            }
            'Z' if shape.change => shape.text(out, &self.zone.to_ascii_lowercase()),
            'Z' => shape.text(out, &self.zone),
            _ => return false,
        }
        true
    }
}

/// What `strptime` has read so far.
#[derive(Default)]
struct Reader<'a> {
    rest: &'a str,
    parts: Parts,
    afternoon: bool,
    twelve: bool,
    century: Option<i64>,
    /// Whether the year stood as two digits, which a century completes.
    short_year: bool,
    /// Whether anything was read that the weekday and the day of the year follow from.
    dated: bool,
    has_month: bool,
    has_day: bool,
    has_weekday: bool,
    has_yearday: bool,
    /// The week, and on which weekday weeks start.
    week: Option<(i64, i64)>,
}

impl Reader<'_> {
    fn skip_spaces(&mut self) {
        self.rest = self.rest.trim_start_matches(|one: char| one.is_ascii_whitespace() || one == '\u{B}');
    }

    /// @param least: smallest number that fits. @param most: largest. @param digits: how many it may have.
    fn number(&mut self, least: i64, most: i64, digits: usize) -> Option<i64> {
        self.rest = self.rest.trim_start_matches(' ');
        let mut number = 0;
        let mut count = 0;
        for byte in self.rest.bytes().take(digits) {
            if !byte.is_ascii_digit() || (count > 0 && number * 10 > most) {
                break;
            }
            number = number * 10 + i64::from(byte - b'0');
            count += 1;
        }
        self.rest = &self.rest[count..];
        (count > 0 && (least..=most).contains(&number)).then_some(number)
    }

    /// @param names: names that may come, whole or their first three letters. @returns which one did.
    fn name(&mut self, names: &[&str]) -> Option<i64> {
        for (at, name) in names.iter().enumerate() {
            for name in [name, &name[..3]] {
                if self.accept(name) {
                    return Some(at as i64);
                }
            }
        }
        None
    }

    /// @param text: what may come, in any letter case. @returns whether it did, and was used up.
    fn accept(&mut self, text: &str) -> bool {
        let here = self.rest.get(..text.len()).is_some_and(|start| start.eq_ignore_ascii_case(text));
        if here {
            self.rest = &self.rest[text.len()..];
        }
        here
    }

    /// @param format: how the time is written. @param zone: the local time zone. @returns `None` if the text does not fit.
    /// glibc passes over the flags of `strftime`.
    fn run(&mut self, format: &str, zone: &TimeZone) -> Option<()> {
        let mut letters = format.chars();
        while let Some(one) = letters.next() {
            if one.is_ascii_whitespace() || one == '\u{B}' {
                self.skip_spaces();
                continue;
            }
            if one != '%' {
                self.rest = self.rest.strip_prefix(one)?;
                continue;
            }
            let mut one = letters.next()?;
            while matches!(one, '-' | '_' | '0' | '^' | '#') {
                one = letters.next()?;
            }
            if one == 'E' || one == 'O' {
                one = letters.next()?;
            }
            self.convert(one, zone)?;
        }
        Some(())
    }

    /// @param one: letter of a conversion. @param zone: the local time zone.
    fn convert(&mut self, one: char, zone: &TimeZone) -> Option<()> {
        match one {
            '%' => self.rest = self.rest.strip_prefix('%')?,
            'a' | 'A' => {
                self.parts.weekday = self.name(&DAYS)?;
                self.has_weekday = true;
            }
            'b' | 'B' | 'h' => {
                self.parts.month = self.name(&MONTHS)?;
                (self.has_month, self.dated) = (true, true);
            }
            'c' => self.run("%a %b %e %H:%M:%S %Y", zone)?,
            'C' => {
                self.century = Some(self.number(0, 99, 2)?);
                self.dated = true;
            }
            'd' | 'e' => {
                self.parts.day = self.number(1, 31, 2)?;
                (self.has_day, self.dated) = (true, true);
            }
            'D' | 'x' => self.run("%m/%d/%y", zone)?,
            'F' => self.run("%Y-%m-%d", zone)?,
            'g' => drop(self.number(0, 99, 2)?),
            'G' => {
                let digits = self.rest.bytes().take_while(u8::is_ascii_digit).count();
                self.rest = self.rest.get(digits..).filter(|_| digits > 0)?;
            }
            'H' | 'k' => (self.parts.hour, self.twelve) = (self.number(0, 23, 2)?, false),
            'I' | 'l' => (self.parts.hour, self.twelve) = (self.number(1, 12, 2)? % 12, true),
            'j' => {
                self.parts.yearday = self.number(1, 366, 3)? - 1;
                self.has_yearday = true;
            }
            'm' => {
                self.parts.month = self.number(1, 12, 2)? - 1;
                (self.has_month, self.dated) = (true, true);
            }
            'M' => self.parts.minute = self.number(0, 59, 2)?,
            'n' | 't' => self.skip_spaces(),
            'p' | 'P' => {
                self.afternoon = self.accept("PM");
                if !self.afternoon && !self.accept("AM") {
                    return None;
                }
            }
            'r' => self.run("%I:%M:%S %p", zone)?,
            'R' => self.run("%H:%M", zone)?,
            's' => {
                let digits = self.rest.bytes().take_while(u8::is_ascii_digit).count();
                let seconds = self.rest[..digits].parse::<i64>().ok()?;
                self.rest = &self.rest[digits..];
                self.parts = Parts::of(seconds.checked_add(offset(zone, seconds).0)?)?;
            }
            'S' => self.parts.second = self.number(0, 61, 2)?,
            'T' | 'X' => self.run("%H:%M:%S", zone)?,
            'u' => {
                self.parts.weekday = self.number(1, 7, 1)? % 7;
                self.has_weekday = true;
            }
            'U' => self.week = Some((self.number(0, 53, 2)?, 0)),
            'V' => drop(self.number(0, 53, 2)?),
            'w' => {
                self.parts.weekday = self.number(0, 6, 1)?;
                self.has_weekday = true;
            }
            'W' => self.week = Some((self.number(0, 53, 2)?, 1)),
            'y' => {
                let year = self.number(0, 99, 2)?;
                self.parts.year = if year >= 69 { 1900 + year } else { 2000 + year };
                (self.short_year, self.dated) = (true, true);
            }
            'Y' => {
                self.parts.year = self.number(0, 9999, 4)?;
                (self.short_year, self.century, self.dated) = (false, None, true);
            }
            'z' => self.zone()?,
            'Z' => {
                self.skip_spaces();
                self.rest = self.rest.trim_start_matches(|one: char| !one.is_ascii_whitespace());
            }
            _ => return None,
        }
        Some(())
    }

    /// Reads `Z`, `+hh`, `+hhmm` or `+hh:mm`.
    fn zone(&mut self) -> Option<()> {
        self.skip_spaces();
        if let Some(rest) = self.rest.strip_prefix('Z') {
            self.rest = rest;
            return Some(());
        }
        self.rest = self.rest.strip_prefix(['+', '-'])?;
        let mut number = 0;
        let mut digits = 0;
        while digits < 4 {
            let Some(digit) = self.rest.bytes().next().filter(u8::is_ascii_digit) else { break };
            number = number * 10 + i64::from(digit - b'0');
            digits += 1;
            self.rest = &self.rest[1..];
            let after = self.rest.strip_prefix(':').filter(|after| digits == 2 && after.starts_with(|one: char| one.is_ascii_digit()));
            self.rest = after.unwrap_or(self.rest);
        }
        let minutes = match digits {
            2 => 0,
            4 => number % 100,
            _ => return None,
        };
        (minutes < 60).then_some(())
    }

    /// Works out what follows from what was read.
    fn finish(&mut self) {
        let parts = &mut self.parts;
        if self.twelve && self.afternoon {
            parts.hour += 12;
        }
        if let Some(century) = self.century {
            parts.year = century * 100 + if self.short_year { parts.year.rem_euclid(100) } else { 0 };
        }
        // @param parts: a date with the day of its year. @returns the month, from 0, and the day in it.
        let placed = |parts: &Parts| {
            let month = (0..12).rev().find(|month| days_before(parts.year, *month) <= parts.yearday).unwrap_or(0);
            (month, parts.yearday - days_before(parts.year, month) + 1)
        };
        if self.dated && !self.has_weekday {
            if !(self.has_month && self.has_day) && self.has_yearday {
                let (month, day) = placed(parts);
                parts.month = if self.has_month { parts.month } else { month };
                parts.day = if self.has_day { parts.day } else { day };
                (self.has_month, self.has_day) = (true, true);
            }
            parts.weekday = weekday(days_to(parts.year) + days_before(parts.year, parts.month) + parts.day - 1);
        }
        if self.dated && !self.has_yearday {
            parts.yearday = days_before(parts.year, parts.month) + parts.day - 1;
        }
        let Some((week, start)) = self.week.filter(|_| self.has_weekday) else { return };
        if !self.has_yearday {
            let first = weekday(days_to(parts.year));
            parts.yearday = (7 - (first - start)) % 7 + (week - 1) * 7 + (parts.weekday - start + 7) % 7;
        }
        if !self.has_day || !self.has_month {
            let (month, day) = placed(parts);
            parts.month = if self.has_month { parts.month } else { month };
            parts.day = if self.has_day { parts.day } else { day };
        }
    }
}

/// @param year: a year. @param month: from 0. @param day: day of the month. @returns the weekday as jq works it out itself, not right for every century.
fn gauss(year: i64, month: i64, day: i64) -> i64 {
    let century = year / 100;
    let short = year % 100 - i64::from(month < 2);
    let shifted = if month < 2 { month + 11 } else { month - 1 };
    let days = day + (2.6 * shifted as f64 - 0.2).floor() as i64 + short + (short as f64 / 4.0).floor() as i64 + century.div_euclid(4)
        - 2 * century;
    (days % 7 + 7) % 7
}

/// @param text: a time. @param format: how it is written. @param zone: the local time zone. @returns its parts, and what stands behind it.
/// What the text does not tell keeps numbers that no date has.
pub(super) fn read(text: &Val, format: &Val, zone: &TimeZone) -> Res {
    let (Some(text), Some(format)) = (text.text(), format.text()) else { return fault("strptime/1 requires string inputs and arguments") };
    let parts = Parts { year: 1900, weekday: 8, yearday: 367, ..Parts::default() };
    let mut reader = Reader { rest: text, parts, ..Reader::default() };
    let fits = reader.run(format, zone).is_some();
    if !fits || reader.rest.chars().next().is_some_and(|one| !one.is_ascii_whitespace() && one != '\u{B}') {
        let mut message = String::new();
        let _ = write!(message, "date \"{text}\" does not match format \"{format}\"");
        return fault(message);
    }
    reader.finish();
    let parts = &mut reader.parts;
    if parts.day != 0 && (0..12).contains(&parts.month) {
        if parts.weekday == 8 {
            parts.weekday = gauss(parts.year, parts.month, parts.day);
        }
        if parts.yearday == 367 {
            parts.yearday = days_before(parts.year, parts.month) + parts.day - 1;
        }
    }
    let mut values = reader.parts.value(0.0);
    if !reader.rest.is_empty() {
        values.push(Val::from(reader.rest));
    }
    Ok(Val::from(values))
}
