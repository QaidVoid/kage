-- The seeded origin reads back with its source, and a write records
-- the surface that made it; the case relation holds the frozen rows
-- against the typed audit, every source label excepted.
kage.register_command({
  name = 'opt_audit',
  description = 'case entry',
  handler = function()
    local rows = {}
    local function put(row)
      rows[#rows + 1] = row
    end
    local value, source = kage.api.option_get('leader')
    put({ step = 'get', name = 'leader', value = value, source = source })
    kage.api.option_set('timeoutlen', 500)
    put({ step = 'set', name = 'timeoutlen', value = 500 })
    value, source = kage.api.option_get('timeoutlen')
    put({ step = 'get', name = 'timeoutlen', value = value, source = source })
    return { text = 'ok', structured = { rows = rows } }
  end,
})
