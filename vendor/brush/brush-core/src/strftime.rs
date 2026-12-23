//! Dates and times as the C library's `strftime` writes them in the POSIX locale, with GNU's
//! flags and field widths, for `printf '%(…)T'` and the prompt's `\D{…}`.

use std::fmt::Write as _;

pub use jiff::tz::TimeZone;

/// The names of the days, from Sunday.
const DAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

/// The names of the months.
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// Seconds in a day.
const DAY: i64 = 86_400;

/// The widest a field is written; a program that asks for more gets this.
const WIDEST: usize = 1 << 20;

/// The system's time zone, whatever the `TZ` this process was started with says.
pub(crate) fn system_zone() -> TimeZone {
    let of_file = || {
        std::env::var_os("TZ")?;
        let bytes = std::fs::read("/etc/localtime").ok()?;
        TimeZone::tzif("Local", &bytes).ok()
    };
    of_file().unwrap_or_else(TimeZone::system)
}

/// The time zone a `TZ` variable's value names: a name of the system's time zones, or a POSIX
/// rule. A value that is neither is UTC under the name it starts with, as in the C library.
///
/// # Arguments
///
/// * `value` - The value.
pub fn zone_named(value: &str) -> TimeZone {
    let name = value.strip_prefix(':').unwrap_or(value);
    let of_file = || {
        let path = std::path::Path::new(name);
        let is_path = path.is_absolute();
        let bytes = is_path.then(|| std::fs::read(path).ok()).flatten()?;
        TimeZone::tzif(name, &bytes).ok()
    };
    // A rule that names a summer time and not when it is takes the United States' dates.
    let with_dates = || TimeZone::posix(&format!("{name},M3.2.0,M11.1.0")).ok();
    let letters = name.len()
        - name
            .trim_start_matches(|c: char| c.is_ascii_alphabetic())
            .len();
    let as_utc = || {
        let letters = name.get(..letters).filter(|letters| letters.len() >= 3)?;
        TimeZone::posix(&format!("{letters}0")).ok()
    };
    TimeZone::get(name)
        .ok()
        .or_else(of_file)
        .or_else(|| TimeZone::posix(name).ok())
        .or_else(with_dates)
        .or_else(as_utc)
        .unwrap_or(TimeZone::UTC)
}

/// A moment in one time zone, by the calendar.
struct Moment {
    /// Seconds since 1970 in UTC.
    timestamp: i64,
    year: i64,
    /// From 1.
    month: i64,
    /// Of the month, from 1.
    day: i64,
    /// Of the year, from 0.
    year_day: i64,
    /// From Sunday, 0.
    weekday: i64,
    /// Since midnight.
    second: i64,
    /// Seconds east of UTC.
    offset: i64,
    /// The time zone's short name.
    zone: String,
}

impl Moment {
    /// Places a moment in the calendar.
    ///
    /// # Arguments
    ///
    /// * `timestamp` - Seconds since 1970 in UTC.
    /// * `zone` - The time zone.
    fn new(timestamp: i64, zone: &TimeZone) -> Self {
        // Years the time zone library doesn't reach take the rules of the nearest one it does.
        let reached = timestamp.clamp(
            jiff::Timestamp::MIN.as_second() + 2 * DAY,
            jiff::Timestamp::MAX.as_second() - 2 * DAY,
        );
        let reached = jiff::Timestamp::from_second(reached).unwrap_or_default();
        let info = zone.to_offset_info(reached);
        let offset = i64::from(info.offset().seconds());
        let local = timestamp.saturating_add(offset);
        let days = local.div_euclid(DAY);
        // Days since March 1st of the year 0, in cycles of 400 years.
        let shifted = days + 719_468;
        let (cycle, day_of_cycle) = (shifted.div_euclid(146_097), shifted.rem_euclid(146_097));
        let year_of_cycle = (day_of_cycle - day_of_cycle / 1_460 + day_of_cycle / 36_524
            - day_of_cycle / 146_096)
            / 365;
        let day_from_march =
            day_of_cycle - (365 * year_of_cycle + year_of_cycle / 4 - year_of_cycle / 100);
        let month_from_march = (5 * day_from_march + 2) / 153;
        let month = (month_from_march + 2) % 12 + 1;
        let year = year_of_cycle + cycle * 400 + i64::from(month <= 2);
        let year_day = if month <= 2 {
            day_from_march - 306
        } else {
            day_from_march + 59 + i64::from(is_leap(year))
        };
        Self {
            timestamp,
            year,
            month,
            day: day_from_march - (153 * month_from_march + 2) / 5 + 1,
            year_day,
            weekday: (days + 4).rem_euclid(7),
            second: local.rem_euclid(DAY),
            offset,
            zone: info.abbreviation().to_owned(),
        }
    }

