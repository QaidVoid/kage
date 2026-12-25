//! The injected clock and entropy of the harness. The harness owns the
//! overrides: one Lua chunk, evaluated against the shared globals after
//! the runtime builds and before any fixture loads, pins `os.date` to
//! the format subset the fixtures use computed from the fixed instant
//! and the fixed zone offset, pins `kage.now_ms` to the fixed instant,
//! and pins `math.random` to a generator seeded from the case entropy.
//! Reassigning existing keys of the shared tables works after the
//! build-time freeze, and every plugin environment snapshots the
//! overridden tables two levels deep at its first evaluation, so the
//! overrides reach every fixture. The machine clock and the machine
//! time zone never reach a fixture.

use kage_plugin::PluginRuntime;

use crate::manifest::{Case, Inputs};

/// The civil calendar fields of a local Unix time: the Hinnant
/// algorithm over integer division and remainder, total and
/// deterministic.
const CIVIL: &str = r"
local function civil_fields(days, rem)
  local z = days + 719468
  local era = z // 146097
  local doe = z - era * 146097
  local yoe = (doe - doe // 1460 + doe // 36524 - doe // 146096) // 365
  local y = yoe + era * 400
  local doy = doe - (365 * yoe + yoe // 4 - yoe // 100)
  local mp = (5 * doy + 2) // 153
  local d = doy - (153 * mp + 2) // 5 + 1
  local m = mp < 10 and mp + 3 or mp - 9
  local year = m <= 2 and y + 1 or y
  return year, m, d, rem // 3600, rem % 3600 // 60, rem % 60
end
";

/// The override chunk for one fixed instant, zone offset and seed.
fn override_source(inputs: &Inputs) -> String {
    let fixed_ms = inputs.epoch_secs * 1000;
    let offset = inputs.offset_secs;
    let seed = inputs.seed;
    format!(
        r#"do
  local fixed_ms = {fixed_ms}
  local offset = {offset}
  local state = {seed}

{CIVIL}

  os.date = function(fmt, time)
    local secs = time or (fixed_ms // 1000)
    local local_secs = secs + offset
    local year, month, day, hour, minute = civil_fields(local_secs // 86400, local_secs % 86400)
    fmt = fmt or "%Y-%m-%d %H:%M"
    local out = fmt:gsub("%%(.)", function(spec)
      if spec == "Y" then return string.format("%04d", year) end
      if spec == "m" then return string.format("%02d", month) end
      if spec == "d" then return string.format("%02d", day) end
      if spec == "H" then return string.format("%02d", hour) end
      if spec == "M" then return string.format("%02d", minute) end
      if spec == "%" then return "%" end
      error("os.date: unsupported format specifier %" .. spec)
    end)
    return out
  end

  math.random = function(m, n)
    state = state + 0x9e3779b97f4a7c15
    local z = state
    z = (z ~ (z >> 30)) * 0xbf58476d1ce4e5b9
    z = (z ~ (z >> 27)) * 0x94d049bb133111eb
    local draw = ((z ~ (z >> 31)) >> 11) / 9007199254740992.0
    if not m then return draw end
    if not n then return 1 + math.floor(draw * m) end
    return m + math.floor(draw * (n - m + 1))
  end

  kage.now_ms = function() return fixed_ms end
end
"#
    )
}

/// Install the clock and entropy overrides on the shared globals of
/// `runtime`.
///
/// # Errors
///
/// Returns a case-named error when the chunk fails to evaluate.
pub fn install_overrides(runtime: &PluginRuntime, inputs: &Inputs) -> Result<(), String> {
    runtime
        .eval(&override_source(inputs))
        .map(|_| ())
        .map_err(|e| format!("clock overrides: {e}"))
}

/// The offset failures of every case: the fixed local date must differ
/// from the UTC date at the same instant, so the fixtures prove the
/// offset path of the override instead of a zero offset.
#[must_use]
pub fn offset_failures(cases: &[Case]) -> Vec<String> {
    cases
        .iter()
        .filter_map(|case| {
            let utc = chrono::DateTime::from_timestamp(case.inputs.epoch_secs, 0)?;
            let local = utc.with_timezone(&chrono::FixedOffset::east_opt(case.inputs.offset_secs)?);
            (utc.date_naive() == local.date_naive()).then(|| {
                format!(
                    "case {}: the fixed offset does not move the local date away from the UTC date",
                    case.name
                )
            })
        })
        .collect()
}
