local SLUG = "claude-agent"
local JOB = "claude-agent-sidecar"
local PLACEHOLDER_PORT = 9
local READY_TIMEOUT_MS = 10000
local CLIENT_TIMEOUT_MS = 50000
local RESTART_DELAY_MS = 500
local POLL_MS = 20
local STDERR_TAIL = 20
local CONTEXT_WINDOW = 1000000
local DEFAULT_MODEL = "claude-opus-5-5"
local TIERS = { opus = "strong", fable = "strong", sonnet = "medium", haiku = "weak" }
local MAX_OUTPUT_TOKENS = 128000
local DECODE = { luanil = { object = true, array = true } }
local HANDOFF_MAX_AGE_SECS = 60

local release = require("claude_agent.release")
local sidecar = require("claude_agent.sidecar")

local M = {}
local opts = nil
local binary = nil
local download = nil

local port, token = nil, nil
local generation = 0
local run = nil

local function base_url()
  return "http://127.0.0.1:" .. (port or PLACEHOLDER_PORT)
end

local function trimmed(text)
  return ((text or ""):gsub("%s+$", ""))
end

-- A plain `return nil, "text"` reads as a successful nil, so failures go out as provider errors.
local function fail(message, status)
  maki.log.warn("claude-agent: " .. message)
  return nil, maki.provider.http_error({ status = status or 503, body = message })
end

local function fetch()
  local state_dir = maki.env.state_dir()
  if not state_dir then
    return nil, "maki has no state dir for the sidecar download"
  end
  return sidecar.ensure(release, {
    dir = maki.fs.joinpath(state_dir, "claude-agent", "bin"),
    on_download = function()
      maki.notify("Downloading the sidecar " .. release.version, "info", { title = "Claude Agent" })
    end,
  })
end

local function start_download()
  local this = { done = false }
  maki.async.spawn(function()
    local ok, path, err = pcall(fetch)
    if not ok then
      path, err = nil, tostring(path)
    end
    if not path then
      maki.log.warn("claude-agent: " .. err)
    end
    this.path, this.err, this.done = path, err, true
  end)
  return this
end

local function resolve_binary()
  if opts.sidecar ~= "" then
    return opts.sidecar
  end
  if not release.version then
    return nil, "this revision of maki-claude-agent has no release binaries, set the sidecar option to a local build"
  end
  if not download or (download.done and not download.path) then
    download = start_download()
  end
  local this = download
  while not this.done do
    maki.async.sleep(POLL_MS)
  end
  return this.path, this.err
end

local function check_version(reported)
  if reported == release.version then
    return true
  end
  local message = "the sidecar reports version "
    .. tostring(reported)
    .. ", but this revision of the plugin expects "
    .. tostring(release.version)
  if opts.sidecar == "" then
    return nil, message
  end
  if release.version then
    maki.log.warn("claude-agent: " .. message)
  end
  return true
end

local function argv()
  local cmd = {
    binary,
  }
  local state_dir = maki.env.state_dir()
  if state_dir then
    table.insert(cmd, "--state-dir")
    table.insert(cmd, maki.fs.joinpath(state_dir, "claude-agent"))
  end
  return cmd
end

local function endpoint_env()
  return { MAKI_CLAUDE_AGENT_PORT = tostring(port), MAKI_CLAUDE_AGENT_TOKEN = token }
end

local function sidecar_env()
  return port and endpoint_env() or nil
end

-- A plugin reload drops this Lua state and kills the sidecar, but maki keeps the base URL and token from `auth`.
local function adopt(ctx)
  if port or type(ctx) ~= "table" then
    return
  end
  local found = type(ctx.base_url) == "string" and tonumber(ctx.base_url:match("^http://127%.0%.0%.1:(%d+)"))
  local header = type(ctx.headers) == "table" and (ctx.headers.authorization or ctx.headers.Authorization)
  local bearer = type(header) == "string" and header:match("^Bearer%s+(%S+)$")
  if found and found ~= PLACEHOLDER_PORT and bearer then
    port, token = found, bearer
  end
end

local launch

local function on_exit(this, code)
  this.exited = code
  if this.gen ~= generation or not this.ready then
    return
  end
  maki.log.warn("claude-agent: the sidecar exited with code " .. tostring(code) .. ", restarting it")
  maki.defer_fn(function()
    if this.gen == generation then
      launch()
    end
  end, RESTART_DELAY_MS)
end

launch = function()
  generation = generation + 1
  local this = { gen = generation, ready = false, exited = nil, stderr = {} }
  run = this
  this.resolving = true
  local path, path_err = resolve_binary()
  this.resolving = false
  if this.gen ~= generation then
    return
  end
  if not path then
    this.exited = -1
    this.stderr = { path_err }
    return
  end
  binary = path
  local stale = maki.fn.jobfind(JOB)
  if stale then
    maki.fn.jobstop(stale)
  end
  local id, err = maki.fn.jobstart(argv(), {
    scope = "plugin",
    name = JOB,
    env = sidecar_env(),
    on_stdout = function(job, line)
      if this.ready or this.refused then
        return
      end
      local ready = maki.json.decode(line, DECODE)
      if type(ready) ~= "table" or not ready.port or not ready.token then
        return
      end
      local ok, version_err = check_version(ready.version)
      if not ok then
        this.refused = version_err
        maki.fn.jobstop(job)
        return
      end
      port, token = ready.port, ready.token
      this.ready = true
    end,
    on_stderr = function(_, line)
      local level = line:match("^%S+%s+(%u+)%s")
      local log = (level == "WARN" or level == "ERROR") and maki.log.warn or maki.log.debug
      log("claude-agent sidecar: " .. line)
      table.insert(this.stderr, line)
      if #this.stderr > STDERR_TAIL then
        table.remove(this.stderr, 1)
      end
    end,
    on_exit = function(_, code)
      on_exit(this, code)
    end,
  })
  if not id then
    this.exited = -1
    this.stderr = { err or "could not start the sidecar" }
  end
