-- One consuming hook answers the key; the Stav leg stops at the
-- earlier package's consuming observer instead.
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
