//! The numbers `printf` reads and writes, as C's `strtoimax`, `strtoumax` and `strtold` read them
//! and C's `printf` writes them.
//!
//! bash formats floating-point numbers as `long double`. That is the 80-bit format of x86 here
//! on every platform, so `printf '%.3f' 1.0005` prints the same everywhere.

use num_bigint::BigUint;

/// A number read from the start of a text.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Read<'a, T> {
    /// The number, 0 when there is none, and the nearest one when it is out of range.
    pub value: T,
    /// What follows it: all of the text when there is no number.
    pub rest: &'a str,
    /// Whether the number written can't be held.
    pub is_out_of_range: bool,
}

/// Splits `text` where `is_in` first says no.
///
/// # Arguments
///
/// * `text` - The text.
/// * `is_in` - Whether a character still belongs to the first part.
fn split_while(text: &str, is_in: impl Fn(char) -> bool) -> (&str, &str) {
    text.split_at(text.find(|c| !is_in(c)).unwrap_or(text.len()))
}

/// Takes the spaces and the sign before a number: whether it is negative, and what follows.
///
/// # Arguments
///
/// * `text` - The text.
fn split_sign(text: &str) -> (bool, &str) {
    let text = text.trim_start_matches([' ', '\t', '\n', '\u{b}', '\u{c}', '\r']);
    let unsigned = text.strip_prefix(['-', '+']).unwrap_or(text);
    (text.starts_with('-'), unsigned)
}

/// Strips `0` and `letter` in either case, when a digit of `radix` follows.
///
/// # Arguments
///
/// * `text` - The text.
/// * `letter` - The letter, in lower case.
/// * `radix` - The base the letter stands for.
fn strip_base(text: &str, letter: char, radix: u32) -> Option<&str> {
    let digits = text
        .strip_prefix('0')?
        .strip_prefix([letter, letter.to_ascii_uppercase()])?;
    digits
        .starts_with(|c: char| c.is_digit(radix))
        .then_some(digits)
}

/// Reads an integer's sign and magnitude: decimal, octal after `0`, hexadecimal after `0x`, binary
/// after `0b`. A magnitude that 64 bits don't hold is `None`.
///
/// # Arguments
///
/// * `text` - The text.
fn read_magnitude(text: &str) -> (bool, Option<u64>, &str) {
    let (is_negative, unsigned) = split_sign(text);
    let (digits, radix) = if let Some(digits) = strip_base(unsigned, 'x', 16) {
        (digits, 16)
    } else if let Some(digits) = strip_base(unsigned, 'b', 2) {
        (digits, 2)
    } else if unsigned.starts_with('0') {
        (unsigned, 8)
    } else {
        (unsigned, 10)
    };
    let (digits, rest) = split_while(digits, |c| c.is_digit(radix));
    if digits.is_empty() {
        return (false, Some(0), text);
    }
    (is_negative, u64::from_str_radix(digits, radix).ok(), rest)
}

/// Reads a signed integer.
///
/// # Arguments
///
/// * `text` - The text.
pub(super) fn read_signed(text: &str) -> Read<'_, i64> {
    let (is_negative, magnitude, rest) = read_magnitude(text);
    let value = magnitude.and_then(|m| {
        if is_negative {
            0_i64.checked_sub_unsigned(m)
        } else {
            i64::try_from(m).ok()
        }
    });
    let nearest = if is_negative { i64::MIN } else { i64::MAX };
    Read {
        value: value.unwrap_or(nearest),
        rest,
        is_out_of_range: value.is_none(),
    }
}

/// Reads an unsigned integer; a negative one counts back from 2^64.
///
/// # Arguments
///
/// * `text` - The text.
pub(super) fn read_unsigned(text: &str) -> Read<'_, u64> {
    let (is_negative, magnitude, rest) = read_magnitude(text);
    let value = magnitude.map(|m| if is_negative { m.wrapping_neg() } else { m });
    Read {
        value: value.unwrap_or(u64::MAX),
        rest,
        is_out_of_range: value.is_none(),
    }
}

/// The least exponent a mantissa has.
const LEAST_EXPONENT: i32 = -16445;

