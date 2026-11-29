//! Read-only client for **AcerAgentService** (`127.0.0.1:46933`).
//!
//! This is a *different* service from the one that reports fan RPM. The two are
//! easy to confuse, and the confusion is what produced the earlier
//! `{"result":"3"}` dead end:
//!
//! | Service                | Port  | Adapter in NitroSense | Serves                        |
//! |------------------------|-------|-----------------------|-------------------------------|
//! | AcerSysMonitorService  | 46753 | `SysMonitorAdaptor`   | `GET_MONITOR_DATA` (fan RPM)  |
//! | AcerAgentService       | 46933 | `PSSdkAdapter`        | device state: `FAN_CONTROL`…  |
//!
//! Same framing (`"ACER" + u32 LE command + UTF-8 JSON`), different command set.
//!
//! # Safety
//!
//! **This module never writes.** `SET_DEVICE_DATA` is modelled only so a payload
//! can be rendered for inspection; no function here transmits it. Fan control is
//! a hardware write and requires an explicit, verified recovery path first.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use serde::Deserialize;

pub const ADDRESS: &str = "127.0.0.1:46933";

const MAGIC: &[u8; 4] = b"ACER";

/// Command ids, from `PacketID` in the NitroSense client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Initialization = 0,
    GetUpdatedData = 20,
    SetDeviceData = 100,
}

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

/// One entry of `custom_fan_data`, as both sides send it.
#[derive(Debug, Clone, Deserialize, serde::Serialize, PartialEq)]
pub struct FanEntry {
    #[serde(default)]
    pub fan_custom_auto: u64,
    #[serde(default)]
    pub fan_custom_speed: u64,
    #[serde(default)]
    pub fan_index: u64,
    #[serde(default)]
    pub fan_name: String,
}

/// Current `FAN_CONTROL` device state.
#[derive(Debug, Clone, Deserialize, serde::Serialize)]
pub struct FanControl {
    #[serde(default)]
    pub mode: u64,
    #[serde(default)]
    pub custom_fan_data: Vec<FanEntry>,
}

impl FanControl {
    pub fn mode_name(&self) -> &'static str {
        FanMode::from_raw(self.mode)
            .map(FanMode::as_str)
            .unwrap_or("Unknown")
    }
}

#[derive(Deserialize)]
struct Envelope {
    data: Option<serde_json::Value>,
    result: Option<String>,
}

fn frame(command: Command, payload: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(command as u32).to_le_bytes());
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

/// One request/response exchange. Returns the `data` field of a successful reply.
///
/// Read-only by construction: callers can only pass the commands they are given,
/// and nothing in this module issues `SetDeviceData`.
fn request(command: Command, payload: &str) -> Option<serde_json::Value> {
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

/// `INITIALIZATION` → `{"Function":"VERSION"}`; returns the service version.
pub fn version() -> Option<String> {
    let data = request(Command::Initialization, r#"{"Function":"VERSION"}"#)?;
    data.as_str().map(|s| s.to_string())
}

/// Current fan control state, read-only.
pub fn fan_control() -> Option<FanControl> {
    let data = request(Command::GetUpdatedData, r#"{"Function":"FAN_CONTROL"}"#)?;
    serde_json::from_value(data).ok()
}

/// Operating mode as the *service* sees it (`{"mode":4}`), read-only.
pub fn operating_mode() -> Option<u64> {
    let data = request(Command::GetUpdatedData, r#"{"Function":"OPERATING_MODE"}"#)?;
    data.get("mode").and_then(|m| m.as_u64())
}

/// Render the `SET_DEVICE_DATA` payload for custom fan speeds **without sending it**.
///
/// This exists so the exact bytes can be reviewed before any experiment. It is
/// deliberately the only place a write payload is constructed, and it never
/// reaches a socket.
pub fn custom_fan_payload(speeds: &[(String, u64)], current: &FanControl) -> (Vec<u8>, String) {
    let fans: Vec<FanEntry> = current
        .custom_fan_data
        .iter()
        .map(|f| {
            let wanted = speeds
                .iter()
                .find(|(name, _)| f.fan_name.eq_ignore_ascii_case(name))
                .map(|(_, speed)| *speed);
            match wanted {
                Some(speed) => FanEntry {
                    // 0 = use the explicit speed, 1 = per-fan auto.
                    fan_custom_auto: 0,
                    fan_custom_speed: speed,
                    ..f.clone()
                },
                None => f.clone(),
            }
        })
        .collect();

    let value = serde_json::json!({
        "mode": FanMode::Custom.raw(),
        "custom_fan_data": fans,
    });
    let body = serde_json::json!({ "Function": "FAN_CONTROL", "Parameter": value }).to_string();
    (frame(Command::SetDeviceData, &body), body)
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
        assert_eq!(fc.mode, 0);
        assert_eq!(fc.mode_name(), "Auto");
        assert_eq!(fc.custom_fan_data.len(), 2);
        let cpu = fc
            .custom_fan_data
            .iter()
            .find(|f| f.fan_name == "CPU")
            .expect("CPU fan present");
        assert_eq!(cpu.fan_custom_auto, 1);
        assert_eq!(cpu.fan_custom_speed, 100);
        assert!(fc.custom_fan_data.iter().all(|f| f.fan_name != "SYS"));
    }

    #[test]
    fn payload_sets_custom_mode_and_clears_per_fan_auto_only_for_named_fans() {
        let current: FanControl = serde_json::from_str(FAN_CONTROL_CAPTURE).unwrap();
        let (bytes, body) = custom_fan_payload(&[("CPU".to_string(), 60)], &current);

        // Frame: magic + SET_DEVICE_DATA + JSON.
        assert_eq!(&bytes[..4], b"ACER");
        assert_eq!(
            u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            Command::SetDeviceData as u32
        );

        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["Function"], "FAN_CONTROL");
        assert_eq!(parsed["Parameter"]["mode"], 2);

        let fans = parsed["Parameter"]["custom_fan_data"].as_array().unwrap();
        let cpu = fans.iter().find(|f| f["fan_name"] == "CPU").unwrap();
        assert_eq!(
            cpu["fan_custom_auto"], 0,
            "explicit speed needs auto cleared"
        );
        assert_eq!(cpu["fan_custom_speed"], 60);

        // A fan that was not named keeps its previous configuration.
        let gpu = fans.iter().find(|f| f["fan_name"] == "GPU").unwrap();
        assert_eq!(gpu["fan_custom_auto"], 1);
        assert_eq!(gpu["fan_custom_speed"], 100);
    }

    #[test]
    fn detects_complete_json() {
        assert!(!json_complete(b"{\"a\":1"));
        assert!(json_complete(b"{\"a\":1}"));
    }
}
