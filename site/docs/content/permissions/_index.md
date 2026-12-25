+++
title = "Permissions"
weight = 6
[extra]
group = "Reference"
+++

# Permissions

Maki uses a permission system to decide what each tool is allowed to do and when to ask you first.

Whether a project's `.maki` configuration loads at all is a separate question,
answered once per folder. See [folder trust](/docs/folder-trust/).

## Rule Layers

Rules come from four layers, combined for resolution:

1. **Session rules**, set during the current session and stored with the session, so a resume keeps them
2. **Config rules**, loaded from TOML permission files
3. **Builtin rules**, the hardcoded defaults
4. **Plugin rules**, declared by plugins via [`maki.api.register_permission_rule`](/docs/lua-api/#maki-api-register_permission_rule)

Any matching deny blocks the tool. No exceptions, so a config deny always beats a plugin allow.

A [`tool.<name>.input` hook](/docs/hooks/) runs before any of this. Rules are
resolved against the call as the hook left it, so what the prompt shows you is
what runs.

## Check Flow

For every tool call, each scope resolves like this:

```
tool call
    │
deny rule matches?  ── yes ──►  blocked. no exceptions
    │ no
allow rule matches? ── yes ──►  runs
    │ no
YOLO active?        ── yes ──►  runs
    │ no
plan file write?    ── yes ──►  runs
    │ no
    ▼
default: prompt / allow / deny
```

A plugin can answer the prompt in the user's place through the
[`permission.prompt` slot](/docs/hooks/#permission-prompt).

Deny rules are checked across all layers before anything else, so a deny cannot be bypassed by YOLO or the plan-file auto-allow. In plan mode, writes to any path other than the plan file are rejected before this flow; this applies to the file-write tools only. All other tools, including MCP tools, follow the check flow below as usual. `default` resolves per-tool first, then global; the built-in default is `"prompt"`.

## Builtin Defaults

File-write tools are pre-allowed inside the project working directory (cwd at session start, canonicalized). Paths outside that tree still need a prompt or an explicit allow rule:

| Tool | Scope | Notes |
|------|-------|-------|
| `write` | `<cwd>/**` | Outside cwd requires permission |
| `edit` | `<cwd>/**` | Outside cwd requires permission |
| `multiedit` | `<cwd>/**` | Outside cwd requires permission |
| `edit_lines` | `<cwd>/**` | Outside cwd requires permission |
| `insert_lines` | `<cwd>/**` | Same, when the opt-in tool is enabled |
| `task` | `*` | Subagent spawning always allowed |
| `read` | `<state>/sessions/data/<session>/bash/**` | The calling session's [bash logs](/docs/background-tasks/#bash-logs). Subagents share their parent's session. Other sessions' logs prompt like any path outside cwd |
| `read` | `<state>/sessions/data/<session>/webfetch/**` | The calling session's fetched pages, which `webfetch` saves when a page is too long to return whole. Same rules as the bash logs |

The cwd allow excludes Maki's own config: any `.maki` folder and the global config directory. Code there runs at startup and can allow tools, so a write there always prompts. An explicit allow rule still covers it, and answering the prompt allows that one file rather than its folder.

The memory plugin uses a plugin rule to pre-allow the file-write tools inside its notes directory (under maki's state dir), so the agent can edit memory notes directly without a prompt.

These tools have no builtin allow rule, so they prompt (or follow your `default`) every time unless you add rules:

- `bash` - Shell commands (scopes come from tree-sitter parsing)
- `websearch` - Web search queries
- `webfetch` - URL fetching

Tools that never declare permission scopes (for example `read`, `glob`, `grep`, `index`, `memory`, `skill`, `todo_write`) **skip** the permission manager entirely. They always run. If you need to block one of them, turn the plugin off in `init.lua` (`plugins.read = { enabled = false }`) rather than using `permissions.toml`.

Container tools like `batch` and `code_execution` prompt for each inner tool individually.

Inside `code_execution`, `open()` goes through the `read` and `write` tools, so their rules apply. Metadata and listings (`os.stat`, `os.walk`, `Path.glob`) need the `list` tool and never prompt. Creating a directory also needs `list`, and works only where `write` would run without a prompt. Removing and renaming files needs `bash`.

## TOML Configuration

There are two permission files:

- **Global**: `~/.config/maki/permissions.toml`
- **Project**: `.maki/permissions.toml` in the active Git checkout, or in the
  working directory outside Git (takes precedence over global)

The project file's `deny` scopes always apply. The rest of it waits on
[folder trust](/docs/folder-trust/).

```toml
default = "deny"

[bash]
allow = [
    "cargo *",
    "git *",
]
deny = [
    "rm -rf *",
    "sudo *",
]

[read]
default = "allow"

[mcp.deepwiki]
allow = ["search", "fetch"]

[mcp.github]
deny = ["admin_delete"]
```

Each tool gets its own section with `allow` and `deny` arrays. Values are glob-like scope patterns.

> **Note:** In MCP server sections (`[mcp.*]`), `allow` and `deny` take tool names only. Set a server-wide default with `default = "allow"` or `default = "deny"`. Native tool sections (e.g. `[bash]`) also accept `allow = true`.

### The `default` key

Controls what happens when no allow or deny rule matches. Can be `"prompt"` (built-in default), `"deny"`, or `"allow"`. Set it globally or per-tool:

```toml
default = "deny"

[bash]
default = "prompt"
allow = ["cargo *"]
```

Here everything is denied by default, except `bash` which still prompts, and `cargo *` commands which are allowed.

Project files **cannot** set `default = "allow"` (top-level, per-tool, or MCP).
That value is ignored so a repository cannot grant itself full access. Project
**allow lists** work once the folder is [trusted](/docs/folder-trust/). Put
`default = "allow"` only in the global file.

## Scope Patterns

| Pattern | Matches |
|---------|--------|
| `*` or `**` | Any value (full wildcard) |
| `prefix*` | Values starting with prefix |
| `cmd *` | Bare `cmd` or `cmd` plus args (`pwd *` matches `pwd` and `pwd -L`, not `pwdx`) |
| `dir/**` | `dir` itself or anything under it (path-aware on Windows and Unix) |
| `exact` | Exact match only |

## MCP Tool Permissions

MCP tools use natural TOML nesting. Server names are table keys under `[mcp]`, tool names are array values:

```toml
# Global permissions.toml (default = "allow" is ignored in project files)
[mcp.deepwiki]
allow = ["search", "fetch"]

[mcp.github]
deny = ["admin_delete"]

[mcp.lean-lsp]
default = "allow"               # allow all tools on this server (global only)
```

Tool names must match `^[a-zA-Z0-9_-]{1,64}$` (no dots, max 64 chars). Server names cannot contain dots.

## Permission Prompts

When a gated tool needs permission, Maki asks you.

| Key | Action |
|-----|--------|
| `y` | Allow once (immediate) |
| `s` | Allow for this session (confirm with `Enter` or `y`; any other key cancels) |
| `a` | Always allow for this project (confirm; saved to `.maki/permissions.toml`) |
| `A` | Always allow globally (confirm; saved to `~/.config/maki/permissions.toml`) |
| `n` | Open deny guidance editor (type optional guidance, then `Enter` to deny once; `Esc` cancels) |
| `d` | Deny always for this project (confirm; saved to `.maki/permissions.toml`) |
| `D` | Deny always globally (confirm) |

Session and always-allow / always-deny choices need a second key (`Enter` or `y`) so a fat-finger does not rewrite your rules. Deny-once with `n` lets you type a short reason the agent will see.

The keys are the same in a folder you have not
[trusted](/docs/folder-trust/#in-an-untrusted-folder), even one with no `.maki`
files. There `a` and `d` last for the session instead of reaching
`.maki/permissions.toml`.

ACP clients offer the four options the protocol defines. "Allow always" lasts
for the session, and "Reject always" is a project answer that follows folder
trust like the TUI, reading "Reject for this session" in an untrusted folder.

Plugin [background subagents](/docs/lua-api/#maki-agent-session) follow these
rules, but nobody can answer their prompts, so a call that would prompt is
denied. Give them allow rules for what they run. In plan mode their file writes
are denied too.

### Scope Generalization

When you pick "always allow" (or always deny for MCP), the saved scope is generalized so it stays useful beyond that one call:

- **bash**: `cargo test --all` becomes `cargo *`
- **write / edit / multiedit / edit_lines / insert_lines**: `/path/to/file.rs` becomes `/path/to/**`
- **MCP tools**: always `*` (per-tool, so allowing `deepwiki.search` will not cover `deepwiki.fetch`)
- **webfetch / websearch** (and anything else gated): the exact URL or query string is stored as-is

For MCP tools, both allow and deny decisions generalize to `*` (the entire tool). MCP inputs are opaque JSON with no meaningful scope pattern. Denying a single MCP invocation denies that tool until you revoke the rule with `/permissions`.

## Viewing and Removing Rules

`/permissions` lists the session, project, and global rules. Builtin and plugin rules are not listed. Select a rule and press `Ctrl+D` twice to remove it.

- Removing a project or global rule rewrites its `permissions.toml` and reloads, like `/trust`. The first press warns when the reload would stop background tasks or a running turn.
- An "always" answer saves the rule in the file and in the session. Removing the saved rule removes the session copy too, in every open tab.
- In an untrusted folder only the project's deny rules apply, so only those are listed, and they are read-only.

## YOLO Mode

Toggle YOLO with `/yolo` in the current session. The status bar shows
`[yolo]` while it is on. Maki saves the toggle with the session.
`--yolo` sets the starting value for sessions you have never toggled.
Explicit deny rules still apply. Tools without permission scopes run
without prompting in either mode.

In an interactive [CLI model tab](/docs/cli-models/) with
[Maki project tools](/docs/cli-models/#maki-project-tools), YOLO allows eligible
writes and Bash commands on the host. In a private copy, YOLO approves
eligible private edits, sandboxed commands and checks. Importing those
changes still requires Ctrl+Y. Plan stays read-only. Commands and checks
in a CLI task delegated by a native model still require separate approval.
Maki rejects `--print --yolo` with CLI models.

Set `always_yolo` to start new sessions in YOLO mode.

```lua
-- ~/.config/maki/init.lua
maki.setup({
    always_yolo = true,
})
```

## Bash Command Parsing

Bash commands get parsed with tree-sitter to extract individual commands. Something like `cd /tmp && cargo test` is checked as two separate commands.

Some constructs are too complex to analyze statically, so they always trigger a prompt:

- Command substitution: `$(...)`, backticks
- Process substitution: `<(...)`, `>(...)`
- Subshells: `(...)`
- Arithmetic expansion: `$((...))`
- A pipe, `&&` or `||` on the first line of a heredoc: `cat <<EOF | sh`
- Quotes the parser may read differently than Bash: `"${x:-'...'}"`, `$'it\'s'`

Brace groups `{ ... }` and control flow (`if`, `for`, …) are segmented when possible; they do not by themselves force a prompt the way substitutions do.

## Plugin Permissions

Lua plugins have a separate, unrelated gate. A `plugin.toml` manifest next to the Lua file controls which gated `maki.*` APIs it may call. No manifest means every gated call is denied, including for your own `init.lua`. The [Lua API reference](/docs/lua-api/#plugin-permissions) documents the manifest and lists every permission.

It runs after [folder trust](/docs/folder-trust/) has let the Lua file load, and
limits which APIs the file reaches rather than sandboxing the file.

A plugin that changes the chat input needs `input`, and changing its text also needs `agent` and `session_write`, since Enter sends it. `maki.ui.input_edit` needs `session_read` as well. Enter refuses a `/` command or a `!` line when a plugin that wrote it may not run it itself, see [chat input](/docs/lua-api/#chat-input).

### Session permissions

Three keys cover the session APIs, split by what a call does to the transcript:

- `session_read`: any call that reads what the conversation says, such as `maki.session.export`, `maki.session.messages`, `maki.ui.input` and `maki.ui.input_edit`. It also covers `ev.input` and `ev.text` in a key handler, and a key binding on a key that types text, in any mode.
- `session_write`: any call that adds to, removes, or creates conversation content, such as `new`, `prompt`, `notify`, `delete` and `maki.task.remove`.
- `session_settings`: any call that changes how a session runs without touching its content, such as `set_mode`, `set_title` and `maki.model.set`.

`maki.session.read`, `list`, `live`, `current` and `focus` need none of them. A call that also starts a turn, such as `prompt`, needs `agent` as well. So does `new` with a user turn that starts with `/` or `!`, or is `exit`. `maki.api.run_command` follows the same rules. The [commands page](/docs/commands/#plugin-access) lists what each command needs.

A plugin without `session_read` still receives events, with only their metadata fields. That leaves out `data.text` on `TurnStart` and `InputChanged`, `data.input` on `ToolDone`, and `data.summary` on `CompactionDone`. Maki warns once per plugin and event, naming the event and the keys left out. Events a plugin fires under its own names arrive as fired.

A layer on a tool call or on `permission.prompt` sees the call, so it needs session permissions as well as the tool's own capability. The [price table](/docs/hooks/#rules) on the hooks page lists them.

### Plugin egress: net_hosts

`net = true` lets a plugin reach any public host. `net_hosts` in the same
table narrows that to an allowlist:

```toml
[permissions]
net = true
net_hosts = ["api.acme.com", "*.acme.dev", "127.0.0.1:7777"]
```

A pattern is an exact host or a single leading `*.` label. `*.acme.dev` matches
`api.acme.dev`, and it does not match `acme.dev` or `evilacme.dev`. An empty
list reaches no host at all, which differs from leaving the key out.

Add `:port` to allow one port only, as in `api.acme.com:443` or
`*.acme.dev:8443`. Write an IPv6 address in brackets when it has a port, as in
`[::1]:7777`. A pattern without a port allows every port on that host. Maki
ignores a pattern it cannot read, such as `acme.com:x` or a bare `*`, and logs a
warning naming the plugin.

The list covers the plugin's `maki.net` calls and the `base_url` of any
[provider it registers](/docs/providers/#plugin-providers), so an auth hook
cannot send credentials to a host the manifest does not name. A plugin that
calls `maki.provider.register` must declare a non-empty list.

`maki.net.connect` opens raw TCP and only reaches hosts in `net_hosts`, so
`net = true` alone is not enough for it. Give these entries a port, as in
`127.0.0.1:7777`. A loopback or LAN address also needs
`net.allowed_private_hosts`, as described below.

For an installed [package](/docs/packages/#package-permissions), Maki stores
the hosts with the approval and asks again when an update widens or drops the
list.

## Network Addresses

`webfetch`, `websearch` and every plugin that calls `maki.net` go through one guard. A request to a private, loopback or link-local address is refused, and so is a redirect that lands on one. The model picks these URLs, so a page it reads could otherwise talk it into fetching `http://169.254.169.254/` or an admin panel on your LAN.

To reach a service on your own machine or network, list it in [`net.allowed_private_hosts`](/docs/configuration/#net). An allowed host also keeps plain `http://` instead of being upgraded to `https://`, since a service on your LAN rarely has a certificate.

A provider plugin calling its own origin also skips the guard, since chat requests already go there. This covers an origin you set with `<SLUG>_BASE_URL` or `providers.toml`, and a built-in provider's default. It does not cover a `base_url` that a third-party plugin declares.

Maki reads proxy variables the way curl does: `HTTPS_PROXY`, `ALL_PROXY` and `NO_PROXY` in either case, and `http_proxy` (lowercase only) for plain `http://`.

A host Maki cannot resolve is left to the proxy. Sandboxes such as nono need this, because they block DNS and only let traffic out through their proxy. A host that resolves to a private address is still refused. Two cases always resolve locally: `maki.net.connect`, which skips the proxy, and `socks4://` or `socks5://` proxies, which take an address. Use `socks4a://` or `socks5h://` to let the proxy resolve names.

## Session Persistence

When you save a session, its permission rules are saved too. Loading the session restores them.

## External agents

Direct agents require [folder trust](/docs/folder-trust/). Review the plugin,
its command and the external CLI configuration before granting trust.
The Vibe read profile runs in the checkout, limits the requested tools and
denies permission requests. The external process can read files your account
can access. Maki path rules do not confine that process.

The native `acp` tool can delegate work when its plugin and tool permissions
allow it. A scope such as `acp:vibe:read` controls dispatch. Review any
returned artifact before approving a separate import.

With [Maki project tools](/docs/cli-models/#maki-project-tools), each edit and
Bash command uses Maki's permission checks, session grants and saved
rules. A deny on a single write path or command leaves other operations
available. Maki still blocks the session if a read restriction cannot
be enforced. Built-in read tools do not declare permission scopes.

Open `/mcp` to let this Build tab call configured MCP tools through
Maki's Python interpreter. Each call follows your
[MCP tool permissions](#mcp-tool-permissions). A server can access
files and services outside the project. Its credentials stay with Maki.
The CLI receives tool names, argument names and results.

For private edits, Maki checks the project paths reported by
the ACP plugin against your file permissions. The built-in project rule
usually allows edits to the private copy. If the plugin supplies only a
description, Maki asks for approval unless YOLO is on. Applying changes
to the checkout always requires a separate confirmation.

An interactive CLI tab can ask for a read-only Maki research task.
The model must support a read-only worker. Maki checks the built-in
`task` tool and the worker scope. Unless [YOLO mode](#yolo-mode) is on,
you approve the exact question once, even with a saved tool grant.
The worker starts on the same CLI model in the trusted checkout. It
cannot run commands, edit files or delegate again. In Build with Maki
project tools, `/workflow` lets Python request the same research tasks
under the same approval rules. Plan and Build sessions keep their own
conversations.

### Compact source tools

The [compact source tools](/docs/cli-models/#compact-source-tools) check folder
trust and Maki read permissions during each call. They accept regular
UTF-8 files up to 2 MiB. They reject links, nested mounts, Git metadata,
common credential paths and the ACP plugin's `deny_read` patterns.
These limits apply to the Maki tools. The CLI controls its own reads.

The ACP plugin offers Python only when Maki's built-in `code_execution`
tool is enabled and permitted. Scripts run in the Monty interpreter.
They can call the checked `read`, `index`, `grep` and `glob` tools,
including from `gather()`. Each function requires its own built-in tool.
In Plan and private Build, scripts cannot open files directly, edit files,
run commands or access the network. A denied call in `gather()` returns an `[ERROR]`
string in its own position. Other results stay available.

Claude uses one session-local MCP server over ACP. The adapter opens an
authenticated loopback listener for the connection. Vibe uses its client
tool interface. Neither receives the parent session's MCP configuration.

### Offline commands

The ACP plugin offers [offline commands in Build](/docs/cli-models/#review-changes)
by default. Interactive tabs use the built-in Bash permission parser.
For example, an allow rule for `git status` leaves `echo other` subject
to approval in `git status && echo other`. [YOLO mode](#yolo-mode)
can skip the prompt. Delegated commands still need separate approval.
The sandbox requires Linux
with Bash, Git, Python 3 and Bubblewrap in `/usr/bin`.
The systemd user manager must support cgroup v2 memory, CPU and task
limits. Enable the bundled Bash tool. Any command denial, even a scoped
one, disables the bridge because a project script can start other commands.

Claude Code 2.1.339, 2.1.354 or 2.1.357 with adapter 0.115.0 requests
`mcp__maki__bash` over the local MCP server. Vibe 3.2.7 with harness 0.1.49 and Vibe 3.2.4 with
harness 0.1.44 request `maki.run_command`.
The CLI's own shell stays disabled. Plan, print mode and unattended tasks
cannot approve commands.

When prompted, review the command, directory and revision. The command
includes any [RTK rewrite](/docs/token-economy/#cli-models). Ctrl+Y allows
it once. Press **n** to decline. Task grants do not cover commands.
The tool accepts one printable ASCII line up to 384 bytes.

Each run gets a fresh writable copy at `/project`. Git compares it with
the initial private copy. Host Git history, remotes, login files, network
access and service sockets are unavailable. Include dependencies in the
private copy. The signed-in CLI receives the exit status and up to 12 KiB
of output, which can send project data to the model.

The sandbox limits a command to one CPU, 1 GiB of RAM, 64 tasks and
25 seconds. The project and temporary directory each have 256 MiB of
writable space. Both disappear at exit. File edits made through the
CLI remain available for separate review.

### Offline Cargo checks

The two fixed Cargo checks are off by default. To [enable checks for Claude
or Vibe](/docs/cli-models/#review-changes), use Linux with
Bubblewrap, a systemd user manager with cgroup v2 limits, and the system
Rust toolchain with Clippy in `/usr/bin`. A command denial, including a
scoped `bash` denial, disables checks. A task grant covers the private
edits only.

Claude uses the same local MCP server for checks. To offer only the
check tool on this server, set `sandbox_commands = false` and
`compact_tools = false`. Plan sessions and unattended workers have no
check tool.

When prompted, check the full command, working directory and revision.
Ctrl+Y allows that invocation once. Press **n** to decline. The available
commands are

```sh
/usr/bin/cargo test --frozen --lib --jobs=1
/usr/bin/cargo clippy --frozen --lib --jobs=1 -- -D warnings
```

Both can execute project code, including build scripts. They run in a
separate sandbox with a read-only copy at `/project`, a temporary home and
disposable build output. The signed-in CLI stays outside. The command has
no network or host Cargo cache. Commit a lockfile and include any required
vendored dependencies in the private copy.

The worker receives up to 12 KiB of output per invocation. This output
can reach the model through your signed-in CLI. The sandbox
limits a check to one CPU, 1 GiB of memory, 64 tasks and 25 seconds.
The writable temporary filesystem holds 256 MiB. A failed or missing
check leaves the edits available for review. Approval to import files is
separate.
