//! The bash engine: an embedded brush shell with bash built-ins and the
//! bundled GNU coreutils.

use brush_builtins::ShellBuilderExt;
use brush_core::builtins::{Builtin, Registration};
use brush_core::extensions::ShellExtensionsImpl;

use crate::bundled;

/// The shell type lajush runs commands in.
pub type Shell = brush_core::Shell<Extensions>;

/// brush's defaults, but programs start through [`crate::psub::Launcher`], so
/// they can read `<(…)` and `/dev/null`, and tasks start through
/// [`crate::spawner::ShellTaskSpawner`], so a busy-loop job cannot starve
/// the runtime's timers (D-2, #24).
pub type Extensions = ShellExtensionsImpl<LajushErrorFormatter, crate::psub::Launcher, crate::spawner::ShellTaskSpawner>;

/// brush's error formatting, except that a task error keeps its cause:
/// brush displays `TaskError` as just "task error", which would hide why
/// a task was rejected at the admission cap (D-2, #24) or why it
/// panicked. Other errors format exactly as brush's default does.
#[derive(Clone, Default)]
pub struct LajushErrorFormatter;

impl brush_core::extensions::ErrorFormatter for LajushErrorFormatter {
    fn format_error(&self, error: &brush_core::Error, _shell: &brush_core::Shell<impl brush_core::extensions::ShellExtensions>) -> String {
        if !matches!(error.kind(), brush_core::ErrorKind::TaskError(_)) {
            return format!("error: {error:#}\n");
        }
        // The chain is error -> kind ("task error" again) -> cause; skip
        // the kind so the cause follows the headline once.
        let mut message = format!("error: {error}");
        let mut source = std::error::Error::source(error).and_then(std::error::Error::source);
        while let Some(cause) = source {
            message.push_str(&format!(": {cause}"));
            source = cause.source();
        }
        message.push('\n');
        message
    }
}

/// Builds a shell with bash built-ins, the in-process `cat`, `cut`, `head`, `grep`,
/// `sort`, `ls`, `sed`, `tail`, `tr`, `uniq` and `wc` ([`crate::cat`], [`crate::cut`], [`crate::head`],
/// [`crate::grep`], [`crate::sort`], [`crate::ls`], [`crate::sed`], [`crate::tail`], [`crate::tr`], [`crate::uniq`],
/// [`crate::wc`]), `awk`, `find` and `timeout` ([`crate::awk`], [`crate::find`], [`crate::timeout`]) and the bundled coreutils
/// (except [`bundled::NATIVE_NAMES`]).
pub async fn new_shell() -> Result<Shell, brush_core::Error> {
    new_named_shell(None, Vec::new()).await
}

/// Like [`new_shell`], with tasks admitted by `spawner`: a worker passes
/// the spawner it also reads for background-work accounting, and every
/// shell cloned from the one built here shares its admission cap.
pub async fn new_shell_with_spawner(spawner: crate::spawner::ShellTaskSpawner) -> Result<Shell, brush_core::Error> {
    new_named_shell_with_spawner(None, Vec::new(), spawner).await
}

/// The MCP core's in-process shell template: tasks admitted by
/// `spawner`, programs started through `launcher` (which contains
/// them), and the worker's passed-stdin variable removed from the
/// shell's environment, as the worker removed it from its own before
/// any command could see it. The core process's environment itself is
/// left alone: other engines and the server still read it.
pub(crate) async fn new_core_shell(
    spawner: crate::spawner::ShellTaskSpawner,
    launcher: crate::psub::Launcher,
) -> Result<Shell, brush_core::Error> {
    let mut shell = build_shell(None, Vec::new(), spawner, launcher).await?;
    let _ = shell.env_mut().unset(crate::worker::STDIN_VAR);
    Ok(shell)
}

/// Like [`new_shell`], with a name and positional parameters.
/// @param name: `$0`, `bash` when not given; @param args: `$1` and on.
pub async fn new_named_shell(name: Option<String>, args: Vec<String>) -> Result<Shell, brush_core::Error> {
    new_named_shell_with_spawner(name, args, crate::spawner::ShellTaskSpawner::default()).await
}

/// The shell a process is there for: `exec` puts a program in the process's place, and the shell takes the signals the process is sent.
/// @param name: `$0`, `bash` when not given; @param args: `$1` and on; @param spawner: admits its tasks.
pub(crate) async fn new_process_shell(
    name: Option<String>,
    args: Vec<String>,
    spawner: crate::spawner::ShellTaskSpawner,
) -> Result<Shell, brush_core::Error> {
    let shell = build_shell(name, args, spawner, crate::psub::Launcher::whole_process()).await?;
    #[cfg(unix)]
    let shell = {
        let mut shell = shell;
        shell.traps_mut().ignore_for_good(crate::os_signals::ignored_at_start());
        shell
    };
    crate::os_signals::pass_on(shell.signals());
    Ok(shell)
}

