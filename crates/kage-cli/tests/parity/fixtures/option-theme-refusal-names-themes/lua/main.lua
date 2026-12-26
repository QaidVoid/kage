-- The theme option validates against the host's theme names, and an
-- accepted pick serves the audit that follows it; the frozen refusal
-- must carry the names the typed audit names.
kage.register_command({
  name = 'opt_audit',
  description = 'case entry',
  handler = function()
    local rows = {}
    local ok, err = pcall(kage.api.option_set, 'theme', 'solarized')
    rows[#rows + 1] = { step = 'refused', name = 'theme', value = 'solarized',
      refusal = tostring(err) }
    kage.api.option_set('theme', 'tokyo-night')
    rows[#rows + 1] = { step = 'set', name = 'theme', value = 'tokyo-night' }
    local value, source = kage.api.option_get('theme')
    rows[#rows + 1] = { step = 'get', name = 'theme', value = value, source = source }
    return { text = 'ok', structured = { rows = rows } }
  end,
})
