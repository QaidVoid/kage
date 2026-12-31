# neovim

`kage rpc` is a spec-conformant ACP agent: newline-delimited
JSON-RPC 2.0 over stdio, protocol version 1. Neovim can drive it with
a job and a one-line-per-message parser, with no plugin required. See
[zed](./zed) for the full method table, session loading, config
options and the other features an editor can use.

On Unix, `kage rpc` connects to the [shared host](/guide/shared-host),
so Neovim's sessions are live in every other editor and the desktop
app. Tools run in the environment of the Neovim that started
`kage rpc`.

## a minimal client

Each message is a single JSON object terminated by `\n`, without
`Content-Length` headers.

```lua
local M = {}

local function send(job, obj)
  job:write(vim.json.encode(obj) .. "\n")
end

function M.start(opts)
  opts = opts or {}
  local args = { "rpc" }
  if opts.model then
    table.insert(args, "-m")
    table.insert(args, opts.model)
  end

  local buf, id, session = "", 0, nil
  local job

  job = vim.system({ "kage", unpack(args) }, {
    stdin = true,
    stdout = function(_, data)
      if not data then
        return
      end
      buf = buf .. data
      while true do
        local nl = buf:find("\n", 1, true)
        if not nl then
          return
        end
        local line = buf:sub(1, nl - 1)
        buf = buf:sub(nl + 1)
        if #line > 0 then
          local msg = vim.json.decode(line)
          vim.schedule(function()
            M.on_message(job, msg)
          end)
        end
      end
    end,
  })

  function M.request(method, params)
    id = id + 1
    send(job, { jsonrpc = "2.0", id = id, method = method, params = params })
    return id
  end

  M.job = job
  M.request("initialize", { protocolVersion = 1, clientCapabilities = {} })
  -- session/new -> sessionId arrives in M.on_message; stash it, then
  -- M.request("session/prompt", { sessionId = session, prompt = {
  --   { type = "text", text = "explain this file" } } })
  -- mcpServers is a JSON array on the wire. vim.json.encode turns the
  -- empty Lua table into [], which is what the host expects; a Python
  -- or JS port must send [] too, not {} (an object is rejected).
  -- cwd is a plain absolute path in the host's own spelling: no ~
  -- expansion, no file:// form. An empty string means the server's
  -- working directory.
  M.request("session/new", { cwd = vim.fn.getcwd(), mcpServers = {} })
  return M
end

-- Override to render in your UI. Notifications carry agent output;
-- `session/request_permission` is a request kage BLOCKS on. You must
-- reply. The default DENIES (never auto-approve); wire it to a real
-- prompt.
function M.on_message(job, msg)
  if msg.method == "session/update" then
    local u = msg.params.update
    if u.sessionUpdate == "agent_message_chunk" and u.content.type == "text" then
      io.write(u.content.text)
    end
  elseif msg.method == "session/request_permission" then
    local reject = "reject"
    for _, opt in ipairs(msg.params.options or {}) do
      if opt.kind == "reject_once" or opt.kind == "reject_always" then
        reject = opt.optionId
      end
    end
    send(job, {
      jsonrpc = "2.0",
      id = msg.id,
      result = { outcome = { outcome = "selected", optionId = reject } },
    })
  elseif msg.result and msg.result.sessionId then
    -- stash and prompt; see comment in M.start
  end
end

return M
```

## usage

```lua
local kage = require("kage").start({ model = "anthropic/claude-sonnet-4-6" })
```

To make it usable, capture `sessionId` from the `session/new`
response, then send `session/prompt` with the user's text as a
`ContentBlock` array. Replace the `session/request_permission` branch
with `vim.ui.select` so a human approves each tool call. The options
are `allow`, `allow_session` (allow the tool for the rest of the
session), `allow_always` (save a rule, offered when one can be saved) and
`reject`. Route `agent_message_chunk` and
`agent_thought_chunk` content into a scratch buffer. Send
`{ method = "session/cancel", params = { sessionId = session } }` (a
notification, no `id`) to stop the in-flight turn.

A `$/cancel_request` notification withdraws a permission request that
kage no longer waits for. Close its prompt when one arrives. Update
kinds your client does not handle, such as `usage_update` or
`available_commands_update`, can be skipped.

To pick up an earlier conversation, call `session/list` with your
working directory as `cwd`, then `session/load` with a `sessionId`
from it. kage replays the transcript as `session/update`
notifications before it answers.

When kage starts [agents](/guide/agents), their permission requests
arrive on the same session with titles such as `explore: shell`, and
their progress replaces the content of the `agent` tool call. A client
that advertises the `subagents` capability sees each agent as its own
session instead. See [zed](/editors/zed#agents) for the details.