/// Ends the process its shell was there for as the shell ended: by a signal where one ended it. @param shell: the shell, whose last trap has run.
pub(crate) fn end_as(shell: &Shell) {
    #[cfg(unix)]
    if let Some(signal) = shell.signals().ended_by().and_then(|signal| i32::try_from(signal).ok()) {
        let _ = std::io::Write::flush(&mut std::io::stdout());
        crate::os_signals::die_of(signal);
    }
    #[cfg(not(unix))]
    let _ = shell;
}

/// Like [`new_named_shell`], with tasks admitted by `spawner`.
pub async fn new_named_shell_with_spawner(
    name: Option<String>,
    args: Vec<String>,
    spawner: crate::spawner::ShellTaskSpawner,
) -> Result<Shell, brush_core::Error> {
    build_shell(name, args, spawner, crate::psub::Launcher::default()).await
}

/// A command that bash runs as a program.
fn program<B: Builtin<Extensions> + Send>() -> Registration<Extensions> {
    Registration::of::<crate::background::Program<B>>().program()
}

/// Builds a shell with every built-in command registered.
/// @param name: `$0`, `bash` when not given; @param args: `$1` and on; @param spawner: admits its tasks; @param launcher: starts its programs.
async fn build_shell(
    name: Option<String>,
    args: Vec<String>,
    spawner: crate::spawner::ShellTaskSpawner,
    launcher: crate::psub::Launcher,
) -> Result<Shell, brush_core::Error> {
    let mut shell = brush_core::Shell::builder_with_extensions::<Extensions>()
        .default_builtins(brush_builtins::BuiltinSet::BashMode)
        .shell_name(name.unwrap_or_else(|| "bash".to_owned()))
        .shell_args(args)
        .task_spawner(spawner)
        .process_launcher(launcher)
        .build()
        .await?;
    crate::startup_trace::mark("shell-brush-built");
    let builtins = shell.builtins_mut();
    crate::stop::watch(builtins);
    // In-process versions first: the shim loop only fills names still free.
    builtins.register_if_absent("basename", program::<crate::pathname::Basename>());
    builtins.register_if_absent("cat", program::<crate::cat::Cat>());
    builtins.register_if_absent("dirname", program::<crate::pathname::Dirname>());
    builtins.register_if_absent("cut", program::<crate::cut::Cut>());
    builtins.register_if_absent("head", program::<crate::head::Head>());
    builtins.register_if_absent("grep", program::<crate::grep::Grep>());
    builtins.register_if_absent("egrep", program::<crate::grep::Grep>());
    builtins.register_if_absent("fgrep", program::<crate::grep::Grep>());
    builtins.register_if_absent("sort", program::<crate::sort::Sort>());
    builtins.register_if_absent("ls", program::<crate::ls::Ls>());
    builtins.register_if_absent("sed", program::<crate::sed::Sed>());
    builtins.register_if_absent("seq", program::<crate::seq::Seq>());
    builtins.register_if_absent("tail", program::<crate::tail::Tail>());
    builtins.register_if_absent("tr", program::<crate::tr::Tr>());
    builtins.register_if_absent("uniq", program::<crate::uniq::Uniq>());
    builtins.register_if_absent("wc", program::<crate::wc::Wc>());
    builtins.register_if_absent("find", program::<crate::find::Find>());
    builtins.register_if_absent("timeout", program::<crate::timeout::Timeout>());
    builtins.register_if_absent("touch", program::<crate::touch::Touch>());
    builtins.register_if_absent("awk", program::<crate::awk::Awk>());
    builtins.register_if_absent("rev", program::<crate::rev::Rev>());
    builtins.register_if_absent("strings", program::<crate::strings::Strings>());
    builtins.register_if_absent("cygpath", program::<crate::cygpath::Cygpath>());
    builtins.register_if_absent("xxd", program::<crate::xxd::Xxd>());
    builtins.register_if_absent("column", program::<crate::column::Column>());
    builtins.register_if_absent("file", program::<crate::file::File>());
    builtins.register_if_absent("stat", program::<crate::stat::StatCmd>());
    builtins.register_if_absent("cmp", program::<crate::cmp::Cmp>());
    builtins.register_if_absent("which", program::<crate::which::Which>());
    builtins.register_if_absent("xargs", program::<crate::xargs::Xargs>());
    builtins.register_if_absent("diff", program::<crate::diff::Diff>());
    builtins.register_if_absent("rg", program::<crate::rg::Rg>());
    #[cfg(windows)]
    builtins.register_if_absent("ps", program::<crate::ps::Ps>());
    builtins.register("disown", Registration::of::<crate::jobs::Disown>());
    builtins.register("jobs", Registration::of::<crate::jobs::Jobs>());
    builtins.register("kill", Registration::of::<crate::kill::Kill>());
    builtins.register("logout", Registration::of::<crate::jobs::Logout>());
    builtins.register("suspend", Registration::of::<crate::jobs::Suspend>());
    builtins.register("wait", Registration::of::<crate::jobs::Wait>());
    builtins.register("fg", Registration::of::<crate::jobs::Fg>());
    builtins.register("bg", Registration::of::<crate::jobs::Bg>());
    #[cfg(windows)]
    builtins.register_if_absent("pgrep", program::<crate::pgrep::Pgrep>());
    #[cfg(windows)]
    builtins.register_if_absent("pkill", program::<crate::pgrep::Pkill>());
    #[cfg(windows)]
    builtins.register_if_absent("killall", program::<crate::pgrep::Killall>());
    builtins.register_if_absent("patch", program::<crate::patch::Patch>());
    builtins.register_if_absent("unzip", program::<crate::unzip::Unzip>());
    builtins.register_if_absent("jq", program::<crate::jq::Jq>());
    builtins.register_if_absent("yq", program::<crate::jq::Yq>());
    builtins.register_if_absent("zip", program::<crate::zip::Zip>());
    builtins.register_if_absent("fd", program::<crate::fd::Fd>());
    builtins.register_if_absent("gzip", program::<crate::gzip::Gzip>());
    builtins.register_if_absent("tree", program::<crate::tree::Tree>());
    #[cfg(windows)]
    builtins.register_if_absent("chmod", program::<crate::chmod::Chmod>());
    #[cfg(windows)]
    builtins.register_if_absent("chown", program::<crate::chmod::Chown>());
    builtins.register_if_absent("gunzip", program::<crate::gzip::Gunzip>());
    builtins.register_if_absent("zcat", program::<crate::gzip::Zcat>());
    builtins.register_if_absent("xz", program::<crate::gzip::Xz>());
    builtins.register_if_absent("unxz", program::<crate::gzip::Unxz>());
    builtins.register_if_absent("xzcat", program::<crate::gzip::Xzcat>());
    builtins.register_if_absent("bzip2", program::<crate::gzip::Bzip2>());
    builtins.register_if_absent("bunzip2", program::<crate::gzip::Bunzip2>());
    builtins.register_if_absent("bzcat", program::<crate::gzip::Bzcat>());
    builtins.register_if_absent("tar", program::<crate::tar::Tar>());
    builtins.register_if_absent("iconv", program::<crate::iconv::Iconv>());
    builtins.register_if_absent("dos2unix", program::<crate::dos2unix::Dos2unix>());
    builtins.register_if_absent("unix2dos", program::<crate::dos2unix::Unix2dos>());
    for &name in crate::bash_cli::SHELL_NAMES {
        builtins.register_if_absent(name, program::<crate::bundled::Shim>());
    }
    builtins.register_if_absent("fetch", program::<crate::fetch::Fetch>());
    builtins.register_if_absent("peek", program::<crate::peek::Peek>());
    builtins.register_if_absent("websearch", program::<crate::websearch::Websearch>());
    for name in bundled::shim_names(|name| builtins.get(name).is_some()) {
        builtins.register(*name, program::<bundled::Shim>());
    }
    crate::startup_trace::mark("shell-registered");
    Ok(shell)
}

