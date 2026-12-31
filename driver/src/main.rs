//! Out-of-process `DriverRpc v1` stdio entrypoint for `open-audioctl-driver-razer`.

use std::process::ExitCode;

use open_audioctl_contract::DriverModelSummary;
use open_audioctl_driver_razer::RazerDriver;
use open_audioctl_driver_runtime::ActiveJobTracker;
use open_audioctl_driver_runtime::cli::{
    CliAction, CliProfile, ServeMode, parse_cli_args, print_models_json, run_stdio,
};
use open_audioctl_razer::MODELS;

const BINARY: &str = "open-audioctl-driver-razer";
const USAGE: &str = "\
usage: open-audioctl-driver-razer [--proxy <URL>] [--fixture-dir <DIR>]
       open-audioctl-driver-razer models --json

options:
  --proxy <URL>        HTTP/HTTPS/SOCKS5 proxy URL for cloud firmware requests
                       (http://, https://, socks5://, socks5h://)
  --fixture-dir <DIR>  Run deterministic offline fixture mode from DIR
  -h, --help           Show this help message";

fn models_summary() -> Vec<DriverModelSummary> {
    MODELS
        .iter()
        .map(|spec| DriverModelSummary {
            driver_id: "razer".to_owned(),
            vendor: "razer".to_owned(),
            slug: spec.slug.to_owned(),
            display_name: spec.display_name.to_owned(),
            kind: spec.kind,
            transports: vec!["usb_hid".to_owned(), "bluetooth".to_owned()],
            supports_mode_dry_run: spec.mode_dry_run,
            modes: spec.modes.iter().map(|m| (*m).to_owned()).collect(),
            note: None,
        })
        .collect()
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let action = match parse_cli_args(&args, CliProfile::Network, USAGE) {
        Ok(action) => action,
        Err(usage) => {
            eprintln!("{usage}");
            return ExitCode::from(2);
        }
    };

    match action {
        CliAction::Help => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        CliAction::ModelsJson => print_models_json(BINARY, &models_summary()),
        CliAction::ModeDryRun(_) => {
            eprintln!(
                "open-audioctl-driver-razer: mode-dry-run is not supported for Razer Hammerhead V3 HyperSpeed"
            );
            ExitCode::from(2)
        }
        CliAction::Serve { mode, proxy } => {
            let tracker = ActiveJobTracker::new();
            let driver = match mode {
                ServeMode::Live => RazerDriver::live_with_proxy(tracker.clone(), proxy),
                ServeMode::Fixture(dir) => {
                    RazerDriver::fixture_with_tracker(dir.as_deref(), tracker.clone())
                }
            };
            run_stdio(BINARY, driver, Some(tracker))
        }
    }
}
