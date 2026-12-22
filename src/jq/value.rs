//! jq's values, and what jq does to them: comparing, looking into and changing them.

use std::borrow::Borrow;
use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::ops::{Deref, DerefMut};
use std::rc::Rc;

use super::stack::roomy;
use super::write;

/// How many bytes of a string stand in the value itself.
const SHORT: usize = 22;
/// How many keys an object has before they are hashed.
const LINEAR: usize = 16;

/// A string: a short one in place, else shared.
#[derive(Clone)]
pub(super) enum Str {
    Short(u8, [u8; SHORT]),
    Long(Rc<String>),
}

thread_local! {
    /// Whether each text is to be shared, however short, so that it can be told from an equal one.
    static APART: Cell<bool> = const { Cell::new(false) };
}

/// Whether [`telling_apart`] is on for this thread.
pub(super) fn apart() -> bool {
    APART.get()
}

/// @param on: whether each text that the body makes is to be told from any equal one. @param body: what to run. @returns its result.
pub(super) fn telling_apart<T>(on: bool, body: impl FnOnce() -> T) -> T {
    /// Puts it back as it was, even if the body panics.
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            APART.set(self.0);
        }
    }
    let _restore = Restore(APART.replace(on));
    body()
}

/// @param size: length of a text. @returns whether it stands in the value itself.
fn in_place(size: usize) -> bool {
    size <= SHORT && !APART.get()
}

impl Str {
    pub(super) fn as_str(&self) -> &str {
        match self {
            // SAFETY: only `short` makes one, from the bytes of a `str`.
            Str::Short(size, bytes) => unsafe { std::str::from_utf8_unchecked(&bytes[..usize::from(*size)]) },
            Str::Long(text) => text,
        }
    }

    /// @param text: at most [`SHORT`] bytes.
    fn short(text: &str) -> Self {
        let mut bytes = [0; SHORT];
        bytes[..text.len()].copy_from_slice(text.as_bytes());
        Str::Short(text.len() as u8, bytes)
    }

    /// @param more: text to add at the end.
    fn push(&mut self, more: &str) {
        let size = self.as_str().len() + more.len();
        if in_place(size) {
            let mut text = String::with_capacity(size);
            text.push_str(self.as_str());
            text.push_str(more);
            *self = Str::short(&text);
            return;
        }
        if let Str::Long(text) = self
            && let Some(text) = Rc::get_mut(text)
        {
            text.push_str(more);
            return;
        }
        let mut text = String::with_capacity(size.max(2 * SHORT));
        text.push_str(self.as_str());
        text.push_str(more);
        *self = Str::Long(Rc::new(text));
    }
}

impl From<&str> for Str {
    /// @param text: what it says.
    fn from(text: &str) -> Self {
        if in_place(text.len()) { Str::short(text) } else { Str::Long(Rc::new(text.to_owned())) }
    }
}

impl From<String> for Str {
    /// @param text: what it says.
    fn from(text: String) -> Self {
        if in_place(text.len()) { Str::short(&text) } else { Str::Long(Rc::new(text)) }
    }
}

impl PartialEq for Str {
    /// @param other: another string.
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Str::Short(size, bytes), Str::Short(other_size, other_bytes)) => size == other_size && bytes == other_bytes,
            (Str::Long(text), Str::Long(other)) => Rc::ptr_eq(text, other) || text == other,
            _ => self.as_str() == other.as_str(),
        }
    }
}

impl Eq for Str {}

impl Hash for Str {
    /// @param state: where to put it.
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl Borrow<str> for Str {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

/// How many containers may drop one another in turn before they are taken apart one by one.
const NESTED: usize = 64;

thread_local! {
    /// How many containers are being dropped now, each inside the one before.
    static DROPPING: Cell<usize> = const { Cell::new(0) };
}

/// @param values: what a container held. @returns nothing; however deep they nest, the stack stays flat.
fn bury(values: impl FnOnce() -> Vec<Val>) {
    let nested = DROPPING.get();
    if nested < NESTED {
        DROPPING.set(nested + 1);
        drop(values());
        DROPPING.set(nested);
        return;
    }
    let mut left = values();
    while let Some(value) = left.pop() {
        match value {
            Val::Arr(items) => {
                if let Ok(mut items) = Rc::try_unwrap(items) {
                    left.append(&mut items.0);
                }
            }
            Val::Obj(map) => {
                if let Ok(mut map) = Rc::try_unwrap(map) {
                    left.extend(std::mem::take(&mut map.pairs).into_iter().flatten().map(|pair| pair.1));
                }
            }
            _ => {}
        }
    }
}

/// The items of an array.
#[derive(Clone, Default)]
pub(super) struct List(Vec<Val>);

impl Deref for List {
    type Target = Vec<Val>;

    fn deref(&self) -> &Vec<Val> {
        &self.0
    }
}

impl DerefMut for List {
    fn deref_mut(&mut self) -> &mut Vec<Val> {
        &mut self.0
    }
}

impl Drop for List {
    fn drop(&mut self) {
        if matches!(self.0.last(), Some(Val::Arr(_) | Val::Obj(_))) || self.0.iter().any(Val::holds) {
            bury(|| std::mem::take(&mut self.0));
        }
    }
}

/// An object: its pairs in the order they came, holes where some were taken out.
#[derive(Clone, Default)]
pub(super) struct Map {
    pairs: Vec<Option<(Str, Val)>>,
    count: usize,
    /// Where each key stands, once there are more than [`LINEAR`].
    index: Option<HashMap<Str, usize, foldhash::fast::RandomState>>,
}

/// The pairs of an object, in the order they came.
pub(super) struct Pairs<'a>(std::slice::Iter<'a, Option<(Str, Val)>>);

impl<'a> Iterator for Pairs<'a> {
    type Item = (&'a Str, &'a Val);