/// Runs a command in this process as `bash -c` does and returns its status: no timeout, no cleanup of leftovers, and it can end the process ([`crate::session`] contains one).
/// @param command: the command line; unquoted Windows paths are kept as written (see [`crate::winpath`]).
pub fn run(command: &str) -> u8 {
    let cap = match crate::config::Config::max_shell_tasks_from_env() {
        Ok(cap) => cap,
        Err(e) => {
            eprintln!("lajush: {e}");
            return 2;
        }
    };
    let runtime =
        match tokio::runtime::Builder::new_multi_thread().enable_all().max_blocking_threads(crate::config::MAX_BLOCKING_THREADS).build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("lajush: cannot start runtime: {e}");
                return 1;
            }
        };
    let code = runtime.block_on(async {
        let mut shell = match new_process_shell(None, Vec::new(), crate::spawner::ShellTaskSpawner::new(cap)).await {
            Ok(s) => s,
            Err(e) => {
                eprintln!("lajush: cannot create shell: {e}");
                return 1;
            }
        };
        let command = crate::winpath::normalize(command);
        let result = shell.run_dash_c_command(command.as_ref()).await;
        end_as(&shell);
        match result {
            Ok(result) => result.exit_code.into(),
            Err(e) => {
                eprintln!("lajush: {e}");
                2
            }
        }
    });
    crate::spawner::leave_runtime(runtime);
    code
}
