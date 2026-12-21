# In agent clients

Status: current for v0.0.10; rows and text marked † are unreleased
Owner role: Documentation
Review date: 21 December 2026

`lajush install` sets up every agent client installed on this computer, or only the ones you name (`lajush install codex gemini`). Each client gets up to three things in its settings for every project:

1. **The server**: `lajush` as an MCP server, with this program's path and `mcp`.
2. **The rule**: a short text, between `<!-- lajush:start -->` and `<!-- lajush:end -->` lines, telling agents to run shell commands with lajush's `run` and `run_batch`.
3. **The hook**: a call to `lajush hook <client>` that denies the client's own shell tool and points the agent at `run`.

`--dry-run` says what would change and writes nothing. `lajush uninstall` takes everything out again. Start a client again to load the change.

## Files

`~` is `%USERPROFILE%` on Windows and `HOME` on Linux. On Linux `%APPDATA%` is `XDG_CONFIG_HOME`, else `~/.config`, with `/` for `\`.

| Client | Server | Rule | Hook |
|---|---|---|---|
| `claude-code` | `~/.claude.json` | `~/.claude/rules/lajush.md` | `~/.claude/settings.json` |
| `claude-desktop` | `%APPDATA%\Claude\claude_desktop_config.json` | none: it runs no shell | none |
| `cursor` | `~/.cursor/mcp.json` | none: its user rules are in its settings | `~/.cursor/hooks.json` |
| `devin` | `%APPDATA%\devin\mcp_config.json` | `%APPDATA%\devin\AGENTS.md` | `%APPDATA%\devin\config.json` |
| `antigravity` | `~/.gemini/config/mcp_config.json` | `~/.gemini/config/AGENTS.md` | `~/.gemini/config/hooks.json` |
| `zcode` | `~/.zcode/cli/config.json` | none | the server's file |
| `omp` | `~/.omp/agent/mcp.json` | none | none |
| `pi` | `~/.pi/agent/mcp.json` | none | none |
| `codex` | `~/.codex/config.toml` | `~/.codex/AGENTS.md` | `~/.codex/hooks.json` |
| `grok` | `~/.grok/config.toml` | `~/.grok/AGENTS.md` | `~/.grok/hooks/lajush.json` |
| `opencode` | `~/.config/opencode/opencode.jsonc`, else `opencode.json` | `~/.config/opencode/AGENTS.md` | none |
| `kilo` † | `~/.config/kilo/kilo.json` if there, else `kilo.jsonc` | `~/.config/kilo/AGENTS.md` | none |
| `gemini` † | `~/.gemini/settings.json` | `~/.gemini/GEMINI.md` | the server's file |
| `qwen` † | `~/.qwen/settings.json` | `~/.qwen/QWEN.md` | the server's file |
| `copilot-cli` † | `~/.copilot/mcp-config.json` | `~/.copilot/copilot-instructions.md` | `~/.copilot/hooks/lajush.json` |
| `droid` † | `~/.factory/mcp.json` | `~/.factory/AGENTS.md` | `~/.factory/hooks.json` |
| `kiro` † | `~/.kiro/settings/mcp.json` | `~/.kiro/steering/lajush.md` | `~/.kiro/hooks/lajush.json` |
| `kimi` † | `~/.kimi-code/mcp.json` | `~/.kimi-code/AGENTS.md` | none |
| `qoder` † | `~/.qoder/settings.json` | `~/.qoder/AGENTS.md` | the server's file |
| `cline` † | `~/.cline/data/settings/cline_mcp_settings.json` | `~/.cline/rules/lajush.md` | none |
| `amp` † | `~/.config/amp/settings.json`, else `settings.jsonc` | `~/.config/amp/AGENTS.md` | none |
| `zed` † | `settings.json` in `%APPDATA%\Zed` (`~/.config/zed` on Linux) | `AGENTS.md` there | none |

A variable that moves a client's folder is followed: `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `GROK_HOME`, and † `GEMINI_CLI_HOME`, `QWEN_HOME`, `COPILOT_HOME`, `KIMI_CODE_HOME`, `QODER_CONFIG_DIR`, `CLINE_DIR`, `CLINE_DATA_DIR`, `CLINE_MCP_SETTINGS_PATH`, and `XDG_CONFIG_HOME` for `kilo` and `amp`. omp and pi are left alone when `PI_CODING_AGENT_DIR` or `PI_CONFIG_DIR` is set, and opencode when `XDG_CONFIG_HOME` is set. opencode and kilo are left alone when both a `.json` and a `.jsonc` file are there, because their documentation does not say which one is read.

A client counts as installed when its folder exists, or for `gemini` its `settings.json` or `projects.json`, because Antigravity shares `~/.gemini`. lajush never makes a client's own folder.

## What stays yours

