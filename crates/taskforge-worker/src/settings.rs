use std::{
    env,
    fs::{self, File, OpenOptions},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::Duration,
};
use taskforge_execution::ExecutionConfig;
use taskforge_worker::Policy;

#[derive(Clone, Copy)]
pub struct Settings {
    pub policy: Policy,
    pub poll: Duration,
    pub drain: Duration,
    pub heartbeat: Duration,
    pub scan: Duration,
    pub slots: u16,
}

fn number(name: &'static str, default: u64, min: u64, max: u64) -> Result<u64, &'static str> {
    match env::var(name) {
        Ok(s) => s
            .parse()
            .ok()
            .filter(|n| (min..=max).contains(n))
            .ok_or(name),
        Err(env::VarError::NotPresent) => Ok(default),
        Err(_) => Err(name),
    }
}

impl Settings {
    pub fn load(config: &ExecutionConfig) -> Result<Self, &'static str> {
        let ms =
            |name, default, min, max| number(name, default, min, max).map(Duration::from_millis);
        let sandbox = config.sandbox();
        let settings = Self {
            policy: Policy {
                lease: ms("TASKFORGE_LEASE_MS", 15000, 600, 120000)?,
                deadline: ms("TASKFORGE_ATTEMPT_MS", 60000, 500, 300000)?,
                ..Policy::default()
            },
            poll: ms("TASKFORGE_POLL_MS", 500, 50, 60000)?,
            drain: ms("TASKFORGE_DRAIN_MS", 5000, 1, 120000)?,
            heartbeat: ms("TASKFORGE_HEARTBEAT_MS", 3000, 100, 40000)?,
            scan: ms("TASKFORGE_SCAN_MS", 1000, 50, 60000)?,
            slots: number("TASKFORGE_SLOTS", 1, 1, 32)? as u16,
        };
        settings.validate(sandbox.box_id_end - sandbox.box_id_start + 1)?;
        Ok(settings)
    }
    fn validate(&self, boxes: u16) -> Result<(), &'static str> {
        if self.slots > boxes {
            return Err("insufficient_sandbox_ids");
        }
        if self.heartbeat * 3 > self.policy.lease {
            return Err("heartbeat_too_slow");
        }
        Ok(())
    }
}

// Use a common namespace even if two configs specify different lock directories.
// File descriptors are held for the worker lifetime and never unlinked.
pub fn lock(id: u16, kind: &str) -> Result<File, &'static str> {
    let dir = Path::new("/run/lock/taskforge");
    let meta = fs::symlink_metadata(dir).map_err(|_| "missing_lock_directory")?;
    if !meta.is_dir() || {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o022 != 0
    } {
        return Err("unsafe_lock_directory");
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(0o400000)
        .open(dir.join(format!("{kind}-{id}.lock")))
        .map_err(|_| "slot_lock_open")?;
    file.try_lock().map_err(|_| "slot_busy")?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_oversubscription_and_unsafe_renewal_interval() {
        let mut settings = Settings {
            policy: Policy::default(),
            poll: Duration::from_millis(500),
            drain: Duration::from_secs(5),
            heartbeat: Duration::from_secs(5),
            scan: Duration::from_secs(1),
            slots: 2,
        };
        assert_eq!(settings.validate(2), Ok(()));
        assert_eq!(settings.validate(1), Err("insufficient_sandbox_ids"));
        settings.heartbeat += Duration::from_millis(1);
        assert_eq!(settings.validate(2), Err("heartbeat_too_slow"));
    }
}
