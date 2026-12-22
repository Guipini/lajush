//! What a pattern is made of, as far as Oniguruma's rules for quantifiers and look-behinds go.

use std::rc::Rc;

/// The longest look-behind, in characters.
const FARTHEST: usize = 65_535;

/// A part of a pattern.
#[derive(Debug)]
pub(super) enum Shape {
    /// A character that stands for itself.
    Letter,
    /// One character out of several.
    Class,
    /// What takes up no character, and whether it may stand in a look-behind.
    Anchor(bool),
    /// `\K`.
    Keep,
    /// A look-around: whether it looks back, whether it is negative, and what it looks for.
    Look(bool, bool, Rc<Shape>),
    List(Vec<Shape>),
    Either(Vec<Shape>),
    /// A part so many times at least, and at most if there is such a limit.
    Times(usize, Option<usize>, Rc<Shape>),
    /// A group that no quantifier sees into: `(?>…)`, `(?i:…)`.
    Held(Rc<Shape>),
    /// The capturing group with this number.
    Group(usize),
    /// What refers to a group, and whether it runs the group again.
    Again(usize, bool),
}

impl Shape {
    /// @param parts: what stands one behind the other. @returns it as one part.
    pub(super) fn list(parts: Vec<Shape>) -> Shape {
        let mut flat = Vec::with_capacity(parts.len());
        for part in parts {
            match part {
                Shape::List(parts) => flat.extend(parts),
                part => flat.push(part),
            }
        }
        if flat.len() == 1 { flat.swap_remove(0) } else { Shape::List(flat) }
    }

    /// @param branches: what stands between the `|`, one at least. @returns it as one part.
    pub(super) fn either(mut branches: Vec<Shape>) -> Shape {
        if branches.len() == 1 { branches.swap_remove(0) } else { Shape::Either(branches) }
    }

    /// @returns whether a quantifier may not repeat it.
    pub(super) fn single(&self) -> bool {
        match self {
            Shape::Anchor(_) | Shape::Keep | Shape::Look(..) => true,
            Shape::Either(branches) => branches.iter().any(Shape::single),
            _ => false,
        }
    }

    /// @returns whether only the least number of times counts where a look-behind starts with it.
    fn plain(&self) -> bool {
        match self {
            Shape::Letter | Shape::Class | Shape::Again(_, false) => true,
            Shape::List(parts) => parts.iter().all(|part| matches!(part, Shape::Letter)),
            _ => false,
        }
    }
}

/// @param branches: a pattern. @param groups: its groups. @returns of each group whether something runs it that may be run itself.
pub(super) fn called(branches: &[Shape], groups: &[Option<Rc<Shape>>]) -> Vec<bool> {
    let mut called = vec![false; groups.len()];
    for branch in branches {
        calls(branch, false, groups, &mut called);
    }
    called
}

/// @param shape: a part of a pattern. @param again: whether a group that is run again has it; Oniguruma looks into a `{0}` only then.
/// @param groups: all groups. @param called: gets those that the part runs again.
fn calls(shape: &Shape, again: bool, groups: &[Option<Rc<Shape>>], called: &mut [bool]) {
    match shape {
        Shape::Again(number, true) => {
            let Some(Some(body)) = groups.get(number.wrapping_sub(1)) else { return };
            if !std::mem::replace(&mut called[number - 1], true) {
                calls(body, true, groups, called);
            }
        }
        Shape::Group(number) => {
            if let Some(Some(body)) = groups.get(number.wrapping_sub(1)) {
                calls(body, again, groups, called);
            }
        }
        Shape::List(parts) | Shape::Either(parts) => parts.iter().for_each(|part| calls(part, again, groups, called)),
        Shape::Times(_, Some(0), _) if !again => {}
        Shape::Times(_, _, body) | Shape::Held(body) | Shape::Look(_, _, body) => calls(body, again, groups, called),
        _ => {}
    }
}

