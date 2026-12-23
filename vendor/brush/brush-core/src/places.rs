//! Assigning to what a name stands for: a variable, or an element of an array, written so or
//! reached through name references.

use std::borrow::Cow;
use std::io::Write;

use brush_parser::ast;

use crate::env::{
    EnvironmentLookup, EnvironmentScope, Reached, split_element, valid_reference_target,
    valid_variable_name,
};
use crate::variables::{
    ArrayLiteral, ShellValue, ShellValueLiteral, ShellValueUnsetType, ShellVariable,
};
use crate::{ExecutionParameters, Shell, arithmetic, error, expansion, extensions};

/// What an assignment goes to.
#[derive(Clone, Debug)]
pub struct Place {
    /// The name of the variable.
    pub name: String,
    /// The key of the element, for one of an array's: evaluated, for an indexed array.
    pub key: Option<String>,
    /// Where to look for the variable.
    pub lookup: EnvironmentLookup,
    /// Whether the variable is a name reference that doesn't refer to anything yet, which is
    /// what's assigned then.
    pub is_unbound: bool,
}

impl Place {
    /// Returns the place of a whole variable.
    ///
    /// # Arguments
    ///
    /// * `name` - The variable's name.
    pub(crate) fn variable(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            key: None,
            lookup: EnvironmentLookup::Anywhere,
            is_unbound: false,
        }
    }
}

/// Says that name references lead back to the one of the given name.
///
/// # Arguments
///
/// * `shell` - The shell.
/// * `params` - The parameters of the command that follows them.
/// * `name` - The name.
pub(crate) fn warn_circular(
    shell: &Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    name: &str,
) {
    let _ = writeln!(
        params.stderr(shell),
        "warning: {name}: circular name reference"
    );
}

/// Finds what an assignment to the given name goes to.
///
/// # Arguments
///
/// * `shell` - The shell.
/// * `params` - The parameters of the command that assigns.
/// * `name` - The name.
/// * `subscript` - The subscript after it, as written.
pub async fn find(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    name: &str,
    subscript: Option<&str>,
) -> Result<Place, error::Error> {
    if !shell.env().is_reference(name) {
        let Some(subscript) = subscript else {
            return Ok(Place::variable(name));
        };
        let key = find_key(shell, params, name, subscript).await?;
        return Ok(Place {
            key: Some(key),
            ..Place::variable(name)
        });
    }

    let (name, subscript, lookup) = match shell.env().follow(name) {
        Reached::Variable(target) => (
            target.to_owned(),
            subscript.map(str::to_owned),
            EnvironmentLookup::Anywhere,
        ),
        Reached::Element(array, given) if subscript.is_none() => {
            let array = match shell.env().follow(array) {
                Reached::Variable(array) => array.to_owned(),
                _ => return Err(error::ErrorKind::InvalidIdentifier(array.to_owned()).into()),
            };
            (array, Some(given.to_owned()), EnvironmentLookup::Anywhere)
        }
        Reached::Element(array, given) => {
            let target = std::format!("{array}[{given}]");
            return Err(error::ErrorKind::InvalidIdentifier(target).into());
        }
        Reached::Unbound(name) if subscript.is_none() => {
            return Ok(Place {
                is_unbound: true,
                ..Place::variable(name)
            });
        }
        Reached::Unbound(_) => {
            return Err(error::ErrorKind::InvalidIdentifier(String::new()).into());
        }
        Reached::Circular(name) => {
            if shell.env().get_own_global(name).is_none() {
                return Err(error::ErrorKind::CircularNameReference(name.to_owned()).into());
            }
            warn_circular(shell, params, name);
            (
                name.to_owned(),
                subscript.map(str::to_owned),
                EnvironmentLookup::OnlyInGlobal,
            )
        }
    };

    let key = match subscript {
        Some(subscript) => Some(find_key(shell, params, &name, &subscript).await?),
        None => None,
    };
    Ok(Place {
        name,
        key,
        lookup,
        is_unbound: false,
    })
}

