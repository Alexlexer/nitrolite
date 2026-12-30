//! Read-only client for **AcerAgentService** (`127.0.0.1:46933`).
//!
//! This is a *different* service from the one that reports fan RPM. The two are
//! easy to confuse, and the confusion produced an earlier `{"result":"3"}`
//! dead end:
//!
//! | Service                | Port  | Adapter in NitroSense | Serves                        |
//! |------------------------|-------|-----------------------|-------------------------------|
//! | AcerSysMonitorService  | 46753 | `SysMonitorAdaptor`   | `GET_MONITOR_DATA` (fan RPM)  |
//! | AcerAgentService       | 46933 | `PSSdkAdapter`        | device state: `FAN_CONTROL`…  |
//!
//! Same framing (`"ACER" + u32 LE command + UTF-8 JSON`), different command set.
//!
//! # Write safety
//!
//! This module can only express read commands. [`ReadCommand`] has no variant for
//! `SET_DEVICE_DATA` (id 100), [`request`] accepts nothing else, and no function
//! here builds or returns a transport frame for a write. That is a type-level
//! guarantee rather than a convention: adding a caller cannot accidentally
//! produce a write, because there is no value of the type that means "write".
//!
//! [`SET_DEVICE_DATA` documentation][crate::agent] for the write protocol lives in
//! prose only — see `docs/SILENT-GAMING-AUDIT.md`. Fan control requires an
//! authorized, verified recovery path that the application does not yet have.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use serde::de::Deserializer;
use serde::{Deserialize, Serialize};

pub const ADDRESS: &str = "127.0.0.1:46933";

const MAGIC: &[u8; 4] = b"ACER";

/// Command ids this module is allowed to send. **Read-only by construction.**
///
/// There is deliberately no `SetDeviceData = 100` variant: the write command is
/// not representable, so no caller can request one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadCommand {
    Initialization = 0,
    GetUpdatedData = 20,
}

impl ReadCommand {
    /// Every command this module can transmit. Test-only: it exists so the
    /// invariant can be asserted rather than assumed.
    #[cfg(test)]
    pub const ALL: [ReadCommand; 2] = [ReadCommand::Initialization, ReadCommand::GetUpdatedData];

    pub fn id(self) -> u32 {
        self as u32
    }
}

/// The write command id. Kept as a constant so tests can prove it is *not*
/// constructible as a [`ReadCommand`]; nothing routes it to the socket.
#[cfg(test)]
pub const FORBIDDEN_WRITE_COMMAND: u32 = 100;

/// Fan control modes (`FAN_MODE` in the client).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FanMode {
    Auto,
    Max,
    Custom,
}

impl FanMode {
    pub fn from_raw(value: u64) -> Option<Self> {
        match value {
            0 => Some(FanMode::Auto),
            1 => Some(FanMode::Max),
            2 => Some(FanMode::Custom),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            FanMode::Auto => "Auto",
            FanMode::Max => "Max",
            FanMode::Custom => "Custom",
        }
    }

    pub fn raw(self) -> u64 {
        match self {
            FanMode::Auto => 0,
            FanMode::Max => 1,
            FanMode::Custom => 2,
        }
    }
}

/// JSON values that may carry an unsigned integer.
///
/// Accepted: an unsigned integer, or a string that parses as one. Everything
/// else — floats, negatives, booleans, objects, arbitrary text — is rejected so
/// the field becomes `None` rather than a fabricated number.
#[derive(Deserialize)]
#[serde(untagged)]
enum LooseNum {
    Int(u64),
    Text(String),
}

impl LooseNum {
    fn into_u64(self) -> Option<u64> {
        match self {
            LooseNum::Int(n) => Some(n),
            LooseNum::Text(s) => s.trim().parse().ok(),
        }
    }
}

fn de_opt_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    // Tolerant on purpose: a malformed field must degrade to "unknown", never
    // abort the whole snapshot or invent a value.
    Ok(Option::<LooseNum>::deserialize(deserializer)
        .ok()
        .flatten()
        .and_then(LooseNum::into_u64))
}

