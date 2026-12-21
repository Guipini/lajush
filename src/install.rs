//! `lajush install` and `lajush uninstall`: puts lajush's MCP server in the
//! user settings of each agent client on this computer, and [`RULE`] (use
//! lajush for shell commands) in the instructions it reads for every
//! project, where it has such a file; or takes them out.
//!
//! The server entry names the launcher (`<prefix>/bin/lajush[.exe]`), not
//! a versioned binary: the launcher is the path that stays current across
//! updates (see [`crate::layout`]). Installing from a single-file release
//! build moves it into the versioned layout first; uninstall only takes
//! the entries out again, and leaves the install itself on disk.
//!
//! Each client's file, and the fields its entry has, come from that client's
//! own documentation (the `doc` of each [`Client`]). A client counts as
//! installed here when one of its folders exists; lajush never makes a
//! client's folder, only the settings file (and folders) inside it.
//!
//! The files are edited in place ([`crate::jsonc`], [`crate::toml_text`],
//! [`crate::mdblock`]): only lajush's entry or rule changes, and uninstall gives back the bytes there were
//! before. Before it first changes a file that was already there, install
//! keeps a copy of it beside it (`<file>.lajush-backup`), never replaced
//! afterwards; uninstall deletes the copy once the file is that copy again.
//! A file is written whole to a new file that then takes its place, and not
//! at all if it changed while lajush was working on it (a running client may
//! write it too).

use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::{jsonc, mdblock, toml_text};

/// What to do.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Install,
    Uninstall,
}

/// How a client's settings file is written, and where lajush's entry is in it.
#[derive(Clone, Copy)]
enum Format {
    /// JSON (comments allowed): member `lajush` of the object at this path.
    Json(&'static [&'static str]),
    /// TOML: table `[mcp_servers.lajush]`.
    Toml,
    /// Markdown: [`RULE`] between the [`mdblock`] markers.
    Rule,
    /// JSON (comments allowed): the element of the array at this path (keys
    /// from the top object) that the function picks as lajush's. A file
    /// lajush makes starts as the text given last.
    Hook(&'static [&'static str], fn(&serde_json::Value) -> bool, &'static str),
    /// TOML: this text between the [`mdblock`] markers.
    TomlBlock(&'static str),
}

/// The name of lajush's entry in every client.
const NAME: &str = "lajush";

const TOML_TABLE: &[&str] = &["mcp_servers", NAME];

/// [`RULE`]'s text, naming the system lajush runs on.
macro_rules! rule {
    ($system:literal) => {
        concat!("## Shell commands go through lajush

When the lajush MCP server's tools are available to you, run shell commands with them, not with a built-in shell or terminal tool:

- `run` runs one bash command line (`command`, with optional `cwd` and `timeout_ms`) and replies with its output and exit status.
- `run_batch` runs several command lines (`commands`) side by side and replies with each one's output, in the order given.

Each call starts a fresh shell: `cd`, variables and functions do not carry over to the next call, so pass `cwd` (or join steps with `&&` in one command line). lajush runs bash syntax natively on ", $system, ", with grep, sed, awk, find and the coreutils built in.")
    };
}
/// The rule for agents put in the instructions file a client reads: what
/// the lajush tools are, and to use them for shell commands.
#[cfg(windows)]
pub const RULE: &str = rule!("Windows");
#[cfg(target_os = "linux")]
pub const RULE: &str = rule!("Linux");
#[cfg(all(unix, not(target_os = "linux")))]
pub const RULE: &str = rule!("Unix");

/// lajush's longest command timeout, in seconds. A client that ends a tool
/// call sooner by default is told this, so lajush's own timeout ends a call.
const CALL_LIMIT: u64 = crate::config::MAX_TIMEOUT.as_secs();

/// Where things are on this computer: the folders clients keep their
/// settings under, from the environment.
pub struct Places {
    profile: PathBuf,
    roaming: PathBuf,
    claude_config_dir: Option<PathBuf>,
    codex_home: Option<PathBuf>,
    grok_home: Option<PathBuf>,
    /// The first variable set that moves OMP's or Pi's folder, if any.
    pi_moved: Option<&'static str>,
    /// Whether XDG_CONFIG_HOME is set, which moves OpenCode's folder.
    xdg_config_home: bool,
    kilo: PathBuf,
    gemini: PathBuf,
    qwen: PathBuf,
    copilot: PathBuf,
    factory: PathBuf,
    kiro: PathBuf,
    kimi: PathBuf,
    qoder: PathBuf,
    cline: PathBuf,
    /// The settings file CLINE_MCP_SETTINGS_PATH names, else the one in CLINE_DATA_DIR or Cline's `data`.
    cline_settings: PathBuf,
    amp: PathBuf,
    zed: PathBuf,
}

impl Places {
    /// @param lookup: reads a variable. On Windows USERPROFILE and APPDATA must be set.
    /// On Unix HOME must be, and the folder APPDATA stands for is XDG_CONFIG_HOME, else `~/.config`.
    pub fn from_env(lookup: impl Fn(&str) -> Option<OsString>) -> Result<Self, String> {
        let get = |name: &str| lookup(name).filter(|v| !v.is_empty()).map(PathBuf::from);
        let need = |name: &str| get(name).ok_or_else(|| format!("{name} is not set, so the clients' folders cannot be found"));
        #[cfg(windows)]
        let (profile, roaming) = (need("USERPROFILE")?, need("APPDATA")?);
        #[cfg(unix)]
        let (profile, roaming) = {
            let home = need("HOME")?;
            let config = get("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
            (home, config)
        };
        // @param variable: the client's own variable for its folder. @param name: the folder in the home without it.
        let folder = |variable: &str, name: &str| get(variable).unwrap_or_else(|| profile.join(name));
        let config = folder("XDG_CONFIG_HOME", ".config");
        let cline = folder("CLINE_DIR", ".cline");
        let cline_data = get("CLINE_DATA_DIR").unwrap_or_else(|| cline.join("data"));
        Ok(Places {
            kilo: config.join("kilo"),
            gemini: get("GEMINI_CLI_HOME").unwrap_or_else(|| profile.clone()).join(".gemini"),
            qwen: from_home(&profile, folder("QWEN_HOME", ".qwen")),
            copilot: folder("COPILOT_HOME", ".copilot"),
            factory: profile.join(".factory"),
            kiro: profile.join(".kiro"),
            kimi: folder("KIMI_CODE_HOME", ".kimi-code"),
            qoder: folder("QODER_CONFIG_DIR", ".qoder"),
            cline_settings: get("CLINE_MCP_SETTINGS_PATH").unwrap_or_else(|| cline_data.join("settings").join("cline_mcp_settings.json")),
            cline,
            amp: config.join("amp"),
            zed: roaming.join(if cfg!(windows) { "Zed" } else { "zed" }),
            profile,
            roaming,
            claude_config_dir: get("CLAUDE_CONFIG_DIR"),
            codex_home: get("CODEX_HOME"),
            grok_home: get("GROK_HOME"),
            pi_moved: ["PI_CODING_AGENT_DIR", "PI_CONFIG_DIR"].into_iter().find(|&name| get(name).is_some()),
            xdg_config_home: get("XDG_CONFIG_HOME").is_some(),
        })
    }
}

/// @param profile: the home. @param dir: a folder Qwen Code's variable names, where a leading `~` is the home.
fn from_home(profile: &Path, dir: PathBuf) -> PathBuf {
    match dir.strip_prefix("~") {
        Ok(rest) => profile.join(rest),
        Err(_) => dir,
    }
}

/// Where one client keeps its settings.
struct Place {
    file: PathBuf,
    /// Folders (or files) any one of which shows the client is installed.
    marks: Vec<PathBuf>,
    /// Why lajush leaves this client alone, if it does.
    skip: Option<String>,
}

impl Place {
    fn new(file: PathBuf, marks: Vec<PathBuf>) -> Self {
        Place { file, marks, skip: None }
    }
}

/// Where a client reads the rule from.
struct Rules {
    file: PathBuf,
    /// The documentation that says the client reads that file.
    doc: &'static str,
    /// The client's folder, which must exist: lajush never makes it.
    home: PathBuf,
    /// Something the user should know about the rule there.
    note: Option<String>,
}

/// Finds where a client reads the rule from; an error says why it is left out.
type RulesAt = fn(&Places) -> Result<Rules, String>;

/// Finds the file a client reads its hooks from and the client's folder,
/// which must exist; an error says why the hook is left out.
type HookAt = fn(&Places) -> Result<(PathBuf, PathBuf), String>;

/// Makes a hook entry's fields from lajush's path (see [`Hook::entry`]).
type HookEntry = fn(&str) -> Option<Vec<(&'static str, String)>>;

/// The hook lajush puts in a client to deny its own shell tool, so the agent
/// uses lajush's tools (see [`crate::hook`]).
struct Hook {
    at: HookAt,
    /// Where the entry goes: an element of an array, told apart by the
    /// program it runs ([`Format::Hook`]), or a member named `lajush`.
    format: Format,
    /// The entry's fields, given lajush's path (for [`Format::Hook`], one:
    /// the element, as JSON text), or `None` if lajush cannot write one for
    /// that path.
    entry: HookEntry,
    /// Other clients documented to read the same file: each one installed
    /// must have lajush's server, or the hook would leave it no shell.
    readers: &'static [&'static str],
    /// The documentation for the client's hooks.
    doc: &'static str,
    /// Checks the file the client already has: an error says why the hook
    /// would not work there.
    fits: fn(&str) -> Result<(), String>,
    /// Something the user should know once the hook is in.
    note: Option<&'static str>,
    /// The client's own shell tools, each taken out of the agent's tool list so no call is spent on a denial.
    deny: &'static [DenyTool],
}

type Json = serde_json::Value;

/// A tool a client leaves out of its tool list.
struct DenyTool {
    tool: &'static str,
    /// The file that says so, if it is not the hook's.
    at: Option<HookAt>,
    /// Where it says so there: an item of a list, or a block.
    format: Format,
    doc: &'static str,
}

/// The program's file name uninstall knows a hook by: `lajush.exe` on
/// Windows, `lajush` on Unix.
const PROGRAM_NAME: &str = if cfg!(windows) { "lajush.exe" } else { "lajush" };

/// Whether `path` names a file called [`PROGRAM_NAME`] (on Windows in any
/// case), the name by which uninstall knows a hook as lajush's.
fn is_lajush_exe(path: &str) -> bool {
    Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| if cfg!(windows) { n.eq_ignore_ascii_case(PROGRAM_NAME) } else { n == PROGRAM_NAME })
}

/// Whether a hook command line runs `lajush hook`, from wherever lajush was.
fn line_is_ours(line: &str) -> bool {
    let mut words = line.split(' ');
    words.next().is_some_and(is_lajush_exe) && words.next() == Some("hook")
}

/// Whether `value` is a hook group (a matcher and its `hooks`) one of whose
/// command lines runs `lajush hook`.
fn group_runs_lajush(value: &serde_json::Value) -> bool {
    value["hooks"].as_array().is_some_and(|hooks| hooks.iter().any(|h| h["command"].as_str().is_some_and(line_is_ours)))
}

/// Whether `value` is a Cursor hook that runs `lajush hook`.
fn cursor_hook_is_ours(value: &serde_json::Value) -> bool {
    value["command"].as_str().is_some_and(line_is_ours)
}

/// Antigravity skips a named hook whose `enabled` is false; lajush leaves
/// such a `lajush` hook as the user set it, rather than call it in.
fn antigravity_hook_on(text: &str) -> Result<(), String> {
    match serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}')) {
        Ok(v) if v[NAME]["enabled"] == false => Err(format!("its `{NAME}` hook has \"enabled\": false; set it to true or take it out")),
        Ok(_) => Ok(()),
        Err(e) => Err(format!("it is not plain JSON ({e}), so lajush cannot tell whether its hook would be turned off")),
    }
}

