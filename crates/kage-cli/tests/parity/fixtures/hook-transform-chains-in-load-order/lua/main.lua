-- Transform handlers chain in load order: the first appends +a, the
-- second +b, and both surfaces end at the same final payload. The
-- notified names pair with the asked stav handlers.
kage.api.autocmd_create('before_provider_request', {
  desc = 'grow',
  callback = function(ev)
    kage.notify('grow')
    return ev.data .. '+a'
  end,
})
kage.api.autocmd_create('before_provider_request', {
  desc = 'chain',
  callback = function(ev)
    kage.notify('chain')
    return ev.data .. '+b'
  end,
})
kage.register_command({
  name = 'chain_audit',
  description = 'case entry',
  handler = function()
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})
