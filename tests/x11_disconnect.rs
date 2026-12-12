//! Stops an X server under a live `Clipboard`. It runs only when
//! `RCLIPBOARD_LIVE=1` and `RCLIPBOARD_LIVE_BACKEND=x11` are set, and it
//! needs `Xvfb`. It sets `DISPLAY`, so it has a test binary of its own.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

use rclipboard::{Clipboard, ErrorKind};

/// An Xvfb process. Drop stops it.
struct Xvfb(Child);

impl Drop for Xvfb {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts Xvfb on a free display and points `DISPLAY` at it.
fn start_xvfb() -> Xvfb {
    let mut xvfb = Command::new("Xvfb")
        .args(["-displayfd", "1", "-nolisten", "tcp"])
        .stdout(Stdio::piped())
        .spawn()
        .expect("start Xvfb");
    // Xvfb writes the display number when it accepts connections.
    let mut display = String::new();
    BufReader::new(xvfb.stdout.take().unwrap())
        .read_line(&mut display)
        .unwrap();
    // SAFETY: this binary has one test, so no other thread reads the environment.
    unsafe {
        std::env::remove_var("WAYLAND_DISPLAY");
        std::env::set_var("DISPLAY", format!(":{}", display.trim()));
    }
    Xvfb(xvfb)
}

#[test]
fn dead_x_server_disconnects_the_clipboard() {
    if std::env::var_os("RCLIPBOARD_LIVE").is_none_or(|value| value != "1")
        || std::env::var_os("RCLIPBOARD_LIVE_BACKEND").is_none_or(|value| value != "x11")
    {
        return;
    }
    let xvfb = start_xvfb();
    let clipboard = Clipboard::new().unwrap();
    clipboard.set_text("alpha").unwrap();

    drop(xvfb);
    let error = clipboard.set_text("beta").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Disconnected, "{error}");
    let error = clipboard.get_text().unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Disconnected, "{error}");

    let _xvfb = start_xvfb();
    let clipboard = Clipboard::new().unwrap();
    clipboard.set_text("gamma").unwrap();
    assert_eq!(clipboard.get_text().unwrap().as_deref(), Some("gamma"));
}
