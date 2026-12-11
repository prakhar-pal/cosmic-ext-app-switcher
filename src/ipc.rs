//! Bounded production IPC. Only the lock owner may create/remove the socket.
use std::{
    io::{self, Read, Write},
    net::Shutdown,
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{mpsc, oneshot},
};

pub use crate::{InstanceLock, SocketCleaner};
const MAX_FRAME: usize = 256;
const CLIENT_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Invocation {
    pub reverse: bool,
    pub scope: Option<crate::ScopeArg>,
    pub shortcut: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Invoke(Invocation),
    Stop,
}

impl Command {
    pub fn encode(self) -> String {
        match self {
            Self::Stop => "v1 stop\n".into(),
            Self::Invoke(i) => format!(
                "v1 invoke {} {} {}\n",
                if i.reverse { "prev" } else { "next" },
                if i.shortcut { "shortcut" } else { "direct" },
                match i.scope {
                    None => "default",
                    Some(crate::ScopeArg::All) => "all",
                    Some(crate::ScopeArg::CurrentMonitor) => "current-monitor",
                }
            ),
        }
    }
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_FRAME {
            return None;
        }
        if bytes == b"next" || bytes == b"prev" {
            return Some(Self::Invoke(Invocation {
                reverse: bytes == b"prev",
                scope: None,
                shortcut: true,
            }));
        }
        let text = std::str::from_utf8(bytes).ok()?.strip_suffix('\n')?;
        let parts: Vec<_> = text.split(' ').collect();
        match parts.as_slice() {
            ["v1", "stop"] => Some(Self::Stop),
            ["v1", "invoke", direction, mode, scope] => Some(Self::Invoke(Invocation {
                reverse: match *direction {
                    "next" => false,
                    "prev" => true,
                    _ => return None,
                },
                shortcut: match *mode {
                    "shortcut" => true,
                    "direct" => false,
                    _ => return None,
                },
                scope: match *scope {
                    "default" => None,
                    "all" => Some(crate::ScopeArg::All),
                    "current-monitor" => Some(crate::ScopeArg::CurrentMonitor),
                    _ => return None,
                },
            })),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Envelope {
    pub command: Command,
    reply: Arc<Mutex<Option<oneshot::Sender<bool>>>>,
}
impl Envelope {
    pub fn respond(&self, accepted: bool) {
        if let Some(reply) = self.reply.lock().unwrap().take() {
            let _ = reply.send(accepted);
        }
    }
}

pub struct Owner {
    listener: Option<UnixListener>,
    _cleaner: SocketCleaner,
    _lock: InstanceLock,
}
impl Owner {
    pub fn bind(socket: PathBuf, lock: PathBuf) -> io::Result<Self> {
        let ownership = InstanceLock::try_acquire(lock)?;
        match std::fs::remove_file(&socket) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let listener = UnixListener::bind(&socket)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener: Some(listener),
            _cleaner: SocketCleaner(socket),
            _lock: ownership,
        })
    }
    pub fn take_listener(&mut self) -> UnixListener {
        self.listener.take().expect("listener taken once")
    }
}

pub fn request(socket: &Path, command: Command) -> io::Result<()> {
    let deadline = Instant::now() + CLIENT_TIMEOUT;
    let stream = connect_until(socket, deadline)?;
    request_stream_until(stream, command, deadline)
}

/// AF_UNIX connect can block on a full backlog, before any read timeout applies.
pub fn connect(path: &Path) -> io::Result<UnixStream> {
    connect_until(path, Instant::now() + CLIENT_TIMEOUT)
}

