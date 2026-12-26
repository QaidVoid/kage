-- Re-creating a clear group drops every handler the group held,
-- including the first declarer's, so the fire holds only the new
-- handlers; deleting an unknown group is ignored.
kage.api.augroup_create('mine', { clear = false })
kage.api.autocmd_create('turn_start', {
  group = 'mine',
  desc = 'first declarer',
  callback = function()
    kage.notify('keeper2_a')
  end,
})
kage.api.augroup_create('mine', { clear = true })
kage.api.autocmd_create('turn_start', {
  group = 'mine',
  desc = 'recreated first',
  callback = function()
    kage.notify('drop_x')
  end,
})
kage.api.autocmd_create('turn_start', {
  group = 'mine',
  desc = 'recreated second',
  callback = function()
    kage.notify('drop_y')
  end,
})
kage.register_command({
  name = 'drop_audit',
  description = 'case entry',
  handler = function()
    kage.api.augroup_del('nobody')
    return { text = 'ok', structured = { del_unknown_ok = true } }
  end,
})