/// The first exponent that is too large for a mantissa of 64 bits.
const EXPONENT_LIMIT: i32 = 16384 - 63;

/// What a [`Float`] holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Magnitude {
    /// `mantissa` × 2^`exponent`; the top bit of the mantissa is set but in the smallest numbers.
    Finite {
        mantissa: u64,
        exponent: i32,
    },
    Infinite,
    NotANumber,
}

/// A number in the 80-bit extended format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Float {
    is_negative: bool,
    magnitude: Magnitude,
}

/// `numerator` / `denominator` as an integer, a half going to the even neighbor; and whether it
/// is exact.
///
/// # Arguments
///
/// * `numerator` - The dividend.
/// * `denominator` - The divisor, not 0.
fn divide(numerator: &BigUint, denominator: &BigUint) -> (BigUint, bool) {
    let quotient = numerator / denominator;
    let twice = (numerator - &quotient * denominator) << 1_u32;
    let is_exact = twice == BigUint::ZERO;
    let goes_up = match twice.cmp(denominator) {
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => quotient.bit(0),
        std::cmp::Ordering::Greater => true,
    };
    (quotient + u32::from(goes_up), is_exact)
}

/// `value` × 2^`by`.
///
/// # Arguments
///
/// * `value` - The number.
/// * `by` - How far to shift it, not negative.
fn shifted(value: &BigUint, by: i32) -> BigUint {
    value << u32::try_from(by).unwrap_or(0)
}

/// 10^`exponent`.
///
/// # Arguments
///
/// * `exponent` - The exponent; a negative one counts as 0.
fn power_of_ten(exponent: i32) -> BigUint {
    BigUint::from(10_u32).pow(u32::try_from(exponent).unwrap_or(0))
}

/// The nearest number of the extended format to a fraction; and whether it is out of range.
///
/// # Arguments
///
/// * `numerator` - The fraction's numerator.
/// * `denominator` - The fraction's denominator, not 0.
fn nearest(numerator: &BigUint, denominator: &BigUint) -> (Magnitude, bool) {
    const ZERO: Magnitude = Magnitude::Finite {
        mantissa: 0,
        exponent: 0,
    };
    if *numerator == BigUint::ZERO {
        return (ZERO, false);
    }
    let bits = |n: &BigUint| i32::try_from(n.bits()).unwrap_or(i32::MAX);
    // The quotient has 64 bits, or 65 with one exponent less.
    let mut exponent = (bits(numerator) - bits(denominator) - 64).max(LEAST_EXPONENT);
    loop {
        let (mantissa, is_exact) = divide(
            &shifted(numerator, -exponent),
            &shifted(denominator, exponent),
        );
        if exponent >= EXPONENT_LIMIT {
            return (Magnitude::Infinite, true);
        }
        let Ok(mantissa) = u64::try_from(mantissa) else {
            exponent += 1;
            continue;
        };
        let is_tiny = mantissa >> 63 == 0;
        return (
            Magnitude::Finite { mantissa, exponent },
            is_tiny && !is_exact,
        );
    }
}

impl Default for Float {
    fn default() -> Self {
        Self {
            is_negative: false,
            magnitude: Magnitude::Finite {
                mantissa: 0,
                exponent: 0,
            },
        }
    }
}

impl Float {
    /// The number of a character's code.
    ///
    /// # Arguments
    ///
    /// * `code` - The code.
    pub(super) fn from_code(code: u32) -> Self {
        Self {
            is_negative: false,
            magnitude: nearest(&BigUint::from(code), &BigUint::from(1_u32)).0,
        }
    }

