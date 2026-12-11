mod app;
mod icons;
mod ui;
mod wayland;
mod prototype;
mod ipc;
mod mru;
mod wake;
mod session;
mod resident;

use anyhow::{Context, Result};
use clap::Parser;
use cosmic::cosmic_config::ConfigGet;
use switcher_config::{WorkspaceScope, APP_ID, CONFIG_VERSION};


pub fn socket_path() -> std::path::PathBuf {
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
    std::path::PathBuf::from(dir).join("cosmic-ext-app-switcher.sock")
}

pub fn lock_path() -> std::path::PathBuf {
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
    std::path::PathBuf::from(dir).join("cosmic-ext-app-switcher.lock")
}

pub struct InstanceLock {
    file: std::fs::File,
}

impl InstanceLock {
    pub fn try_acquire(path: std::path::PathBuf) -> Result<Self, std::io::Error> {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)?;

        let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if ret != 0 {
            return Err(std::io::Error::last_os_error());
        }

        Ok(InstanceLock { file })
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
        // Keep the inode stable: unlinking lets another process lock a different file.
    }
}

pub struct SocketCleaner(pub std::path::PathBuf);

impl Drop for SocketCleaner {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[derive(Parser, Debug)]
#[command(name = "cosmic-ext-app-switcher", version)]
pub struct Args {
    #[arg(long, default_value_t = false)]
    pub reverse: bool,

    #[arg(long, hide = true)]
    pub shortcut: bool,

    #[arg(long, hide = true, group = "prototype_mode")]
    pub prototype_daemon: bool,
    #[arg(long, hide = true, group = "prototype_mode")]
    pub prototype_next: bool,
    #[arg(long, hide = true, group = "prototype_mode")]
    pub prototype_prev: bool,
    #[arg(long, hide = true, group = "prototype_mode")]
    pub prototype_stop: bool,

    /// Which windows to list, overriding the configured scope for this invocation
    #[arg(long, value_enum)]
    pub scope: Option<ScopeArg>,

    /// Report whether the compositor offers the Wayland interfaces the switcher needs, then exit
    #[arg(long, default_value_t = false)]
    pub check_compat: bool,

    /// Stop the resident switcher without opening an overlay
    #[arg(long, conflicts_with_all = ["prototype_mode", "check_compat", "scope", "reverse", "shortcut"])]
    pub stop: bool,
}

/// The scopes offered on the command line, named for what users see.
#[derive(Copy, Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum ScopeArg {
    /// Every window, on every workspace and monitor
    All,
    /// Only windows on the monitor holding the window you're switching away from
    CurrentMonitor,
}

impl From<ScopeArg> for WorkspaceScope {
    fn from(arg: ScopeArg) -> Self {
        match arg {
            ScopeArg::All            => WorkspaceScope::AllWorkspaces,
            ScopeArg::CurrentMonitor => WorkspaceScope::CurrentOutput,
        }
    }
}

fn load<T: switcher_config::DeserializeOwned + Default>(key: &str) -> T {
    use cosmic::cosmic_config::Config;
    Config::new(APP_ID, CONFIG_VERSION)
        .ok()
        .and_then(|c| c.get::<T>(key).ok())
        .unwrap_or_default()
}

/// Prints one line per required Wayland global. Exits with status 1 if any is unusable.
fn check_compat() -> Result<()> {
    let statuses = wayland::probe_required_globals()?;
    for status in &statuses {
        println!("{status}");
    }
    if !statuses.iter().all(wayland::GlobalStatus::ok) {
        std::process::exit(1);
    }
    Ok(())
}

