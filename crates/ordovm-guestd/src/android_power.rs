//! Switches Android off, or restarts it, when it asks for that.
//!
//! The first program of Redroid is made for containers: it notes the wish in the kernel log and
//! does nothing more, as the end of a container is up to its host. Here Android has a machine of
//! its own, so the agent does the rest.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wish {
    Off,
    Restart,
}

/// The wish in a record of `/dev/kmsg`, if it is one of init's:
/// `6,1423,78908443,-;init: Got shutdown_command 'reboot,shell' Calling …`
pub fn wish(record: &str) -> Option<Wish> {
    let (_, text) = record.split_once(';')?;
    let command = text.strip_prefix("init: Got shutdown_command '")?.split_once('\'')?.0;
    match command.split(',').next()? {
        "shutdown" => Some(Wish::Off),
        "reboot" => Some(Wish::Restart),
        _ => None,
    }
}

/// Follow the kernel log on a thread of its own, which sleeps until something is written there.
#[cfg(target_os = "linux")]
pub fn follow() {
    use std::io::{Read, Seek, SeekFrom};
    if std::process::id() == 1 || !std::path::Path::new("/system/bin/init").exists() {
        return;
    }
    std::thread::spawn(|| {
        let mut log = match std::fs::File::open("/dev/kmsg").and_then(|mut f| f.seek(SeekFrom::End(0)).map(|_| f)) {
            Ok(log) => log,
            Err(e) => return crate::console_log(&format!("[ordovm-guestd] cannot read the kernel log: {e}")),
        };
        // One read is one record.
        let mut record = [0u8; 8192];
        loop {
            match log.read(&mut record) {
                Ok(0) => return,
                Ok(n) => {
                    if let Some(wish) = wish(&String::from_utf8_lossy(&record[..n])) {
                        fulfil(wish);
                    }
                }
                // Records were overwritten before they were read; the next read goes on after them.
                Err(e) if e.raw_os_error() == Some(libc::EPIPE) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return crate::console_log(&format!("[ordovm-guestd] kernel log: {e}")),
            }
        }
    });
}

#[cfg(target_os = "linux")]
fn fulfil(wish: Wish) {
    use std::time::{Duration, Instant};
    crate::console_log(&format!("[ordovm-guestd] Android asks for: {wish:?}"));
    // Ends all apps and the services that write their data.
    let _ = crate::run_capture("/system/bin/stop", &[], 5_000);
    // SAFETY: a plain system call.
    unsafe { libc::sync() };
    // Makes the disk read-only although other services still have files open on it.
    if std::fs::write("/proc/sysrq-trigger", "u").is_ok() {
        let begin = Instant::now();
        while begin.elapsed() < Duration::from_secs(3) && !root_is_read_only() {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let how = match wish {
        Wish::Off => libc::LINUX_REBOOT_CMD_POWER_OFF,
        Wish::Restart => libc::LINUX_REBOOT_CMD_RESTART,
    };
    // SAFETY: plain system calls.
    unsafe {
        libc::sync();
        libc::reboot(how);
    }
}

#[cfg(target_os = "linux")]
fn root_is_read_only() -> bool {
    let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
    mounts.lines().any(|line| {
        let mut fields = line.split(' ');
        let device = fields.next().is_some_and(|d| d != "rootfs");
        device && fields.next() == Some("/") && fields.nth(1).is_some_and(|o| o.split(',').any(|o| o == "ro"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_wish_of_init_counts() {
        let record = |text: &str| wish(&format!("6,1423,78908443,-;{text}\n"));
        assert_eq!(record("init: Got shutdown_command 'shutdown,shell' Calling HandlePowerctlMessage()"), Some(Wish::Off));
        assert_eq!(record("init: Got shutdown_command 'reboot,userrequested' Calling"), Some(Wish::Restart));
        assert_eq!(record("init: Got shutdown_command 'reboot' Calling"), Some(Wish::Restart));
        assert_eq!(record("init: Got shutdown_command 'dance' Calling"), None);
        assert_eq!(record("init: Received sys.powerctl='reboot,shell' from pid: 7 (reboot)"), None);
        assert_eq!(record("app: init: Got shutdown_command 'reboot' Calling"), None);
        assert_eq!(wish(""), None);
    }
}
