-- Every rhs kind the Lua surface accepts, with descriptions and help
-- groups, and the scroll action with positive and negative counts.
local map, act = kage.keymap.set, kage.action
map('g', '<C-p>', act.OpenModelPicker, { desc = 'models', group = 'pickers' })
map('b', '<PageDown>', act.scroll(20))
map('b', '<PageUp>', act.scroll(-20))
map({ 'n', 'b' }, '<leader>t', ':theme set dark')
map('i', '<C-l>', function() return 'hi' end)
map('n', 'x', '<Nop>')

kage.register_command({
  name = 'audit',
  description = 'case entry',
  handler = function()
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})
