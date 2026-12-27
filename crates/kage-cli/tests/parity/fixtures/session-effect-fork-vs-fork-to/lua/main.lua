-- The fork vs fork_to choreography: from an ungranted package the
-- grant-free fork queues and the gated fork_to is absent, so its
-- call raises. The harness drains the fork request, freezes the
-- refusal, and the Stav leg's delivery refuses the same effect
-- naming the grant.
kage.register_command({
  name = 'arm',
  description = 'case entry',
  handler = function()
    kage.defer(function()
      kage.session.fork('e2')
      kage.notify('forked')
    end, 10)
    kage.defer(function()
      local ok = pcall(function() kage.session.fork_to('e3') end)
      kage.notify(ok and 'forked' or 'refused')
    end, 60)
    return { text = 'ok' }
  end,
})
