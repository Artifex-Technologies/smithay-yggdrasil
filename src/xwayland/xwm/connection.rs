//! The window manager's connection to Xwayland, on which an X server that hangs does not hold up the compositor
//!
//! The compositor's loop waits for an answer for [`ANSWER_WAIT`] at most (see [`ask`]). What the events need to
//! be handled is fetched on the thread that reads them (see [`events`](super::events)).
//!
//! Only `X11Wm::start_wm` still waits for as long as it takes. (And whatever needs a new id, once x11rb used up
//! the range of the connection: about two million of them.)

use std::{
    io::{ErrorKind, Result as IoResult},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use rustix::net::Shutdown;
use x11rb::{
    errors::ConnectionError,
    protocol::xproto::ConnectionExt as _,
    rust_connection::{DefaultStream, PollMode, Stream},
    utils::RawFdContainer,
};

pub(super) type RustConnection = x11rb::rust_connection::RustConnection<PatientStream>;

/// How long the compositor waits for the answer to a question
const ANSWER_WAIT: Duration = Duration::from_millis(100);

/// The stream to the X server, with the thread that waits for answers
#[derive(Debug)]
pub(super) struct PatientStream {
    stream: DefaultStream,
    questions: Questions,
}

impl PatientStream {
    pub(super) fn new(stream: DefaultStream) -> IoResult<Self> {
        let questions = Questions::new()?;
        Ok(PatientStream { stream, questions })
    }

    /// Closes the connection. Whoever waits for something on it gets an error.
    pub(super) fn close(&self) {
        let _ = rustix::net::shutdown(&self.stream, Shutdown::Both);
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

impl Stream for PatientStream {
    fn poll(&self, mode: PollMode) -> IoResult<()> {
        self.stream.poll(mode)
    }

    fn read(&self, buf: &mut [u8], fd_storage: &mut Vec<RawFdContainer>) -> IoResult<usize> {
        self.stream.read(buf, fd_storage)
    }

    fn write(&self, buf: &[u8], fds: &mut Vec<RawFdContainer>) -> IoResult<usize> {
        self.stream.write(buf, fds)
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
    use std::os::unix::net::UnixStream;

    fn stream() -> (PatientStream, UnixStream) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let stream = DefaultStream::from_unix_stream(ours).unwrap().0;
        (PatientStream::new(stream).unwrap(), theirs)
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
