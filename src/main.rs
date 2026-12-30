mod acer;
mod agent;
mod calib;
mod elevate;
mod monitor;
mod nvml;
mod power;
mod sysinfo;
mod tray;
mod tui;

use acer::{AcerWmi, DEFAULT_INSTANCE};
use calib::{CalibOpts, DEFAULT_SELECTORS};

const GETTERS: [&str; 5] = [
    "GetGamingProfile",
    "GetGamingFanBehavior",
    "GetGamingFanSpeed",
    "GetGamingSysInfo",
    "GetGamingProfileSetting",
];

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str).unwrap_or("status");
    let instance =
        std::env::var("NITROLITE_INSTANCE").unwrap_or_else(|_| DEFAULT_INSTANCE.to_string());

    if matches!(cmd, "help" | "--help" | "-h") {
        print_help();
        return;
    }
    if cmd == "autostart" {
        if let Err(e) = run_autostart(&args) {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        return;
    }

    // Interactive commands need admin (the ACPI instance is admin-only).
    // Relaunch elevated rather than making the user find an admin terminal.
    let interactive = match cmd {
        "tray" => true,
        "tui" => !args.iter().any(|a| a == "--once"),
        _ => false,
    };
    if interactive && !elevate::is_elevated() {
        match elevate::relaunch_elevated() {
            Ok(_) => {
                println!("elevation required - launched in a new elevated window");
                return;
            }
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
    }

    // `analyze` works on a file and needs no hardware access.
    if cmd == "analyze" {
        let path = match args.get(1) {
            Some(p) => p,
            None => {
                eprintln!("usage: nitrolite analyze <capture.jsonl>");
                std::process::exit(2);
            }
        };
        if let Err(e) = calib::analyze(path) {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        return;
    }

    // Read-only inspection of AcerAgentService device state (fan control).
    // No elevation and, by construction, no writes: see src/agent.rs.
    if cmd == "fan-state" {
        let as_json = args.iter().any(|a| a == "--json");

        // One telemetry sample feeds every reading in this snapshot, so RPM and
        // temperatures cannot come from different moments.
        let monitor_result = crate::monitor::read_diagnostic();
        let monitor_error = monitor_result.as_ref().err().cloned();
        let monitor = monitor_result.ok();

        let fan_control = agent::fan_control();
        let capabilities = agent::fan_capabilities();
        let agent_mode = agent::operating_mode();
        let adaptor = agent::adaptor_status();

        // The ACPI word needs elevation; when unavailable it stays null rather
        // than being guessed from the agent's view.
        let acpi_mode = AcerWmi::connect(&instance)
            .ok()
            .and_then(|w| w.get("GetGamingMiscSetting", ACPI_MODE_SELECTOR).ok())
            .map(|raw| (raw >> 8) & 0xFF);

        let mut snapshot = build_snapshot(SnapshotInputs {
            captured_at_ms: now_unix_ms(),
            agent_version: agent::version(),
            fan_control: fan_control.as_ref(),
            capabilities: capabilities.as_deref(),
            agent_mode,
            acpi_mode,
            adaptor_status: adaptor,
            monitor: monitor.as_ref(),
        });
        if let Some(error) = monitor_error {
            snapshot["telemetry"]["error"] = serde_json::Value::String(error);
        }

        if as_json {
            println!(
                "{}",
                serde_json::to_string_pretty(&snapshot).unwrap_or_else(|_| "{}".into())
            );
        } else {
            print_snapshot_human(&snapshot);
        }
        return;
    }

    // Preview a hypothetical fan configuration. Builds no transport frame.
    if cmd == "fan-plan" {
        let speeds = parse_fan_speeds(&args);
        match agent::fan_control() {
            Some(current) => {
                let plan = agent::FanPlan::from_speeds(&speeds, &current);
                println!("proposed plan (not transmitted):");
                println!("{}", plan.to_json());
                println!("\ncurrent live mode: {}", current.mode_label());
                match agent::fan_capabilities() {
                    Some(caps) => {
                        // Associate capability with the planned fan by NAME:
                        // fan_index is not unique on this model.
                        println!("\ncapability metadata (allowed range, not an RPM mapping):");
                        for f in &plan.custom_fan_data {
                            let shown = f.fan_name.as_deref().unwrap_or("(unnamed)");
                            match f
                                .fan_name
                                .as_deref()
                                .and_then(|name| agent::FanCapability::find(&caps, name))
                            {
                                Some(c) => println!(
                                    "  {:<9} min {}  max {}",
                                    shown,
                                    c.fan_custom_min_speed
                                        .map(|v| v.to_string())
                                        .unwrap_or_else(|| "unknown".into()),
                                    c.fan_custom_max_speed
                                        .map(|v| v.to_string())
                                        .unwrap_or_else(|| "unknown".into()),
                                ),
                                None => println!("  {shown:<9} (no capability metadata)"),
                            }
                        }
                    }
                    None => println!("\ncapability metadata: unavailable"),
                }
                if speeds.is_empty() {
                    println!("no --fan given; this plan changes nothing");
                }
                println!(
                    "\nPreview only. This build has no code path that can transmit a fan write."
                );
            }
            None => eprintln!("AcerAgentService unavailable; cannot read current state"),
        }
        return;
    }
    // `fans` talks to the Acer monitor service over localhost: no WMI, no
    // elevation, and it is the only source of real fan RPM.
    if cmd == "fans" {
        match crate::monitor::read_diagnostic() {
            Ok(m) => {
                let fmt = |v: Option<u32>| {
                    v.map(|r| format!("{r} RPM"))
                        .unwrap_or_else(|| "n/a".into())
                };
                println!("CPU fan : {}", fmt(m.cpu_fan_rpm));
                println!("GPU fan : {}", fmt(m.gpu_fan_rpm));
                println!("SYS fan : {}", fmt(m.sys_fan_rpm));
                if let Some(t) = m.cpu_temp_c {
                    println!("CPU temp (service): {t:.0} C");
                }
                if let Some(t) = m.gpu_temp_c {
                    println!("GPU temp (service): {t:.0} C");
                }
            }
            Err(error) => {
                eprintln!("fan telemetry unavailable: {error}");
                std::process::exit(1);
            }
        }
        return;
    }

    // `gpu` uses NVML only — no WMI, no elevation.
    if cmd == "gpu" {
        if let Err(e) = gpu_report() {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        return;
    }

    // `tray` manages its own WMI connection and message loop.
    if cmd == "tray" {
        if let Err(e) = tray::run(&instance) {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        return;
    }

    let wmi = match AcerWmi::connect(&instance) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("connect failed: {}", explain_hardware_error(&e));
            std::process::exit(1);
        }
    };

    let result = match cmd {
        "status" => status(&wmi),
        "temp" => match wmi.thermal_zones() {
            Ok(zones) if zones.is_empty() => {
                println!("no ACPI thermal zones reported");
                Ok(())
            }
            Ok(zones) => {
                for (i, z) in zones.iter().enumerate() {
                    println!("zone {i}: {z:.1} C");
                }
                match nvml::Nvml::load() {
                    Ok(nv) => match nv.read_all() {
                        Ok(gpus) => {
                            for g in gpus {
                                if let Some(t) = g.temp_c {
                                    println!("gpu {} ({}): {t} C", g.index, g.name);
                                }
                            }
                        }
                        Err(e) => println!("gpu: {e}"),
                    },
                    Err(e) => println!("gpu: {e}"),
                }
                Ok(())
            }
            Err(e) => Err(e),
        },
        "probe" => probe(&wmi),
        "raw" => {
            let method = args.get(1).map(String::as_str).unwrap_or("GetGamingProfile");
            let sel: u32 = args.get(2).and_then(|s| parse_num(s)).unwrap_or(0) as u32;
            match wmi.get(method, sel) {
                Ok(v) => {
                    println!("{method}(in={sel}) = {v:#018X}");
                    Ok(())
                }
                Err(e) => Err(e),
            }
        }
        "calibrate" => {
            let opts = parse_calib_opts(&args);
            calib::run(&wmi, &opts)
        }
        "watch" => watch(&wmi, &args),
        "tui" => {
            let nvml = nvml::Nvml::load().ok();
            if args.iter().any(|a| a == "--once") {
                tui::run_once(&wmi, nvml.as_ref())
            } else {
                tui::run(&wmi, nvml.as_ref())
            }
        }
        "mode" => match args.get(1).map(String::as_str) {
            None => match wmi.get("GetGamingMiscSetting", 0x0B) {
                Ok(raw) => {
                    let value = ((raw >> 8) & 0xFF) as u8;
                    println!("mode {value} ({})", mode_name(value));
                    Ok(())
                }
                Err(e) => Err(e),
            },
            Some("set") => {
                let name = args.get(2).map(String::as_str).unwrap_or("");
                let dry_run = args.iter().any(|a| a == "--dry-run");
                set_mode(&wmi, name, dry_run)
            }
            Some(other) => Err(format!(
                "unknown mode subcommand {other}; usage: nitrolite mode [set <quiet|balanced|performance|eco> [--dry-run]]"
            )),
        },
        other => {
            eprintln!("unknown command: {other}");
            print_help();
            std::process::exit(2);
        }
    };

    if let Err(e) = result {
        eprintln!("error: {}", explain_hardware_error(&e));
        std::process::exit(1);
    }
}

fn print_help() {
    println!(
        "nitrolite — Acer Nitro operating-mode control and read-only telemetry\n\n\
         Usage: nitrolite <command> [options]\n\n\
         Commands:\n\
           tray                         Start the notification-area app (elevates)\n\
           tui [--once]                 Start the terminal dashboard (elevates)\n\
           mode                         Show the current operating mode\n\
           mode set <name> [--dry-run]  Set quiet, balanced, performance, or eco\n\
           status                       Show raw ACPI getter values\n\
           temp                         Show ACPI and GPU temperatures\n\
           fans                         Show fan RPM from Acer's monitor service\n\
           fan-state [--json]           Read-only fan/service snapshot\n\
           fan-plan [--fan CPU=N]       Preview only; never transmits fan settings\n\
           gpu                          Show NVIDIA telemetry\n\
           watch                        Watch live operating mode\n\
           calibrate [options]          Capture ACPI selector data\n\
           analyze <capture.jsonl>      Analyze an ACPI capture offline\n\
           probe                        Probe known input selectors\n\
           raw <method> <selector>      Call one ACPI getter\n\
           autostart install|remove     Manage the per-user tray startup shortcut\n\n\
         Use `nitrolite <command> --help` where supported for command options.\n\
         Hardware support is model/firmware-specific; see README.md."
    );
}

fn explain_hardware_error(error: &str) -> String {
    let lower = error.to_ascii_lowercase();
    if lower.contains("0x80041003") || lower.contains("access denied") {
        format!("{error} (WMI access denied; run this command from an elevated terminal)")
    } else if lower.contains("0x8004100e") {
        format!("{error} (WMI namespace ROOT\\WMI is unavailable)")
    } else if lower.contains("0x80041010") {
        format!("{error} (AcerGamingFunction WMI class is unavailable)")
    } else {
        error.to_string()
    }
}

/// Manage a per-user Startup shortcut for the tray. The tray itself retains its
/// normal UAC prompt at sign-in; this command does not create a privileged task.
fn run_autostart(args: &[String]) -> Result<(), String> {
    let action = args.get(1).map(String::as_str).unwrap_or("");
    let startup = std::env::var_os("APPDATA")
        .map(std::path::PathBuf::from)
        .ok_or("APPDATA is unavailable; cannot locate the per-user Startup folder")?
        .join("Microsoft\\Windows\\Start Menu\\Programs\\Startup")
        .join("Nitrolite Tray.lnk");

    match action {
        "install" => {
            let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
            let work_dir = exe
                .parent()
                .ok_or("executable path has no parent directory")?;
            std::fs::create_dir_all(startup.parent().ok_or("invalid Startup path")?)
                .map_err(|e| format!("cannot create Startup folder: {e}"))?;
            let ps_quote = |value: &str| format!("'{}'", value.replace('\'', "''"));
            let script = format!(
                "$ErrorActionPreference='Stop'; $shell=New-Object -ComObject WScript.Shell; $link=$shell.CreateShortcut({}); $link.TargetPath={}; $link.Arguments='tray'; $link.WorkingDirectory={}; $link.Description='Start Nitrolite tray at sign-in'; $link.Save()",
                ps_quote(&startup.to_string_lossy()),
                ps_quote(&exe.to_string_lossy()),
                ps_quote(&work_dir.to_string_lossy()),
            );
            let result = std::process::Command::new("powershell.exe")
                .args([
                    "-WindowStyle",
                    "Hidden",
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    &script,
                ])
                .output()
                .map_err(|e| format!("cannot create Startup shortcut: {e}"))?;
            if !result.status.success() {
                return Err(format!(
                    "cannot create Startup shortcut: {}",
                    String::from_utf8_lossy(&result.stderr).trim()
                ));
            }
            println!("Installed {}", startup.display());
            println!("The tray may request UAC approval at each sign-in.");
            Ok(())
        }
        "remove" | "uninstall" => match std::fs::remove_file(&startup) {
            Ok(()) => {
                println!("Removed {}", startup.display());
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                println!("Autostart is not installed.");
                Ok(())
            }
            Err(e) => Err(format!("cannot remove {}: {e}", startup.display())),
        },
        _ => Err("usage: nitrolite autostart <install|remove>".into()),
    }
}

fn parse_calib_opts(args: &[String]) -> CalibOpts {
    let mut opts = CalibOpts {
        seconds: 120,
        idle_seconds: 15,
        interval_ms: 1000,
        selectors: DEFAULT_SELECTORS,
        load: false,
        out: default_capture_path(),
    };

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--seconds" | "-s" => {
                if let Some(v) = args.get(i + 1) {
                    opts.seconds = v.parse().unwrap_or(opts.seconds);
                    i += 1;
                }
            }
            "--idle" => {
                if let Some(v) = args.get(i + 1) {
                    opts.idle_seconds = v.parse().unwrap_or(opts.idle_seconds);
                    i += 1;
                }
            }
            "--interval-ms" => {
                if let Some(v) = args.get(i + 1) {
                    opts.interval_ms = v.parse().unwrap_or(opts.interval_ms);
                    i += 1;
                }
            }
            "--selectors" => {
                if let Some(v) = args.get(i + 1) {
                    opts.selectors = v.parse().unwrap_or(opts.selectors);
                    i += 1;
                }
            }
            "--out" | "-o" => {
                if let Some(v) = args.get(i + 1) {
                    opts.out = v.clone();
                    i += 1;
                }
            }
            "--load" => opts.load = true,
            "--help" | "-h" => {
                println!("nitrolite calibrate [--seconds N] [--idle N] [--interval-ms N] [--selectors N] [--load] [--out FILE]");
                std::process::exit(0);
            }
            other => {
                eprintln!("ignoring unknown calibrate option: {other}");
            }
        }
        i += 1;
    }
    opts
}

