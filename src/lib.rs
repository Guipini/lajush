//! lajush: a fast native command runner and MCP server for AI agents, on
//! Windows and Linux.

pub mod awk;
pub(crate) mod background;
pub(crate) mod backtrack;
pub mod bash_cli;
pub mod builtin_io;
pub mod bundled;
pub mod cache;
pub mod cat;
pub(crate) mod cfmt;
#[cfg(windows)]
pub mod chmod;
pub mod cli;
pub mod cmp;
pub mod column;
pub mod config;
pub(crate) mod core_shell;
pub(crate) mod count;
pub mod cut;
pub mod cygpath;
pub mod diff;
pub mod dos2unix;
pub mod engine;
pub(crate) mod exec_core;
pub mod fd;
pub mod fetch;
pub mod file;
pub mod find;
pub(crate) mod fnmatch;
pub(crate) mod fold;
mod foreground;
pub mod frame;
pub(crate) mod getopt;
#[cfg(windows)]
pub(crate) mod git_direct;
#[cfg(windows)]
pub(crate) mod git_ready;
pub(crate) mod gnu_regex;
pub mod grep;
pub(crate) mod group;
pub mod gzip;
pub mod head;
pub mod hook;
pub(crate) mod html;
pub mod iconv;
pub mod install;
#[cfg(windows)]
pub mod job;
#[cfg(unix)]
#[path = "job_unix.rs"]
pub mod job;
pub(crate) mod jobs;
pub mod jq;
pub mod jsonc;
pub mod kill;
pub(crate) mod launch;
pub mod layout;
pub(crate) mod ldouble;
pub mod ls;
pub mod mcp;
pub mod mdblock;
mod orphans;
#[cfg(unix)]
mod os_signals;
#[cfg(windows)]
#[path = "os_signals_windows.rs"]
mod os_signals;
pub mod outline;
pub mod output;
pub mod patch;
pub mod pathname;
pub(crate) mod pcre;
pub mod peek;
#[cfg(windows)]
pub mod pgrep;
#[cfg(windows)]
pub mod pipe;
#[cfg(unix)]
#[path = "pipe_unix.rs"]
pub mod pipe;
pub(crate) mod pipe_reader;
#[cfg(windows)]
pub(crate) mod places;
pub(crate) mod popen;
pub(crate) mod posix_match;
pub(crate) mod program;
pub mod proto;
#[cfg(windows)]
pub mod ps;
pub mod psub;
#[cfg(windows)]
pub(crate) mod python_ready;
pub mod relay;
pub mod rev;
pub mod rg;
pub mod same;
pub mod sed;
pub mod self_exe;
pub mod seq;
pub mod session;
pub mod single_process;
pub mod sort;
pub mod spawner;
pub mod stamp;
pub mod startup_trace;
pub mod stat;
mod stop;
pub mod strings;
pub(crate) mod system;
pub mod tail;
pub mod tar;
pub mod timeout;
pub mod toml_text;
pub(crate) mod tool;
pub mod touch;
pub mod tr;
pub mod tree;
pub mod uniq;
pub mod unzip;
pub mod update;
pub mod usage;
pub(crate) mod utf8;
mod walk;
pub mod wc;
pub mod websearch;
pub mod which;
pub mod winpath;
pub mod worker;
pub mod xargs;
pub mod xxd;
pub mod zip;

/// Every first argument the `lajush` CLI accepts as its own. A bundled command
/// name must never be one of these (checked by a test in [`bundled`]); the
/// CLI rejects any other first argument that is not a bundled name.
/// `worker` and `timeout-run` are internal: lajush starts itself with them.
pub const SUBCOMMANDS: &[&str] =
    &["--help", "--version", "core", "hook", "install", "mcp", "run", "run_batch", "timeout-run", "uninstall", "update", "usage", "worker"];
