-- A repeating timer keeps firing between queued host jobs; every
-- queued job runs, in order, while it repeats.
done = false
kage.on('turn_end', function(data)
  if data.label ~= nil and data.label ~= '' then
    kage.notify(data.label)
  end
  if data.label == 'job4' then
    done = true
  end
end)
local cancel_tick = nil
kage.register_command({
  name = 'arm',
  description = 'case entry',
  handler = function()
    cancel_tick = kage.timer(function()
      kage.notify('tick')
    end, 150)
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})
function stop()
  if cancel_tick ~= nil then
    cancel_tick()
  end
  done = true
end
