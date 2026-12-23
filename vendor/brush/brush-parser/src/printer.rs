//! Writes commands as text, as bash does: a function's over several lines, any other command's
//! on one where it can be.

use std::fmt::{Display, Write as _};

use crate::ast;

/// How far each level of a command is indented.
const INDENT: usize = 4;

/// How far each line of an exported function is indented.
const EXPORTED_INDENT: usize = 1;

/// The text of a command, as far as it's written.
struct Printer<'a> {
    text: String,
    indent: usize,
    /// How much further each level is indented.
    step: usize,
    /// Whether it's in a function's body, where each command of a list has a line of its own.
    in_function: bool,
    /// Whether there may be a sign after a command (`|`, `;`, ...), which comes before the
    /// contents of its here-documents.
    in_list: bool,
    /// The here-documents whose contents aren't written yet.
    here_docs: Vec<&'a ast::IoHereDocument>,
    /// Whether the last command had here-documents.
    had_here_docs: bool,
}

impl<'a> Printer<'a> {
    const fn new() -> Self {
        Self {
            text: String::new(),
            indent: 0,
            step: INDENT,
            in_function: false,
            in_list: false,
            here_docs: Vec::new(),
            had_here_docs: false,
        }
    }

    fn push(&mut self, text: impl Display) {
        // Writing to a string can't fail.
        let _ = write!(self.text, "{text}");
    }

    fn new_line(&mut self) {
        self.text.push('\n');
        self.text.extend(std::iter::repeat_n(' ', self.indent));
    }

    /// Ends a list in front of a word like `done`.
    fn semicolon(&mut self) {
        if !self.text.ends_with(['&', '\n']) {
            self.text.push(';');
        }
    }

    /// Writes the contents of the here-documents so far, if any.
    ///
    /// # Arguments
    ///
    /// * `sign` - The sign that comes before them.
    fn here_docs(&mut self, sign: &str) {
        self.text.push_str(sign);
        if self.here_docs.is_empty() {
            return;
        }
        for doc in std::mem::take(&mut self.here_docs) {
            self.text.push('\n');
            self.text.push_str(&doc.doc.value);
            self.text.push_str(&delimiter(doc));
        }
        self.text.push('\n');
        if !sign.is_empty() {
            self.text.push(' ');
        }
        self.had_here_docs = true;
    }

    /// Writes something that may be all there is, or in a list.
    fn whole(&mut self, write: impl FnOnce(&mut Self)) {
        let was_in_list = std::mem::replace(&mut self.in_list, false);
        write(self);
        self.in_list = was_in_list;
        self.here_docs("");
    }

    /// Writes parts of which each may have a sign after it.
    fn listed(&mut self, is_list: bool, write: impl FnOnce(&mut Self)) {
        let was_in_list = self.in_list;
        self.in_list |= is_list;
        write(self);
        self.in_list = was_in_list;
    }

    fn program(&mut self, program: &'a ast::Program) {
        for (i, list) in program.complete_commands.iter().enumerate() {
            if i > 0 {
                self.here_docs("");
                self.new_line();
            }
            self.list(list);
        }
    }

    fn item(&mut self, item: &'a ast::CompoundListItem) {
        self.and_or(&item.0);
        let sign = match item.1 {
            ast::SeparatorOperator::Async => " &",
            ast::SeparatorOperator::Sequence => ";",
        };
        self.here_docs(sign);
    }

    fn list(&mut self, list: &'a ast::CompoundList) {
        let last = list.0.len().saturating_sub(1);
        let is_async =
            |item: &ast::CompoundListItem| matches!(item.1, ast::SeparatorOperator::Async);
        self.listed(last > 0 || list.0.iter().any(is_async), |to| {
            for (i, item) in list.0.iter().enumerate() {
                to.and_or(&item.0);
                if is_async(item) {
                    to.here_docs(" &");
                    if i < last {
                        to.text.push(' ');
                    }
                } else if i < last {
                    to.sequence();
                }
            }
        });
    }

    /// Goes on to the next command of a list.
    fn sequence(&mut self) {
        let had_here_docs = std::mem::take(&mut self.had_here_docs);
        if !self.here_docs.is_empty() {
            self.here_docs("");
        } else if !(had_here_docs && self.in_function) {
            // In a function, bash leaves the sign out after here-documents.
            self.text.push(';');
        }
        if self.in_function {
            self.new_line();
        } else {
            self.text.push(' ');
        }
    }

