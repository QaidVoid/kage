-- The plugin layer contributes the remaining directories, so both
-- legs end at the same aggregate: the manifest base first, then the
-- contributed paths in load order.
kage.on('resources_discover', function()
  return { skills = { 'more-skills' }, templates = { 'extra-templates' } }
end)
