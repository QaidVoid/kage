-- The host fires color_scheme after every theme load and reload, so
-- a mid generation that restates one watcher sweeps the other: the
-- sunset fire asks both, then one, and dawn asks none. The second
-- watcher is a command-body registration the reload clears.
kage.api.autocmd_create('color_scheme', {
  pattern = 'sunset',
  desc = 'kept theme watcher',
  callback = function()
    kage.notify('alpha')
  end,
})
kage.register_command({
  name = 'theme_audit',
  description = 'case entry',
  handler = function()
    kage.api.autocmd_create('color_scheme', {
      pattern = 'sunset',
      desc = 'dropped theme watcher',
      callback = function()
        kage.notify('beta')
      end,
    })
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})
