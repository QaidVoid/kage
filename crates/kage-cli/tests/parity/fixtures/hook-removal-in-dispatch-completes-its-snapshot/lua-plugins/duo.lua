-- The plugin-layer handler the first dispatch deletes.
kage.api.autocmd_create('agent_end', {
  desc = 'duo second',
  callback = function()
    kage.notify('a2')
  end,
})