/// Works out which element of an array a subscript is about: an associative array's key is the
/// expanded text, an indexed array's the number it evaluates to.
///
/// # Arguments
///
/// * `shell` - The shell.
/// * `params` - The parameters of the command that assigns.
/// * `array` - The array's name; it needn't exist.
/// * `subscript` - The subscript, as written.
pub async fn find_key(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    array: &str,
    subscript: &str,
) -> Result<String, error::Error> {
    let array_type = array_type(shell, array);
    find_key_in(shell, params, array, array_type, subscript).await
}

/// Works out which element a subscript is about, as [`find_key`] does, for an array that may only
/// become the given kind.
///
/// # Arguments
///
/// * `shell` - The shell.
/// * `params` - The parameters of the command that assigns.
/// * `array` - The array's name; it needn't exist.
/// * `array_type` - Which kind of array it is or will be.
/// * `subscript` - The subscript, as written.
pub async fn find_key_in(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    array: &str,
    array_type: ShellValueUnsetType,
    subscript: &str,
) -> Result<String, error::Error> {
    let expanded = if subscript.contains(['$', '`', '\\', '\'', '"']) {
        Cow::Owned(expansion::basic_expand_word(shell, params, subscript).await?)
    } else {
        Cow::Borrowed(subscript)
    };
    key_of(shell, array, array_type, &expanded).map_err(|err| match err.kind() {
        error::ErrorKind::BadArraySubscript(_) | error::ErrorKind::ArrayIndexOutOfRange(_) => {
            error::ErrorKind::BadArraySubscript(std::format!("{array}[{subscript}]")).into()
        }
        _ => err,
    })
}

/// Returns which kind of array the variable a name leads to is.
///
/// # Arguments
///
/// * `shell` - The shell.
/// * `name` - The name.
fn array_type(shell: &Shell<impl extensions::ShellExtensions>, name: &str) -> ShellValueUnsetType {
    shell
        .env()
        .get(name)
        .map_or(ShellValueUnsetType::Untyped, |(_, var)| {
            var.value().array_type()
        })
}

/// Works out which element of an array an expanded subscript is about.
///
/// # Arguments
///
/// * `shell` - The shell.
/// * `array` - The array's name; it needn't exist.
/// * `array_type` - Which kind of array it is or will be.
/// * `subscript` - The subscript, expanded.
pub fn key_of(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    array: &str,
    array_type: ShellValueUnsetType,
    subscript: &str,
) -> Result<String, error::Error> {
    let is_associative = matches!(array_type, ShellValueUnsetType::AssociativeArray);
    if subscript.is_empty() || (!is_associative && matches!(subscript, "@" | "*")) {
        let element = std::format!("{array}[{subscript}]");
        return Err(error::ErrorKind::BadArraySubscript(element).into());
    }
    if is_associative {
        return Ok(subscript.to_owned());
    }
    evaluate_text(shell, subscript.to_owned())
}

/// Expands the elements of a compound assignment (`(a [k]=b)`).
///
/// # Arguments
///
/// * `shell` - The shell.
/// * `params` - The parameters of the command that assigns.
/// * `elements` - The elements.
pub async fn expand_elements(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    elements: &[ast::ArrayElement<ast::Word>],
) -> Result<ArrayLiteral, error::Error> {
    let mut expanded = Vec::with_capacity(elements.len());
    for element in elements {
        let value = &element.value;
        if let Some(key) = &element.key {
            let key = expansion::basic_expand_assignment_word(shell, params, key).await?;
            let value = expansion::basic_expand_assignment_word(shell, params, value).await?;
            expanded.push(ast::ArrayElement {
                key: Some(key),
                append: element.append,
                value,
            });
        } else {
            // An element without a key is a word that can expand to several.
            let values = expansion::expand_array_element(shell, params, value).await?;
            let values = values.into_iter();
            expanded.extend(values.map(|value| ast::ArrayElement::new(None, value)));
        }
    }
    Ok(ArrayLiteral(expanded))
}

