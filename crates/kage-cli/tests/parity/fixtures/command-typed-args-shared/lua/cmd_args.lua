-- Typed argument schemas parse into the handler's third parameter: a
-- choice validated against its values, a flag that accepts the boolean
-- words, and optional text that takes the rest.
kage.register_command({
  name = 'audit',
  description = 'typed args',
  args = {
    { name = 'mode', kind = 'choice', choices = { 'up', 'down' }, optional = false },
    { name = 'verbose', kind = 'flag' },
    { name = 'count', kind = 'text', optional = true, hint = 'how far' },
  },
  handler = function(_args, _ctx, parsed)
    local text = parsed.mode .. ':' .. (parsed.count or 'none') .. ':'
      .. (parsed.verbose and 'yes' or 'no')
    return { text = text, structured = { value = text } }
  end,
})
