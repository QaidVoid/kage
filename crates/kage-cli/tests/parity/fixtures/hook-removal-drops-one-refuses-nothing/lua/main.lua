-- Deleting one autocmd by id removes exactly that one; deleting a
-- missing id, twice, is ignored, and the surviving handler still
-- answers the fire.
local gone_id
kage.api.autocmd_create('turn_end', {
  desc = 'survivor',
  callback = function()
    kage.notify('stays')
  end,
})
gone_id = kage.api.autocmd_create('turn_end', {
  desc = 'deleted by the audit',
  callback = function()
    kage.notify('gone')
  end,
})
kage.register_command({
  name = 'unsub_audit',
  description = 'case entry',
  handler = function()
    kage.api.autocmd_del(gone_id)
    kage.api.autocmd_del(gone_id)
    kage.api.autocmd_del(987654)
    return { text = 'ok', structured = { missing_del_ok = true } }
  end,
})