    /// The year and the week of ISO 8601.
    fn iso_week(&self) -> (i64, i64) {
        // A week belongs to the year of its Thursday.
        let thursday = self.year_day - (self.weekday + 6) % 7 + 3;
        let length = 365 + i64::from(is_leap(self.year));
        if thursday < 0 {
            let before = 365 + i64::from(is_leap(self.year - 1));
            (self.year - 1, (thursday + before) / 7 + 1)
        } else if thursday >= length {
            (self.year + 1, 1)
        } else {
            (self.year, thursday / 7 + 1)
        }
    }
}

/// Whether a year has 366 days.
///
/// # Arguments
///
/// * `year` - The year.
const fn is_leap(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

/// What stands between a `%` and its letter.
#[derive(Clone, Copy, Default)]
struct Field {
    /// What fills the field: `_`, `-` (nothing), `0`.
    fill: Option<char>,
    /// Whether `^` asks for capitals.
    is_upper: bool,
    /// Whether `#` asks for the other case.
    is_swapped: bool,
    width: usize,
}

impl Field {
    /// Writes a text, filled with spaces, or with zeros after `0`.
    ///
    /// # Arguments
    ///
    /// * `out` - Where to.
    /// * `text` - The text.
    fn text(self, out: &mut String, text: &str) {
        let missing = self.width.saturating_sub(text.len());
        let filler = if self.fill == Some('0') { '0' } else { ' ' };
        out.extend(std::iter::repeat_n(filler, missing));
        if self.is_upper {
            out.push_str(&text.to_ascii_uppercase());
        } else {
            out.push_str(text);
        }
    }

    /// Writes a number of at least `digits` digits.
    ///
    /// # Arguments
    ///
    /// * `out` - Where to.
    /// * `number` - The number.
    /// * `digits` - The digits it has if nothing else is asked for.
    /// * `filler` - What fills it if no flag says.
    fn number(self, out: &mut String, number: i64, digits: usize, filler: char) {
        let sign = if number < 0 { "-" } else { "" };
        let number = number.unsigned_abs().to_string();
        let length = sign.len() + number.len();
        let fill = self.fill.unwrap_or(filler);
        let digits = if fill == '-' { 0 } else { digits };
        let missing = digits.max(self.width).saturating_sub(length);
        if fill == '0' {
            out.push_str(sign);
            out.extend(std::iter::repeat_n('0', missing));
        } else {
            out.extend(std::iter::repeat_n(' ', missing));
            out.push_str(sign);
        }
        out.push_str(&number);
    }
}

/// Whether a conversion takes a modifier, `E` or `O`.
///
/// # Arguments
///
/// * `conversion` - The conversion's letter.
/// * `modifier` - The modifier.
const fn takes_modifier(conversion: char, modifier: char) -> bool {
    match modifier {
        'E' => !matches!(
            conversion,
            'd' | 'e'
                | 'H'
                | 'I'
                | 'k'
                | 'l'
                | 'j'
                | 'M'
                | 'm'
                | 'S'
                | 'U'
                | 'V'
                | 'g'
                | 'G'
                | 'W'
                | 'w'
                | 'a'
                | 'A'
                | 'b'
                | 'B'
                | 'h'
                | 'D'
                | 'F'
        ),
        _ => !matches!(conversion, 'a' | 'A' | 'c' | 'D' | 'F' | 'x' | 'X' | 'Y'),
    }
}

/// Writes a moment as a format says.
///
/// # Arguments
///
/// * `format` - The format.
/// * `timestamp` - The moment, in seconds since 1970 in UTC.
/// * `zone` - The time zone.
pub fn strftime(format: &str, timestamp: i64, zone: &TimeZone) -> String {
    let mut out = String::with_capacity(format.len() * 2);
    write_all(&mut out, format, &Moment::new(timestamp, zone));
    out
}

/// Writes a moment as a format says at the end of a text.
///
/// # Arguments
///
/// * `out` - The text.
/// * `format` - The format.
/// * `moment` - The moment.
fn write_all(out: &mut String, format: &str, moment: &Moment) {
    let mut rest = format;
    while let Some((before, directive)) = rest.split_once('%') {
        out.push_str(before);
        let mut field = Field::default();
        let mut tail = directive;
        while let Some((c, after)) = split_first(tail).filter(|(c, _)| "_-0^#".contains(*c)) {
            match c {
                '^' => field.is_upper = true,
                '#' => field.is_swapped = true,
                _ => field.fill = Some(c),
            }
            tail = after;
        }
        let digits = tail.len() - tail.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        if digits > 0 {
            let (width, after) = tail.split_at(digits);
            field.width = width.parse().unwrap_or(WIDEST).min(WIDEST);
            tail = after;
        }
        let (modifier, after) = split_first(tail)
            .filter(|(c, _)| matches!(c, 'E' | 'O'))
            .unzip();
        let (conversion, after_conversion) = split_first(after.unwrap_or(tail)).unzip();
        let is_written = conversion.is_some_and(|c| {
            modifier.is_none_or(|m| takes_modifier(c, m)) && write_field(out, field, c, moment)
        });
        rest = after_conversion.unwrap_or_default();
        if !is_written {
            // As it stands, filled up to the width by the bytes the C library has read.
            let as_written = directive.strip_suffix(rest).unwrap_or(directive);
            let read = as_written.len() + 2 - conversion.map_or(1, char::len_utf8);
            let missing = field.width.saturating_sub(read);
            field.width = missing;
            field.is_upper = false;
            field.text(out, "");
            let _ = write!(out, "%{as_written}");
        }
    }
    out.push_str(rest);
}

/// Returns the first character of a text and what follows it.
fn split_first(text: &str) -> Option<(char, &str)> {
    let mut chars = text.chars();
    Some((chars.next()?, chars.as_str()))
}

/// Writes one field; whether there is such a conversion.
///
/// # Arguments
///
/// * `out` - Where to.
/// * `field` - The field's flags and width.
/// * `conversion` - The conversion's letter.
/// * `moment` - The moment.
fn write_field(out: &mut String, mut field: Field, conversion: char, moment: &Moment) -> bool {
    let (hour, minute) = (moment.second / 3600, moment.second / 60 % 60);
    let twelve = (hour + 11) % 12 + 1;
    let name = |names: &[&'static str], number: i64| {
        usize::try_from(number)
            .ok()
            .and_then(|n| names.get(n).copied())
            .unwrap_or("?")
    };
    let short = |name: &'static str| name.get(..3).unwrap_or(name);
    let is_swapped = std::mem::take(&mut field.is_swapped);
    if is_swapped && matches!(conversion, 'a' | 'A' | 'b' | 'B' | 'h') {
        field.is_upper = true;
    }
    let as_lower = |field: Field, text: &str| {
        (
            Field {
                is_upper: false,
                ..field
            },
            text.to_ascii_lowercase(),
        )
    };
    let half = if hour < 12 { "AM" } else { "PM" };
    let composed = |format: &str| {
        let mut text = String::new();
        write_all(&mut text, format, moment);
        text
    };
    match conversion {
        '%' => field.text(out, "%"),
        'n' => field.text(out, "\n"),
        't' => field.text(out, "\t"),
        'a' => field.text(out, short(name(&DAYS, moment.weekday))),
        'A' => field.text(out, name(&DAYS, moment.weekday)),
        'b' | 'h' => field.text(out, short(name(&MONTHS, moment.month - 1))),
        'B' => field.text(out, name(&MONTHS, moment.month - 1)),
        'c' => field.text(out, &composed("%a %b %e %H:%M:%S %Y")),
        'D' | 'x' => field.text(out, &composed("%m/%d/%y")),
        'F' => field.text(out, &composed("%Y-%m-%d")),
        'R' => field.text(out, &composed("%H:%M")),
        'T' | 'X' => field.text(out, &composed("%H:%M:%S")),
        'r' => field.text(out, &composed("%I:%M:%S %p")),
        'p' | 'P' | 'Z' if is_swapped || conversion == 'P' => {
            let text = if conversion == 'Z' {
                &moment.zone
            } else {
                half
            };
            let (field, text) = as_lower(field, text);
            field.text(out, &text);
        }
        'p' => field.text(out, half),
        'Z' => field.text(out, &moment.zone),
        's' => field.text(out, &moment.timestamp.to_string()),
        'C' => field.number(out, moment.year.div_euclid(100), 1, '0'),
        'y' => field.number(out, moment.year.rem_euclid(100), 2, '0'),
        'Y' => field.number(out, moment.year, 1, '0'),
        'G' => field.number(out, moment.iso_week().0, 1, '0'),
        'g' => field.number(out, moment.iso_week().0.rem_euclid(100), 2, '0'),
        'V' => field.number(out, moment.iso_week().1, 2, '0'),
        'm' => field.number(out, moment.month, 2, '0'),
        'd' => field.number(out, moment.day, 2, '0'),
        'e' => field.number(out, moment.day, 2, '_'),
        'j' => field.number(out, moment.year_day + 1, 3, '0'),
        'H' => field.number(out, hour, 2, '0'),
        'I' => field.number(out, twelve, 2, '0'),
        'k' => field.number(out, hour, 2, '_'),
        'l' => field.number(out, twelve, 2, '_'),
        'M' => field.number(out, minute, 2, '0'),
        'S' => field.number(out, moment.second % 60, 2, '0'),
        'u' => field.number(out, (moment.weekday + 6) % 7 + 1, 1, '0'),
        'w' => field.number(out, moment.weekday, 1, '0'),
        'U' => field.number(out, (moment.year_day + 7 - moment.weekday) / 7, 2, '0'),
        'W' => {
            let from_monday = (moment.weekday + 6) % 7;
            field.number(out, (moment.year_day + 7 - from_monday) / 7, 2, '0');
        }
        'z' => {
            field.text(out, if moment.offset < 0 { "-" } else { "+" });
            let minutes = moment.offset.abs() / 60;
            field.number(out, minutes / 60 * 100 + minutes % 60, 4, '0');
        }
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_is_written_as_the_c_library_writes_it() {
        let utc = TimeZone::UTC;
        for (format, timestamp, expected) in [
            ("%Y-%m-%d %H:%M:%S", 1_733_403_845, "2024-12-05 13:04:05"),
            ("%c", 1_733_403_845, "Thu Dec  5 13:04:05 2024"),
            ("%x %X", 1_733_403_845, "12/05/24 13:04:05"),
            ("%r %Z %z", 1_733_403_845, "01:04:05 PM UTC +0000"),
            ("%F %E %v", 1_733_403_845, "2024-12-05 %E %v"),
            ("%F %", 1_733_403_845, "2024-12-05 %"),
            (
                "%j %U %W %V %G %u %w",
                1_704_067_200,
                "001 00 01 01 2024 1 1",
            ),
            (
                "%j %U %W %V %G %u %w",
                1_230_681_600,
                "366 52 52 01 2009 3 3",
            ),
            (
                "%_d|%-d|%3d|%-3d|%010z",
                3_600,
                " 1|1|001|  1|000000000+0000000000",
            ),
            ("%^a %#Z %#p %^P", 3_600, "THU utc am am"),
            ("%Y %C %y %G", -99_999_999_999, "-1199 -12 01 -1199"),
            ("%F", 253_402_300_800, "10000-01-01"),
            ("%5:z|%5", 0, "  %5:z|   %5"),
            ("%Od %Ey %Ed", 0, "01 70 %Ed"),
        ] {
            assert_eq!(strftime(format, timestamp, &utc), expected, "{format}");
        }
    }

    #[test]
    fn a_time_zone_is_a_name_or_a_rule() {
        for (value, expected) in [
            ("Asia/Tokyo", "JST +0900"),
            (":Asia/Tokyo", "JST +0900"),
            ("JST-9:30:15", "JST +0930"),
            ("<+03>-3", "+03 +0300"),
            ("CET-1CEST", "CET +0100"),
            ("Foo", "Foo +0000"),
            ("", "UTC +0000"),
            ("X3", "UTC +0000"),
        ] {
            assert_eq!(
                strftime("%Z %z", 1_234_567_890, &zone_named(value)),
                expected,
                "{value}"
            );
        }
    }
}
