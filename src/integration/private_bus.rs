//! A private D-Bus for tests, shared by this module's and the app's
//! (`app::service`), which includes this file by path.

use std::path::PathBuf;

/// A `dbus-daemon` of the test's own, never the session bus. It offers
/// no services to start, so a name without an owner is an error.
pub(crate) struct PrivateBus {
    daemon: std::process::Child,
    address: String,
    dir: PathBuf,
}

impl PrivateBus {
    /// `test` names the scratch directory. `None` where `dbus-daemon`
    /// is not installed.
    pub(crate) fn start(test: &str) -> Option<Self> {
        use std::io::BufRead;
        let dir = std::env::temp_dir().join(format!("skid-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a scratch directory");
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
            .inspect_err(|_| drop(std::fs::remove_dir_all(&dir)))
            .ok()?;
        let mut address = String::new();
        let stdout = daemon.stdout.take().expect("stdout is piped");
        std::io::BufReader::new(stdout)
            .read_line(&mut address)
            .expect("the bus prints its address");
        Some(PrivateBus {
            daemon,
            address: address.trim().to_owned(),
            dir,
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
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
