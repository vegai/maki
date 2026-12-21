local M = {}

local RTK_UNSUPPORTED_FLAGS = {
  " -o ",
  " -not ",
  " ! ",
  " -exec ",
  " -execdir ",
  " -print0",
  " -delete",
  " -ok ",
  " -okdir ",
  " -fprint",
  " -fls ",
  " -fprintf ",
}

-- A leading `cd` names a workdir only when the argument is a plain word.
-- Redirects (`cd x 2>/dev/null && y` used to yield a cwd of `x 2>/dev/null`),
-- globs, quotes or substitution say more than "a path", so the hint steps
-- aside and bash runs the raw command. A quoted path loses the hint, which
-- costs only the title's directory. The command itself still runs correctly.
local CD_PLAIN_DIR = "^cd%s+([^<>&|;$`()*?%[%]{}\\%s\"']+)%s+&&%s+(.+)$"

-- A Windows drive path is the one argument whose unquoted backslashes are
-- literal: the prompt shows the cwd as `C:\...` and models copy it verbatim,
-- while git-bash eats the backslashes and cmd.exe's `cd` does not cross
-- drives, so this form must stay a hint instead of reaching a shell.
local CD_DRIVE_DIR = "^cd%s+([%a]:\\[^<>&|;$`()*?%[%]{}%s\"']*)%s+&&%s+(.+)$"

--- Return the command and workdir. An explicit workdir keeps a leading cd in the command.
function M.split(input)
  if input.workdir then
    return input.command, input.workdir
  end
  local dir, tail = input.command:match(CD_PLAIN_DIR)
  if not dir then
    dir, tail = input.command:match(CD_DRIVE_DIR)
  end
  if dir then
    return tail, dir
  end
  return input.command, nil
end

local function rtk_find_unsupported(cmd)
  if not cmd:match("^rtk find ") then
    return false
  end
  for _, flag in ipairs(RTK_UNSUPPORTED_FLAGS) do
    if cmd:find(flag, 1, true) then
      return true
    end
  end
  return false
end

local function rewrite(command, run)
  local cmd = command:match("^%s*(.-)%s*$")
  if cmd:match("^cargo ") and cmd:find(" -- ", 1, true) then
    return nil
  end

  local result = run(command)
  if not result then
    return nil
  end

  if result.exit_code ~= 0 and result.exit_code ~= 3 then
    return nil
  end

  local rewritten = (result.stdout or ""):match("^%s*(.-)%s*$")
  if rewritten == "" or rewritten == cmd then
    return nil
  end
  if rtk_find_unsupported(rewritten) then
    return nil
  end
  return rewritten
end

--- Return the effective command, workdir and command before rewriting.
--- When RTK is enabled, supply run(command) returning {exit_code, stdout}
--- from RTK rewrite in the caller's execution environment.
function M.prepare(input, run)
  local command, workdir = M.split(input)
  return (run and rewrite(command, run)) or command, workdir, command
end

return M
