#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use netgauge_lib::domain::RuntimeOverrides;

fn main() {
    let mut overrides = RuntimeOverrides::default();
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "-h" | "--help" => {
                println!(
                    "NetGauge {}\n\nUsage: netgauge [OPTIONS]\n\nOptions:\n  --plain       Launch with the classic text-only layout\n  --accent      Use the system accent palette for active gauge bars\n  -h, --help    Show this help message and exit",
                    env!("CARGO_PKG_VERSION")
                );
                std::process::exit(0);
            }
            "--plain" => {
                overrides.plain_ui = Some(true);
            }
            "--accent" => {
                overrides.accent_colors = Some(true);
            }
            other => {
                eprintln!("Unknown option: {other}");
                eprintln!("Try 'netgauge --help' for more information.");
                std::process::exit(2);
            }
        }
    }

    netgauge_lib::run(overrides);
}