    /// Reads a floating-point number: decimal, hexadecimal after `0x`, `inf` or `nan`.
    ///
    /// # Arguments
    ///
    /// * `text` - The text.
    pub(super) fn read(text: &str) -> Read<'_, Self> {
        let (is_negative, unsigned) = split_sign(text);
        let read = |magnitude, rest, is_out_of_range| Read {
            value: Self {
                is_negative,
                magnitude,
            },
            rest,
            is_out_of_range,
        };
        let strip_word = |word: &str| {
            let (start, rest) = unsigned.split_at_checked(word.len())?;
            start.eq_ignore_ascii_case(word).then_some(rest)
        };
        if let Some(rest) = strip_word("infinity").or_else(|| strip_word("inf")) {
            return read(Magnitude::Infinite, rest, false);
        }
        if let Some(rest) = strip_word("nan") {
            let payload = rest
                .strip_prefix('(')
                .map(|r| split_while(r, |c| c.is_ascii_alphanumeric() || c == '_').1)
                .and_then(|r| r.strip_prefix(')'));
            return read(Magnitude::NotANumber, payload.unwrap_or(rest), false);
        }
        let hexadecimal = unsigned
            .strip_prefix("0x")
            .or_else(|| unsigned.strip_prefix("0X"))
            .filter(|r| {
                r.strip_prefix('.')
                    .unwrap_or(r)
                    .starts_with(|c: char| c.is_ascii_hexdigit())
            });
        let (digits, radix, mark) = hexadecimal.map_or((unsigned, 10, 'e'), |r| (r, 16, 'p'));
        let (whole, rest) = split_while(digits, |c| c.is_digit(radix));
        let (fraction, rest) = rest
            .strip_prefix('.')
            .map(|r| split_while(r, |c| c.is_digit(radix)))
            .filter(|(fraction, _)| !(whole.is_empty() && fraction.is_empty()))
            .unwrap_or(("", rest));
        if whole.is_empty() && fraction.is_empty() {
            return Read {
                value: Self::default(),
                rest: text,
                is_out_of_range: false,
            };
        }
        let (power, rest) = read_exponent(rest, mark).unwrap_or((0, rest));
        let digits = [whole, fraction].concat();
        let digits = digits.trim_start_matches('0');
        let after_point = i32::try_from(fraction.len()).unwrap_or(i32::MAX);
        let length = i32::try_from(digits.len()).unwrap_or(i32::MAX);
        let numerator = BigUint::parse_bytes(digits.as_bytes(), radix).unwrap_or_default();
        let one = BigUint::from(1_u32);
        let power =
            power.saturating_sub(after_point.saturating_mul(if radix == 16 { 4 } else { 1 }));
        // Far outside the range there is no need for the powers themselves.
        let magnitude_of =
            power.saturating_add(length.saturating_mul(if radix == 16 { 4 } else { 1 }));
        let (magnitude, is_out_of_range) = if numerator == BigUint::ZERO {
            nearest(&numerator, &one)
        } else if magnitude_of > 20_000 {
            (Magnitude::Infinite, true)
        } else if magnitude_of < -20_000 {
            (nearest(&BigUint::ZERO, &one).0, true)
        } else if radix == 16 {
            nearest(
                &shifted(&numerator, power),
                &shifted(&one, power.saturating_neg()),
            )
        } else {
            nearest(
                &(numerator * power_of_ten(power)),
                &power_of_ten(power.saturating_neg()),
            )
        };
        read(magnitude, rest, is_out_of_range)
    }

    /// A number × 10^`power`, rounded to an integer.
    ///
    /// # Arguments
    ///
    /// * `mantissa` - The number's mantissa.
    /// * `exponent` - The number's exponent.
    /// * `power` - The power.
    fn scaled(mantissa: u64, exponent: i32, power: i32) -> BigUint {
        let numerator = shifted(&BigUint::from(mantissa), exponent) * power_of_ten(power);
        let denominator = shifted(&power_of_ten(-power), -exponent);
        divide(&numerator, &denominator).0
    }

    /// The first `count` digits of a number and the power of ten of the first one.
    ///
    /// # Arguments
    ///
    /// * `mantissa` - The number's mantissa.
    /// * `exponent` - The number's exponent.
    /// * `count` - How many digits, at least one.
    fn leading_digits(mantissa: u64, exponent: i32, count: usize) -> (String, i32) {
        if mantissa == 0 {
            return ("0".repeat(count), 0);
        }
        let bits = i64::from(exponent) + i64::from(63 - mantissa.leading_zeros().cast_signed());
        // log10(2) to a precision that is off by one at most.
        let mut power = i32::try_from((bits * 30_103).div_euclid(100_000)).unwrap_or(0);
        let wanted = i32::try_from(count).unwrap_or(i32::MAX);
        loop {
            let digits = Self::scaled(mantissa, exponent, wanted - 1 - power).to_string();
            match digits.len().cmp(&count) {
                std::cmp::Ordering::Less => power -= 1,
                std::cmp::Ordering::Equal => return (digits, power),
                std::cmp::Ordering::Greater => power += 1,
            }
        }
    }

    /// The number as a conversion writes it.
    ///
    /// # Arguments
    ///
    /// * `conversion` - One of `aAeEfFgG`.
    /// * `precision` - The precision, if one is given.
    /// * `is_alternative` - Whether `#` is given.
    pub(super) fn format(
        self,
        conversion: char,
        precision: Option<usize>,
        is_alternative: bool,
    ) -> Written {
        let mut written = match self.magnitude {
            Magnitude::Infinite => Written::from_word("inf"),
            Magnitude::NotANumber => Written::from_word("nan"),
            Magnitude::Finite { mantissa, exponent } => {
                let digits = Digits {
                    mantissa,
                    exponent,
                    is_alternative,
                };
                match conversion.to_ascii_lowercase() {
                    'a' => digits.hexadecimal(precision),
                    'e' => digits.scientific(precision.unwrap_or(6)),
                    'g' => digits.shortest(precision.unwrap_or(6).max(1)),
                    _ => digits.fixed(precision.unwrap_or(6)),
                }
            }
        };
        written.is_negative = self.is_negative;
        if conversion.is_ascii_uppercase() {
            written.prefix = if written.prefix.is_empty() { "" } else { "0X" };
            written.digits.make_ascii_uppercase();
            written.exponent.make_ascii_uppercase();
        }
        written
    }
}

