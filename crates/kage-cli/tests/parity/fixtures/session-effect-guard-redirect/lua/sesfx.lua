-- The guard redirect choreography: the arm schedules a denied
-- switch, a switch the guard patches, and a fork_to whose point the
-- fork guard patches. The harness drains each request between the
-- callbacks, consults the same guards the engine consults, and
-- freezes one row per effect, matching the Stav leg's session host.
kage.request_capabilities({ 'session_write' })
kage.on('session_before_switch', function(target)
  if target == 'locked' then
    return { cancel = 'locked by probe' }
  end
  if target == 'from' then
    return { patch = 'to' }
  end
end)
kage.on('session_before_fork', function(target)
  if target == 'e1' then
    return { patch = 'e2' }
  end
end)
kage.register_command({
  name = 'arm',
  description = 'case entry',
  handler = function()
    kage.defer(function()
      kage.session.switch('locked')
      kage.notify('first')
    end, 10)
    kage.defer(function()
      kage.session.switch('from')
      kage.notify('second')
    end, 60)
    kage.defer(function()
      kage.session.fork_to('e1')
      kage.notify('third')
    end, 110)
    return { text = 'ok' }
  end,
})
