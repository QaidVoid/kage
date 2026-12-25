-- The hook spins past its deadline on the slow key, so the key passes
-- through with exactly one warning, and answers in time otherwise.
kage.register_command({
  name = 'audit',
  description = 'case entry',
  handler = function()
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})

kage.on_terminal_input(function(ev)
  if ev.code == 'slow' then
    local until_then = os.clock() + 0.3
    while os.clock() < until_then do end
  end
  return true
end)
