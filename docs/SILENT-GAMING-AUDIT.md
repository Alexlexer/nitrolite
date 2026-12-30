# Silent Gaming — protocol audit

Static analysis of `AcerAgentService`, `AcerSysMonitorService` and the NitroSense
client (`app.asar`), plus read-only protocol probes. **No fan write has been
performed, in any revision of this work.**

Confidence labels used throughout:

- **Confirmed** — read from source/binary or observed from a read-only request.
- **Strongly supported** — several independent observations agree, but no
  decisive proof.
- **Hypothesis** — plausible, untested.
- **Unknown** — no evidence; explicitly not guessed.

## Verdict for ANV15-51

`FAN_CONTROL` is exposed and readable, and reports `Auto`. A `Custom` enum value
exists and per-fan capability metadata (0–100) is available — but **none of that
proves the hardware accepts or honours a Custom write**. That remains untested.

## 1. Two services, one framing

| Service | Port | Adapter in NitroSense | Serves |
|---|---|---|---|
| `AcerSysMonitorService` | 46753 | `SysMonitorAdaptor` | `GET_MONITOR_DATA` — RPM, temperatures, usage |
| `AcerAgentService` | 46933 | `PSSdkAdapter` | device state: `FAN_CONTROL`, `OPERATING_MODE`, … |
| `AcerSysMonitorService` | 46760 | (legacy WebSocket listener) | unused by the client |

Both use:

```
"ACER"            4 bytes ASCII
uint32 LE         command id
UTF-8 JSON        payload
```

Replies: `{"data": …, "request": "<name>", "result": "<code>"}`; `"0"` is success.

An earlier investigation sent device commands to 46753 and saw `{"result":"3"}`
for **every** function. That uniformity was the clue: it is a wrong-service
error, not a capability refusal. The same requests succeed on 46933.

## 2. Command ids

| Id | Command | Direction |
|---|---|---|
| 0 | `INITIALIZATION` | read |
| 10 | `GET_MONITOR_DATA` (46753 only) | read |
| 20 | `GET_UPDATED_DATA` | read |
| 30 | `GET_CONNECTED_DEVICE` | read |
| 100 | `SET_DEVICE_DATA` | **write** |

Only the read ids are representable in `src/agent.rs`; see §11.

## 3. Lifecycle

**INITIALIZATION** takes a `Function` selector and returns different things per
selector — it is a general capability/version query, not just a handshake:

| Selector | Returns |
|---|---|
| `VERSION` | `"1.2.2108.1"` (agent), `"1.0.1019.0"` (monitor) |
| `SUPPORT_FAN_CONTROL` | array of per-fan capability objects |
| `SUPPORT_OPERATING_MODE` | array of supported mode names |

**GET_UPDATED_DATA** returns a device's current value in `data`.

**GET_CONNECTED_DEVICE** returns `{"data": null, "result": "1"}` here; `1` is a
distinct non-error code meaning "nothing to report". It lists external devices,
not internal fans.

**SET_DEVICE_DATA** is the write path and is documented here for completeness
only. See `docs/PROTOCOL.md` for framing; no executable code in this repository
can construct or transmit it.

## 4. FAN_CONTROL semantics

**Modes** (`FAN_MODE`, client enum — **confirmed**): `Auto = 0`, `Max = 1`,
`Custom = 2`.

**Live state on this machine (confirmed by read):**

```json
{ "mode": 0,
  "custom_fan_data": [
    { "fan_custom_auto": 1, "fan_custom_speed": 100, "fan_index": 0, "fan_name": "CPU" },
    { "fan_custom_auto": 1, "fan_custom_speed": 100, "fan_index": 0, "fan_name": "GPU" } ] }
```

**The device reports `Auto` (0).** `Custom` (2) is an enum value that appears only
in a *rendered proposal* (`nitrolite fan-plan`), never in a reading. An earlier
revision of this document said the device "reports a Custom mode"; that was
wrong and is corrected here.

**Field semantics:**

| Field | Meaning | Status |
|---|---|---|
| `mode` | `FAN_MODE` selector | confirmed |
| `fan_name` | `"CPU"` / `"GPU"` / `"GPU2"` | confirmed |
| `fan_custom_speed` | value in the per-fan 0–100 range | range confirmed; unit semantic = see §6 |
| `fan_custom_auto` | `0` = custom (explicit speed), `1` = auto | **confirmed** (client `R2 = {custom:0, auto:1}`) |
| `fan_index` | per-device position, **not** a unique id here | strongly supported |

**`fan_index` is not an identifier on this model.** Both fans report `0` in the
live object *and* in capability metadata, while the client's default scenario
gives `GPU2` index `1`. Code must key on `fan_name`.

## 5. Capability metadata

`INITIALIZATION` + `{"Function":"SUPPORT_FAN_CONTROL"}` — **confirmed** read:

```json
[ { "fan_custom_max_speed":100, "fan_custom_min_speed":0, "fan_index":0, "fan_name":"CPU" },
  { "fan_custom_max_speed":100, "fan_custom_min_speed":0, "fan_index":0, "fan_name":"GPU" } ]
```

This is **capability** (what a fan may be told to do), not live configuration
(what it is doing). The two are separate keys in the snapshot for that reason.