fn default_capture_path() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let _ = std::fs::create_dir_all("captures");
    format!("captures/calib-{secs}.jsonl")
}

/// Packed word layout as far as proven: byte 0 = ACPI status,
/// byte 1 = primary value. Everything above that is hypothesis until M2.
struct Word(u64);

impl Word {
    fn status(&self) -> u8 {
        (self.0 & 0xFF) as u8
    }
    fn value(&self) -> u32 {
        ((self.0 >> 8) & 0xFFFF) as u32
    }
    fn raw(&self) -> String {
        format!("{:#018X}", self.0)
    }
    fn ok(&self) -> bool {
        self.status() == 0
    }
}

fn status(wmi: &AcerWmi) -> Result<(), String> {
    println!("Acer gaming interface (root\\WMI :: AcerGamingFunction)\n");

    for method in [
        "GetGamingProfile",
        "GetGamingFanBehavior",
        "GetGamingFanSpeed",
        "GetGamingSysInfo",
    ] {
        println!("{method}");
        println!("  in   raw                  status   value");
        for sel in 0..=4u32 {
            match wmi.get(method, sel) {
                Ok(raw) => {
                    let w = Word(raw);
                    println!(
                        "  {sel:<4} {}  {:>6}   {:>5}{}",
                        w.raw(),
                        w.status(),
                        w.value(),
                        if w.ok() { "" } else { "   (unsupported)" }
                    );
                }
                Err(e) => println!("  {sel:<4} ERROR: {e}"),
            }
        }
        println!();
    }

    let zones = wmi.thermal_zones().unwrap_or_default();
    if zones.is_empty() {
        println!("ACPI thermal zones: none");
    } else {
        let list: Vec<String> = zones.iter().map(|z| format!("{z:.1} C")).collect();
        println!("ACPI thermal zones: {}", list.join(", "));
    }
    Ok(())
}

