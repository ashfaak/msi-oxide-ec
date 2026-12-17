//! Strictly READ-ONLY hardware smoke test.
//!
//! Connects to `root\WMI` → `MSI_ACPI`, checks the firmware against the board
//! profile, then prints live telemetry and the current fan curve.
//! This example never calls any write path on the EC.
//!
//! ```text
//! cargo run -p msi-ec-core --example wmi_read_check [-- path/to/board.toml]
//! ```
//!
//! Usually needs an elevated (Administrator) prompt.

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
fn run() -> msi_ec_core::Result<()> {
    use msi_ec_core::{BoardProfile, ControllerConfig, EcController, MsiAcpiBackend};

    let board = match std::env::args_os().nth(1) {
        Some(path) => BoardProfile::from_path(path)?,
        None => BoardProfile::ms_14c4(),
    };
    println!("Board profile : {} ({})", board.board_id, board.model);

    let backend = MsiAcpiBackend::connect()?;
    println!("WMI instance  : {}", backend.instance_path());

    let ec = EcController::with_config(backend, board, ControllerConfig::HARDWARE);
    let fw = ec.check_firmware()?;
    println!(
        "Firmware      : {fw}  (matches {:?})",
        ec.board().firmware_prefixes
    );

    // OS-side values are placeholders here; the daemon supplies real ones.
    let t = ec.read_telemetry_ec(false, 0, 0, 0.0)?;
    println!();
    println!("Telemetry");
    println!("  CPU temp     : {} °C", t.cpu_temp_c);
    println!("  Fan          : {} % / {} RPM", t.fan_pct, t.fan_rpm);
    println!("  Shift mode   : {:?}", t.shift_mode);
    println!("  Fan mode     : {:?}", t.fan_mode);
    println!(
        "  Cooler boost : {}",
        if t.cooler_boost { "on" } else { "off" }
    );

    let curve = ec.read_fan_curve()?;
    println!();
    println!(
        "Fan curve ({:?} down thresholds)",
        ec.board().down_threshold_mode
    );
    println!("  band  up°C  down°C  speed");
    for (i, speed) in curve.speeds.iter().enumerate() {
        if i == 0 {
            println!("  {i:>4}     -       -  {speed:>5}");
        } else {
            let up = curve.up_thresholds[i - 1];
            let down = up.saturating_sub(curve.down_deltas[i - 1]);
            println!("  {i:>4}  {up:>4}  {down:>6}  {speed:>5}");
        }
    }
    match curve.validate_for_board(ec.board()) {
        Ok(()) => println!("  curve validation: OK"),
        Err(e) => println!("  curve validation: {e}"),
    }

    println!();
    match msi_ec_core::protocol::encode_line(&t) {
        Ok(line) => print!("Telemetry JSON: {line}"),
        Err(e) => println!("Telemetry JSON: <serialization failed: {e}>"),
    }
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("wmi_read_check is Windows-only (needs root\\WMI -> MSI_ACPI).");
}
