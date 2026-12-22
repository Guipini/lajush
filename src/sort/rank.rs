//! A sort key as one number, made once for each line: most lines are told apart by it alone. A lower rank is a key that sorts first;
//! the lowest bit says that equal ranks do not settle it.

/// The digits of a number that a rank holds.
const DIGITS: usize = 33;
/// Where a number's count of digits before the point starts, and the rank of 0.
const SIZE: u32 = 111;
const ZERO: u128 = 1 << 119;
/// The digits of a number that one step takes.
const STEP: usize = 19;
/// The powers of ten.
static TENS: [u128; DIGITS + 1] = {
    let mut tens = [1; DIGITS + 1];
    let mut n = 1;
    while n < tens.len() {
        tens[n] = tens[n - 1] * 10;
        n += 1;
    }
    tens
};

/// @param key: bytes that compare as they are.
pub(super) fn text(key: &[u8]) -> u128 {
    let mut head = [0; 16];
    let len = key.len().min(15);
    head[..len].copy_from_slice(&key[..len]);
    head[15] = if key.len() > len { u8::MAX } else { 2 * len as u8 };
    u128::from_be_bytes(head)
}

/// @param key: what `-n` compares, without the blanks before it.
pub(super) fn number(key: &[u8]) -> u128 {
    // @param bytes: what may start with digits. @returns those.
    let digits = |bytes: &[u8]| bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    let (minus, key) = key.strip_prefix(b"-").map_or((false, key), |key| (true, key));
    let key = &key[key.iter().take_while(|&&b| b == b'0').count()..];
    let (whole, rest) = key.split_at(digits(key));
    let part = rest.strip_prefix(b".").map_or(&[][..], |part| &part[..digits(part)]);
    let magnitude = if whole.len() < 255 {
        let mut steps = [0u64; 2];
        let mut all = whole.iter().chain(part);
        let held = all.by_ref().take(DIGITS).enumerate().map(|(n, b)| steps[n / STEP] = steps[n / STEP] * 10 + u64::from(b - b'0')).count();
        let value = u128::from(steps[0]) * TENS[held.saturating_sub(STEP)] + u128::from(steps[1]);
        (whole.len() as u128) << SIZE | (value * TENS[DIGITS - held]) << 1 | u128::from(all.any(|&b| b != b'0'))
    } else {
        255 << SIZE | 1
    };
    if minus { ZERO - magnitude } else { ZERO + magnitude }
}

/// @param unit: the order of the unit after a number. @param number: the number's rank.
pub(super) fn human(unit: i32, number: u128) -> u128 {
    ((unit + 16) as u128) << 120 | number
}

/// @param number: what `-g` read; nothing sorts first, then what is not a number.
pub(super) fn general(number: Option<f64>) -> u128 {
    let place = match number {
        None => 0,
        Some(number) if number.is_nan() => 1 + u128::from(number.is_sign_positive()),
        Some(number) => {
            let bits = (number + 0.0).to_bits();
            3 + u128::from(if bits >> 63 == 1 { !bits } else { bits | 1 << 63 })
        }
    };
    place << 1
}

/// @param place: a small number that settles the order.
pub(super) fn place(place: i32) -> u128 {
    (place as u128) << 1
}

/// @param hash: that of the key.
pub(super) fn hash(hash: u64) -> u128 {
    u128::from(hash) << 1 | 1
}

/// Bits written one after another, the first the most important.
struct Bits {
    held: u128,
    room: u32,
}

impl Bits {
    /// @param value: what to add. @param width: its bits. What finds no room is left out.
    fn push(&mut self, value: u32, width: u32) {
        let fits = width.min(self.room);
        self.room -= fits;
        self.held |= u128::from(value >> (width - fits)) << self.room;
    }
}

/// @param class: what names of a kind have in common. @param name: a name without its suffix. @param order: how `verrevcmp` orders the byte at an offset, from -2 on; the end of a name and a digit count as numbers there.
pub(super) fn version(class: u32, name: &[u8], order: impl Fn(&[u8], usize) -> i32) -> u128 {
    let mut bits = Bits { held: 0, room: u128::BITS - 1 };
    bits.push(class, 3);
    let mut at = 0;
    while bits.room > 0 {
        while name.get(at).is_some_and(|b| !b.is_ascii_digit()) && bits.room > 0 {
            bits.push((order(name, at) + 2) as u32, 10);
            at += 1;
        }
        bits.push(1, 10);
        at += name[at..].iter().take_while(|&&b| b == b'0').count();
        let digits = name[at..].iter().take_while(|b| b.is_ascii_digit()).count();
        bits.push(digits.min(255) as u32, 8);
        if digits >= 255 {
            break;
        }
        name[at..at + digits].iter().for_each(|b| bits.push(u32::from(b - b'0'), 4));
        at += digits;
    }
    bits.held << 1 | 1
}
