-- <leader> expands with the leader option at set time, so a mapping
-- made before the option change keeps the old expansion.
kage.register_command({
  name = 'audit',
  description = 'case entry',
  handler = function()
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})

kage.keymap.set('n', '<leader>s', ':audit')
kage.keymap.set('n', '<leader>k', '<Nop>')
kage.opt.leader = '<Space>'
kage.keymap.set('n', '<leader>b', '<Nop>')
