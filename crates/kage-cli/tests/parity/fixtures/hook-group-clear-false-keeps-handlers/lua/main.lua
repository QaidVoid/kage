-- A group declared keep (clear = false) by a second declarer keeps
-- the earlier handlers: both surfaces hold two after the merge.
kage.api.augroup_create('mine', { clear = false })
kage.api.autocmd_create('turn_start', {
  group = 'mine',
  desc = 'keeper from the first declarer',
  callback = function()
    kage.notify('keeper_a')
  end,
})
kage.api.autocmd_create('turn_start', {
  group = 'mine',
  desc = 'late joiner',
  callback = function()
    kage.notify('keep_b')
  end,
})
kage.register_command({
  name = 'keep_audit',
  description = 'case entry',
  handler = function()
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})
