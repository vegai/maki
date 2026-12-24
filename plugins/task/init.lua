-- This plugin owns the /tasks picker over the subagents spawned here:
-- picker.lua registers the command and the keymap when this file is loaded, so
-- the two cannot be enabled apart and left pointing at each other's absence.

local ToolView = require("maki.tool_view")
local output_limits = require("maki.output_limits")
require("jobs")
require("picker")
require("stop")

local Runner = require("runner")
-- Steering is for parents that chose background delegation, the rest should
-- not pay for the tool's definition.
if Runner.allow_background then
  require("message")
end

local DEFAULT_OUTPUT_LINES = 3
local STAT_SEP = " · "
local MAX_TOKEN_COUNT = 2 ^ 53 - 1
local MAX_REVIEW_BYTES = 128
local MAX_WORKER_LABEL = 128
-- A task waiting for a slot has no subagent yet, so this is the one frame the
-- plugin draws on the card itself.
local WAIT_MARK = "○ "
local WAIT_TEXT = "waiting for a free subagent slot"
local WAIT_FRAME = { { { WAIT_MARK, "dim" }, { WAIT_TEXT, "dim" } } }
local MOVED_RECEIPT = "Subagent %s"
-- The runtime tail names task_stop beside the id tag; the plugin's own line
-- anchors task_message there, where the model first learns the id.
local STEER_NOTE = ". Message it with task_message while it runs"
local FOREGROUND_NOTE = ToolView.FOREGROUND_LEAD .. "%s). Ran in the foreground.]"

local CONTINUE = "Continue the original task from where you stopped."
local RESUME_CALL = '{"resume":%q,"description":"resume","prompt":"'
  .. CONTINUE
  .. '"}. `prompt` can carry new instructions instead.'
local NO_CHECKPOINT = "No failed task to resume with id %s in this chat."
local STILL_RUNNING = "Task %s is still running."
local SAVED_TRANSCRIPT = "%s.json"
local SAVED_TASK = "%s.task.json"
local UNSAFE_ID_CHARS = "[^%w_%-]"
-- Any chat's checkpoints, from the dir that holds the data of all chats.
local EVERY_SAVED = "*/task/*.json"
local SECONDS_PER_DAY = 24 * 60 * 60

local description = [[Launch an autonomous subagent to perform tasks independently. Best combined with batch.

Subagent types (set via `subagent_type`):
- `research` (default): Read-only tools. For codebase exploration or gathering context.
- `general`: Full tool access. For delegating implementation work.

Notes:
1. Launch multiple tasks concurrently when possible.
2. The agent's result is not visible to the user. Summarize it in your response.
3. New tasks start fresh. Include any context they need in the prompt.
4. Tell it to return concise summaries with file:line refs, not full file contents.
]]

local example = {
  description = "Find auth middleware",
  prompt = "Search the codebase for authentication middleware. Return file paths and a summary of how auth is implemented.",
}
-- A model copies the fields of an example, so one must not name a parameter
-- the schema hides.
if Runner.allow_model_tier then
  example.model_tier = "weak"
end
local examples = { example }

local function output_lines(ctx)
  local tol = ctx:tool_output_lines()
  return (tol and tol.task) or DEFAULT_OUTPUT_LINES
end

local function counted(count, word)
  return count .. " " .. word .. (count == 1 and "" or "s")
end

local function stats_line(stats)
  local line = { { counted(stats.turns, "turn") .. STAT_SEP .. counted(stats.tool_calls, "call"), "dim" } }
  if stats.failed_tool_calls > 0 then
    line[2] = { STAT_SEP, "dim" }
    line[3] = { stats.failed_tool_calls .. " failed", "tool_error_dim" }
  end
  return line
end

-- Standalone runs render markdown on the Rust side (format = "markdown").
-- This mirrors it for restore, batch children and a row that drew a card.
local function result_body(output, ctx, stats)
  return ToolView.restore_markdown(output, false, {
    max_lines = output_lines(ctx),
    keep = "head",
    max_line_bytes = output_limits.DEFAULT_MAX_LINE_BYTES,
    footer = stats and { stats_line(stats) },
  })
end