/// ZCode runs user hooks only while `hooks.enabled` is true; lajush leaves
/// that switch to the user.
fn zcode_hooks_on(text: &str) -> Result<(), String> {
    match serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}')) {
        Ok(v) if v["hooks"]["enabled"] == true => Ok(()),
        Ok(_) => Err("ZCode's hooks are off (`hooks.enabled` is not true); turn them on in its settings, then install again".to_owned()),
        Err(e) => Err(format!("it is not plain JSON ({e}), so lajush cannot tell whether ZCode's hooks are on")),
    }
}

/// Cursor's documentation describes hook files of `"version": 1` only.
fn cursor_version_1(text: &str) -> Result<(), String> {
    match serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}')) {
        Ok(v) if v["version"] == 1 => Ok(()),
        Ok(_) => Err("its \"version\" is not 1, the one Cursor's documentation describes".to_owned()),
        Err(e) => Err(format!("it is not plain JSON ({e})")),
    }
}

/// @param value: a hook. @returns whether it is Copilot CLI's and runs `lajush hook`.
fn copilot_hook_is_ours(value: &serde_json::Value) -> bool {
    value["args"][0] == "hook" && value["exec"].as_str().is_some_and(is_lajush_exe)
}

/// @param value: a hook. @returns whether it is Kiro's and runs `lajush hook`.
fn kiro_hook_is_ours(value: &serde_json::Value) -> bool {
    value["action"]["command"].as_str().is_some_and(line_is_ours)
}

/// @param _text: the hook's file, which takes lajush's hook whatever it holds.
fn fits_any(_text: &str) -> Result<(), String> {
    Ok(())
}

/// @param text: the hook's file. @returns an error while a switch there, which lajush leaves to the user, turns every hook off.
fn hooks_not_disabled(text: &str) -> Result<(), String> {
    let off = if jsonc::is_literal(text, &["disableAllHooks"], "true")? {
        "`disableAllHooks` is true"
    } else if jsonc::is_literal(text, &["hooksConfig", "enabled"], "false")? {
        "`hooksConfig.enabled` is false"
    } else {
        return Ok(());
    };
    Err(format!("hooks are off ({off}); turn them on in its settings, then install again"))
}

/// Whether `value` is a hook group run with no shell (Claude Code's, or a
/// ZCode `process` hook) that runs `lajush hook`, from wherever lajush was.
fn claude_hook_is_ours(value: &serde_json::Value) -> bool {
    value["hooks"].as_array().is_some_and(|hooks| {
        hooks.iter().any(|h| h["args"].get(0).and_then(|a| a.as_str()) == Some("hook") && h["command"].as_str().is_some_and(is_lajush_exe))
    })
}

