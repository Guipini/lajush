use itertools::Itertools;
use std::io::Write;

use brush_core::{
    ErrorKind, ExecutionResult, builtins,
    env::{self, EnvironmentLookup, EnvironmentScope},
    functions::Registration,
    parser::ast,
    places::{self, Target},
    variables::{
        self, ArrayLiteral, ShellValue, ShellValueLiteral, ShellValueUnsetType, ShellVariable,
        ShellVariableUpdateTransform,
    },
};

/// Display or update variables and their attributes.
#[derive(Default, winnow_args::Args)]
#[arg(
    usage = "declare [OPTIONS] [DECLARATIONS]...",
    plus_options,
    disable_help_short,
    disable_version_flag,
    disable_help_subcommand
)]
pub(crate) struct DeclareCommand {
    /// Constrain to function names or definitions.
    #[arg(short = 'f')]
    function_names_or_defs_only: bool,

    /// Constrain to function names only.
    #[arg(short = 'F')]
    function_names_only: bool,

    /// Create global variable, if applicable.
    #[arg(short = 'g')]
    create_global: bool,

    /// When creating a local variable that shadows another variable of the same name,
    /// then initialize it with the contents and attributes of the variable being shadowed.
    #[arg(short = 'I')]
    locals_inherit_from_prev_scope: bool,

    /// Display each item's attributes and values.
    #[arg(short = 'p')]
    print: bool,

    /// Make the variable an indexed array.
    #[arg(short = 'a', plus = 'a')]
    make_indexed_array: Vec<bool>,

    /// Make the variable an associative array.
    #[arg(short = 'A', plus = 'A')]
    make_associative_array: Vec<bool>,

    /// Enable capitalize-on-assignment for the variable.
    #[arg(short = 'c', plus = 'c')]
    capitalize_value_on_assignment: Vec<bool>,

    /// Mark the variable as integer-typed.
    #[arg(short = 'i', plus = 'i')]
    make_integer: Vec<bool>,

    /// Enable lowercase-on-assignment for the variable.
    #[arg(short = 'l', plus = 'l')]
    lowercase_value_on_assignment: Vec<bool>,

    /// Mark the variable as a name reference.
    #[arg(short = 'n', plus = 'n')]
    make_nameref: Vec<bool>,

    /// Mark the variable as read-only.
    #[arg(short = 'r', plus = 'r')]
    make_readonly: Vec<bool>,

    /// Enable tracing for the variable.
    #[arg(short = 't', plus = 't')]
    make_traced: Vec<bool>,

    /// Enable uppercase-on-assignment for the variable.
    #[arg(short = 'u', plus = 'u')]
    uppercase_value_on_assignment: Vec<bool>,

    /// Mark the variable for export.
    #[arg(short = 'x', plus = 'x')]
    make_exported: Vec<bool>,

    //
    // Declarations
    //
    // N.B. These are skipped by winnow-args, but filled in by `impl_parse_args!`.
    #[arg(skip)]
    declarations: Vec<brush_core::CommandArg>,
}

brush_winnow_args_adapter::impl_parse_args!(DeclareCommand, declarations = declarations);

/// The change an attribute's `-X` (`true`) and `+X` (`false`) options make:
/// `+X` wins wherever it is given.
fn change(options: &[bool]) -> Option<bool> {
    if options.contains(&false) {
        Some(false)
    } else if options.contains(&true) {
        Some(true)
    } else {
        None
    }
}

/// Writes a function's definition, unless only its name is asked for, and its attributes.
///
/// # Arguments
///
/// * `out` - Where to write it.
/// * `name` - The function's name.
/// * `function` - The function.
/// * `leaves_out_definition` - Whether only its name is asked for.
fn display_function(
    out: &mut impl Write,
    name: &str,
    function: &Registration,
    leaves_out_definition: bool,
) -> Result<(), brush_core::Error> {
    let flags = function.attribute_flags();
    if !leaves_out_definition {
        let definition = format!("{}\n", function.definition());
        out.write_all(&brush_core::rawbytes::encode(&definition))?;
    }
    if leaves_out_definition || !flags.is_empty() {
        writeln!(out, "declare -f{flags} {name}")?;
    }
    Ok(())
}

