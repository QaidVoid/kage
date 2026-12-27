-- The automatic writes choreography: the arm only arms the
-- machinery, and the deferred callback, invoked with no command,
-- queues an append, a label and a steering message. The harness
-- waits for the callback, drains the queues and freezes one row per
-- effect, matching the Stav leg's timer callback whose effect list
-- carries the same three writes.
kage.request_capabilities({ 'session_write' })
kage.register_command({
  name = 'arm',
  description = 'case entry',
  handler = function()
    kage.defer(function()
      kage.session.append_entry('probe:tps', { v = 1 })
      kage.session.set_label('e1', 'keep')
      kage.send_message('steer now')
      kage.notify('writes queued')
    end, 10)
    return { text = 'ok' }
  end,
})
