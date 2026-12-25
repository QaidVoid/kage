-- Replacing a Lua rhs drops the old handler, an off past its
-- replacement is a no-op, and deleting an already removed key raises.
kage.register_command({
  name = 'audit',
  description = 'case entry',
  handler = function()
    local notes = {}
    local off1 = kage.register_keybinding('ctrl+l', function() return 'one' end)
    local off2 = kage.register_keybinding('ctrl+l', function() return 'two' end)
    notes.replace_ok = type(off2) == 'function'
    notes.off1_still_callable = pcall(off1)
    local off3 = kage.register_keybinding('ctrl+k', function() return 'three' end)
    pcall(off3)
    notes.off3_again_ok = pcall(off3)
    local del_ok, del_err = pcall(function() kage.keymap.del('g', '<C-k>') end)
    notes.del_refused = not del_ok
    notes.del_error = tostring(del_err)
    return { text = 'ok', structured = { value = 'ok', notes = notes } }
  end,
})
