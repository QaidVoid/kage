-- The command registry shapes the Lua surface records: names,
-- descriptions and aliases append in registration order, typed
-- argument schemas parse into the handler's third parameter, and the
-- malformed forms are refused at registration time.

kage.register_command({
  name = 'echo',
  description = 'shouts the args back',
  handler = function(args, ctx) return 'echo:' .. args end,
})

kage.register_command({
  name = 'git-status',
  aliases = { 'gst', 'gs' },
  description = 'show git status',
  handler = function() return 'ok' end,
})

kage.register_command({
  name = 'noargs',
  description = 'takes nothing',
  handler = function() return 'ok' end,
})

kage.register_command({
  name = 'probe',
  description = 'typed args',
  args = {
    { name = 'query', kind = 'text', optional = true, hint = 'what to look for' },
    { name = 'scope', kind = 'choice', choices = { 'all', 'mine' }, optional = false },
  },
  handler = function() return 'ok' end,
})

local bad_aliases_ok = select(1, pcall(kage.register_command, {
  name = 'bad-aliases',
  aliases = 'gst',
  description = '',
  handler = function() return 'ok' end,
}))

local bad_kind_ok = select(1, pcall(kage.register_command, {
  name = 'bad-kind',
  description = '',
  args = { { name = 'x', kind = 'mysterious' } },
  handler = function() return 'ok' end,
}))

kage.register_command({
  name = 'audit',
  description = 'case entry',
  handler = function()
    return {
      text = 'ok',
      structured = {
        bad_aliases_refused = not bad_aliases_ok,
        bad_kind_refused = not bad_kind_ok,
      },
    }
  end,
})
