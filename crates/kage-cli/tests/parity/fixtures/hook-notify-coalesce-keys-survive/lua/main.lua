-- A repeat queued for one key replaces the stale payload, so the
-- owner thread runs one dispatch per key with the newest payload.
-- The deferred spinner holds the owner thread while the harness
-- queues the notifications: it announces itself through the log,
-- spins while the mouse option is false, and the harness restores
-- the option once every repeat is queued.
kage.on('turn_end', function(data)
  kage.notify(data.cmd .. ' exit ' .. tostring(data.exit_code))
end)
kage.register_command({
  name = 'queue_audit',
  description = 'case entry',
  handler = function()
    kage.defer(function()
      kage.log('info', 'parity gate held')
      while kage.opt.mouse == false do end
    end, 1)
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})
