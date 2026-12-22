//! The bash engine: an embedded brush shell with bash built-ins and the
//! bundled GNU coreutils.

use brush_builtins::ShellBuilderExt;
use brush_core::builtins::Registration;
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

/// Like [`new_named_shell`], with tasks admitted by `spawner`.
pub async fn new_named_shell_with_spawner(
    name: Option<String>,
    args: Vec<String>,
    spawner: crate::spawner::ShellTaskSpawner,
) -> Result<Shell, brush_core::Error> {
    build_shell(name, args, spawner, crate::psub::Launcher::default()).await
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
    builtins.register_if_absent("basename", Registration::of::<crate::pathname::Basename>());
    builtins.register_if_absent("cat", Registration::of::<crate::cat::Cat>());
    builtins.register_if_absent("dirname", Registration::of::<crate::pathname::Dirname>());
    builtins.register_if_absent("cut", Registration::of::<crate::cut::Cut>());
    builtins.register_if_absent("head", Registration::of::<crate::head::Head>());
    builtins.register_if_absent("grep", Registration::of::<crate::grep::Grep>());
    builtins.register_if_absent("egrep", Registration::of::<crate::grep::Grep>());
    builtins.register_if_absent("fgrep", Registration::of::<crate::grep::Grep>());
    builtins.register_if_absent("sort", Registration::of::<crate::sort::Sort>());
    builtins.register_if_absent("ls", Registration::of::<crate::ls::Ls>());
    builtins.register_if_absent("sed", Registration::of::<crate::sed::Sed>());
    builtins.register_if_absent("seq", Registration::of::<crate::seq::Seq>());
    builtins.register_if_absent("tail", Registration::of::<crate::tail::Tail>());
    builtins.register_if_absent("tr", Registration::of::<crate::tr::Tr>());
    builtins.register_if_absent("uniq", Registration::of::<crate::uniq::Uniq>());
    builtins.register_if_absent("wc", Registration::of::<crate::wc::Wc>());
    builtins.register_if_absent("find", Registration::of::<crate::find::Find>());
    builtins.register_if_absent("timeout", Registration::of::<crate::timeout::Timeout>());
    builtins.register_if_absent("awk", Registration::of::<crate::awk::Awk>());
    builtins.register_if_absent("rev", Registration::of::<crate::rev::Rev>());
    builtins.register_if_absent("strings", Registration::of::<crate::strings::Strings>());
    builtins.register_if_absent("cygpath", Registration::of::<crate::cygpath::Cygpath>());
    builtins.register_if_absent("xxd", Registration::of::<crate::xxd::Xxd>());
    builtins.register_if_absent("column", Registration::of::<crate::column::Column>());
    builtins.register_if_absent("file", Registration::of::<crate::file::File>());
    builtins.register_if_absent("stat", Registration::of::<crate::stat::StatCmd>());
    builtins.register_if_absent("cmp", Registration::of::<crate::cmp::Cmp>());
    builtins.register_if_absent("which", Registration::of::<crate::which::Which>());
    builtins.register_if_absent("xargs", Registration::of::<crate::xargs::Xargs>());
    builtins.register_if_absent("diff", Registration::of::<crate::diff::Diff>());
    builtins.register_if_absent("rg", Registration::of::<crate::rg::Rg>());
    #[cfg(windows)]
    builtins.register_if_absent("ps", Registration::of::<crate::ps::Ps>());
    builtins.register("disown", Registration::of::<crate::jobs::Disown>());
    builtins.register("jobs", Registration::of::<crate::jobs::Jobs>());
    builtins.register("kill", Registration::of::<crate::kill::Kill>());
    builtins.register("logout", Registration::of::<crate::jobs::Logout>());
    builtins.register("suspend", Registration::of::<crate::jobs::Suspend>());
    builtins.register("wait", Registration::of::<crate::jobs::Wait>());
    #[cfg(windows)]
    builtins.register_if_absent("pgrep", Registration::of::<crate::pgrep::Pgrep>());
    #[cfg(windows)]
    builtins.register_if_absent("pkill", Registration::of::<crate::pgrep::Pkill>());
    #[cfg(windows)]
    builtins.register_if_absent("killall", Registration::of::<crate::pgrep::Killall>());
    builtins.register_if_absent("patch", Registration::of::<crate::patch::Patch>());
    builtins.register_if_absent("unzip", Registration::of::<crate::unzip::Unzip>());
    builtins.register_if_absent("jq", Registration::of::<crate::jq::Jq>());
    builtins.register_if_absent("yq", Registration::of::<crate::jq::Yq>());
    builtins.register_if_absent("zip", Registration::of::<crate::zip::Zip>());
    builtins.register_if_absent("fd", Registration::of::<crate::fd::Fd>());
    builtins.register_if_absent("gzip", Registration::of::<crate::gzip::Gzip>());
    builtins.register_if_absent("tree", Registration::of::<crate::tree::Tree>());
    #[cfg(windows)]
    builtins.register_if_absent("chmod", Registration::of::<crate::chmod::Chmod>());
    #[cfg(windows)]
    builtins.register_if_absent("chown", Registration::of::<crate::chmod::Chown>());
    builtins.register_if_absent("gunzip", Registration::of::<crate::gzip::Gunzip>());
    builtins.register_if_absent("zcat", Registration::of::<crate::gzip::Zcat>());
    builtins.register_if_absent("xz", Registration::of::<crate::gzip::Xz>());
    builtins.register_if_absent("unxz", Registration::of::<crate::gzip::Unxz>());
    builtins.register_if_absent("xzcat", Registration::of::<crate::gzip::Xzcat>());
    builtins.register_if_absent("bzip2", Registration::of::<crate::gzip::Bzip2>());
    builtins.register_if_absent("bunzip2", Registration::of::<crate::gzip::Bunzip2>());
    builtins.register_if_absent("bzcat", Registration::of::<crate::gzip::Bzcat>());
    builtins.register_if_absent("tar", Registration::of::<crate::tar::Tar>());
    builtins.register_if_absent("iconv", Registration::of::<crate::iconv::Iconv>());
    builtins.register_if_absent("dos2unix", Registration::of::<crate::dos2unix::Dos2unix>());
    builtins.register_if_absent("unix2dos", Registration::of::<crate::dos2unix::Unix2dos>());
    for &name in crate::bash_cli::SHELL_NAMES {
        builtins.register_if_absent(name, Registration::of::<crate::bundled::Shim>());
    }
    builtins.register_if_absent("fetch", Registration::of::<crate::fetch::Fetch>());
    builtins.register_if_absent("peek", Registration::of::<crate::peek::Peek>());
    builtins.register_if_absent("websearch", Registration::of::<crate::websearch::Websearch>());
    for name in bundled::shim_names(|name| builtins.get(name).is_some()) {
        builtins.register(*name, Registration::of::<bundled::Shim>());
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
        let mut shell = match new_shell_with_spawner(crate::spawner::ShellTaskSpawner::new(cap)).await {
            Ok(s) => s,
            Err(e) => {
                eprintln!("lajush: cannot create shell: {e}");
                return 1;
            }
        };
        let command = crate::winpath::normalize(command);
        match shell.run_dash_c_command(command.as_ref()).await {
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
