-- A deletion inside a dispatch completes the running snapshot: the
-- fire that deletes still answers all three, the next fire holds two.
local duo_id
kage.api.autocmd_create('agent_end', {
  desc = 'first',
  callback = function()
    kage.notify('a1')
  end,
})
kage.api.autocmd_create('agent_end', {
  desc = 'revokes the duo handler',
  callback = function()
    kage.notify('a3')
    if duo_id then
      kage.api.autocmd_del(duo_id)
    end
  end,
})
kage.register_command({
  name = 'trim_audit',
  description = 'case entry',
  handler = function()
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})