/// @param shape: a part of a pattern. @param groups: all groups. @param within: gets the numbers of those that stand in the part.
pub(super) fn holds(shape: &Shape, groups: &[Option<Rc<Shape>>], within: &mut Vec<usize>) {
    match shape {
        Shape::Group(number) => {
            within.push(*number);
            if let Some(Some(body)) = groups.get(number.wrapping_sub(1)) {
                holds(body, groups, within);
            }
        }
        Shape::List(parts) | Shape::Either(parts) => parts.iter().for_each(|part| holds(part, groups, within)),
        Shape::Times(_, _, body) | Shape::Held(body) | Shape::Look(_, _, body) => holds(body, groups, within),
        _ => {}
    }
}

/// @param groups: the groups of a pattern. @param called: which of them are run again.
/// @returns whether one of those runs itself on every way through it, which never ends.
pub(super) fn endless(groups: &[Option<Rc<Shape>>], called: &[bool]) -> bool {
    groups
        .iter()
        .zip(called)
        .enumerate()
        .any(|(at, (body, called))| *called && body.as_ref().is_some_and(|body| runs(body, at + 1, groups, &mut vec![false; groups.len()])))
}

/// @param shape: a part of a pattern. @param number: number of a group. @param groups: all of them. @param seen: those looked into already.
/// @returns whether there is no way through the part that does not run the group.
fn runs(shape: &Shape, number: usize, groups: &[Option<Rc<Shape>>], seen: &mut [bool]) -> bool {
    match shape {
        Shape::Again(called, true) if *called == number => true,
        Shape::Group(inner) | Shape::Again(inner, true) => match groups.get(inner.wrapping_sub(1)) {
            Some(Some(body)) if !std::mem::replace(&mut seen[inner - 1], true) => runs(body, number, groups, seen),
            _ => false,
        },
        Shape::List(parts) => parts.iter().any(|part| runs(part, number, groups, seen)),
        Shape::Either(branches) => branches.iter().all(|branch| runs(branch, number, groups, seen)),
        Shape::Times(least, _, body) => *least > 0 && runs(body, number, groups, seen),
        Shape::Held(body) | Shape::Look(_, _, body) => runs(body, number, groups, seen),
        _ => false,
    }
}

/// How many characters a part takes up, `usize::MAX` for any number, and whether the least of it is certain.
#[derive(Clone, Copy)]
struct Size {
    least: usize,
    most: usize,
    sure: bool,
}

const NONE: Size = Size { least: 0, most: 0, sure: true };
const ONE: Size = Size { least: 1, most: 1, sure: true };
const ANY: Size = Size { least: 0, most: usize::MAX, sure: false };

impl Size {
    /// @param next: size of what stands behind this. @returns that of both.
    fn and(self, next: Size) -> Size {
        let (least, most) = (self.least.saturating_add(next.least), self.most.saturating_add(next.most));
        Size { least, most, sure: self.sure && next.sure }
    }

    /// @param other: size of another branch. @returns that of either.
    fn or(self, other: Size) -> Size {
        let sure = match self.least.cmp(&other.least) {
            std::cmp::Ordering::Less => self.sure,
            std::cmp::Ordering::Equal => self.sure || other.sure,
            std::cmp::Ordering::Greater => other.sure,
        };
        Size { least: self.least.min(other.least), most: self.most.max(other.most), sure }
    }

    /// @param least: how often at least. @param most: at most. @returns the size of that many.
    fn times(self, least: usize, most: Option<usize>) -> Size {
        if most == Some(0) {
            return NONE;
        }
        let most = most.map_or(usize::MAX, |most| self.most.saturating_mul(most));
        Size { least: self.least.saturating_mul(least), most, sure: self.sure }
    }
}

/// Tells whether Oniguruma takes a look-behind.
pub(super) struct Behind<'g> {
    /// The groups of the pattern; one that is not closed yet has no shape.
    groups: &'g [Option<Rc<Shape>>],
    /// The size of each group, once it is known.
    sizes: Vec<Option<Size>>,
    /// The groups on the way to what is looked at.
    within: Vec<usize>,
    /// The groups that were found to be allowed.
    seen: Vec<bool>,
}

impl<'g> Behind<'g> {
    /// @param groups: the groups of the pattern. @param within: the numbers of those that the look-behind stands in.
    pub(super) fn new(groups: &'g [Option<Rc<Shape>>], within: Vec<usize>) -> Self {
        Behind { groups, sizes: vec![None; groups.len()], within, seen: vec![false; groups.len()] }
    }

