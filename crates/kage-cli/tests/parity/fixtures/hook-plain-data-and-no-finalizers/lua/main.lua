-- Event data is plain: finalizer metatables are refused, an ordinary
-- metatable is kept, a metatable one handler plants on the event data
-- never reaches a later handler, and the trap's registration never
-- lands, so nothing subscribes to the transform point.
local saw = {}
saw.gc_refused_fn = not pcall(setmetatable, {}, { __gc = function() end })
saw.gc_refused_false = not pcall(setmetatable, {}, { __gc = false })
saw.metatable_kept = getmetatable(setmetatable({}, { __index = {} })) ~= nil

local trap_hit = false
kage.api.autocmd_create('agent_start', {
  desc = 'plants a metatable',
  callback = function(ev)
    kage.notify('planter')
    setmetatable(ev.data, {
      __index = function()
        trap_hit = true
        return nil
      end,
    })
  end,
})
kage.api.autocmd_create('agent_start', {
  desc = 'reads the data after the planter',
  callback = function(ev)
    kage.notify('probe')
    local _ = ev.data.missing
  end,
})
saw.trap_unseen = not trap_hit

kage.register_command({
  name = 'plain_audit',
  description = 'case entry',
  handler = function()
    local registered_late = false
    local trap = setmetatable({}, {
      __index = function()
        registered_late = true
        return 1
      end,
    })
    local _ = trap.anything
    saw.command_trap_reads = registered_late
    return { text = 'ok', structured = saw }
  end,
})
