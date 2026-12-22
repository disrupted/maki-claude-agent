# Design

How the plugin works today. Change this file in the same commit as the code it describes.

maki-claude-agent is a maki provider plugin called "Claude Agent". It runs Claude models through the user's own signed-in `claude` CLI. maki keeps everything else: the agent loop, the tools, parallel tool calls, history, compaction and rewind. The CLI only makes the model calls.

## Hard constraints

- The `claude` binary runs unmodified, and the user signs in with `claude auth login`. The plugin never reads, stores or forwards credentials. It never calls the Anthropic API itself.
- There is no relay. Real sessions never set `ANTHROPIC_BASE_URL`, and nothing rewrites Claude Code's requests.
- The CLI identifies its client through `CLAUDE_CODE_ENTRYPOINT`. The sidecar sets it to `maki`, unless maki's environment already sets it.
- The name is "Claude Agent", never "Claude Code".
- The CLI's environment never contains a variable that would move it off the subscription. The sidecar removes `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_BASE_URL`, `ANTHROPIC_FOUNDRY_*`, `ANTHROPIC_AWS_API_KEY`, `CLAUDE_CODE_USE_{BEDROCK,MANTLE,VERTEX,FOUNDRY,ANTHROPIC_AWS}`, `CLAUDE_CODE_EXTRA_BODY` and `CLAUDE_CODE_RETRY_WATCHDOG`.

## One request, start to finish

```
maki
 │  The Lua plugin registers the provider and starts the sidecar
 │  with jobstart.
 │
 │  HTTP: Anthropic Messages with SSE
 ▼
sidecar (Rust)
 │  An in-band MCP server "maki" serves maki's tools. Tool calls
 │  are parked until maki sends the results.
 │
 │  stream-json over stdin and stdout
 ▼
claude -p, one per conversation
```

maki treats the plugin like any Anthropic-compatible provider. It sends a Messages request with the whole conversation to the sidecar, a small HTTP server on a loopback port. The sidecar finds or starts a `claude -p` process for the conversation and gives it the new message. The CLI calls the model with the user's subscription. The sidecar turns the CLI's events back into an Anthropic SSE stream for maki.

When the model calls a tool, the CLI asks the sidecar for the result. The sidecar ends maki's response with the tool calls. maki runs the tools and sends the results in its next request, and the sidecar hands them to the waiting CLI.

## Processes and history

### The problem

maki sends the whole conversation with every request, like any client of the Anthropic API. `claude -p` works differently. It keeps the conversation inside its process and expects only the next message.

Starting a new process for every request and sending it the full history would work. But each model call would then write the whole history to the prompt cache again, and that costs time and quota.

### Example

maki sends these requests in one session:

1. "read a.txt"
2. the same, plus the model's call to `read` and the tool result "A"
3. the same, plus the model's answer and a new question

Request 1 starts a process. Request 2 only adds a tool result to what that process already has, so the sidecar passes on just the result. Request 3 adds one user message, and the same process gets just that message.

Now the user rewinds to after request 1 and asks something else. The new history no longer continues the one the process has. The sidecar needs a process that starts from the shared beginning.

### Three ways to serve a request

The sidecar treats running processes and Claude Code's saved sessions as caches of maki's history. maki's request is always the truth. For each request the sidecar takes the cheapest way that fits:

1. **Warm:** a running process has the history, and the request only adds tool results or one user message. The process gets just the new part.
2. **Fork:** a saved Claude Code session shares the longest possible beginning with the history. A new process resumes that session at the branch point, and the rest of the history is imported. This covers rewinds, maki's forks and sidecar restarts. A fork still reads the prompt cache.
3. **Import:** nothing matches. A new process gets the whole history over stdin. The earlier messages go in without a model call, and the last user message starts the turn.

To compare histories, the sidecar ignores fields that maki doesn't send back and that don't change the conversation. Examples are `cache_control` and the `caller` field the API adds to tool calls.

### Finding the branch point

A fork needs the id that Claude Code gave the message in its saved session. The sidecar keeps an index in its state dir for this. For each assistant message a process wrote, the index stores a hash of maki's history up to that message, together with the message's id.

Forks only branch at the end of an assistant message. At any other point the CLI merges or drops messages. If maki's history ends with tool results, the fork branches at the assistant message that made those calls and sends the results as the first new message.

The index only knows messages a process wrote itself, because the CLI reports no ids for imported messages. A rewind into imported history therefore imports again.

The CLI saves a turn to its session file shortly after the turn ends. A fork right after a turn waits up to 2 seconds for it.

Changes to the system prompt, tools or effort don't prevent a fork. The new process starts with the new settings.

Signed thinking is the exception for imports. The API accepts a thinking block with its signature only from the same model. An import keeps the signature only if the index shows the message came from a process with the same model, for example the messages maki keeps after a compaction. All other thinking goes in as plain text.

