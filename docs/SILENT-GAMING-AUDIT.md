# Silent Gaming — protocol audit

Static analysis of `AcerAgentService`, `AcerSysMonitorService` and the NitroSense
client (`app.asar`), plus read-only protocol probes. **No fan write has been
performed.** Everything below is either quoted from a binary/script or observed
from a read-only request; the two are labelled separately.

## Verdict for ANV15-51

**`FAN_CONTROL` exists and is readable on this model, and it reports a `Custom`
mode.** Whether the *write* is accepted is still unproven — that requires the
bounded experiment in §9, which has not been run.

The earlier `{"result":"3"}` dead end was **not** a capability refusal. It was a
wrong-service error: `FAN_CONTROL` is served by `AcerAgentService` on **46933**,
not by the fan-RPM service on 46753.

## 1. Two services, one framing

| Service | Port | Adapter in NitroSense | Serves |
|---|---|---|---|
| `AcerSysMonitorService` | 46753 | `SysMonitorAdaptor` | `GET_MONITOR_DATA` — fan RPM, temperatures, usage |
| `AcerAgentService` | 46933 | `PSSdkAdapter` | device state: `FAN_CONTROL`, `OPERATING_MODE`, … |
| `AcerSysMonitorService` | 46760 | (legacy WebSocket listener, `::`) | unused by the client |

Evidence: client `connectToService()` bodies —

```js
// SysMonitorAdaptor
const r = e ? 11111 : 46753;            // → AcerSysMonitorService
// PSSdkAdapter
const r = e ? 11111 : 46933;            // → AcerAgentService
```

Both use the same framing:

```
"ACER"            4 bytes ASCII
uint32 LE         command id
UTF-8 JSON        payload
```

Replies are JSON objects `{"data": …, "request": "<name>", "result": "<code>"}`
where `"0"` is success.

## 2. Command ids

From `PacketID` in the client, confirmed present in `AcerAgentService.exe`:

| Id | Command |
|---|---|
| 0 | `INITIALIZATION` |
| 20 | `GET_UPDATED_DATA` |
| 30 | `GET_CONNECTED_DEVICE` |
| 100 | `SET_DEVICE_DATA` |

`AcerSysMonitorService` additionally serves `GET_MONITOR_DATA` (10).

## 3. Lifecycle

**INITIALIZATION** — `{"Function":"VERSION"}`. Both services answer:

```json
{ "data": "1.2.2108.1", "request": "VERSION", "result": "0" }   // agent :46933
{ "data": "1.0.1019.0", "request": "VERSION", "result": "0" }   // monitor :46753
```

A session is not required for `GET_MONITOR_DATA`, and the agent answered
`GET_UPDATED_DATA` both with and without a preceding `INITIALIZATION` on the same
socket. The handshake is therefore informational, not a gate.

**GET_UPDATED_DATA** — `{"Function":"<DEVICE>"}`. Returns that device's current
value in `data`.

**GET_CONNECTED_DEVICE** — `{}`. On this machine returns
`{"data": null, "result": "1"}`. `result` `1` is a *success-ish* code distinct
from `0`; the client treats non-`0` as "no value". This is the list of externally
connected devices (lighting peripherals), not internal devices like fans.

**SET_DEVICE_DATA** — `{"Function":"<DEVICE>","Parameter":<value>}`. For
`FAN_CONTROL` the client passes the value through untouched (`__packReq` returns
`t` unchanged for this device), so the wire payload is literally the fan-control
object.

## 4. Why `result: 3` appeared

Probing **46753** with device commands returned `3` for every function, including
ones that certainly exist (`AC_STATUS`, `BATTERY_BOOST`). That uniformity was the
tell: a capability refusal would not hit every device identically. The same
requests against **46933** succeed.

`3` is therefore best read as *"this command is not handled by this service"*.

## 5. FAN_CONTROL semantics

**Modes** (`FAN_MODE`, from the client enum):

| Value | Name |
|---|---|
| 0 | `Auto` |
| 1 | `Max` |
| 2 | `Custom` |

**Payload**, captured read-only from this machine:

```json
{ "mode": 0,
  "custom_fan_data": [
    { "fan_custom_auto": 1, "fan_custom_speed": 100, "fan_index": 0, "fan_name": "CPU" },
    { "fan_custom_auto": 1, "fan_custom_speed": 100, "fan_index": 0, "fan_name": "GPU" } ] }
```

Field semantics — **confirmed** by client construction sites, **hypothesis** where
marked:

| Field | Meaning | Status |
|---|---|---|
| `mode` | `FAN_MODE` above | confirmed |
| `fan_name` | `"CPU"` / `"GPU"` / `"GPU2"` — the client's own `FanName` enum | confirmed |
| `fan_custom_speed` | target speed, **0–100** (client defaults use 30) | confirmed scale, units unproven |
| `fan_custom_auto` | `1` = this fan follows firmware; `0` = use `fan_custom_speed` | hypothesis |
| `fan_index` | fan position within its device | ambiguous — see below |

