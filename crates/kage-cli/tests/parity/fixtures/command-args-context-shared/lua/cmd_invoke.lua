-- The entry handler reads the raw args string and the session context
-- the host handed the invocation.
kage.register_command({
  name = 'audit',
  description = 'returns ctx.cwd plus args',
  handler = function(args, ctx)
    local text = ctx.cwd .. ' :: ' .. args
    return { text = text, structured = { value = text } }
  end,
})
