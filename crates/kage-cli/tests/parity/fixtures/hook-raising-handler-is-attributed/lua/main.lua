-- A raising callback is named by its description and owner in the
-- error log, the handlers after it still run, and the stav surface
-- attributes the fault to the owning package.
kage.api.autocmd_create('agent_end', {
  desc = 'boomer',
  callback = function()
    error('boom')
  end,
})
kage.api.autocmd_create('agent_end', {
  desc = 'runs after the raise',
  callback = function()
    kage.notify('after')
  end,
})
kage.register_command({
  name = 'boom_audit',
  description = 'case entry',
  handler = function()
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})
