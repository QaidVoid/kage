-- Registrations at the context-gated points are refused for a plugin
-- without the grant: the direct create, the kage.on path, a command
-- body, a keymap handler and the deferred / timer callbacks all log
-- a warning and subscribe to nothing, while the trusted user layer
-- subscribes and answers the fire.
local saw = {}
local function attempt(where)
  local id = kage.api.autocmd_create('tool_call', {
    desc = 'gate probe ' .. where,
    callback = function() end,
  })
  saw[where] = id == nil
end
attempt('direct')

local off = kage.on('message_end', function()
  kage.notify('must not run')
end)
saw.off_fn = type(off) == 'function'

kage.keymap.set('n', '<C-g>', function()
  attempt('keymap')
end, { desc = 'gate probe' })

kage.register_command({
  name = 'gate_audit',
  description = 'case entry',
  handler = function()
    attempt('command')
    kage.defer(function()
      attempt('deferred')
    end, 1)
    kage.timer(function()
      attempt('timer')
      done = true
    end, 60)
    return { text = 'ok', structured = saw }
  end,
})
