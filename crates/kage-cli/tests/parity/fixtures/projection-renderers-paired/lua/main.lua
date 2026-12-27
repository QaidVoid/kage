-- The block renderers the stav projections pair with. Each renderer
-- answers the payload its stav twin decodes: the wide and narrow
-- key_value rows for `card`, the zero-width panel for `usage`, a
-- removable renderer for `declined`, and a non-conforming value for
-- `broken`. The `runtime` kind registers only inside the entry
-- command, so the check never sees it while the host renders it.
local function card_lines(block)
  if block.width >= 60 then
    return { { text = 'text=' .. block.text } }
  end
  return { { text = block.text .. '=narrow' } }
end

kage.register_block_renderer('card', card_lines)
kage.register_block_renderer('usage', function(block)
  return { { text = 'panel=' .. block.text } }
end)
kage.register_block_renderer('declined', function(block)
  return { { text = 'declined=yes' } }
end)
kage.register_block_renderer('broken', function(block)
  return 42
end)

kage.register_command({
  name = 'renderer_audit',
  description = 'case entry',
  handler = function()
    kage.register_block_renderer('runtime', function(block)
      return { { text = 'runtime=' .. block.text } }
    end)
    return { text = 'ok' }
  end,
})
