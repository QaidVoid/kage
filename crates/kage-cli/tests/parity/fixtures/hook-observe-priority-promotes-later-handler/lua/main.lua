-- The Lua surface keeps its creation order across both fires; the
-- stav surface promotes the later handler once its declaration
-- raises the priority, the approved difference the pair documents.
kage.api.autocmd_create('turn_end', {
  desc = 'first created',
  callback = function()
    kage.notify('a')
  end,
})
kage.api.autocmd_create('turn_end', {
  desc = 'second created',
  callback = function()
    kage.notify('b')
  end,
})
kage.register_command({
  name = 'prio_audit',
  description = 'case entry',
  handler = function()
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})