- Only lajush's entry changes. The rest of the file stays byte for byte, comments included, and an entry already there keeps its other settings (an `env`, say).
- Before lajush first changes a file, it keeps a copy beside it as `<file>.lajush-backup`, never replaced afterwards. Uninstall gives the file back as it was before install and deletes the copy, or deletes the file if install made it. † It also deletes a folder inside the client's own folder that this leaves empty.
- A file it cannot edit safely, and a file that is a link, is left alone and named in an error.

## The server

- **Timeout.** Clients that end a tool call sooner than lajush's longest timeout by default get a tool timeout of one day, so lajush's own timeout is what ends a call: antigravity, omp, pi, codex, grok, opencode, and † kilo, gemini, qwen, copilot-cli, droid, kiro, kimi and cline. † Zed takes at most 600 seconds and gets that.
- **Tools listed from the start.** † Some clients show the model an MCP tool only after it searches for one. The entry turns that off for lajush's two tools in the way each client offers: `exposure` in pi, `alwaysLoadTools` in qwen, `deferTools` in copilot-cli and `deferred` in kimi. Kiro has no such setting for one server.

## The rule

It goes in only once the server entry is in, and only where the client's folder is there. It is left out for:

- claude-code when `CLAUDE_CONFIG_DIR` is set and grok when `GROK_HOME` is set: their documentation does not say where global rules are then.
- opencode and † kilo while they have no `AGENTS.md` and `~/.claude/CLAUDE.md` is there: they read that file only until they have an `AGENTS.md` of their own.

## The hook

| Client | Denied | Notes |
|---|---|---|
| `claude-code` | `Bash`, `PowerShell` | Left out when `CLAUDE_CONFIG_DIR` is set. |
| `cursor` | every shell command (`beforeShellExecution`) | The file is made with `"version": 1`; left out of a file of another version. grok reads this file too. |
| `devin` | `exec` | |
| `antigravity` | `run_command` | A hook named `lajush`. Left out while it has `"enabled": false` there, or the file is not plain JSON. |
| `zcode` | `Bash` | A guess: its documentation does not name its shell tool. Left out unless `hooks.enabled` is already true. |
| `codex` | `Bash` | Codex runs it only once you trust it in `/hooks`. |
| `grok` | `Bash` | Left out when `GROK_HOME` is set. |
| `gemini` † | `run_shell_command` | Left out while `hooksConfig.enabled` is false. |
| `qwen` † | `run_shell_command` | Left out while `disableAllHooks` is true. |
| `copilot-cli` † | `bash`, `powershell` | |
| `droid` † | `Execute` | |
| `kiro` † | `execute_bash`, `execute_pwsh` | Kiro CLI 3 reads it. The Kiro IDE reads hooks only in a workspace. |
| `qoder` † | `Bash` | Left out while `disableAllHooks` is true or `hooksConfig.enabled` is false. |

- **Out of the tool list.** claude-code's `Bash` and `PowerShell` also go in that file's `permissions.deny`, and † `run_shell_command` in that file's `tools.disabled` for qwen. For gemini †, a rule in `~/.gemini/policies/lajush.toml` denies it. That takes the tool out of the agent's list, so no call is spent on a denial and its description is not sent with every request. Uninstall takes out only the ones install added.
- **Shared files.** cursor, devin and grok read claude-code's hooks too. That hook goes in only once each of them installed here has lajush's server, and `lajush uninstall` refuses to take their server out while the hook is in. Uninstall takes hooks out first.
- **No hook.** omp, pi, opencode, † kilo and † amp take hooks only as extensions or plugins, † cline as script files and † kimi in a `config.toml` lajush does not edit; † zed has none. lajush writes none for them, and install says that their own shell stays on. In opencode and † kilo, `"permission": {"bash": "deny"}` turns it off.
- **Paths.** A command line is written only when this program's path has nothing but a drive letter, letters, digits, `-`, `_`, `.` and slashes, so cmd, PowerShell and Git Bash all read it as written. Otherwise the hook is left out with how to fix it: put lajush in such a folder. claude-code, zcode, † qwen, † copilot-cli and † qoder run the program with no shell, so any path will do there. The program must be named `lajush.exe` (`lajush` on Linux), the name uninstall finds the hook by.

`lajush hook <client>` never denies for a client it does not know, and for a client with no hook it says why there is none.

## How the new clients were checked †

Gemini CLI 0.74.1, Qwen Code 0.30.9 and GitHub Copilot CLI 1.0.129 were run on Linux from the files `lajush install` wrote, against a local stand-in for the model that asked first for the client's own shell and then for lajush's `run`. All three refused the first with lajush's reason and ran the second. Kilo Code 7.10.0 ran `run`, and had no shell tool once `permission.bash` was `"deny"`. droid, kiro, kimi, qoder, cline, amp and zed follow their documentation and were not run with lajush.
