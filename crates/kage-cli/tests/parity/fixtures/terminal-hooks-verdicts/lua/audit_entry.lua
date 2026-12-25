-- Three hooks answer every key: an erroring one, a non-boolean one
-- and a consuming one, so the verdict order shows one consume that
-- comes last.
kage.register_command({
  name = 'audit',
  description = 'case entry',
  handler = function()
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})

kage.on_terminal_input(function()
  error('hook blew up')
end)
kage.on_terminal_input(function()
  return 'no'
end)
kage.on_terminal_input(function(ev)
  return ev.code == 'char' and ev.char == 'x'
end)
