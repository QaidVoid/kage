-- The plugin layer subscribes to the same fire after the fixture,
-- so the paired legs run first then greet in load order.
kage.api.autocmd_create('user', {
  pattern = 'greeting',
  desc = 'extra greeting watcher',
  callback = function()
    kage.notify('greet')
  end,
})
