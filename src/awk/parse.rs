//! The awk program read into a tree, as gawk's grammar reads it.

use std::collections::HashMap;
use std::rc::Rc;

use super::Builtin;
use super::lex::{LexError, Lexer, Tok, Word};

/// Where a variable lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Var {
    Global(usize),
    /// A function's parameter.
    Local(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CmpOp {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
}

/// Where `getline` reads.
#[derive(Debug)]
pub(super) enum Source {
    /// The main input.
    Main,
    File(Box<Expr>),
    Command(Box<Expr>),
}

#[derive(Debug)]
pub(super) enum Expr {
    Num(f64),
    Str(Rc<str>),
    /// A regular expression on its own: `$0 ~ /re/`, unless a function
    /// takes it as a pattern.
    Regex(usize),
    Var(Var),
    Field(Box<Expr>),
    Index(Var, Vec<Expr>),
    /// `( expression )`.
    Group(Box<Expr>),
    /// `( a, b )`, only before `in`.
    List(Vec<Expr>),
    Assign(Option<BinOp>, Box<Expr>, Box<Expr>),
    Cond(Box<Expr>, Box<Expr>, Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    Neg(Box<Expr>),
    Plus(Box<Expr>),
    Bin(BinOp, Box<Expr>, Box<Expr>),
    Cmp(CmpOp, Box<Expr>, Box<Expr>),
    /// `a ~ b`, or `a !~ b` when negated.
    Match(bool, Box<Expr>, Box<Expr>),
    In(Vec<Expr>, Var),
    Concat(Box<Expr>, Box<Expr>),
    Incr {
        pre: bool,
        delta: f64,
        target: Box<Expr>,
    },
    /// A user function, by its index.
    Call(usize, Vec<Expr>),
    /// `@name(...)`: the function the variable names.
    Indirect(Var, Vec<Expr>),
    Builtin(Builtin, Vec<Expr>),
    Getline {
        source: Source,
        target: Option<Box<Expr>>,
    },
}

impl Expr {
    fn is_lvalue(&self) -> bool {
        matches!(self, Expr::Var(_) | Expr::Field(_) | Expr::Index(..))
    }
}

#[derive(Debug)]
pub(super) enum Redirect {
    File(Expr),
    Append(Expr),
    Pipe(Expr),
}

/// A `case` label.
#[derive(Debug)]
pub(super) enum Label {
    Num(f64),
    Str(Rc<str>),
    Regex(usize),
}

#[derive(Debug)]
pub(super) struct Stmt {
    pub(super) kind: StmtKind,
    /// Where it starts, for messages.
    pub(super) at: usize,
}

#[derive(Debug)]
pub(super) enum StmtKind {
    Expr(Expr),
    Print { args: Vec<Expr>, printf: bool, redirect: Option<Redirect> },
    If(Expr, Box<Stmt>, Option<Box<Stmt>>),
    While(Expr, Box<Stmt>),
    Do(Box<Stmt>, Expr),
    For(Option<Box<Stmt>>, Option<Expr>, Option<Box<Stmt>>, Box<Stmt>),
    ForIn(Var, Var, Box<Stmt>),
    Block(Vec<Stmt>),
    Next,
    NextFile,
    Exit(Option<Expr>),
    Return(Option<Expr>),
    Break,
    Continue,
    Delete(Var, Option<Vec<Expr>>),
    Switch(Expr, Vec<(Option<Label>, Vec<Stmt>)>),
    Nop,
}

#[derive(Debug)]
pub(super) enum Pattern {
    All,
    Expr(Expr),
    Range(Expr, Expr),
}

#[derive(Debug)]
pub(super) struct Rule {
    pub(super) pattern: Pattern,
    /// `None`: print the record.
    pub(super) action: Option<Vec<Stmt>>,
    pub(super) at: usize,
}

#[derive(Debug)]
pub(super) struct Func {
    pub(super) name: String,
    pub(super) params: Vec<String>,
    pub(super) body: Vec<Stmt>,
}

#[derive(Debug, Default)]
pub(super) struct Program {
    pub(super) begin: Vec<Stmt>,
    pub(super) end: Vec<Stmt>,
    pub(super) begin_file: Vec<Stmt>,
    pub(super) end_file: Vec<Stmt>,
    pub(super) rules: Vec<Rule>,
    pub(super) funcs: Vec<Func>,
    /// Global variable names, by index; the special ones first.
    pub(super) globals: Vec<String>,
    /// Regular expression constants, as written.
    pub(super) regexes: Vec<String>,
    pub(super) warnings: Vec<(usize, String)>,
}

/// Why a program could not be read.
#[derive(Debug)]
pub(super) enum ParseError {
    /// A syntax error at a place: GNU shows the line and a caret.
    Syntax { at: usize, message: String },
    /// `error: ...`, status 1.
    Error { at: usize, message: String },
    /// `fatal: ...`, status 2.
    Fatal { at: usize, message: String },
}

impl From<LexError> for ParseError {
    fn from(e: LexError) -> Self {
        ParseError::Syntax { at: e.at, message: e.message }
    }
}

/// The special variables, in the order their slots are numbered.
pub(super) const SPECIALS: &[&str] = &[
    "NF",
    "NR",
    "FNR",
    "FS",
    "OFS",
    "ORS",
    "RS",
    "FILENAME",
    "SUBSEP",
    "RSTART",
    "RLENGTH",
    "CONVFMT",
    "OFMT",
    "ENVIRON",
    "ARGC",
    "ARGV",
    "RT",
    "IGNORECASE",
    "FIELDWIDTHS",
    "FPAT",
    "PROCINFO",
    "ERRNO",
    "BINMODE",
    "LINT",
    "TEXTDOMAIN",
];

/// Which kind of action is being read, for the checks gawk makes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Context {
    Begin,
    End,
    BeginFile,
    EndFile,
    Rule,
    Function,
}

struct Parser {
    lex: Lexer,
    tok: Word,
    globals: HashMap<String, usize>,
    global_names: Vec<String>,
    locals: Option<HashMap<String, usize>>,
    func_index: HashMap<String, usize>,
    funcs: Vec<Option<Func>>,
    /// Where each function was first called, for "not defined".
    called: Vec<usize>,
    regexes: Vec<String>,
    loops: u32,
    switches: u32,
    context: Context,
}

/// Reads `src`.
pub(super) fn parse(src: &str) -> Result<Program, ParseError> {
    let mut lex = Lexer::new(src);
    let tok = lex.next()?;
    let mut p = Parser {
        lex,
        tok,
        globals: HashMap::new(),
        global_names: Vec::new(),
        locals: None,
        func_index: HashMap::new(),
        funcs: Vec::new(),
        called: Vec::new(),
        regexes: Vec::new(),
        loops: 0,
        switches: 0,
        context: Context::Rule,
    };
    for name in SPECIALS {
        p.global(name);
    }
    let mut program = Program::default();
    p.program(&mut program)?;
    for (i, f) in p.funcs.iter().enumerate() {
        if f.is_none() {
            let name = p.func_index.iter().find(|(_, v)| **v == i).map(|(k, _)| k.clone()).unwrap_or_default();
            return Err(ParseError::Fatal { at: p.called[i], message: format!("function `{name}' not defined") });
        }
    }
    program.funcs = p.funcs.into_iter().flatten().collect();
    program.globals = p.global_names;
    program.regexes = p.regexes;
    program.warnings = std::mem::take(&mut p.lex.warnings);
    Ok(program)
}

fn is_terminator(t: &Tok) -> bool {
    matches!(t, Tok::Semi | Tok::Newline | Tok::RBrace | Tok::Eof)
}

impl Parser {
    fn advance(&mut self) -> Result<Word, ParseError> {
        let next = self.lex.next()?;
        Ok(std::mem::replace(&mut self.tok, next))
    }

    /// Where reading is, to come back to after looking ahead.
    fn save(&self) -> (usize, Word, usize) {
        (self.lex.at, self.tok.clone(), self.lex.warnings.len())
    }

    fn restore(&mut self, (at, tok, warnings): (usize, Word, usize)) {
        self.lex.at = at;
        self.tok = tok;
        self.lex.warnings.truncate(warnings);
    }

    fn error<T>(&self) -> Result<T, ParseError> {
        let message = match self.tok.tok {
            Tok::Newline | Tok::Eof => "unexpected newline or end of string",
            _ => "syntax error",
        };
        Err(ParseError::Syntax { at: self.tok.start, message: message.into() })
    }

    fn expect(&mut self, t: &Tok) -> Result<(), ParseError> {
        if self.tok.tok == *t {
            self.advance()?;
            Ok(())
        } else {
            self.error()
        }
    }

    fn opt_newlines(&mut self) -> Result<(), ParseError> {
        while self.tok.tok == Tok::Newline {
            self.advance()?;
        }
        Ok(())
    }

    fn global(&mut self, name: &str) -> usize {
        if let Some(&i) = self.globals.get(name) {
            return i;
        }
        let i = self.global_names.len();
        self.global_names.push(name.to_string());
        self.globals.insert(name.to_string(), i);
        i
    }

    fn var(&mut self, name: &str) -> Var {
        if let Some(i) = self.locals.as_ref().and_then(|l| l.get(name)) {
            return Var::Local(*i);
        }
        Var::Global(self.global(name))
    }

    fn func_slot(&mut self, name: &str, at: usize) -> usize {
        if let Some(&i) = self.func_index.get(name) {
            return i;
        }
        let i = self.funcs.len();
        self.funcs.push(None);
        self.called.push(at);
        self.func_index.insert(name.to_string(), i);
        i
    }

    fn program(&mut self, program: &mut Program) -> Result<(), ParseError> {
        loop {
            while matches!(self.tok.tok, Tok::Newline | Tok::Semi) {
                self.advance()?;
            }
            let at = self.tok.start;
            match self.tok.tok {
                Tok::Eof => return Ok(()),
                Tok::Function => self.function()?,
                Tok::Begin | Tok::End | Tok::BeginFile | Tok::EndFile => {
                    let which = self.advance()?.tok;
                    self.context = match which {
                        Tok::Begin => Context::Begin,
                        Tok::End => Context::End,
                        Tok::BeginFile => Context::BeginFile,
                        _ => Context::EndFile,
                    };
                    if self.tok.tok != Tok::LBrace {
                        return self.error();
                    }
                    let body = self.block()?;
                    let list = match which {
                        Tok::Begin => &mut program.begin,
                        Tok::End => &mut program.end,
                        Tok::BeginFile => &mut program.begin_file,
                        _ => &mut program.end_file,
                    };
                    list.push(Stmt { kind: StmtKind::Block(body), at });
                }
                _ => {
                    self.context = Context::Rule;
                    let pattern = if self.tok.tok == Tok::LBrace {
                        Pattern::All
                    } else {
                        let first = self.expr(false)?;
                        if self.tok.tok == Tok::Comma {
                            self.advance()?;
                            self.opt_newlines()?;
                            Pattern::Range(first, self.expr(false)?)
                        } else {
                            Pattern::Expr(first)
                        }
                    };
                    let action = if self.tok.tok == Tok::LBrace {
                        Some(self.block()?)
                    } else if matches!(self.tok.tok, Tok::Newline | Tok::Semi | Tok::Eof) {
                        None
                    } else {
                        return self.error();
                    };
                    program.rules.push(Rule { pattern, action, at });
                }
            }
        }
    }

    fn function(&mut self) -> Result<(), ParseError> {
        let at = self.tok.start;
        self.advance()?;
        let name = match &self.tok.tok {
            Tok::Name { name, .. } => name.clone(),
            _ => return self.error(),
        };
        self.advance()?;
        self.expect(&Tok::LParen)?;
        let mut params = HashMap::new();
        let mut names = Vec::new();
        while let Tok::Name { name: p, .. } = &self.tok.tok {
            params.insert(p.clone(), names.len());
            names.push(p.clone());
            self.advance()?;
            if self.tok.tok == Tok::Comma {
                self.advance()?;
                self.opt_newlines()?;
            } else {
                break;
            }
        }
        self.expect(&Tok::RParen)?;
        self.opt_newlines()?;
        if self.tok.tok != Tok::LBrace {
            return self.error();
        }
        let slot = self.func_slot(&name, at);
        if self.funcs[slot].is_some() {
            return Err(ParseError::Error { at, message: format!("function name `{name}' previously defined") });
        }
        self.locals = Some(params);
        self.context = Context::Function;
        let body = self.block()?;
        self.locals = None;
        self.funcs[slot] = Some(Func { name, params: names, body });
        Ok(())
    }

    /// `{ statements }`.
    fn block(&mut self) -> Result<Vec<Stmt>, ParseError> {
        self.expect(&Tok::LBrace)?;
        let mut body = Vec::new();
        loop {
            while matches!(self.tok.tok, Tok::Newline | Tok::Semi) {
                self.advance()?;
            }
            if self.tok.tok == Tok::RBrace {
                self.advance()?;
                return Ok(body);
            }
            if self.tok.tok == Tok::Eof {
                return self.error();
            }
            body.push(self.stmt()?);
        }
    }

    /// Skips the newlines (and one `;`) that may come before `else`.
    fn before_else(&mut self) -> Result<bool, ParseError> {
        let save = self.save();
        while matches!(self.tok.tok, Tok::Newline | Tok::Semi) {
            self.advance()?;
        }
        if self.tok.tok == Tok::Else {
            return Ok(true);
        }
        self.restore(save);
        Ok(false)
    }

    fn body(&mut self) -> Result<Stmt, ParseError> {
        self.opt_newlines()?;
        if self.tok.tok == Tok::Semi {
            let at = self.tok.start;
            self.advance()?;
            return Ok(Stmt { kind: StmtKind::Nop, at });
        }
        self.stmt()
    }

    fn stmt(&mut self) -> Result<Stmt, ParseError> {
        let at = self.tok.start;
        let kind = match self.tok.tok {
            Tok::LBrace => StmtKind::Block(self.block()?),
            Tok::If => {
                self.advance()?;
                self.expect(&Tok::LParen)?;
                let cond = self.expr(false)?;
                self.expect(&Tok::RParen)?;
                let then = self.body()?;
                let otherwise = if self.before_else()? {
                    self.advance()?;
                    Some(Box::new(self.body()?))
                } else {
                    None
                };
                StmtKind::If(cond, Box::new(then), otherwise)
            }
            Tok::While => {
                self.advance()?;
                self.expect(&Tok::LParen)?;
                let cond = self.expr(false)?;
                self.expect(&Tok::RParen)?;
                if self.tok.tok == Tok::Semi {
                    self.advance()?;
                    StmtKind::While(cond, Box::new(Stmt { kind: StmtKind::Nop, at }))
                } else {
                    self.loops += 1;
                    let body = self.body();
                    self.loops -= 1;
                    StmtKind::While(cond, Box::new(body?))
                }
            }
            Tok::Do => {
                self.advance()?;
                self.loops += 1;
                let body = self.body();
                self.loops -= 1;
                let body = body?;
                while matches!(self.tok.tok, Tok::Newline | Tok::Semi) {
                    self.advance()?;
                }
                self.expect(&Tok::While)?;
                self.expect(&Tok::LParen)?;
                let cond = self.expr(false)?;
                self.expect(&Tok::RParen)?;
                return self.simple_end(StmtKind::Do(Box::new(body), cond), at);
            }
            Tok::For => return self.for_stmt(),
            Tok::Switch => return self.switch(),
            _ => {
                let kind = self.simple()?;
                return self.simple_end(kind, at);
            }
        };
        Ok(Stmt { kind, at })
    }

    /// A simple statement must end at `;`, a newline, `}` or the end.
    fn simple_end(&mut self, kind: StmtKind, at: usize) -> Result<Stmt, ParseError> {
        if !is_terminator(&self.tok.tok) {
            return self.error();
        }
        if self.tok.tok == Tok::Semi {
            self.advance()?;
        }
        Ok(Stmt { kind, at })
    }

    fn for_stmt(&mut self) -> Result<Stmt, ParseError> {
        let at = self.tok.start;
        self.advance()?;
        self.expect(&Tok::LParen)?;
        // `for (name in array)`?
        let save = self.save();
        if let Tok::Name { name, .. } = self.tok.tok.clone() {
            self.advance()?;
            if self.tok.tok == Tok::In {
                self.advance()?;
                if let Tok::Name { name: array, .. } = self.tok.tok.clone() {
                    self.advance()?;
                    if self.tok.tok == Tok::RParen {
                        self.advance()?;
                        let var = self.var(&name);
                        let array = self.var(&array);
                        self.loops += 1;
                        let body = self.body();
                        self.loops -= 1;
                        return Ok(Stmt { kind: StmtKind::ForIn(var, array, Box::new(body?)), at });
                    }
                }
            }
        }
        self.restore(save);
        let init = if self.tok.tok == Tok::Semi {
            None
        } else {
            let a = self.tok.start;
            Some(Box::new(Stmt { kind: self.simple()?, at: a }))
        };
        self.expect(&Tok::Semi)?;
        self.opt_newlines()?;
        let cond = if self.tok.tok == Tok::Semi { None } else { Some(self.expr(false)?) };
        self.expect(&Tok::Semi)?;
        self.opt_newlines()?;
        let step = if self.tok.tok == Tok::RParen {
            None
        } else {
            let a = self.tok.start;
            Some(Box::new(Stmt { kind: self.simple()?, at: a }))
        };
        self.expect(&Tok::RParen)?;
        if self.tok.tok == Tok::Semi {
            self.advance()?;
            return Ok(Stmt { kind: StmtKind::For(init, cond, step, Box::new(Stmt { kind: StmtKind::Nop, at })), at });
        }
        self.loops += 1;
        let body = self.body();
        self.loops -= 1;
        Ok(Stmt { kind: StmtKind::For(init, cond, step, Box::new(body?)), at })
    }

    fn switch(&mut self) -> Result<Stmt, ParseError> {
        let at = self.tok.start;
        self.advance()?;
        self.expect(&Tok::LParen)?;
        let subject = self.expr(false)?;
        self.expect(&Tok::RParen)?;
        self.opt_newlines()?;
        self.expect(&Tok::LBrace)?;
        let mut cases = Vec::new();
        self.switches += 1;
        loop {
            while matches!(self.tok.tok, Tok::Newline | Tok::Semi) {
                self.advance()?;
            }
            let label = match self.tok.tok.clone() {
                Tok::RBrace => {
                    self.advance()?;
                    break;
                }
                Tok::Default => {
                    self.advance()?;
                    None
                }
                Tok::Case => {
                    self.advance()?;
                    let negative = self.tok.tok == Tok::Minus;
                    if negative || self.tok.tok == Tok::Plus {
                        self.advance()?;
                    }
                    let label = match self.tok.tok.clone() {
                        Tok::Number(n) => Label::Num(if negative { -n } else { n }),
                        Tok::Str(s) if !negative => Label::Str(s.into()),
                        Tok::Slash | Tok::DivAssign if !negative => {
                            let start = self.tok.start;
                            let w = self.lex.regex(start)?;
                            let Tok::Regex(text) = &w.tok else { unreachable!() };
                            self.regexes.push(text.clone());
                            self.tok = w;
                            Label::Regex(self.regexes.len() - 1)
                        }
                        _ => {
                            self.switches -= 1;
                            return self.error();
                        }
                    };
                    self.advance()?;
                    Some(label)
                }
                _ => {
                    self.switches -= 1;
                    return self.error();
                }
            };
            self.expect(&Tok::Colon)?;
            let mut body = Vec::new();
            loop {
                while matches!(self.tok.tok, Tok::Newline | Tok::Semi) {
                    self.advance()?;
                }
                if matches!(self.tok.tok, Tok::Case | Tok::Default | Tok::RBrace | Tok::Eof) {
                    break;
                }
                body.push(self.stmt()?);
            }
            cases.push((label, body));
        }
        self.switches -= 1;
        Ok(Stmt { kind: StmtKind::Switch(subject, cases), at })
    }

    fn context_error(&self, what: &str) -> ParseError {
        let place = match self.context {
            Context::Begin => "BEGIN",
            Context::End => "END",
            Context::BeginFile => "BEGINFILE",
            Context::EndFile => "ENDFILE",
            _ => "",
        };
        ParseError::Error { at: self.tok.start, message: format!("`{what}' used in {place} action") }
    }

    /// A statement that is not a compound one, without its terminator.
    fn simple(&mut self) -> Result<StmtKind, ParseError> {
        Ok(match self.tok.tok {
            Tok::Print | Tok::Printf => self.print()?,
            Tok::Next => {
                if matches!(self.context, Context::Begin | Context::End | Context::BeginFile | Context::EndFile) {
                    return Err(self.context_error("next"));
                }
                self.advance()?;
                StmtKind::Next
            }
            Tok::NextFile => {
                if matches!(self.context, Context::Begin | Context::End | Context::EndFile) {
                    return Err(self.context_error("nextfile"));
                }
                self.advance()?;
                StmtKind::NextFile
            }
            Tok::Break => {
                if self.loops == 0 && self.switches == 0 {
                    return Err(ParseError::Error {
                        at: self.tok.start,
                        message: "`break' is not allowed outside a loop or switch".into(),
                    });
                }
                self.advance()?;
                StmtKind::Break
            }
            Tok::Continue => {
                if self.loops == 0 {
                    return Err(ParseError::Error { at: self.tok.start, message: "`continue' is not allowed outside a loop".into() });
                }
                self.advance()?;
                StmtKind::Continue
            }
            Tok::Exit => {
                self.advance()?;
                StmtKind::Exit(if is_terminator(&self.tok.tok) { None } else { Some(self.expr(false)?) })
            }
            Tok::Return => {
                if self.context != Context::Function {
                    return Err(ParseError::Error { at: self.tok.start, message: "`return' used outside function context".into() });
                }
                self.advance()?;
                StmtKind::Return(if is_terminator(&self.tok.tok) { None } else { Some(self.expr(false)?) })
            }
            Tok::Delete => {
                self.advance()?;
                let paren = self.tok.tok == Tok::LParen;
                if paren {
                    self.advance()?;
                }
                let Tok::Name { name, .. } = self.tok.tok.clone() else { return self.error() };
                self.advance()?;
                let var = self.var(&name);
                let index = if self.tok.tok == Tok::LBracket {
                    self.advance()?;
                    let list = self.expr_list(false)?;
                    self.expect(&Tok::RBracket)?;
                    Some(list)
                } else {
                    None
                };
                if paren {
                    self.expect(&Tok::RParen)?;
                }
                StmtKind::Delete(var, index)
            }
            _ => StmtKind::Expr(self.expr(false)?),
        })
    }

    fn print(&mut self) -> Result<StmtKind, ParseError> {
        let printf = self.advance()?.tok == Tok::Printf;
        let mut args = if is_terminator(&self.tok.tok) || matches!(self.tok.tok, Tok::Gt | Tok::Append | Tok::Pipe) {
            Vec::new()
        } else {
            self.expr_list(true)?
        };
        if args.len() == 1 && matches!(args[0], Expr::List(_)) {
            let Some(Expr::List(list)) = args.pop() else { unreachable!() };
            args = list;
        }
        if printf && args.is_empty() {
            return self.error();
        }
        let redirect = match self.tok.tok {
            Tok::Gt => {
                self.advance()?;
                Some(Redirect::File(self.concat()?))
            }
            Tok::Append => {
                self.advance()?;
                Some(Redirect::Append(self.concat()?))
            }
            Tok::Pipe => {
                self.advance()?;
                Some(Redirect::Pipe(self.concat()?))
            }
            _ => None,
        };
        Ok(StmtKind::Print { args, printf, redirect })
    }

    fn expr_list(&mut self, no_gt: bool) -> Result<Vec<Expr>, ParseError> {
        let mut list = vec![self.expr(no_gt)?];
        while self.tok.tok == Tok::Comma {
            self.advance()?;
            self.opt_newlines()?;
            list.push(self.expr(no_gt)?);
        }
        Ok(list)
    }

    /// An expression; `no_gt` in `print`'s list, where `>` redirects.
    pub(super) fn expr(&mut self, no_gt: bool) -> Result<Expr, ParseError> {
        let left = self.ternary(no_gt)?;
        let op = match self.tok.tok {
            Tok::Assign => None,
            Tok::AddAssign => Some(BinOp::Add),
            Tok::SubAssign => Some(BinOp::Sub),
            Tok::MulAssign => Some(BinOp::Mul),
            Tok::DivAssign => Some(BinOp::Div),
            Tok::ModAssign => Some(BinOp::Mod),
            Tok::PowAssign => Some(BinOp::Pow),
            _ => return Ok(left),
        };
        if !left.is_lvalue() {
            return self.error();
        }
        self.advance()?;
        self.opt_newlines()?;
        let right = self.expr(no_gt)?;
        Ok(Expr::Assign(op, Box::new(left), Box::new(right)))
    }

    fn ternary(&mut self, no_gt: bool) -> Result<Expr, ParseError> {
        let cond = self.or(no_gt)?;
        if self.tok.tok != Tok::Question {
            return Ok(cond);
        }
        self.advance()?;
        self.opt_newlines()?;
        let yes = self.expr(no_gt)?;
        self.opt_newlines()?;
        self.expect(&Tok::Colon)?;
        self.opt_newlines()?;
        let no = self.expr(no_gt)?;
        Ok(Expr::Cond(Box::new(cond), Box::new(yes), Box::new(no)))
    }

    fn or(&mut self, no_gt: bool) -> Result<Expr, ParseError> {
        let mut left = self.and(no_gt)?;
        while self.tok.tok == Tok::Or {
            self.advance()?;
            self.opt_newlines()?;
            let right = self.and(no_gt)?;
            left = Expr::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn and(&mut self, no_gt: bool) -> Result<Expr, ParseError> {
        let mut left = self.in_expr(no_gt)?;
        while self.tok.tok == Tok::And {
            self.advance()?;
            self.opt_newlines()?;
            let right = self.in_expr(no_gt)?;
            left = Expr::And(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn in_expr(&mut self, no_gt: bool) -> Result<Expr, ParseError> {
        let mut left = self.matching(no_gt)?;
        while self.tok.tok == Tok::In {
            self.advance()?;
            let Tok::Name { name, .. } = self.tok.tok.clone() else { return self.error() };
            self.advance()?;
            let array = self.var(&name);
            let keys = match left {
                Expr::List(list) => list,
                other => vec![other],
            };
            left = Expr::In(keys, array);
        }
        Ok(left)
    }

    fn matching(&mut self, no_gt: bool) -> Result<Expr, ParseError> {
        let mut left = self.comparison(no_gt)?;
        loop {
            let negated = match self.tok.tok {
                Tok::Tilde => false,
                Tok::NoMatch => true,
                _ => return Ok(left),
            };
            self.advance()?;
            let right = self.comparison(no_gt)?;
            left = Expr::Match(negated, Box::new(left), Box::new(right));
        }
    }

    fn comparison(&mut self, no_gt: bool) -> Result<Expr, ParseError> {
        let left = self.concat()?;
        let op = match self.tok.tok {
            Tok::Lt => CmpOp::Lt,
            Tok::Le => CmpOp::Le,
            Tok::Gt if !no_gt => CmpOp::Gt,
            Tok::Ge => CmpOp::Ge,
            Tok::Eq => CmpOp::Eq,
            Tok::Ne => CmpOp::Ne,
            _ => return Ok(left),
        };
        self.advance()?;
        let right = self.concat()?;
        Ok(Expr::Cmp(op, Box::new(left), Box::new(right)))
    }

    /// Whether the current word can start an operand of concatenation
    /// (`-` and `+` there are subtraction and addition).
    fn starts_operand(&self) -> bool {
        matches!(
            self.tok.tok,
            Tok::Number(_)
                | Tok::Str(_)
                | Tok::Name { .. }
                | Tok::Builtin(_)
                | Tok::Dollar
                | Tok::Not
                | Tok::LParen
                | Tok::Incr
                | Tok::Decr
                | Tok::At
        )
    }

    fn concat(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.additive()?;
        loop {
            if self.tok.tok == Tok::Pipe {
                // `command | getline [var]`.
                let save = self.save();
                self.advance()?;
                if self.tok.tok == Tok::Getline {
                    self.advance()?;
                    let target = self.getline_target()?;
                    left = Expr::Getline { source: Source::Command(Box::new(left)), target };
                    continue;
                }
                self.restore(save);
                return Ok(left);
            }
            if !self.starts_operand() {
                return Ok(left);
            }
            let right = self.additive()?;
            left = Expr::Concat(Box::new(left), Box::new(right));
        }
    }

    fn additive(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.multiplicative()?;
        loop {
            let op = match self.tok.tok {
                Tok::Plus => BinOp::Add,
                Tok::Minus => BinOp::Sub,
                _ => return Ok(left),
            };
            self.advance()?;
            let right = self.multiplicative()?;
            left = Expr::Bin(op, Box::new(left), Box::new(right));
        }
    }

    fn multiplicative(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.unary()?;
        loop {
            let op = match self.tok.tok {
                Tok::Star => BinOp::Mul,
                Tok::Slash => BinOp::Div,
                Tok::Percent => BinOp::Mod,
                _ => return Ok(left),
            };
            self.advance()?;
            let right = self.unary()?;
            left = Expr::Bin(op, Box::new(left), Box::new(right));
        }
    }

    fn unary(&mut self) -> Result<Expr, ParseError> {
        match self.tok.tok {
            Tok::Not => {
                self.advance()?;
                Ok(Expr::Not(Box::new(self.unary()?)))
            }
            Tok::Minus => {
                self.advance()?;
                Ok(Expr::Neg(Box::new(self.unary()?)))
            }
            Tok::Plus => {
                self.advance()?;
                Ok(Expr::Plus(Box::new(self.unary()?)))
            }
            _ => self.power(),
        }
    }

    fn power(&mut self) -> Result<Expr, ParseError> {
        let base = self.postfix()?;
        if self.tok.tok != Tok::Caret {
            return Ok(base);
        }
        self.advance()?;
        let exponent = self.unary_power()?;
        Ok(Expr::Bin(BinOp::Pow, Box::new(base), Box::new(exponent)))
    }

    /// The right side of `^`: it may have a sign, and groups to the right.
    fn unary_power(&mut self) -> Result<Expr, ParseError> {
        match self.tok.tok {
            Tok::Minus => {
                self.advance()?;
                Ok(Expr::Neg(Box::new(self.unary_power()?)))
            }
            Tok::Plus => {
                self.advance()?;
                Ok(Expr::Plus(Box::new(self.unary_power()?)))
            }
            Tok::Not => {
                self.advance()?;
                Ok(Expr::Not(Box::new(self.unary_power()?)))
            }
            _ => self.power(),
        }
    }

    fn postfix(&mut self) -> Result<Expr, ParseError> {
        let e = self.primary()?;
        if e.is_lvalue() && matches!(self.tok.tok, Tok::Incr | Tok::Decr) {
            let delta = if self.advance()?.tok == Tok::Incr { 1.0 } else { -1.0 };
            return Ok(Expr::Incr { pre: false, delta, target: Box::new(e) });
        }
        Ok(e)
    }

    /// The variable `getline` sets, if one follows.
    fn getline_target(&mut self) -> Result<Option<Box<Expr>>, ParseError> {
        match self.tok.tok {
            Tok::Dollar | Tok::Name { call: false, .. } => Ok(Some(Box::new(self.primary()?))),
            _ => Ok(None),
        }
    }

    fn args(&mut self) -> Result<Vec<Expr>, ParseError> {
        self.expect(&Tok::LParen)?;
        self.opt_newlines()?;
        if self.tok.tok == Tok::RParen {
            self.advance()?;
            return Ok(Vec::new());
        }
        let list = self.expr_list(false)?;
        self.opt_newlines()?;
        self.expect(&Tok::RParen)?;
        Ok(list)
    }

    fn primary(&mut self) -> Result<Expr, ParseError> {
        let at = self.tok.start;
        match self.tok.tok.clone() {
            Tok::Number(n) => {
                self.advance()?;
                Ok(Expr::Num(n))
            }
            Tok::Str(s) => {
                self.advance()?;
                Ok(Expr::Str(s.into()))
            }
            Tok::Slash | Tok::DivAssign => {
                let w = self.lex.regex(at)?;
                let Tok::Regex(text) = w.tok else { unreachable!() };
                self.regexes.push(text);
                self.tok = self.lex.next()?;
                Ok(Expr::Regex(self.regexes.len() - 1))
            }
            Tok::LParen => {
                self.advance()?;
                self.opt_newlines()?;
                let list = self.expr_list(false)?;
                self.opt_newlines()?;
                self.expect(&Tok::RParen)?;
                if list.len() > 1 {
                    if self.tok.tok != Tok::In
                        && !matches!(self.tok.tok, Tok::Gt | Tok::Append | Tok::Pipe)
                        && !is_terminator(&self.tok.tok)
                    {
                        return self.error();
                    }
                    return Ok(Expr::List(list));
                }
                Ok(Expr::Group(Box::new(list.into_iter().next().expect("one"))))
            }
            Tok::Incr | Tok::Decr => {
                let delta = if self.advance()?.tok == Tok::Incr { 1.0 } else { -1.0 };
                let target = self.primary()?;
                if !target.is_lvalue() {
                    return self.error();
                }
                Ok(Expr::Incr { pre: true, delta, target: Box::new(target) })
            }
            Tok::Dollar => {
                self.advance()?;
                let index = match self.tok.tok {
                    Tok::Minus => {
                        self.advance()?;
                        Expr::Neg(Box::new(self.primary()?))
                    }
                    Tok::Plus => {
                        self.advance()?;
                        Expr::Plus(Box::new(self.primary()?))
                    }
                    Tok::Not => {
                        self.advance()?;
                        Expr::Not(Box::new(self.primary()?))
                    }
                    _ => self.primary()?,
                };
                Ok(Expr::Field(Box::new(index)))
            }
            Tok::Not => {
                self.advance()?;
                Ok(Expr::Not(Box::new(self.unary()?)))
            }
            Tok::Minus => {
                self.advance()?;
                Ok(Expr::Neg(Box::new(self.unary()?)))
            }
            Tok::Name { name, call: true } => {
                self.advance()?;
                let args = self.args()?;
                let slot = self.func_slot(&name, at);
                Ok(Expr::Call(slot, args))
            }
            Tok::Name { name, call: false } => {
                self.advance()?;
                let var = self.var(&name);
                if self.tok.tok == Tok::LBracket {
                    self.advance()?;
                    let list = self.expr_list(false)?;
                    self.expect(&Tok::RBracket)?;
                    return Ok(Expr::Index(var, list));
                }
                Ok(Expr::Var(var))
            }
            Tok::Builtin(b) => {
                self.advance()?;
                if self.tok.tok == Tok::LParen {
                    let args = self.args()?;
                    return Ok(Expr::Builtin(b, args));
                }
                if b == Builtin::Length {
                    return Ok(Expr::Builtin(b, Vec::new()));
                }
                self.error()
            }
            Tok::At => {
                self.advance()?;
                let Tok::Name { name, call: true } = self.tok.tok.clone() else { return self.error() };
                self.advance()?;
                let var = self.var(&name);
                let args = self.args()?;
                Ok(Expr::Indirect(var, args))
            }
            Tok::Getline => {
                self.advance()?;
                let target = self.getline_target()?;
                if self.tok.tok == Tok::Lt {
                    self.advance()?;
                    let file = self.postfix()?;
                    return Ok(Expr::Getline { source: Source::File(Box::new(file)), target });
                }
                if matches!(self.context, Context::BeginFile | Context::EndFile) {
                    return Err(ParseError::Error { at, message: "non-redirected `getline' invalid inside `BEGINFILE' rule".into() });
                }
                Ok(Expr::Getline { source: Source::Main, target })
            }
            _ => self.error(),
        }
    }
}
