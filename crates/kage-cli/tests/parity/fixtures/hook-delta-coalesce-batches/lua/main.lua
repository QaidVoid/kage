-- The streaming point delivers one dispatch per delta on this leg;
-- the paired typed leg folds each batch into one payload, so the
-- handler runs once per batch there and once per delta here.
kage.on('message_start', function()
  kage.notify('mstart')
end)
kage.on('message_update', function(data)
  kage.notify('d:' .. data.id .. ':' .. data.delta)
end)
kage.register_command({
  name = 'delta_audit',
  description = 'case entry',
  handler = function()
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})
