-- Re-registered by every load generation, so the mapping that survives
-- a reload carries a fresh handler.
kage.register_keybinding('ctrl+g', function() return 'fired-g' end)
