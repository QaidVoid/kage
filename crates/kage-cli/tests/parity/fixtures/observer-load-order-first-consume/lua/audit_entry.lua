-- One consuming hook mirrors the consuming observer of the case
-- package on the Lua side.
kage.register_command({
  name = 'audit',
  description = 'case entry',
  handler = function()
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})

kage.on_terminal_input(function(ev)
  return ev.code == 'char' and ev.char == 'x'
end)