-- What the user sees of a failed or stopped run: the card's last {frame}, if
-- it drew one, then the reply without the notes that talk to the model. The
-- user already watched the card run where it ran. The reason goes last, where
-- a batch board looks for a child's newest row. The host writes the whole
-- reply once more under a body that lacks the reply's last line, so the view
-- keeps the tail and never cuts a line short.
local function failure_body(output, ctx, frame)
  local reason, lines = ToolView.task_reply(output)
  while #lines > 0 and not lines[#lines]:find("%S") do
    lines[#lines] = nil
  end
  local buf = maki.ui.buf()
  local view = ToolView.new(buf, {
    max_lines = output_lines(ctx),
    keep = "tail",
  })
  if frame and #frame > 0 then
    view:set_header(frame)
  end
  for _, line in ipairs(lines) do
    view:append(line)
  end
  view:append(reason)
  view:finish()
  buf:on("click", function()
    view:toggle()
  end)
  return buf
end

local function worker_header(input, state)
  local fields = { state.worker, state.profile, "billing unverified" }
  if state.model then
    fields[#fields + 1] = state.model
  end
  if state.effort then
    fields[#fields + 1] = state.effort
  end
  if state.tokens then
    fields[#fields + 1] = tostring(state.tokens) .. " external tokens"
  end
  if state.review then
    fields[#fields + 1] = "artifact " .. state.review
  end
  local header = maki.ui.buf({ scratch = true })
  header:line({ { input.description }, { " · " .. table.concat(fields, " · "), "dim" } })
  return header
end

local function run_worker(worker, input, ctx, on_movable)
  local state = { worker = worker.spec, profile = worker.profile }
  local text, err, format = maki.agent.call_tool(ctx, worker.task_tool, worker.task_args, {
    on_movable = on_movable,
    on_live_buf = Runner.live and function(buf)
      ctx:live_buf(buf)
    end or nil,
    on_state = function(child)
      if type(child) ~= "table" or child.agent ~= worker.id or child.profile ~= worker.profile then
        return
      end
      for _, field in ipairs({ "model", "effort" }) do
        local value = child[field]
        if type(value) == "string" and #value <= MAX_WORKER_LABEL and value:match("^[%w_./-]+$") then
          state[field] = value
        end
      end
      local tokens, review = child.tokens, child.review
      if type(tokens) == "number" and tokens >= 0 and tokens <= MAX_TOKEN_COUNT and tokens % 1 == 0 then
        state.tokens = tokens
      end
      if
        worker.profile == "code"
        and type(review) == "string"
        and #review <= MAX_REVIEW_BYTES
        and review:match("^[%w_-]+$")
      then
        state.review = review
      end
    end,
  })
  return {
    llm_output = err or text,
    is_error = err ~= nil,
    format = format,
    header = worker_header(input, state),
    state = state,
  }
end

-- A deploy or a crash can end the process in the middle of a task. So every
-- subagent keeps its conversation and the call that started it in the chat's
-- data dir, and a resume reads only from there, whichever process it runs in.
-- The model picks the id of a resume, so an id must not reach outside the dir.
local function saved_paths(sid, id: string)
  local dir = sid and maki.session.data_dir({ session = sid })
  if not dir then
    return nil
  end
  local name = id:gsub(UNSAFE_ID_CHARS, "_")
  return {
    transcript = maki.fs.joinpath(dir, SAVED_TRANSCRIPT:format(name)),
    task = maki.fs.joinpath(dir, SAVED_TASK:format(name)),
  }
end

-- A running task has files on disk too, and without a claim the model could
-- resume it and have two subagents do the same work. The host may drop a handler
-- mid-await and never run its cleanup, so the values are weak: the token dies
-- with the handler, and the claim with it.
local in_use = setmetatable({}, { __mode = "v" })

-- Must not yield, or two callers could both win.
local function claim(saved, token)
  if in_use[saved.task] then
    return false
  end
  in_use[saved.task] = token
  return true
end

-- No mkdir: it would bring back the dir of a chat deleted while its task runs.
local function write_record(saved, record)
  local text, err = maki.json.encode(record)
  if text then
    _, err = maki.fs.atomic_write(saved.task, text)
  end
  if err then
    maki.log.warn("task: could not save " .. saved.task .. ": " .. err)
  end
  return not err
end

local function remove(path)
  local _, err = maki.fs.rm(path, { force = true })
  if err then
    maki.log.warn("task: could not remove " .. path .. ": " .. err)
  end
end

local function forget_saved(saved)
  remove(saved.task)
  remove(saved.transcript)
end

-- Most cut tasks are never resumed, and a chat killed in its first turn cannot
-- even be deleted, so without this their files would pile up forever.
-- 0 counts as forever too: taken literally, it would delete the files of tasks
-- that run in another process right now.
local expiry_due = Runner.keep_days > 0
local function drop_expired(saved)
  if not expiry_due then
    return
  end
  expiry_due = false
  maki.async.spawn(function()
    local all_chats = maki.fs.dirname(maki.fs.dirname(maki.fs.dirname(saved.task)))
    local paths, err = maki.fs.glob(EVERY_SAVED, { path = all_chats, gitignore = false })
    if err then
      maki.log.warn("task: could not look for old checkpoints: " .. err)
      return
    end
    for _, path in ipairs(paths) do
      local meta = maki.fs.metadata(path)
      if meta and meta.mtime and meta.mtime < os.time() - Runner.keep_days * SECONDS_PER_DAY then
        remove(path)
      end
    end
  end)
end

local function load_saved(saved)
  local text = maki.fs.read(saved.task)
  local record = text and maki.json.decode(text)
  local checkpoint = record and maki.agent.load_checkpoint(saved.transcript)
  if not checkpoint then
    return nil
  end
  return { record = record, checkpoint = checkpoint, saved = saved }
end

local function run_task(input, ctx, token)
  local sid = ctx:session_id()
  local previous
  if input.resume then
    local old = saved_paths(sid, input.resume)
    if old and not claim(old, token) then
      return { llm_output = STILL_RUNNING:format(input.resume), is_error = true }
    end
    previous = old and load_saved(old)
    if not previous or previous.record.owner ~= ctx:task_id() then
      return { llm_output = NO_CHECKPOINT:format(input.resume), is_error = true }
    end
    for key in pairs(input) do
      if key ~= "resume" and key ~= "prompt" and key ~= "background" and key ~= "description" then
        return {
          llm_output = "A resumed task only accepts resume, prompt, background and description.",
          is_error = true,
        }
      end
    end
  elseif not input.description or not input.prompt then
    return { llm_output = "A new task requires description and prompt.", is_error = true }
  end
  local task_input = previous and previous.record.input or input
  local prepared, prepare_err = Runner.prepare(task_input, ctx)
  if prepare_err then
    return { llm_output = prepare_err, is_error = true }
  end

  -- Scratch, so the host never picks this empty card as the row's body when it
  -- looks for one on its own.
  local card = maki.ui.buf({ scratch = true })

  -- Opened before the slot wait, so a moved task waiting for a slot can
  -- already take messages: they ride with its first prompt.
  if previous then
    if prepared.worker then
      return { llm_output = "Cannot resume a native task with an external worker.", is_error = true }
    end
    prepared.options.checkpoint = previous.checkpoint
    prepared.message = (input.prompt and input.prompt ~= "") and input.prompt or CONTINUE
    if prepared.capture then
      prepared.capture.value = previous.record.value
    end
  end
  local sess
  if not prepared.worker then
    local sess_err
    sess, sess_err = maki.agent.session(ctx, prepared.options)
    if sess_err then
      return { llm_output = prepared.error_context .. sess_err, is_error = true }
    end
  end
  local id = sess and sess:id()
  local saved = id and saved_paths(sid, id)
  -- A provider may repeat call ids. Whoever holds the files keeps them, and this
  -- task runs unsaved.
  if saved and not claim(saved, token) then
    saved = nil
  end
  local record = { owner = ctx:task_id(), input = task_input, value = previous and previous.record.value }
  if saved then
    -- With a repeated id, an old transcript could end up beside the new record.
    forget_saved(saved)
    local _, save_err = sess:save_to(saved.transcript)
    if save_err then
      maki.log.warn("task: could not save " .. saved.transcript .. ": " .. save_err)
    end
    -- Last, so a full disk or a kill still leaves one copy to resume.
    if write_record(saved, record) and not save_err and previous then
      forget_saved(previous.saved)
    end
    drop_expired(saved)
  end
  local name = task_input.description
  local worker_movable
  local function receipt()
    if worker_movable == false then
      return nil, "The worker cannot move right now"
    end
    local note = sess and Runner.allow_background and STEER_NOTE or ""
    return string.format(MOVED_RECEIPT, name) .. note
  end

  -- pcall so a raised error cannot leak the permit or the session: left to
  -- the garbage collector it keeps the subagent's event relay alive on an
  -- idle VM.
  local foreground_note, permit
  local run_in_background = Runner.allow_background and input.background == true
  local function allow_move()
    ctx:on_background(receipt)
    if run_in_background then
      local moved, move_err = ctx:background()
      if not moved then
        foreground_note = string.format(FOREGROUND_NOTE, tostring(move_err))
      end
    end
  end
  local ok, out, counts = pcall(function()
    -- Native sessions can move before waiting for a slot. A worker first
    -- needs the foreground channel for its own tool's permission prompt.
    if sess and run_in_background then
      allow_move()
    end

    -- Shown only while every slot is taken, moved subagents included.
    permit = Runner.acquire_slot(function()
      card:set_lines(WAIT_FRAME, { head = #WAIT_FRAME })
      ctx:live_buf(card)
    end)
    card:set_lines({})

    if prepared.worker then
      return run_worker(prepared.worker, input, ctx, function(movable)
        if worker_movable ~= nil then
          worker_movable = movable
          ctx:set_movable(movable)
        elseif movable then
          worker_movable = true
          allow_move()
        end
      end)
    end
    if not run_in_background then
      allow_move()
    end
    if Runner.live then
      ctx:live_buf(card)
    end
    return Runner.run(sess, prepared, card)
  end)

  -- Closing finishes the transcript file, so only now is it known to exist.
  if sess then
    sess:close(ok and out or { llm_output = tostring(out), is_error = true })
  end
  if permit then
    permit:release()
  end
  if saved then
    -- A cancelled run counts as failed: the host keeps this reply in the
    -- parent's history, so after a restart the model still finds the id here.
    -- A stop was someone's choice, and the model should not undo it.
    local resumable = ok
      and out.is_error
      and not ToolView.is_stopped(out.llm_output)
      and maki.fs.metadata(saved.transcript)
    record.value = prepared.capture and prepared.capture.value
    if not resumable then
      forget_saved(saved)
    elseif write_record(saved, record) then
      -- First, so the reply's last line is one the failure body shows.
      local lead = ctx:cancelled() and ToolView.CUT_RESUME_LEAD or ToolView.RESUME_LEAD
      out.llm_output = lead .. RESUME_CALL:format(id) .. "\n" .. out.llm_output
    end
  end
  if not ok then
    error(out, 0)
  end
  -- The card stays on the row until the reply's body replaces it: a good run
  -- shows its result, a failed one the card's last frame above why it failed.
  if out.is_error then
    out.body = failure_body(out.llm_output, ctx, card:get_lines())
  else
    out.body = result_body(out.llm_output, ctx, counts)
  end
  if foreground_note then
    out.llm_output = foreground_note .. "\n\n" .. out.llm_output
  end
  return out
end

local function handler(input, ctx)
  local token = {}
  local ok, out = pcall(run_task, input, ctx, token)
  for path, holder in pairs(in_use) do
    if holder == token then
      in_use[path] = nil
    end
  end
  if not ok then
    error(out, 0)
  end
  return out
end

local function header(input)
  return input.description or input.resume
end

local function restore_body(output, is_error, ctx)
  if is_error then
    -- Older builds put the hint last. The failure body leaves it out, so the
    -- host would print the whole reply again below it. With no body, the
    -- host prints it just once. A split, because an unanchored match for the
    -- last line is quadratic in its length and can stall the shared VM.
    local lines = maki.split(output, "\n")
    for i = #lines, 1, -1 do
      if lines[i]:find("%S") then
        if ToolView.is_resume_hint(lines[i]) then
          return nil
        end
        break
      end
    end
    return failure_body(output, ctx)
  end
  return result_body(output, ctx)
end

local function restore(input, output, is_error, ctx)
  local body = restore_body(output, is_error, ctx)
  local state = ctx:state()
  if state and state.worker then
    return { body = body, header = worker_header(input, state) }
  end
  return body
end

maki.api.register_tool({
  name = "task",
  description = description,
  describe = function(ctx)
    if ctx.external_workers then
      return description
        .. "External workers return changes for review. Named CLI workers require an offered thinking level when specified."
    end
    return description
  end,
  kind = "execute",
  audiences = { "main", "workflow" },
  examples = examples,
  schema = Runner.schema,
  handler = handler,
  header = header,
  restore = restore,
})