    fn next(&mut self) -> Option<Self::Item> {
        self.0.find_map(|pair| pair.as_ref().map(|pair| (&pair.0, &pair.1)))
    }
}

impl Drop for Map {
    fn drop(&mut self) {
        if self.iter().any(|pair| pair.1.holds()) {
            bury(|| std::mem::take(&mut self.pairs).into_iter().flatten().map(|pair| pair.1).collect());
        }
    }
}

impl Map {
    pub(super) fn len(&self) -> usize {
        self.count
    }

    pub(super) fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub(super) fn iter(&self) -> Pairs<'_> {
        Pairs(self.pairs.iter())
    }

    /// @param key: a key. @returns the place of its pair.
    fn find(&self, key: &Str) -> Option<usize> {
        match &self.index {
            Some(index) => index.get(key).copied(),
            None => self.pairs.iter().position(|pair| matches!(pair, Some(pair) if pair.0 == *key)),
        }
    }

    /// @param key: a key. @returns its value.
    pub(super) fn get(&self, key: &Str) -> Option<&Val> {
        self.pairs[self.find(key)?].as_ref().map(|pair| &pair.1)
    }

    /// @param key: a key. @returns its value, to change.
    pub(super) fn get_mut(&mut self, key: &Str) -> Option<&mut Val> {
        let at = self.find(key)?;
        self.pairs[at].as_mut().map(|pair| &mut pair.1)
    }

    /// @param key: a key, new or not. @param value: what it gets.
    pub(super) fn insert(&mut self, key: Str, value: Val) {
        if let Some(old) = self.get_mut(&key) {
            *old = value;
            return;
        }
        if let Some(index) = &mut self.index {
            index.insert(key.clone(), self.pairs.len());
        }
        self.pairs.push(Some((key, value)));
        self.count += 1;
        if self.index.is_none() && self.pairs.len() > LINEAR {
            self.rebuild();
        }
    }

    /// Closes the holes and finds every key's place anew.
    fn rebuild(&mut self) {
        self.pairs.retain(Option::is_some);
        self.index =
            (self.pairs.len() > LINEAR).then(|| self.pairs.iter().flatten().enumerate().map(|(at, pair)| (pair.0.clone(), at)).collect());
    }

    /// @param key: a key to take out.
    fn remove(&mut self, key: &Str) {
        let Some(at) = self.find(key) else { return };
        self.pairs[at] = None;
        self.count -= 1;
        if let Some(index) = &mut self.index {
            index.remove(key);
        }
        if self.pairs.len() > 2 * self.count.max(LINEAR) {
            self.rebuild();
        }
    }

    /// @param change: gives the new value of a pair, or `None` to take it out.
    pub(super) fn change<E>(&mut self, mut change: impl FnMut(Val) -> Result<Option<Val>, E>) -> Result<(), E> {
        let mut holes = false;
        for slot in &mut self.pairs {
            if let Some((key, value)) = slot.take() {
                *slot = change(value)?.map(|value| (key, value));
                holes |= slot.is_none();
            }
        }
        if holes {
            self.count = self.pairs.iter().flatten().count();
            self.rebuild();
        }
        Ok(())
    }

    /// @returns the pairs by key.
    pub(super) fn sorted(&self) -> Vec<(&Str, &Val)> {
        let mut pairs: Vec<(&Str, &Val)> = self.iter().collect();
        pairs.sort_unstable_by(|one, other| one.0.as_str().cmp(other.0.as_str()));
        pairs
    }
}

/// A number whose text jq keeps, since its double would be written otherwise.
pub(super) struct Literal {
    pub(super) value: f64,
    pub(super) text: Box<str>,
}

impl Literal {
    /// @returns whether every digit before the exponent is a zero.
    pub(super) fn is_zero(&self) -> bool {
        !self.text.bytes().take_while(|one| *one != b'E').any(|one| matches!(one, b'1'..=b'9'))
    }

    /// @returns whether it is below zero.
    pub(super) fn is_negative(&self) -> bool {
        self.text.starts_with('-') && !self.is_zero()
    }

    /// @returns it with the other sign and all its digits. A zero is no literal then, so that it becomes `-0`.
    pub(super) fn negated(&self) -> Val {
        if self.is_zero() {
            return Val::Num(-self.value);
        }
        let text = self.text.strip_prefix('-').map_or_else(|| format!("-{}", self.text).into(), Into::into);
        Val::Literal(Rc::new(Literal { value: -self.value, text }))
    }
}

