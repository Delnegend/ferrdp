// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

#![forbid(unsafe_code)]

mod audio;
mod auth;
mod cli;
mod clipboard;
mod config;
mod cursor;
mod display;
mod egfx;
mod eis;
mod input;
mod portal;
mod server;
mod tls;
mod video;

use std::process::ExitCode;

use clap::Parser;
use tracing_subscriber::EnvFilter;

use crate::cli::CliArgs;
use crate::config::{ResolvedConfig, load_server_rc};

#[tokio::main]
async fn main() -> ExitCode {
    let args = CliArgs::parse();

    let rc = load_server_rc();
    let resolved = match ResolvedConfig::from_cli_and_rc(&args, &rc) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(1);
        }
    };

    if args.check_config {
        println!("listen={}:{}", resolved.address, resolved.port);
        println!("mode={}", resolved.mode.as_str());
        println!("quality={}", resolved.quality);
        println!("adaptive_quality={}", resolved.adaptive_quality);
        println!("audio={}", resolved.audio_enabled);
        println!("h264_egfx={}", resolved.h264_enabled);
        println!("pam_auth={}", resolved.system_user_enabled);
        println!("auth_configured={}", resolved.has_any_auth_source());
        return ExitCode::SUCCESS;
    }

    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("ferrdp=info,ironrdp_server=info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    if let Err(err) = server::run_server(resolved).await {
        eprintln!("{err:#}");
        return ExitCode::from(1);
    }

    ExitCode::SUCCESS
}