    fn and_or(&mut self, list: &'a ast::AndOrList) {
        self.listed(!list.additional.is_empty(), |to| {
            to.pipeline(&list.first);
            for next in &list.additional {
                to.next_pipeline(next);
            }
        });
    }

    fn next_pipeline(&mut self, next: &'a ast::AndOr) {
        let (sign, pipeline) = match next {
            ast::AndOr::And(pipeline) => (" && ", pipeline),
            ast::AndOr::Or(pipeline) => (" || ", pipeline),
        };
        self.here_docs(sign);
        self.pipeline(pipeline);
    }

    fn pipeline(&mut self, pipeline: &'a ast::Pipeline) {
        if let Some(timed) = &pipeline.timed {
            self.push(std::format_args!("{timed} "));
        }
        if pipeline.bang {
            self.text.push_str("! ");
        }
        self.listed(pipeline.seq.len() > 1, |to| {
            for (i, command) in pipeline.seq.iter().enumerate() {
                if i > 0 {
                    to.here_docs(" |");
                    to.text.push(' ');
                }
                to.command(command);
            }
        });
    }

    fn command(&mut self, command: &'a ast::Command) {
        match command {
            ast::Command::Simple(command) => self.simple(command),
            ast::Command::Compound(command, redirects) => {
                self.compound(command);
                self.redirects_after(redirects.as_ref());
            }
            ast::Command::Function(function) => {
                self.push("function ");
                self.function(function);
            }
        }
    }

    fn redirects_after(&mut self, redirects: Option<&'a ast::RedirectList>) {
        if let Some(redirects) = redirects {
            self.text.push(' ');
            self.redirects(redirects.0.iter());
        }
    }

    fn compound(&mut self, command: &'a ast::CompoundCommand) {
        use ast::CompoundCommand as Command;
        match command {
            Command::Arithmetic(command) => self.push(command),
            Command::ArithmeticForClause(clause) => self.arithmetic_for(clause),
            Command::BraceGroup(group) => self.brace_group(group),
            Command::Subshell(subshell) => self.subshell(subshell),
            Command::ForClause(clause) => self.for_clause(clause),
            Command::SelectClause(clause) => self.select_clause(clause),
            Command::CaseClause(clause) => self.case(clause),
            Command::IfClause(clause) => self.if_clause(clause),
            Command::WhileClause(clause) => {
                self.text.push_str("while ");
                self.while_or_until(clause);
            }
            Command::UntilClause(clause) => {
                self.text.push_str("until ");
                self.while_or_until(clause);
            }
            Command::Coprocess(command) => self.coprocess(command),
            Command::ExtendedTest(command) => {
                self.push(std::format_args!("[[ {command} ]]"));
            }
        }
    }