#[derive(Clone, Default)]
pub(super) enum Val {
    #[default]
    Null,
    Bool(bool),
    Num(f64),
    Literal(Rc<Literal>),
    Str(Str),
    Arr(Rc<List>),
    Obj(Rc<Map>),
}

/// A value, or the value an error carries.
pub(super) type Res<T = Val> = Result<T, Val>;

/// @param message: what went wrong. @returns the error jq raises for it.
pub(super) fn fault<T>(message: impl Into<String>) -> Res<T> {
    Err(Val::Str(Str::from(message.into())))
}

impl From<bool> for Val {
    /// @param value: whether it is `true`.
    fn from(value: bool) -> Self {
        Val::Bool(value)
    }
}

impl From<f64> for Val {
    /// @param value: a number.
    fn from(value: f64) -> Self {
        Val::Num(value)
    }
}

impl From<usize> for Val {
    /// @param value: a number.
    fn from(value: usize) -> Self {
        Val::Num(value as f64)
    }
}

impl From<&str> for Val {
    /// @param text: what the string says.
    fn from(text: &str) -> Self {
        Val::Str(Str::from(text))
    }
}

impl From<String> for Val {
    /// @param text: what the string says.
    fn from(text: String) -> Self {
        Val::Str(Str::from(text))
    }
}

impl From<Vec<Val>> for Val {
    /// @param items: those of the array.
    fn from(items: Vec<Val>) -> Self {
        Val::Arr(Rc::new(List(items)))
    }
}

impl From<Map> for Val {
    /// @param map: the pairs of the object.
    fn from(map: Map) -> Self {
        Val::Obj(Rc::new(map))
    }
}

/// @param pairs: keys and values. @returns the object of them.
pub(super) fn object<const N: usize>(pairs: [(&str, Val); N]) -> Val {
    let mut map = Map::default();
    for (key, value) in pairs {
        map.insert(Str::from(key), value);
    }
    Val::from(map)
}

/// @param shared: an array. @returns its items, copied if others hold it too.
pub(super) fn items(shared: Rc<List>) -> Vec<Val> {
    match Rc::try_unwrap(shared) {
        Ok(mut list) => std::mem::take(&mut list.0),
        Err(shared) => shared.0.clone(),
    }
}

/// @param shared: an object. @returns its pairs, copied if others hold it too.
pub(super) fn pairs(shared: Rc<Map>) -> impl Iterator<Item = (Str, Val)> {
    let pairs = match Rc::try_unwrap(shared) {
        Ok(mut map) => std::mem::take(&mut map.pairs),
        Err(shared) => shared.pairs.clone(),
    };
    pairs.into_iter().flatten()
}

/// @param body: a step that may call itself. @returns its result, or an error when values nest too deep for it.
fn step<T>(body: impl FnOnce() -> Res<T>) -> Res<T> {
    roomy(body).unwrap_or_else(|| fault("Too deeply nested"))
}

impl Val {
    fn rank(&self) -> u8 {
        match self {
            Val::Null => 0,
            Val::Bool(false) => 1,
            Val::Bool(true) => 2,
            Val::Num(_) | Val::Literal(_) => 3,
            Val::Str(_) => 4,
            Val::Arr(_) => 5,
            Val::Obj(_) => 6,
        }
    }

    /// Whether it may hold other values.
    fn holds(&self) -> bool {
        matches!(self, Val::Arr(_) | Val::Obj(_))
    }

    /// The name of the type, as jq gives it.
    pub(super) fn kind(&self) -> &'static str {
        ["null", "boolean", "boolean", "number", "string", "array", "object"][usize::from(self.rank())]
    }

    pub(super) fn truthy(&self) -> bool {
        !matches!(self, Val::Null | Val::Bool(false))
    }

    pub(super) fn number(&self) -> Option<f64> {
        match self {
            Val::Num(value) => Some(*value),
            Val::Literal(literal) => Some(literal.value),
            _ => None,
        }
    }

    pub(super) fn text(&self) -> Option<&str> {
        match self {
            Val::Str(text) => Some(text.as_str()),
            _ => None,
        }
    }

    /// The pairs of an object, none for anything else.
    pub(super) fn into_map(self) -> Map {
        match self {
            Val::Obj(map) => Rc::unwrap_or_clone(map),
            _ => Map::default(),
        }
    }

    /// @returns the value again if something else holds it too, so that it is still at hand when this one was changed.
    pub(super) fn shared(&self) -> Option<Val> {
        match self {
            Val::Arr(list) if Rc::strong_count(list) > 1 => Some(self.clone()),
            Val::Obj(map) if Rc::strong_count(map) > 1 => Some(self.clone()),
            _ => None,
        }
    }

    /// @param other: a value. @returns whether it is this very one, as jq tells whether a path still leads to it.
    pub(super) fn identical(&self, other: &Self) -> bool {
        match (self, other) {
            (Val::Num(one), Val::Num(other)) => one.to_bits() == other.to_bits(),
            (Val::Literal(one), Val::Literal(other)) => Rc::ptr_eq(one, other),
            (Val::Str(Str::Long(one)), Val::Str(Str::Long(other))) => Rc::ptr_eq(one, other),
            (Val::Str(one @ Str::Short(..)), Val::Str(other @ Str::Short(..))) => one == other,
            (Val::Str(_), Val::Str(_)) => false,
            (Val::Arr(one), Val::Arr(other)) => Rc::ptr_eq(one, other),
            (Val::Obj(one), Val::Obj(other)) => Rc::ptr_eq(one, other),
            _ => self.rank() == other.rank(),
        }
    }

    /// The compact JSON of the value.
    pub(super) fn json(&self) -> String {
        let mut out = Vec::new();
        write::json(&mut out, &write::Layout::default(), self);
        String::from_utf8(out).unwrap_or_default()
    }

    /// @param room: bytes to keep. @returns the start of the value's JSON, as error messages show it.
    pub(super) fn brief(&self, room: usize) -> String {
        let json = self.json();
        if json.len() <= room {
            return json;
        }
        format!("{}...", String::from_utf8_lossy(&json.as_bytes()[..room - 3]))
    }

    /// The type and the start of the value, as error messages name it.
    pub(super) fn named(&self) -> String {
        format!("{} ({})", self.kind(), self.brief(14))
    }
}

