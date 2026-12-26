-- A once autocmd fires once and leaves no subscription behind; the
-- stav hook of the same shape fires the same one time.
kage.api.autocmd_create('turn_end', {
  desc = 'once watcher',
  once = true,
  callback = function()
    kage.notify('once')
  end,
})

kage.register_command({
  name = 'once_audit',
  description = 'case entry',
  handler = function()
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})