/// A number as text, in the parts that padding goes between.
#[derive(Debug, Default)]
pub(super) struct Written {
    pub is_negative: bool,
    /// `0x` or nothing.
    pub prefix: &'static str,
    /// The digits and the point.
    pub digits: String,
    /// How many zeros follow the digits. They are counted and not kept, for a precision can ask
    /// for any number of them.
    pub zeros: usize,
    /// The exponent.
    pub exponent: String,
    /// Whether this is a word, which zeros don't pad.
    pub is_word: bool,
}

impl Written {
    /// A number that is written as a word.
    ///
    /// # Arguments
    ///
    /// * `word` - The word.
    fn from_word(word: &str) -> Self {
        Self {
            digits: word.to_owned(),
            is_word: true,
            ..Self::default()
        }
    }
}

/// A finite number, and whether its point always stands.
#[derive(Clone, Copy)]
struct Digits {
    mantissa: u64,
    exponent: i32,
    is_alternative: bool,
}

impl Digits {
    /// The digits after the point that aren't 0 at most, for any precision.
    const MOST: usize = 16_500;

    /// Puts the point after the first `whole` digits, if anything follows it or `#` is given.
    ///
    /// # Arguments
    ///
    /// * `digits` - The digits.
    /// * `whole` - How many stand before the point.
    fn with_point(self, digits: &str, whole: usize) -> String {
        let (whole, fraction) = digits.split_at(whole);
        let point = if fraction.is_empty() && !self.is_alternative {
            ""
        } else {
            "."
        };
        format!("{whole}{point}{fraction}")
    }

    /// `%f`.
    ///
    /// # Arguments
    ///
    /// * `precision` - The digits after the point.
    fn fixed(self, precision: usize) -> Written {
        let kept = precision.min(usize::try_from(-self.exponent).unwrap_or(0).max(1));
        let kept = if precision == 0 { 0 } else { kept };
        let power = i32::try_from(kept).unwrap_or(i32::MAX);
        let digits = Float::scaled(self.mantissa, self.exponent, power).to_string();
        let digits = format!("{digits:0>width$}", width = kept + 1);
        Written {
            digits: self.with_point(&digits, digits.len() - kept),
            zeros: precision - kept,
            ..Written::default()
        }
    }

