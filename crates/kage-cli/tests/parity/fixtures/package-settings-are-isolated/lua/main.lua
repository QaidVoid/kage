-- The case entry point; the settings watchers live in their own
-- plugin files, so each sees only the slice the host handed it.
kage.register_command({
  name = 'iso_audit',
  description = 'case entry',
  handler = function()
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})