end

local function ensure(ctx)
  adopt(ctx)
  if not run or run.exited then
    launch()
  end
  local this = run
  while this.resolving do
    maki.async.sleep(POLL_MS)
  end
  local waited = 0
  while not this.ready and not this.exited and not this.refused and waited < READY_TIMEOUT_MS do
    maki.async.sleep(POLL_MS)
    waited = waited + POLL_MS
  end
  if this.ready and not this.exited then
    return true
  end
  if this.refused then
    return nil, this.refused
  end
  local why = table.concat(this.stderr, "\n")
  if why == "" then
    why = this.exited and ("exited with code " .. tostring(this.exited)) or "no ready line in time"
  end
  return nil, "the sidecar didn't start: " .. why
end

local function query(what)
  local id, err = maki.fn.jobstart({ binary, "client", what }, { scope = "plugin", env = endpoint_env() })
  if not id then
    return nil, err
  end
  local result, wait_err = maki.fn.jobwait(id, CLIENT_TIMEOUT_MS)
  if not result then
    maki.fn.jobstop(id)
    return nil, wait_err
  end
  if result.exit_code ~= 0 then
    return nil, trimmed(result.stderr)
  end
  local reply, decode_err = maki.json.decode(trimmed(result.stdout), DECODE)
  if type(reply) ~= "table" then
    return nil, "the sidecar client printed no JSON: " .. tostring(decode_err)
  end
  return reply
end

local function side_call(ctx, what)
  local ok, err = ensure(ctx)
  if not ok then
    return fail(err)
  end
  local reply, query_err = query(what)
  if not reply and run.exited then
    ok, err = ensure(ctx)
    if not ok then
      return fail(err)
    end
    reply, query_err = query(what)
  end
  if not reply then
    return fail(query_err or "the sidecar client failed")
  end
  if reply.status ~= 200 then
    local body = type(reply.body) == "table" and reply.body.error and reply.body.error.message
    return fail(body or maki.json.encode(reply.body), reply.status)
  end
  return reply.body
end

-- maki keeps the old base URL after /reload without asking `auth` again, so the next Lua state restarts the sidecar on the same port at once.
local function hand_off(ev)
  if type(ev.data) == "table" and ev.data.reason == "reload" and port and token then
    maki.provider.auth.set(SLUG, { reload_port = port, reload_token = token, at = os.time() })
  end
end

local function take_over()
  local saved = maki.provider.auth.get(SLUG)
  if type(saved) ~= "table" or not saved.reload_port then
    return
  end
  maki.provider.auth.clear(SLUG)
  local fresh = type(saved.at) == "number" and os.time() - saved.at <= HANDOFF_MAX_AGE_SECS
  if fresh and not port and type(saved.reload_token) == "string" then
    port, token = math.floor(saved.reload_port), saved.reload_token
    launch()
  end
end

function M.setup(merged)
  if opts then
    return
  end
  opts = merged
  if opts.sidecar == "" and release.version then
    download = start_download()
  end
  maki.provider.register({
    slug = SLUG,
    display_name = "Claude Agent",
    codec = "anthropic",
    base_url = base_url(),
    family = "claude",
    context_window = CONTEXT_WINDOW,
    max_output_tokens = MAX_OUTPUT_TOKENS,
    session_id = { headers = { "x-maki-session-id" } },
    docs = {
      features = "Claude models through your own signed-in claude CLI and its subscription. maki runs the tools.",
      discovery_note = "Models come from the signed-in Claude account. The row below is the offline fallback.",
    },
    models = {
      { prefixes = { DEFAULT_MODEL }, tier = "strong", default = true, supports_thinking = true },
    },

    auth = function(ctx)
      local ok, err = ensure(ctx)
      if not ok then
        return fail(err)
      end
      return { base_url = base_url(), headers = { authorization = "Bearer " .. token } }
    end,

    list_models = function(ctx)
      local body, err = side_call(ctx, "models")
      if not body then
        return nil, err
      end
      local rows = {}
      for _, model in ipairs(body.data or {}) do
        if type(model.id) == "string" and model.id ~= "" then
          table.insert(
            rows,
            { id = model.id, tier = TIERS[model.id:match("^claude%-(%a+)")], supports_thinking = true }
          )
        end
      end
      return rows
    end,

    fetch_usage = function(ctx)
      return side_call(ctx, "usage")
    end,
  })
  maki.api.create_autocmd("SessionEnd", { callback = hand_off })
  maki.defer_fn(take_over, 0)
end

return M
