//! A command queue with a coalescing fd wakeup, suitable for an indefinite poll.
use std::{
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    sync::{Arc, mpsc},
};

pub struct Sender<T> {
    queue: Option<mpsc::Sender<T>>,
    socket: Arc<UnixStream>,
}
pub struct Receiver<T> {
    pub queue: mpsc::Receiver<T>,
    pub socket: UnixStream,
}
pub fn channel<T>() -> io::Result<(Sender<T>, Receiver<T>)> {
    let (write, read) = UnixStream::pair()?;
    write.set_nonblocking(true)?;
    read.set_nonblocking(true)?;
    let (tx, rx) = mpsc::channel();
    Ok((
        Sender {
            queue: Some(tx),
            socket: Arc::new(write),
        },
        Receiver {
            queue: rx,
            socket: read,
        },
    ))
}
impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        Self {
            queue: self.queue.clone(),
            socket: self.socket.clone(),
        }
    }
}
impl<T> Sender<T> {
    fn signal(&self) -> io::Result<()> {
        match (&*self.socket).write(&[1]) {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => self.signal(),
            Err(e) => Err(e),
        }
    }
    pub fn send(&self, command: T) -> io::Result<()> {
        self.queue
            .as_ref()
            .unwrap()
            .send(command)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "Wayland worker stopped"))?;
        self.signal()
    }
}
impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        drop(self.queue.take());
        let _ = self.signal();
    }
}
impl<T> Receiver<T> {
    pub fn drain(&self) -> io::Result<()> {
        let mut buffer = [0; 1024];
        loop {
            match (&self.socket).read(&mut buffer) {
                Ok(0) => return Ok(()),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::event::{PollFd, PollFlags, poll};
    #[test]
    fn blocked_receiver_wakes_for_bursts_and_sender_disconnect() {
        let (sender, receiver) = channel().unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let mut fds = [PollFd::new(&receiver.socket, PollFlags::IN)];
            poll(&mut fds, None).unwrap();
            receiver.drain().unwrap();
            receiver.queue.into_iter().collect::<Vec<_>>()
        });
        started_rx.recv().unwrap();
        for n in 0..10000 {
            sender.send(n).unwrap();
        }
        drop(sender);
        let received = worker.join().unwrap();
        assert_eq!(received.len(), 10000);
        assert_eq!(received[0], 0);
        assert_eq!(received[9999], 9999);
    }
    #[test]
    fn dropping_last_sender_wakes_an_idle_receiver() {
        let (sender, receiver) = channel::<usize>().unwrap();
        drop(sender);
        let mut fds = [PollFd::new(&receiver.socket, PollFlags::IN)];
        assert_eq!(
            poll(
                &mut fds,
                Some(&rustix::event::Timespec {
                    tv_sec: 1,
                    tv_nsec: 0
                })
            )
            .unwrap(),
            1
        );
        receiver.drain().unwrap();
        assert_eq!(
            receiver.queue.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        );
    }
}
