-- A handler that raises reports failure with its message.
kage.register_command({
  name = 'audit',
  description = 'broken',
  handler = function() error('nope') end,
})
