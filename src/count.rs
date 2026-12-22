//! Counts as the GNU text utilities read them: a decimal number with an
//! optional size suffix (`b`, `K`, `KB`, `KiB`, ... up to `Q`).

/// The value of `size` (no sign): digits, then an optional suffix; a suffix
/// alone counts one unit. `None` if it is not a count. Values too large
/// become `u64::MAX`.
pub(crate) fn size(size: &str) -> Option<u64> {
    if size.is_empty() {
        return None;
    }
    let trimmed = size.trim_start_matches('0');
    if trimmed.is_empty() {
        return Some(0);
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    let factor = suffix_factor(&trimmed[digits..])?;
    if digits == 0 && trimmed.len() < size.len() {
        // Leading zeros then only a suffix ("0K"): zero.
        return Some(0);
    }
    let number: u128 = if digits == 0 { 1 } else { trimmed[..digits].parse().unwrap_or(u128::MAX) };
    Some(number.checked_mul(factor).map_or(u64::MAX, |v| u64::try_from(v).unwrap_or(u64::MAX)))
}

/// The multiplier a size suffix stands for; `None` if it is not one. @param suffix: the suffix.
pub(crate) fn suffix_factor(suffix: &str) -> Option<u128> {
    if suffix.is_empty() {
        return Some(1);
    }
    if suffix == "b" {
        return Some(512);
    }
    let mut chars = suffix.chars();
    let unit = chars.next()?;
    let power = match unit {
        'k' | 'K' => 1,
        'm' | 'M' => 2,
        'G' => 3,
        'T' => 4,
        'P' => 5,
        'E' => 6,
        'Z' => 7,
        'Y' => 8,
        'R' => 9,
        'Q' => 10,
        _ => return None,
    };
    let base: u128 = match chars.as_str() {
        "" | "iB" => 1024,
        "B" | "D" => 1000,
        _ => return None,
    };
    Some(base.pow(power))
}

/// A count with no suffix, as GNU reads one with `xstrtoimax` and no valid
/// suffixes: leading white space, an optional sign, then only digits. A
/// negative count (other than zero) is not one; values too large become
/// `u64::MAX`.
pub(crate) fn plain(text: &str) -> Option<u64> {
    let text = text.trim_start_matches([' ', '\t', '\n', '\u{b}', '\u{c}', '\r']);
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let zero = digits.bytes().all(|b| b == b'0');
    if negative && !zero {
        return None;
    }
    Some(digits.parse().unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_counts_take_no_suffix() {
        for (text, want) in [
            ("0", Some(0)),
            ("12", Some(12)),
            ("+1", Some(1)),
            (" 1", Some(1)),
            ("\t+7", Some(7)),
            ("-0", Some(0)),
            ("99999999999999999999", Some(u64::MAX)),
            ("-1", None),
            ("-99999999999999999999", None),
            ("1k", None),
            ("1 ", None),
            ("", None),
            ("+", None),
            ("x", None),
            ("+-1", None),
        ] {
            assert_eq!(plain(text), want, "{text:?}");
        }
    }
}