fn probe(wmi: &AcerWmi) -> Result<(), String> {
    for method in GETTERS {
        println!("### {method}");
        for sel in 0..=0x20u32 {
            if let Ok(raw) = wmi.get(method, sel) {
                let w = Word(raw);
                println!(
                    "  in={sel:<4} {}  status={} value={}",
                    w.raw(),
                    w.status(),
                    w.value()
                );
            }
        }
    }
    Ok(())
}

/// Poll the interesting words and print a line only when something changes.
/// Used to observe what an external mode switch (NitroSense UI) does to the
/// ACPI state, which is how we map mode names to values without writing.
fn watch(wmi: &AcerWmi, args: &[String]) -> Result<(), String> {
    let seconds: u64 = args
        .iter()
        .position(|a| a == "--seconds")
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(120);
    let interval_ms: u64 = args
        .iter()
        .position(|a| a == "--interval-ms")
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(500);

    println!("watching for {seconds}s (changes only)\n");

    let probes: [(&str, &[u32]); 5] = [
        ("GetGamingProfile", &[0]),
        ("GetGamingFanBehavior", &[1, 3]),
        ("GetGamingFanSpeed", &[1, 4]),
        ("GetGamingSysInfo", &[0, 1, 2]),
        // MiscSetting carries live state (0x07=255, 0x08=1, 0x0A=83, 0x0B toggles)
        ("GetGamingMiscSetting", &[7, 8, 10, 11]),
    ];

    let start = std::time::Instant::now();
    let mut prev: Option<String> = None;

    while start.elapsed() < std::time::Duration::from_secs(seconds) {
        let mut parts = Vec::new();
        for (method, sels) in probes {
            for sel in sels {
                if let Ok(raw) = wmi.get(method, *sel) {
                    parts.push(format!("{method}({sel})={raw:#018X}"));
                }
            }
        }
        let line = parts.join("  ");
        if prev.as_deref() != Some(line.as_str()) {
            println!("[{:>5}s] {line}", start.elapsed().as_secs());
            prev = Some(line);
        }
        std::thread::sleep(std::time::Duration::from_millis(interval_ms));
    }

    println!("\nwatch finished");
    Ok(())
}