### How long processes live

A process is worth keeping as long as its prompt cache lives. Each API response says how much it wrote to the cache and for how long, for example 5 minutes or 1 hour. An idle process stays until the longest of these times has passed since its last response. Before its first response, a process counts as having a 5-minute cache. Each idle process uses about 250 MB of memory, and there is no limit on how many there are.

Saved sessions are deleted once they have been unchanged for an hour, or for the longest cache time seen if that is longer. A fork after that would read nothing from the cache anyway. Sessions that a running process still uses are kept.

The state dir only holds the index, so deleting it is safe. The worst case is an import.

### Subagents

maki's subagents send their requests with the parent's session id, and nothing in the request tells them apart. So one maki session can have several processes, one per conversation. A request goes to the first idle process of its session whose history it continues. A new conversation, a rewind or a fork starts another process and leaves the others running.

### Changing settings on a running process

maki's thinking level becomes the CLI's effort, and maki's `max_tokens` becomes the CLI's output limit. On a warm process the sidecar changes both before the next user message, and the CLI applies them in place. Another model, system prompt or thinking display needs a new process, which forks.

maki's `thinking_display = "updates"` asks the API for empty reasoning and readable [progress updates](https://platform.claude.com/docs/en/build-with-claude/thinking#progress-updates). maki then shows any thinking text as a progress update. The CLI has no `updates` value. Its `omitted` sends `updates` with the beta header for models that write progress updates, so the sidecar passes `omitted`. With `summarized`, maki would show the reasoning itself as progress updates.

## Tools

The CLI's own tools are turned off. The sidecar serves maki's tools as an MCP server named `maki` inside the stream-json connection, so there is no extra process or socket. The model sees the tools as `mcp__maki__<name>`. The sidecar strips that prefix before maki sees a tool call, and it passes maki's system prompt to the CLI unchanged.

**Names inside tool input.** Some tools take the names of other tools as input, such as maki's `batch`. The model sometimes copies the prefixed names there, for example `{"tool": "mcp__maki__read"}`, and maki can't resolve them. While any tool call streams, the sidecar drops the prefix from every string value of a `tool` key. It holds back only the characters that could still turn into the prefix, so maki keeps showing the call as it streams. The sidecar applies the same change to its own copy of the answer, so maki's next request still continues the process, and forks still find their branch point. The CLI's saved session keeps what the model wrote. Other values keep the prefix, such as a batched grep for `mcp__maki__read`. maki's system prompt doesn't mention the prefix, because the model then writes the prefixed names more often.

**Parallel calls.** The model can call several tools in one response. The sidecar sends all of them to maki and ends the response. The CLI then asks for the results one by one. Each request waits, or is parked, until maki's next request brings the results.

**Long results.** By default the CLI replaces a long tool result with a short stub that points to a file. maki's results must reach the model whole, so the sidecar raises that limit for every tool. Above the limit the CLI still writes to a file, so the sidecar cuts results that long itself and adds a note with the original size. An import cuts the same way, so the model always sees the same result.

**Permissions.** maki has already decided whether a tool may run. The sidecar allows every permission request from the CLI.

**Changed tool lists.** When maki's tools change between turns, the sidecar tells the CLI to reload them. If the CLI doesn't, or the change comes with tool results, the process is stopped and the request forks. Both ways, the CLI puts the new tools into the tool list of the request. The API then writes the whole cache again and drops older thinking, because its signature is bound to the request before it. maki loads deferred MCP tools this way for plugin providers, so each tool that `tool_search` loads costs one cache rebuild. Set maki's `defer_tools` above the number of MCP tools to send them all from the start.

## When things go wrong

**Divergence.** Sometimes the CLI changes its own history so it no longer matches maki's. Examples are a placeholder for a missing tool result, or a synthetic answer after the API rejected an image. The sidecar stops that process, forgets its history after that point, and the next request forks or imports. One change is harmless and ignored: the CLI notes where it saved each image.

**Errors.** API errors keep their HTTP status, so maki's retries work as for any provider. An authentication error suggests `claude auth login`. An error claude reports as a server error without a status, such as a dropped connection, is a 500, which maki retries. A problem with the process itself, such as an exit or a failed import, is a 403, which maki doesn't retry. A divergence is a 500, which maki retries, and the retry forks. A failed turn always stops its process.

**Abort.** maki aborts a turn by closing the connection. The sidecar only notices this when it writes, so it sends a ping every 2 seconds while the CLI is quiet. It then interrupts the CLI and stops the process, because the CLI keeps the cut-off answer in its history.

**Silence.** A turn without any output from the CLI for 10 minutes fails. Parked tool calls don't count, because no model call is running then. The CLI's `keep_alive` lines don't count as output, because they say nothing about the model call.

## The Lua plugin

