-- The action surface is a read-only table naming every action; the
-- count action is a callable and the plain actions are not.
kage.register_command({
  name = 'audit',
  description = 'case entry',
  handler = function()
    local n = 0
    for _ in pairs(kage.action) do n = n + 1 end
    local readonly_ok = not pcall(function() kage.action.Bogus = 1 end)
    return {
      text = 'ok',
      structured = {
        count = n,
        readonly = readonly_ok,
        scroll_callable = type(kage.action.scroll) == 'function',
        openhelp_not_callable = type(kage.action.OpenHelp) == 'userdata',
        value = 'ok',
      },
    }
  end,
})
