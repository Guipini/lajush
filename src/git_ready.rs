//! Answers git commands that only read from processes that are already running and wait for their command.
//! `LAJUSH_GIT_READY` names the program, a Ferabido with `--wait-for-command`; without it, nothing here is used.
//! An answer counts only if it succeeded: anything else is asked of the real git, which has printed nothing yet.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use brush_core::openfiles::{OpenFile, OpenFiles};
use brush_core::processes::LaunchRequest;
use brush_core::rawbytes;

use crate::builtin_io::BROKEN_PIPE_STATUS;

/// More output than this is not held back to see how the command ends: the real git writes it as it comes.
const LARGEST: u64 = 16 << 20;

/// Commands that never write to the repository, whatever their options but those refused below.
const READS: [&str; 15] = [
    "log",
    "show",
    "rev-parse",
    "ls-files",
    "ls-tree",
    "cat-file",
    "merge-base",
    "rev-list",
    "describe",
    "blame",
    "for-each-ref",
    "show-ref",
    "diff-tree",
    "grep",
    "diff",
];

/// Beginnings of options that write a file, start a program or read a list from standard input.
const REFUSED: [&str; 14] = [
    "--output",
    "--ext-diff",
    "--textconv",
    "--no-index",
    "--stdin",
    "--batch",
    "--filters",
    "--contents",
    "--open-files",
    "-O",
    "--paginate",
    "--exec-path",
    "--upload",
    "--show-signature",
];

/// The processes that wait, and how to start more.
struct Ready {
    program: PathBuf,
    /// Also commands that look at the work tree, which are fast only where starting a process is slow.
    work_tree: bool,
    count: usize,
    idle: Mutex<Vec<Child>>,
}

/// The pool the environment asks for, if any.
fn pool() -> Option<&'static Ready> {
    static POOL: OnceLock<Option<Ready>> = OnceLock::new();
    let from_environment = || {
        let program = PathBuf::from(std::env::var_os("LAJUSH_GIT_READY")?);
        let count = std::env::var("LAJUSH_GIT_READY_COUNT").ok().and_then(|n| n.parse().ok()).unwrap_or(2);
        let work_tree = std::env::var("LAJUSH_GIT_READY_ALL").is_ok_and(|v| v == "on");
        program.is_file().then(|| Ready { program, work_tree, count, idle: Mutex::default() })
    };
    POOL.get_or_init(from_environment).as_ref()
}

impl Ready {
    fn start(&self) -> std::io::Result<Child> {
        #[cfg(windows)]
        crate::job::share_hidden_console();
        let mut command = Command::new(&self.program);
        // Not the folder lajush was started in, which a waiting process would keep from being removed.
        command.arg("--wait-for-command").current_dir(std::env::temp_dir());
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()
    }

    /// Starts as many as are missing.
    fn fill(&self) {
        let missing = |idle: &Mutex<Vec<Child>>| idle.lock().unwrap_or_else(PoisonError::into_inner).len() < self.count;
        while missing(&self.idle) {
            let Ok(child) = self.start() else { return };
            self.idle.lock().unwrap_or_else(PoisonError::into_inner).push(child);
        }
    }

    /// One that waits, the longest first; the caller has another started once it has its answer, not while it waits for it.
    fn take(&self) -> Option<Child> {
        let mut idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        (!idle.is_empty()).then(|| idle.remove(0))
    }
}

/// Adds a line to the file `LAJUSH_GIT_READY_LOG` names, to count how often a waiting process answered.
/// @param what: what became of a command that could be answered.
fn note(what: &str) {
    static LOG: OnceLock<Option<PathBuf>> = OnceLock::new();
    let Some(path) = LOG.get_or_init(|| std::env::var_os("LAJUSH_GIT_READY_LOG").map(PathBuf::from)) else { return };
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{what}");
    }
}

/// Starts the waiting processes, so that the first command finds one.
pub(crate) fn warm() {
    if let Some(ready) = pool() {
        std::thread::spawn(|| ready.fill());
    }
}

