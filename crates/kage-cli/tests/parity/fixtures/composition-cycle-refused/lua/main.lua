-- The Lua oracle freezes the refusal codes the composition check must
-- name; the stav leg computes the codes live from the variant
-- documents, and the case relation holds the two against each other.
kage.register_command({
  name = 'refusal_audit',
  description = 'case entry',
  handler = function()
    return { text = 'ok', structured = { pieces = { 'composition-cycle', 'composition-cycle' } } }
  end,
})
