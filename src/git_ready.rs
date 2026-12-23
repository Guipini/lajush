//! Answers git commands that only read from processes that are already running and wait for their command.
//! `LAJUSH_GIT_READY` names the program, a Ferabido with `--wait-for-command`; without it, nothing here is used.
//! An answer counts only if it succeeded: anything else is asked of the real git, which has printed nothing yet.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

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

/// Beginnings of options that make Ferabido 0.1.2 print a patch git would not: other compressed bytes, other lines around
/// a function, or no word of a binary file of which only the spacing is said to matter.
const OTHER_PATCH: [&str; 9] = [
    "--binary",
    "-w",
    "-b",
    "--ignore-all-space",
    "--ignore-space",
    "--ignore-blank-lines",
    "--ignore-cr-at-eol",
    "-W",
    "--function-context",
];

/// Options of `status` whose answers were git's own in every repository of the comparison (git_worktree_test.py).
const STATUS_OPTIONS: [&str; 22] = [
    "-s",
    "--short",
    "-b",
    "--branch",
    "-sb",
    "-bs",
    "--long",
    "--porcelain",
    "--porcelain=v1",
    "--porcelain=v2",
    "-z",
    "-u",
    "-uno",
    "-unormal",
    "-uall",
    "--untracked-files=no",
    "--untracked-files=all",
    "--ignored",
    "--ignored=matching",
    "--show-stash",
    "--no-ahead-behind",
    "--no-renames",
];

/// The same for a `diff` of the work tree or the index.
const DIFF_OPTIONS: [&str; 21] = [
    "--stat",
    "--name-only",
    "--name-status",
    "--numstat",
    "--shortstat",
    "--summary",
    "--compact-summary",
    "--cached",
    "--staged",
    "--no-renames",
    "-M",
    "-z",
    "--full-index",
    "--word-diff",
    "--patience",
    "--histogram",
    "--minimal",
    "--color",
    "--no-color",
    "--no-ext-diff",
    "-p",
];

/// The processes that wait, and how to start more.
struct Ready {
    program: PathBuf,
    /// Also commands that look at the work tree, which are fast only where starting a process is slow.
    work_tree: bool,
    count: usize,
    idle: Mutex<Idle>,
}

#[derive(Default)]
struct Idle {
    waiting: Vec<Child>,
    /// How many more are being started.
    starting: usize,
}

/// The pool the environment asks for, if any.
fn pool() -> Option<&'static Ready> {
    static POOL: OnceLock<Option<Ready>> = OnceLock::new();
    let from_environment = || {
        let program = PathBuf::from(std::env::var_os("LAJUSH_GIT_READY")?);
        let count = std::env::var("LAJUSH_GIT_READY_COUNT").ok().and_then(|n| n.parse().ok()).unwrap_or(4);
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

    fn lock(&self) -> MutexGuard<'_, Idle> {
        self.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts as many as are missing, side by side: where one start is slow, several one after the other are not ready in time.
    fn fill(&'static self) {
        let mut idle = self.lock();
        while idle.waiting.len() + idle.starting < self.count {
            idle.starting += 1;
            std::thread::spawn(|| {
                let child = self.start();
                let mut idle = self.lock();
                idle.starting -= 1;
                idle.waiting.extend(child);
            });
        }
    }

    /// One that waits, the longest first; the caller has another started once it has its answer, not while it waits for it.
    fn take(&self) -> Option<Child> {
        let mut idle = self.lock();
        (!idle.waiting.is_empty()).then(|| idle.waiting.remove(0))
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
        ready.fill();
    }
}

