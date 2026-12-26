-- The later plugin layer of the guard case.
kage.on('should_stop_after_turn', function()
  kage.notify('allow')
  return false
end)
kage.on('should_stop_after_turn', function()
  kage.notify('boom')
  error('boom')
end)
kage.on('session_before_switch', function(target)
  kage.notify('pass')
  return nil
end)