/// Operating mode, as reported by `GetGamingMiscSetting(0x0B)`.
///
/// Only three modes are user-selectable on the Nitro V 15 (`ModeSwitchKey: false`
/// in the model profile — there is no Turbo). `6` is ECO, the mode the Acer
/// service switches to automatically on adaptor change / battery.
/// Evidence: docs/PROTOCOL.md §4.3.
fn mode_name(value: u8) -> &'static str {
    match value {
        0 => "Quiet",
        1 => "Balanced",
        4 => "Performance",
        6 => "ECO (battery)",
        _ => "Unknown",
    }
}

fn gpu_report() -> Result<(), String> {
    let nv = nvml::Nvml::load()?;
    let gpus = nv.read_all()?;
    if gpus.is_empty() {
        println!("no NVIDIA GPUs reported by NVML");
        return Ok(());
    }
    for g in gpus {
        println!("GPU {}: {}", g.index, g.name);
        println!(
            "  temperature: {}",
            g.temp_c
                .map(|t| format!("{t} C"))
                .unwrap_or_else(|| "unavailable".to_string())
        );
        println!(
            "  fan:         {}",
            g.fan_pct
                .map(|f| format!("{f} %"))
                .unwrap_or_else(|| "not exposed by this driver/GPU".to_string())
        );
    }
    Ok(())
}

const MISC_MODE_SELECTOR: u64 = 0x0B;

/// Setter payload layout: value in the high byte, selector in the low byte.
/// Confirmed against the hardware in M3 (0x010B → Balanced).
fn mode_payload(value: u8) -> u64 {
    ((value as u64) << 8) | MISC_MODE_SELECTOR
}