/// Whether an argument names a commit by its id or from `HEAD`. @param arg: the argument.
fn is_commit(arg: &str) -> bool {
    arg.strip_prefix("HEAD").is_some_and(|rest| rest.is_empty() || rest.starts_with(['~', '^', '@']))
        || ((7..=40).contains(&arg.len()) && arg.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Whether Ferabido 0.1.2 takes an argument that git refuses: an empty one, `:/text`, or a number of lines for `diff`.
/// @param name: the command. @param arg: the argument.
fn is_misread(name: &str, arg: &str) -> bool {
    let is_count = || arg.strip_prefix('-').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    arg.is_empty() || arg.starts_with(":/") || (name == "diff" && is_count())
}

/// The name of git's command and what follows it. @param args: git's arguments.
fn command(args: &[String]) -> Option<(&String, &[String])> {
    let mut rest = args;
    loop {
        match rest {
            [flag, _, tail @ ..] if flag == "-C" => rest = tail,
            [flag, tail @ ..] if flag == "--no-pager" => rest = tail,
            _ => return rest.split_first(),
        }
    }
}

/// Whether a command that may be answered says nothing when all is well: `status` or `diff` of a clean work tree. With
/// the name of a commit or a path it could be that Ferabido did not find it, unless the name is `HEAD` or follows `--`.
/// @param args: git's arguments.
fn silence_is_usual(args: &[String]) -> bool {
    let Some((name, options)) = command(args) else { return false };
    let mut names = options.iter().take_while(|o| *o != "--").filter(|o| !o.starts_with('-'));
    match name.as_str() {
        "status" => names.next().is_none(),
        // Without a commit yet, a path after `HEAD` hides that there is no `HEAD`.
        "diff" => names.next().is_none_or(|n| n == "HEAD" && !options.iter().any(|o| o == "--")) && names.next().is_none(),
        _ => false,
    }
}

/// Whether an argument of `status`, or of a `diff` that is not between commits, is a name or an option that was compared
/// with git. An option not listed is git's to answer. @param name: the command. @param arg: the argument.
fn is_compared(name: &str, arg: &str) -> bool {
    let number = |start: &str, least: u16| arg.strip_prefix(start).and_then(|n| n.parse().ok()).is_some_and(|n: u16| n >= least);
    match name {
        _ if !arg.starts_with('-') => true,
        // Fewer lines around a change than usual come out wrong for a file in conflict.
        "status" => STATUS_OPTIONS.contains(&arg) || number("--find-renames=", 1),
        _ => DIFF_OPTIONS.contains(&arg) || number("--stat=", 1) || number("-U", 3) || number("--unified=", 3),
    }
}

/// Whether a command line only reads what commits hold, or with `work_tree` the work tree too.
/// @param args: git's arguments. @param work_tree: whether those may be answered.
fn only_reads(args: &[String], work_tree: bool) -> bool {
    let Some((name, options)) = command(args) else { return false };
    if options.iter().take_while(|o| *o != "--").any(|o| REFUSED.iter().any(|r| o.starts_with(r))) {
        return false;
    }
    let before_paths = || options.iter().take_while(|o| *o != "--");
    if before_paths().any(|o| is_misread(name, o)) {
        return false;
    }
    let is_patch = matches!(name.as_str(), "diff" | "show" | "log" | "diff-tree");
    if is_patch && before_paths().any(|o| OTHER_PATCH.iter().any(|p| o.starts_with(p))) {
        return false;
    }
    // Before `--` git takes only commits, and refuses a path there that Ferabido takes for one.
    let named = |o: &&String| !o.starts_with('-') && !o.contains("..") && !is_commit(o);
    if matches!(name.as_str(), "diff" | "diff-tree") && options.iter().any(|o| o == "--") && before_paths().any(|o| named(&o)) {
        return false;
    }
    let compared = || work_tree && before_paths().all(|o| is_compared(name, o));
    match name.as_str() {
        "diff" => {
            compared()
                || before_paths().any(|o| o.contains("..") && !o.contains('/'))
                || before_paths().filter(|o| is_commit(o)).count() > 1
        }
        // A path that is not there gets another answer in the middle of a merge.
        "status" => compared() && options.iter().all(|o| o.starts_with('-') || o == "."),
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
    /// Whether an answer may be empty.
    silence: bool,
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
    Some((Asked { child: child.clone(), body, silence: silence_is_usual(&request.args), out, err }, Stop(child)))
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
        if !is_an_answer(status.success(), &output, self.silence) {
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

/// Whether to believe what came back. Nothing at all is often not enough: Ferabido 0.1.2 says nothing, and succeeds, for
/// `diff <no such commit> <commit> -- <path>`. @param succeeded: whether the process did. @param output: what it wrote.
/// @param silence: whether nothing is a usual answer.
fn is_an_answer(succeeded: bool, output: &[u8], silence: bool) -> bool {
    succeeded && (silence || !output.is_empty())
}

/// Everything a pipe holds, unless that is too much. @param pipe: the pipe.
fn read(pipe: impl Read) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    pipe.take(LARGEST + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= LARGEST).then_some(bytes)
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use super::Ready;
    use super::{is_an_answer, is_ordinary, only_reads, silence_is_usual};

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
    }

    #[test]
    fn the_work_tree_is_answered_only_for_options_that_were_compared() {
        for line in [
            "status",
            "status --short",
            "status -sb",
            "status --porcelain=v2 --branch",
            "status -s -- .",
            "diff",
            "diff HEAD --stat",
            "diff --cached --name-only",
            "diff --staged",
            "diff --stat=60 HEAD",
            "diff -U10",
            "diff -U3",
            "diff a/b",
            "diff -- -R",
            "diff HEAD -- a.txt",
            "diff HEAD~1 HEAD -- a.txt",
            "diff HEAD^ -- a.txt",
        ] {
            assert!(only_reads(&args(line), true), "{line}");
        }
        for line in [
            "add x",
            "status -v",
            "status a.txt",
            "status -s -- a.txt",
            "status -sv",
            "status --column",
            "diff -U0",
            "diff --unified=00",
            "diff -U2",
            "diff --unified=1",
            "diff -U",
            "diff -R",
            "diff --raw",
            "diff --check",
            "diff -C HEAD",
            "diff --diff-filter=U --name-only",
            "diff --anything-new",
            "diff -",
            "diff a.txt --",
            "diff HEAD a.txt -- b",
            "diff HEAD~2 HEAD a.txt --",
            "diff-tree HEAD a.txt --",
            "diff HEADER.txt --",
        ] {
            assert!(!only_reads(&args(line), true), "{line}");
        }
    }

    #[test]
    fn patches_that_leave_out_spacing_or_hold_binary_data_go_to_git() {
        for line in [
            "diff -w HEAD~2 HEAD",
            "show -b",
            "log -p --ignore-all-space",
            "diff --binary a..b",
            "show --ignore-cr-at-eol",
            "log --binary -1",
        ] {
            assert!(!only_reads(&args(line), true), "{line}");
        }
        assert!(only_reads(&args("grep -w x"), false) && only_reads(&args("log --ignore-missing -1"), false));
    }

    #[cfg(windows)]
    #[test]
    fn filling_again_while_it_fills_starts_no_more_than_asked() {
        let program = std::path::PathBuf::from(std::env::var_os("ComSpec").expect("a command interpreter"));
        let ready: &'static Ready = Box::leak(Box::new(Ready { program, work_tree: false, count: 3, idle: std::sync::Mutex::default() }));
        for _ in 0..4 {
            ready.fill();
        }
        let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while ready.lock().starting > 0 && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let mut idle = ready.lock();
        assert_eq!((idle.waiting.len(), idle.starting), (3, 0));
        for child in &mut idle.waiting {
            let _ = child.kill();
        }
    }

    #[test]
    fn errors_are_not_answers_and_silence_only_where_it_is_usual() {
        for usual in [true, false] {
            assert!(is_an_answer(true, b"x", usual));
            assert!(!is_an_answer(false, b"x", usual) && !is_an_answer(false, b"", usual));
        }
        assert!(is_an_answer(true, b"", true) && !is_an_answer(true, b"", false));
    }

    #[test]
    fn silence_is_usual_for_a_clean_work_tree_and_nothing_else() {
        for line in [
            "status -s",
            "diff",
            "-C C:/a diff --stat",
            "diff HEAD",
            "diff --cached --name-only",
            "diff --stat -- src/x",
            "--no-pager diff",
        ] {
            assert!(silence_is_usual(&args(line)), "{line}");
        }
        for line in [
            "diff nosuch",
            "diff HEAD~1",
            "diff HEAD HEAD",
            "diff a..b",
            "diff a b -- x",
            "diff HEAD -- x",
            "log -1",
            "stash list",
            "status x",
            "",
        ] {
            assert!(!silence_is_usual(&args(line)), "{line}");
        }
    }

    #[test]
    fn variables_of_git_are_left_to_git() {
        let with = |name: &str| is_ordinary(&[("PATH".into(), "x".into()), (name.into(), "y".into())]);
        assert!(with("HOME") && with("GIT_PAGER") && with("git_editor"));
        assert!(!with("GIT_DIR") && !with("git_index_file") && !with("GIT_TRACE") && !with("GIT_CONFIG_COUNT"));
    }
}
