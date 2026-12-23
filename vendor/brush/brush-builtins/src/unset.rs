use std::io::Write;

use brush_core::env::{self, Reached};
use brush_core::variables::{ArrayLiteral, ShellValueLiteral};
use brush_core::{ErrorKind, ExecutionParameters, ExecutionResult, Shell, builtins, places};

/// Unset a variable.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct UnsetCommand {
    #[arg(flatten)]
    name_interpretation: UnsetNameInterpretation,

    /// Names of variables to unset.
    #[arg(positional)]
    names: Vec<String>,
}

// Only `-f` with `-v` is rejected, and at execution time: `-n` combines with either.
#[derive(winnow_args::Args)]
pub(crate) struct UnsetNameInterpretation {
    /// Treat each name as a shell function.
    #[arg(short = 'f')]
    shell_functions: bool,

    /// Treat each name as a shell variable.
    #[arg(short = 'v')]
    shell_variables: bool,

    /// Treat each name as a name reference.
    #[arg(short = 'n')]
    name_references: bool,
}

impl UnsetNameInterpretation {
    pub const fn unspecified(&self) -> bool {
        !self.shell_functions && !self.shell_variables
    }
}

brush_winnow_args_adapter::impl_parse_args!(UnsetCommand);

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for UnsetCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<brush_core::ExecutionResult, Self::Error> {
        if self.name_interpretation.shell_functions && self.name_interpretation.shell_variables {
            writeln!(
                context.stderr(),
                "{}: cannot simultaneously unset a function and a variable",
                context.command_name
            )?;
            return Ok(ExecutionResult::general_error());
        }

        let unspecified = self.name_interpretation.unspecified();
        let mut result = ExecutionResult::success();

        for name in &self.names {
            let is_variable = self.name_interpretation.shell_variables
                || self.name_interpretation.name_references;
            if is_variable && !env::valid_reference_target(name) {
                let command = &context.command_name;
                writeln!(
                    context.stderr(),
                    "{command}: `{name}': not a valid identifier"
                )?;
                result = ExecutionResult::general_error();
                continue;
            }

            if unspecified || self.name_interpretation.shell_variables {
                // Try to parse the name as a parameter. If we can't, don't bail; it may not be a
                // valid variable name/parameter but could still be a function name.
                if let Ok(parameter) =
                    brush_parser::word::parse_parameter(name, &context.shell.parser_options())
                {
                    let unset = match parameter {
                        brush_parser::word::Parameter::Positional(_)
                        | brush_parser::word::Parameter::Special(_) => Ok(true),
                        brush_parser::word::Parameter::Named(name) => {
                            self.unset_variable(context.shell, &context.params, &name)
                                .await
                        }
                        brush_parser::word::Parameter::NamedWithIndex { name, index } => {
                            unset_element(context.shell, &context.params, &name, &index).await
                        }
                        brush_parser::word::Parameter::NamedWithAllIndices {
                            name,
                            concatenate,
                        } => unset_all(context.shell, &name, if concatenate { "*" } else { "@" }),
                    };

                    match unset {
                        Ok(true) => continue,
                        Ok(false) => (),
                        // One that can't be unset (a readonly one, say) doesn't stop the rest.
                        Err(error) => {
                            refuse(&context, &error)?;
                            result = ExecutionResult::general_error();
                            continue;
                        }
                    }
                }
            }

            if (unspecified && !self.name_interpretation.name_references)
                || self.name_interpretation.shell_functions
            {
                if let Err(error) = context.shell.undefine_func(name) {
                    refuse(&context, &error)?;
                    result = ExecutionResult::general_error();
                }
            }
        }

        Ok(result)
    }
}

/// Says why something can't be unset.
///
/// # Arguments
///
/// * `context` - The running command.
/// * `error` - What went wrong.
fn refuse(
    context: &brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
    error: &brush_core::Error,
) -> Result<(), brush_core::Error> {
    let command = &context.command_name;
    let mut stderr = context.stderr();
    match error.kind() {
        ErrorKind::ReadonlyVariable(name) => {
            writeln!(stderr, "{command}: {name}: cannot unset: readonly variable")?;
        }
        ErrorKind::ReadonlyFunction(name) => {
            writeln!(stderr, "{command}: {name}: cannot unset: readonly function")?;
        }
        _ => writeln!(stderr, "{command}: {error}")?,
    }
    Ok(())
}

