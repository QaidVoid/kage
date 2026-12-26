-- With the context grant the same registrations run: the direct
-- create, the kage.on subscription (whose off deletes exactly it) and
-- the deferred callback all subscribe, and the granted handlers
-- answer the fires.
local saw = {}
kage.api.autocmd_create('tool_call', {
  desc = 'granted tool watch',
  callback = function(ev)
    kage.notify('tool_watch')
    saw.call_payload = ev.data and true or false
  end,
})

local off = kage.on('before_provider_request', function(text)
  kage.notify('must not run')
  return text
end)
saw.off_fn = type(off) == 'function'
off()

kage.defer(function()
  kage.on('transform_context', function(data)
    kage.notify('defer_saw')
    return data
  end)
  done = true
end, 1)

kage.api.autocmd_create('turn_end', {
  once = true,
  desc = 'granted once',
  callback = function()
    kage.notify('once_saw')
  end,
})

kage.register_command({
  name = 'grant_audit',
  description = 'case entry',
  handler = function()
    return { text = 'ok', structured = saw }
  end,
})
