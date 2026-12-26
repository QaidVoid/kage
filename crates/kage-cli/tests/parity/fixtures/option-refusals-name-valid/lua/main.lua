-- Every refusal names what would be valid: an unknown option lists
-- the names, a wrong value names the kind or the range it broke. The
-- frozen refusal text must carry what the typed audit names.
kage.register_command({
  name = 'opt_audit',
  description = 'case entry',
  handler = function()
    local rows = {}
    local function refuse(name, value)
      local ok, err = pcall(kage.api.option_set, name, value)
      rows[#rows + 1] =
        { step = 'refused', name = name, value = value, refusal = tostring(err) }
    end
    refuse('nosuchopt', true)
    refuse('mouse', 'yes')
    refuse('timeoutlen', 999999)
    return { text = 'ok', structured = { rows = rows } }
  end,
})
