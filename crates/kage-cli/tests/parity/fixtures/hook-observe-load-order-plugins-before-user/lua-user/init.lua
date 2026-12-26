-- The user layer loads last and answers last.
kage.api.autocmd_create('turn_end', {
  desc = 'user layer',
  callback = function()
    kage.notify('c')
  end,
})