fn read_mode(wmi: &AcerWmi) -> Result<u8, String> {
    let raw = wmi.get("GetGamingMiscSetting", MISC_MODE_SELECTOR as u32)?;
    Ok(((raw >> 8) & 0xFF) as u8)
}

/// Only the three user-selectable modes. ECO (6) is applied by the Acer service
/// on adaptor change and is deliberately not settable here.
fn mode_value(name: &str) -> Option<u8> {
    match name.to_ascii_lowercase().as_str() {
        "quiet" => Some(0),
        "balanced" => Some(1),
        "performance" => Some(4),
        // ECO is normally applied automatically when the charger is removed,
        // but it is a real mode and must be reachable when starting on battery.
        "eco" => Some(crate::power::ECO),
        _ => None,
    }
}

fn set_mode(wmi: &AcerWmi, name: &str, dry_run: bool) -> Result<(), String> {
    let value = mode_value(name).ok_or_else(|| {
        format!("unknown mode '{name}'; known: quiet, balanced, performance, eco")
    })?;

    let current = read_mode(wmi)?;
    println!("current mode: {current} ({})", mode_name(current));
    if current == value {
        println!("already {name} ({value}); nothing to do");
        return Ok(());
    }

    // Setters pack (value << 8) | selector, mirroring the getter output layout.
    let payload = mode_payload(value);
    println!("payload: 0x{payload:016X}  (selector 0x{MISC_MODE_SELECTOR:02X}, value {value})");

    if dry_run {
        println!("dry run: nothing written");
        return Ok(());
    }

    let ret = match wmi.set("SetGamingMiscSetting", payload) {
        Ok(ret) if ret.status == 0 => ret,
        Ok(ret) => {
            let reason = format!("setter returned rejection status {}", ret.status);
            return Err(restore_after_write_failure(current, &reason, |mode| {
                write_mode(wmi, mode)
            }));
        }
        Err(error) => {
            return Err(restore_after_write_failure(current, &error, |mode| {
                write_mode(wmi, mode)
            }));
        }
    };
    println!(
        "SetGamingMiscSetting accepted gmInput as {} and returned status {status}",
        ret.encoding,
        status = ret.status
    );
    std::thread::sleep(std::time::Duration::from_millis(400));

    let observed = read_mode(wmi);
    let after = verify_mode_readback(current, value, observed, |restore| write_mode(wmi, restore))?;
    println!("verified: mode {current} -> {after} ({name})");
    Ok(())
}

fn write_mode(wmi: &AcerWmi, value: u8) -> Result<(), String> {
    let result = wmi.set("SetGamingMiscSetting", mode_payload(value))?;
    if result.status == 0 {
        Ok(())
    } else {
        Err(format!("setter returned status {}", result.status))
    }
}

fn restore_after_write_failure(
    previous: u8,
    reason: &str,
    mut restore: impl FnMut(u8) -> Result<(), String>,
) -> String {
    let restored = restore(previous);
    format!(
        "mode write failed or was rejected ({reason}); attempted restore to {previous}: {restored:?}"
    )
}

/// Verify a mode read-back; attempt to restore the previous mode on any
/// unverifiable or mismatched result. Kept pure/injectable for hardware-free
/// tests of the safety-critical branch.
fn verify_mode_readback(
    previous: u8,
    requested: u8,
    observed: Result<u8, String>,
    mut restore: impl FnMut(u8) -> Result<(), String>,
) -> Result<u8, String> {
    match observed {
        Ok(actual) if actual == requested => Ok(actual),
        Ok(actual) => {
            let restored = restore(previous);
            Err(format!(
                "read-back mismatch: asked for {requested}, got {actual}; restore to {previous}: {restored:?}"
            ))
        }
        Err(read_error) => {
            let restored = restore(previous);
            Err(format!(
                "could not verify requested mode {requested}: {read_error}; restore to {previous}: {restored:?}"
            ))
        }
    }
}

fn parse_num(s: &str) -> Option<u32> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else {
        s.parse().ok()
    }
}

fn parse_fan_speeds(args: &[String]) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    let mut it = args.iter().peekable();
    while let Some(a) = it.next() {
        if a == "--fan" {
            if let Some(spec) = it.next() {
                if let Some((name, value)) = spec.split_once('=') {
                    if let Ok(speed) = value.parse::<u64>() {
                        let name = match name.to_ascii_lowercase().as_str() {
                            "cpu" => "CPU",
                            "gpu" => "GPU",
                            _ => continue,
                        };
                        // Refuse values that could stop a fan.
                        out.push((name.to_string(), speed.clamp(1, 100)));
                    }
                }
            }
        }
    }
    out
}

/// ACPI selector for the operating-mode word (matches `tui::MODE_SELECTOR`).
const ACPI_MODE_SELECTOR: u32 = 0x0B;

fn now_unix_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Everything a snapshot is assembled from, captured by the caller.
struct SnapshotInputs<'a> {
    captured_at_ms: u128,
    agent_version: Option<String>,
    fan_control: Option<&'a agent::FanControl>,
    capabilities: Option<&'a [agent::FanCapability]>,
    agent_mode: Option<u64>,
    acpi_mode: Option<u64>,
    adaptor_status: Option<u64>,
    monitor: Option<&'a crate::monitor::Monitor>,
}