fn connect_until(path: &Path, deadline: Instant) -> io::Result<UnixStream> {
    use rustix::{
        event::{PollFd, PollFlags, Timespec, poll},
        net::{self, AddressFamily, SocketAddrUnix, SocketFlags, SocketType},
    };
    let address = SocketAddrUnix::new(path)?;
    loop {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "resident socket connection timed out",
            ));
        }
        let fd = net::socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
            None,
        )?;
        let connected = match net::connect(&fd, &address) {
            Ok(()) => true,
            Err(rustix::io::Errno::INPROGRESS) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let timeout = Timespec {
                    tv_sec: remaining.as_secs() as _,
                    tv_nsec: remaining.subsec_nanos() as _,
                };
                let mut fds = [PollFd::new(&fd, PollFlags::OUT)];
                match poll(&mut fds, Some(&timeout)) {
                    Ok(0) => {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "resident socket connection timed out",
                        ));
                    }
                    Ok(_) => {
                        net::sockopt::socket_error(&fd)??;
                        true
                    }
                    Err(rustix::io::Errno::INTR) => false,
                    Err(e) => return Err(e.into()),
                }
            }
            Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR) => false,
            Err(e) => return Err(e.into()),
        };
        if connected {
            let stream = UnixStream::from(fd);
            stream.set_nonblocking(false)?;
            return Ok(stream);
        }
        std::thread::sleep(
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(10)),
        );
    }
}

pub fn request_stream(stream: UnixStream, command: Command) -> io::Result<()> {
    request_stream_until(stream, command, Instant::now() + CLIENT_TIMEOUT)
}

fn request_stream_until(
    mut stream: UnixStream,
    command: Command,
    deadline: Instant,
) -> io::Result<()> {
    stream.set_write_timeout(Some(CLIENT_TIMEOUT))?;
    stream.set_read_timeout(Some(CLIENT_TIMEOUT))?;
    stream.write_all(command.encode().as_bytes())?;
    stream.shutdown(Shutdown::Write)?;
    let mut reply = Vec::new();
    // Read to newline, not EOF: the server may be completing shutdown.
    for _ in 0..32 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "resident acknowledgement deadline expired",
            ));
        }
        stream.set_read_timeout(Some(remaining))?;
        let mut byte = [0];
        if stream.read(&mut byte)? == 0 {
            break;
        }
        reply.push(byte[0]);
        if byte[0] == b'\n' {
            break;
        }
    }
    if reply == b"ok\n" {
        Ok(())
    } else {
        Err(io::Error::other(
            "resident did not acknowledge the request; close an old overlay or stop the unresponsive switcher and retry",
        ))
    }
}

