-- A choice outside its list is refused before the handler runs: the
-- invocation reports an error naming the value and the handler never
-- executes.
kage.register_command({
  name = 'go',
  description = 'moves in a direction',
  args = {
    { name = 'direction', kind = 'choice', choices = { 'north', 'south' }, optional = false },
  },
  handler = function()
    kage.notify('moved')
    return { text = 'moved', structured = { value = 'moved' } }
  end,
})
