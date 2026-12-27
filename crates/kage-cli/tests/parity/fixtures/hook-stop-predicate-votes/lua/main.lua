-- The stop predicate: a true vote stops the run, and a fixture reload
-- that revokes the only watcher asks nobody, so the same fire
-- proceeds.
kage.register_command({
  name = 'stop_audit',
  description = 'case entry',
  handler = function()
    kage.on('should_stop_after_turn', function()
      kage.notify('stop')
      return true
    end)
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})
