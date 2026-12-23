+++
title = "CLI"
weight = 11
[extra]
group = "Reference"
+++

# CLI

`maki` without a subcommand starts the TUI. Subcommands cover auth, models, usage reports, MCP OAuth, updates, and a few debug helpers. Many flags only apply to one of three run paths: **TUI**, one-shot **`--print`**, or **SDK** (`--print --input-format stream-json`).

```bash
maki [OPTIONS] [PROMPT]
maki <COMMAND>
```

If you pass a prompt (or pipe stdin) without `--print`, the TUI still opens and that text is the first message. With `--print`, Maki runs non-interactively and exits when done.

## Flags by run path

| Flag | TUI | `--print` | SDK (`stream-json`) |
|------|-----|-----------|---------------------|
| `-m` / `--model` | yes | yes | yes |
| `--yolo` | yes | yes | yes (or `--permission-mode bypassPermissions`) |
| `--no-plugins` / `--no-commands` / `--no-jit` | yes | yes | yes |
| `--allowed-tools` / `--disallowed-tools` | yes | yes | yes |
| `-c` / `--continue`, `-r` / `--resume` | yes | yes | yes |
| `--exit-on-done` | yes | n/a (always exits) | n/a |
| `--background-timeout` | with `--exit-on-done` | yes (turns moves on) | yes (turns moves on) |
| `--image` | error (use Ctrl+V paste) | yes | error (send images over the wire protocol) |
| `--verbose`, `--output-format` | no | yes | stream only |
| `--system-prompt`, `--append-system-prompt` | yes | yes | yes |
| `--session-id`, `--fork-session` | yes | yes | yes |
| `--max-turns`, `--max-budget-usd` | error | yes | yes |
| `--permission-mode` | error | error | yes |
| `--include-partial-messages` | no | no | yes |

