-- The plugin layer of the load-order case.
kage.api.autocmd_create('turn_end', {
  desc = 'plugin layer',
  callback = function()
    kage.notify('b')
  end,
})
