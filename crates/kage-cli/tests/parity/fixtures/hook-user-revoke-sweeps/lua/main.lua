-- A registration a command body made dies with the fixture reload:
-- the revoked user handler is gone after the mid generation, so the
-- second fire asks nobody on either leg.
kage.register_command({
  name = 'revoke_audit',
  description = 'case entry',
  handler = function()
    kage.on('user', function()
      kage.notify('revoked_user')
    end)
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})