`no` means the flag is ignored. `error` means Maki exits before the run starts. Subcommands reject `--image`, `--max-turns`, `--max-budget-usd`, `--permission-mode` and the system prompt flags, except that [`maki acp`](#maki-acp) and [`maki prompt`](#maki-prompt) take the system prompt flags.

### Shared flags (detail)

| Flag | Description |
|------|-------------|
| `-p`, `--print` | Non-interactive run. See [Headless Mode](/docs/headless/) |
| `--image <PATH>` | Attach an image in `--print` mode (repeatable). Paths must be png, jpeg, gif, or webp |
| `-m`, `--model <SPEC>` | Model as `provider/model-id`. Fallback: last used (skipped when its provider is gone, has no key, or the model policy excludes it) → `provider.default_model` in config → auto-detect from available providers |
| `--verbose` | Full turn-by-turn messages in `--print` output |
| `-c`, `--continue` | Resume the most recent session in this directory |
| `-r`, `--resume <ID>` | Resume a specific session (aliases: `-s`, `--session`) |
| `--output-format <text\|json\|stream-json>` | Output shape for `--print` (default `text`) |
| `--input-format <text\|stream-json>` | With `--print`, `stream-json` enters SDK mode |
| `--no-commands` | Skip custom commands from `.maki/commands`, `.claude/commands`, etc. |
| `--no-plugins` | Skip user `init.lua` (global and project); keep the Lua host and builtin plugins so tools and the default keymap still load |
| `--no-jit` | Run plugin Lua on the interpreter with full debug info |
| `--yolo` | Skip permission prompts on gated tools (alias: `--dangerously-skip-permissions`). Deny rules still apply |
| `--trust` | Load the project's `.maki` config for this run without asking, recording no decision. See [Folder Trust](/docs/folder-trust/#containers-and-ci) |
| `--exit-on-done` | Exit when the agent finishes (TUI automation wrappers). Waits for running background tasks, bounded by `--background-timeout` |
| `--background-timeout <SECS>` | How long a run waits for [background tasks](/docs/background-tasks/#headless-sdk-and-acp) after it ends, at most a week. Unset, moves are off in `-p` and SDK mode, on in ACP, and `--exit-on-done` waits `600`. `0` turns moves off everywhere. Global, so it goes before a subcommand |
| `--allowed-tools <LIST>` | Comma-separated allow list (PascalCase or snake_case) |
| `--disallowed-tools <LIST>` | Comma-separated deny list |
| `--session-id <ID>` | Write this run under a chosen id. Errors if a session already exists under it, unless `-r` / `-c` is continuing that same session |
| `--fork-session` | Copy the resumed session's history under a new id, leaving the original untouched. See [Sessions](/docs/headless/#sessions) |
| `--max-turns <N>` | Cap agent turns (`--print` and SDK) |
| `--max-budget-usd <USD>` | Stop the session once its spend, subagents included, reaches this many dollars (`--print` and SDK). The request that crosses the cap finishes; the next one does not start, and the SDK result is `error_max_budget_usd`. A model Maki has no price for never counts toward the cap, and Maki warns once when that happens |
| `--system-prompt <TEXT>` | Replace the main agent's whole system prompt, so project instructions are dropped too. Subagents keep their own |
| `--append-system-prompt <TEXT>` | Add text to the end of the main agent's system prompt. Subagents do not get it, so put text they need in `AGENTS.local.md` |
| `--permission-mode <MODE>` | SDK: `default`, `acceptEdits`, `plan`, or `bypassPermissions` |
| `--include-partial-messages` | Stream partial deltas in SDK mode |

Pass the system prompt flags again when you resume a session. Other text, or none, rebuilds the prompt and [starts the cache over](/docs/context/#one-prompt-per-session).

### Tool name lists

`--allowed-tools` / `--disallowed-tools` accept Claude Code PascalCase (`Read,Edit,Bash`) or snake_case (`read,edit,bash`). Maki lowercases PascalCase to snake_case and checks the result against the built-in tool names, so `CodeExecution` works but `MultiEdit` errors: it normalizes to `multi_edit`, and the tool is called `multiedit`. Write `multiedit` or `edit_lines` as-is. Unknown names in `--allowed-tools` error out with the list of valid names. `--disallowed-tools` skips them. The edit plugin's sub-tools (`multiedit`, `edit_lines`, `insert_lines`) are valid names here even when disabled. Listing a disabled tool has no effect until you enable it in config.

### Permission modes (SDK)

| Mode | Effect |
|------|--------|
| `default` | Normal permission prompts |
| `acceptEdits` | Accepted for Claude Code compatibility; currently same as `default` |
| `plan` | Agent mode plan with plan file `./plan.md` under cwd |
| `bypassPermissions` | Same as `--yolo` for the SDK path |

If both `--yolo` and `--permission-mode` are set, the explicit mode wins. Unknown mode names warn and fall back to `default`.

Several other Claude Code flags are accepted and ignored so existing scripts keep parsing. Maki prints a warning when you pass one of them.

## Subcommands

### `maki auth`

```bash
maki auth login [provider]   # interactive picker if omitted
maki auth logout <provider>
maki auth status
```

`login` stores credentials under the state directory and can write plan / base URL choices into `providers.toml` (see [Configuration](/docs/configuration/#directory-layout) for the platform path). OpenAI and Copilot have dedicated flows; other providers prompt for a key (and a plan when the provider has more than one). Custom providers can be created from the interactive picker.

`status` shows each provider as configured (key on disk), env-only, or missing.

### `maki models`

```bash
maki models
maki models --refresh    # refresh plugin model lists and models.dev
```

One spec per line, warnings on stderr. Built-in and script providers are listed live, catalog-backed providers from the models.dev cache, which expires after 24 hours and supplies model pricing and context windows. `--refresh` refetches it. When the refetch fails, the cached catalog stays in place, the list still prints, and the command exits non-zero.

Plugins can refresh their own lists before Maki prints them. A plugin
refresh failure prints a warning. See [CLI models](#cli-models) for
Claude Code and Vibe.

### `maki session`

```bash
maki session list            # sessions for the current directory
maki session list --global   # sessions from all projects
maki session list --json     # machine-readable JSON array
maki session delete <id>     # asks first, -f skips
maki session export <id>     # JSON transcript to stdout
maki session import [FILE|-] # store a transcript, print the new id
```

Prints stored sessions as a table (id, title, project directory with `$HOME` collapsed to `~`, last update as a relative age), newest first. `--json` prints one JSON array of the same summaries instead, for scripts. A listed id works with `maki -r <id>` to resume it. `delete` removes the session log along with its archives and index entries, and asks for confirmation first unless you pass `-f` / `--force`. Without a terminal to ask on, it refuses outright. A maki that already has the session open will not notice the delete and will lose the rest of that conversation, so close it first. Inside the TUI the same data lives behind `/sessions` (`Ctrl+P`), where `Ctrl+D` deletes.

#### Export and import

`export <SESSION_ID>` prints one JSON document to stdout. It reads the session without claiming it, so it also works for a session whose model this machine cannot run. When another maki has the session open, you get the session as last saved, and a notice on stderr says so.

`import` reads the document from `FILE`, or from stdin when `FILE` is omitted or `-`. It stores the result as a new session in the current directory's project. It prints only the new id on stdout, so `id=$(maki session import < file.json)` works. Continue it with `maki -r <id>`.

On failure, `import` stores nothing and exits non-zero. The error names the place in the document, such as `messages[12].content[2]`. Indexes start at 0, as in the JSON. A document with no messages left after repair is refused, such as one whose only message holds an orphan tool result.

The document has these fields:

| Field | Meaning |
|-------|---------|
| `format` | Version of the document format, currently `1` |
| `model` | Model spec as stored. Import keeps any string and resolves it when the session opens. When it is missing or blank, no model is stored and the session opens on the default model. In the TUI, `maki.session.new` uses the focused tab's model instead |
| `mode` | `build` or `plan` |
| `thinking` | Thinking setting, spelled as in `/thinking` |
| `fast` | Fast mode on or off. Off when missing |
| `title` | Session title. Import keeps a given title and only collapses its whitespace to single spaces. When it is missing or blank, import generates one from the history |
| `facts` | The date, working directory, model, instructions and hints the model was last told. On import the model is told what changed |
| `messages` | The conversation in the same shape [`maki.session.messages`](/docs/lua-api/#maki-session-messages) returns |

Import drops top-level fields it does not know, so keep your own metadata outside the document. A `format` newer than the importer supports fails with "exported by a newer maki". Thinking blocks and their signatures are dropped on import, because they are bound to a system prompt the new session will not have. Orphan tool results and a dangling final tool call are repaired the way a resume repairs them. A content block of a known type that does not parse, or one without a `type`, is refused. A block of a type this maki does not know is kept as it is.

#### Move a session

To continue a session on another machine, export it and import the file there:

```bash
maki session export <id> > session.json
scp session.json server:
ssh -t server 'cd ~/code/my-app && id=$(maki session import ~/session.json) && maki -r "$id"'
```

The import stores the session under the directory you run it in, with a new id. The first run there tells the model the new working directory and date, so it does not keep acting on the old ones. If the `model` in the file is not available on the target machine, the session opens with a warning and falls back like any other resume.

A plugin can do the same without the CLI. `maki.session.export` returns the document as a table, and `maki.session.new` takes it back. This sends the focused session to a server and pulls it back later, with the `upload` and `download` helpers left to you:

```lua
-- hand off from the focused session
local id = maki.session.current()
local doc = assert(maki.session.export({ session = id }))
doc.messages = redact(doc.messages)
local url = assert(upload(maki.json.encode(doc)))
maki.notify("continued at " .. url)

-- pull it back
local back = maki.json.decode(assert(download(url)))
back.focus = true
assert(maki.session.new(back))
```

`export` needs the `session_read` permission and `new` needs `session_write`. Let `redact` edit a copy made with [`maki.deepcopy`](/docs/lua-api/#maki-deepcopy), which keeps `maki.NIL` and empty arrays intact. Without `prompt` or `focus`, `new` only stores the session. Where settings come from and which frontends can open it are in the [`maki.session.new` reference](/docs/lua-api/#maki-session-new).
### `maki usage`

```bash
maki usage                     # monthly table for the current project
maki usage --by week --global  # weekly table across all projects
maki usage --model sonnet      # only models whose spec contains "sonnet"
maki usage --since 2026-10-01  # only sessions started from October on
maki usage --json              # machine-readable JSON
```

Reports token usage and cost per model and provider, bucketed by day, week, month (default), or year. It reads the stored session logs and the usage ledger beside them under the state directory (see [Configuration](/docs/configuration/#directory-layout)) and writes nothing.

| Flag | Effect |
|------|--------|
| `--by <day\|week\|month\|year>` | Bucket size, default `month` |
| `-g`, `--global` | All projects instead of the current one |
| `--project <DIR>` | One specific project directory. Conflicts with `--global` |
| `--model <SUBSTR>` | Keep model specs containing this substring, case-insensitive |
| `--provider <PROVIDER>` | Keep models from this provider, the part before the first `/` |
| `--since <DATE>` | Only rounds billed on or after DATE (`YYYY`, `YYYY-MM` or `YYYY-MM-DD`) |
| `--before <DATE>` | Only rounds billed before DATE (`YYYY`, `YYYY-MM` or `YYYY-MM-DD`) |
| `--json` | Print a JSON object instead of the table |

The table has one row per period and model, a TOTAL row for each period, and a grand TOTAL row. Models with no known price show `-` under COST. The JSON output carries the model rows under `rows` and the per-period sums under `subtotals`.

Rounds are recorded in a ledger beside each session, so a round counts toward the period it was billed in and keeps the model it ran on. A session that crossed a month boundary splits across both months.

Sessions written before that ledger existed recorded no rounds. Those count entirely toward the period they began in, and a session with no per-model breakdown, like a headless run, prices its whole total against the model it recorded.

### `maki mcp`

```bash
maki mcp auth <server>     # OAuth for an HTTP MCP server
maki mcp logout <server>   # drop stored tokens
```

Server names come from your [MCP config](/docs/mcp/). On a machine without a browser, `auth` prints a URL you open elsewhere and paste back.

### `maki update` / `maki rollback`

```bash
maki update            # install latest release
maki update -y         # skip confirmation
maki update --no-color
maki rollback          # previous version
```

Uses the same install locations as the install scripts.

Packagers can turn both commands off, along with the startup check for a new version, by setting `MAKI_DISABLE_UPDATE` at build time to anything but empty or `0`. They then exit with an error that points to the package manager.

```bash
MAKI_DISABLE_UPDATE=1 cargo build --release
```

### `maki acp`

```bash
maki acp
maki acp -m anthropic/claude-sonnet-4-6
maki acp --yolo
maki --no-jit acp
maki --append-system-prompt "..." acp
```

Starts an [ACP](/docs/acp/) server on stdio for editors like Zed. Subcommand flags are only `-m` / `--model` and `--yolo`. Global flags like `--no-jit` must come before the subcommand.

### `maki index`

```bash
maki index path/to/file.rs
```

Runs the `index` tool on a file and prints the skeleton, so you can see what the agent will get before a session. Builtin plugins always load here; `--no-plugins` only skips user `init.lua`.

### `maki prompt`

```bash
maki prompt                  # rendered system prompt (default: system variant)
maki prompt research
maki prompt general
maki prompt --plan           # system prompt + plan-mode reminder (system only)
maki prompt --tools          # tool definitions as JSON
maki prompt --tools --names  # tool names only, one per line
maki --append-system-prompt "..." prompt   # preview with appended text
```

Debug helper for inspecting the prompt and tool surface the agent sees. `--plan` works only on the system variant. The system prompt flags also need the system variant, without `--tools`.

### `maki migrate`

```bash
maki migrate xdg
maki migrate providers
```

`xdg` moves `~/.maki/` into the platform directories. Maki already does this on startup, so you only need it for a symlinked `~/.maki/` or to retry a move that failed. See [Configuration](/docs/configuration/#moving-from-maki).

`providers` lists the old provider scripts that no Lua plugin replaces yet, and prints a prompt that asks a coding agent to port them. The prompt goes to stdout, so `maki "$(maki migrate providers)"` starts maki on it. See [Migrating from provider scripts](/docs/providers/#migrating-from-provider-scripts).

### `maki trust`

```bash
maki trust add [PATH]
maki trust add [PATH] --yes
maki trust remove [PATH]
maki trust list
```

Records whether a folder's `.maki` configuration may load. `PATH` defaults to
the current directory, `--yes` skips the confirmation, and `list` shows trusted
and rejected folders. See [Folder Trust](/docs/folder-trust/) for what is gated
and for the `--trust` flag that grants trust for a single run.

## Everyday examples

```bash
# TUI on a project
cd ~/code/my-app && maki

# One-shot with YOLO and a model pin
maki -p --yolo -m anthropic/claude-sonnet-4-6 "summarize the architecture"

# Resume yesterday's session
maki --continue

# List models, then log in
maki models
maki auth login

# Inspect tools without starting a session
maki prompt --tools --names
```

For JSON / stream-json output, stdin prompts, and SDK wire mode, see [Headless Mode](/docs/headless/).

## CLI models

With the ACP plugin installed globally, choose Claude Code or Vibe in
`/model` (Ctrl+L). You can also type `/model claude-code/haiku` or
start Maki with the exact name from `maki models`.

```sh
maki -m claude-code/haiku
maki -m vibe/current
```

To discover models in the local Claude edition, add `claude-code/*` to
`plugins.acp.read_models`. Add it to `code_models` to enable Build for
the same models. Keep any existing entries for other CLIs.

```lua
read_models = "claude-code/*,vibe/*",
code_models = "claude-code/*,vibe/*",
```

Open the model picker with **Ctrl+L** and press **Ctrl+R** to refresh
the list in place. Your search and open tabs stay active. From a shell,
run `maki models --refresh` to update the saved lists for future sessions.
Both actions read the signed-in CLI catalogs without sending a prompt.
An ordinary launch uses the saved lists.
In the picker, a family name shows the version reported at last refresh.
For example, `claude-code/opus` follows the CLI default. Select
`claude-code/opus-5.5` to keep that version when the default changes.
The older spelling `claude-code/opus-5-5` selects the same model.
Use the names listed on your machine.

```sh
maki models --refresh
maki -m claude-code/opus-5.6
maki -m claude-code/fable-5.2
```

`vibe/current` uses the model in the Vibe configuration. For a named Vibe
model, use its entry in `/model`. Maki checks the reported selection before
sending the first prompt. Sign in with the corresponding CLI. The CLI
controls billing and Vibe can use a configured API provider.

A fresh interactive session opens in **Build** when the project is
trusted, the plugin supports editing and your permissions allow it.
Build uses a [private copy](#review-changes) by default. You can enable
[Maki project tools](#maki-project-tools) for direct edits and commands.
**Plan** is read-only. Press Tab at an
idle prompt to switch modes. Each mode has its own conversation and draft.
Switching back returns to the previous one while it remains open.
When both modes confirm the same model, Maki can attach the most recent
completed exchange to your next prompt. Use `/handoff` to see the quote
or `/handoff clear` to remove it. See [mode context](/docs/context/#cli-model-sessions).

Press Ctrl+H to see the shortcuts available in this tab. In Build with
[Maki project tools](#maki-project-tools), type `!git status` to run a
command yourself. Maki runs it on the host immediately. The next prompt
in this tab includes the command and its output once it finishes.
Use `!!git status` to keep both local. In Plan, private copies and folders
with reviewed deletions, Maki leaves shell commands in the editor.

Choosing a model while in Plan keeps you in Plan. Switching to or from
a CLI model opens a separate tab and attaches
[recent conversation context](/docs/context/#cli-model-sessions) to your
next message. Use `/handoff` to preview it or Esc to start fresh.
Use `/sessions` to return to the original conversation. To start in Plan
explicitly, add `--agent-profile read`. Print mode always uses Plan.

The picker saves your choice for future runs. Maki stores the owning
plugin and its original selector so another plugin cannot take over a
saved session by claiming the same name. Older selectors such as
`@acp/vibe` still work. Older plugins can use `--agent NAME`.

If these are your only models, `maki` opens the picker before native login.
Escape closes it without saving or starting a CLI. The picker can also
start a native model. It uses locally known models until native discovery
is running. SDK mode requires a native model.

Keep plugin settings in global `init.lua`. Project overrides for the
plugin block registration. An allowlist or exclusion in either model
configuration blocks CLI models, including the `acp` tool. To set a default
before you have saved a choice, put this in your global `init.lua`.

```lua
maki.setup({ provider = { default_model = "vibe/current" } })
```

The built-in Vibe launcher checks your configuration before starting.
Project `.vibe` overrides, `config.d` fragments, custom agents, hooks,
plugins, provider credential commands, MCP servers and tool settings can
block launch.
Use absolute PATH entries outside the project. Keep the Vibe coding
interpreter, Claude executable, Node.js and Claude adapter outside the
project too. Maki checks symlink targets before launch. To keep
your usual Vibe settings intact, set up a separate home outside the project.

```sh
VIBE_HOME="$HOME/.vibe-maki" vibe --setup
VIBE_HOME="$HOME/.vibe-maki" maki -m vibe/current
```

Check the provider and model in the new configuration before sending a
prompt. Leave hooks, plugins, MCP servers and tool grants disabled.
The launcher cannot detect configuration changes made after startup.

In an interactive CLI tab, you can ask for a second opinion.

> Use a Maki task to check how the parser handles missing files.
> Ask the worker for file and line references.

With [compact tools](#compact-source-tools) and the built-in `task` tool
enabled, Maki asks you to approve the model and the complete question
unless [YOLO mode](/docs/permissions/#yolo-mode) is on. Press `Ctrl+Y` to
approve one request. The worker starts a fresh conversation
on the same CLI model and reads the checkout. It cannot see edits
that are still in a private copy. Press `Esc` to cancel the parent and its worker.

Research uses additional tokens. The task row shows the worker count
when the CLI reports it. Workers cannot delegate again. Set
`research = false` in the global ACP plugin options to turn off these
requests in new tabs.

To delegate from a native model, select a worker in the picker and press
`#` to assign the weak tier. Ask the parent to run a research task with
`model_tier = "weak"`. If you enable `plugins.task.allow_model`, the parent can
also specify the exact ID with `model = "vibe/current"`. This requires a plugin
revision that registers a task tool. External workers accept `research` tasks
with plain text results. Maki rejects structured output, thinking overrides,
steering and requests for the parent session's tools or MCP servers
before starting a worker. The ACP plugin can offer its own
[compact source tools](#compact-source-tools).
The task row shows the worker, profile and any reported token count.
The parent incurs its own usage. Worker tokens do not establish which
account paid for the request.

With file editing enabled, use a `general` task for a private copy.
The task row shows the artifact ID when the worker reports changes.
Ask the parent to run `acp_import` with that ID and `dry_run = true`
before selecting files to apply. Keep the same parent session or resume
it with `-r ID`. A different session cannot import the artifact.

In workflow mode, try this prompt after assigning the weak tier.

> Use gather to run two research tasks in parallel. Set model_tier to weak
> for both. Have one task summarize the README and the other find the test
> commands. Return plain text and cite the files each task read.

To allow exact IDs, add this setting to your global configuration.

```lua
maki.setup({ plugins = { task = { allow_model = true } } })
```

> Use a research task with model `vibe/current` to find where the CLI parses
> model names. Return file paths and function names.

On first interactive use, Maki can ask you to trust the folder.
Accepting saves folder trust for later runs, including native sessions.
Use `--trust` for one run only. Escape cancels a pending connection.
If the project loses its recorded trust, Maki stops the active turn
when it detects the change and blocks the next prompt.
Review the folder and restart Maki to continue.

Maki blocks direct launches and further prompts if a deny rule covers
`read`, `grep`, `glob`, `index` or all tools,
even for a single path. A deny default for these tools also blocks access.
With the matching ACP plugin, Maki checks the profile scope (for example
`acp:vibe:read`) and blocks delegated workers under the same read restrictions.
Plan and private Build sessions use the CLI's own file tools. These
checks cannot stop a file read in a running CLI.

### Session controls

CLI models use the same Maki editor, command palette, keybindings and
plugin commands as native models. Type `/` to open the palette. Use the
arrow keys to select a command and Tab to complete its name. For `/yolo`,
`/compact`, `/usage`, `/close`, `/exit`, `/apply` and `/discard`, Enter on a
partial name completes it first. Press Enter again to run it.

Use `/permissions` to review the rules. Toggle [YOLO mode](/docs/permissions/#yolo-mode)
with `/yolo` to skip eligible prompts. With [Maki project tools](#maki-project-tools),
this includes commands on the host. A private copy still requires Ctrl+Y
to import changes.

After a completed turn, use `/fork` to continue the conversation in a new
tab. Use `/btw QUESTION` to ask about it without changing the conversation.
The side question runs without tools. Maki leaves it out of session history,
but the CLI may keep its own transcript.

Both commands require a live Plan session or a Build session with
[Maki project tools](#maki-project-tools). For Claude Code, enable
[session persistence](/docs/context/#cli-model-sessions) for that mode
before you start the conversation.

Use `/fast` when Claude Code offers fast mode for the selected model.
Maki waits for the CLI to confirm the change. Fast mode can cost extra.
Maki leaves it off when you reopen or fork a tab. Vibe doesn't offer this
switch.

Use `/close` to close the current tab or `/exit` to quit Maki.
Open the keybinding list with `/help` or Ctrl+H. Use `/theme` to preview
a color theme. Press Enter to save it or Esc to restore the previous theme.

Use Ctrl+P or `/sessions` to switch conversations. Use `/rename TITLE` to
name the current one. In the original trusted directory, selecting a saved
[Plan or Build session](/docs/context/#cli-model-sessions) reconnects to
its CLI when possible. The same applies to `maki -c` and `maki -r ID`.
Use `maki -m vibe/current -c` to limit the search to that model.
If the CLI cannot reconnect, you can still read the saved history.
Maki rejects a piped prompt in a history-only session.

From an idle Plan or Build tab, use `/new` or press Ctrl+N in the browser
to start a blank conversation with the same model, mode and thinking
level. Press Up to recall an earlier prompt in the same directory.
The CLI starts when you send the first prompt. If it rejects the selected
level, Maki keeps the prompt in the editor. Use `/thinking` to change it.

Plugin keybindings can edit the focused draft, undo and redo changes,
recall input history and submit plain messages in a connected tab.
Press Enter yourself to send the first prompt in a
blank tab or a prompt with [attached context](/docs/context/#cli-model-sessions)
attached. Maki checks plugin permissions again before sending queued
text. If a plugin loses access, the unsent text returns to the editor.

In the browser, press Ctrl+D twice to delete a conversation. An open
external tab keeps its history while it has a running turn, queued
prompts, a draft or changes awaiting review.
You can delete the last native session from an external tab once the
native session is idle and its drafts are clear. Use `/model` to open a
native session again. Closing the last remaining tab exits Maki.

The status bar shows the model, thinking level and context use when the
CLI reports them. Use [`/context` and `/compact`](/docs/context/#cli-model-sessions)
to inspect cache counts and summarize a long conversation.

Use `/thinking` to inspect the current setting.
When the agent offers a choice, `/thinking` opens the picker. Press
Alt+, or Alt+. to step down or up, or type a level such as `/thinking low`.
External tabs accept only the levels the agent offers.

Use the arrow keys to edit a prompt or recall prompts from this tab.
After a successful reconnect, Up recalls prompts from the same conversation.
Press Ctrl+L to open the model picker or Ctrl+P to browse sessions.
Page Up and Page Down scroll a full page. Ctrl+U and Ctrl+D scroll half
a page. With an empty prompt, End
returns to the latest reply.

Prompts you submit during a turn appear above the editor. Ctrl+Q removes
the first one. Use `/queue` to select a prompt with the arrow keys, then
Enter to remove it or Esc to return to the editor.

With the editor focused and the palette closed, Esc cancels the current
prompt and stops the queue. Maki returns unsent prompts to the editor
above your draft. It does the same if the connection drops or the reply
cannot be saved. Copy the draft before closing the tab with `/close`.

Ctrl+C copies selected input. With no selection, it clears the draft.
With an empty editor, Ctrl+C cancels the current turn or quits if idle.
If another tab is working, press Ctrl+C again to confirm quitting.

Use `/reload` in any tab to reload configuration and plugins. Maki keeps
your CLI drafts in memory across the reload, even if a tab reopens as
history. Finish queued prompts and clear drafts edited by plugins first.
The new plugin host cannot verify the previous plugins' permissions.
If Maki warns about running work, use `/reload!` to stop it.
Maki keeps the tabs in order and reconnects eligible
conversations. Other CLI tabs open as local history. If a Build tab had
unapplied changes, return to its original directory and use `/review`
while the changes are still available.

Tool calls appear inline in the order the agent reports them. Each row
updates in place. If a turn ends without a final status for a call, the
row shows `unconfirmed`. Use `/tools` to jump to the first call in the
latest turn. When the CLI reports several project files, additional
locations appear below the tool. [Maki project tools](#maki-project-tools)
show commands, results and edit diffs in the chat. Click a truncated
result to expand it. When you reopen the conversation, Maki shows up to
64 tool summaries from the last turn. The expanded results and file
locations are only available in the live tab.

All tabs share one list in opening order. Shift+Tab moves to the previous
tab from a CLI model. Closing a saved conversation returns to the previous
session if it is still open.

Finish or cancel active CLI work before using `/cd`. It disconnects idle
CLI sessions and keeps their history in the original directory. From a
CLI tab, `/cd` starts a blank conversation with the same model and mode in
another directory of the trusted checkout. Return to the original directory
to review changes. For a different project, start Maki there so it can
load the project's trust settings and plugins.

See [session recovery](/docs/context/#cli-model-sessions) and
[headless mode](/docs/headless/#cli-models) for one-shot prompts.

### Maki project tools

Set `native_tools = true` in the global `plugins.acp` options and open a
new Build tab. Check for **Project files · Maki tools** before sending a
prompt. Try this in a trusted directory, with or without Git.

> List the files here. Read notes.txt and fix the typo on line 3.

Maki lists, reads and edits the actual files, including untracked files.
**Edits take effect immediately.** There is no import step. Bash runs on
the host with your environment and [normal permissions](/docs/permissions/).
Review commands in the usual prompt. If several commands need approval,
Maki asks one at a time. A session rule also covers matching commands
still waiting for approval. With YOLO on, commands can run
without prompting. The offline command limits do not apply.

Keep `compact_tools` enabled. Leave `prepare`, `dependencies` and
`deny_read` empty. Use a CLI version that supports
[compact source tools](#compact-source-tools). The plugin disables the
CLI's built-in file and shell tools in this mode. Maki's Python tool
can call the enabled read and search tools. It cannot call Maki's Bash,
write or edit tools.

With code execution enabled, use `/mcp` to connect this tab to your
[MCP servers](/docs/mcp/). Opening the picker starts configured servers
if needed. The CLI can call their tools through Python under your usual
[MCP permissions](/docs/permissions/#mcp-tool-permissions). These tools
can change files or external services. Server switches affect other
tabs using the same servers. Run `/mcp` again in a new or reopened tab.

With research enabled too, use `/workflow` to let a Python script ask
the same model to run read-only tasks in parallel. Each task uses the
usual research approval. You can ask for up to four tasks per turn,
including any the CLI requests directly.

Plan and delegated tasks keep their existing permissions. Folders listed
in `inventory_dirs` still use [reviewed deletions](#review-changes).
Set `native_tools = false` and start a new tab to go back to private copies.

### Compact source tools

The ACP plugin offers outlines and numbered line reads by default in
Plan and private Build sessions. They require Linux, a Maki build with
`maki.workspace.open_source` and a supported CLI. To turn them off, set
`compact_tools = false` in the global `plugins.acp` options and start a
new tab or task.

| CLI | Requirement | Extra tools |
| --- | --- | --- |
| Claude Code 2.1.339 or 2.1.354 | Adapter 0.115.0 | `mcp__maki__index`, `mcp__maki__read`, `mcp__maki__code_execution` |
| Vibe 3.2.7 with harness 0.1.49 or 3.2.4 with 0.1.44 | Set `vibe_python` to the absolute interpreter path. Plan can also use `vibe_thinking_python`. | `maki.index`, `maki.read`, `maki.code_execution` |

Try a large source file in a trusted project.

> Use Maki to outline src/lib.rs. Read only the lines that implement
> load_config and explain how it handles a missing file.

The outline lists signatures and line numbers. The reader takes a
project-relative path, a starting line and a limit of 1 to 120 lines.
In Plan the tools read the project. In private Build they see the copy,
including edits made during the turn. Each reply fits in 8 KiB.

To compare several files, ask the CLI to compute the answer in Maki.

> Use Maki code_execution and gather() to read the first 60 lines of
> src/lib.rs and src/main.rs together. Print only the imports they share.

> Count the public functions in src. Use one Maki Python call to search
> Rust files. Print only the count.

`code_execution` runs Python locally. A script can make up to eight
calls to `read`, `index`, `glob` and `grep`. Each call returns a string.
Use `await` for one call or `await gather(...)` for independent calls.
Only the script result goes back to the CLI.

```python
files, matches = await gather(
    glob(pattern="*.rs", path="src"),
    grep(pattern="^pub fn ", include="*.rs", path="src"),
)
if files.startswith("[ERROR]") or matches.startswith("[ERROR]"):
    print("Narrow the search")
else:
    print(len(files.splitlines()), len(matches.splitlines()))
```

`glob` returns project-relative paths. `grep` returns one
`path:line:text` per matching line. Both search recursively. Pass
`limit` to take the first 1 to 120 results. Without a limit, more
than 120 results returns an error. Narrow large searches with `path`.
Searches skip links, excluded paths and directories named `target`,
`node_modules`, `.venv` or `__pycache__`. They stop with an error
after 16,384 directory entries, 16 MiB of file contents or two seconds.

Inside Python, `read` preserves line endings. A range over 8 KiB or
a line over 500 bytes returns an error to avoid calculating with
clipped data. Search results have the same size limits. Python works
in print mode and delegated tasks too. Set `code_execution = false`
in `plugins.acp` to disable it.

For a small file or a known range, ask for a direct read to skip the
extra model request. The CLI chooses which tools to call. Its file tools stay
available. See [permissions](/docs/permissions/#compact-source-tools)
and [token use](/docs/token-economy/#cli-models).

### Review changes

With private edits enabled, the ACP plugin copies files tracked by Git, including local changes. A
new repository can contain staged files before its first commit. Outside
Git, a direct editing tab starts empty. It can create new files after
review and cannot replace existing files. Maki leaves the directory
outside Git. To edit an existing file, open a project that tracks it.

For cleanup outside Git, set `inventory_dirs` in the global `plugins.acp`
options to an exact absolute folder path and start a fresh Build tab.
With compact tools enabled, the model can list regular files directly
in that folder by name, size and modification time. The private copy
contains only metadata. Hidden files, links and excluded paths stay out.
Press Enter to review proposed deletions and Ctrl+Y to confirm each
group. Use `/review` to return to the proposal. Backups occupy disk space
until the plugin sweeps expired artifacts.

If opening a plain directory fails with `fatal: not a git repository`,
check the ACP plugin version. Upgrading Maki leaves the plugin pinned.
Run `/packupdate acp` in a native tab, review the update and restart Maki.

On Linux, set the ACP plugin option `vibe_python` to the absolute path of
the Python interpreter in your Vibe environment. Use Vibe 3.2.7 with
`mistralai-vibe-harness` 0.1.49, Vibe 3.2.4 with harness 0.1.44
or Vibe 3.2.3 with harness 0.1.40.
If your Vibe config grants tools, set `vibe_code_config` to the absolute
path of a clean TOML file outside the project. You can reuse the file
from `vibe_read_config`.

To use the models in Vibe's local catalog, add `vibe/*` to `read_models`
in `plugins.acp`. For Build, set `vibe_python` as above and add `vibe/*` to
`code_models` too. Keep any existing entries in both lists.

```lua
read_models = "vibe/*",
code_models = "vibe/*",
```

Run `maki models | grep '^vibe/'` to see eligible models. Listing them
does not start Vibe. With a configured Vibe interpreter, `--refresh`
uses Vibe's catalog service for the standard Mistral endpoint. For
custom providers or older installations, refresh the catalog in Vibe
and restart Maki. For example, if Flash appears, start it
with `maki -m vibe/mistral-5.0-flash --yolo`. Check the workspace mode
first. [Maki project tools](#maki-project-tools) act on your files directly.

To pin a model to its own configuration, set `vibe_read_config` to an
absolute path outside the project. Create `<vibe_read_config>.d/NAME.toml`
with `active_model = "NAME"`. Maki accepts both `vibe/zai-glm-5.3` and
`vibe/zai-glm-5-3`. Use Vibe's original ID `zai-glm-5-3` for the
filename and `active_model`. With an empty `read_models`, the plugin
discovers matching local files. You can also list specific models.
With the matching files installed, these settings allow GLM to edit
and keep DeepSeek in Plan.

```lua
read_models = "vibe/zai-glm-5.3,vibe/deepseek-v4.1-flash-1017",
code_models = "vibe/zai-glm-5.3",
```

Explicit entries in `read_models` use their own TOML files in both modes.
Even with `vibe/*`, add pinned models to `code_models` by name to allow
edits. Keep `allow_shell` off and `prepare` empty. The default
`vibe/current` entry uses the configured files for Plan and Build.

Vibe runs on the host. In private Build, its file tools run in
Bubblewrap without network access. Approving an edit changes the copy.

With this configuration, a native parent can also assign Vibe a `general`
task. The `acp:vibe:code` permission covers edits in a private copy for that
task. Plan mode and file edit denials block it. Inspect the returned
artifact with `acp_import` and `dry_run = true`
before importing selected paths. Workers without edit support reject
`general` tasks.

> Delegate a general task to the weak tier to fix the README typo.
> Return the artifact ID and a summary. Leave the checkout unchanged.

In the local Claude edition, set `claude_code_tab = true` to enable
Build and Plan for Haiku. Use `claude_read_tab = true` alone for Plan.
To limit the list, replace `claude-code/*` with individual names in
`read_models` and include the ones you want to edit with in `code_models`.
In private Build, Claude edits the copy. Maki shows the tools' verified
names and status and hides raw file arguments and output.

Claude tabs start at low effort. Use `/thinking` to see the levels the
selected model and adapter both support. A change such as `/thinking medium`
applies only to this tab. The CLI defaults and delegated tasks stay unchanged.

With an empty `prepare` command and `allow_shell = false`, the local plugin
also accepts `general` tasks. Each model has its own permission scope,
such as `acp:claude:code:sonnet` for Sonnet.

Live tests with Claude Code 2.1.339 and adapter 0.115.0 covered direct
file review on all three models and a delegated edit on Haiku. Only the
parent session that requested the edit could preview the proposed import.

On [supported Linux systems](/docs/permissions/#offline-commands), both
CLIs can request offline commands in private Build. Keep `allow_shell = false`
and `prepare` empty. Look for **Offline commands** in a new
Build tab. Interactive `general` tasks can request the same tool.
To disable it, set `sandbox_commands = false` in the global `plugins.acp`
options. Try a project with tracked Python tests.

> Run python3 -m unittest. Fix the failing test with a file edit.
> Run the tests again and show me git diff --stat.

Each command starts with the latest private edits. Command writes
disappear at exit. Use the CLI's file tools for changes you want to keep.

For a Rust library that builds offline, enable [approved Cargo checks](/docs/permissions/#offline-cargo-checks)
to offer only two fixed commands. Set `sandbox_commands = false`,
set the option for your CLI and start a new Build session.

| CLI | Option | Tool |
| --- | --- | --- |
| Claude Code 2.1.339 or 2.1.354 with adapter 0.115.0 | `claude_cargo_checks = true` | `mcp__maki__check` |
| Vibe 3.2.7 with harness 0.1.49 or 3.2.4 with 0.1.44 | `vibe_cargo_checks = true` | `maki.check` |

Look for **Offline checks**. The worker can ask to run
two fixed commands in an editing tab or an interactive `general` task.
Try this prompt.

> Run the library tests. Fix the implementation without changing the
> tests. Run the tests again, then Clippy. Report the exit codes.

Check results appear with the proposed changes. An out-of-date result
means the files changed after the check or Maki could not match the
revision. Ask the model to rerun the check.

At the end of a turn, Maki shows the diff in the conversation. When
all changes are ready, press Enter with an empty prompt or use `/apply`.
Check the file list and scroll through the command with the arrow keys
or Page Up and Page Down. **Ctrl+Y** approves this import once. Esc
declines. Bash permission rules still apply. Approving a test or a private
edit leaves the checkout unchanged.

Esc at the preview leaves the changes for later. Use `/review` to select
them again. For a partial import, use `/review ID PATH ...` and
`/apply ID PATH ...`. The review list shows the IDs. Conflicts, binary
files and incomplete previews require manual review. `/discard` asks
before dismissing a proposal and keeps its backups.

To reopen a saved Build review, run `maki -r SESSION_ID` in the same
trusted directory. Use `/review` to inspect unexpired changes even if
the CLI cannot reconnect.