The plugin is a maki package. `plugin/claude_agent.lua` declares the settings and `lua/claude_agent/init.lua` does the work. The only setting is `sidecar`, the path to a local build for development.

**Startup.** The plugin registers the provider `claude-agent` with maki's Anthropic codec. It starts one sidecar per maki process as a job. The sidecar picks a random port and a random token and prints both on one line. The plugin's `auth` hook gives maki the URL and the token. maki sends its session id in the `x-maki-session-id` header.

**Restarts.** If the sidecar exits after it started, the plugin restarts it on the same port with the same token, so maki's saved URL keeps working. A plugin reload kills the sidecar, but maki keeps the old URL and doesn't ask `auth` again. The plugin therefore stores the port and token before the reload and reuses them after it. The sidecar also exits by itself when maki is gone.

**Models and usage.** maki doesn't let plugins send HTTP requests to loopback. So `list_models` and `fetch_usage` run the sidecar binary in client mode, which makes one request to the running sidecar and prints the answer. Models get their tier from their name: Opus and Fable strong, Sonnet medium, Haiku weak. Without the sidecar, the list falls back to one built-in row.

**Release binary.** Without the `sidecar` setting, the plugin downloads the sidecar binary from the GitHub release that matches the plugin version. It checks the SHA-256 from `lua/claude_agent/release.lua`. maki has no Lua API for the platform, hashes or file modes yet, so the plugin runs `uname`, `shasum` and `chmod` for them. A revision without a release has no version, and then the plugin only starts with the `sidecar` setting. The plugin warns or fails when the sidecar's version doesn't match.

## Account data

**Models.** The sidecar asks the CLI which models the account has, without a model call, and keeps the list while it runs.

**Usage limits.** The sidecar asks an idle CLI process for the plan's usage limits. Without an idle process, a short probe process answers instead, until one answer had limits. Anthropic's usage endpoint sometimes refuses the CLI, and then the answer has none. Answers stay fresh for 30 seconds, so a refused answer is retried on the next request after that. The CLI fetches them from Anthropic with its own login. Per-model weekly limits, such as Fable's, come from the CLI's answer and are never hardcoded. Rate limit events report that window without a model name, so the sidecar labels it with the one model an earlier answer named, and leaves it out when it knows none or several.

**Usage credits.** The plugin doesn't restrict them. Whether a turn may use them is the account's setting, as for every other use of Claude Code. Anthropic's refusals for missing credits reach maki as billing errors, which maki doesn't retry.

## Tests

The tests run with cargo-nextest through the `mise.toml` tasks.

- **Replay tests** run the sidecar against `fake-claude`, a small binary that follows a script: it sends stream-json lines and checks what it receives. They cover warm turns, forks, imports, parked tools, names inside tool input, divergence, aborts, errors, subagents and cleanup. They build each next request the way maki would, keeping only the fields maki's message types keep.
- **Plugin tests** in `plugin-tests/` load maki's own crates at the tag of `min_maki_version`. They run the release download in maki's Lua host. One test sends a tool round and a follow-up through maki's own Anthropic provider and checks that one process serves all of it.
- **Live tests** use the real CLI and spend subscription quota, so they never run in CI. They check forks, warm turns, cache reads, signed thinking, aborts, subagents and the account data. They first check that `claude` has the version that `mise.toml` pins.

## Reference

How the sidecar starts the CLI:

```
-p --input-format stream-json --output-format stream-json --verbose --include-partial-messages
--model <id> --permission-prompt-tool stdio --permission-mode default
--strict-mcp-config --setting-sources "" --disable-slash-commands --no-chrome --tools ""
--system-prompt-file <maki system prompt> --system-prompt-snapshot off --effort <level> --thinking-display <summarized|omitted>
--mcp-config '{"mcpServers":{"maki":{"name":"maki","type":"sdk"}}}'
--session-id <new uuid> [--resume <cc-session> --fork-session --resume-session-at <uuid>]
```

Variables the sidecar sets for the CLI, besides removing the ones in the hard constraints:

```
CLAUDE_CODE_DISABLE_CLAUDE_MDS=1  CLAUDE_CODE_DISABLE_AUTO_MEMORY=1  ENABLE_CLAUDEAI_MCP_SERVERS=false
DISABLE_AUTO_COMPACT=1  DISABLE_COMPACT=1  CLAUDE_CODE_MAX_RETRIES=0
CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1  ENABLE_TOOL_SEARCH=false  CLAUDE_CODE_TOTAL_TOKENS_REMINDER=off
DISABLE_TELEMETRY=1  DISABLE_ERROR_REPORTING=1
```

The CLI runs in maki's working directory with maki's environment. It uses its default config dir, or `CLAUDE_CONFIG_DIR` if maki's environment sets it. Its saved sessions show up in `claude --resume` for that config dir until cleanup deletes them.
