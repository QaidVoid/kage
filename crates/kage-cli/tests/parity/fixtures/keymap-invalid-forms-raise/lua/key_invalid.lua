-- Malformed mode and rhs forms raise at set time and the keymap
-- keeps none of them; the register_keybinding surface refuses its own
-- malformed specs the same way.
kage.register_command({
  name = 'audit',
  description = 'case entry',
  handler = function()
    local results = {}
    local function probe(name, f)
      local ok, err = pcall(f)
      results[name] = not ok
      results[name .. '_msg'] = tostring(err)
    end
    probe('bad_mode_letter', function() kage.keymap.set('q', 'x', '<Nop>') end)
    probe('bad_key_notation', function() kage.keymap.set('n', '<Nope>', '<Nop>') end)
    probe('bad_rhs_string', function() kage.keymap.set('n', 'x', 'theme set dark') end)
    probe('bad_rhs_table', function() kage.keymap.set('n', 'x', kage.opt) end)
    probe('bad_mode_type', function() kage.keymap.set(1, 'x', '<Nop>') end)
    probe('del_missing', function() kage.keymap.del('n', 'x') end)
    probe('register_bad_key', function()
      kage.register_keybinding('ctrl+nope+', function() end)
    end)
    probe('register_no_key', function()
      kage.register_keybinding({ description = 'x' }, function() end)
    end)
    probe('register_bad_spec', function() kage.register_keybinding(5, function() end) end)
    return { text = 'ok', structured = { value = 'ok', probes = results } }
  end,
})
