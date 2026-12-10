local NAME = "maki-claude-agent"
local DOWNLOAD_TIMEOUT_SECS = 120
local MAX_BYTES = 32 * 1024 * 1024
local TOOL_TIMEOUT_MS = 30000

local TARGETS = {
  ["Darwin arm64"] = "aarch64-apple-darwin",
  ["Darwin x86_64"] = "x86_64-apple-darwin",
  ["Linux aarch64"] = "aarch64-unknown-linux-musl",
  ["Linux arm64"] = "aarch64-unknown-linux-musl",
  ["Linux x86_64"] = "x86_64-unknown-linux-musl",
}

local M = {}

M.BASE_URL = "https://github.com/disrupted/maki-claude-agent/releases/download"

local function trimmed(text)
  return ((text or ""):gsub("^%s+", ""):gsub("%s+$", ""))
end

local function run(argv)
  local id, err = maki.fn.jobstart(argv, { scope = "plugin" })
  if not id then
    return nil, argv[1] .. " didn't start: " .. tostring(err)
  end
  local result, wait_err = maki.fn.jobwait(id, TOOL_TIMEOUT_MS)
  if not result then
    maki.fn.jobstop(id)
    return nil, argv[1] .. " failed: " .. tostring(wait_err)
  end
  if result.exit_code ~= 0 then
    return nil, table.concat(argv, " ") .. " exited with code " .. result.exit_code .. ": " .. trimmed(result.stderr)
  end
  return result.stdout
end

-- Gap until maki has maki.uv.os_uname.
local function uname()
  local out, err = run({ "uname", "-sm" })
  if not out then
    return nil, err
  end
  return trimmed(out)
end

-- Gap until maki has maki.fn.sha256.
local function sha256(path)
  local argv
  if maki.fn.executable("shasum") == 1 then
    argv = { "shasum", "-a", "256", path }
  elseif maki.fn.executable("sha256sum") == 1 then
    argv = { "sha256sum", path }
  else
    return nil, "no SHA-256 tool found, the sidecar download needs shasum or sha256sum"
  end
  local out, err = run(argv)
  if not out then
    return nil, err
  end
  local hash = out:match("^(%x+)")
  if not hash or #hash ~= 64 then
    return nil, argv[1] .. " printed no SHA-256 for " .. path
  end
  return hash:lower()
end

-- Gap until maki has maki.uv.fs_chmod.
local function make_executable(path)
  return run({ "chmod", "755", path })
end

local function unique_suffix()
  local sec, usec = maki.uv.gettimeofday()
  return string.format("%d%06d-%d", sec, usec, math.random(1, 2 ^ 30))
end

local function remove_other_versions(dir, keep)
  local entries = maki.fs.dir(dir)
  for _, entry in ipairs(entries or {}) do
    if entry[1] ~= keep then
      local ok, err = maki.fs.rm(maki.fs.joinpath(dir, entry[1]), { recursive = true, force = true })
      if not ok then
        maki.log.warn("claude-agent: could not remove an old sidecar: " .. tostring(err))
      end
    end
  end
end

function M.target_for(system)
  return TARGETS[system]
end

local function download(url, tmp, expected)
  local res, err = maki.net.request(url, { timeout = DOWNLOAD_TIMEOUT_SECS, max_bytes = MAX_BYTES })
  if not res then
    return nil, "downloading " .. url .. " failed: " .. tostring(err)
  end
  if res.status ~= 200 then
    return nil, "downloading " .. url .. " failed with HTTP " .. res.status
  end
  local ok, write_err = maki.fs.atomic_write(tmp, res.body)
  if not ok then
    return nil, "writing " .. tmp .. " failed: " .. tostring(write_err)
  end
  local hash, hash_err = sha256(tmp)
  if not hash then
    return nil, hash_err
  end
  if hash ~= expected then
    return nil, url .. " has SHA-256 " .. hash .. ", but release.lua expects " .. expected
  end
  return make_executable(tmp)
end

function M.ensure(release, opts)
  local system, uname_err = uname()
  if not system then
    return nil, uname_err
  end
  local target = M.target_for(system)
  if not target then
    return nil, "the sidecar isn't built for " .. system .. ", only macOS and Linux on arm64 and x86_64 are supported"
  end
  local expected = release.sha256[target]
  if not expected then
    return nil,
      "release " .. release.version .. " has no sidecar for " .. target .. ", so this platform isn't supported"
  end

  local version_dir = maki.fs.joinpath(opts.dir, release.version)
  local path = maki.fs.joinpath(version_dir, NAME)
  if maki.fs.metadata(path) then
    local hash, hash_err = sha256(path)
    if not hash then
      return nil, hash_err
    end
    if hash == expected then
      remove_other_versions(opts.dir, release.version)
      return path
    end
    maki.log.warn("claude-agent: " .. path .. " doesn't match its SHA-256, downloading it again")
  end

  local ok, mkdir_err = maki.fs.mkdir(version_dir, { parents = true })
  if not ok then
    return nil, "creating " .. version_dir .. " failed: " .. tostring(mkdir_err)
  end
  if opts.on_download then
    opts.on_download()
  end
  local url = (opts.base_url or M.BASE_URL) .. "/v" .. release.version .. "/" .. NAME .. "-" .. target
  local tmp = path .. "." .. unique_suffix() .. ".tmp"
  local downloaded, err = download(url, tmp, expected)
  if downloaded then
    local renamed, rename_err = maki.fs.rename(tmp, path)
    if not renamed then
      downloaded, err = nil, "moving " .. tmp .. " to " .. path .. " failed: " .. tostring(rename_err)
    end
  end
  if not downloaded then
    maki.fs.rm(tmp, { force = true })
    return nil, err
  end
  remove_other_versions(opts.dir, release.version)
  return path
end

return M