pub fn stop(socket: &Path, lock: &Path) -> io::Result<()> {
    let deadline = Instant::now() + CLIENT_TIMEOUT + Duration::from_secs(2);
    let mut delivered = false;
    let mut last_error = String::new();
    loop {
        match InstanceLock::try_acquire(lock.to_path_buf()) {
            Ok(_released) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "switcher still owns its socket; close the old overlay or terminate the unresponsive resident and retry ({last_error})"
            )));
        }
        if !delivered {
            match connect_until(socket, deadline.min(Instant::now() + CLIENT_TIMEOUT)) {
                Ok(stream) => {
                    // After any possible delivery, an absent reply must not resend Stop.
                    delivered = true;
                    if let Err(e) = request_stream_until(
                        stream,
                        Command::Stop,
                        deadline.min(Instant::now() + CLIENT_TIMEOUT),
                    ) {
                        last_error = e.to_string();
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound
                            | io::ErrorKind::ConnectionRefused
                            | io::ErrorKind::TimedOut
                    ) =>
                {
                    last_error = e.to_string();
                }
                Err(e) => return Err(e),
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

async fn connection(
    mut stream: tokio::net::UnixStream,
    tx: mpsc::UnboundedSender<Envelope>,
) -> io::Result<()> {
    let bytes = tokio::time::timeout(CLIENT_TIMEOUT, async {
        let mut bytes = Vec::new();
        loop {
            let mut buf = [0; 64];
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            bytes.extend_from_slice(&buf[..n]);
            if bytes.len() > MAX_FRAME {
                return Err(io::Error::other("IPC frame too large"));
            }
            if bytes.contains(&b'\n') {
                break;
            }
        }
        Ok::<_, io::Error>(bytes)
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "incomplete IPC frame"))??;
    let command = Command::decode(&bytes).ok_or_else(|| io::Error::other("invalid IPC request"))?;
    let (reply, result) = oneshot::channel();
    tx.send(Envelope {
        command,
        reply: Arc::new(Mutex::new(Some(reply))),
    })
    .map_err(|_| io::Error::other("resident stopped"))?;
    let accepted = tokio::time::timeout(CLIENT_TIMEOUT, result)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(false);
    stream
        .write_all(if accepted { b"ok\n" } else { b"error\n" })
        .await?;
    Ok(())
}

pub async fn serve(
    listener: tokio::net::UnixListener,
    tx: mpsc::UnboundedSender<Envelope>,
) -> io::Result<()> {
    let mut clients = tokio::task::JoinSet::new();
    loop {
        let (stream, _) = listener.accept().await?;
        while clients.try_join_next().is_some() {}
        if clients.len() >= 64 {
            continue;
        }
        let tx = tx.clone();
        clients.spawn(async move {
            if let Err(e) = connection(stream, tx).await {
                log::debug!("switcher IPC: {e}");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn full_socket_backlog_does_not_block_request_or_stop_forever() {
        use std::os::fd::AsFd;
        let runtime = Runtime::new();
        let (socket, lock) = runtime.paths();
        let mut owner = Owner::bind(socket.clone(), lock.clone()).unwrap();
        let listener = owner.take_listener();
        // A backlog of zero admits one connection; the next connect would block.
        rustix::net::listen(listener.as_fd(), 0).unwrap();
        let _queued = UnixStream::connect(&socket).unwrap();
        let (done, result) = std::sync::mpsc::channel();
        let client = std::thread::spawn(move || {
            let request_failed = request(&socket, Command::Stop).is_err();
            let stop_failed = stop(&socket, &lock).is_err();
            done.send((request_failed, stop_failed)).unwrap();
        });
        let bounded = result.recv_timeout(Duration::from_secs(6));
        // Release even the broken implementation so the regression cannot hang the suite.
        drop(listener);
        drop(owner);
        client.join().unwrap();
        assert_eq!(bounded.unwrap(), (true, true));
    }

    #[test]
    fn stop_retries_a_starting_owner_before_delivering_the_frame() {
        let runtime = Runtime::new();
        let (socket, lock) = runtime.paths();
        let owner = InstanceLock::try_acquire(lock.clone()).unwrap();
        let path = socket.clone();
        let server = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            let listener = UnixListener::bind(path).unwrap();
            listener.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + Duration::from_millis(2500);
            while Instant::now() < deadline {
                if let Ok((mut stream, _)) = listener.accept() {
                    stream.set_nonblocking(false).unwrap();
                    let mut bytes = Vec::new();
                    stream.read_to_end(&mut bytes).unwrap();
                    assert_eq!(Command::decode(&bytes), Some(Command::Stop));
                    stream.write_all(b"ok\n").unwrap();
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            drop(owner);
        });
        let result = stop(&socket, &lock);
        server.join().unwrap();
        result.unwrap();
    }

    #[test]
    fn invocations_preserve_scope_direction_and_shortcut_mode() {
        assert_eq!(
            Command::decode(b"v1 invoke prev direct current-monitor\n"),
            Some(Command::Invoke(Invocation {
                reverse: true,
                shortcut: false,
                scope: Some(crate::ScopeArg::CurrentMonitor),
            }))
        );
        for scope in [
            None,
            Some(crate::ScopeArg::All),
            Some(crate::ScopeArg::CurrentMonitor),
        ] {
            for reverse in [false, true] {
                for shortcut in [false, true] {
                    let command = Command::Invoke(Invocation {
                        reverse,
                        shortcut,
                        scope,
                    });
                    assert_eq!(Command::decode(command.encode().as_bytes()), Some(command));
                }
            }
        }
        assert_eq!(
            Command::decode(b"next"),
            Some(Command::Invoke(Invocation {
                reverse: false,
                shortcut: true,
                scope: None
            }))
        );
        assert_eq!(
            Command::decode(b"prev"),
            Some(Command::Invoke(Invocation {
                reverse: true,
                shortcut: true,
                scope: None
            }))
        );
        assert_eq!(Command::decode(b"v1 stop\n"), Some(Command::Stop));
    }

    #[test]
    fn malformed_and_oversized_frames_are_rejected() {
        for frame in [
            b"v2 stop\n".as_slice(),
            b"v1 invoke next shortcut unknown\n",
            b"v1 stop extra\n",
            b"next\nprev\n",
            &[b'a'; 257],
        ] {
            assert_eq!(Command::decode(frame), None);
        }
    }

    struct Runtime(std::path::PathBuf);
    impl Runtime {
        fn new() -> Self {
            static ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "mru-ipc-{}-{}",
                std::process::id(),
                ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn paths(&self) -> (std::path::PathBuf, std::path::PathBuf) {
            (self.0.join("socket"), self.0.join("lock"))
        }
    }
    impl Drop for Runtime {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn owner_recovers_stale_socket_without_disturbing_live_owner() {
        let runtime = Runtime::new();
        let (socket, lock) = runtime.paths();
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        let first = Owner::bind(socket.clone(), lock.clone()).unwrap();
        let inode = std::fs::metadata(&lock).unwrap().ino();
        assert!(Owner::bind(socket.clone(), lock.clone()).is_err());
        assert!(UnixStream::connect(&socket).is_ok());
        drop(first);
        assert!(!socket.exists());
        assert_eq!(std::fs::metadata(&lock).unwrap().ino(), inode);
        let _second = Owner::bind(socket, lock).unwrap();
    }

    #[test]
    fn stalled_client_does_not_block_scope_aware_request_and_acknowledgement() {
        let runtime = Runtime::new();
        let (socket, lock) = runtime.paths();
        let mut owner = Owner::bind(socket.clone(), lock).unwrap();
        let listener = owner.take_listener();
        let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
        let thread = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    let listener = tokio::net::UnixListener::from_std(listener).unwrap();
                    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                    let server = tokio::spawn(serve(listener, tx));
                    let request = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(
                        request.command,
                        Command::Invoke(Invocation {
                            reverse: true,
                            shortcut: true,
                            scope: Some(crate::ScopeArg::All)
                        })
                    );
                    request.respond(true);
                    finished_rx.await.unwrap();
                    server.abort();
                });
        });
        let mut stalled = UnixStream::connect(&socket).unwrap();
        stalled.write_all(b"v1 inv").unwrap();
        request(
            &socket,
            Command::Invoke(Invocation {
                reverse: true,
                shortcut: true,
                scope: Some(crate::ScopeArg::All),
            }),
        )
        .unwrap();
        finished_tx.send(()).unwrap();
        thread.join().unwrap();
    }

    #[test]
    fn client_reports_missing_acknowledgement_instead_of_silent_success() {
        let runtime = Runtime::new();
        let (socket, _) = runtime.paths();
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut data = Vec::new();
            stream.read_to_end(&mut data).unwrap();
        });
        assert!(request(&socket, Command::Stop).is_err());
        server.join().unwrap();
    }

    #[test]
    fn acknowledgement_deadline_is_not_extended_by_partial_reply_bytes() {
        let runtime = Runtime::new();
        let (socket, _) = runtime.paths();
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            stream.read_to_end(&mut request).unwrap();
            for byte in b"ok\n" {
                std::thread::sleep(Duration::from_millis(450));
                if stream.write_all(&[*byte]).is_err() {
                    break;
                }
            }
        });
        let result = request(&socket, Command::Stop);
        server.join().unwrap();
        assert!(
            result.is_err(),
            "the one-second response deadline must cover the whole frame"
        );
    }

    #[test]
    fn stop_waits_for_ownership_release_and_absence_is_success() {
        let runtime = Runtime::new();
        let (socket, lock) = runtime.paths();
        stop(&socket, &lock).unwrap();
        let mut owner = Owner::bind(socket.clone(), lock.clone()).unwrap();
        let listener = owner.take_listener();
        listener.set_nonblocking(false).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes).unwrap();
            assert_eq!(Command::decode(&bytes), Some(Command::Stop));
            stream.write_all(b"ok\n").unwrap();
            drop(owner);
        });
        stop(&socket, &lock).unwrap();
        server.join().unwrap();
        assert!(InstanceLock::try_acquire(lock).is_ok());
    }
}
