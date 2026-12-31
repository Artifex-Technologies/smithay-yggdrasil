//! The window manager's connection to Xwayland, on which an X server that hangs does not hold up the compositor
//!
//! The compositor's loop never waits here for the X server to take a request, and for an answer it waits for
//! [`ANSWER_WAIT`] at most (see [`ask`]). What the events need to be handled is fetched on the thread that
//! reads them (see [`events`](super::events)).
//!
//! Only `X11Wm::start_wm` still waits for as long as it takes. (And whatever needs a new id, once x11rb used up
//! the range of the connection: about two million of them.)

use std::{
    collections::VecDeque,
    io::{ErrorKind, Result as IoResult},
    os::fd::OwnedFd,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use rustix::{net::Shutdown, process::Signal};
use tracing::error;
use x11rb::{
    errors::ConnectionError,
    protocol::xproto::{ConnectionExt as _, GE_GENERIC_EVENT, KEYMAP_NOTIFY_EVENT},
    rust_connection::{DefaultStream, PollMode, Stream},
    utils::RawFdContainer,
};

pub(super) type RustConnection = x11rb::rust_connection::RustConnection<PatientStream>;

/// How long the compositor waits for the answer to a question
const ANSWER_WAIT: Duration = Duration::from_millis(100);

/// Bytes of requests kept for an X server that does not take them.
///
/// A window that is moved needs about half a kilobyte for each step. So this lasts for a minute of moving
/// one without a pause, with a mouse that reports a thousand times a second.
const MAX_BACKLOG: usize = 32 * 1024 * 1024;

/// A stream to the X server that takes every request at once
///
/// It keeps what the socket does not take, and a thread sends that, in the order it came. x11rb waits for the
/// socket instead, and one that is not read is full after a few dozen small requests.
///
/// Nothing is ever left out of what is sent, as the X server would do something else then. So once more than
/// [`MAX_BACKLOG`] is waiting, Xwayland counts as gone: it is killed and the connection is closed, as if it had
/// ended by itself.
///
/// The one kind of event that x11rb would misread is put right as it is read (see [`Packets`]).
#[derive(Debug)]
pub(super) struct PatientStream {
    shared: Arc<Shared>,
    packets: Mutex<Packets>,
    questions: Questions,
}

#[derive(Debug)]
struct Shared {
    stream: DefaultStream,
    /// The process at the other end, if it is known
    server: Option<OwnedFd>,
    backlog: Mutex<Backlog>,
    changed: Condvar,
}

#[derive(Debug, Default)]
struct Backlog {
    bytes: VecDeque<u8>,
    closed: bool,
}

impl PatientStream {
    pub(super) fn new(stream: DefaultStream, server: Option<OwnedFd>) -> IoResult<Self> {
        let questions = Questions::new()?;
        let shared = Arc::new(Shared {
            stream,
            server,
            backlog: Mutex::default(),
            changed: Condvar::new(),
        });
        let writer = shared.clone();
        thread::Builder::new()
            .name("xwm-requests".into())
            .spawn(move || writer.send_backlog())?;
        Ok(PatientStream {
            shared,
            packets: Mutex::default(),
            questions,
        })
    }

    /// Closes the connection. Whoever waits for something on it gets an error.
    pub(super) fn close(&self) {
        self.shared.close(&mut self.shared.backlog.lock().unwrap());
    }

    /// Returns whether the X server owes an answer to a question the compositor no longer waits for
    pub(super) fn is_silent(&self) -> bool {
        self.questions.unanswered.load(Ordering::Acquire) > 0
    }
}

impl Drop for PatientStream {
    fn drop(&mut self) {
        self.close();
    }
}

impl Shared {
    fn close(&self, backlog: &mut Backlog) {
        backlog.closed = true;
        backlog.bytes = VecDeque::new();
        let _ = rustix::net::shutdown(&self.stream, Shutdown::Both);
        self.changed.notify_all();
    }

    fn send_backlog(&self) {
        let mut backlog = self.backlog.lock().unwrap();
        while !backlog.closed {
            if backlog.bytes.is_empty() {
                // It may have been large
                backlog.bytes = VecDeque::new();
                backlog = self.changed.wait(backlog).unwrap();
                continue;
            }
            drop(backlog);
            let writable = self.stream.poll(PollMode::Writable);
            backlog = self.backlog.lock().unwrap();
            let sent = writable.and_then(|_| self.stream.write(backlog.bytes.as_slices().0, &mut Vec::new()));
            match sent {
                Ok(sent) => drop(backlog.bytes.drain(..sent)),
                Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                // The thread that reads the events is told as well
                Err(_) => self.close(&mut backlog),
            }
        }
    }
}

impl Stream for PatientStream {
    fn poll(&self, mode: PollMode) -> IoResult<()> {
        // It is always writable
        if mode.writable() {
            return Ok(());
        }
        self.shared.stream.poll(mode)
    }

    fn read(&self, buf: &mut [u8], fd_storage: &mut Vec<RawFdContainer>) -> IoResult<usize> {
        let mut packets = self.packets.lock().unwrap();
        let read = self.shared.stream.read(buf, fd_storage)?;
        packets.follow(&mut buf[..read]);
        Ok(read)
    }

    fn write(&self, buf: &[u8], fds: &mut Vec<RawFdContainer>) -> IoResult<usize> {
        let mut backlog = self.shared.backlog.lock().unwrap();
        if backlog.closed {
            return Err(ErrorKind::BrokenPipe.into());
        }
        if backlog.bytes.is_empty() {
            match self.shared.stream.write(buf, fds) {
                Err(err) if err.kind() == ErrorKind::WouldBlock => {}
                result => return result,
            }
        }
        if !fds.is_empty() {
            // No request of the window manager has one
            return Err(ErrorKind::Unsupported.into());
        }
        if backlog.bytes.len() + buf.len() > MAX_BACKLOG {
            error!("Xwayland does not take any requests, ending it");
            if let Some(server) = &self.shared.server {
                // It would keep its display otherwise: it does not see that the connection is closed
                let _ = rustix::process::pidfd_send_signal(server, Signal::KILL);
            }
            self.shared.close(&mut backlog);
            return Err(ErrorKind::TimedOut.into());
        }
        backlog.bytes.extend(buf);
        self.shared.changed.notify_all();
        Ok(buf.len())
    }
}

/// Follows the packets the X server sends, to find the KeymapNotify events another client sent
///
/// The X server writes its count of the requests into everything it sends but a KeymapNotify, which has no room
/// for it. x11rb knows that, but not of the bit that marks an event as sent by a client (`SendEvent`). It takes
/// what that client wrote for the count, and from then on no answer belongs to its question. So the bit is
/// removed here. Nothing else is changed, and the window manager has no use for the event.
#[derive(Debug, Default)]
struct Packets {
    /// The answer to the connection's setup, which comes first, was read
    is_set_up: bool,
    /// The begin of the packet that is read, with the length in it
    head: [u8; 8],
    head_read: usize,
    /// Bytes of the packet still to come after that
    rest: usize,
}

impl Packets {
    /// The bit of an event's type that says that a client sent it
    const SENT: u8 = 0x80;

    fn follow(&mut self, mut bytes: &mut [u8]) {
        while let Some(first) = bytes.first_mut() {
            if self.rest > 0 {
                let skipped = self.rest.min(bytes.len());
                self.rest -= skipped;
                bytes = &mut bytes[skipped..];
                continue;
            }
            if self.is_set_up && self.head_read == 0 && *first == KEYMAP_NOTIFY_EVENT | Self::SENT {
                *first = KEYMAP_NOTIFY_EVENT;
            }
            self.head[self.head_read] = *first;
            self.head_read += 1;
            bytes = &mut bytes[1..];
            if self.head_read == self.head.len() {
                self.head_read = 0;
                self.rest = self.length() - self.head.len();
                self.is_set_up = true;
            }
        }
    }

    fn length(&self) -> usize {
        let [kind, .., a, b, c, d] = self.head;
        if !self.is_set_up {
            return 8 + 4 * usize::from(u16::from_ne_bytes([c, d]));
        }
        match kind {
            // A reply
            1 => 32 + 4 * u32::from_ne_bytes([a, b, c, d]) as usize,
            kind if kind & !Self::SENT == GE_GENERIC_EVENT => {
                32 + 4 * u32::from_ne_bytes([a, b, c, d]) as usize
            }
            _ => 32,
        }
    }
}

type Question = Box<dyn FnOnce() + Send>;

/// The thread that waits for the answers the compositor's loop asks for
#[derive(Debug)]
struct Questions {
    questions: mpsc::Sender<Question>,
    unanswered: Arc<AtomicUsize>,
}

impl Questions {
    fn new() -> IoResult<Self> {
        let (questions, receiver) = mpsc::channel::<Question>();
        thread::Builder::new()
            .name("xwm-questions".into())
            .spawn(move || receiver.into_iter().for_each(|question| question()))?;
        Ok(Questions {
            questions,
            unanswered: Arc::default(),
        })
    }

    /// Asks, and returns where the answer will be.
    fn put<T: Send + 'static>(&self, question: impl FnOnce() -> T + Send + 'static) -> mpsc::Receiver<T> {
        let (sender, answer) = mpsc::sync_channel(1);
        let unanswered = self.unanswered.clone();
        unanswered.fetch_add(1, Ordering::AcqRel);
        let _ = self.questions.send(Box::new(move || {
            let answer = question();
            unanswered.fetch_sub(1, Ordering::AcqRel);
            let _ = sender.send(answer);
        }));
        answer
    }
}