/// @param one: digits of a number as jq keeps them. @param other: another. @returns their order.
fn compare_literals(one: &str, other: &str) -> Ordering {
    /// @param text: a number. @returns its sign, the power of ten of its first digit, and its digits.
    fn parts(text: &str) -> (bool, i64, Vec<u8>) {
        let (negative, text) = text.strip_prefix('-').map_or((false, text), |text| (true, text));
        let (mantissa, exponent) = text.split_once(['e', 'E']).unwrap_or((text, "0"));
        let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        let digits = whole.bytes().chain(fraction.bytes());
        let zeros = digits.clone().take_while(|digit| *digit == b'0').count();
        let mut digits: Vec<u8> = digits.skip(zeros).collect();
        while digits.last() == Some(&b'0') {
            digits.pop();
        }
        if digits.is_empty() {
            return (false, i64::MIN, digits);
        }
        (negative, exponent.parse::<i64>().unwrap_or(0) + whole.len() as i64 - zeros as i64, digits)
    }
    let (one, other) = (parts(one), parts(other));
    match (one.0, other.0) {
        (false, true) => Ordering::Greater,
        (true, false) => Ordering::Less,
        (negative, _) => {
            let order = (one.1, &one.2).cmp(&(other.1, &other.2));
            if negative { order.reverse() } else { order }
        }
    }
}

/// @param one: a value. @param other: another. @returns jq's order of them, as far as neither holds others.
/// A NaN stands before every number, another NaN too.
fn compare_leaves(one: &Val, other: &Val) -> Ordering {
    match (one, other) {
        (Val::Num(_) | Val::Literal(_), Val::Num(_) | Val::Literal(_)) => {
            if let (Val::Literal(one), Val::Literal(other)) = (one, other)
                && !one.value.is_nan()
                && !other.value.is_nan()
            {
                return compare_literals(&one.text, &other.text);
            }
            let (one, other) = (one.number().unwrap_or(f64::NAN), other.number().unwrap_or(f64::NAN));
            if one.is_nan() { Ordering::Less } else { one.partial_cmp(&other).unwrap_or(Ordering::Greater) }
        }
        (Val::Str(one), Val::Str(other)) => one.as_str().cmp(other.as_str()),
        _ => one.rank().cmp(&other.rank()),
    }
}

/// Two containers being compared: the values that are left of each.
enum Pair<'a> {
    Arrays(std::slice::Iter<'a, Val>, std::slice::Iter<'a, Val>),
    Objects(std::vec::IntoIter<(&'a Str, &'a Val)>, std::vec::IntoIter<(&'a Str, &'a Val)>),
}

/// @param one: a value. @param other: another. @returns jq's order of them.
pub(super) fn compare(one: &Val, other: &Val) -> Ordering {
    let mut open: Vec<Pair> = Vec::new();
    let mut here = Some((one, other));
    loop {
        match here {
            Some((Val::Arr(one), Val::Arr(other))) => open.push(Pair::Arrays(one.iter(), other.iter())),
            Some((Val::Obj(one), Val::Obj(other))) => {
                let (one, other) = (one.sorted(), other.sorted());
                let keys = one.iter().map(|pair| pair.0.as_str()).cmp(other.iter().map(|pair| pair.0.as_str()));
                if keys.is_ne() {
                    return keys;
                }
                open.push(Pair::Objects(one.into_iter(), other.into_iter()));
            }
            Some((one, other)) => {
                let order = compare_leaves(one, other);
                if order.is_ne() {
                    return order;
                }
            }
            None => {
                open.pop();
            }
        }
        let (one, other) = match open.last_mut() {
            None => return Ordering::Equal,
            Some(Pair::Arrays(one, other)) => (one.next(), other.next()),
            Some(Pair::Objects(one, other)) => (one.next().map(|pair| pair.1), other.next().map(|pair| pair.1)),
        };
        here = match (one, other) {
            (Some(one), Some(other)) => Some((one, other)),
            (None, None) => None,
            (one, _) => return if one.is_some() { Ordering::Greater } else { Ordering::Less },
        };
    }
}