/// Whether an argument names a commit by its id or from `HEAD`. @param arg: the argument.
fn is_commit(arg: &str) -> bool {
    arg.starts_with("HEAD") || ((7..=40).contains(&arg.len()) && arg.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Whether Ferabido 0.1.2 takes an argument that git refuses: an empty one, `:/text`, or a number of lines for `diff`.
/// @param name: the command. @param arg: the argument.
fn is_misread(name: &str, arg: &str) -> bool {
    let is_count = || arg.strip_prefix('-').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    arg.is_empty() || arg.starts_with(":/") || (name == "diff" && is_count())
}

/// Whether a command line only reads what commits hold, or with `work_tree` the work tree too.
/// @param args: git's arguments. @param work_tree: whether those may be answered.
fn only_reads(args: &[String], work_tree: bool) -> bool {
    let mut rest = args;
    loop {
        match rest {
            [flag, _, tail @ ..] if flag == "-C" => rest = tail,
            [flag, tail @ ..] if flag == "--no-pager" => rest = tail,
            _ => break,
        }
    }
    let Some((name, options)) = rest.split_first() else { return false };
    if options.iter().take_while(|o| *o != "--").any(|o| REFUSED.iter().any(|r| o.starts_with(r))) {
        return false;
    }
    let before_paths = || options.iter().take_while(|o| *o != "--");
    if before_paths().any(|o| is_misread(name, o)) {
        return false;
    }
    match name.as_str() {
        "diff" => {
            work_tree || before_paths().any(|o| o.contains("..") && !o.contains('/')) || before_paths().filter(|o| is_commit(o)).count() > 1
        }
        "status" => work_tree,
        "branch" => options.iter().all(|o| matches!(o.as_str(), "-a" | "-r" | "-v" | "-vv" | "--show-current" | "--list" | "--all")),
        "worktree" | "stash" => options.first().is_some_and(|o| o == "list"),
        "remote" => options.iter().all(|o| o == "-v"),
        "tag" => options.first().is_some_and(|o| o == "-l" || o == "--list"),
        name => READS.contains(&name),
    }
}

/// Whether git would behave as usual with these variables: one of its own could point it at another repository or
/// change its output. @param env: the variables.
fn is_ordinary(env: &[(String, String)]) -> bool {
    let harmless =
        ["GIT_PAGER", "GIT_EDITOR", "GIT_SEQUENCE_EDITOR", "GIT_OPTIONAL_LOCKS", "GIT_TERMINAL_PROMPT", "GIT_ASKPASS", "GIT_LFS_PATH"];
    env.iter().all(|(name, _)| !name.to_ascii_uppercase().starts_with("GIT_") || harmless.iter().any(|h| name.eq_ignore_ascii_case(h)))
}

/// The bytes that ask a waiting process for a command; none if some text cannot be passed on as it is.
/// @param request: the command.
fn encode(request: &LaunchRequest) -> Option<Vec<u8>> {
    let mut body = format!("{}\0", request.args.len());
    let directory = request.working_dir.to_str()?;
    let variables = request.env.iter().map(|(name, value)| format!("{name}={value}"));
    for field in request.args.iter().cloned().chain([directory.to_owned()]).chain(variables) {
        if field.contains('\0') || rawbytes::lossy(&field) != field {
            return None;
        }
        body += &field;
        body.push('\0');
    }
    let length = u32::try_from(body.len()).ok()?;
    Some([&length.to_le_bytes(), body.as_bytes()].concat())
}

/// A command on its way to a waiting process.
pub(crate) struct Asked {
    child: Arc<Mutex<Child>>,
    body: Vec<u8>,
    out: OpenFile,
    err: OpenFile,
}

/// Ends the process when the command is given up.
pub(crate) struct Stop(Arc<Mutex<Child>>);

impl Drop for Stop {
    fn drop(&mut self) {
        let mut child = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if !matches!(child.try_wait(), Ok(Some(_))) {
            let _ = child.kill();
        }
        warm();
    }
}

/// Finds a waiting process for a command, if it is one that can be answered so. @param request: git and its arguments.
pub(crate) fn ask(request: &LaunchRequest) -> Option<(Asked, Stop)> {
    let ready = pool()?;
    if !request.program.file_name()?.eq_ignore_ascii_case("git.exe")
        || !only_reads(&request.args, ready.work_tree)
        || !is_ordinary(&request.env)
    {
        return None;
    }
    let body = encode(request)?;
    let out = request.open_files.try_fd(OpenFiles::STDOUT_FD)?.clone();
    let err = request.open_files.try_fd(OpenFiles::STDERR_FD)?.clone();
    let Some(child) = ready.take() else {
        note("none ready");
        warm();
        return None;
    };
    let child = Arc::new(Mutex::new(child));
    Some((Asked { child: child.clone(), body, out, err }, Stop(child)))
}

impl Asked {
    /// Waits for the answer and passes it on: the status then, or nothing if the real git must be asked.
    pub(crate) fn answer(mut self) -> Option<u8> {
        let (mut stdin, stdout, stderr) = {
            let mut child = self.child.lock().unwrap_or_else(PoisonError::into_inner);
            (child.stdin.take()?, child.stdout.take()?, child.stderr.take()?)
        };
        stdin.write_all(&self.body).ok()?;
        drop(stdin);
        let errors = std::thread::spawn(move || read(stderr));
        let output = read(stdout)?;
        let errors = errors.join().ok()??;
        let status = self.child.lock().unwrap_or_else(PoisonError::into_inner).wait().ok()?;
        if !is_an_answer(status.success(), &output) {
            note("git asked");
            return None;
        }
        note("answered");
        let _ = self.err.write_all(&errors);
        match self.out.write_all(&output).and_then(|()| self.out.flush()) {
            Ok(()) => Some(0),
            Err(_) => Some(BROKEN_PIPE_STATUS),
        }
    }
}

/// Whether to believe what came back. Nothing at all is not enough: Ferabido 0.1.2 says nothing, and succeeds, for
/// `diff <no such commit> <commit> -- <path>`. @param succeeded: whether the process did. @param output: what it wrote.
fn is_an_answer(succeeded: bool, output: &[u8]) -> bool {
    succeeded && !output.is_empty()
}

/// Everything a pipe holds, unless that is too much. @param pipe: the pipe.
fn read(pipe: impl Read) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    pipe.take(LARGEST + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= LARGEST).then_some(bytes)
}

#[cfg(test)]
mod tests {
    use super::{is_an_answer, is_ordinary, only_reads};

    fn args(line: &str) -> Vec<String> {
        line.split(' ').map(str::to_owned).collect()
    }

    #[test]
    fn commands_that_read_commits_are_answered() {
        for line in [
            "log --oneline -5",
            "-C C:/a log",
            "--no-pager show HEAD",
            "rev-parse HEAD",
            "diff HEAD~2 HEAD",
            "diff --stat abc1234 def5678 -- src/x",
            "diff main..topic",
            "branch -a",
            "worktree list",
            "stash list",
            "tag -l",
            "remote -v",
            "log -- --output",
        ] {
            assert!(only_reads(&args(line), false), "{line}");
        }
    }

    #[test]
    fn anything_else_goes_to_git() {
        for line in [
            "commit -m x",
            "status",
            "diff",
            "diff HEAD",
            "diff --cached",
            "diff ../x",
            "branch new",
            "branch -D x",
            "worktree add x",
            "stash",
            "stash pop",
            "tag v1",
            "tag",
            "remote add a b",
            "push",
            "-c a.b=c log",
            "--git-dir=x log",
            "log --output=x",
            "diff --no-index a b",
            "cat-file --batch",
            "rev-list --stdin",
            "grep -Ovi x",
            "show --ext-diff",
            "shortlog",
            "",
            "-C",
            "rev-parse ",
            "cat-file -p :/fix",
            "diff HEAD~2 -1 HEAD",
            "name-rev HEAD",
        ] {
            assert!(!only_reads(&args(line), false), "{line}");
        }
        assert!(only_reads(&args("status --short"), true) && only_reads(&args("diff"), true) && !only_reads(&args("add x"), true));
    }

    #[test]
    fn errors_and_silence_are_not_answers() {
        assert!(is_an_answer(true, b"x"));
        assert!(!is_an_answer(true, b"") && !is_an_answer(false, b"x") && !is_an_answer(false, b""));
    }

    #[test]
    fn variables_of_git_are_left_to_git() {
        let with = |name: &str| is_ordinary(&[("PATH".into(), "x".into()), (name.into(), "y".into())]);
        assert!(with("HOME") && with("GIT_PAGER") && with("git_editor"));
        assert!(!with("GIT_DIR") && !with("git_index_file") && !with("GIT_TRACE") && !with("GIT_CONFIG_COUNT"));
    }
}
