// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

//! Integration tests for the `ferrdp` command-line interface.

use std::io;
use std::process::{Command, Output};

/// Runs the compiled `ferrdp` binary in an isolated temporary XDG home directory.
fn run_ferrdp(args: &[&str]) -> io::Result<Output> {
    let dir = tempfile::tempdir()?;
    Command::new(env!("CARGO_BIN_EXE_ferrdp"))
        .args(args)
        .env("HOME", dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .env("XDG_STATE_HOME", dir.path())
        .env("XDG_DATA_HOME", dir.path())
        .env_remove("FERRDP_DISABLE_H264")
        .env_remove("KRDP_DISABLE_H264")
        .env_remove("FERRDP_DISABLE_UDP")
        .output()
}

#[test]
fn prints_version() {
    let out = run_ferrdp(&["--version"]).expect("running ferrdp binary");
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("ferrdp {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn check_config_prints_resolved_settings() {
    let out = run_ferrdp(&[
        "-u",
        "alice",
        "-p",
        "secret",
        "--address",
        "127.0.0.1",
        "--port",
        "3390",
        "--mode",
        "SharedAccess",
        "--quality",
        "80",
        "--static-quality",
        "--check-config",
    ])
    .expect("running ferrdp binary");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("listen=127.0.0.1:3390\n"));
    assert!(stdout.contains("mode=SharedAccess\n"));
    assert!(stdout.contains("quality=80\n"));
    assert!(stdout.contains("adaptive_quality=false\n"));
    assert!(stdout.contains("audio=true\n"));
    assert!(stdout.contains("h264_egfx=true\n"));
    assert!(stdout.contains("udp=true\n"));
    assert!(stdout.contains("auth_configured=true\n"));
}

#[test]
fn no_h264_and_no_audio_flags_disable_streams() {
    let out = run_ferrdp(&[
        "-u",
        "alice",
        "-p",
        "secret",
        "--no-h264",
        "--no-audio",
        "--no-udp",
        "--check-config",
    ])
    .expect("running ferrdp binary");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("audio=false\n"));
    assert!(stdout.contains("h264_egfx=false\n"));
    assert!(stdout.contains("udp=false\n"));
}

#[test]
fn rejects_invalid_operation_mode() {
    let out = run_ferrdp(&[
        "-u",
        "alice",
        "-p",
        "secret",
        "--mode",
        "Bogus",
        "--check-config",
    ])
    .expect("running ferrdp binary");
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("failed to parse Bogus"));
}

#[test]
fn rejects_invalid_virtual_monitor_spec() {
    let out = run_ferrdp(&[
        "-u",
        "alice",
        "-p",
        "secret",
        "--virtual-monitor",
        "not-a-size",
        "--check-config",
    ])
    .expect("running ferrdp binary");
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("Should be WIDTHxHEIGHT@SCALE"));
}