/// @param one: a value. @param other: another. @returns whether jq calls them equal.
pub(super) fn equal(one: &Val, other: &Val) -> bool {
    let mut left: Vec<(&Val, &Val)> = Vec::new();
    let mut here = (one, other);
    loop {
        match here {
            (Val::Str(one), Val::Str(other)) => {
                if one != other {
                    return false;
                }
            }
            (Val::Num(one), Val::Num(other)) => {
                if one != other {
                    return false;
                }
            }
            (Val::Arr(one), Val::Arr(other)) => {
                if one.len() != other.len() {
                    return false;
                }
                left.extend(one.iter().zip(other.iter()));
            }
            (Val::Obj(one), Val::Obj(other)) => {
                if one.len() != other.len() {
                    return false;
                }
                for (key, value) in one.iter() {
                    let Some(other) = other.get(key) else { return false };
                    left.push((value, other));
                }
            }
            (one, other) => {
                if compare_leaves(one, other).is_ne() {
                    return false;
                }
            }
        }
        match left.pop() {
            Some(next) => here = next,
            None => return true,
        }
    }
}

/// @param one: a sort key. @param other: another. @returns their order; two NaN tie, so that they keep their places.
pub(super) fn sort_order(one: &Val, other: &Val) -> Ordering {
    match compare(one, other) {
        Ordering::Less if compare(other, one).is_lt() => Ordering::Equal,
        order => order,
    }
}

