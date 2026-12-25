-- Emits one piece per delta minute over the injected clock. The
-- harness installs its clock overrides before this file loads, so the
-- pieces carry the fixed minute, never the machine clock.
kage.register_command({
  name = "pieces",
  description = "per-delta pieces of the injected clock",
  handler = function(args)
    local epoch = kage.now_ms() // 1000
    local deltas_field = string.match(args, "(%S+)$") or ""
    local pieces = {}
    for delta in string.gmatch(deltas_field, "%d+") do
      pieces[#pieces + 1] = os.date("%H:%M", epoch + tonumber(delta) * 60)
    end
    kage.notify("delta-coalesce pieces " .. table.concat(pieces, " "))
    return { text = table.concat(pieces, " "), structured = { pieces = pieces } }
  end,
})