/// Settles what a value becomes in the variable it's assigned to: elements get the keys they go
/// to, and an integer variable's values are evaluated.
///
/// # Arguments
///
/// * `shell` - The shell.
/// * `params` - The parameters of the command that assigns.
/// * `target` - The variable.
/// * `value` - The value, expanded.
/// * `append` - Whether the value is added to the variable's.
pub fn settle(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    target: &Target<'_>,
    value: ShellValueLiteral,
    append: bool,
) -> Result<ShellValueLiteral, error::Error> {
    let value = match value {
        ShellValueLiteral::Array(literal)
            if matches!(target.array_type, ShellValueUnsetType::AssociativeArray) =>
        {
            ShellValueLiteral::Array(pair_up(shell, params, target.name, literal))
        }
        ShellValueLiteral::Array(literal)
            if literal.0.iter().any(|element| element.key.is_some()) =>
        {
            let last = if append { target.last_index } else { None };
            ShellValueLiteral::Array(number(shell, params, literal, last)?)
        }
        value => value,
    };
    if target.is_integer {
        evaluate(shell, value)
    } else {
        Ok(value)
    }
}

/// What [`settle`] has to know about the variable a value is assigned to.
#[derive(Clone, Copy, Debug)]
pub struct Target<'a> {
    /// The variable's name.
    pub name: &'a str,
    /// Which kind of array it is, or will be once assigned to.
    pub array_type: ShellValueUnsetType,
    /// Whether it's an integer variable.
    pub is_integer: bool,
    /// The last index of an indexed array.
    pub last_index: Option<u64>,
}

impl<'a> Target<'a> {
    /// Describes a variable.
    ///
    /// # Arguments
    ///
    /// * `name` - The variable's name.
    /// * `var` - The variable, if it exists.
    pub fn new(name: &'a str, var: Option<&ShellVariable>) -> Self {
        Self {
            name,
            array_type: var.map_or(ShellValueUnsetType::Untyped, |var| var.value().array_type()),
            is_integer: var.is_some_and(ShellVariable::is_treated_as_integer),
            last_index: var.and_then(|var| match var.value() {
                ShellValue::IndexedArray(elements) => {
                    elements.last_key_value().map(|(index, _)| *index)
                }
                _ => None,
            }),
        }
    }
}

/// Gives the elements assigned to an associative array their keys. The first one says how the
/// rest are read: with keys, or as keys and values in turn. What can't be is reported and left
/// out, as in bash.
///
/// # Arguments
///
/// * `shell` - The shell.
/// * `params` - The parameters of the command that assigns.
/// * `name` - The array's name.
/// * `literal` - The elements.
fn pair_up(
    shell: &Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    name: &str,
    literal: ArrayLiteral,
) -> ArrayLiteral {
    let mut stderr = params.stderr(shell);
    let has_keys = literal
        .0
        .first()
        .is_some_and(|element| element.key.is_some());
    let mut elements = Vec::with_capacity(literal.0.len());
    if has_keys {
        for element in literal.0 {
            let value = &element.value;
            let _ = match &element.key {
                None => writeln!(
                    stderr,
                    "{name}: {value}: must use subscript when assigning associative array"
                ),
                Some(key) if key.is_empty() => {
                    writeln!(stderr, "['']='{value}': bad array subscript")
                }
                Some(_) => {
                    elements.push(element);
                    Ok(())
                }
            };
        }
        return ArrayLiteral(elements);
    }

    let mut texts = literal.0.into_iter().map(|element| element.to_string());
    while let Some(key) = texts.next() {
        let value = texts.next().unwrap_or_default();
        if key.is_empty() {
            let _ = writeln!(stderr, "'': bad array subscript");
        } else {
            elements.push(ast::ArrayElement::new(Some(key), value));
        }
    }
    ArrayLiteral(elements)
}

