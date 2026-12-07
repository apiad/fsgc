use crate::files::Root;
use std::cell::Cell;
use std::fs::File;
use std::io::{self, Write};
use std::path::Path;

#[derive(Clone, Copy)]
pub struct Space {
    pub available: u64,
    pub total: u64,
    pub unit: u64,
}

impl Space {
    pub fn bytes(self) -> u128 {
        u128::from(self.available) * u128::from(self.unit)
    }

    pub fn deficit(self, policy: Policy, entering: bool) -> u128 {
        match policy {
            Policy::Selected => 0, // A manual selection has no free-space target.
            Policy::Bytes(target) => u128::from(target).saturating_sub(self.bytes()),
            Policy::Percent => {
                let percent = if entering { 10 } else { 12 };
                let blocks = (u128::from(self.total) * percent).div_ceil(100);
                blocks.saturating_sub(u128::from(self.available)) * u128::from(self.unit)
            }
        }
    }
}

#[derive(Clone, Copy)]
pub enum Policy {
    Selected,
    Bytes(u64),
    Percent,
}

pub struct Attempt<'a> {
    pub policy: Policy,
    pub audit: &'a File,
    pub path: &'a Path,
    pub estimated: u64,
    pub fatal: Cell<bool>,
    pub committed: Cell<bool>,
    pub before: Cell<Option<Space>>,
}

impl Attempt<'_> {
    pub fn begin(&self, root: &Root, recipe: &str) -> io::Result<()> {
        let space = root.space()?;
        self.record(format_args!(
            "intent path={:?} estimated_bytes={} available_bytes_before={} recovery={recipe:?}",
            self.path,
            self.estimated,
            space.bytes()
        ))
        .inspect_err(|_| self.fatal.set(true))?;
        self.remeasure(root)
    }

    pub fn remeasure(&self, root: &Root) -> io::Result<()> {
        let space = root.space()?;
        if !matches!(self.policy, Policy::Selected) && space.deficit(self.policy, false) == 0 {
            return Err(io::Error::other("free-space target met before eviction"));
        }
        self.before.set(Some(space));
        Ok(())
    }

    pub fn record(&self, line: std::fmt::Arguments<'_>) -> io::Result<()> {
        let mut audit = self.audit;
        let mut bytes = format!("{line}").into_bytes();
        bytes.push(b'\n');
        audit.write_all(&bytes)?;
        audit.sync_all()
    }

    // The mutating Git subprocess can outlive a killed CLI. It must keep the
    // same open file description locked until Git itself exits.
    pub fn hold_in(&self, command: &mut std::process::Command) {
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;
        let fd = self.audit.as_raw_fd();
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threshold_uses_block_counts_without_rounding_down() {
        let space = |available| Space {
            available,
            total: 1001,
            unit: 4096,
        };
        assert_eq!(space(100).deficit(Policy::Percent, true), 4096);
        assert_eq!(space(101).deficit(Policy::Percent, true), 0);
        assert_eq!(space(120).deficit(Policy::Percent, false), 4096);
        assert_eq!(space(121).deficit(Policy::Percent, false), 0);

        let huge = Space {
            available: u64::MAX - 1,
            total: u64::MAX,
            unit: 4096,
        };
        assert_eq!(huge.deficit(Policy::Percent, true), 0);
        assert_eq!(huge.deficit(Policy::Bytes(u64::MAX), false), 0);
    }
    #[test]
    fn mutating_child_keeps_volume_lock() -> io::Result<()> {
        use std::os::fd::AsRawFd;
        use std::process::{Command, Stdio};

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("audit");
        let audit = File::create(&path)?;
        let other = File::open(&path)?;
        assert_eq!(unsafe { libc::flock(audit.as_raw_fd(), libc::LOCK_EX) }, 0);
        let attempt = Attempt {
            policy: Policy::Percent,
            audit: &audit,
            path: &path,
            estimated: 0,
            before: Cell::new(None),
            fatal: Cell::new(false),
            committed: Cell::new(false),
        };
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "read -r end"]).stdin(Stdio::piped());
        attempt.hold_in(&mut command);
        let mut child = command.spawn()?;
        drop(audit);
        let contested = unsafe { libc::flock(other.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        let error = io::Error::last_os_error();
        drop(child.stdin.take());
        child.wait()?;
        assert_eq!(contested, -1);
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(
            unsafe { libc::flock(other.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        Ok(())
    }
}