    /// `%e` with these digits.
    ///
    /// # Arguments
    ///
    /// * `digits` - The digits.
    /// * `power` - The power of ten of the first one.
    /// * `zeros` - How many zeros follow them.
    fn with_power(self, digits: &str, power: i32, zeros: usize) -> Written {
        let sign = if power < 0 { '-' } else { '+' };
        Written {
            digits: self.with_point(digits, 1),
            zeros,
            exponent: format!("e{sign}{:02}", power.unsigned_abs()),
            ..Written::default()
        }
    }

    /// `%e`.
    ///
    /// # Arguments
    ///
    /// * `precision` - The digits after the point.
    fn scientific(self, precision: usize) -> Written {
        let kept = precision.min(Self::MOST);
        let (digits, power) = Float::leading_digits(self.mantissa, self.exponent, kept + 1);
        self.with_power(&digits, power, precision - kept)
    }

    /// `%g`.
    ///
    /// # Arguments
    ///
    /// * `count` - The digits, at least one.
    fn shortest(self, count: usize) -> Written {
        let kept = count.min(Self::MOST);
        let (digits, power) = Float::leading_digits(self.mantissa, self.exponent, kept);
        let after_point = i64::try_from(count).unwrap_or(i64::MAX) - 1 - i64::from(power);
        let is_scientific = power < -4 || after_point < 0;
        if !is_scientific {
            let mut written = self.fixed(usize::try_from(after_point).unwrap_or(0));
            if !self.is_alternative {
                written.zeros = 0;
                if written.digits.contains('.') {
                    let kept = written
                        .digits
                        .trim_end_matches('0')
                        .trim_end_matches('.')
                        .len();
                    written.digits.truncate(kept);
                }
            }
            written
        } else if self.is_alternative {
            self.with_power(&digits, power, count - kept)
        } else {
            self.with_power(without_last_zeros(&digits), power, 0)
        }
    }

    /// `%a`, the first digit the top four bits of the mantissa.
    ///
    /// # Arguments
    ///
    /// * `precision` - The digits after the point; as many as it takes if not given.
    fn hexadecimal(self, precision: Option<usize>) -> Written {
        let kept = precision.unwrap_or(15).min(15);
        let dropped = (15 - kept) * 4;
        let mut power = if self.mantissa == 0 {
            0
        } else {
            self.exponent + 60
        };
        let one = 1_u128 << dropped;
        let whole = u128::from(self.mantissa) >> dropped;
        let twice = u128::from(self.mantissa) % one * 2;
        let goes_up = twice > one || (twice == one && whole % 2 == 1);
        let mut rounded = (whole + u128::from(goes_up)) << dropped;
        if rounded >> 64 != 0 {
            rounded >>= 4;
            power += 4;
        }
        let digits = format!("{rounded:016x}");
        let digits = if precision.is_some() {
            digits.split_at(kept + 1).0
        } else {
            without_last_zeros(&digits)
        };
        let sign = if power < 0 { '-' } else { '+' };
        Written {
            prefix: "0x",
            digits: self.with_point(digits, 1),
            zeros: precision.unwrap_or(0).saturating_sub(15),
            exponent: format!("p{sign}{}", power.unsigned_abs()),
            ..Written::default()
        }
    }
}

/// Returns digits without the zeros at their end; at least one is left.
fn without_last_zeros(digits: &str) -> &str {
    match digits.trim_end_matches('0') {
        "" => digits.get(..1).unwrap_or(digits),
        kept => kept,
    }
}

