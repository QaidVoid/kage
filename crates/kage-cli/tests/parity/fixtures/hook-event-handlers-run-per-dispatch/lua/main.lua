-- A handler registered in the plugin env keeps its closure state
-- across dispatches: the audit fires the point twice inside the
-- command and counts two, then the harness fires answer too.
local hits = 0
kage.on('agent_start', function()
  hits = hits + 1
  kage.notify('env_watch')
end)
kage.register_command({
  name = 'env_audit',
  description = 'case entry',
  handler = function()
    kage.api.autocmd_exec('agent_start', { data = {} })
    kage.api.autocmd_exec('agent_start', { data = {} })
    return { text = 'ok', structured = { hits = hits } }
  end,
})