/// Asks the X server something the compositor needs to know at once.
///
/// This is `None`, if there is no answer after [`ANSWER_WAIT`]. Until the X server gave that answer all
/// further questions are not asked and `None` right away, so that not every one of them holds up the
/// compositor.
pub(super) fn ask<T: Send + 'static>(
    conn: &Arc<RustConnection>,
    question: impl FnOnce(&Arc<RustConnection>) -> T + Send + 'static,
) -> Option<T> {
    if conn.stream().is_silent() {
        return None;
    }
    insist(conn, question)
}

/// Like [`ask`], for a question that does something as well: the X server gets it in any case, only later if
/// it does not answer.
pub(super) fn insist<T: Send + 'static>(
    conn: &Arc<RustConnection>,
    question: impl FnOnce(&Arc<RustConnection>) -> T + Send + 'static,
) -> Option<T> {
    let silent = conn.stream().is_silent();
    let connection = conn.clone();
    let answer = conn.stream().questions.put(move || question(&connection));
    if silent {
        return None;
    }
    answer.recv_timeout(ANSWER_WAIT).ok()
}

/// Lets further questions go unanswered right away, until the X server answers this one.
pub(super) fn probe(conn: &Arc<RustConnection>) {
    let connection = conn.clone();
    conn.stream()
        .questions
        .put(move || connection.get_input_focus().map(|cookie| cookie.reply()).is_ok());
}