    fn arithmetic_for(&mut self, clause: &'a ast::ArithmeticForClauseCommand) {
        let part = |part: &'a Option<ast::UnexpandedArithmeticExpr>| {
            let text = part.as_ref().map_or("", |part| part.value.trim_start());
            if text.is_empty() { "1" } else { text }
        };
        self.push(std::format_args!(
            "for (({}; {}; {}))",
            part(&clause.initializer),
            part(&clause.condition),
            part(&clause.updater)
        ));
        self.new_line();
        self.do_group(&clause.body);
    }

    fn subshell(&mut self, subshell: &'a ast::SubshellCommand) {
        self.text.push_str("( ");
        self.list(&subshell.list);
        self.here_docs("");
        self.text.push_str(" )");
    }

    fn coprocess(&mut self, command: &'a ast::CoprocessCommand) {
        self.text.push_str("coproc ");
        match &command.name {
            Some(name) => self.push(name),
            None => self.text.push_str("COPROC"),
        }
        self.text.push(' ');
        self.command(&command.body);
    }

    fn brace_group(&mut self, group: &'a ast::BraceGroupCommand) {
        let list = &group.list;
        self.text.push_str("{ ");
        if self.in_function {
            self.indent += self.step;
            self.new_line();
            self.list(list);
            self.here_docs("");
            self.indent -= self.step;
            self.new_line();
        } else {
            self.list(list);
            self.here_docs("");
            self.semicolon();
            self.text.push(' ');
        }
        self.text.push('}');
    }

    fn loop_over(&mut self, header: impl Display, body: &'a ast::DoGroupCommand) {
        self.push(std::format_args!("{header};"));
        self.new_line();
        self.do_group(body);
    }

    fn for_clause(&mut self, clause: &'a ast::ForClauseCommand) {
        self.loop_over(clause.header(), &clause.body);
    }

    fn select_clause(&mut self, clause: &'a ast::SelectClauseCommand) {
        self.loop_over(clause.header(), &clause.0.body);
    }

    fn while_or_until(&mut self, clause: &'a ast::WhileOrUntilClauseCommand) {
        self.list(&clause.0);
        self.here_docs("");
        self.semicolon();
        self.text.push(' ');
        self.do_group(&clause.1);
    }

    fn do_group(&mut self, group: &'a ast::DoGroupCommand) {
        self.text.push_str("do");
        self.block(&group.list);
        self.new_line();
        self.text.push_str("done");
    }

    /// Writes the commands between two words like `then` and `fi`.
    fn block(&mut self, list: &'a ast::CompoundList) {
        self.indent += self.step;
        self.new_line();
        self.list(list);
        self.here_docs("");
        self.semicolon();
        self.indent -= self.step;
    }

    fn if_clause(&mut self, clause: &'a ast::IfClauseCommand) {
        let elses = clause.elses.as_deref().unwrap_or_default();
        self.if_else(&clause.condition, &clause.then, elses);
    }

    fn if_else(
        &mut self,
        condition: &'a ast::CompoundList,
        then: &'a ast::CompoundList,
        elses: &'a [ast::ElseClause],
    ) {
        self.text.push_str("if ");
        self.list(condition);
        self.here_docs("");
        self.semicolon();
        self.text.push_str(" then");
        self.block(then);
        if let [first, rest @ ..] = elses {
            self.new_line();
            self.text.push_str("else");
            match &first.condition {
                // Bash knows no `elif` once it has read one.
                Some(condition) => {
                    self.indent += self.step;
                    self.new_line();
                    self.if_else(condition, &first.body, rest);
                    self.semicolon();
                    self.indent -= self.step;
                }
                None => self.block(&first.body),
            }
        }
        self.new_line();
        self.text.push_str("fi");
    }

    fn case(&mut self, clause: &'a ast::CaseClauseCommand) {
        self.push(std::format_args!("case {} in ", clause.value));
        self.indent += self.step;
        for item in &clause.cases {
            self.new_line();
            self.case_item(item);
        }
        self.indent -= self.step;
        self.new_line();
        self.text.push_str("esac");
    }

    fn case_item(&mut self, item: &'a ast::CaseItem) {
        for (i, pattern) in item.patterns.iter().enumerate() {
            self.text.push_str(if i > 0 { " | " } else { "" });
            self.push(pattern);
        }
        self.text.push(')');
        if let Some(commands) = &item.cmd {
            self.indent += self.step;
            self.new_line();
            self.list(commands);
            self.here_docs("");
            self.indent -= self.step;
        } else {
            self.text.push('\n');
        }
        self.new_line();
        self.push(&item.post_action);
    }

    fn function(&mut self, function: &'a ast::FunctionDefinition) {
        self.push(std::format_args!("{} () ", function.fname));
        self.new_line();
        self.function_body(&function.body);
    }

    fn function_body(&mut self, body: &'a ast::FunctionBody) {
        let was_in_function = std::mem::replace(&mut self.in_function, true);
        if let ast::CompoundCommand::BraceGroup(group) = &body.0 {
            self.brace_group(group);
            self.in_function = was_in_function;
            self.redirects_after(body.1.as_ref());
        } else {
            self.text.push_str("{ ");
            self.indent += self.step;
            self.new_line();
            self.compound(&body.0);
            self.redirects_after(body.1.as_ref());
            self.here_docs("");
            self.indent -= self.step;
            self.new_line();
            self.text.push('}');
            self.in_function = was_in_function;
        }
    }

    fn simple(&mut self, command: &'a ast::SimpleCommand) {
        use ast::CommandPrefixOrSuffixItem as Item;
        let prefix = command.prefix.iter().flat_map(|prefix| &prefix.0);
        let suffix = command.suffix.iter().flat_map(|suffix| &suffix.0);
        let is_redirect = |item: &&Item| matches!(item, Item::IoRedirect(_));

        // The words come first, wherever the redirections are.
        let mut separator = "";
        for item in prefix.clone().filter(|item| !is_redirect(item)) {
            self.text.push_str(separator);
            self.prefix_or_suffix_item(item);
            separator = " ";
        }
        if let Some(word) = &command.word_or_name {
            self.push(std::format_args!("{separator}{word}"));
            separator = " ";
        }
        for item in suffix.clone().filter(|item| !is_redirect(item)) {
            self.text.push_str(separator);
            self.prefix_or_suffix_item(item);
            separator = " ";
        }

        let mut redirects = prefix.chain(suffix).filter_map(|item| match item {
            Item::IoRedirect(redirect) => Some(redirect),
            _ => None,
        });
        if redirects.clone().next().is_some() {
            self.text.push_str(separator);
            self.redirects(&mut redirects);
        }
    }

    fn prefix(&mut self, prefix: &'a ast::CommandPrefix) {
        self.items(&prefix.0);
    }

    fn suffix(&mut self, suffix: &'a ast::CommandSuffix) {
        self.items(&suffix.0);
    }

    fn items(&mut self, items: &'a [ast::CommandPrefixOrSuffixItem]) {
        for (i, item) in items.iter().enumerate() {
            self.text.push_str(if i > 0 { " " } else { "" });
            self.prefix_or_suffix_item(item);
        }
    }

    fn prefix_or_suffix_item(&mut self, item: &'a ast::CommandPrefixOrSuffixItem) {
        use ast::CommandPrefixOrSuffixItem as Item;
        match item {
            Item::IoRedirect(redirect) => self.redirect(redirect, None),
            Item::Word(word) | Item::AssignmentWord(_, word) => self.push(word),
            Item::ProcessSubstitution(kind, subshell) => self.process_substitution(kind, subshell),
        }
    }

    fn redirect_list(&mut self, redirects: &'a ast::RedirectList) {
        self.redirects(redirects.0.iter());
    }

    fn one_redirect(&mut self, redirect: &'a ast::IoRedirect) {
        self.redirect(redirect, None);
    }

    fn here_document(&mut self, doc: &'a ast::IoHereDocument) {
        self.push(std::format_args!("{}\n", doc.here_end));
        self.push(std::format_args!("{}{}\n", doc.doc, delimiter(doc)));
    }

    fn process_substitution(
        &mut self,
        kind: &ast::ProcessSubstitutionKind,
        subshell: &'a ast::SubshellCommand,
    ) {
        let was_in_function = std::mem::replace(&mut self.in_function, false);
        self.push(kind);
        self.text.push('(');
        self.whole(|to| to.list(&subshell.list));
        self.text.push(')');
        self.in_function = was_in_function;
    }

    fn redirects(&mut self, redirects: impl Iterator<Item = &'a ast::IoRedirect>) {
        self.had_here_docs = false;
        for (i, redirect) in redirects.enumerate() {
            if i > 0 {
                self.text.push(' ');
            }
            self.redirect(redirect, None);
        }
        if !self.in_list {
            self.here_docs("");
        }
    }

    /// Writes which descriptor a redirection is for.
    ///
    /// # Arguments
    ///
    /// * `variable` - The variable that gets the descriptor's number, if any.
    /// * `number` - The descriptor.
    /// * `unwritten` - The one that isn't written, if any.
    fn descriptor(
        &mut self,
        variable: Option<&ast::AssignmentName>,
        number: ast::IoFd,
        unwritten: Option<ast::IoFd>,
    ) {
        match variable {
            Some(name) => self.push(std::format_args!("{{{name}}}")),
            None if unwritten == Some(number) => (),
            None => self.push(number),
        }
    }

    /// Writes a redirection.
    ///
    /// # Arguments
    ///
    /// * `redirect` - The redirection.
    /// * `variable` - The variable that gets the descriptor's number, if any.
    fn redirect(
        &mut self,
        redirect: &'a ast::IoRedirect,
        variable: Option<&'a ast::AssignmentName>,
    ) {
        use ast::{IoFileRedirectKind as Kind, IoFileRedirectTarget as Target, IoRedirect};

        match redirect {
            IoRedirect::Assigned(name, redirect) => self.redirect(redirect, Some(name)),
            IoRedirect::File(number, kind, target) => {
                let number = number.unwrap_or(match kind {
                    Kind::Read | Kind::ReadAndWrite | Kind::DuplicateInput => 0,
                    Kind::Write | Kind::Append | Kind::Clobber | Kind::DuplicateOutput => 1,
                });
                match target {
                    Target::Filename(name) => {
                        let unwritten = i32::from(!matches!(kind, Kind::Read));
                        self.descriptor(variable, number, Some(unwritten));
                        self.push(std::format_args!("{kind} {name}"));
                    }
                    Target::ProcessSubstitution(direction, subshell) => {
                        let unwritten = i32::from(!matches!(kind, Kind::Read));
                        self.descriptor(variable, number, Some(unwritten));
                        self.push(std::format_args!("{kind} "));
                        self.process_substitution(direction, subshell);
                    }
                    Target::Fd(source) => {
                        self.descriptor(variable, number, None);
                        self.push(std::format_args!("{kind}{source}"));
                    }
                    Target::Duplicate(source) => {
                        let source = source.value.as_str();
                        let digits = source.strip_suffix('-').unwrap_or(source);
                        if digits.bytes().all(|b| b.is_ascii_digit()) {
                            self.descriptor(variable, number, None);
                        } else {
                            let unwritten = i32::from(matches!(kind, Kind::DuplicateOutput));
                            self.descriptor(variable, number, Some(unwritten));
                        }
                        if source == "-" {
                            self.push(">&-");
                        } else {
                            self.push(std::format_args!("{kind}{source}"));
                        }
                    }
                }
            }
            IoRedirect::OutputAndError(target, append) => {
                self.push(if *append { "&>> " } else { "&> " });
                self.push(target);
            }
            IoRedirect::HereString(number, word) => {
                self.descriptor(variable, number.unwrap_or(0), Some(0));
                self.push(std::format_args!("<<< {word}"));
            }
            IoRedirect::HereDocument(number, doc) => {
                self.descriptor(variable, number.unwrap_or(0), Some(0));
                self.push(if doc.remove_tabs { "<<-" } else { "<<" });
                if doc.requires_expansion {
                    self.push(&doc.here_end);
                } else {
                    self.push(std::format_args!("'{}'", delimiter(doc)));
                }
                self.here_docs.push(doc);
            }
        }
    }
}

