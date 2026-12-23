//! Changes of case, a character at a time, as the C library that bash asks makes them: a
//! character whose other case is several characters keeps its own.

/// A change of case.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaseChange {
    /// To upper case.
    Upper,
    /// To lower case.
    Lower,
    /// To the other one.
    Toggle,
}

impl CaseChange {
    /// Changes a character.
    ///
    /// # Arguments
    ///
    /// * `c` - The character.
    pub fn apply(self, c: char) -> char {
        match self {
            Self::Toggle if c.is_uppercase() => Self::Lower.apply(c),
            Self::Upper | Self::Toggle => {
                let mut upper = c.to_uppercase();
                match (upper.next(), upper.next()) {
                    (Some(upper), None) => upper,
                    _ => c,
                }
            }
            // The one whose lower case is two characters, `İ`, is `i` with a dot added.
            Self::Lower => c.to_lowercase().next().unwrap_or(c),
        }
    }

    /// Changes every character of a text.
    ///
    /// # Arguments
    ///
    /// * `text` - The text.
    pub fn apply_to(self, text: &str) -> String {
        text.chars().map(|c| self.apply(c)).collect()
    }

    /// Changes the first character of a text.
    ///
    /// # Arguments
    ///
    /// * `text` - The text.
    pub fn apply_to_first(self, text: &str) -> String {
        let mut rest = text.chars();
        rest.next()
            .map(|c| self.apply(c))
            .into_iter()
            .chain(rest)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_character_stays_one_character() {
        for (change, text, expected) in [
            (
                CaseChange::Upper,
                "stra\u{df}e \u{149} \u{1c6}",
                "STRA\u{df}E \u{149} \u{1c4}",
            ),
            (
                CaseChange::Lower,
                "\u{130} \u{391}\u{3a3}",
                "i \u{3b1}\u{3c3}",
            ),
            (CaseChange::Toggle, "aBc \u{e9}", "AbC \u{c9}"),
        ] {
            assert_eq!(change.apply_to(text), expected);
        }
        assert_eq!(CaseChange::Upper.apply_to_first("\u{e9}a"), "\u{c9}a");
        assert_eq!(CaseChange::Upper.apply_to_first(""), "");
    }
}
