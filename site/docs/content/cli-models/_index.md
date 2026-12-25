+++
title = "CLI models"
weight = 22
[extra]
group = "Guides"
+++

# Claude Code and Vibe

With the ACP plugin installed globally, choose Claude Code or Vibe in
`/model` (Ctrl+L). You can also type `/model claude-code/haiku` or
start Maki with the exact name from `maki models`.

```sh
maki -m claude-code/haiku
maki -m vibe/current
```

The Fedora and Arch packages include the matching ACP plugin. The public
edition supports Vibe. The private edition also includes the Claude bridge.
Install the provider CLI, sign in with it and run `maki models --refresh`.
Check `maki --version` for the package edition and any plugin override.
A managed pin takes precedence across upgrades.

Leave `plugins.acp.read_models` empty to discover models for each enabled
CLI. An explicit list limits discovery. Add `claude-code/*` or `vibe/*` to
that list to include the catalog. Build requires separate permission and
configuration. To allow both catalogs for Build once configured, set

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
Build uses a [private copy](#review-changes) by default. A symlink to a
sibling directory, such as a shared skill, can be missing from the copy. You can enable
[Maki project tools](#maki-project-tools) for direct edits and commands.
**Plan** is read-only. Press Tab at an
idle prompt to switch modes. Each mode has its own conversation and draft.
Switching back returns to the previous one while it remains open.
When both modes confirm the same model, Maki can attach the most recent
completed exchange to your next prompt. Use `/handoff` to see the quote
or `/handoff clear` to remove it. See [mode context](/docs/context/#cli-model-sessions).

Run `/help` to see the shortcuts available in this tab. In Build with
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
start a native model. Until native discovery starts, the picker includes
local choices and recent discovery results for the same credentials.
Maki reapplies your current model policy. SDK mode requires a native model.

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
that are still in a private copy. Maki stops the worker after three minutes.
Press `Esc` to cancel the parent and its worker.

Research uses additional tokens. The task row shows the worker count
when the CLI reports it. Workers cannot delegate again. Set
`research = false` in the global ACP plugin options to turn off these
requests in new tabs.

To delegate from a native model, select a worker in the picker and press
`#` to assign the weak tier. Ask the parent to run a research task with
`model_tier = "weak"`. If you enable `plugins.task.allow_model`, the parent can
also specify the exact ID with `model = "vibe/current"`. This requires a plugin
revision that registers a task tool. External workers accept `research` tasks
with plain text results. Named workers can take a `thinking` level that
the CLI confirms. Other workers reject that option. Maki rejects structured output,
steering and requests for the parent session's tools or MCP servers
before starting a worker. The ACP plugin can offer its own
[compact source tools](#compact-source-tools).
The task row shows the worker, profile and any reported token count.
For a restricted reviewer, check the exact model and level before handing
it a task. Run both commands from a trusted checkout.

```sh
maki -p --reviewer check -m claude-code/opus-5.6 --thinking high </dev/null >check.json
timeout -s INT -k 15s 30m maki -p --reviewer check.json -m claude-code/opus-5.6 --thinking high <review.txt
```

The check prints a JSON record on stdout and sends no prompt. The run
compares the checkout, CLI and settings with the saved record before sending
the prompt. It prints its record on stderr. Compare the
model, level and tool names. Accept a complete report on stdout only on
exit zero. Claude can read, glob and grep. Vibe can read and grep. The
reviewer cannot edit, run commands, call MCP tools or start other workers.
Use an account that can access the selected model. A failed check sends
no task. It may require a plugin upgrade or a different level.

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

## Session controls

CLI models use the same Maki editor, command palette, keybindings and
plugin commands as native models. Type `/` to open the palette. Use the
arrow keys to select a command and Tab to [complete its name](/docs/cli/#completing-commands).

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
Maki leaves it off when you reopen or fork a tab. Vibe does not offer this
switch.

Use `/close` to close the current tab or `/exit` to quit Maki.
Open the keybinding list with `/help`. Ctrl+H also opens it in terminals that
support the Kitty keyboard protocol. Use `/theme` to preview a color theme.
Press Enter to save it or Esc to restore the previous theme.

Use Ctrl+P or `/sessions` to switch conversations. Use `/rename TITLE` to
name the current one. In the original trusted directory, selecting a saved
[Plan or Build session](/docs/context/#cli-model-sessions) reconnects to
its CLI when possible. The same applies to `maki -c` and `maki -r ID`.
Use `maki -m vibe/current -c` to limit the search to that model.
Claude Code keeps a separate local transcript when you enable
`claude_resume_read` for Plan or `claude_resume_build` for Build. Both
options default to `false`. Enable the option before starting the tab.
If the CLI cannot reconnect, you can still read the saved history.
Maki rejects a piped prompt in a history-only session.

If the CLI reports a usage limit or overload, wait until the service is
available and send another prompt in the same tab. Maki does not retry the
failed prompt. If the CLI exits unexpectedly, check your files for partial
changes. With resume enabled, select the conversation in `/sessions` or
send a new prompt to reconnect. Maki checks the saved session before
sending anything.

From an idle Plan or Build tab, use `/new` or press Ctrl+N in the browser
to start a blank conversation with the same model, mode and thinking
level. Press Up to recall an earlier prompt in the same directory.
The CLI starts when you send the first prompt. If it rejects the selected
level, Maki keeps the prompt in the editor. Use `/thinking` to change it.

Plugin keybindings can edit the focused draft, undo and redo changes,
recall input history and submit plain messages in a connected tab.
Press Enter yourself to send the first prompt in a
blank tab or a prompt with [attached context](/docs/context/#cli-model-sessions). Maki checks plugin permissions again before sending queued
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
At an approval prompt, Esc declines the current request.

Check for partial changes after cancelling a command or edit.
In Plan and in Build with Maki project tools, Esc asks Claude Code to
cancel the turn. You can continue in the same tab when Claude confirms
cancellation, even with resume disabled. If the CLI does not respond,
Maki stops it. If you press Esc while Maki is saving a completed reply,
the reply stays in the conversation.
With resume enabled, select the tab in `/sessions` or send a new message
to reconnect. Maki never retries the cancelled prompt or its tools.

If the CLI cannot resume, Maki keeps your draft in the original tab.
After fixing a connection problem, save or clear your draft and use
`/reload` to retry. To start another conversation, use `/model`. Maki
copies your draft into the new editor and attaches recent completed
exchanges for you to review before sending.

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

Claude Code shows tool calls and the final reply. Intermediate assistant
text stays in Claude Code. Maki can run four local source tools at once.
Claude tool calls accept up to 128 KiB of JSON input. Maki shortens results
above 24 KiB. For long Bash results, follow the full output path in the
result. For file reads, ask for smaller ranges.

Maki displays up to 64 KiB of a Vibe reply. If it ends in
`[reply truncated]`, ask Vibe for the rest in smaller parts.

Tool calls appear inline in the order the agent reports them. Each row
updates in place. If a turn ends without a final status for a call, the
row shows `unconfirmed`. Use `/tools` to jump to the first call in the
latest turn. When the CLI reports several project files, additional
locations appear below the tool. [Maki project tools](#maki-project-tools)
show commands, results and edit diffs in the chat. Click a truncated
result to expand it. When you reopen the conversation, Maki shows up to
64 tool summaries per turn, including file names or commands for Maki
tools. Expanded results and additional file locations are available only
in the live tab.

All tabs share one list in opening order. In a tab that supports only
one mode, Tab selects the next tab. Shift+Tab moves to the previous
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

## Maki project tools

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
Maki sends the list of callable functions when it changes and after
compaction. Later prompts include a short reminder about tool search.

With research enabled too, use `/workflow` to let a Python script ask
the same model to run read-only tasks in parallel. Each task uses the
usual research approval. You can ask for up to four tasks per turn,
including any the CLI requests directly.

Plan and delegated tasks keep their existing permissions. Folders listed
in `inventory_dirs` still use [reviewed deletions](#review-changes).
Set `native_tools = false` and start a new tab to go back to private copies.

## Compact source tools

The ACP plugin offers outlines and numbered line reads by default in
Plan and private Build sessions. They require Linux, a Maki build with
`maki.workspace.open_source` and a supported CLI. To turn them off, set
`compact_tools = false` in the global `plugins.acp` options and start a
new tab or task.

| CLI | Requirement | Extra tools |
| --- | --- | --- |
| Claude Code 2.1.339, 2.1.354 or 2.1.357 | Adapter 0.115.0 | `mcp__maki__index`, `mcp__maki__read`, `mcp__maki__code_execution` |
| Vibe 3.2.7 with harness 0.1.49 or 3.2.4 with 0.1.44 | Set `vibe_python` to the absolute interpreter path. Plan can also use `vibe_thinking_python`. | `maki.index`, `maki.read`, `maki.code_execution` |

Try a large source file in a trusted project.

> Use Maki to outline src/lib.rs. Read only the lines that implement
> load_config and explain how it handles a missing file.

The outline lists signatures and line numbers. The reader takes a
project-relative path, a starting line and a limit of 1 to 120 lines.
In Plan the tools read the project. In private Build they see the copy,
including edits made during the turn. Each reply fits in 8 KiB.
Search skips mounted folders, files with multiple hard links and files
over 2 MiB. Long matching lines are clipped at a UTF-8 boundary.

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

## Review changes

With private edits enabled, the ACP plugin copies files tracked by Git, including local changes. A
new repository can contain staged files before its first commit.
Private copies exclude `.env*` and `secrets/` at any depth, along with
Git, Maki and CLI configuration. Maki lists excluded tracked environment
and secret files locally. The plugin keeps inactive copies for seven days
by default. Set `artifact_ttl_hours` to change this period.

Outside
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

Return to the session that requested an edit to preview and apply it.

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
| Claude Code 2.1.339, 2.1.354 or 2.1.357 with adapter 0.115.0 | `claude_cargo_checks = true` | `mcp__maki__check` |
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
files are ready, press Enter with an empty prompt or use `/apply`.
Use `/review ID` to page through the diff. `/apply ID` prepares a new
preview of the ready files. Inspect the selection and scroll through
the command with the arrow keys or Page Up and Page Down. Maki requires
the entire file list to have appeared before approval. **Ctrl+Y** approves
this import once. Esc declines. Bash permission rules still apply. Approving a test or a private
edit leaves the checkout unchanged.

Esc at the preview leaves the changes for later. Use `/review` to select
them again. For a partial import, use `/review ID PATH ...` and
`/apply ID PATH ...`. The review list shows the IDs. Conflicts, binary
files and incomplete previews require manual review. `/discard` asks
before dismissing a proposal and keeps its backups.

To reopen a saved Build review, run `maki -r SESSION_ID` in the same
trusted directory. Use `/review` to inspect unexpired changes even if
the CLI cannot reconnect.