/// Writes some of the shell's functions.
///
/// # Arguments
///
/// * `context` - The running command.
/// * `leaves_out_definitions` - Whether only the names are asked for.
/// * `is_asked` - Whether a function is one of them.
pub(crate) fn display_functions(
    context: &brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
    leaves_out_definitions: bool,
    is_asked: impl Fn(&Registration) -> bool,
) -> Result<(), brush_core::Error> {
    let mut stdout = context.stdout();
    for (name, function) in context.shell.funcs().iter().sorted_by_key(|v| v.0) {
        if is_asked(function) {
            display_function(&mut stdout, name, function, leaves_out_definitions)?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum DeclareVerb {
    Declare,
    Local,
    Readonly,
}

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for DeclareCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        mut context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<brush_core::ExecutionResult, Self::Error> {
        let verb = match context.command_name.as_str() {
            "local" => DeclareVerb::Local,
            "readonly" => DeclareVerb::Readonly,
            _ => DeclareVerb::Declare,
        };

        if matches!(verb, DeclareVerb::Local) && !context.shell.in_function() {
            writeln!(
                context.stderr(),
                "{}: can only be used in a function",
                context.command_name
            )?;
            return Ok(ExecutionResult::general_error());
        }

        let mut result = ExecutionResult::success();
        if !self.declarations.is_empty() {
            for declaration in &self.declarations {
                if self.print && !matches!(verb, DeclareVerb::Readonly) {
                    if !self.try_display_declaration(&context, declaration, verb)? {
                        result = ExecutionResult::general_error();
                    }
                } else {
                    if !self
                        .process_declaration(&mut context, declaration, verb)
                        .await?
                    {
                        result = ExecutionResult::general_error();
                    }
                }
            }
        } else {
            // Display matching declarations from the variable environment.
            if !self.function_names_only && !self.function_names_or_defs_only {
                self.display_matching_env_declarations(&context, verb)?;
            }

            // Do the same for functions.
            let are_functions = self.function_names_only || self.function_names_or_defs_only;
            let shows_functions = match verb {
                DeclareVerb::Local => false,
                DeclareVerb::Readonly => are_functions,
                DeclareVerb::Declare => are_functions || !self.print,
            };
            if shows_functions {
                self.display_matching_functions(&context, verb)?;
            }
        }

        Ok(result)
    }
}

impl DeclareCommand {
    fn try_display_declaration(
        &self,
        context: &brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
        declaration: &brush_core::CommandArg,
        verb: DeclareVerb,
    ) -> Result<bool, brush_core::Error> {
        let name = match declaration {
            brush_core::CommandArg::String(s) => s,
            brush_core::CommandArg::Assignment(_) => {
                writeln!(context.stderr(), "declare: {declaration}: not found")?;
                return Ok(false);
            }
        };

        let lookup = if matches!(verb, DeclareVerb::Local) {
            EnvironmentLookup::OnlyInCurrent(EnvironmentScope::Local)
        } else {
            EnvironmentLookup::Anywhere
        };

        if self.function_names_only || self.function_names_or_defs_only {
            if let Some(func_registration) = context.shell.funcs().get(name) {
                let mut stdout = context.stdout();
                if self.print {
                    display_function(
                        &mut stdout,
                        name,
                        func_registration,
                        self.function_names_only,
                    )?;
                } else if !self.function_names_only {
                    writeln!(stdout, "{}", func_registration.definition())?;
                } else if context.shell.options().enable_debugger {
                    let line = func_registration.line();
                    let source = &func_registration.source().source;
                    writeln!(stdout, "{name} {line} {source}")?;
                } else {
                    writeln!(stdout, "{name}")?;
                }
                Ok(true)
            } else {
                // For some reason, bash does not print an error message in this case.
                Ok(false)
            }
        } else if let Some(variable) = context.shell.env().get_using_policy(name, lookup) {
            let mut cs = variable.attribute_flags(context.shell);
            if cs.is_empty() {
                cs.push('-');
            }

            let resolved_value = variable.resolve_value(context.shell);
            let separator_str = if matches!(resolved_value, ShellValue::Unset(_)) {
                ""
            } else {
                "="
            };

            writeln!(
                context.stdout(),
                "declare -{cs} {name}{separator_str}{}",
                resolved_value.format(variables::FormatStyle::DeclarePrint, context.shell)?
            )?;

            Ok(true)
        } else {
            writeln!(context.stderr(), "declare: {name}: not found")?;
            Ok(false)
        }
    }

    /// `declare -f` with attribute flags applies them to the named function rather than
    /// displaying it (e.g. `declare -ft name`, `declare -fx name`).
    fn apply_function_attributes(
        &self,
        context: &mut brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
        declaration: &brush_core::CommandArg,
        verb: DeclareVerb,
    ) -> Result<bool, brush_core::Error> {
        let name = declaration.to_string();
        let Some(func) = context.shell.func_mut(&name) else {
            // Bash says so for `readonly` only.
            if matches!(verb, DeclareVerb::Readonly) {
                return refuse(context, &format!("{name}: not a function"));
            }
            return Ok(false);
        };

        if change(&self.make_readonly) == Some(false) && func.is_readonly() {
            return refuse(context, &format!("{name}: readonly function"));
        }
        if matches!(verb, DeclareVerb::Readonly) || change(&self.make_readonly) == Some(true) {
            func.make_readonly();
        }
        match change(&self.make_exported) {
            Some(true) => func.export(),
            Some(false) => func.unexport(),
            None => (),
        }
        if let Some(traced) = change(&self.make_traced) {
            func.set_traced(traced);
        }
        Ok(true)
    }

    /// Returns whether a change of a function's attributes is asked for.
    fn changes_functions(&self) -> bool {
        [&self.make_traced, &self.make_exported, &self.make_readonly]
            .iter()
            .any(|asked| change(asked).is_some())
    }

    async fn process_declaration(
        &self,
        context: &mut brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
        argument: &brush_core::CommandArg,
        verb: DeclareVerb,
    ) -> Result<bool, brush_core::Error> {
        if self.function_names_or_defs_only || self.function_names_only {
            if self.changes_functions() || matches!(verb, DeclareVerb::Readonly) {
                return self.apply_function_attributes(context, argument, verb);
            }
            return self.try_display_declaration(context, argument, verb);
        }

        let options = context.shell.parser_options();
        let Some(mut declared) = Declaration::parse(argument, &options)? else {
            return refuse(context, &format!("`{argument}': not a valid identifier"));
        };

        // `local -`: the options are the function's own.
        if declared.name == "-" && matches!(verb, DeclareVerb::Local) {
            context.shell.make_options_local();
            return Ok(true);
        }

        let mut place = self.place(context, verb);
        if let Some(is_done) = Self::settle_reference(context, &mut declared, &mut place)? {
            return Ok(is_done);
        }

        // An element can't be readonly by itself; it's still assigned, as in bash.
        if matches!(verb, DeclareVerb::Readonly)
            && let Some(subscript) = &declared.subscript
        {
            let element = format!("{}[{subscript}]", declared.name);
            refuse(context, &format!("`{element}': not a valid identifier"))?;
            if let Some(value) = declared.value {
                let (name, subscript) = (&declared.name, Some(subscript.as_str()));
                places::assign(context.shell, &context.params, name, subscript, value).await?;
            }
            return Ok(true);
        }

        // A function's own variable can't stand in for a global one that is readonly.
        let env = context.shell.env();
        let existing = env.get_using_policy(&declared.name, place.lookup);
        let is_readonly = |(scope, var): (EnvironmentScope, &ShellVariable)| {
            matches!(scope, EnvironmentScope::Global) && var.is_readonly()
        };
        let hides_another = place.is_local && existing.is_none();
        if hides_another && env.get_own(&declared.name).is_some_and(is_readonly) {
            return refuse(context, &format!("{}: readonly variable", declared.name));
        }

        let array_type = self.array_type(existing);
        declared
            .read_compound_value(context, array_type)
            .await
            .map_err(brush_core::Error::abandoning_command)?;

        let env = context.shell.env();
        let existing = env.get_using_policy(&declared.name, place.lookup);
        if let Some(problem) = self.find_problem(existing, array_type, &declared, verb) {
            // An array's elements are assigned as in an assignment: failing ends the command. So
            // does an error in what a special builtin assigns in POSIX mode.
            let is_array = matches!(declared.value, Some(ShellValueLiteral::Array(_)));
            let is_readonly = matches!(verb, DeclareVerb::Readonly);
            if is_array || (is_readonly && context.shell.options().posix_mode) {
                let error = problem.into_error(&declared.name);
                return Err(brush_core::Error::from(error).abandoning_command());
            }
            return refuse(
                context,
                &format!("{}: {}", declared.name, problem.message()),
            );
        }

        // Everything that can fail in what's assigned is found out before anything changes.
        let mut target = Target::new(&declared.name, existing);
        target.array_type = array_type;
        target.is_integer = change(&self.make_integer).unwrap_or(target.is_integer);
        let (value, params, append) = (declared.value.take(), &context.params, declared.append);
        let value = value
            .map(|value| places::settle(context.shell, params, &target, value, append))
            .transpose()
            .map_err(brush_core::Error::abandoning_command)?;
        let key = match &declared.subscript {
            Some(subscript) if value.is_some() => {
                let (name, params) = (&declared.name, &context.params);
                let key =
                    places::find_key_in(context.shell, params, name, array_type, subscript).await;
                match key {
                    Ok(key) => Some(key),
                    Err(err) if matches!(err.kind(), ErrorKind::EvalError(_)) => {
                        return Err(err.abandoning_command());
                    }
                    Err(err) => return refuse(context, &err.to_string()),
                }
            }
            _ => None,
        };

        let is_array =
            declared.subscript.is_some() || matches!(value, Some(ShellValueLiteral::Array(_)));
        let change = Change {
            command: self,
            verb,
            refers: place.refers,
            array_type: match array_type {
                ShellValueUnsetType::Untyped if is_array => ShellValueUnsetType::IndexedArray,
                array_type => array_type,
            },
            key,
            value,
            append,
            exports: context.shell.options().export_variables_on_modification,
        };
        self.change_variable(context.shell.env_mut(), declared.name, &place, change)?;
        Ok(true)
    }

    /// Makes a declaration's change to its variable, which is added if there's none.
    ///
    /// # Arguments
    ///
    /// * `env` - The variables.
    /// * `name` - The variable's name.
    /// * `place` - Where it is.
    /// * `change` - The change.
    fn change_variable(
        &self,
        env: &mut env::ShellEnvironment,
        name: String,
        place: &Place,
        change: Change<'_>,
    ) -> Result<(), brush_core::Error> {
        if let Some(var) = env.get_mut_using_policy(&name, place.lookup) {
            return change.apply(var, false);
        }

        // `local -I x`, `declare -I x`: a new variable of the function starts as the one it hides.
        let hidden = env
            .get_own(&name)
            .filter(|_| self.locals_inherit_from_prev_scope && place.is_local)
            .map(|(_, var)| var.clone());
        let mut var = hidden
            .unwrap_or_else(|| ShellVariable::new(ShellValue::Unset(ShellValueUnsetType::Untyped)));
        change.apply(&mut var, true)?;
        let scope = if place.is_local {
            EnvironmentScope::Local
        } else {
            EnvironmentScope::Global
        };
        env.add(name, var, scope)
    }

    /// Returns where a declaration makes its variable.
    ///
    /// # Arguments
    ///
    /// * `context` - The command's context.
    /// * `verb` - The command.
    fn place(
        &self,
        context: &brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
        verb: DeclareVerb,
    ) -> Place {
        let is_local = !self.create_global
            && match verb {
                DeclareVerb::Local => true,
                DeclareVerb::Declare => context.shell.in_function(),
                DeclareVerb::Readonly => false,
            };
        let lookup = if is_local {
            EnvironmentLookup::OnlyInCurrent(EnvironmentScope::Local)
        } else if self.create_global {
            EnvironmentLookup::OnlyInGlobal
        } else {
            EnvironmentLookup::Anywhere
        };
        // An array can't be a name reference: asked for both, bash makes an array.
        let is_array_asked =
            self.make_indexed_array.contains(&true) || self.make_associative_array.contains(&true);
        Place {
            is_local,
            lookup,
            refers: change(&self.make_nameref).filter(|refers| !refers || !is_array_asked),
        }
    }

    /// Returns the kind of array that a declaration's variable is or becomes.
    ///
    /// # Arguments
    ///
    /// * `existing` - The variable, if it's there.
    fn array_type(&self, existing: Option<&ShellVariable>) -> ShellValueUnsetType {
        match existing.map_or(ShellValueUnsetType::Untyped, |var| var.value().array_type()) {
            ShellValueUnsetType::Untyped if self.make_associative_array.contains(&true) => {
                ShellValueUnsetType::AssociativeArray
            }
            ShellValueUnsetType::Untyped if self.make_indexed_array.contains(&true) => {
                ShellValueUnsetType::IndexedArray
            }
            array_type => array_type,
        }
    }

    /// Finds out what a declaration means where its variable is a name reference, or is to be
    /// one. Returns the declaration's outcome if that was all there is to it.
    ///
    /// # Arguments
    ///
    /// * `context` - The command's context.
    /// * `declared` - What's declared; it's then about what the reference refers to.
    /// * `place` - Where the variable is.
    fn settle_reference(
        context: &mut brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
        declared: &mut Declaration,
        place: &mut Place,
    ) -> Result<Option<bool>, brush_core::Error> {
        if place.refers == Some(true) {
            let can_refer = Self::can_refer(context, declared, place.lookup, place.is_local)?;
            return Ok((!can_refer).then_some(false));
        }
        if place.refers == Some(false) {
            let reference = declared.name.clone();
            if declared.value.is_some() && context.shell.env().is_reference(&reference) {
                declared.follow(context)?;
            }
            if !stop_referring(context, &reference)? {
                return Ok(Some(false));
            }
            return Ok(declared.value.is_none().then_some(true));
        }

        // Anything else about a name reference is about what it refers to.
        let existing = context
            .shell
            .env()
            .get_using_policy(&declared.name, place.lookup);
        if !existing.is_some_and(ShellVariable::is_treated_as_nameref) {
            return Ok(None);
        }
        match declared.follow(context)? {
            Followed::Target => {
                if !place.is_local {
                    place.lookup = EnvironmentLookup::Anywhere;
                }
            }
            Followed::Reference => {
                let target = match &declared.value {
                    Some(ShellValueLiteral::Scalar(target)) => target.as_str(),
                    _ => "x",
                };
                if !env::valid_reference_target(target) {
                    return refuse(context, &format!("`{target}': not a valid identifier"))
                        .map(Some);
                }
                place.refers = Some(true);
            }
            Followed::Plain => {
                let env = context.shell.env_mut();
                if let Some(var) = env.get_mut_using_policy(&declared.name, place.lookup) {
                    *var = ShellVariable::new(ShellValue::Unset(ShellValueUnsetType::Untyped));
                }
            }
        }
        Ok(None)
    }

    /// Checks that a declaration with `-n` can make its variable a name reference; if not, says
    /// why.
    fn can_refer(
        context: &brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
        declared: &Declaration,
        lookup: EnvironmentLookup,
        is_local: bool,
    ) -> Result<bool, brush_core::Error> {
        let name = &declared.name;
        let existing = context.shell.env().get_using_policy(name, lookup);
        let is_array = declared.subscript.is_some()
            || matches!(declared.value, Some(ShellValueLiteral::Array(_)))
            || existing.is_some_and(|var| var.value().is_array());
        if is_array {
            let element = declared
                .subscript
                .as_ref()
                .map_or_else(String::new, |subscript| format!("[{subscript}]"));
            return refuse(
                context,
                &format!("{name}{element}: reference variable cannot be an array"),
            );
        }

        let target = match &declared.value {
            Some(ShellValueLiteral::Scalar(target)) => target.clone(),
            _ => existing
                .and_then(|var| match var.value() {
                    ShellValue::String(target) => Some(target.clone()),
                    _ => None,
                })
                .unwrap_or_default(),
        };
        let referred = env::split_element(&target).map_or(target.as_str(), |(array, _)| array);
        if declared.value.is_some() && referred == name {
            if !is_local {
                return refuse(
                    context,
                    &format!("{name}: nameref variable self references not allowed"),
                );
            }
            writeln!(
                context.stderr(),
                "{}: warning: {name}: circular name reference",
                context.command_name
            )?;
        }

        // The target can still be named later, but not left empty here.
        if target.is_empty() && declared.value.is_some() {
            return refuse(context, "`': not a valid identifier");
        }
        if target.is_empty() || declared.append || env::valid_reference_target(&target) {
            return Ok(true);
        }
        refuse(
            context,
            &format!("`{target}': invalid variable name for name reference"),
        )
    }

    /// Finds what keeps a declaration from changing its variable.
    fn find_problem(
        &self,
        existing: Option<&ShellVariable>,
        array_type: ShellValueUnsetType,
        declared: &Declaration,
        verb: DeclareVerb,
    ) -> Option<Problem> {
        let is_retyped = !matches!(verb, DeclareVerb::Readonly) || declared.value.is_some();
        let is_associative = matches!(array_type, ShellValueUnsetType::AssociativeArray);
        let is_indexed = matches!(array_type, ShellValueUnsetType::IndexedArray);
        if let Some(var) = existing
            && var.is_readonly()
            && (declared.value.is_some()
                || self.make_readonly.contains(&false)
                || (self.make_nameref.contains(&true) && !var.is_treated_as_nameref()))
        {
            return Some(Problem::Readonly);
        }
        if (is_indexed && self.make_indexed_array.contains(&false))
            || (is_associative && self.make_associative_array.contains(&false))
        {
            return Some(Problem::ArrayDestroyed);
        }
        if is_retyped && is_associative && self.make_indexed_array.contains(&true) {
            return Some(Problem::AssociativeToIndexed);
        }
        if is_retyped && is_indexed && self.make_associative_array.contains(&true) {
            return Some(Problem::IndexedToAssociative);
        }
        None
    }

    fn display_matching_env_declarations(
        &self,
        context: &brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
        verb: DeclareVerb,
    ) -> Result<(), brush_core::Error> {
        //
        // Dump all declarations. Use attribute flags to filter which variables are dumped.
        //

        // We start by excluding all variables that are not enumerable.
        #[expect(clippy::type_complexity)]
        let mut filters: Vec<Box<dyn Fn((&String, &ShellVariable)) -> bool>> =
            vec![Box::new(|(_, v)| v.is_enumerable())];

        // Add filters depending on verb.
        if matches!(verb, DeclareVerb::Readonly) {
            filters.push(Box::new(|(_, v)| v.is_readonly()));
        }

        // Add filters depending on attribute flags. Only `-X` filters; `+X` doesn't.
        let given = |options: &[bool]| options.contains(&true);
        if given(&self.make_indexed_array) {
            filters.push(Box::new(|(_, v)| {
                matches!(v.value(), ShellValue::IndexedArray(_))
            }));
        }
        if given(&self.make_associative_array) {
            filters.push(Box::new(|(_, v)| {
                matches!(v.value(), ShellValue::AssociativeArray(_))
            }));
        }
        if given(&self.make_integer) {
            filters.push(Box::new(|(_, v)| v.is_treated_as_integer()));
        }
        if given(&self.capitalize_value_on_assignment) {
            filters.push(Box::new(|(_, v)| {
                matches!(
                    v.get_update_transform(),
                    ShellVariableUpdateTransform::Capitalize
                )
            }));
        }
        if given(&self.lowercase_value_on_assignment) {
            filters.push(Box::new(|(_, v)| {
                matches!(
                    v.get_update_transform(),
                    ShellVariableUpdateTransform::Lowercase
                )
            }));
        }
        if given(&self.make_nameref) {
            filters.push(Box::new(|(_, v)| v.is_treated_as_nameref()));
        }
        if given(&self.make_readonly) {
            filters.push(Box::new(|(_, v)| v.is_readonly()));
        }
        if given(&self.make_traced) {
            filters.push(Box::new(|(_, v)| v.is_trace_enabled()));
        }
        if given(&self.uppercase_value_on_assignment) {
            filters.push(Box::new(|(_, v)| {
                matches!(
                    v.get_update_transform(),
                    ShellVariableUpdateTransform::Uppercase
                )
            }));
        }
        if given(&self.make_exported) {
            filters.push(Box::new(|(_, v)| v.is_exported()));
        }

        let iter_policy = if matches!(verb, DeclareVerb::Local) {
            EnvironmentLookup::OnlyInCurrent(EnvironmentScope::Local)
        } else {
            EnvironmentLookup::Anywhere
        };

        // Iterate through an ordered list of all matching declarations tracked in the
        // environment.
        for (name, variable) in context
            .shell
            .env()
            .iter_using_policy(iter_policy)
            .filter(|pair| filters.iter().all(|f| f(*pair)))
            .sorted_by_key(|v| v.0)
        {
            if self.print || matches!(verb, DeclareVerb::Local) {
                let mut cs = variable.attribute_flags(context.shell);
                if cs.is_empty() {
                    cs.push('-');
                }

                let separator_str = if matches!(variable.value(), ShellValue::Unset(_)) {
                    ""
                } else {
                    "="
                };

                writeln!(
                    context.stdout(),
                    "declare -{cs} {name}{separator_str}{}",
                    variable
                        .value()
                        .format(variables::FormatStyle::DeclarePrint, context.shell)?
                )?;
            } else {
                writeln!(
                    context.stdout(),
                    "{name}={}",
                    variable
                        .value()
                        .format(variables::FormatStyle::Basic, context.shell)?
                )?;
            }
        }

        Ok(())
    }

    fn display_matching_functions(
        &self,
        context: &brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
        verb: DeclareVerb,
    ) -> Result<(), brush_core::Error> {
        let is_readonly_asked =
            matches!(verb, DeclareVerb::Readonly) || self.make_readonly.contains(&true);
        let asked = |function: &Registration| {
            (!is_readonly_asked || function.is_readonly())
                && (!self.make_traced.contains(&true) || function.is_traced())
                && (!self.make_exported.contains(&true) || function.is_exported())
        };
        display_functions(context, self.function_names_only, asked)
    }

    /// Applies the attributes asked for that decide what an assigned value becomes.
    fn apply_attributes(&self, var: &mut ShellVariable) {
        match change(&self.make_integer) {
            Some(true) => {
                var.treat_as_integer();
            }
            Some(false) => {
                var.unset_treat_as_integer();
            }
            None => (),
        }

        // Asked for more than one change of case, bash makes none.
        let transforms = [
            (
                change(&self.capitalize_value_on_assignment),
                ShellVariableUpdateTransform::Capitalize,
            ),
            (
                change(&self.lowercase_value_on_assignment),
                ShellVariableUpdateTransform::Lowercase,
            ),
            (
                change(&self.uppercase_value_on_assignment),
                ShellVariableUpdateTransform::Uppercase,
            ),
        ];
        for (_, transform) in transforms.iter().filter(|(asked, _)| *asked == Some(false)) {
            if var.get_update_transform() == *transform {
                var.set_update_transform(ShellVariableUpdateTransform::None);
            }
        }
        let mut asked = transforms.iter().filter(|(asked, _)| *asked == Some(true));
        match (asked.next(), asked.next()) {
            (Some((_, transform)), None) => {
                var.set_update_transform(*transform);
            }
            (Some(_), Some(_)) => {
                var.set_update_transform(ShellVariableUpdateTransform::None);
            }
            (None, _) => (),
        }

        match change(&self.make_traced) {
            Some(true) => {
                var.enable_trace();
            }
            Some(false) => {
                var.disable_trace();
            }
            None => (),
        }
        match change(&self.make_exported) {
            Some(true) => {
                var.export();
            }
            Some(false) => {
                var.unexport();
            }
            None => (),
        }
    }
}

/// Says why a declaration is refused. Returns what `declare` then reports: that it failed.
fn refuse(
    context: &brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
    problem: &str,
) -> Result<bool, brush_core::Error> {
    writeln!(context.stderr(), "{}: {problem}", context.command_name)?;
    Ok(false)
}

/// Has the last name reference `name` leads through be an ordinary variable again, whose value
/// is the name it referred to. Returns whether that worked; if not, says why.
fn stop_referring(
    context: &mut brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
    name: &str,
) -> Result<bool, brush_core::Error> {
    let Some(reference) = context.shell.env().last_reference(name).map(str::to_owned) else {
        return Ok(true);
    };
    let Some((_, var)) = context.shell.env_mut().get_own_mut(&reference) else {
        return Ok(true);
    };
    if var.is_readonly() {
        return refuse(context, &format!("{reference}: readonly variable"));
    }
    var.unset_treat_as_nameref();
    Ok(true)
}

/// What keeps a declaration from changing its variable.
#[derive(Clone, Copy)]
enum Problem {
    Readonly,
    ArrayDestroyed,
    AssociativeToIndexed,
    IndexedToAssociative,
}

impl Problem {
    /// Returns bash's message, without the variable's name.
    const fn message(self) -> &'static str {
        match self {
            Self::Readonly => "readonly variable",
            Self::ArrayDestroyed => "cannot destroy array variables in this way",
            Self::AssociativeToIndexed => "cannot convert associative to indexed array",
            Self::IndexedToAssociative => "cannot convert indexed to associative array",
        }
    }

    /// Returns the problem as an error about the variable of the given name.
    fn into_error(self, name: &str) -> ErrorKind {
        match self {
            Self::Readonly => ErrorKind::ReadonlyVariable(name.to_owned()),
            _ => ErrorKind::Declaration(format!("{name}: {}", self.message())),
        }
    }
}

/// What a name reference in a declaration comes to.
enum Followed {
    /// The declaration is about what it refers to now.
    Target,
    /// It refers to nothing yet: the declaration is about the reference, and a value is what
    /// it's to refer to.
    Reference,
    /// The variable stops being a reference.
    Plain,
}

/// A declaration, taken apart.
struct Declaration {
    /// The variable's name.
    name: String,
    /// The subscript after it, expanded.
    subscript: Option<String>,
    /// What's assigned.
    value: Option<ShellValueLiteral>,
    /// Whether that's added to the variable's value.
    append: bool,
}

impl Declaration {
    /// Takes a declaration apart. Returns nothing if there's no variable's name in it.
    fn parse(
        argument: &brush_core::CommandArg,
        options: &brush_parser::ParserOptions,
    ) -> Result<Option<Self>, brush_core::Error> {
        let parsed;
        let assignment = match argument {
            brush_core::CommandArg::Assignment(assignment) => assignment,
            // A word that expanded to an assignment (`declare "$name=1"`).
            brush_core::CommandArg::String(word) if word.contains('=') => {
                match brush_parser::word::parse_scalar_assignment(word, options) {
                    Ok(assignment) => {
                        parsed = assignment;
                        &parsed
                    }
                    Err(_) => return Ok(None),
                }
            }
            brush_core::CommandArg::String(word) => {
                let (name, subscript) = env::split_element(word)
                    .map_or((word.as_str(), None), |(name, subscript)| {
                        (name, Some(subscript.to_owned()))
                    });
                return Ok(
                    (env::valid_variable_name(name) || name == "-").then(|| Self {
                        name: name.to_owned(),
                        subscript,
                        value: None,
                        append: false,
                    }),
                );
            }
        };

        let (name, subscript) = match &assignment.name {
            ast::AssignmentName::VariableName(name) => (name, None),
            ast::AssignmentName::ArrayElementName(name, subscript) => {
                (name, Some(subscript.clone()))
            }
        };
        if !env::valid_variable_name(name) {
            return Ok(None);
        }

        let value = match &assignment.value {
            ast::AssignmentValue::Scalar(value) => ShellValueLiteral::Scalar(value.value.clone()),
            ast::AssignmentValue::Array(_) if subscript.is_some() => {
                return Err(ErrorKind::AssigningListToArrayMember.into());
            }
            ast::AssignmentValue::Array(elements) => {
                let elements = elements.iter().cloned();
                ShellValueLiteral::Array(ArrayLiteral::new(
                    elements
                        .map(|element| element.map(|word| word.value))
                        .collect(),
                ))
            }
        };
        Ok(Some(Self {
            name: name.clone(),
            subscript,
            value: Some(value),
            append: assignment.append,
        }))
    }

    /// Has the declaration be about what its variable, a name reference, refers to.
    fn follow(
        &mut self,
        context: &brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
    ) -> Result<Followed, brush_core::Error> {
        if self.subscript.is_some() {
            writeln!(
                context.stderr(),
                "warning: {}: removing nameref attribute",
                self.name
            )?;
            return Ok(Followed::Plain);
        }

        let (name, subscript) = match context.shell.env().follow(&self.name) {
            env::Reached::Variable(target) => (target.to_owned(), None),
            env::Reached::Element(array, subscript) => {
                (array.to_owned(), Some(subscript.to_owned()))
            }
            env::Reached::Unbound(_) => return Ok(Followed::Reference),
            env::Reached::Circular(name) => {
                writeln!(context.stderr(), "warning: {name}: circular name reference")?;
                return Ok(Followed::Plain);
            }
        };
        self.name = name;
        self.subscript = subscript;
        Ok(Followed::Target)
    }

    /// Reads a value that is text in parentheses as an array's elements, if it's an array that
    /// is declared: `declare -a x='(1 2)'`.
    async fn read_compound_value(
        &mut self,
        context: &mut brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
        array_type: ShellValueUnsetType,
    ) -> Result<(), brush_core::Error> {
        if self.subscript.is_some() || matches!(array_type, ShellValueUnsetType::Untyped) {
            return Ok(());
        }
        let Some(ShellValueLiteral::Scalar(text)) = &self.value else {
            return Ok(());
        };
        if !text.starts_with('(') || !text.ends_with(')') {
            return Ok(());
        }

        let options = context.shell.parser_options();
        if let Some(elements) = brush_parser::word::parse_compound_assignment_value(text, &options)
        {
            let elements =
                places::expand_elements(context.shell, &context.params, &elements).await?;
            self.value = Some(ShellValueLiteral::Array(elements));
        }
        Ok(())
    }
}

/// Where a declaration makes its variable.
struct Place {
    /// Whether it's one of the function that runs.
    is_local: bool,
    /// Where it's looked for.
    lookup: EnvironmentLookup,
    /// Whether it becomes a name reference, or is no longer one.
    refers: Option<bool>,
}

/// The change a declaration makes to its variable.
struct Change<'a> {
    command: &'a DeclareCommand,
    verb: DeclareVerb,
    refers: Option<bool>,
    array_type: ShellValueUnsetType,
    key: Option<String>,
    value: Option<ShellValueLiteral>,
    append: bool,
    exports: bool,
}

