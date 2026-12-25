-- The alias reaches the same handler the plain name serves: the
-- registry records it at registration time, and the resolved argument
-- line carries the text value the invocation gave.
kage.register_command({
  name = 'greet',
  aliases = { 'hi' },
  description = 'greets by name',
  args = { { name = 'name', kind = 'text', optional = false } },
  handler = function(args)
    local text = 'greet: ' .. args
    return { text = text, structured = { value = text } }
  end,
})
