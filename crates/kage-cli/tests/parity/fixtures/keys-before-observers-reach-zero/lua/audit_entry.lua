-- Mapping the quit and interrupt hatch keys from a plugin warns twice
-- and never fires; the consuming hook mirrors the package observer on
-- the delivered key.
kage.register_command({
  name = 'audit',
  description = 'case entry',
  handler = function()
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})

kage.keymap.set('g', '<C-q>', '<Nop>')
kage.keymap.set('i', '<C-c>', '<Nop>')
kage.on_terminal_input(function(ev)
  return ev.code == 'char' and ev.char == 'x'
end)
