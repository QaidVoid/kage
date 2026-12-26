-- Bad input is refused, not dropped: an unknown event, a pattern on
-- an event without a match key, an unknown group and a missing
-- callback all raise on creation and execution, while `*` and a
-- valid wildcard registration are accepted and answer the fire.
local saw = {}
saw.create_unknown_refused = not pcall(kage.api.autocmd_create, 'agent_ennd', {
  callback = function() end,
})
saw.exec_unknown_refused = not pcall(kage.api.autocmd_exec, 'agent_ennd', { data = {} })
saw.pattern_refused = not pcall(kage.api.autocmd_create, 'turn_end', {
  pattern = 'end',
  callback = function() end,
})
saw.pattern_star_ok = kage.api.autocmd_create('turn_end', {
  pattern = '*',
  desc = 'accepted wildcard',
  callback = function() end,
}) ~= nil
kage.api.autocmd_create('agent_end', {
  desc = 'accepted answer',
  callback = function()
    kage.notify('wildcard')
  end,
})
saw.group_refused = not pcall(kage.api.autocmd_create, 'turn_start', {
  group = 'ghost',
  callback = function() end,
})
saw.callback_refused = not pcall(kage.api.autocmd_create, 'turn_start', {})
kage.register_command({
  name = 'bad_audit',
  description = 'case entry',
  handler = function()
    return { text = 'ok', structured = saw }
  end,
})
