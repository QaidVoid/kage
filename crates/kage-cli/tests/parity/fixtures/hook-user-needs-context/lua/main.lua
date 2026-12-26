-- The user point carries conversation text, so a plugin without the
-- context capability cannot subscribe: the create warns and refuses
-- on both attempt paths, while the trusted user layer answers.
local saw = {}
local function attempt(where)
  local id = kage.api.autocmd_create('user', {
    desc = 'gate probe ' .. where,
    callback = function() end,
  })
  saw[where] = id == nil
end
attempt('direct')
kage.register_command({
  name = 'user_gate_audit',
  description = 'case entry',
  handler = function()
    attempt('command')
    return { text = 'ok', structured = saw }
  end,
})