/// Returns the line that ends a here-document.
fn delimiter(doc: &ast::IoHereDocument) -> String {
    crate::unquote_str(&doc.here_end.value)
}

/// Implements `Display` for what a [`Printer`] writes.
macro_rules! displays {
    ($($node:ty: $method:ident,)*) => {
        $(
            impl Display for $node {
                fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    let mut printer = Printer::new();
                    printer.whole(|to| to.$method(self));
                    f.write_str(&printer.text)
                }
            }
        )*
    };
}

displays! {
    ast::Program: program,
    ast::CompoundList: list,
    ast::CompoundListItem: item,
    ast::AndOrList: and_or,
    ast::AndOr: next_pipeline,
    ast::Pipeline: pipeline,
    ast::Command: command,
    ast::CompoundCommand: compound,
    ast::SubshellCommand: subshell,
    ast::BraceGroupCommand: brace_group,
    ast::DoGroupCommand: do_group,
    ast::ForClauseCommand: for_clause,
    ast::SelectClauseCommand: select_clause,
    ast::ArithmeticForClauseCommand: arithmetic_for,
    ast::CaseClauseCommand: case,
    ast::CaseItem: case_item,
    ast::IfClauseCommand: if_clause,
    ast::WhileOrUntilClauseCommand: while_or_until,
    ast::CoprocessCommand: coprocess,
    ast::FunctionDefinition: function,
    ast::FunctionBody: function_body,
    ast::SimpleCommand: simple,
    ast::CommandPrefix: prefix,
    ast::CommandSuffix: suffix,
    ast::CommandPrefixOrSuffixItem: prefix_or_suffix_item,
    ast::RedirectList: redirect_list,
    ast::IoRedirect: one_redirect,
    ast::IoHereDocument: here_document,
}

impl ast::AndOrList {
    /// Returns the text that stands for the list as a background job. As in bash, it doesn't
    /// tell that a pipeline's status is inverted.
    pub fn job_text(&self) -> String {
        let mut printer = Printer::new();
        if self.additional.is_empty() {
            if let Some(timed) = &self.first.timed {
                printer.push(std::format_args!("{timed} "));
            }
            for (i, command) in self.first.seq.iter().enumerate() {
                printer.text.push_str(if i > 0 { " | " } else { "" });
                printer.whole(|to| to.command(command));
            }
        } else {
            printer.whole(|to| to.and_or(self));
        }
        printer.text
    }
}

impl ast::FunctionBody {
    /// Returns the text of the function's body as the environment has it for programs.
    pub fn exported_text(&self) -> String {
        let mut printer = Printer::new();
        printer.step = 0;
        printer.indent = EXPORTED_INDENT;
        printer.whole(|to| to.function_body(self));

        // The first line isn't one of its own, and the last isn't indented.
        let text = printer.text.replacen("{ \n", "{ ", 1);
        match text.rsplit_once("\n }") {
            Some((commands, redirects)) => std::format!("{commands}\n}}{redirects}"),
            None => text,
        }
    }
}
