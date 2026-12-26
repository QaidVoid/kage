-- The news package sees only its own settings slice; the fire names
-- the fields the slice carries, sorted.
kage.api.autocmd_create('color_scheme', {
  desc = 'news settings watcher',
  callback = function()
    local cfg = kage.plugin_config()
    local names = {}
    for name in pairs(cfg) do
      names[#names + 1] = name
    end
    table.sort(names)
    kage.notify('news ' .. table.concat(names, ', '))
  end,
})