impl UnsetCommand {
    /// Unsets a variable. A name reference stands for what it refers to, unless with `-n`.
    async fn unset_variable(
        &self,
        shell: &mut Shell<impl brush_core::ShellExtensions>,
        params: &ExecutionParameters,
        name: &str,
    ) -> Result<bool, brush_core::Error> {
        let is_followed =
            !self.name_interpretation.name_references && shell.env().is_reference(name);
        if !is_followed {
            // With `-n`, a variable that isn't a name reference stays.
            if self.name_interpretation.name_references && !shell.env().is_reference(name) {
                return Ok(true);
            }
            return Ok(shell.env_mut().unset(name)?.is_some());
        }

        let (target, subscript) = match shell.env().follow(name) {
            Reached::Variable(target) => (target.to_owned(), None),
            Reached::Element(array, subscript) => (array.to_owned(), Some(subscript.to_owned())),
            Reached::Unbound(reference) | Reached::Circular(reference) => {
                (reference.to_owned(), None)
            }
        };
        match subscript.as_deref() {
            None => Ok(shell.env_mut().unset(&target)?.is_some()),
            Some(all @ ("@" | "*")) => unset_all(shell, &target, all),
            Some(subscript) => unset_element(shell, params, &target, subscript).await,
        }
    }
}

/// Unsets an array through `unset 'a[@]'`, or the element of that key of an associative one.
///
/// # Arguments
///
/// * `shell` - The shell.
/// * `name` - The array's name.
/// * `subscript` - The subscript, `@` or `*`.
fn unset_all(
    shell: &mut Shell<impl brush_core::ShellExtensions>,
    name: &str,
    subscript: &str,
) -> Result<bool, brush_core::Error> {
    let Some((_, var)) = shell.env().get(name) else {
        return Ok(true);
    };
    if var.value().is_associative_array() {
        return shell.env_mut().unset_index(name, subscript).map(|_| true);
    }
    if !var.value().is_array() {
        return Err(not_an_array(name));
    }
    if var.is_readonly() {
        return Err(brush_core::ErrorKind::ReadonlyVariable(name.to_owned()).into());
    }
    let elements = ShellValueLiteral::Array(ArrayLiteral::new(vec![]));
    if let Some((_, var)) = shell.env_mut().get_mut(name) {
        var.assign(elements, false)?;
    }
    Ok(true)
}

/// The error for a subscript of something that isn't an array.
fn not_an_array(name: &str) -> brush_core::Error {
    ErrorKind::Declaration(format!("{name}: not an array variable")).into()
}

/// Unsets an element of an array.
///
/// # Arguments
///
/// * `shell` - The shell.
/// * `params` - The parameters of the command that asks.
/// * `name` - The array's name.
/// * `subscript` - The element's subscript, as written.
async fn unset_element(
    shell: &mut Shell<impl brush_core::ShellExtensions>,
    params: &ExecutionParameters,
    name: &str,
    subscript: &str,
) -> Result<bool, brush_core::Error> {
    let name = match shell.env().follow(name) {
        Reached::Variable(target) => target.to_owned(),
        _ => name.to_owned(),
    };

    // A readonly array is refused before the subscript is evaluated, so `unset 'a[i++]'` leaves
    // `i` alone, as in bash.
    if shell
        .env()
        .get(&name)
        .is_some_and(|(_, var)| var.is_readonly())
    {
        return Err(brush_core::ErrorKind::ReadonlyVariable(name).into());
    }

    let key = places::find_key(shell, params, &name, subscript).await?;
    if let Some((_, var)) = shell.env().get(&name)
        && !var.value().is_array()
    {
        // Something that isn't an array is its own first element.
        if key != "0" {
            return Err(not_an_array(&name));
        }
        return Ok(shell.env_mut().unset(&name)?.is_some());
    }
    shell
        .env_mut()
        .unset_index(&name, &key)
        .map_err(|err| err.about(&name))
}