`SUPPORT_OPERATING_MODE` returns `["QUIET","DEFAULT","EXTREME","ECO"]` on this
model — four modes, and **no `TURBO`**.

## 6. Speed range and units

- Capability range: **0–100** per fan (confirmed read).
- Client UI slider: `min 0`, `max 100` (confirmed in the client template).
- Live value `100` while fans spin ~4900 RPM ⇒ the value is **not RPM**
  (confirmed by contradiction).

**Not established:** that the number maps linearly, or at all, to RPM. A 0–100
range does **not** establish an RPM mapping, and no evidence here shows what
physical speed a given value produces. Treat it as an opaque 0–100 setting until
a mapping is measured.

## 7. Client-side policy worth knowing

The vendor client's `CheckFanControl()` forces `Auto` when switching to `QUIET`
or `ECO`, and `Max` for the Turbo button; otherwise it re-sends the active
profile's fan object on mode change.

This is **client policy**, not a firmware guarantee. It is *not* evidence that
the firmware enforces a thermal floor.

## 8. Live state vs cached state

The getter is stable across repeated reads, is subscribed to by the client
(push updates), and the service exposes `PSSocket::Get_Fan_Mode`.

**Hypothesis (strongly supported):** the getter returns the service's current
model of fan state. Whether that model mirrors firmware exactly — or is simply
the last value written while in `Auto` — **cannot be distinguished without a
write**, because the two are identical while nothing changes.

## 9. Thermal safety and lifecycle

| Question | Finding | Status |
|---|---|---|
| Firmware thermal floor in Custom? | No supporting evidence found; `AcerAgentService.exe` contains no thermal/watchdog/fallback strings | **Unknown** |
| Custom survives a mode change? | Client re-sends the profile's fan object on mode change, so likely overwritten | strongly supported (client behaviour) |
| Switching to QUIET/ECO restores Auto? | Yes — client forces `br.Auto` | confirmed (client code) |
| Suspend/resume? | Client reconnects; no evidence it re-applies fan state | **Unknown** |
| Fallback if the service exits? | No evidence either way | **Unknown** |

A parser clamp to 1–100 in this repository protects *our* payloads; it says
nothing about whether the hardware can be stopped at zero by another writer.

## 10. What the hardening changed

The application previously kept the write boundary by convention. It is now
type-level:

- `ReadCommand` has exactly two variants (`Initialization = 0`,
  `GetUpdatedData = 20`). There is no variant, constructor, or `From<u32>` that
  can produce command id 100.
- `request()` accepts only `ReadCommand`, so a new caller cannot pass a write id.
- The raw-frame API was removed. `FanPlan` is a data structure with no transport
  representation; `fan-plan` prints it and cannot hand it to a socket.
- `SET_DEVICE_DATA` remains documented in prose here and in `docs/PROTOCOL.md`,
  deliberately separated from executable code.

## 11. Snapshot contents

`nitrolite fan-state [--json]` reports, in one atomic assembly:

- `captured_at_unix_ms`
- `agent_version`
- `modes.agent` and `modes.acpi` — both exposed separately, so a disagreement is
  visible rather than resolved behind the user's back
- `power.adaptor_status` and `power.on_ac` (bitfield: bits 0/1 = AC, 2/3 = DC,
  matching the vendor's `ou()`/`sz()` helpers)
- `fan_capability` — per-fan limits, `null` when a limit is unknown
- `fan_control` — live configuration, with **every field optional**
- `telemetry` — one `GET_MONITOR_DATA` sample feeding RPM *and* temperatures
  together, so they cannot disagree about when they were read

Unavailable readings are `null`, and that holds for fan-control fields too:

- a missing or malformed `mode` is `null` / `n/a` — **never** `Auto`;
- a missing or malformed `fan_custom_speed` is `null` — **never** `0`, because
  `0` is a real reading and would be indistinguishable from a stopped fan;
- a real but unsupported integer mode (e.g. `7`) is preserved and displayed as
  `Unknown (7)`, not coerced to a known mode;
- a malformed `fan_name` is `null` and is never matched against capability
  metadata, so it cannot inherit another fan's limits.

Parsing accepts an unsigned integer or a numeric string; floats, negatives,
booleans and arbitrary text all become `null` rather than being truncated.
No value is substituted or estimated.

## 12. Confirmed vs hypothesis (summary)

**Confirmed:** two services and ports; command ids; `FAN_MODE` enum; live
`FAN_CONTROL` returns Auto; `fan_custom_auto` 0/1 meaning; capability 0–100 range;
`ADAPTOR_STATUS` bitfield; supported operating modes list lacking Turbo.

**Strongly supported:** `fan_index` is not unique; getter reflects service state.

**Hypothesis:** Custom mode is accepted by the hardware; the 0–100 setting maps
to fan speed in some monotonic way; firmware enforces a floor.

**Unknown:** RPM mapping; thermal floor; suspend/resume; persistence after exit;
whether `fan_index` is validated on write.

## 13. Harness

```
nitrolite fan-state [--json]      # read-only snapshot (see §11)
nitrolite fan-plan --fan cpu=55   # prints a hypothetical plan; builds no frame
```

`src/agent.rs` contains no code path that transmits `SET_DEVICE_DATA`.
