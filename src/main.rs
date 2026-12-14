//! `lajush` command-line entry point.

use std::ffi::OsString;
use std::process::ExitCode;

const USAGE: &str = "usage: lajush --version
       lajush hook <client>
       lajush install [--dry-run] [client...]
       lajush mcp [--http 127.0.0.1:<port>]    (lajush mcp --help)
       lajush run [option]... <command>        (lajush run --help)
       lajush run_batch [option]... <command>... (lajush run_batch --help)
       lajush uninstall [--dry-run] [client...]
       lajush update [--rollback]
       lajush usage <transcript.jsonl>...      (lajush usage --help)";

fn main() -> ExitCode {
    lajush::startup_trace::mark("main");
    let mut argv = std::env::args_os();
    let argv0 = argv.next().unwrap_or_default();
    let args: Vec<OsString> = argv.collect();
    // The versioned install's launcher: a process started from the launcher
    // or a stale versioned binary runs the version the pointer names
    // instead, so every new process is current. A shell's name is passed
    // on as the first argument, so the current version still runs as it.
    let shell = lajush::bash_cli::shell_name(std::path::Path::new(&argv0));
    let first = args.first().and_then(|a| a.to_str());
    // The relay and the rollback own the install layout, so they run in
    // the binary the user invoked — the newest code — instead of the
    // version the pointer names: a pointer naming an older release
    // would exec this process into that release, whose relay has no
    // versioned logic at all (so pointer moves are never seen and the
    // relay stays silent), and whose `update` takes no `--rollback`
    // (so the rollback fails with a usage error). Every other command
    // still runs as the version the pointer names.
    let supervisor = first == Some("mcp") || (first == Some("update") && args.len() == 2 && args[1].to_str() == Some("--rollback"));
    if !supervisor && let Some(code) = lajush::layout::shim(&args, shell) {
        // The child's whole status: on Windows it may be over 255,
        // which `ExitCode` (a `u8`) cannot carry.
        std::process::exit(code);
    }
    lajush::startup_trace::mark("shim-done");
    // Copied as bash.exe: bash's command line, for tools that run Git Bash.
    // Calls lajush makes to itself (a worker, a command under `timeout`) keep
    // their meaning whatever the binary is named.
    // A bundled command is run by starting this program again with its name
    // first (`bash.exe seq 2`; Windows has no separate argv[0]); bash would
    // only fail there, finding no script of that name.
    // `bash`/`sh` first: the `bash` built-in starts this program again so.
    // A bundled command does not start lajush again; anything else may.
    if !first.is_some_and(lajush::bundled::is_bundled) {
        lajush::self_exe::remember();
    }
    let relaunched = |a: &str| lajush::bundled::is_bundled(a) || lajush::bash_cli::SHELL_NAMES.contains(&a);
    let internal =
        first.is_some_and(|a| matches!(a, "worker" | "core" | "timeout-run") || (relaunched(a) && !std::path::Path::new(a).exists()));
    if !internal && lajush::bash_cli::invoked_as_bash(std::path::Path::new(&argv0)) {
        lajush::job::keep_std_handles_private();
        let name = std::path::Path::new(&argv0).file_stem().and_then(|s| s.to_str()).unwrap_or("bash").to_ascii_lowercase();
        return ExitCode::from(lajush::bash_cli::main(&name, &args));
    }
    // `bash`/`sh` run in a shell: lajush starts itself so (see
    // lajush::bash_cli::SHELL_NAMES).
    if let Some(name) = first.filter(|a| lajush::bash_cli::SHELL_NAMES.contains(a)) {
        lajush::job::keep_std_handles_private();
        return ExitCode::from(lajush::bash_cli::main(name, &args[1..]));
    }
    if let Some(code) = lajush::bundled::dispatch(&args) {
        // Internal busybox-style call (`lajush <bundled name> <args>`). Bundled
        // commands report full i32 codes; exit directly to keep them.
        std::process::exit(code);
    }
    let Some(args) = args.iter().map(|a| a.to_str()).collect::<Option<Vec<&str>>>() else {
        eprintln!("lajush: arguments must be valid Unicode\n{USAGE}");
        return ExitCode::from(2);
    };
    if !args.first().is_some_and(|a| lajush::SUBCOMMANDS.contains(a)) {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    }
    match args.as_slice() {
        ["--version"] => ExitCode::from(lajush::cli::print_stdout_line("lajush", &lajush::stamp::version_line())),
        ["--help"] => ExitCode::from(lajush::cli::print_stdout_line("lajush", USAGE)),
        ["run", rest @ ..] => {
            lajush::job::keep_std_handles_private();
            lajush::startup_trace::mark("run-dispatch");
            ExitCode::from(lajush::cli::run(rest))
        }
        ["run_batch", rest @ ..] => {
            lajush::job::keep_std_handles_private();
            ExitCode::from(lajush::cli::run_batch(rest))
        }
        ["mcp"] => {
            if let Some(code) = lajush::update::at_server_start(&args) {
                std::process::exit(code);
            }
            std::process::exit(lajush::mcp::main())
        }
        ["mcp", "--help"] => ExitCode::from(lajush::cli::print_stdout_line("lajush", lajush::mcp::MCP_HELP)),
        ["mcp", "--http", address] => {
            // The server-start update step runs for HTTP too (#25),
            // with the whole argv, so a staged update re-executes
            // this server on the same address instead of serving the
            // version it started from until restarted.
            if let Some(code) = lajush::update::at_server_start(&args) {
                std::process::exit(code);
            }
            std::process::exit(lajush::mcp::http_main(address))
        }
        ["hook", rest @ ..] => ExitCode::from(lajush::hook::main(rest)),
        ["install", rest @ ..] => ExitCode::from(lajush::install::main(lajush::install::Action::Install, rest)),
        ["uninstall", rest @ ..] => ExitCode::from(lajush::install::main(lajush::install::Action::Uninstall, rest)),
        ["update", rest @ ..] => ExitCode::from(lajush::update::update_now(rest)),
        ["usage", rest @ ..] => ExitCode::from(lajush::usage::main(rest)),
        ["worker"] => {
            // The gap from "main" to here is the worker process's own
            // entry cost (shim, remember, dispatch) before worker init.
            lajush::startup_trace::mark("worker-dispatch");
            ExitCode::from(lajush::worker::main())
        }
        // Internal: the core of its own `lajush mcp` relays to (LAJUSH_RELAY, on by default).
        // Relays of earlier releases start later ones this way: keep its meaning.
        ["core"] => std::process::exit(lajush::mcp::relayed()),
        // Internal: the core `lajush mcp` relays to with LAJUSH_SHARED=on.
        ["core", name] => ExitCode::from(lajush::mcp::core_main(name)),
        // Internal: a command `timeout` runs (see lajush::timeout).
        [lajush::timeout::SUBCOMMAND, job, command] => ExitCode::from(lajush::timeout::run_in_job(job, command)),
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}