**`fan_index` ambiguity:** the live device reports `GPU` with `fan_index: 0`,
while the client's built-in default scenario lists `CPU` 0, `GPU` 0 and `GPU2` 1.
So `fan_index` is *not* a unique global fan id, and code must key on `fan_name`.

**Per-fan limits exist:** `AcerAgentService.exe` contains the strings
`fan_custom_min_speed` and `fan_custom_max_speed`, so the service holds a safe
range per fan. Our read of the current state did **not** include those fields —
they are probably returned when the device is in `Custom` mode, or through a
request shape we have not found. **This must be resolved before choosing a
speed**, otherwise a "60%" could mean something other than 60% of anything
meaningful.

**Write path** (client): `Co.setData(value)` → `pssdk.setDeviceData("FAN_CONTROL", value)`.

## 6. Capability declaration

`AcerAgentService.exe` contains `SUPPORT_FAN_CONTROL`, but
`GET_UPDATED_DATA {"Function":"SUPPORT_FAN_CONTROL"}` returns `3`, as do the other
`SUPPORT_*` names. Those strings most likely belong to the `INITIALIZATION`
support blob, whose non-`VERSION` request shape we have not recovered.

The capability verdict therefore rests on the **device itself answering**: the
agent returns a well-formed `FAN_CONTROL` object with per-fan entries and a mode
field. That is stronger evidence than a flag string.

Also checked and dismissed: `ANV15_51` appears in a model list gated by
`cte()`, which resolves to `Is2025Prezone` — a **UI naming** flag, not a hardware
capability.

## 7. What is confirmed vs hypothesis

**Confirmed by source/binary**
- Two services, ports 46753 and 46933, shared framing.
- Command ids 0/20/30/100 and `GET_MONITOR_DATA` 10.
- `FAN_MODE` = Auto 0 / Max 1 / Custom 2.
- `FAN_CONTROL` payload shape and field names; `packReq` pass-through.
- Client sends the whole object on write; nothing else is involved.

**Confirmed by read-only hardware probe**
- Agent version `1.2.2108.1`; monitor version `1.0.1019.0`.
- `FAN_CONTROL` returns `mode 0`, two fans, `fan_custom_auto 1`, speed 100.
- `OPERATING_MODE` returns `mode 4` (Performance), matching ACPI mode 4.
- Device commands on 46753 fail with `3`; identical requests on 46933 succeed.

**Hypothesis — requires the bounded experiment**
- `Custom` mode is accepted on ANV15-51.
- `fan_custom_auto = 0` + `fan_custom_speed = N` actually sets RPM.
- Speed units are percent of the fan's range, and the service clamps.
- Firmware still enforces a thermal minimum while in `Custom`.
- Restoring `mode 0` returns control to firmware without a reboot.

**Unknown / blocking**
- `fan_custom_min_speed` / `fan_custom_max_speed` values on this model.
- Whether `Custom` survives a suspend/resume or a service restart.
- Whether Acer services overwrite `Custom` when the operating mode changes.

## 8. Risk assessment

Writing `FAN_CONTROL` is a *firmware-adjacent* action but not an EC poke: it goes
through the vendor's own service, which owns the safe ranges. The realistic
failure modes are (a) the write is ignored, (b) fan speeds drop below the
firmware comfort envelope as temperatures rise, (c) the machine stays in `Custom`
with a bad table after the tool exits.

(b) is the serious one, and it is why any future controller needs a watchdog that
restores `Auto` on exit, panic, or lost telemetry — not just a try/finally.

## 9. Safe experiment (not yet run — needs explicit authorization)

1. `fan-state --json > baseline.json` — captures mode, fan config, RPM, temps.
2. Read `FAN_CONTROL`, keep the exact object for restore.
3. Write `Custom` with **one** fan at a conservative speed above the observed
   floor (e.g. CPU 60%, GPU left on `auto`), nothing else changed.
4. Poll RPM + temperatures once per second for 60 s; abort and restore if CPU
   exceeds a hard ceiling (e.g. 92 °C) or RPM does not move.
5. Restore the original object verbatim; verify RPM returns within ±5%.
6. Record: payload, replies, RPM trajectory, temperatures, restore result.

The restore payload is the **original** `FAN_CONTROL` object with `mode` set back
to `0` — not a fabricated one.

## 10. Harness (implemented, read-only)

```
nitrolite fan-state          # mode, per-fan config, RPM, temps — no writes
nitrolite fan-state --json   # same, machine-readable (snapshot for recovery)
nitrolite fan-plan --fan cpu=60 --fan gpu=55
                             # renders the exact SET_DEVICE_DATA frame, sends nothing
```

`src/agent.rs` contains **no** code path that transmits `SET_DEVICE_DATA`; the
payload builder exists only so bytes can be reviewed. Speeds are clamped to
1–100 at parse time so a fan can never be commanded to stop.
