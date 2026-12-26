-- The typed facade and the Lua surface audit the same steps, each on
-- its own store; the case relation holds the frozen rows against each
-- other, every source label excepted.
kage.register_command({
  name = 'opt_audit',
  description = 'case entry',
  handler = function()
    local rows = {}
    local function put(row)
      rows[#rows + 1] = row
    end
    kage.api.option_set('mouse', false)
    put({ step = 'set', name = 'mouse', value = false })
    local value, source = kage.api.option_get('mouse')
    put({ step = 'get', name = 'mouse', value = value, source = source })
    value, source = kage.api.option_get('timeoutlen')
    put({ step = 'get', name = 'timeoutlen', value = value, source = source })
    return { text = 'ok', structured = { rows = rows } }
  end,
})
