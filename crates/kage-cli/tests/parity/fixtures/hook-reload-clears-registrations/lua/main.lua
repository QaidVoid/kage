-- A reload clears every registration, including the one a command
-- body created, so only the fixture's own handler survives it.
kage.api.autocmd_create('turn_end', {
  desc = 'from the fixture file',
  callback = function()
    kage.notify('kept')
  end,
})
kage.register_command({
  name = 'reload_audit',
  description = 'case entry',
  handler = function()
    kage.api.autocmd_create('turn_end', {
      desc = 'from the command body',
      callback = function()
        kage.notify('dropped')
      end,
    })
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})
