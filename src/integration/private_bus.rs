//! A private D-Bus for tests, shared by this module's and the app's
//! (`app::service`), which includes this file by path.

use crate::test_dir::TestDir;

/// A `dbus-daemon` of the test's own, never the session bus. It offers
/// no services to start, so a name without an owner is an error.
pub(crate) struct PrivateBus {
    daemon: std::process::Child,
    address: String,
    // Dropped, and so removed, after `drop` has stopped the daemon.
    _dir: TestDir,
}

impl PrivateBus {
    /// `None` where `dbus-daemon` is not installed.
    pub(crate) fn start() -> Option<Self> {
        use std::io::BufRead;
        // A short tag: a socket's path may be only 108 bytes long.
        let dir = TestDir::new("bus");
        let config = dir.join("bus.conf");
        let text = format!(
            "<busconfig><type>session</type><listen>unix:dir={}</listen>\
             <policy context=\"default\"><allow send_destination=\"*\"/>\
             <allow receive_sender=\"*\"/><allow own=\"*\"/></policy></busconfig>",
            dir.display()
        );
        std::fs::write(&config, text).expect("the bus configuration is written");
        let mut daemon = std::process::Command::new("dbus-daemon")
            .arg("--nofork")
            .arg("--print-address")
            .arg(format!("--config-file={}", config.display()))
            .stdout(std::process::Stdio::piped())
            .spawn()
            .ok()?;
        let mut address = String::new();
        let stdout = daemon.stdout.take().expect("stdout is piped");
        std::io::BufReader::new(stdout)
            .read_line(&mut address)
            .expect("the bus prints its address");
        Some(PrivateBus {
            daemon,
            address: address.trim().to_owned(),
            _dir: dir,
        })
    }

    pub(crate) fn builder(&self) -> zbus::Result<zbus::connection::Builder<'_>> {
        zbus::connection::Builder::address(self.address.as_str())
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}