/// The error for a question without an answer
pub(super) fn no_answer() -> ConnectionError {
    ConnectionError::IoError(ErrorKind::TimedOut.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Read, os::unix::net::UnixStream, time::Instant};

    fn stream() -> (PatientStream, UnixStream) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let stream = DefaultStream::from_unix_stream(ours).unwrap().0;
        (PatientStream::new(stream, None).unwrap(), theirs)
    }

    #[test]
    fn requests_nobody_reads_are_kept_in_order() {
        let (stream, mut server) = stream();
        let start = Instant::now();
        let requests = (0..400_000u32).flat_map(u32::to_ne_bytes).collect::<Vec<_>>();
        for request in requests.chunks(500) {
            stream.poll(PollMode::ReadAndWritable).unwrap();
            assert_eq!(stream.write(request, &mut Vec::new()).unwrap(), request.len());
        }
        assert!(start.elapsed() < Duration::from_secs(5));

        let mut received = vec![0; requests.len()];
        server.read_exact(&mut received).unwrap();
        assert!(received == requests);
        // and what comes later is sent as well
        stream.write(b"more", &mut Vec::new()).unwrap();
        let mut more = [0; 4];
        server.read_exact(&mut more).unwrap();
        assert_eq!(&more, b"more");
    }

    #[test]
    fn too_many_requests_nobody_reads_close_the_connection() {
        let (stream, _server) = stream();
        let request = vec![0; 1024 * 1024];
        let sent = (0..64).take_while(|_| stream.write(&request, &mut Vec::new()).is_ok());
        assert!((32..=33).contains(&sent.count()));
        assert!(stream.write(b"more", &mut Vec::new()).is_err());
        // whoever reads the events is told
        stream.poll(PollMode::Readable).unwrap();
        assert_eq!(stream.read(&mut [0; 4], &mut Vec::new()).unwrap(), 0);
    }

    #[test]
    fn a_connection_that_is_closed_ends_a_wait() {
        let (stream, _server) = stream();
        thread::scope(|threads| {
            let reader = threads.spawn(|| {
                stream.poll(PollMode::Readable).unwrap();
                stream.read(&mut [0; 4], &mut Vec::new()).unwrap()
            });
            stream.close();
            assert_eq!(reader.join().unwrap(), 0);
        });
    }

    #[test]
    fn a_keymap_event_a_client_sent_looks_like_the_servers() {
        const SENT_KEYMAP: u8 = KEYMAP_NOTIFY_EVENT | 0x80;
        let packet = |kind: u8, extra: u32| {
            // Whatever is not the begin of a packet stays
            let mut packet = vec![SENT_KEYMAP; 32 + 4 * extra as usize];
            packet[0] = kind;
            if extra > 0 {
                packet[4..8].copy_from_slice(&extra.to_ne_bytes());
            }
            packet
        };
        let mut setup = vec![SENT_KEYMAP; 8 + 4 * 5];
        setup[6..8].copy_from_slice(&5u16.to_ne_bytes());
        let mut sent = setup.clone();
        let mut expected = setup;
        for (kind, extra, read_as) in [
            (KEYMAP_NOTIFY_EVENT, 0, KEYMAP_NOTIFY_EVENT),
            (SENT_KEYMAP, 0, KEYMAP_NOTIFY_EVENT),
            (1, 9, 1),
            (SENT_KEYMAP, 0, KEYMAP_NOTIFY_EVENT),
            (0, 0, 0),
            (GE_GENERIC_EVENT, 3, GE_GENERIC_EVENT),
            (GE_GENERIC_EVENT | 0x80, 2, GE_GENERIC_EVENT | 0x80),
            (SENT_KEYMAP, 0, KEYMAP_NOTIFY_EVENT),
            (33 | 0x80, 0, 33 | 0x80),
            (SENT_KEYMAP, 0, KEYMAP_NOTIFY_EVENT),
        ] {
            sent.extend(packet(kind, extra));
            expected.extend(packet(read_as, extra));
        }
        // However it is cut into pieces
        for size in [1, 2, 3, 7, 8, 9, 31, 32, 33, 100, sent.len()] {
            let mut read = sent.clone();
            let mut packets = Packets::default();
            read.chunks_mut(size).for_each(|piece| packets.follow(piece));
            assert!(read == expected, "pieces of {size}");
        }
    }

    #[test]
    fn questions_are_answered_in_order() {
        let questions = Questions::new().unwrap();
        let (go, wait) = mpsc::channel::<()>();
        let first = questions.put(move || wait.recv().is_ok());
        let second = questions.put(|| 2);
        assert!(first.recv_timeout(Duration::from_millis(20)).is_err());
        assert_eq!(questions.unanswered.load(Ordering::Acquire), 2);
        go.send(()).unwrap();
        assert_eq!((first.recv(), second.recv()), (Ok(true), Ok(2)));
        assert_eq!(questions.unanswered.load(Ordering::Acquire), 0);
    }
}