/// Evaluates the keys of the elements assigned to an indexed array. One that counts from the end
/// counts from that of what's been assigned so far.
///
/// # Arguments
///
/// * `shell` - The shell.
/// * `params` - The parameters of the command that assigns.
/// * `literal` - The elements.
/// * `last` - The last index the array has already.
fn number(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    literal: ArrayLiteral,
    last: Option<u64>,
) -> Result<ArrayLiteral, error::Error> {
    let end_of = |index: Option<u64>| index.map_or(0, |index| index.wrapping_add(1).cast_signed());
    let mut end = end_of(last);
    let mut next = end;
    let mut elements = Vec::with_capacity(literal.0.len());
    for element in literal.0 {
        if let Some(key) = &element.key {
            let index = if key.is_empty() || matches!(key.as_str(), "@" | "*") {
                -1 - end
            } else {
                evaluate_text(shell, key.clone())?.parse().unwrap_or(0)
            };
            next = if index < 0 { index + end } else { index };
            if next < 0 {
                writeln!(params.stderr(shell), "{element}: bad array subscript")?;
                next = end;
                continue;
            }
        }
        elements.push(ast::ArrayElement {
            key: Some(next.cast_unsigned().to_string()),
            ..element
        });
        next = next.wrapping_add(1);
        end = end.max(next);
    }
    Ok(ArrayLiteral(elements))
}

/// Evaluates what's assigned to an integer variable, as bash does: any arithmetic expression.
///
/// # Arguments
///
/// * `shell` - The shell.
/// * `value` - The value to assign.
fn evaluate(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    value: ShellValueLiteral,
) -> Result<ShellValueLiteral, error::Error> {
    Ok(match value {
        ShellValueLiteral::Scalar(text) => ShellValueLiteral::Scalar(evaluate_text(shell, text)?),
        ShellValueLiteral::Array(literal) => {
            let mut elements = Vec::with_capacity(literal.0.len());
            for element in literal.0 {
                let value = evaluate_text(shell, element.value)?;
                elements.push(ast::ArrayElement { value, ..element });
            }
            ShellValueLiteral::Array(ArrayLiteral(elements))
        }
    })
}

/// Evaluates one value assigned to an integer variable.
///
/// # Arguments
///
/// * `shell` - The shell.
/// * `text` - The value's text.
fn evaluate_text(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    text: String,
) -> Result<String, error::Error> {
    let digits = text.strip_prefix('-').unwrap_or(&text);
    let is_plain = digits.len() < 19
        && !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && (digits.len() == 1 || !digits.starts_with('0'));
    if is_plain {
        return Ok(text);
    }

    let expr = brush_parser::arithmetic::parse(&text)
        .map_err(|_err| arithmetic::EvalError::ParseError(text.clone()))?;
    let value = arithmetic::Evaluatable::eval(&expr, shell).map_err(|err| err.within(&text))?;
    Ok(value.to_string())
}

/// Assigns a value to what a name stands for.
///
/// # Arguments
///
/// * `shell` - The shell.
/// * `params` - The parameters of the command that assigns.
/// * `name` - The name.
/// * `subscript` - The subscript after it, as written.
/// * `value` - The value.
pub async fn assign(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    name: &str,
    subscript: Option<&str>,
    value: ShellValueLiteral,
) -> Result<(), error::Error> {
    let place = find(shell, params, name, subscript).await?;
    assign_at(shell, params, place, value)
}

/// Assigns a value to what a word names (`x`, `a[1]`), as `read` and `getopts` are given one.
///
/// # Arguments
///
/// * `shell` - The shell.
/// * `params` - The parameters of the command that assigns.
/// * `word` - The word.
/// * `value` - The value.
pub async fn assign_to_word(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    word: &str,
    value: ShellValueLiteral,
) -> Result<(), error::Error> {
    let (name, subscript) =
        split_element(word).map_or((word, None), |(name, subscript)| (name, Some(subscript)));
    if !valid_variable_name(name) {
        return Err(error::ErrorKind::InvalidIdentifier(word.to_owned()).into());
    }
    assign(shell, params, name, subscript, value).await
}