fn main() -> Result<()> {
    env_logger::init();
    let args = Args::parse();

    if args.prototype_daemon {
        return prototype::run_daemon();
    }
    let prototype_command = if args.prototype_next {
        Some(prototype::Command::Next)
    } else if args.prototype_prev {
        Some(prototype::Command::Previous)
    } else if args.prototype_stop {
        Some(prototype::Command::Stop)
    } else {
        None
    };
    if let Some(command) = prototype_command {
        return prototype::send(command);
    }

    if args.check_compat {
        return check_compat();
    }

    if args.stop {
        return ipc::stop(&socket_path(), &lock_path()).context("could not stop resident switcher");
    }
    let invocation = ipc::Invocation { reverse: args.reverse, scope: args.scope, shortcut: args.shortcut };
    let command = ipc::Command::Invoke(invocation);
    match ipc::request(&socket_path(), command) {
        Ok(()) => return Ok(()),
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused) => {},
        Err(e) => return Err(e).context("cannot connect to switcher socket"),
    }
    let mut owner = match ipc::Owner::bind(socket_path(), lock_path()) {
        Ok(owner) => owner,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
            // Retry only connection establishment: an acknowledged or uncertain
            // invocation is never delivered twice.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
            while std::time::Instant::now() < deadline {
                if let Ok(stream) = ipc::connect(&socket_path()) {
                    return ipc::request_stream(stream, command).context("resident switcher did not handle invocation");
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            anyhow::bail!("another switcher owns the lock but is not responding; close an old overlay or stop the unresponsive instance and retry");
        }
        Err(e) => return Err(e).context("cannot bind switcher socket"),
    };
    let mut worker = wayland::spawn_persistent_wayland_thread()?;
    let result = resident::run(&mut owner, invocation, &mut worker);
    let _ = worker.commands.shutdown();
    worker.join();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_is_explicit_and_cannot_accidentally_invoke_a_switch() {
        assert!(Args::parse_from(["switcher", "--stop"]).stop);
        for flags in [["--stop", "--reverse"], ["--stop", "--prototype-daemon"], ["--stop", "--check-compat"]] {
            assert!(Args::try_parse_from(["switcher", flags[0], flags[1]]).is_err());
        }
    }

    #[test]
    fn instance_lock_keeps_the_same_inode_between_owners() {
        use std::os::unix::fs::MetadataExt;
        let path = std::env::temp_dir().join(format!("mru-inode-{}", std::process::id()));
        let first = InstanceLock::try_acquire(path.clone()).unwrap();
        let inode = std::fs::metadata(&path).unwrap().ino();
        drop(first);
        assert!(path.exists(), "unlinking allows concurrent owners to lock different inodes");
        let second = InstanceLock::try_acquire(path.clone()).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
        assert!(InstanceLock::try_acquire(path.clone()).is_err());
        drop(second);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn second_instance_lock_fails_while_first_is_held() {
        let temp = std::env::temp_dir().join(format!("instance-lock-test-{}", std::process::id()));
        let lock1 = InstanceLock::try_acquire(temp.clone()).expect("first lock should succeed");

        let lock2 = InstanceLock::try_acquire(temp.clone());
        assert!(lock2.is_err(), "second lock acquisition should fail while first is held");

        drop(lock1);
        let lock3 = InstanceLock::try_acquire(temp.clone());
        assert!(lock3.is_ok(), "lock acquisition should succeed after previous is dropped");
    }

    #[test]
    fn socket_cleaner_removes_file_on_drop() {
        let temp = std::env::temp_dir().join(format!("socket-cleaner-test-{}", std::process::id()));
        std::fs::write(&temp, b"test").unwrap();
        assert!(temp.exists());

        {
            let _cleaner = SocketCleaner(temp.clone());
        }

        assert!(!temp.exists(), "SocketCleaner should remove file on drop");
    }

    #[test]
    fn scope_is_optional_so_the_applet_setting_still_applies() {
        assert_eq!(Args::parse_from(["switcher"]).scope, None);
    }

    #[test]
    fn scope_values_map_to_the_config_scopes() {
        let parsed = Args::parse_from(["switcher", "--scope", "current-monitor"]);
        assert_eq!(parsed.scope, Some(ScopeArg::CurrentMonitor));
        assert_eq!(WorkspaceScope::from(parsed.scope.unwrap()), WorkspaceScope::CurrentOutput);

        let parsed = Args::parse_from(["switcher", "--scope", "all", "--reverse"]);
        assert_eq!(WorkspaceScope::from(parsed.scope.unwrap()), WorkspaceScope::AllWorkspaces);
        assert!(parsed.reverse);
    }

    #[test]
    fn unknown_scopes_are_rejected() {
        // Including the one the picker hides, so it can't look like a working option.
        assert!(Args::try_parse_from(["switcher", "--scope", "current-workspace"]).is_err());
        assert!(Args::try_parse_from(["switcher", "--scope", "nonsense"]).is_err());
    }
}
