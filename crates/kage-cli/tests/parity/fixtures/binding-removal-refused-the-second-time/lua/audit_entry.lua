-- Deleting a mapping works once and refuses the second time.
kage.register_command({
  name = 'audit',
  description = 'case entry',
  handler = function()
    kage.keymap.set('g', '<C-p>', kage.action.OpenModelPicker)
    local ok_first, err_first = pcall(function() kage.keymap.del('g', '<C-p>') end)
    local ok_second, err_second = pcall(function() kage.keymap.del('g', '<C-p>') end)
    return {
      text = 'ok',
      structured = {
        value = 'ok',
        first = ok_first and '' or tostring(err_first),
        second = ok_second and '' or tostring(err_second),
      },
    }
  end,
})