/// An agent client lajush can be put in.
struct Client {
    id: &'static str,
    /// The documentation the file and fields come from.
    doc: &'static str,
    format: Format,
    place: fn(&Places) -> Place,
    /// The fields lajush's entry has, given lajush's path: each a key and its
    /// value written for the file's format. Only these are lajush's; anything
    /// else in the entry (an `env`, say) is left as it is.
    fields: fn(&str) -> Vec<(&'static str, String)>,
    /// Where the client reads instructions for every project from, if
    /// anywhere lajush knows; an error says why the rule is left out.
    rules: Option<RulesAt>,
    /// Why lajush has no hook for this client: said on install, so the user
    /// knows the client's own shell stays on — or that there is no shell
    /// for a hook to deny. `lajush hook <client>` says the same instead of
    /// calling a client it knows unknown.
    no_hook: Option<&'static str>,
    /// The hook that denies the client's own shell tool, if lajush has one for it.
    hook: Option<Hook>,
}

fn rules_in(home: PathBuf, file: &str, doc: &'static str) -> Result<Rules, String> {
    Ok(Rules { file: home.join(file), doc, home, note: None })
}

fn json_string(s: &str) -> String {
    serde_json::Value::from(s).to_string()
}

fn json_fields(exe: &str) -> Vec<(&'static str, String)> {
    vec![("command", json_string(exe)), ("args", r#"["mcp"]"#.to_owned())]
}

fn json_stdio_fields(exe: &str) -> Vec<(&'static str, String)> {
    let mut fields = vec![("type", json_string("stdio"))];
    fields.extend(json_fields(exe));
    fields
}

fn toml_fields(exe: &str) -> Vec<(&'static str, String)> {
    vec![("command", toml_text::string(exe)), ("args", r#"["mcp"]"#.to_owned()), ("tool_timeout_sec", CALL_LIMIT.to_string())]
}

fn pi_skip(places: &Places, mut place: Place) -> Place {
    if let Some(name) = places.pi_moved {
        place.skip = Some(format!("{name} is set and may move its folder; add lajush to its mcp.json by hand"));
    }
    place
}

/// Zed's longest limit on one tool call, in seconds.
const ZED_LIMIT: u64 = 600;

/// The settings file `parts` in the client's folder `home`, which shows that it is installed.
macro_rules! place_at {
    ($home:ident $(/ $part:literal)+) => {{
        /// @param places: the folders.
        fn place(places: &Places) -> Place {
            Place::new(places.$home$(.join($part))+, vec![places.$home.clone()])
        }
        place
    }};
}

/// The rule's file `parts` in the client's folder `home`, and the page that says it is read.
macro_rules! rule_at {
    ($home:ident $(/ $part:literal)+, $doc:literal) => {{
        /// @param places: the folders.
        fn rules(places: &Places) -> Result<Rules, String> {
            Ok(Rules { file: places.$home$(.join($part))+, doc: $doc, home: places.$home.clone(), note: None })
        }
        rules
    }};
}

/// The hook's file `parts` in the client's folder `home`.
macro_rules! file_at {
    ($home:ident $(/ $part:literal)+) => {{
        /// @param places: the folders.
        fn file(places: &Places) -> Result<(PathBuf, PathBuf), String> {
            Ok((places.$home$(.join($part))+, places.$home.clone()))
        }
        file
    }};
}

/// The server entry with a client's own settings after the program and its arguments.
macro_rules! json_entry {
    ($($key:literal = $value:tt $(* $times:literal)?),+) => {{
        /// @param exe: this program's path.
        fn fields(exe: &str) -> Vec<(&'static str, String)> {
            let mut fields = json_fields(exe);
            $(fields.push(($key, serde_json::json!($value $(* $times)?).to_string()));)+
            fields
        }
        fields
    }};
}

/// A hook group for the tools `matcher` names that runs `lajush hook <client>` as a command line.
macro_rules! line_group {
    ($matcher:literal, $client:literal) => {{
        /// @param exe: this program's path.
        fn entry(exe: &str) -> Option<Vec<(&'static str, String)>> {
            let line = hook_command(exe, $client)?;
            let group = serde_json::json!({"matcher": $matcher, "hooks": [{"type": "command", "command": line}]});
            Some(vec![("item", group.to_string())])
        }
        entry
    }};
}

/// As [`line_group`], run with no shell, so this program's path may hold any character.
macro_rules! direct_group {
    ($matcher:literal, $client:literal) => {{
        /// @param exe: this program's path.
        fn entry(exe: &str) -> Option<Vec<(&'static str, String)>> {
            let hook = serde_json::json!({"type": "command", "command": exe, "args": ["hook", $client]});
            Some(vec![("item", serde_json::json!({"matcher": $matcher, "hooks": [hook]}).to_string())])
        }
        entry
    }};
}

/// A tool named in the list at `path`, which takes it out of the agent's tool list, and the page that says so.
macro_rules! denied {
    ($tool:literal in $path:expr, $doc:expr) => {{
        /// @param item: an item of the list.
        fn ours(item: &Json) -> bool {
            item == $tool
        }
        DenyTool { tool: $tool, at: None, format: Format::Hook(&$path, ours, "{\n}\n"), doc: $doc }
    }};
}

/// Gemini CLI's rule that takes its shell out of the tool list, above any the user may have at a lower priority.
const GEMINI_POLICY: &str = r#"[[rule]]
toolName = "run_shell_command"
decision = "deny"
priority = 999
denyMessage = "Shell commands go through the lajush MCP server here: use its `run` tool.""#;

/// Claude Code's own shell tools, denied whole.
const CLAUDE_DENY: &[DenyTool] = &[
    denied!("Bash" in ["permissions", "deny"], "https://code.claude.com/docs/en/permissions"),
    denied!("PowerShell" in ["permissions", "deny"], "https://code.claude.com/docs/en/permissions"),
];

/// @param exe: this program's path. @returns OpenCode's server entry, which Kilo Code reads too; `timeout` covers tool calls.
fn opencode_fields(exe: &str) -> Vec<(&'static str, String)> {
    let command = serde_json::json!([exe, "mcp"]).to_string();
    vec![("type", json_string("local")), ("command", command), ("enabled", "true".to_owned()), ("timeout", (CALL_LIMIT * 1000).to_string())]
}

/// @param exe: this program's path. @returns Copilot CLI's hook, run with no shell; `matcher` must match the whole tool name.
fn copilot_hook(exe: &str) -> Option<Vec<(&'static str, String)>> {
    let hook = serde_json::json!({"type": "command", "matcher": "bash|powershell", "exec": exe, "args": ["hook", "copilot-cli"]});
    Some(vec![("item", hook.to_string())])
}

/// @param exe: this program's path. @returns Kiro's hook, or `None` for a path a shell could read otherwise.
fn kiro_hook(exe: &str) -> Option<Vec<(&'static str, String)>> {
    let hook = serde_json::json!({
        "name": "Shell commands go through lajush",
        "trigger": "PreToolUse",
        "matcher": "^execute_(bash|pwsh)$",
        "action": {"type": "command", "command": hook_command(exe, "kiro")?},
    });
    Some(vec![("item", hook.to_string())])
}

/// @param places: the folders. @returns Kilo Code's settings file, left alone when both forms of it are there.
fn kilo_place(places: &Places) -> Place {
    let (json, jsonc) = (places.kilo.join("kilo.json"), places.kilo.join("kilo.jsonc"));
    let both = json.exists() && jsonc.exists();
    let mut place = Place::new(if json.exists() { json } else { jsonc }, vec![places.kilo.clone()]);
    place.skip = both.then(|| {
        let dir = places.kilo.display();
        format!("{dir} has both kilo.json and kilo.jsonc, and the documentation does not say which Kilo Code reads; add lajush by hand")
    });
    place
}

/// @param places: the folders. @returns where OpenCode reads the rule.
fn opencode_rules(places: &Places) -> Result<Rules, String> {
    rules_beside_claude_md(places, "OpenCode", opencode_dir(places), "https://opencode.ai/docs/rules")
}

/// @param places: the folders. @returns where Kilo Code reads the rule.
fn kilo_rules(places: &Places) -> Result<Rules, String> {
    rules_beside_claude_md(places, "Kilo Code", places.kilo.clone(), "https://kilo.ai/docs/customize/agents-md")
}

/// @param places: the folders. @returns Gemini CLI's settings file; its folder is no sign of it, as Antigravity keeps files there.
fn gemini_place(places: &Places) -> Place {
    let settings = places.gemini.join("settings.json");
    Place::new(settings.clone(), vec![settings, places.gemini.join("projects.json")])
}

/// @param places: the folders. @returns Cline's list of servers, which has a variable of its own.
fn cline_place(places: &Places) -> Place {
    Place::new(places.cline_settings.clone(), vec![places.cline.clone()])
}

/// @param places: the folders. @returns Amp's settings file: the one there, `settings.json` first.
fn amp_place(places: &Places) -> Place {
    let (json, jsonc) = (places.amp.join("settings.json"), places.amp.join("settings.jsonc"));
    Place::new(if !json.exists() && jsonc.exists() { jsonc } else { json }, vec![places.amp.clone()])
}

/// @param places: the folders. @param client: its name. @param home: its folder. @param doc: the page on its rules.
/// @returns `AGENTS.md` in `home`, for a client that reads `~/.claude/CLAUDE.md` only while it has none.
fn rules_beside_claude_md(places: &Places, client: &str, home: PathBuf, doc: &'static str) -> Result<Rules, String> {
    let claude_md = places.profile.join(".claude").join("CLAUDE.md");
    if !home.join("AGENTS.md").exists() && claude_md.exists() {
        return Err(format!("{client} reads {} while it has no AGENTS.md of its own, and making one would stop that", claude_md.display()));
    }
    rules_in(home, "AGENTS.md", doc)
}

/// Every client, in the order they are done.
const CLIENTS: &[Client] = &[
    Client {
        id: "claude-code",
        doc: "https://code.claude.com/docs/en/mcp",
        format: Format::Json(&["mcpServers"]),
        place: |p| match &p.claude_config_dir {
            Some(dir) => Place::new(dir.join(".claude.json"), vec![dir.clone()]),
            None => Place::new(p.profile.join(".claude.json"), vec![p.profile.join(".claude"), p.profile.join(".claude.json")]),
        },
        fields: json_stdio_fields,
        rules: Some(|p| match p.claude_config_dir {
            Some(_) => Err("CLAUDE_CONFIG_DIR is set, and the documentation does not say where user rules are then".to_owned()),
            None => {
                let home = p.profile.join(".claude");
                Ok(Rules { file: home.join("rules").join("lajush.md"), doc: "https://code.claude.com/docs/en/memory", home, note: None })
            }
        }),
        no_hook: None,
        hook: Some(Hook {
            at: |p| match p.claude_config_dir {
                Some(_) => Err("CLAUDE_CONFIG_DIR is set, and the clients that read Claude Code's hooks look in ~/.claude".to_owned()),
                None => {
                    let home = p.profile.join(".claude");
                    Ok((home.join("settings.json"), home))
                }
            },
            format: Format::Hook(&["hooks", "PreToolUse"], claude_hook_is_ours, "{\n}\n"),
            // Run with no shell, so any path will do.
            entry: |exe| {
                let group = serde_json::json!({"matcher": "Bash|PowerShell", "hooks": [{"type": "command", "command": exe, "args": ["hook", "claude-code"]}]});
                Some(vec![("item", group.to_string())])
            },
            readers: &["cursor", "devin", "grok"],
            doc: "https://code.claude.com/docs/en/hooks",
            fits: |_| Ok(()),
            note: None,
            deny: CLAUDE_DENY,
        }),
    },
    Client {
        id: "claude-desktop",
        doc: "https://modelcontextprotocol.io/docs/develop/connect-local-servers",
        format: Format::Json(&["mcpServers"]),
        place: |p| {
            let dir = p.roaming.join("Claude");
            Place::new(dir.join("claude_desktop_config.json"), vec![dir])
        },
        fields: json_fields,
        rules: None,
        no_hook: Some("Claude Desktop runs no shell, so there is no shell tool for a hook to deny"),
        hook: None,
    },
    Client {
        id: "cursor",
        doc: "https://cursor.com/docs/mcp",
        format: Format::Json(&["mcpServers"]),
        place: |p| {
            let dir = p.profile.join(".cursor");
            Place::new(dir.join("mcp.json"), vec![dir])
        },
        fields: json_stdio_fields,
        rules: None,
        no_hook: None,
        hook: Some(Hook {
            at: |p| {
                let home = p.profile.join(".cursor");
                Ok((home.join("hooks.json"), home))
            },
            format: Format::Hook(&["hooks", "beforeShellExecution"], cursor_hook_is_ours, "{\n  \"version\": 1\n}\n"),
            // Cursor runs a hook's command through PowerShell on Windows.
            entry: |exe| Some(vec![("item", serde_json::json!({"command": hook_command(exe, "cursor")?}).to_string())]),
            readers: &["grok"],
            doc: "https://cursor.com/docs/hooks",
            fits: cursor_version_1,
            note: None,
            deny: &[],
        }),
    },
    Client {
        id: "devin",
        doc: "https://docs.devin.ai/cli/extensibility/mcp/configuration",
        format: Format::Json(&["mcpServers"]),
        place: |p| {
            let dir = p.roaming.join("devin");
            Place::new(dir.join("mcp_config.json"), vec![dir])
        },
        fields: json_fields,
        rules: Some(|p| rules_in(p.roaming.join("devin"), "AGENTS.md", "https://docs.devin.ai/cli/extensibility/rules")),
        no_hook: None,
        hook: Some(Hook {
            at: |p| {
                let home = p.roaming.join("devin");
                Ok((home.join("config.json"), home))
            },
            format: Format::Hook(&["hooks", "PreToolUse"], group_runs_lajush, "{\n}\n"),
            // `matcher` is a regex on the tool name, `exec` for shell commands;
            // the page does not say which shell runs a hook command.
            entry: |exe| {
                let line = hook_command(exe, "devin")?;
                Some(vec![("item", serde_json::json!({"matcher": "^exec$", "hooks": [{"type": "command", "command": line}]}).to_string())])
            },
            readers: &[],
            doc: "https://docs.devin.ai/cli/extensibility/hooks/overview",
            fits: |_| Ok(()),
            note: None,
            deny: &[],
        }),
    },
    Client {
        id: "antigravity",
        doc: "https://antigravity.google/docs/mcp",
        format: Format::Json(&["mcpServers"]),
        place: |p| {
            let gemini = p.profile.join(".gemini");
            let marks = ["antigravity", "antigravity-cli", "antigravity-ide"].iter().map(|d| gemini.join(d)).collect();
            Place::new(gemini.join("config").join("mcp_config.json"), marks)
        },
        fields: |exe| {
            let mut fields = json_fields(exe);
            fields.push(("timeoutSeconds", CALL_LIMIT.to_string()));
            fields
        },
        rules: Some(|p| {
            let home = p.profile.join(".gemini");
            Ok(Rules { file: home.join("config").join("AGENTS.md"), doc: "https://antigravity.google/docs/rules", home, note: None })
        }),
        no_hook: None,
        hook: Some(Hook {
            at: |p| {
                let home = p.profile.join(".gemini");
                Ok((home.join("config").join("hooks.json"), home))
            },
            // The file maps hook names to their events: lajush's is the one named `lajush`.
            format: Format::Json(&[]),
            // `matcher` is a regex on the tool name, `run_command` for shell
            // commands; the page does not say which shell runs a hook command.
            entry: |exe| {
                let line = hook_command(exe, "antigravity")?;
                let groups = serde_json::json!([{"matcher": "^run_command$", "hooks": [{"type": "command", "command": line}]}]);
                Some(vec![("PreToolUse", groups.to_string())])
            },
            readers: &[],
            doc: "https://antigravity.google/docs/hooks",
            fits: antigravity_hook_on,
            note: None,
            deny: &[],
        }),
    },
    Client {
        id: "zcode",
        doc: "https://zcode.z.ai/en/docs/mcp-services",
        format: Format::Json(&["mcp", "servers"]),
        place: |p| {
            let dir = p.profile.join(".zcode");
            Place::new(dir.join("cli").join("config.json"), vec![dir])
        },
        fields: json_fields,
        rules: None,
        no_hook: None,
        hook: Some(Hook {
            at: |p| {
                let home = p.profile.join(".zcode");
                Ok((home.join("cli").join("config.json"), home))
            },
            format: Format::Hook(&["hooks", "events", "PreToolUse"], claude_hook_is_ours, "{\n}\n"),
            // A `process` hook runs with no shell, so any path will do.
            entry: |exe| {
                let group = serde_json::json!({"matcher": "Bash", "hooks": [{"type": "process", "command": exe, "args": ["hook", "zcode"], "enabled": true}]});
                Some(vec![("item", group.to_string())])
            },
            readers: &[],
            doc: "https://zcode.z.ai/en/docs/hooks",
            fits: zcode_hooks_on,
            note: Some(" (ZCode's documentation does not name its shell tool, so the matcher `Bash` is lajush's guess)"),
            deny: &[],
        }),
    },
    Client {
        id: "omp",
        doc: "https://github.com/can1357/oh-my-pi/blob/main/docs/mcp-config.md",
        format: Format::Json(&["mcpServers"]),
        place: |p| {
            let dir = p.profile.join(".omp");
            pi_skip(p, Place::new(dir.join("agent").join("mcp.json"), vec![dir]))
        },
        fields: |exe| {
            let mut fields = json_stdio_fields(exe);
            fields.push(("timeout", (CALL_LIMIT * 1000).to_string()));
            fields
        },
        rules: None,
        no_hook: Some("omp's hooks are TypeScript extension modules, and lajush writes none, so its own shell stays on"),
        hook: None,
    },
    Client {
        id: "pi",
        doc: "https://github.com/earendil-works/pi/blob/main/packages/coding-agent/docs/mcp.md",
        format: Format::Json(&["mcpServers"]),
        place: |p| {
            let dir = p.profile.join(".pi");
            pi_skip(p, Place::new(dir.join("agent").join("mcp.json"), vec![dir]))
        },
        fields: json_entry!("timeout" = CALL_LIMIT, "exposure" = "direct"),
        rules: None,
        no_hook: Some("Pi's hooks are TypeScript extensions, and lajush writes none, so its own shell stays on"),
        hook: None,
    },
    Client {
        id: "codex",
        doc: "https://developers.openai.com/codex/mcp",
        format: Format::Toml,
        place: |p| {
            let dir = p.codex_home.clone().unwrap_or_else(|| p.profile.join(".codex"));
            Place::new(dir.join("config.toml"), vec![dir])
        },
        fields: toml_fields,
        rules: Some(|p| {
            let home = p.codex_home.clone().unwrap_or_else(|| p.profile.join(".codex"));
            let over = home.join("AGENTS.override.md");
            let note = std::fs::metadata(&over)
                .is_ok_and(|m| m.len() > 0)
                .then(|| format!(" (note: Codex reads {} instead of AGENTS.md while it is there)", over.display()));
            Ok(Rules { file: home.join("AGENTS.md"), doc: "https://developers.openai.com/codex/guides/agents-md", home, note })
        }),
        no_hook: None,
        hook: Some(Hook {
            at: |p| {
                let home = p.codex_home.clone().unwrap_or_else(|| p.profile.join(".codex"));
                Ok((home.join("hooks.json"), home))
            },
            format: Format::Hook(&["hooks", "PreToolUse"], group_runs_lajush, "{\n}\n"),
            // `matcher` is a regex; `Bash` covers shell commands and unified
            // exec. The page does not say which shell runs a hook command.
            entry: |exe| {
                let line = hook_command(exe, "codex")?;
                Some(vec![("item", serde_json::json!({"matcher": "^Bash$", "hooks": [{"type": "command", "command": line}]}).to_string())])
            },
            readers: &[],
            doc: "https://developers.openai.com/codex/hooks",
            fits: |_| Ok(()),
            note: Some(" (Codex runs it once you trust it in /hooks)"),
            deny: &[],
        }),
    },
    Client {
        id: "grok",
        doc: "https://docs.x.ai/build/features/mcp-servers",
        format: Format::Toml,
        place: |p| {
            let dir = p.grok_home.clone().unwrap_or_else(|| p.profile.join(".grok"));
            Place::new(dir.join("config.toml"), vec![dir])
        },
        fields: toml_fields,
        rules: Some(|p| match p.grok_home {
            Some(_) => Err("GROK_HOME is set, and the documentation names only ~/.grok for global rules".to_owned()),
            None => rules_in(p.profile.join(".grok"), "AGENTS.md", "https://docs.x.ai/build/features/project-rules"),
        }),
        no_hook: None,
        hook: Some(Hook {
            at: |p| match p.grok_home {
                Some(_) => Err("GROK_HOME is set, and the documentation names only ~/.grok/hooks for personal hooks".to_owned()),
                None => {
                    let home = p.profile.join(".grok");
                    Ok((home.join("hooks").join("lajush.json"), home))
                }
            },
            format: Format::Hook(&["hooks", "PreToolUse"], group_runs_lajush, "{\n}\n"),
            // Grok maps the `Bash` matcher to its own shell tool; its page does
            // not say which shell runs a hook command on Windows.
            entry: |exe| {
                let line = hook_command(exe, "grok")?;
                Some(vec![("item", serde_json::json!({"matcher": "Bash", "hooks": [{"type": "command", "command": line}]}).to_string())])
            },
            readers: &[],
            doc: "https://docs.x.ai/build/features/hooks",
            fits: |_| Ok(()),
            note: None,
            deny: &[],
        }),
    },
    Client {
        id: "opencode",
        doc: "https://opencode.ai/docs/mcp-servers",
        // The V1 entry, which V2 reads too.
        format: Format::Json(&["mcp"]),
        place: |p| {
            let dir = opencode_dir(p);
            let (json, jsonc) = (dir.join("opencode.json"), dir.join("opencode.jsonc"));
            let both = json.exists() && jsonc.exists();
            let mut place = Place::new(if jsonc.exists() { jsonc } else { json }, vec![dir.clone()]);
            if p.xdg_config_home {
                place.skip = Some("XDG_CONFIG_HOME is set and may move its folder; add lajush by hand".to_owned());
            } else if both {
                place.skip = Some(format!(
                    "{} has both opencode.json and opencode.jsonc, and the documentation does not say which OpenCode reads; add lajush by hand",
                    dir.display()
                ));
            }
            place
        },
        fields: opencode_fields,
        rules: Some(opencode_rules),
        no_hook: Some(
            "OpenCode's hooks are plugins, and lajush writes none, so its own shell stays on; to turn it off, deny the shell in OpenCode's permissions (https://opencode.ai/docs/permissions)",
        ),
        hook: None,
    },
    Client {
        id: "kilo",
        doc: "https://kilo.ai/docs/automate/mcp/using-in-kilo-code",
        format: Format::Json(&["mcp"]),
        place: kilo_place,
        fields: opencode_fields,
        rules: Some(kilo_rules),
        no_hook: Some(
            "Kilo Code's hooks are plugins, and lajush writes none, so its own shell stays on; to turn it off, set `permission.bash` to \"deny\" in its settings",
        ),
        hook: None,
    },
    Client {
        id: "gemini",
        doc: "https://geminicli.com/docs/tools/mcp-server/",
        format: Format::Json(&["mcpServers"]),
        place: gemini_place,
        fields: json_entry!("timeout" = CALL_LIMIT * 1000),
        rules: Some(rule_at!(gemini / "GEMINI.md", "https://geminicli.com/docs/cli/gemini-md/")),
        no_hook: None,
        hook: Some(Hook {
            at: file_at!(gemini / "settings.json"),
            format: Format::Hook(&["hooks", "BeforeTool"], group_runs_lajush, "{\n}\n"),
            entry: line_group!("^run_shell_command$", "gemini"),
            readers: &[],
            doc: "https://geminicli.com/docs/hooks/reference/",
            fits: hooks_not_disabled,
            note: None,
            deny: &[DenyTool {
                tool: "run_shell_command",
                at: Some(file_at!(gemini / "policies" / "lajush.toml")),
                format: Format::TomlBlock(GEMINI_POLICY),
                doc: "https://geminicli.com/docs/reference/policy-engine/",
            }],
        }),
    },
    Client {
        id: "qwen",
        doc: "https://qwenlm.github.io/qwen-code-docs/en/users/features/mcp/",
        format: Format::Json(&["mcpServers"]),
        place: place_at!(qwen / "settings.json"),
        fields: json_entry!("alwaysLoadTools" = true, "timeout" = CALL_LIMIT * 1000),
        rules: Some(rule_at!(qwen / "QWEN.md", "https://qwenlm.github.io/qwen-code-docs/en/users/configuration/settings/")),
        no_hook: None,
        hook: Some(Hook {
            at: file_at!(qwen / "settings.json"),
            format: Format::Hook(&["hooks", "PreToolUse"], claude_hook_is_ours, "{\n}\n"),
            entry: direct_group!("^run_shell_command$", "qwen"),
            readers: &[],
            doc: "https://qwenlm.github.io/qwen-code-docs/en/users/features/hooks/",
            fits: hooks_not_disabled,
            note: None,
            deny: &[
                denied!("run_shell_command" in ["tools", "disabled"], "https://qwenlm.github.io/qwen-code-docs/en/users/configuration/settings/"),
            ],
        }),
    },
    Client {
        id: "copilot-cli",
        doc: "https://docs.github.com/en/copilot/how-tos/copilot-cli/customize-copilot/add-mcp-servers",
        format: Format::Json(&["mcpServers"]),
        place: place_at!(copilot / "mcp-config.json"),
        fields: json_entry!("type" = "local", "tools" = ["*"], "deferTools" = "never", "timeout" = CALL_LIMIT * 1000),
        rules: Some(rule_at!(
            copilot / "copilot-instructions.md",
            "https://docs.github.com/en/copilot/how-tos/copilot-cli/customize-copilot/add-custom-instructions"
        )),
        no_hook: None,
        hook: Some(Hook {
            at: file_at!(copilot / "hooks" / "lajush.json"),
            format: Format::Hook(&["hooks", "preToolUse"], copilot_hook_is_ours, "{\n  \"version\": 1\n}\n"),
            entry: copilot_hook,
            readers: &[],
            doc: "https://docs.github.com/en/copilot/reference/hooks-configuration",
            fits: fits_any,
            note: None,
            deny: &[],
        }),
    },
    Client {
        id: "droid",
        doc: "https://docs.factory.com/harness/mcp",
        format: Format::Json(&["mcpServers"]),
        place: place_at!(factory / "mcp.json"),
        fields: json_entry!("type" = "stdio", "timeout" = CALL_LIMIT * 1000),
        rules: Some(rule_at!(factory / "AGENTS.md", "https://docs.factory.com/harness/agents-md")),
        no_hook: None,
        hook: Some(Hook {
            at: file_at!(factory / "hooks.json"),
            format: Format::Hook(&["PreToolUse"], group_runs_lajush, "{\n}\n"),
            entry: line_group!("Execute", "droid"),
            readers: &[],
            doc: "https://docs.factory.com/harness/hooks",
            fits: fits_any,
            note: None,
            deny: &[],
        }),
    },
    Client {
        id: "kiro",
        doc: "https://kiro.dev/docs/mcp/configuration/",
        format: Format::Json(&["mcpServers"]),
        place: place_at!(kiro / "settings" / "mcp.json"),
        fields: json_entry!("requestTimeout" = CALL_LIMIT * 1000),
        rules: Some(rule_at!(kiro / "steering" / "lajush.md", "https://kiro.dev/docs/steering/")),
        no_hook: None,
        hook: Some(Hook {
            at: file_at!(kiro / "hooks" / "lajush.json"),
            format: Format::Hook(&["hooks"], kiro_hook_is_ours, "{\n  \"version\": \"v1\"\n}\n"),
            entry: kiro_hook,
            readers: &[],
            doc: "https://kiro.dev/docs/hooks/types/",
            fits: fits_any,
            note: Some(" (Kiro CLI 3 reads it; the Kiro IDE reads hooks only in a workspace)"),
            deny: &[],
        }),
    },
    Client {
        id: "kimi",
        doc: "https://www.kimi.com/code/docs/en/kimi-code-cli/customization/mcp.html",
        format: Format::Json(&["mcpServers"]),
        place: place_at!(kimi / "mcp.json"),
        fields: json_entry!("deferred" = false, "toolTimeoutMs" = CALL_LIMIT * 1000),
        rules: Some(rule_at!(kimi / "AGENTS.md", "https://www.kimi.com/code/docs/en/kimi-code-cli/customization/agents.html")),
        no_hook: Some("Kimi Code keeps its hooks as `[[hooks]]` in its config.toml, which lajush does not edit, so its own shell stays on"),
        hook: None,
    },
    Client {
        id: "qoder",
        doc: "https://docs.qoder.com/cli/mcp-servers",
        format: Format::Json(&["mcpServers"]),
        place: place_at!(qoder / "settings.json"),
        fields: json_fields,
        rules: Some(rule_at!(qoder / "AGENTS.md", "https://docs.qoder.com/cli/memory")),
        no_hook: None,
        hook: Some(Hook {
            at: file_at!(qoder / "settings.json"),
            format: Format::Hook(&["hooks", "PreToolUse"], claude_hook_is_ours, "{\n}\n"),
            entry: direct_group!("^Bash$", "qoder"),
            readers: &[],
            doc: "https://docs.qoder.com/cli/hooks",
            fits: hooks_not_disabled,
            note: None,
            deny: &[],
        }),
    },
    Client {
        id: "cline",
        doc: "https://docs.cline.bot/mcp/mcp-overview",
        format: Format::Json(&["mcpServers"]),
        place: cline_place,
        fields: json_entry!("timeout" = CALL_LIMIT),
        rules: Some(rule_at!(cline / "rules" / "lajush.md", "https://docs.cline.bot/customization/cline-rules")),
        no_hook: Some("Cline's hooks are script files, and lajush writes none, so its own shell stays on"),
        hook: None,
    },
    Client {
        id: "amp",
        doc: "https://ampcode.com/docs/customize/mcp",
        format: Format::Json(&["amp.mcpServers"]),
        place: amp_place,
        fields: json_fields,
        rules: Some(rule_at!(amp / "AGENTS.md", "https://ampcode.com/docs/customize/agents-md")),
        no_hook: Some(
            "Amp's hooks are plugins, and lajush writes none, so its own shell stays on; `amp.tools.disable` in its settings turns a tool off",
        ),
        hook: None,
    },
    Client {
        id: "zed",
        doc: "https://zed.dev/docs/ai/mcp",
        format: Format::Json(&["context_servers"]),
        place: place_at!(zed / "settings.json"),
        fields: json_entry!("timeout" = ZED_LIMIT),
        rules: Some(rule_at!(zed / "AGENTS.md", "https://zed.dev/docs/ai/instructions")),
        no_hook: Some("Zed has no hooks, so its own terminal tool stays on; turn it off in the agent's profile"),
        hook: None,
    },
];

/// OpenCode's folder for every project's settings.
fn opencode_dir(places: &Places) -> PathBuf {
    places.profile.join(".config").join("opencode")
}

/// The ids of every client, for messages.
fn ids() -> String {
    CLIENTS.iter().map(|c| c.id).collect::<Vec<_>>().join(", ")
}

/// Why lajush has no hook for a client it knows, if it has none: the
/// single source of truth for that answer, shared by `install` (which
/// says it) and `lajush hook <client>` (which says it instead of calling
/// the client unknown). `None` for a client lajush does not know, and for
/// one that has a hook.
pub fn no_hook_reason(id: &str) -> Option<&'static str> {
    CLIENTS.iter().find(|c| c.id == id).and_then(|c| c.no_hook)
}

/// `<file>` with `suffix` added to its name.
fn beside(file: &Path, suffix: &str) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// What a file holds: its text, or `None` if there is no such file.
fn read(file: &Path) -> Result<Option<String>, String> {
    match std::fs::read(file) {
        Ok(bytes) => String::from_utf8(bytes).map(Some).map_err(|_| format!("{} is not UTF-8 text", file.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", file.display())),
    }
}

/// @param format: what the entry is. @param text: the file. @returns whether lajush's entry is in it.
fn has_entry(format: Format, text: &str) -> Result<bool, String> {
    match format {
        Format::Json(path) => {
            let mut full = path.to_vec();
            full.push(NAME);
            Ok(jsonc::depth_present(text, &full)? == full.len())
        }
        Format::Toml => Ok(toml_text::remove_table(text, TOML_TABLE)? != text),
        Format::Rule => mdblock::has_block(text, &mdblock::MARKDOWN),
        Format::TomlBlock(_) => mdblock::has_block(text, &mdblock::TOML),
        Format::Hook(path, ours, _) => jsonc::has_item(text, path, ours),
    }
}

/// @param format: what the entry is. @returns the text of a file lajush makes, before its entry goes in.
fn new_text(format: Format) -> &'static str {
    match format {
        Format::Json(_) => "{\n}\n",
        Format::Hook(_, _, new_file) => new_file,
        _ => "",
    }
}

/// @param format: what the entry is. @param old: the file, if there is one. @param fields: what the entry holds.
/// @returns the file's text with lajush's entry put in.
fn with_entry(format: Format, old: Option<&str>, fields: &[(&str, String)]) -> Result<String, String> {
    let old = old.unwrap_or(new_text(format));
    match format {
        Format::Json(path) => jsonc::set_entry(old, path, NAME, fields),
        Format::Toml => toml_text::set_table(old, TOML_TABLE, fields),
        Format::Rule => mdblock::set_block(old, &mdblock::MARKDOWN, RULE),
        Format::TomlBlock(body) => mdblock::set_block(old, &mdblock::TOML, body),
        Format::Hook(path, ours, _) => jsonc::set_item(old, path, ours, &fields[0].1),
    }
}

/// @param format: what the entry is. @param old: the file. @param backup: its text from before lajush, if it had any.
/// @returns the text without lajush's entry, or `None` if the file should go: it holds nothing else and lajush made it.
fn without_entry(format: Format, old: &str, backup: Option<&str>) -> Result<Option<String>, String> {
    let new = match format {
        Format::Json(path) => {
            // Keep the objects on the path the file had before lajush.
            let keep = match backup.map(|b| jsonc::depth_present(b, path)) {
                Some(Ok(depth)) => depth,
                Some(Err(_)) => path.len(),
                None => 0,
            };
            let new = jsonc::remove_entry(old, path, NAME, keep)?;
            if backup.is_none() && jsonc::is_empty(&new)? {
                return Ok(None);
            }
            new
        }
        Format::Hook(path, ours, new_file) => {
            let keep = match backup.map(|b| jsonc::array_depth_present(b, path)) {
                Some(Ok(depth)) => depth,
                Some(Err(_)) => path.len(),
                None => 0,
            };
            let new = jsonc::remove_items(old, path, ours, keep)?;
            if backup.is_none() && (new == new_file || jsonc::is_empty(&new)?) {
                return Ok(None);
            }
            new
        }
        Format::Toml => toml_text::remove_table(old, TOML_TABLE)?,
        Format::Rule => mdblock::remove_block(old, &mdblock::MARKDOWN)?,
        Format::TomlBlock(_) => mdblock::remove_block(old, &mdblock::TOML)?,
    };
    if backup.is_none() && new.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(new))
}

/// Makes `file` hold `new` (or go, if `None`), unless it no longer holds
/// `old` (or exists when `old` is `None`).
fn replace(file: &Path, old: Option<&str>, new: Option<&str>) -> Result<(), String> {
    let changed = || format!("{} changed while lajush was editing it; nothing was written, run again", file.display());
    let Some(new) = new else {
        if read(file)?.as_deref() != old {
            return Err(changed());
        }
        return std::fs::remove_file(file).map_err(|e| format!("cannot delete {}: {e}", file.display()));
    };
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
    }
    let temp = beside(file, ".lajush-tmp");
    std::fs::write(&temp, new).map_err(|e| format!("cannot write {}: {e}", temp.display()))?;
    if read(file)?.as_deref() != old {
        let _ = std::fs::remove_file(&temp);
        return Err(changed());
    }
    std::fs::rename(&temp, file).map_err(|e| {
        let _ = std::fs::remove_file(&temp);
        format!("cannot replace {}: {e}", file.display())
    })
}

/// What was done for one client, for the user, and whether a file changed.
struct Done(String, bool);

fn told(text: String) -> Result<Done, String> {
    Ok(Done(text, false))
}

/// The command line a client whose documentation does not say which shell
/// runs a hook command gets: `<lajush> hook <client>`, or `None` when this
/// program's path could be read otherwise by some shell.
pub fn hook_command(exe: &str, client: &str) -> Option<String> {
    // An absolute path (Windows: from a drive letter), then only letters,
    // digits, `-`, `_`, `.` and slashes: nothing cmd, PowerShell or a POSIX
    // shell would split, quote or expand. Bash drops backslashes, so the line
    // has forward ones, which all of them take.
    let b = exe.as_bytes();
    let root = if cfg!(windows) {
        (b.len() > 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/')).then_some(3)
    } else {
        (b.len() > 1 && b[0] == b'/').then_some(1)
    };
    let plain = root.is_some_and(|r| exe[r..].chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '\\' | '/')));
    plain.then(|| format!("{} hook {client}", exe.replace('\\', "/")))
}

/// Whether a client is installed here and lajush does not leave it alone.
fn found(place: &Place) -> bool {
    place.skip.is_none() && place.marks.iter().any(|m| m.exists())
}

/// Whether lajush's server entry is in a client's settings file now.
fn server_on_disk(client: &Client, places: &Places) -> bool {
    let place = (client.place)(places);
    matches!(read(&place.file), Ok(Some(text)) if has_entry(client.format, &text).unwrap_or(false))
}

/// @param client: done here, server then rule. @param places: the folders. @param exe: this program's path. @param action: in or out.
/// @param dry: only say it. @param named: asked for by name. @param hooks_out: clients whose hook is out. @returns whether the server is in.
fn one(
    client: &Client,
    places: &Places,
    exe: &str,
    action: Action,
    dry: bool,
    named: bool,
    hooks_out: &[&str],
) -> (bool, Vec<Result<Done, String>>) {
    let place = (client.place)(places);
    if let Some(why) = place.skip {
        return (false, vec![if named { Err(why) } else { told(format!("skipped: {why}")) }]);
    }
    if !found(&place) {
        let looked = place.marks.iter().map(|m| m.display().to_string()).collect::<Vec<_>>().join(" or ");
        return (false, vec![Err(format!("not installed here (no {looked})"))]);
    }
    if action == Action::Uninstall
        && let Some(why) = hook_held(client.id, places, hooks_out)
    {
        return (false, vec![Err(why)]);
    }
    let fields = (client.fields)(exe);
    let server = edit(&place.file, client.format, &fields, (NAME, client.doc), action, dry, true);
    let server_in = action == Action::Install && server.is_ok();
    let Some(rules) = client.rules else { return (server_in, vec![server]) };
    let mut done = vec![server];
    match rules(places) {
        Err(why) if action == Action::Install => done.push(told(format!("rule left out: {why}; add it by hand if you want it"))),
        Err(_) => {}
        // A rule naming a server that is not there would mislead.
        Ok(_) if action == Action::Install && done[0].is_err() => {}
        Ok(rules) if !rules.home.exists() => {
            if action == Action::Install {
                done.push(told(format!("rule left out: there is no {}", rules.home.display())));
            }
        }
        Ok(rules) => {
            let mut rule = edit(&rules.file, Format::Rule, &[], ("the lajush rule", rules.doc), action, dry, true);
            if let (Ok(Done(text, _)), Some(note), Action::Install) = (&mut rule, &rules.note, action) {
                text.push_str(note);
            }
            done.push(rule);
        }
    }
    (server_in, done)
}

/// @param client: a client lajush's entries were taken out of. @param places: the folders.
/// @returns nothing: the folders inside the client's own folder that this left empty are gone.
fn drop_empty_folders(client: &Client, places: &Places) {
    let place = (client.place)(places);
    let mut files = vec![place.file];
    if let Some(hook) = &client.hook {
        for denied in hook.deny {
            if let Some(at) = denied.at
                && let Ok((file, home)) = at(places)
            {
                drop_empty_parents(&file, &[home]);
            }
        }
        if let Ok((file, _)) = (hook.at)(places) {
            files.push(file);
        }
    }
    if let Some(rules) = client.rules
        && let Ok(rules) = rules(places)
    {
        files.push(rules.file);
    }
    for file in files {
        drop_empty_parents(&file, &place.marks);
    }
}

/// @param file: a file lajush had an entry in. @param homes: a client's own folders, which stay.
/// @returns nothing: the empty folders above the file are gone, up to one of `homes`.
fn drop_empty_parents(file: &Path, homes: &[PathBuf]) {
    for dir in file.ancestors().skip(1) {
        let mut inside = false;
        for home in homes {
            inside |= dir != home && dir.starts_with(home);
        }
        if !inside || (dir.exists() && std::fs::remove_dir(dir).is_err()) {
            break;
        }
    }
}

/// On uninstall: why client `id` keeps lajush's server, if a hook lajush put
/// in a file `id` reads (its own, or one it reads too) is still there. The
/// hooks of the clients in `hooks_out` are out already.
fn hook_held(id: &str, places: &Places, hooks_out: &[&str]) -> Option<String> {
    let (mut files, mut owners) = (Vec::new(), Vec::new());
    for owner in CLIENTS.iter().filter(|c| !hooks_out.contains(&c.id)) {
        let Some(hook) = owner.hook.as_ref().filter(|h| owner.id == id || h.readers.contains(&id)) else { continue };
        let Ok((file, _)) = (hook.at)(places) else { continue };
        let held = match read(&file) {
            Ok(Some(text)) => has_entry(hook.format, &text),
            Ok(None) => Ok(false),
            Err(e) => Err(e),
        };
        let (owner, file) = (owner.id, file.display());
        match held {
            Ok(false) => {}
            Ok(true) if owner == id => {
                return Some(format!("{file} still holds lajush's hook, which could not be taken out, so {id} keeps lajush's server"));
            }
            Ok(true) => {
                files.push(file.to_string());
                owners.push(owner);
            }
            Err(e) => {
                return Some(format!(
                    "cannot tell whether {file} holds lajush's hook, which {id} reads ({e}), so {id} keeps lajush's server"
                ));
            }
        }
    }
    if owners.is_empty() {
        return None;
    }
    let hold = if owners.len() == 1 { "holds" } else { "hold" };
    let (files, list, run) = (files.join(" and "), owners.join(" and "), owners.join(" "));
    Some(format!("{files} {hold} lajush's hook for {list}, which {id} reads, so {id} keeps its server; run lajush uninstall {run} {id}"))
}

/// @param client: whose hook. @param places: the folders. @param exe: this program's path. @param action: in or out. @param dry: only say it.
/// @param has_server: whether a client's server is in; the hook goes in only once it is for each client here that reads the file.
fn hook(
    client: &Client,
    places: &Places,
    exe: &str,
    action: Action,
    dry: bool,
    has_server: &dyn Fn(&Client) -> bool,
) -> Option<Result<Done, String>> {
    if !found(&(client.place)(places)) {
        return None;
    }
    let Some(hook) = client.hook.as_ref() else {
        return client.no_hook.filter(|_| action == Action::Install && has_server(client)).map(|why| told(format!("no hook: {why}")));
    };
    let left_out = |why: String| (action == Action::Install).then(|| told(format!("hook left out: {why}")));
    let (file, home) = match (hook.at)(places) {
        Ok(at) => at,
        Err(why) => return left_out(why),
    };
    if !home.exists() {
        return left_out(format!("there is no {}", home.display()));
    }
    // Uninstall finds lajush's entry whatever this program's path is.
    let mut fields = Vec::new();
    if action == Action::Install {
        // A hook beside no server would leave the client no shell at all.
        if !has_server(client) {
            return None;
        }
        let renamed = || {
            left_out(format!(
                "this program is {exe}, not {PROGRAM_NAME}, so uninstall could not find the hook again; name it {PROGRAM_NAME} and install again"
            ))
        };
        // An element is told apart by the program's name; a named member by its name.
        let by_program = matches!(hook.format, Format::Hook(..));
        let Some(made) = (hook.entry)(exe) else {
            if by_program && !is_lajush_exe(exe) {
                return renamed();
            }
            return left_out(format!(
                "this program's path, {exe}, has characters a shell could read otherwise; put lajush in a folder whose path has only letters, digits, -, _ and ., then install again"
            ));
        };
        fields = made;
        // An entry uninstall would not know as lajush's would stay behind.
        if let Format::Hook(_, ours, _) = hook.format
            && !serde_json::from_str(&fields[0].1).is_ok_and(|v: serde_json::Value| ours(&v))
        {
            return renamed();
        }
        // A file not there yet is asked about as lajush would make it.
        let text = match read(&file) {
            Ok(text) => Some(text.unwrap_or_else(|| new_text(hook.format).to_owned())),
            Err(_) => None,
        };
        if let Some(text) = text
            && let Err(why) = (hook.fits)(&text)
        {
            return left_out(format!("{} cannot take it: {why}", file.display()));
        }
        let missing: Vec<&str> = hook
            .readers
            .iter()
            .copied()
            .filter(|id| CLIENTS.iter().find(|c| c.id == *id).is_some_and(|c| found(&(c.place)(places)) && !has_server(c)))
            .collect();
        if !missing.is_empty() {
            let (reads, have) = if missing.len() == 1 { ("reads", "has") } else { ("read", "have") };
            let (list, shown) = (missing.join(" "), file.display());
            if matches!(read(&file), Ok(Some(text)) if has_entry(hook.format, &text).unwrap_or(false)) {
                return Some(told(format!(
                    "{list} {reads} the hook in {shown} but {have} no lajush server, so no shell there; run lajush install {list}"
                )));
            }
            return left_out(format!("{list} {reads} {shown} too and {have} no lajush server yet; put it in, then run again"));
        }
    }
    // In the server's own file, the copy from before install is the server's
    // to make and to settle while the server entry is in.
    let server_file = (client.place)(places).file;
    let shares_copy = file == server_file && matches!(read(&file), Ok(Some(text)) if has_entry(client.format, &text).unwrap_or(false));
    let hook_edit = || edit(&file, hook.format, &fields, ("the lajush hook", hook.doc), action, dry, !shares_copy);
    let mut done = match action {
        // The hook first: its edit keeps the copy from before install.
        Action::Install => {
            let mut done = hook_edit();
            if done.is_ok() {
                // Each goes in first in the list: last first, to keep their order.
                for denied in hook.deny.iter().rev() {
                    join(&mut done, deny_edit(&file, denied, places, action, dry));
                }
            }
            done
        }
        // The hook last: its edit settles that copy, once the denials are out.
        Action::Uninstall => {
            let mut denials = told(String::new());
            for denied in hook.deny {
                join(&mut denials, deny_edit(&file, denied, places, action, dry));
            }
            match denials {
                Ok(Done(said, did)) => hook_edit().map(|Done(text, hook_did)| {
                    let text = if said.is_empty() { text } else { format!("{said}; {text}") };
                    Done(text, did || hook_did)
                }),
                Err(e) => Err(e),
            }
        }
    };
    if let (Ok(Done(text, _)), Some(note), Action::Install) = (&mut done, hook.note, action) {
        text.push_str(note);
    }
    Some(done)
}

/// @param hook_file: the hook's file. @param denied: the tool to leave out. @param places: the folders. @param action: in or out.
/// @param dry: only say it. Uninstall leaves a denial the file had before install.
fn deny_edit(hook_file: &Path, denied: &DenyTool, places: &Places, action: Action, dry: bool) -> Result<Done, String> {
    let &DenyTool { tool, at, format, doc } = denied;
    let file = match at {
        Some(at) => at(places)?.0,
        None => hook_file.to_owned(),
    };
    if action == Action::Uninstall
        && let Ok(Some(before)) = read(&beside(&file, ".lajush-backup"))
        && has_entry(format, &before).unwrap_or(false)
    {
        return told(String::new());
    }
    let what = format!("lajush's denial of {tool}");
    let item = [("item", serde_json::json!(tool).to_string())];
    edit(&file, format, &item, (what.as_str(), doc), action, dry, at.is_some())
}

/// Adds what `more` did or says to `done`: a failure wins, and a part that
/// changed nothing and would change nothing says nothing.
fn join(done: &mut Result<Done, String>, more: Result<Done, String>) {
    match (done.as_mut(), more) {
        (Ok(Done(text, did)), Ok(Done(more, more_did))) => {
            if more_did || more.starts_with("would") {
                if !text.is_empty() {
                    text.push_str("; ");
                }
                text.push_str(&more);
            }
            *did |= more_did;
        }
        (Ok(_), Err(e)) => *done = Err(e),
        (Err(_), _) => {}
    }
}

/// Does `action` to `what` (lajush's server entry, its rule or its hook) in
/// `file`; `doc` tells how to do it by hand. With `copy`, install keeps a
/// copy of the file from before and uninstall settles it; without, another
/// entry in the same file does.
fn edit(
    file: &Path,
    format: Format,
    fields: &[(&str, String)],
    (what, doc): (&str, &str),
    action: Action,
    dry: bool,
    copy: bool,
) -> Result<Done, String> {
    if std::fs::symlink_metadata(file).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!("{} is a link; lajush does not edit through it (to add {what} by hand, see {doc})", file.display()));
    }
    let shown = file.display();
    let left = |e: String| format!("{e}; {shown} was left as it was");
    let cannot_edit = |e: String| left(format!("cannot edit {shown}: {e} (to add {what} by hand, see {doc})"));
    let old = read(file).map_err(left)?;
    let backup_file = beside(file, ".lajush-backup");
    match action {
        Action::Install => {
            let new = with_entry(format, old.as_deref(), fields).map_err(cannot_edit)?;
            if old.as_deref() == Some(new.as_str()) {
                return told(format!("{what} is already in {shown}"));
            }
            let had = match &old {
                Some(old) => has_entry(format, old).map_err(left)?,
                None => false,
            };
            let done = if had { format!("updated {what} in") } else { format!("added {what} to") };
            if dry {
                return told(format!("would {} {shown}", if had { format!("update {what} in") } else { format!("add {what} to") }));
            }
            // A copy made now is taken back if the file is not changed after all.
            let mut copied = false;
            if let Some(old) = old.as_ref().filter(|_| copy) {
                match std::fs::OpenOptions::new().write(true).create_new(true).open(&backup_file) {
                    Ok(mut copy) => {
                        use std::io::Write;
                        copied = true;
                        if let Err(e) = copy.write_all(old.as_bytes()) {
                            drop(copy);
                            let _ = std::fs::remove_file(&backup_file);
                            return Err(left(format!("cannot write {}: {e}", backup_file.display())));
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(left(format!("cannot write {}: {e}", backup_file.display()))),
                }
            }
            if let Err(e) = replace(file, old.as_deref(), Some(&new)) {
                if copied {
                    let _ = std::fs::remove_file(&backup_file);
                }
                return Err(e);
            }
            Ok(Done(format!("{done} {shown}"), true))
        }
        Action::Uninstall => {
            let present = match &old {
                Some(old) => has_entry(format, old).map_err(cannot_edit)?,
                None => false,
            };
            let (Some(old), true) = (old, present) else { return told(format!("{what} is not in {shown}")) };
            let backup = read(&backup_file).map_err(left)?;
            let new = without_entry(format, &old, backup.as_deref()).map_err(cannot_edit)?;
            if dry {
                return told(format!("would remove {what} from {shown}"));
            }
            replace(file, Some(&old), new.as_deref())?;
            let mut text = match new {
                Some(_) => format!("removed {what} from {shown}"),
                None => format!("removed {what} from {shown}, and the file, which install made"),
            };
            if backup.is_some() && copy {
                if new == backup {
                    let _ = std::fs::remove_file(&backup_file);
                } else {
                    text.push_str(&format!(
                        "; the file has other changes since install, so its copy from before install stays at {}",
                        backup_file.display()
                    ));
                }
            }
            Ok(Done(text, true))
        }
    }
}

/// @param action: install or uninstall. @param args: `--dry-run` and client ids.
/// @returns the exit status: 2 for a usage error, 1 if a client could not be done.
pub fn main(action: Action, args: &[&str]) -> u8 {
    let mut dry = false;
    let mut named: Vec<&str> = Vec::new();
    for &arg in args {
        match arg {
            "--dry-run" => dry = true,
            id if CLIENTS.iter().any(|c| c.id == id) => named.push(id),
            other => {
                eprintln!("lajush: unknown client or option {other:?}; the clients are {}", ids());
                return 2;
            }
        }
    }
    let places = match Places::from_env(env_var) {
        Ok(places) => places,
        Err(e) => {
            eprintln!("lajush: {e}");
            return 1;
        }
    };
    let exe_path = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            eprintln!("lajush: cannot find this program: {e}");
            return 1;
        }
    };
    // A single-file release install moves into the versioned layout first,
    // so the clients get the launcher: a versioned binary would go stale
    // at the next update. A dry run changes nothing, so it migrates nothing.
    if action == Action::Install && !dry {
        match crate::update::ensure_layout(&exe_path) {
            Ok(_) => {}
            Err(e) => eprintln!("lajush: {e}; installing the program as it is"),
        }
    }
    // Clients run the launcher, not a versioned binary: the launcher is
    // the path that stays current across updates.
    let exe_path = crate::layout::launcher_for(&exe_path);
    let Some(exe) = exe_path.to_str() else {
        eprintln!("lajush: this program's path is not valid Unicode, so clients could not be given it");
        return 1;
    };
    let mut failed = false;
    let mut changed = false;
    let mut show = |id: &str, result: Result<Done, String>| match result {
        Ok(Done(text, did)) => {
            // A reader gone (`| head -1`) is no failure of install.
            let _ = writeln!(std::io::stdout(), "{id}: {text}");
            changed |= did;
        }
        Err(e) => {
            eprintln!("{id}: {e}");
            failed = true;
        }
    };
    let chosen: Vec<&Client> = CLIENTS.iter().filter(|c| named.is_empty() || named.contains(&c.id)).collect();
    // Hooks come out before the servers the clients reading them need, and
    // go in after them.
    let mut hooks_out: Vec<&str> = Vec::new();
    let mut taken_out: Vec<&str> = Vec::new();
    if action == Action::Uninstall {
        for client in &chosen {
            if let Some(result) = hook(client, &places, exe, action, dry, &|_| false) {
                if result.is_ok() {
                    hooks_out.push(client.id);
                }
                if matches!(result, Ok(Done(_, true))) {
                    taken_out.push(client.id);
                }
                show(client.id, result);
            }
        }
    }
    let mut server_in: Vec<&str> = Vec::new();
    let mut absent: Vec<&str> = Vec::new();
    for client in &chosen {
        let place = (client.place)(&places);
        if named.is_empty() && place.skip.is_none() && !found(&place) {
            absent.push(client.id);
            continue;
        }
        let (is_in, results) = one(client, &places, exe, action, dry, !named.is_empty(), &hooks_out);
        if is_in {
            server_in.push(client.id);
        }
        for result in results {
            if action == Action::Uninstall && matches!(result, Ok(Done(_, true))) {
                taken_out.push(client.id);
            }
            show(client.id, result);
        }
    }
    for client in &chosen {
        if taken_out.contains(&client.id) {
            drop_empty_folders(client, &places);
        }
    }
    if action == Action::Install {
        let has_server = |c: &Client| server_in.contains(&c.id) || server_on_disk(c, &places);
        for client in &chosen {
            if let Some(result) = hook(client, &places, exe, action, dry, &has_server) {
                show(client.id, result);
            }
        }
    }
    if !absent.is_empty() {
        let _ = writeln!(std::io::stdout(), "not installed here: {}", absent.join(", "));
    }
    if changed {
        let _ = writeln!(std::io::stdout(), "Start the changed clients again to load the change.");
    }
    u8::from(failed)
}

