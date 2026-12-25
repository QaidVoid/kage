-- Reports the injected clock reading as the shared value. The harness
-- installs its clock and entropy overrides before this file loads, so
-- every reading below is the fixed one, never the machine clock.
kage.register_command({
  name = "stamp",
  description = "stamp of the injected clock",
  handler = function(args)
    local fields = {}
    for field in string.gmatch(args, "%S+") do
      fields[#fields + 1] = field
    end
    local epoch = kage.now_ms() // 1000
    local offset = tonumber(fields[2] or "0")
    local value = os.date("%Y-%m-%d %H:%M")
    local local_date = os.date("%Y-%m-%d")
    local utc_date = os.date("%Y-%m-%d", epoch - offset)
    local first = math.random()
    local second = math.random()
    kage.notify("clock-today stamp " .. value)
    return {
      text = value,
      structured = {
        value = value,
        local_date = local_date,
        utc_date = utc_date,
        draws_differ = first ~= second,
        in_unit_range = first >= 0 and first < 1,
      },
    }
  end,
})