/// Assemble a diagnostic snapshot.
///
/// Capability metadata (what a fan may do) and live fan control (what it is
/// doing) are separate keys on purpose — they are different questions, read
/// from different calls, and must never be conflated. Unavailable readings stay
/// JSON `null`; nothing is substituted or estimated.
fn build_snapshot(inputs: SnapshotInputs) -> serde_json::Value {
    let telemetry = match inputs.monitor {
        Some(m) => serde_json::json!({
            "sampled": true,
            "cpu_fan_rpm": m.cpu_fan_rpm,
            "gpu_fan_rpm": m.gpu_fan_rpm,
            "sys_fan_rpm": m.sys_fan_rpm,
            "cpu_temp_c": m.cpu_temp_c,
            "gpu_temp_c": m.gpu_temp_c,
        }),
        None => serde_json::json!({
            "sampled": false,
            "cpu_fan_rpm": serde_json::Value::Null,
            "gpu_fan_rpm": serde_json::Value::Null,
            "sys_fan_rpm": serde_json::Value::Null,
            "cpu_temp_c": serde_json::Value::Null,
            "gpu_temp_c": serde_json::Value::Null,
        }),
    };

    serde_json::json!({
        "captured_at_unix_ms": inputs.captured_at_ms,
        "agent_version": inputs.agent_version,
        "modes": {
            "agent": inputs.agent_mode,
            "acpi": inputs.acpi_mode,
        },
        "power": {
            "adaptor_status": inputs.adaptor_status,
            "on_ac": inputs.adaptor_status.map(agent::is_on_ac),
        },
        "fan_capability": inputs.capabilities,
        "fan_control": inputs.fan_control,
        "telemetry": telemetry,
    })
}