fn env_var(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lajush_install_unit_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_file_changed_meanwhile_is_not_written() {
        let dir = scratch("changed");
        let file = dir.join("mcp.json");
        std::fs::write(&file, "{\"theirs\": 2}").unwrap();
        let err = replace(&file, Some("{\"theirs\": 1}"), Some("{}")).unwrap_err();
        assert!(err.contains("changed while lajush was editing it"), "{err}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\"theirs\": 2}");
        assert!(!beside(&file, ".lajush-tmp").exists());
        // Nor deleted, nor made where it appeared meanwhile.
        assert!(replace(&file, Some("{\"theirs\": 1}"), None).is_err() && file.exists());
        let new = dir.join("new.json");
        std::fs::write(&new, "{}").unwrap();
        assert!(replace(&new, None, Some("{\"x\": 1}")).is_err());
        assert_eq!(std::fs::read_to_string(&new).unwrap(), "{}");
        // As expected, it is written.
        replace(&file, Some("{\"theirs\": 2}"), Some("{}")).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{}");
    }

    #[cfg(windows)]
    #[test]
    fn appdata_must_be_set() {
        let err = Places::from_env(|name| (name == "USERPROFILE").then(|| OsString::from("C:\\p"))).err().unwrap();
        assert!(err.contains("APPDATA"), "{err}");
        let both = |name: &str| ["USERPROFILE", "APPDATA"].contains(&name).then(|| OsString::from("C:\\p"));
        assert!(Places::from_env(both).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn home_must_be_set_and_the_config_folder_follows_xdg() {
        let err = Places::from_env(|_| None).err().unwrap();
        assert!(err.contains("HOME"), "{err}");
        let home = |name: &str| (name == "HOME").then(|| OsString::from("/h"));
        assert_eq!(Places::from_env(home).unwrap().roaming, PathBuf::from("/h/.config"));
        let moved = |name: &str| match name {
            "HOME" => Some(OsString::from("/h")),
            "XDG_CONFIG_HOME" => Some(OsString::from("/x")),
            _ => None,
        };
        assert_eq!(Places::from_env(moved).unwrap().roaming, PathBuf::from("/x"));
    }

    #[test]
    fn a_hook_is_known_by_this_system_s_program_name() {
        assert!(is_lajush_exe(&format!("/a/{PROGRAM_NAME}")));
        assert!(!is_lajush_exe("/a/lajush (1)"));
        #[cfg(unix)]
        {
            assert_eq!(hook_command("/usr/local/bin/lajush", "codex").as_deref(), Some("/usr/local/bin/lajush hook codex"));
            assert_eq!(hook_command("/a b/lajush", "codex"), None);
            assert_eq!(hook_command("lajush", "codex"), None);
            assert!(!is_lajush_exe("/a/lajush.exe"));
        }
    }

    #[test]
    fn no_hook_reason_comes_from_the_clients_table() {
        // Known clients with no hook: the table's own reason, word for word.
        assert!(no_hook_reason("pi").is_some_and(|r| r.contains("TypeScript")));
        assert!(no_hook_reason("omp").is_some_and(|r| r.contains("TypeScript")));
        assert!(no_hook_reason("opencode").is_some_and(|r| r.contains("plugin")));
        assert!(no_hook_reason("claude-desktop").is_some_and(|r| r.contains("no shell")));
        // A client with a hook, and one lajush does not know at all: none.
        assert_eq!(no_hook_reason("claude-code"), None);
        assert_eq!(no_hook_reason("nobody"), None);
    }
}