impl Change<'_> {
    /// Makes the change.
    fn apply(self, var: &mut ShellVariable, is_new: bool) -> Result<(), brush_core::Error> {
        if self.refers == Some(false) {
            var.unset_treat_as_nameref();
        }

        // A bare `readonly -a name` doesn't retype an existing variable.
        if is_new || !matches!(self.verb, DeclareVerb::Readonly) || self.value.is_some() {
            match self.array_type {
                ShellValueUnsetType::IndexedArray => var.declare_indexed_array()?,
                ShellValueUnsetType::AssociativeArray => var.convert_to_associative_array()?,
                ShellValueUnsetType::Untyped => (),
            }
        }

        self.command.apply_attributes(var);
        if self.refers == Some(true) {
            var.treat_as_nameref();
        }

        let is_assigned = self.value.is_some();
        match (self.key, self.value) {
            (Some(key), Some(ShellValueLiteral::Scalar(value))) => {
                var.assign_at_index(key, value, self.append)?;
            }
            (_, Some(value)) => var.assign(value, self.append)?,
            (_, None) => (),
        }
        if self.exports && (is_new || is_assigned) && !var.value().is_array() {
            var.export();
        }

        if matches!(self.verb, DeclareVerb::Readonly)
            || change(&self.command.make_readonly) == Some(true)
        {
            var.set_readonly();
        }
        Ok(())
    }
}
