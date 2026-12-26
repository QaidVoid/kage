-- Patterns narrow both surfaces to the matching payload only: the
-- tool events match on the tool name and model_select on the new
-- model. The probe records the match value one callback saw.
local probe = {}
kage.api.autocmd_create('tool_call', {
  pattern = 'shell',
  desc = 'shell calls',
  callback = function(ev)
    kage.notify('call_shell')
  end,
})
kage.api.autocmd_create('tool_result', {
  pattern = 'read',
  desc = 'read results',
  callback = function(ev)
    kage.notify('listed_read')
  end,
})
kage.api.autocmd_create('tool_result', {
  pattern = 'shell',
  desc = 'shell results',
  callback = function(ev)
    kage.notify('listed_shell')
  end,
})
kage.api.autocmd_create('model_select', {
  pattern = 'opus',
  desc = 'opus picks',
  callback = function(ev)
    kage.notify('model_opus')
  end,
})
kage.register_command({
  name = 'pattern_audit',
  description = 'case entry',
  handler = function()
    local saw = {}
    local probe_id = kage.api.autocmd_create('model_select', {
      pattern = 'opus',
      desc = 'match probe',
      callback = function(ev)
        saw.match = ev.match
        saw.event = ev.event
      end,
    })
    kage.api.autocmd_exec('model_select', {
      pattern = 'opus',
      data = { prev = 'haiku', next = 'opus' },
    })
    kage.api.autocmd_del(probe_id)
    return { text = 'ok', structured = saw }
  end,
})
