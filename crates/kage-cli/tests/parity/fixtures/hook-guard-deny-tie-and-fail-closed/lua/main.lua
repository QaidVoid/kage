-- The guard matrix on the Lua surface: the first decision stops the
-- point, a raising callback is logged and treated as allowing, there
-- is no fuel or deadline, and the veto point takes the first cancel
-- or patch.
kage.on('should_stop_after_turn', function()
  kage.notify('soft')
  return false
end)
kage.on('should_stop_after_turn', function()
  kage.notify('stopper')
  return true
end)
kage.on('session_before_switch', function(target)
  kage.notify('veto')
  return { cancel = 'busy' }
end)
kage.on('session_before_fork', function(target)
  kage.notify('patcher')
  return { patch = 'main.1' }
end)
kage.register_command({
  name = 'guard_audit',
  description = 'case entry',
  handler = function()
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})
