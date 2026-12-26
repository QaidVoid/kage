-- Declared directories ride the discovery point: this fixture
-- contributes a skills directory the way a typed package's
-- descriptor does, and the plugin layer contributes the rest.
kage.on('resources_discover', function()
  return { skills = { 'extra-skills' } }
end)
kage.register_command({
  name = 'resources_audit',
  description = 'case entry',
  handler = function()
    return { text = 'ok', structured = { value = 'ok' } }
  end,
})