/// Strings only. A numeric or boolean value is **not** a fan name, so it becomes
/// `None` instead of a fabricated identifier like `"42"`.
fn de_opt_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(
        match Option::<serde_json::Value>::deserialize(deserializer) {
            Ok(Some(serde_json::Value::String(s))) => Some(s),
            _ => None,
        },
    )
}

/// One entry of the live `custom_fan_data` array.
///
/// Every field is optional: absence is reported as absence, never as `Auto`,
/// `0`, or a fabricated name. `fan_custom_speed: 0` is a *valid* reading and
/// stays `Some(0)`.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct FanEntry {
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub fan_custom_auto: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub fan_custom_speed: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub fan_index: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub fan_name: Option<String>,
}

/// Current `FAN_CONTROL` device state — **live configuration**, not capability.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct FanControl {
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub mode: Option<u64>,
    #[serde(default)]
    pub custom_fan_data: Vec<FanEntry>,
}

impl FanControl {
    /// Compact label: `n/a` when unavailable, `Unknown` for a real but
    /// unsupported integer. Never guesses `Auto` from missing data.
    pub fn mode_name(&self) -> &'static str {
        match self.mode {
            None => "n/a",
            Some(raw) => FanMode::from_raw(raw)
                .map(FanMode::as_str)
                .unwrap_or("Unknown"),
        }
    }

    /// Human label with the raw value: `Auto (0)` / `Unknown (7)` / `n/a`.
    pub fn mode_label(&self) -> String {
        match self.mode {
            None => "n/a".to_string(),
            Some(raw) => format!("{} ({raw})", self.mode_name()),
        }
    }
}

/// Per-fan **capability** metadata from `SUPPORT_FAN_CONTROL`.
///
/// Distinct from [`FanControl`]: this says what a fan is *allowed* to do, not
/// what it is doing. Missing limits stay `None` — no defaults are invented.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct FanCapability {
    #[serde(default, deserialize_with = "de_opt_string")]
    pub fan_name: Option<String>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub fan_index: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub fan_custom_min_speed: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub fan_custom_max_speed: Option<u64>,
}

impl FanCapability {
    /// Look up a fan's capability by **name** — `fan_index` is not unique on this
    /// model (CPU and GPU both report 0). An entry whose name failed to parse is
    /// never matched.
    pub fn find<'a>(fans: &'a [FanCapability], name: &str) -> Option<&'a FanCapability> {
        fans.iter().find(|f| {
            f.fan_name
                .as_deref()
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
        })
    }
}

/// A *proposed* fan configuration, for display only.
///
/// Deliberately contains no transport bytes: a plan cannot be handed to the
/// socket layer, because the socket layer does not accept it.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct FanPlan {
    pub mode: u64,
    pub custom_fan_data: Vec<PlannedFan>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PlannedFan {
    pub fan_name: Option<String>,
    pub fan_index: Option<u64>,
    pub fan_custom_auto: Option<u64>,
    pub fan_custom_speed: Option<u64>,
}

impl FanPlan {
    /// Build a hypothetical plan. Named fans get an explicit speed
    /// (`fan_custom_auto = 0`); unnamed or unnamed-but-malformed fans keep their
    /// current setting untouched.
    pub fn from_speeds(speeds: &[(String, u64)], current: &FanControl) -> Self {
        let fans = current
            .custom_fan_data
            .iter()
            .map(|f| {
                let wanted = f.fan_name.as_deref().and_then(|name| {
                    speeds
                        .iter()
                        .find(|(wanted, _)| name.eq_ignore_ascii_case(wanted))
                        .map(|(_, speed)| *speed)
                });
                match wanted {
                    Some(speed) => PlannedFan {
                        fan_name: f.fan_name.clone(),
                        fan_index: f.fan_index,
                        // Vendor constant: 0 = custom (explicit), 1 = auto.
                        fan_custom_auto: Some(0),
                        fan_custom_speed: Some(speed),
                    },
                    None => PlannedFan {
                        fan_name: f.fan_name.clone(),
                        fan_index: f.fan_index,
                        fan_custom_auto: f.fan_custom_auto,
                        fan_custom_speed: f.fan_custom_speed,
                    },
                }
            })
            .collect();

        FanPlan {
            mode: FanMode::Custom.raw(),
            custom_fan_data: fans,
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".into())
    }
}

#[derive(Deserialize)]
struct Envelope {
    data: Option<serde_json::Value>,
    result: Option<String>,
}

fn frame(command: ReadCommand, payload: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&command.id().to_le_bytes());
    out.extend_from_slice(payload.as_bytes());
    out
}