/// Reads the exponent after a number's digits.
///
/// # Arguments
///
/// * `text` - What follows the digits.
/// * `mark` - The letter before an exponent, in lower case.
fn read_exponent(text: &str, mark: char) -> Option<(i32, &str)> {
    let signed = text.strip_prefix([mark, mark.to_ascii_uppercase()])?;
    let unsigned = signed.strip_prefix(['-', '+']).unwrap_or(signed);
    let (digits, rest) = split_while(unsigned, |c| c.is_ascii_digit());
    if digits.is_empty() {
        return None;
    }
    let power = digits.parse::<i32>().unwrap_or(i32::MAX / 2);
    let power = if signed.starts_with('-') {
        -power
    } else {
        power
    };
    Some((power, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A number written by a conversion.
    ///
    /// # Arguments
    ///
    /// * `text` - The number.
    /// * `conversion` - The conversion.
    /// * `precision` - The precision.
    fn written(text: &str, conversion: char, precision: Option<usize>) -> String {
        let number = Float::read(text).value.format(conversion, precision, false);
        let sign = if number.is_negative { "-" } else { "" };
        let zeros = "0".repeat(number.zeros);
        format!(
            "{sign}{}{}{zeros}{}",
            number.prefix, number.digits, number.exponent
        )
    }

    #[test]
    fn integers_are_read_as_c_does() {
        for (text, value, rest) in [
            ("12", 12, ""),
            (" \t-7x", -7, "x"),
            ("+5", 5, ""),
            ("0x1F", 31, ""),
            ("0x", 0, "x"),
            ("0xg", 0, "xg"),
            ("0b101", 5, ""),
            ("0b", 0, "b"),
            ("010", 8, ""),
            ("08", 0, "8"),
            ("", 0, ""),
            ("abc", 0, "abc"),
            ("-", 0, "-"),
            ("-9223372036854775808", i64::MIN, ""),
        ] {
            let read = read_signed(text);
            assert_eq!(
                (read.value, read.rest, read.is_out_of_range),
                (value, rest, false),
                "{text}"
            );
        }
        assert_eq!(read_signed("9223372036854775808").value, i64::MAX);
        assert!(read_signed("9223372036854775808").is_out_of_range);
        assert_eq!(read_unsigned("-1").value, u64::MAX);
        assert!(!read_unsigned("-1").is_out_of_range);
        assert!(read_unsigned("18446744073709551616").is_out_of_range);
    }

    #[test]
    fn floats_are_written_as_long_doubles() {
        for (text, conversion, precision, expected) in [
            ("1.0005", 'f', Some(3), "1.001"),
            ("2.5", 'f', Some(0), "2"),
            ("0.1", 'f', Some(20), "0.10000000000000000000"),
            ("0.1", 'f', Some(30), "0.100000000000000000001355252716"),
            ("-3.14159", 'f', None, "-3.141590"),
            ("1234.5", 'e', None, "1.234500e+03"),
            ("9.9999999", 'e', Some(2), "1.00e+01"),
            ("0", 'e', None, "0.000000e+00"),
            ("1e-4000", 'e', Some(1), "1.0e-4000"),
            ("100000", 'g', None, "100000"),
            ("1000000", 'g', None, "1e+06"),
            ("0.00001", 'g', None, "1e-05"),
            ("1.50", 'g', None, "1.5"),
            ("0", 'g', None, "0"),
            ("999999.5", 'g', None, "1e+06"),
            ("1", 'a', None, "0x8p-3"),
            ("3.14", 'a', None, "0xc.8f5c28f5c28f5c3p-2"),
            ("1.999", 'a', Some(3), "0xf.fdfp-3"),
            ("1.5", 'a', Some(0), "0xcp-3"),
            ("1.5", 'a', Some(20), "0xc.00000000000000000000p-3"),
            ("1.5", 'f', Some(5), "1.50000"),
            ("4", 'e', Some(3), "4.000e+00"),
            ("-0", 'a', None, "-0x0p+0"),
            ("0x1.8p1", 'f', Some(1), "3.0"),
            (".5", 'f', Some(1), "0.5"),
            ("-inf", 'f', None, "-inf"),
            ("nan", 'G', None, "NAN"),
        ] {
            assert_eq!(
                written(text, conversion, precision),
                expected,
                "{text} {conversion}"
            );
        }
    }

    #[test]
    fn floats_end_where_c_ends_them() {
        for (text, rest, is_out_of_range) in [
            ("1.5x", "x", false),
            ("1e", "e", false),
            ("1e+", "e+", false),
            (".", ".", false),
            ("x", "x", false),
            ("0x", "x", false),
            ("nan(ab)c", "c", false),
            ("infinit", "init", false),
            ("1e5000", "", true),
            ("1e-5000", "", true),
            ("1e99999999999", "", true),
            ("0e99999999999", "", false),
        ] {
            let read = Float::read(text);
            assert_eq!(
                (read.rest, read.is_out_of_range),
                (rest, is_out_of_range),
                "{text}"
            );
        }
    }
}
