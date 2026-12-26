-- The fixture layer registers first, the plugin layer second and the
-- user layer last; the fire answers in that order.
kage.api.autocmd_create('turn_end', {
  desc = 'fixture layer',
  callback = function()
    kage.notify('a')
  end,
})
kage.register_command({
  name = 'order_audit',
  description = 'case entry',
  handler = function()
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})
