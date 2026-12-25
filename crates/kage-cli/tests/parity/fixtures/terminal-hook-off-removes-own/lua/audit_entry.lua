-- Each off removes exactly its own hook: after off_a runs twice, only
-- the consuming hook remains.
kage.register_command({
  name = 'audit',
  description = 'case entry',
  handler = function()
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})

local off_a = kage.on_terminal_input(function()
  return false
end)
kage.on_terminal_input(function()
  return true
end)
off_a()
off_a()
