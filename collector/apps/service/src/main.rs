#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;

use collector_service::ownership::CollectorOwner;
use collector_service::runtime::{append_log, collector_data_root, run_headless, run_v3_sidecar, SidecarConfig};

fn parse_args() -> Result<(bool, SidecarConfig), String> {
    let mut legacy = false;
    let mut owner = std::env::var("TOKENDANCE_COLLECTOR_OWNER")
        .ok()
        .as_deref()
        .map(CollectorOwner::parse)
        .transpose()?
        .unwrap_or(CollectorOwner::Tokendance);
    let mut api_base: Option<String> = None;
    let mut bootstrap_file: Option<PathBuf> = std::env::var("TOKENDANCE_BOOTSTRAP_FILE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let mut data_root: Option<PathBuf> = std::env::var("TOKENDANCE_DATA_ROOT")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let mut quota_interval_secs: u64 = 300;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--legacy" {
            legacy = true;
        } else if let Some(val) = arg.strip_prefix("--owner=") {
            owner = CollectorOwner::parse(val)?;
        } else if arg == "--owner" {
            let val = args.next().ok_or("--owner requires a value")?;
            owner = CollectorOwner::parse(&val)?;
        } else if let Some(val) = arg.strip_prefix("--api-base=") {
            api_base = Some(val.to_string());
        } else if arg == "--api-base" {
            api_base = Some(args.next().ok_or("--api-base requires a value")?);
        } else if let Some(val) = arg.strip_prefix("--bootstrap-file=") {
            bootstrap_file = Some(PathBuf::from(val));
        } else if arg == "--bootstrap-file" {
            bootstrap_file = Some(PathBuf::from(
                args.next().ok_or("--bootstrap-file requires a value")?,
            ));
        } else if let Some(val) = arg.strip_prefix("--data-root=") {
            data_root = Some(PathBuf::from(val));
        } else if arg == "--data-root" {
            data_root = Some(PathBuf::from(
                args.next().ok_or("--data-root requires a value")?,
            ));
        } else if let Some(val) = arg.strip_prefix("--quota-interval-secs=") {
            quota_interval_secs = val
                .parse::<u64>()
                .map_err(|_| format!("invalid --quota-interval-secs: {val}"))?
                .max(30);
        } else if arg == "--help" || arg == "-h" {
            eprintln!(
                "tokendance-collector [--owner=tokendance|nexbot] [--api-base=URL] [--bootstrap-file=PATH] [--data-root=PATH] [--quota-interval-secs=300] [--legacy]"
            );
            std::process::exit(0);
        } else {
            return Err(format!("unknown argument: {arg}"));
        }
    }

    if api_base.is_none() && owner == CollectorOwner::Tokendance {
        api_base = std::env::var("TOKENDANCE_API_BASE_URL")
            .or_else(|_| std::env::var("TOKENSHOW_API_BASE_URL"))
            .ok()
            .filter(|s| !s.trim().is_empty());
    }

    Ok((
        legacy,
        SidecarConfig {
            owner,
            api_base,
            bootstrap_file,
            data_root,
            quota_interval_secs,
        },
    ))
}

#[tokio::main]
async fn main() {
    let (legacy, config) = match parse_args() {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("tokendance-collector: {error}");
            std::process::exit(2);
        }
    };

    if legacy {
        if let Err(error) = run_headless().await {
            let root = collector_data_root();
            append_log(&root, &format!("collector fatal: {error}"));
            eprintln!("tokendance-collector: {error}");
            std::process::exit(1);
        }
        return;
    }

    match run_v3_sidecar(config).await {
        Ok(code) if code != 0 => std::process::exit(code),
        Ok(_) => {}
        Err(error) => {
            let root = collector_data_root();
            append_log(&root, &format!("collector sidecar fatal: {error}"));
            eprintln!("tokendance-collector: {error}");
            std::process::exit(1);
        }
    }
}
