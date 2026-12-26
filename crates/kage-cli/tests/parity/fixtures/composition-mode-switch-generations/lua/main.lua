-- The Lua leg mirrors the case entry and a color_scheme watcher of
-- its own; the case relation reads the staged generations and the
-- fired rows of the stav side.
kage.api.autocmd_create('color_scheme', {
  pattern = 'sunset',
  desc = 'generation watcher',
  callback = function()
    kage.notify('alpha')
  end,
})
kage.register_command({
  name = 'gen_audit',
  description = 'case entry',
  handler = function()
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})