/// @param one: where to look. @param other: what to look for. @returns whether jq finds it.
pub(super) fn contains(one: &Val, other: &Val) -> Res<bool> {
    step(|| match (one, other) {
        (Val::Obj(one), Val::Obj(other)) => {
            for (key, value) in other.iter() {
                let Some(one) = one.get(key) else { return Ok(false) };
                if !contains(one, value)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        (Val::Arr(one), Val::Arr(other)) => {
            for value in other.iter() {
                let mut found = false;
                for one in one.iter() {
                    if contains(one, value)? {
                        found = true;
                        break;
                    }
                }
                if !found {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        (Val::Str(one), Val::Str(other)) => Ok(memchr::memmem::find(one.as_str().as_bytes(), other.as_str().as_bytes()).is_some()),
        _ => Ok(equal(one, other)),
    })
}

/// @param length: items or characters there are. @param key: object with `start` and `end`. @returns the range it means.
fn range_of(length: usize, key: &Map) -> Res<(usize, usize)> {
    // @param name: a bound. @param missing: what stands for a `null`.
    let bound = |name: &str, missing: f64| match key.get(&Str::from(name)) {
        Some(Val::Null) => Ok(missing),
        value => value.and_then(Val::number).map_or_else(|| fault("Array/string slice indices must be integers"), Ok),
    };
    let size = length as f64;
    let (mut start, mut end) = (bound("start", 0.0)?, bound("end", size)?);
    if start.is_nan() {
        start = 0.0;
    }
    if start < 0.0 {
        start += size;
    }
    let start = start.clamp(0.0, size) as usize;
    if end.is_nan() {
        end = size;
    }
    if end < 0.0 {
        end += size;
    }
    let end = if end < 0.0 { start } else { end.ceil().min(size) as usize };
    Ok((start, end.max(start)))
}

/// @param text: a string. @param at: characters to pass over. @returns the byte behind them.
fn byte_at(text: &str, at: usize) -> usize {
    if text.is_ascii() { at.min(text.len()) } else { text.char_indices().nth(at).map_or(text.len(), |(byte, _)| byte) }
}

/// @param index: a number. @returns it as jq cuts it to an index.
fn cut(index: f64) -> i64 {
    index.clamp(-2_147_483_648.0, 2_147_483_647.0) as i64
}

/// @param length: items there are. @param index: wanted item, from the end if negative. @returns its place, if there is one.
fn item_at(length: usize, index: f64) -> Option<usize> {
    if index.is_nan() {
        return None;
    }
    let index = cut(index);
    let index = if index < 0 { index + length as i64 } else { index };
    usize::try_from(index).ok().filter(|index| *index < length)
}

/// @param key: index. @param from: value it does not fit. @returns jq's error for it.
fn unfit(key: &Val, from: &Val) -> Res {
    match key.text() {
        Some(key) if key.len() < 30 => fault(format!("Cannot index {} with string \"{key}\"", from.kind())),
        _ => fault(format!("Cannot index {} with {}", from.kind(), key.kind())),
    }
}

/// @param from: a value. @param key: index. @returns what stands there, as jq's `.[key]` gives it.
pub(super) fn get(from: &Val, key: &Val) -> Res {
    match (from, key) {
        (Val::Obj(map), Val::Str(key)) => Ok(map.get(key).cloned().unwrap_or_default()),
        (Val::Arr(items), Val::Num(index)) => Ok(item_at(items.len(), *index).map_or(Val::Null, |at| items[at].clone())),
        (Val::Arr(items), Val::Literal(index)) => Ok(item_at(items.len(), index.value).map_or(Val::Null, |at| items[at].clone())),
        (Val::Arr(items), Val::Obj(bounds)) => {
            let (start, end) = range_of(items.len(), bounds)?;
            Ok(if start < end && (start, end) == (0, items.len()) { from.clone() } else { Val::from(items[start..end].to_vec()) })
        }
        (Val::Str(text), Val::Obj(bounds)) => {
            let text = text.as_str();
            let (start, end) = range_of(text.chars().count(), bounds)?;
            Ok(Val::from(&text[byte_at(text, start)..byte_at(text, end)]))
        }
        (Val::Arr(items), Val::Arr(wanted)) => Ok(Val::from(places(items, wanted))),
        (Val::Null, Val::Str(_) | Val::Num(_) | Val::Literal(_) | Val::Obj(_)) => Ok(Val::Null),
        _ => unfit(key, from),
    }
}

/// @param items: where to look. @param wanted: run of items to look for. @returns where jq finds it.
/// Behind the end jq meets no value, which equals none.
fn places(items: &[Val], wanted: &[Val]) -> Vec<Val> {
    let mut found = Vec::new();
    for at in 0..items.len() {
        let mut here = false;
        for (far, wanted) in wanted.iter().enumerate() {
            if !items.get(at + far).is_some_and(|item| equal(item, wanted)) {
                here = false;
            } else if far == 0 {
                here = true;
            }
        }
        if here {
            found.push(Val::from(at));
        }
    }
    found
}

/// @param into: a value. @param key: index. @param value: what to put there. @returns the changed value.
pub(super) fn set(into: Val, key: &Val, value: Val) -> Res {
    match (into, key) {
        (Val::Null, Val::Str(key)) => {
            let mut map = Map::default();
            map.insert(key.clone(), value);
            Ok(Val::from(map))
        }
        (Val::Obj(mut map), Val::Str(key)) => {
            Rc::make_mut(&mut map).insert(key.clone(), value);
            Ok(Val::Obj(map))
        }
        (into @ (Val::Null | Val::Arr(_)), Val::Num(_) | Val::Literal(_)) => {
            let index = key.number().unwrap_or(f64::NAN);
            if index.is_nan() {
                return fault("Cannot set array element at NaN index");
            }
            let mut items = if let Val::Arr(items) = into { items } else { Rc::default() };
            let index = cut(index);
            if index > i64::from(i32::MAX >> 2) {
                return fault("Array index too large");
            }
            let index = if index < 0 { index + items.len() as i64 } else { index };
            let Ok(at) = usize::try_from(index) else { return fault("Out of bounds negative array index") };
            let list = Rc::make_mut(&mut items);
            if at >= list.len() {
                list.resize(at + 1, Val::Null);
            }
            list[at] = value;
            Ok(Val::Arr(items))
        }
        (into @ (Val::Null | Val::Arr(_)), Val::Obj(bounds)) => {
            let mut items = if let Val::Arr(items) = into { items } else { Rc::default() };
            let (start, end) = range_of(items.len(), bounds)?;
            let Val::Arr(new) = value else { return fault("A slice of an array can only be assigned another array") };
            Rc::make_mut(&mut items).splice(start..end, self::items(new));
            Ok(Val::Arr(items))
        }
        (Val::Str(_), Val::Obj(_)) => fault("Cannot update string slices"),
        (into, _) => fault(format!("Cannot update field at {} index of {}", key.kind(), into.kind())),
    }
}

/// @param from: a value. @param key: index. @returns whether jq's `has` finds it.
pub(super) fn has(from: &Val, key: &Val) -> Res<bool> {
    match (from, key) {
        (Val::Null, _) => Ok(false),
        (Val::Obj(map), Val::Str(key)) => Ok(map.get(key).is_some()),
        (Val::Arr(items), Val::Num(_) | Val::Literal(_)) => {
            let index = key.number().unwrap_or(f64::NAN);
            Ok(index.trunc() >= 0.0 && index.trunc() < items.len() as f64)
        }
        _ => fault(format!("Cannot check whether {} has a {} key", from.kind(), key.kind())),
    }
}

/// @param from: a value. @param path: keys to follow. @returns what stands at the end of the path.
pub(super) fn get_path(from: &Val, path: &[Val]) -> Res {
    let mut value = from.clone();
    for key in path {
        value = get(&value, key)?;
    }
    Ok(value)
}

/// @param into: a value. @param path: keys to follow. @param value: what to put at the end. @returns the changed value.
pub(super) fn set_path(into: Val, path: &[Val], value: Val) -> Res {
    change_path(into, path, &mut |_| Ok(value.clone()))
}

/// @param into: a value. @param path: keys to follow. @param change: gives the new value at the end from the old one.
/// @returns the changed value; the old one is handed over, so that what only it holds is changed in place. Whether a key can be set shows before going on.
pub(super) fn change_path<E: From<Val>>(mut into: Val, path: &[Val], change: &mut dyn FnMut(Val) -> Result<Val, E>) -> Result<Val, E> {
    let Some((key, rest)) = path.split_first() else { return change(into) };
    let changed = roomy(|| {
        let slot = match (&mut into, key) {
            (Val::Obj(map), Val::Str(key)) => Rc::make_mut(map).get_mut(key),
            (Val::Arr(items), Val::Num(index)) => match item_at(items.len(), *index) {
                Some(at) => Rc::make_mut(items).get_mut(at),
                None => None,
            },
            _ => None,
        };
        if let Some(slot) = slot {
            *slot = change_path(std::mem::take(slot), rest, change)?;
            return Ok(into);
        }
        let old = get(&into, key)?;
        if !matches!(key, Val::Obj(_)) {
            into = set(into, key, Val::Null)?;
        }
        Ok(set(into, key, change_path(old, rest, change)?)?)
    });
    changed.unwrap_or_else(|| Err(E::from(Val::from("Too deeply nested"))))
}

/// @param from: a value. @param keys: sorted indexes. @returns it without what stands there.
fn delete_keys(from: Val, keys: &[&Val]) -> Res {
    match from {
        Val::Null => Ok(Val::Null),
        from if keys.is_empty() => Ok(from),
        Val::Arr(mut items) => {
            let length = items.len();
            let mut gone = vec![false; length];
            for key in keys {
                match key {
                    Val::Num(_) | Val::Literal(_) => {
                        if let Some(at) = item_at(length, key.number().unwrap_or(f64::NAN)) {
                            gone[at] = true;
                        }
                    }
                    Val::Obj(bounds) => {
                        let (start, end) = range_of(length, bounds)?;
                        gone[start..end].fill(true);
                    }
                    key => return fault(format!("Cannot delete {} element of array", key.kind())),
                }
            }
            let mut at = 0;
            Rc::make_mut(&mut items).retain(|_| {
                at += 1;
                !gone[at - 1]
            });
            Ok(Val::Arr(items))
        }
        Val::Obj(mut map) => {
            for key in keys {
                match key {
                    Val::Str(key) => Rc::make_mut(&mut map).remove(key),
                    key => return fault(format!("Cannot delete {} field of object", key.kind())),
                }
            }
            Ok(Val::Obj(map))
        }
        from => fault(format!("Cannot delete fields from {}", from.kind())),
    }
}

/// @param from: a value. @param paths: sorted paths, each longer than `start`. @param start: keys followed already.
fn delete_sorted(mut from: Val, paths: &[&[Val]], start: usize) -> Res {
    let mut keys: Vec<&Val> = Vec::new();
    let mut at = 0;
    while at < paths.len() {
        let key = &paths[at][start];
        let same = paths[at..].iter().take_while(|path| equal(key, &path[start])).count().max(1);
        let below = &paths[at..at + same];
        at += same;
        if below[0].len() == start + 1 {
            keys.push(key);
            continue;
        }
        let part = get(&from, key)?;
        if !matches!(part, Val::Null) {
            let part = step(|| delete_sorted(part, below, start + 1))?;
            from = set(from, key, part)?;
        }
    }
    delete_keys(from, &keys)
}

/// @param from: a value. @param paths: array of paths. @returns it without what stands at their ends.
pub(super) fn delete_paths(from: Val, paths: &Val) -> Res {
    let Val::Arr(paths) = paths else { return fault("Paths must be specified as an array") };
    let mut sorted: Vec<&Val> = paths.iter().collect();
    sorted.sort_by(|one, other| sort_order(one, other));
    let mut keys: Vec<&[Val]> = Vec::with_capacity(sorted.len());
    for path in sorted {
        let Val::Arr(path) = path else { return fault(format!("Path must be specified as array, not {}", path.kind())) };
        keys.push(path);
    }
    match keys.first() {
        None => Ok(from),
        Some([]) => Ok(Val::Null),
        Some(_) => delete_sorted(from, &keys, 0),
    }
}

/// The operators that take two values.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Op {
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
    Equal,
    Unequal,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
}

/// @param one: left value. @param other: right value. @param what: what jq says of them. @returns jq's error for the pair.
pub(super) fn mismatch<T>(one: &Val, other: &Val, what: &str) -> Res<T> {
    fault(format!("{} and {} {what}", one.named(), other.named()))
}

/// @param one: object to add to. @param other: object whose pairs win; objects in both are merged in turn.
fn merge(one: &mut Rc<Map>, other: Rc<Map>) -> Res<()> {
    if other.is_empty() {
        return Ok(());
    }
    step(|| {
        let one = Rc::make_mut(one);
        for (key, value) in pairs(other) {
            match (one.get_mut(&key), value) {
                (Some(Val::Obj(one)), Val::Obj(other)) => merge(one, other)?,
                (Some(old), value) => *old = value,
                (None, value) => one.insert(key, value),
            }
        }
        Ok(())
    })
}

/// @param value: a number. @returns it cut to a whole number, as C casts it.
fn whole(value: f64) -> i64 {
    value as i64
}

/// @param op: operator. @param one: left value. @param other: right value. @returns the result.
pub(super) fn apply(op: Op, one: Val, other: Val) -> Res {
    let numbers = one.number().zip(other.number());
    match op {
        Op::Equal => Ok(Val::Bool(equal(&one, &other))),
        Op::Unequal => Ok(Val::Bool(!equal(&one, &other))),
        Op::Less => Ok(Val::Bool(compare(&one, &other).is_lt())),
        Op::LessEqual => Ok(Val::Bool(compare(&one, &other).is_le())),
        Op::Greater => Ok(Val::Bool(compare(&one, &other).is_gt())),
        Op::GreaterEqual => Ok(Val::Bool(compare(&one, &other).is_ge())),
        Op::Add => {
            if let Some((one, other)) = numbers {
                return Ok(Val::Num(one + other));
            }
            match (one, other) {
                (Val::Null, value) | (value, Val::Null) => Ok(value),
                (Val::Str(mut one), Val::Str(other)) => {
                    one.push(other.as_str());
                    Ok(Val::Str(one))
                }
                (Val::Arr(mut one), Val::Arr(other)) => {
                    if one.is_empty() && !other.is_empty() && Rc::strong_count(&other) == 1 {
                        return Ok(Val::Arr(other));
                    }
                    if !other.is_empty() {
                        Rc::make_mut(&mut one).extend(items(other));
                    }
                    Ok(Val::Arr(one))
                }
                (Val::Obj(mut one), Val::Obj(other)) => {
                    if !other.is_empty() {
                        let into = Rc::make_mut(&mut one);
                        for (key, value) in pairs(other) {
                            into.insert(key, value);
                        }
                    }
                    Ok(Val::Obj(one))
                }
                (one, other) => mismatch(&one, &other, "cannot be added"),
            }
        }
        Op::Subtract => {
            if let Some((one, other)) = numbers {
                return Ok(Val::Num(one - other));
            }
            match (one, other) {
                (Val::Arr(mut one), Val::Arr(other)) => {
                    Rc::make_mut(&mut one).retain(|item| !other.iter().any(|gone| equal(item, gone)));
                    Ok(Val::Arr(one))
                }
                (one, other) => mismatch(&one, &other, "cannot be subtracted"),
            }
        }
        Op::Multiply => {
            if let Some((one, other)) = numbers {
                return Ok(Val::Num(one * other));
            }
            match (one, other) {
                (Val::Str(text), count @ (Val::Num(_) | Val::Literal(_))) | (count @ (Val::Num(_) | Val::Literal(_)), Val::Str(text)) => {
                    let count = count.number().unwrap_or(f64::NAN);
                    if count.is_nan() || count < 0.0 {
                        return Ok(Val::Null);
                    }
                    let (text, count) = (text.as_str(), count as usize);
                    let size = text.len().checked_mul(count);
                    if size.is_none_or(|size| size > i32::MAX as usize) {
                        return fault("Repeat string result too long");
                    }
                    Ok(Val::from(text.repeat(count)))
                }
                (Val::Obj(mut one), Val::Obj(other)) => {
                    merge(&mut one, other)?;
                    Ok(Val::Obj(one))
                }
                (one, other) => mismatch(&one, &other, "cannot be multiplied"),
            }
        }
        Op::Divide => match numbers {
            Some((_, 0.0)) => mismatch(&one, &other, "cannot be divided because the divisor is zero"),
            Some((one, other)) => Ok(Val::Num(one / other)),
            None => match (&one, &other) {
                (Val::Str(text), Val::Str(separator)) => Ok(split(text.as_str(), separator.as_str())),
                _ => mismatch(&one, &other, "cannot be divided"),
            },
        },
        Op::Remainder => match numbers {
            Some((left, right)) if left.is_nan() || right.is_nan() => Ok(Val::Num(f64::NAN)),
            Some((_, right)) if whole(right) == 0 => mismatch(&one, &other, "cannot be divided (remainder) because the divisor is zero"),
            Some((left, right)) => Ok(Val::Num(whole(left).wrapping_rem(whole(right)) as f64)),
            None => mismatch(&one, &other, "cannot be divided (remainder)"),
        },
    }
}

/// @param text: a string. @param separator: what stands between the parts. @returns the parts.
pub(super) fn split(text: &str, separator: &str) -> Val {
    if text.is_empty() {
        return Val::from(Vec::new());
    }
    if separator.is_empty() {
        let mut bytes = [0; 4];
        return Val::from(text.chars().map(|one| Val::from(&*one.encode_utf8(&mut bytes))).collect::<Vec<_>>());
    }
    let mut parts = Vec::new();
    let mut from = 0;
    for at in memchr::memmem::find_iter(text.as_bytes(), separator.as_bytes()) {
        parts.push(Val::from(&text[from..at]));
        from = at + separator.len();
    }
    parts.push(Val::from(&text[from..]));
    Val::from(parts)
}
