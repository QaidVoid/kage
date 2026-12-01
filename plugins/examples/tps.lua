-- tps.lua - tokens-per-second display.
--
-- Adds up output tokens reported by every `message_end` event during a run.
-- On `agent_end`, computes throughput against wall-clock and pushes a
-- one-line summary through `kage.notify`. It measures one run at a
-- time: the events carry no session id, so a run that starts while
-- another is active makes it report the overlap rather than combine the
-- two runs.
--
-- `message_end` rides behind the `context` capability like the other
-- transcript-bearing events, even though this plugin reads only its
-- usage: request it here and grant it in
-- [plugins.capabilities], or kage.on silently drops the hook.
--
-- Drop into ~/.config/kage/plugins/ and load with `cargo run -p kage-cli -- ...`.

kage.request_capabilities({ 'context' })

local started_at = nil
local total_output = 0
local overlapping = false

kage.on('agent_start', function()
    if started_at ~= nil then
        overlapping = true
        return
    end
    started_at = kage.now_ms()
    total_output = 0
    overlapping = false
end)

kage.on('message_end', function(ev)
    if overlapping or started_at == nil then return end
    if ev.usage and ev.usage.output then
        total_output = total_output + ev.usage.output
    end
end)

kage.on('agent_end', function()
    if started_at == nil then return end
    local elapsed_ms = kage.now_ms() - started_at
    if overlapping then
        kage.notify('tps: overlapping runs, no per-run measurement')
    elseif elapsed_ms <= 0 then
        kage.notify(string.format('tps: %d output tokens (no elapsed time)', total_output))
    else
        local tps = total_output * 1000.0 / elapsed_ms
        kage.notify(string.format(
            'tps: %d tokens in %.2fs (%.1f tok/s)',
            total_output, elapsed_ms / 1000.0, tps
        ))
    end
    started_at = nil
    total_output = 0
    overlapping = false
end)
