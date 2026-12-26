-- Every notification point of the typed catalog answers its fire:
-- each handler notifies the tag its typed counterpart is declared
-- under, so the paired legs prove the point ran.
kage.on('before_agent_start', function()
  kage.notify('bas')
end)
kage.on('message_start', function()
  kage.notify('mstart')
end)
kage.on('message_end', function()
  kage.notify('mend')
end)
kage.on('after_provider_response', function()
  kage.notify('aresp')
end)
kage.on('tool_update', function()
  kage.notify('tupd')
end)
kage.on('thinking_level_select', function()
  kage.notify('think')
end)
kage.on('permission_mode_select', function()
  kage.notify('perm')
end)
kage.on('option_set', function()
  kage.notify('opt')
end)
kage.register_command({
  name = 'note_audit',
  description = 'case entry',
  handler = function()
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})