fn print_snapshot_human(snapshot: &serde_json::Value) {
    let text = |path: &[&str]| -> String {
        let mut node = snapshot;
        for key in path {
            node = match node.get(*key) {
                Some(v) => v,
                None => return "n/a".into(),
            };
        }
        match node {
            serde_json::Value::Null => "n/a".into(),
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        }
    };

    println!(
        "agent version : {}",
        text(&["agent_version"]).trim_matches('"')
    );
    println!(
        "modes         : agent {}   ACPI {}",
        text(&["modes", "agent"]),
        text(&["modes", "acpi"])
    );
    println!(
        "power         : adaptor {}  on AC {}",
        text(&["power", "adaptor_status"]),
        text(&["power", "on_ac"])
    );

    match snapshot.get("fan_control") {
        Some(fc) if !fc.is_null() => {
            // `mode` may legitimately be absent. That is "n/a", never Auto.
            match fc.get("mode").and_then(|m| m.as_u64()) {
                Some(mode) => {
                    let name = agent::FanMode::from_raw(mode)
                        .map(agent::FanMode::as_str)
                        .unwrap_or("Unknown");
                    println!("fan control   : {name} ({mode})  [live]");
                }
                None => println!("fan control   : n/a  [live]"),
            }
            if let Some(fans) = fc.get("custom_fan_data").and_then(|f| f.as_array()) {
                for f in fans {
                    println!(
                        "  {:<4} index {}  auto {}  speed {}",
                        f.get("fan_name").and_then(|v| v.as_str()).unwrap_or("?"),
                        f.get("fan_index")
                            .and_then(|v| v.as_u64())
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "n/a".into()),
                        f.get("fan_custom_auto")
                            .and_then(|v| v.as_u64())
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "n/a".into()),
                        f.get("fan_custom_speed")
                            .and_then(|v| v.as_u64())
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "n/a".into()),
                    );
                }
            }
        }
        _ => println!("fan control   : n/a"),
    }

    match snapshot.get("fan_capability").and_then(|c| c.as_array()) {
        Some(caps) if !caps.is_empty() => {
            println!("capabilities  : [per-fan limits, not an RPM mapping]");
            for c in caps {
                let show = |key: &str| {
                    c.get(key)
                        .and_then(|v| v.as_u64())
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "unknown".into())
                };
                println!(
                    "  {:<9} min {}  max {}",
                    c.get("fan_name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("(unnamed)"),
                    show("fan_custom_min_speed"),
                    show("fan_custom_max_speed"),
                );
            }
        }
        _ => println!("capabilities  : unavailable"),
    }

    println!(
        "fans          : CPU {}  GPU {}  SYS {} RPM",
        text(&["telemetry", "cpu_fan_rpm"]),
        text(&["telemetry", "gpu_fan_rpm"]),
        text(&["telemetry", "sys_fan_rpm"]),
    );
    println!(
        "temps         : CPU {}  GPU {} C",
        text(&["telemetry", "cpu_temp_c"]),
        text(&["telemetry", "gpu_temp_c"]),
    );
    println!("sampled at    : {} ms unix", text(&["captured_at_unix_ms"]));
    if let Some(error) = snapshot["telemetry"]["error"].as_str() {
        println!("monitor       : {error}");
    }
    println!("note          : read-only; no write was performed");
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_modes_map_to_their_words() {
        assert_eq!(mode_value("quiet"), Some(0));
        assert_eq!(mode_value("BALANCED"), Some(1));
        assert_eq!(mode_value("Performance"), Some(4));
    }

    #[test]
    fn unknown_modes_are_rejected_but_eco_is_reachable() {
        // ECO is applied automatically on battery, but it is a real mode and
        // must be selectable when the machine starts unplugged.
        assert_eq!(mode_value("eco"), Some(6));
        assert_eq!(mode_value("turbo"), None);
        assert_eq!(mode_value(""), None);
    }
    #[test]
    fn payload_packs_value_above_selector() {
        assert_eq!(mode_payload(0), 0x0000_0000_0000_000B);
        assert_eq!(mode_payload(1), 0x0000_0000_0000_010B);
        assert_eq!(mode_payload(4), 0x0000_0000_0000_040B);
    }

    #[test]
    fn word_decodes_status_and_value() {
        let ok = Word(0x0000_0000_0000_6400);
        assert_eq!(ok.status(), 0);
        assert_eq!(ok.value(), 100);
        assert!(ok.ok());

        let unsupported = Word(0x0000_0000_0000_0002);
        assert_eq!(unsupported.status(), 2);
        assert!(
            !unsupported.ok(),
            "non-zero status must never read as a value"
        );
    }

    #[test]
    fn mode_readback_success_does_not_restore() {
        let observed = verify_mode_readback(1, 4, Ok(4), |_| {
            panic!("a verified write must not trigger restore")
        });
        assert_eq!(observed, Ok(4));
    }

    #[test]
    fn mode_mismatch_attempts_to_restore_previous_value() {
        let mut restored = None;
        let error = verify_mode_readback(1, 4, Ok(2), |mode| {
            restored = Some(mode);
            Ok(())
        })
        .unwrap_err();
        assert_eq!(restored, Some(1));
        assert!(error.contains("read-back mismatch"));
        assert!(error.contains("Ok(())"));
    }

    #[test]
    fn mode_readback_error_also_attempts_restore() {
        let mut restored = None;
        let error = verify_mode_readback(1, 4, Err("sensor read failed".into()), |mode| {
            restored = Some(mode);
            Ok(())
        })
        .unwrap_err();
        assert_eq!(restored, Some(1));
        assert!(error.contains("could not verify"));
        assert!(error.contains("sensor read failed"));
    }

    #[test]
    fn mode_restore_failure_is_reported() {
        let error =
            verify_mode_readback(1, 4, Ok(2), |_| Err("restore denied".into())).unwrap_err();
        assert!(error.contains("restore denied"));
    }

    #[test]
    fn uncertain_write_failure_attempts_to_restore_previous_mode() {
        let mut restored = None;
        let error = restore_after_write_failure(1, "transport disconnected", |mode| {
            restored = Some(mode);
            Ok(())
        });
        assert_eq!(restored, Some(1));
        assert!(error.contains("transport disconnected"));
        assert!(error.contains("Ok(())"));
    }

    #[test]
    fn hardware_access_denied_has_actionable_diagnostic() {
        let message = explain_hardware_error("ExecMethod failed with 0x80041003");
        assert!(message.contains("elevated terminal"));
        assert_eq!(explain_hardware_error("generic timeout"), "generic timeout");
    }

    #[test]
    fn parse_num_accepts_decimal_and_hex() {
        assert_eq!(parse_num("42"), Some(42));
        assert_eq!(parse_num("0x2A"), Some(42));
        assert_eq!(parse_num("0X2a"), Some(42));
        assert_eq!(parse_num("nope"), None);
    }
    fn monitor_fixture() -> crate::monitor::Monitor {
        crate::monitor::Monitor {
            cpu_fan_rpm: Some(4900),
            gpu_fan_rpm: Some(4700),
            sys_fan_rpm: Some(4800),
            cpu_temp_c: Some(65.0),
            gpu_temp_c: Some(62.0),
        }
    }

    fn fan_control_fixture() -> agent::FanControl {
        agent::FanControl {
            mode: Some(0),
            custom_fan_data: vec![
                agent::FanEntry {
                    fan_custom_auto: Some(1),
                    fan_custom_speed: Some(100),
                    fan_index: Some(0),
                    fan_name: Some("CPU".into()),
                },
                agent::FanEntry {
                    fan_custom_auto: Some(1),
                    fan_custom_speed: Some(100),
                    fan_index: Some(0),
                    fan_name: Some("GPU".into()),
                },
            ],
        }
    }

    #[test]
    fn snapshot_uses_one_telemetry_sample() {
        let monitor = monitor_fixture();
        let snapshot = build_snapshot(SnapshotInputs {
            captured_at_ms: 1_234,
            agent_version: Some("1.2.2108.1".into()),
            fan_control: None,
            capabilities: None,
            agent_mode: Some(4),
            acpi_mode: Some(4),
            adaptor_status: Some(1),
            monitor: Some(&monitor),
        });

        // Every telemetry field comes from the same sample, so RPM and
        // temperature cannot disagree about when they were read.
        assert_eq!(snapshot["telemetry"]["sampled"], true);
        assert_eq!(snapshot["telemetry"]["cpu_fan_rpm"], 4900);
        assert_eq!(snapshot["telemetry"]["cpu_temp_c"], 65.0);
        assert_eq!(snapshot["telemetry"]["gpu_fan_rpm"], 4700);
        assert_eq!(snapshot["telemetry"]["gpu_temp_c"], 62.0);
        assert_eq!(snapshot["captured_at_unix_ms"], 1_234);
    }

    #[test]
    fn snapshot_marks_unavailable_telemetry_as_null() {
        let snapshot = build_snapshot(SnapshotInputs {
            captured_at_ms: 0,
            agent_version: None,
            fan_control: None,
            capabilities: None,
            agent_mode: None,
            acpi_mode: None,
            adaptor_status: None,
            monitor: None,
        });

        assert_eq!(snapshot["telemetry"]["sampled"], false);
        assert!(snapshot["telemetry"]["cpu_fan_rpm"].is_null());
        assert!(snapshot["telemetry"]["gpu_temp_c"].is_null());
        assert!(snapshot["power"]["on_ac"].is_null());
        assert!(snapshot["modes"]["agent"].is_null());
        assert!(snapshot["modes"]["acpi"].is_null());
    }

    #[test]
    fn snapshot_keeps_capability_and_live_control_separate() {
        let control = fan_control_fixture();
        let caps = vec![
            agent::FanCapability {
                fan_name: Some("CPU".into()),
                fan_index: Some(0),
                fan_custom_min_speed: Some(0),
                fan_custom_max_speed: Some(100),
            },
            agent::FanCapability {
                fan_name: Some("GPU".into()),
                fan_index: Some(0),
                fan_custom_min_speed: Some(0),
                fan_custom_max_speed: None,
            },
        ];
        let snapshot = build_snapshot(SnapshotInputs {
            captured_at_ms: 0,
            agent_version: None,
            fan_control: Some(&control),
            capabilities: Some(&caps),
            agent_mode: Some(4),
            acpi_mode: Some(4),
            adaptor_status: Some(1),
            monitor: None,
        });

        assert_eq!(snapshot["fan_capability"][0]["fan_custom_max_speed"], 100);
        assert!(
            snapshot["fan_capability"][1]["fan_custom_max_speed"].is_null(),
            "missing limit must stay null, not become 0"
        );
        assert_eq!(snapshot["fan_control"]["mode"], 0);
    }

    #[test]
    fn snapshot_reports_both_mode_sources_even_when_they_disagree() {
        let snapshot = build_snapshot(SnapshotInputs {
            captured_at_ms: 0,
            agent_version: None,
            fan_control: None,
            capabilities: None,
            agent_mode: Some(4),
            acpi_mode: Some(1),
            adaptor_status: None,
            monitor: None,
        });
        assert_eq!(snapshot["modes"]["agent"], 4);
        assert_eq!(snapshot["modes"]["acpi"], 1);
    }

    #[test]
    fn snapshot_decodes_power_from_the_adaptor_bitfield() {
        let on_ac = build_snapshot(SnapshotInputs {
            captured_at_ms: 0,
            agent_version: None,
            fan_control: None,
            capabilities: None,
            agent_mode: None,
            acpi_mode: None,
            adaptor_status: Some(1),
            monitor: None,
        });
        assert_eq!(on_ac["power"]["on_ac"], true);

        let on_battery = build_snapshot(SnapshotInputs {
            captured_at_ms: 0,
            agent_version: None,
            fan_control: None,
            capabilities: None,
            agent_mode: None,
            acpi_mode: None,
            adaptor_status: Some(4),
            monitor: None,
        });
        assert_eq!(on_battery["power"]["on_ac"], false);
    }
    #[test]
    fn snapshot_exposes_missing_fan_control_fields_as_null() {
        let control = agent::FanControl {
            mode: None,
            custom_fan_data: vec![agent::FanEntry {
                fan_custom_auto: None,
                fan_custom_speed: None,
                fan_index: None,
                fan_name: None,
            }],
        };
        let snapshot = build_snapshot(SnapshotInputs {
            captured_at_ms: 0,
            agent_version: None,
            fan_control: Some(&control),
            capabilities: None,
            agent_mode: None,
            acpi_mode: None,
            adaptor_status: None,
            monitor: None,
        });

        assert!(snapshot["fan_control"]["mode"].is_null());
        let fan = &snapshot["fan_control"]["custom_fan_data"][0];
        assert!(fan["fan_custom_speed"].is_null(), "missing speed is not 0");
        assert!(fan["fan_custom_auto"].is_null(), "missing auto is not 0");
        assert!(fan["fan_name"].is_null());
    }

    #[test]
    fn snapshot_preserves_a_real_zero_speed() {
        let control = agent::FanControl {
            mode: Some(0),
            custom_fan_data: vec![agent::FanEntry {
                fan_custom_auto: Some(0),
                fan_custom_speed: Some(0),
                fan_index: Some(0),
                fan_name: Some("CPU".into()),
            }],
        };
        let snapshot = build_snapshot(SnapshotInputs {
            captured_at_ms: 0,
            agent_version: None,
            fan_control: Some(&control),
            capabilities: None,
            agent_mode: None,
            acpi_mode: None,
            adaptor_status: None,
            monitor: None,
        });
        assert_eq!(
            snapshot["fan_control"]["custom_fan_data"][0]["fan_custom_speed"],
            0
        );
        assert_eq!(snapshot["fan_control"]["mode"], 0);
    }
}