    /// @param not: whether it is a negative one. @param body: what it looks for. @returns whether it may stand so.
    pub(super) fn takes(&mut self, not: bool, body: &Shape) -> bool {
        if !self.allowed(body, not) {
            return false;
        }
        let size = self.led(body);
        let far = size.least > FARTHEST || (size.most != usize::MAX && size.most > FARTHEST);
        !far && ((size.least == 0 && size.sure) || size.least == size.most)
    }

    /// @param number: number of a group. @returns what is in it, if it is closed.
    fn group(&self, number: usize) -> Option<&'g Rc<Shape>> {
        self.groups.get(number.wrapping_sub(1))?.as_ref()
    }

    /// @param shape: part of a look-behind. @param not: whether that is a negative one. @returns whether it may stand there.
    fn allowed(&mut self, shape: &Shape, not: bool) -> bool {
        match shape {
            Shape::Letter | Shape::Class | Shape::Keep | Shape::Again(_, false) => true,
            Shape::Anchor(allowed) => *allowed,
            Shape::Look(behind, inner, body) => *behind && (not || !inner) && self.allowed(body, not),
            Shape::List(parts) | Shape::Either(parts) => parts.iter().all(|part| self.allowed(part, not)),
            Shape::Times(_, _, body) | Shape::Held(body) => self.allowed(body, not),
            Shape::Group(_) if not => false,
            Shape::Group(number) | Shape::Again(number, true) => match self.group(*number) {
                Some(body) if !std::mem::replace(&mut self.seen[number - 1], true) => self.allowed(body, not),
                _ => true,
            },
        }
    }

    /// @param shape: a part of the pattern.
    fn size(&mut self, shape: &Shape) -> Size {
        match shape {
            Shape::Letter | Shape::Class => ONE,
            Shape::Anchor(_) | Shape::Keep | Shape::Look(..) => Size { sure: false, ..NONE },
            Shape::List(parts) => parts.iter().fold(NONE, |size, part| size.and(self.size(part))),
            Shape::Either(branches) => {
                let sizes: Vec<Size> = branches.iter().map(|branch| self.size(branch)).collect();
                sizes.into_iter().reduce(Size::or).unwrap_or(NONE)
            }
            Shape::Times(least, most, body) => self.size(body).times(*least, *most),
            Shape::Held(body) => self.size(body),
            Shape::Again(number, false) if self.within.contains(number) => Size { sure: false, ..NONE },
            Shape::Group(number) | Shape::Again(number, _) => self.group_size(*number),
        }
    }

    /// @param number: number of a group. @returns its size, any if it runs itself.
    fn group_size(&mut self, number: usize) -> Size {
        if self.within.contains(&number) {
            return ANY;
        }
        let Some(body) = self.group(number) else { return ANY };
        if let Some(size) = self.sizes[number - 1] {
            return size;
        }
        self.within.push(number);
        let size = Size { sure: false, ..self.size(body) };
        self.within.pop();
        self.sizes[number - 1] = Some(size);
        size
    }

    /// @param body: a look-behind. @returns its size, each branch without what its start could repeat.
    fn led(&mut self, body: &Shape) -> Size {
        let Shape::Either(branches) = body else { return self.leading(body).0 };
        let mut left = true;
        let mut sizes = Vec::with_capacity(branches.len());
        for branch in branches {
            let (size, whole) = if left { self.leading(branch) } else { (self.size(branch), true) };
            left &= whole;
            sizes.push(size);
        }
        sizes.into_iter().reduce(Size::or).unwrap_or(NONE)
    }

    /// @param branch: branch of a look-behind. @returns its size without what its start could repeat, and whether anything of it is left.
    fn leading(&mut self, branch: &Shape) -> (Size, bool) {
        let parts = if let Shape::List(parts) = branch { &parts[..] } else { std::slice::from_ref(branch) };
        let (mut size, mut start) = (NONE, true);
        for part in parts {
            size = size.and(match part {
                Shape::Times(least, _, body) if start && body.plain() => {
                    start = *least == 0;
                    self.size(body).times(*least, Some(*least))
                }
                part => {
                    start = false;
                    self.size(part)
                }
            });
        }
        (size, !(start && parts.len() > 1))
    }
}