/// Assigns a value to a place.
///
/// # Arguments
///
/// * `shell` - The shell.
/// * `params` - The parameters of the command that assigns.
/// * `place` - The place, from [`find`].
/// * `value` - The value.
pub fn assign_at(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    place: Place,
    value: ShellValueLiteral,
) -> Result<(), error::Error> {
    if place.is_unbound {
        if let ShellValueLiteral::Scalar(target) = &value {
            return refer(shell, &place.name, target);
        }

        // An array can't be what it refers to: the variable becomes the array instead.
        writeln!(
            params.stderr(shell),
            "warning: {}: removing nameref attribute",
            place.name
        )?;
        if let Some((_, var)) = shell.env_mut().get_own_mut(&place.name) {
            var.unset_treat_as_nameref();
        }
    }

    let target = Target::new(
        &place.name,
        shell.env().get_using_policy(&place.name, place.lookup),
    );
    let value = settle(shell, params, &target, value, false)?;
    if shell.assign_dynamic(&place, &value, false)? {
        return Ok(());
    }

    match (place.key, value) {
        (None, value) => shell.env_mut().update_or_add(
            place.name,
            value,
            |_| Ok(()),
            place.lookup,
            EnvironmentScope::Global,
        ),
        (Some(key), ShellValueLiteral::Scalar(value)) => {
            shell.env_mut().update_or_add_array_element(
                place.name,
                key,
                value,
                |_| Ok(()),
                place.lookup,
                EnvironmentScope::Global,
            )
        }
        (Some(_), ShellValueLiteral::Array(_)) => {
            Err(error::ErrorKind::AssigningListToArrayMember.into())
        }
    }
}

impl<SE: extensions::ShellExtensions> Shell<SE> {
    /// Assigns to one of the variables whose value is computed (e.g. `SECONDS`), if it's one, and
    /// returns whether it is. What that does is up to the variable; mostly it's nothing.
    ///
    /// # Arguments
    ///
    /// * `place` - Where to assign to.
    /// * `value` - The value.
    /// * `append` - Whether to append to the value there is.
    pub(crate) fn assign_dynamic(
        &mut self,
        place: &Place,
        value: &ShellValueLiteral,
        append: bool,
    ) -> Result<bool, error::Error> {
        let env = self.env();
        let Some(var) = env.get_using_policy(&place.name, place.lookup) else {
            return Ok(false);
        };
        let ShellValue::Dynamic {
            array_type,
            getter,
            setter,
        } = *var.value()
        else {
            return Ok(false);
        };
        if var.is_readonly() {
            return Err(error::ErrorKind::ReadonlyVariable(place.name.clone()).into());
        }

        let mut var = var.clone();
        match value {
            ShellValueLiteral::Scalar(value) => {
                let mut value = value.clone();
                if append {
                    let key = place.key.as_deref();
                    var.replace_value(getter(self));
                    var.assign_at_index(key.unwrap_or("0").to_owned(), value, true)?;
                    let appended = var.value().get_at(key.unwrap_or("0"), self)?;
                    value = appended.unwrap_or_default().into_owned();
                }
                setter(self, place.key.as_deref(), &value);
            }
            ShellValueLiteral::Array(_) if place.key.is_some() => {
                return Err(error::ErrorKind::AssigningListToArrayMember.into());
            }
            ShellValueLiteral::Array(elements) => {
                // Which elements get which keys is up to the kind of array it is.
                var.replace_value(ShellValue::Unset(array_type));
                var.assign(ShellValueLiteral::Array(elements.clone()), false)?;
                for (key, value) in var.value().element_pairs(self) {
                    setter(self, Some(&key), &value);
                }
            }
        }
        Ok(true)
    }
}

/// Has a name reference refer to something else.
///
/// # Arguments
///
/// * `shell` - The shell.
/// * `reference` - The name reference's name.
/// * `target` - What it's to refer to: a variable's name, or an array's element.
pub fn refer(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    reference: &str,
    target: &str,
) -> Result<(), error::Error> {
    if !valid_reference_target(target) {
        return Err(error::ErrorKind::InvalidIdentifier(target.to_owned()).into());
    }
    if let Some((_, var)) = shell.env_mut().get_own_mut(reference) {
        var.assign(ShellValueLiteral::Scalar(target.to_owned()), false)
            .map_err(|e| e.about(reference))?;
    }
    Ok(())
}
