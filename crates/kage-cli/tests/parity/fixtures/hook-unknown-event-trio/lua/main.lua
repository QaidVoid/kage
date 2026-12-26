-- An unknown event name subscribes to nothing and warns exactly
-- once across repeated attempts; the off is still a function and the
-- direct create raises.
local off1 = kage.on('agent_ennd', function()
  kage.notify('must not run')
end)
local off2 = kage.on('agent_ennd', function()
  kage.notify('must not run')
end)
local saw = {
  off1_fn = type(off1) == 'function',
  off2_fn = type(off2) == 'function',
  create_refused = not pcall(kage.api.autocmd_create, 'agent_ennd', {
    callback = function() end,
  }),
}
kage.register_command({
  name = 'typo_audit',
  description = 'case entry',
  handler = function()
    return { text = 'ok', structured = saw }
  end,
})