fn json_complete(bytes: &[u8]) -> bool {
    let mut depth = 0i32;
    let mut started = false;
    for &b in bytes {
        match b {
            b'{' => {
                depth += 1;
                started = true;
            }
            b'}' => depth -= 1,
            _ => {}
        }
        if started && depth == 0 {
            return true;
        }
    }
    false
}

/// One request/response exchange. Accepts only [`ReadCommand`].
fn request(command: ReadCommand, payload: &str) -> Option<serde_json::Value> {
    let address: SocketAddr = ADDRESS.parse().ok()?;
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_millis(1000)).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_millis(2000)))
        .ok()?;

    stream.write_all(&frame(command, payload)).ok()?;

    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if json_complete(&buf) {
                    break;
                }
            }
            Err(_) => break,
        }
    }

    let text = String::from_utf8_lossy(&buf);
    let envelope: Envelope = serde_json::from_str(&text).ok()?;
    // "0" is success. Anything else is a rejection, not a value.
    if envelope.result.as_deref() != Some("0") {
        return None;
    }
    envelope.data
}

/// `INITIALIZATION` → `{"Function":"VERSION"}`.
pub fn version() -> Option<String> {
    let data = request(ReadCommand::Initialization, r#"{"Function":"VERSION"}"#)?;
    data.as_str().map(str::to_string)
}

/// Per-fan capability metadata (min/max speeds, names, indices).
pub fn fan_capabilities() -> Option<Vec<FanCapability>> {
    let data = request(
        ReadCommand::Initialization,
        r#"{"Function":"SUPPORT_FAN_CONTROL"}"#,
    )?;
    serde_json::from_value(data).ok()
}

/// Live fan configuration.
pub fn fan_control() -> Option<FanControl> {
    let data = request(ReadCommand::GetUpdatedData, r#"{"Function":"FAN_CONTROL"}"#)?;
    serde_json::from_value(data).ok()
}

/// Operating mode as the *service* reports it (`{"mode":4}`).
pub fn operating_mode() -> Option<u64> {
    let data = request(
        ReadCommand::GetUpdatedData,
        r#"{"Function":"OPERATING_MODE"}"#,
    )?;
    data.get("mode").and_then(|m| m.as_u64())
}

/// Power-source bitfield (`ADAPTOR_STATUS`). See [`is_on_ac`].
pub fn adaptor_status() -> Option<u64> {
    let data = request(
        ReadCommand::GetUpdatedData,
        r#"{"Function":"ADAPTOR_STATUS"}"#,
    )?;
    data.get("status").and_then(|v| v.as_u64())
}

/// Decode the adaptor bitfield.
///
/// The vendor client uses `0 != (1 & s) || 0 != (2 & s)` for AC and
/// `0 != (4 & s) || 0 != (8 & s)` for DC, so the value is a bitfield rather
/// than a boolean.
pub fn is_on_ac(status: u64) -> bool {
    (status & 1) != 0 || (status & 2) != 0
}

/// Poll `FAN_CONTROL` on a background thread and publish the latest snapshot.
///
/// The agent answers in ~700 ms, so a synchronous read would stall a render
/// loop. Callers read the mutex instead, which is effectively free.
pub fn shared(interval: Duration) -> std::sync::Arc<std::sync::Mutex<Option<FanControl>>> {
    let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let writer = std::sync::Arc::clone(&slot);

    std::thread::spawn(move || loop {
        if let Some(snapshot) = fan_control() {
            if let Ok(mut guard) = writer.lock() {
                *guard = Some(snapshot);
            }
        }
        std::thread::sleep(interval);
    });

    slot
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Captured from AcerAgentService 1.2.2108.1 on an ANV15-51.
    const FAN_CONTROL_CAPTURE: &str = r#"{
        "custom_fan_data" : [
            { "fan_custom_auto" : 1, "fan_custom_speed" : 100, "fan_index" : 0, "fan_name" : "CPU" },
            { "fan_custom_auto" : 1, "fan_custom_speed" : 100, "fan_index" : 0, "fan_name" : "GPU" }
        ],
        "mode" : 0
    }"#;

    const CAPABILITY_CAPTURE: &str = r#"[
        { "fan_custom_max_speed" : 100, "fan_custom_min_speed" : 0, "fan_index" : 0, "fan_name" : "CPU" },
        { "fan_custom_max_speed" : 100, "fan_custom_min_speed" : 0, "fan_index" : 0, "fan_name" : "GPU" }
    ]"#;

    #[test]
    fn read_commands_are_getters_only() {
        let ids: Vec<u32> = ReadCommand::ALL.iter().map(|c| c.id()).collect();
        assert_eq!(ids, vec![0, 20]);
        assert!(
            ReadCommand::ALL
                .iter()
                .all(|c| c.id() != FORBIDDEN_WRITE_COMMAND),
            "the write command must not be representable as a ReadCommand"
        );
    }

    #[test]
    fn write_command_id_is_not_reachable() {
        // 100 is documented, never constructible: there is no `from_id`, and the
        // enum has no such variant. This asserts the constant stays distinct.
        assert_eq!(FORBIDDEN_WRITE_COMMAND, 100);
        assert!(!ReadCommand::ALL
            .iter()
            .any(|c| c.id() == FORBIDDEN_WRITE_COMMAND));
    }

    #[test]
    fn fan_mode_mapping_matches_the_client_enum() {
        assert_eq!(FanMode::from_raw(0), Some(FanMode::Auto));
        assert_eq!(FanMode::from_raw(1), Some(FanMode::Max));
        assert_eq!(FanMode::from_raw(2), Some(FanMode::Custom));
        assert_eq!(FanMode::from_raw(7), None);
        assert_eq!(FanMode::Custom.raw(), 2);
    }

    #[test]
    fn parses_a_real_fan_control_reply() {
        let fc: FanControl = serde_json::from_str(FAN_CONTROL_CAPTURE).unwrap();
        assert_eq!(fc.mode, Some(0));
        assert_eq!(fc.mode_name(), "Auto");
        assert_eq!(fc.custom_fan_data.len(), 2);
        let cpu = fc
            .custom_fan_data
            .iter()
            .find(|f| f.fan_name.as_deref() == Some("CPU"))
            .expect("CPU fan present");
        assert_eq!(cpu.fan_custom_auto, Some(1));
        assert_eq!(cpu.fan_index, Some(0));
    }

    #[test]
    fn parses_capability_metadata() {
        let caps: Vec<FanCapability> = serde_json::from_str(CAPABILITY_CAPTURE).unwrap();
        assert_eq!(caps.len(), 2);
        let cpu = FanCapability::find(&caps, "CPU").unwrap();
        assert_eq!(cpu.fan_custom_min_speed, Some(0));
        assert_eq!(cpu.fan_custom_max_speed, Some(100));
        assert_eq!(cpu.fan_index, Some(0));
    }

    #[test]
    fn capability_accepts_string_numbers_and_bad_values() {
        // The client applies parseInt to these fields, so strings are expected.
        let json = r#"[{ "fan_name":"CPU", "fan_index":"0",
                          "fan_custom_min_speed":"30", "fan_custom_max_speed":"not a number" }]"#;
        let caps: Vec<FanCapability> = serde_json::from_str(json).unwrap();
        assert_eq!(caps[0].fan_index, Some(0));
        assert_eq!(caps[0].fan_custom_min_speed, Some(30));
        assert_eq!(
            caps[0].fan_custom_max_speed, None,
            "unparseable limit must stay unknown, not become 0"
        );
    }

    #[test]
    fn missing_capability_limits_are_not_defaulted() {
        let json = r#"[{ "fan_name":"GPU", "fan_index":0 }]"#;
        let caps: Vec<FanCapability> = serde_json::from_str(json).unwrap();
        assert_eq!(caps[0].fan_custom_min_speed, None);
        assert_eq!(caps[0].fan_custom_max_speed, None);
    }

    #[test]
    fn duplicate_fan_indices_are_distinguished_by_name() {
        // Both fans report index 0 on this model.
        let caps: Vec<FanCapability> = serde_json::from_str(CAPABILITY_CAPTURE).unwrap();
        assert_eq!(caps[0].fan_index, caps[1].fan_index);
        assert!(FanCapability::find(&caps, "CPU").is_some());
        assert!(FanCapability::find(&caps, "GPU").is_some());
        assert!(FanCapability::find(&caps, "SYS").is_none());
    }

    #[test]
    fn malformed_capability_response_does_not_panic() {
        let bad = r#"[{ "fan_name": 42, "fan_index": null },
                       { "unexpected": true }]"#;
        let caps: Vec<FanCapability> = serde_json::from_str(bad).unwrap();
        assert_eq!(caps.len(), 2);
        assert!(caps[1].fan_custom_max_speed.is_none());
    }

    #[test]
    fn malformed_fan_control_is_tolerated() {
        let json = r#"{ "mode": "0", "custom_fan_data": [ { "fan_name": "CPU" } ] }"#;
        let fc: FanControl = serde_json::from_str(json).unwrap();
        assert_eq!(fc.mode, Some(0));
        assert_eq!(fc.custom_fan_data[0].fan_custom_speed, None);
        assert_eq!(fc.custom_fan_data[0].fan_index, None);
    }

    #[test]
    fn rejects_non_success_results() {
        let envelope: Envelope = serde_json::from_str(r#"{"result":"3"}"#).unwrap();
        assert_eq!(envelope.result.as_deref(), Some("3"));
        assert!(envelope.data.is_none());
    }

    #[test]
    fn plan_sets_custom_mode_and_clears_auto_only_for_named_fans() {
        let current: FanControl = serde_json::from_str(FAN_CONTROL_CAPTURE).unwrap();
        let plan = FanPlan::from_speeds(&[("CPU".to_string(), 60)], &current);

        assert_eq!(plan.mode, 2);
        let cpu = plan
            .custom_fan_data
            .iter()
            .find(|f| f.fan_name.as_deref() == Some("CPU"))
            .unwrap();
        assert_eq!(
            cpu.fan_custom_auto,
            Some(0),
            "explicit speed needs auto cleared"
        );
        assert_eq!(cpu.fan_custom_speed, Some(60));

        let gpu = plan
            .custom_fan_data
            .iter()
            .find(|f| f.fan_name.as_deref() == Some("GPU"))
            .unwrap();
        assert_eq!(
            gpu.fan_custom_auto,
            Some(1),
            "unnamed fan keeps its setting"
        );
        assert_eq!(gpu.fan_custom_speed, Some(100));
    }

    #[test]
    fn plan_serializes_without_transport_artifacts() {
        let current: FanControl = serde_json::from_str(FAN_CONTROL_CAPTURE).unwrap();
        let plan = FanPlan::from_speeds(&[("CPU".to_string(), 55)], &current);
        let json = plan.to_json();

        // A plan is data, not a frame: no magic bytes, no command id.
        assert!(!json.contains("ACER"));
        assert!(!json.contains("\"Function\""));
        assert!(json.contains("\"mode\": 2"));
        assert!(json.contains("\"fan_custom_speed\": 55"));
    }

    #[test]
    fn adaptor_status_bitfield_decoding() {
        // Vendor client: AC if bit 0 or 1 is set.
        assert!(is_on_ac(1));
        assert!(is_on_ac(2));
        assert!(is_on_ac(3));
        assert!(!is_on_ac(0));
        assert!(!is_on_ac(4), "bit 2 is DC, not AC");
        assert!(!is_on_ac(8));
    }

    #[test]
    fn detects_complete_json() {
        assert!(!json_complete(b"{\"a\":1"));
        assert!(json_complete(b"{\"a\":1}"));
    }
    #[derive(Deserialize)]
    struct OneNum {
        #[serde(default, deserialize_with = "de_opt_u64")]
        v: Option<u64>,
    }

    fn parse_num(json: &str) -> Option<u64> {
        serde_json::from_str::<OneNum>(json).unwrap().v
    }

    #[test]
    fn optional_number_policy_is_explicit() {
        // The full policy table, asserted in one place so drift is visible.
        assert_eq!(parse_num(r#"{"v":4}"#), Some(4));
        assert_eq!(parse_num(r#"{"v":"4"}"#), Some(4));
        assert_eq!(parse_num(r#"{}"#), None, "missing must stay None");
        assert_eq!(parse_num(r#"{"v":null}"#), None, "null must stay None");
        assert_eq!(parse_num(r#"{"v":"abc"}"#), None);
        assert_eq!(parse_num(r#"{"v":-1}"#), None, "negative is not a speed");
        assert_eq!(parse_num(r#"{"v":4.5}"#), None, "floats are not truncated");
        assert_eq!(parse_num(r#"{"v":true}"#), None);
    }

    #[test]
    fn missing_mode_is_unavailable_not_auto() {
        let fc: FanControl = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(fc.mode, None);
        assert_eq!(fc.mode_name(), "n/a");
        assert_eq!(fc.mode_label(), "n/a");

        let fc: FanControl = serde_json::from_str(r#"{"mode":null}"#).unwrap();
        assert_eq!(fc.mode, None);

        let fc: FanControl = serde_json::from_str(r#"{"mode":"abc"}"#).unwrap();
        assert_eq!(fc.mode, None, "garbage must not become Auto");
    }

    #[test]
    fn unsupported_mode_is_unknown_not_auto() {
        let fc: FanControl = serde_json::from_str(r#"{"mode":7}"#).unwrap();
        assert_eq!(fc.mode, Some(7), "a real integer is preserved");
        assert_eq!(fc.mode_name(), "Unknown");
        assert_eq!(fc.mode_label(), "Unknown (7)");
    }

    #[test]
    fn missing_speed_is_unavailable_but_zero_is_a_real_reading() {
        let fc: FanControl = serde_json::from_str(r#"{"custom_fan_data":[{}]}"#).unwrap();
        assert_eq!(fc.custom_fan_data[0].fan_custom_speed, None);
        assert_eq!(fc.custom_fan_data[0].fan_custom_auto, None);

        let fc: FanControl =
            serde_json::from_str(r#"{"custom_fan_data":[{"fan_custom_speed":0}]}"#).unwrap();
        assert_eq!(fc.custom_fan_data[0].fan_custom_speed, Some(0));
    }

    #[test]
    fn numeric_fan_name_is_not_fabricated_into_an_identifier() {
        let caps: Vec<FanCapability> =
            serde_json::from_str(r#"[{ "fan_name": 42, "fan_index": 0 }]"#).unwrap();
        assert_eq!(caps[0].fan_name, None);
        // And it must not match anything.
        assert!(FanCapability::find(&caps, "42").is_none());
        assert!(FanCapability::find(&caps, "CPU").is_none());
    }

    #[test]
    fn valid_fan_name_still_matches_case_insensitively() {
        let caps: Vec<FanCapability> =
            serde_json::from_str(r#"[{ "fan_name": "cpu", "fan_index": 0 }]"#).unwrap();
        assert!(FanCapability::find(&caps, "CPU").is_some());
    }
}
