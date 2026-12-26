-- Re-running the setup that creates a clear group stays at one
-- subscription per handler, on the reload between the fires and on
-- the re-declared stav group after the first fire.
local function setup()
  kage.api.augroup_create('mine', { clear = true })
  kage.api.autocmd_create('turn_start', {
    group = 'mine',
    desc = 'group open',
    callback = function()
      kage.notify('open')
    end,
  })
  kage.api.autocmd_create('turn_end', {
    group = 'mine',
    desc = 'group close',
    callback = function()
      kage.notify('close')
    end,
  })
end
setup()
kage.register_command({
  name = 'group_audit',
  description = 'case entry',
  handler = function()
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})
