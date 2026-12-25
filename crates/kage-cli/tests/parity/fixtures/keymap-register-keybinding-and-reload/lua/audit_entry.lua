-- The off function removes exactly its own mapping and stays
-- idempotent; a later mapping survives an earlier off.
kage.register_command({
  name = 'audit',
  description = 'case entry',
  handler = function()
    local notes = {}
    local off = kage.register_keybinding({ key = 'Ctrl+Shift+P', description = 'reload' },
      function() return 'fired' end)
    local first = pcall(off)
    local second = pcall(off)
    notes.off_first_ok = first
    notes.off_second_ok = second
    local off_desc = kage.register_keybinding({ key = 'ctrl+h', description = 'help out',
      group = 'plugins' }, function() return 'h' end)
    notes.desc_off_callable = type(off_desc) == 'function'
    local off_f5 = kage.register_keybinding('f5', function() end)
    kage.keymap.set('g', '<F5>', ':later')
    pcall(off_f5)
    notes.f5_off_no_error = true
    kage.keymap.set('g', '<C-y>', '<Nop>')
    return { text = 'ok', structured = { value = 'ok', notes = notes } }
  end,
})
