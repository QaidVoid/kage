-- The user point matches patterns on the payload's match field: the
-- fixture's watcher answers the greeting fire only, and the command
-- probe records what the exec delivered and what it did not.
local seen = {}
kage.api.autocmd_create('user', {
  pattern = 'greeting',
  desc = 'greeting watcher',
  callback = function(ev)
    kage.notify('first')
    seen[#seen + 1] = ev.match .. '/' .. tostring(ev.data.word)
  end,
})
kage.register_command({
  name = 'user_audit',
  description = 'case entry',
  handler = function()
    kage.api.autocmd_exec('user', { pattern = 'greeting', data = { word = 'hello' } })
    seen[#seen + 1] = 'exec/greeting'
    kage.api.autocmd_exec('user', { pattern = 'farewell', data = { word = 'bye' } })
    return { text = 'ok', structured = { exec_seen = seen } }
  end,
})
