//! Binary acceptance for `voice-probe`: help, usage errors, a loopback
//! probe run printing evidence JSON, and fatal-error exit codes.

use std::net::{Ipv4Addr, SocketAddr};
use std::process::{Child, Command};

fn voice_probe() -> Command {
    Command::new(env!("CARGO_BIN_EXE_voice-probe"))
}

#[allow(dead_code)]
fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

/// A child process reaped on drop, so a failing test never leaks an echo.
#[allow(dead_code)]
struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

#[test]
fn help_exits_zero_with_usage() {
    let output = voice_probe().arg("--help").output().unwrap();

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("Usage: voice-probe"), "was: {stdout}");
    assert!(output.stderr.is_empty());
}
