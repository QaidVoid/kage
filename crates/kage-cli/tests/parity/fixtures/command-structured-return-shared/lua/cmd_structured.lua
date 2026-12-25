-- A handler returning a table carries text and a structured payload.
kage.register_command({
  name = 'audit',
  description = 'structured return',
  handler = function()
    return { text = 'ok', structured = { n = 1, value = 'ok' } }
  end,
})
