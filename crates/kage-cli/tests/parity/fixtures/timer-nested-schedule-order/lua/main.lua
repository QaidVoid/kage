-- The nested-schedule trace: the tick schedules a one-shot callback
-- from inside a timer pass, the next queued host job runs before the
-- scheduled callback, and the queued job after it runs last.
--
-- On the Lua owner loop a timer pass can only run while no host job
-- is queued (the event receive wins over the timer deadline), so the
-- leg realizes the interleaving by waiting for the nested callback
-- before it queues the last job. The Stav scheduler realizes it
-- genuinely: its turn runs one queued job and then the due timer
-- pass, so the same frozen trace comes out of a stricter premise.
done = false
kage.on('turn_end', function(data)
  if data.label ~= nil and data.label ~= '' then
    kage.notify(data.label)
  end
  if data.label == 'job2' then
    done = true
  end
end)
kage.register_command({
  name = 'arm',
  description = 'case entry',
  handler = function()
    kage.defer(function()
      kage.schedule(function()
        kage.notify('nested')
      end)
    end, 50)
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})
