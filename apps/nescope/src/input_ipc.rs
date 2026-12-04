use std::io::{self, Read};
use std::os::unix::io::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;

use calloop::{EventSource, Interest, Mode, Poll, PostAction, Readiness, Token, TokenFactory};

use crate::input::{IpcFrame, decode_ipc_frame, process_input, process_targeted_input};
use crate::state::NescopeState;

/// Decode and apply one length-delimited payload from the input IPC.
///
/// A v4 targeted frame focuses and injects into its window; an older frame
/// keeps its seat-wide meaning. A frame this build cannot decode is dropped
/// with a trace, never applied half-way.
pub fn dispatch_frame(payload: &[u8], state: &mut NescopeState) {
    match decode_ipc_frame(payload) {
        Some(IpcFrame::Targeted(targeted)) => process_targeted_input(targeted, state),
        Some(IpcFrame::Legacy(event)) => process_input(event, state),
        Some(IpcFrame::Ignored) => {
            tracing::trace!("a targeted frame was a text tap's release; nothing to inject")
        }
        None => tracing::trace!(
            len = payload.len(),
            "dropping an input IPC frame this build cannot decode"
        ),
    }
}

pub struct InputIpcSource {
    stream: UnixStream,
    buf: Vec<u8>,
}

impl InputIpcSource {
    pub fn connect(path: &str) -> io::Result<Self> {
        let stream = UnixStream::connect(path)?;
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            buf: Vec::new(),
        })
    }

    pub fn try_clone(&self) -> io::Result<UnixStream> {
        self.stream.try_clone()
    }
}

impl AsFd for InputIpcSource {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }
}

impl EventSource for InputIpcSource {
    type Event = Vec<u8>;
    type Metadata = ();
    type Ret = ();
    type Error = io::Error;

    fn process_events<F>(
        &mut self,
        _readiness: Readiness,
        _token: Token,
        mut callback: F,
    ) -> Result<PostAction, Self::Error>
    where
        F: FnMut(Self::Event, &mut Self::Metadata),
    {
        let mut tmp = [0u8; 4096];
        loop {
            match self.stream.read(&mut tmp) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "IPC socket closed",
                    ));
                }
                Ok(n) => {
                    self.buf.extend_from_slice(&tmp[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }

        while self.buf.len() >= 2 {
            let payload_len = u16::from_le_bytes([self.buf[0], self.buf[1]]) as usize;
            let frame_total = 2 + payload_len;
            if self.buf.len() < frame_total {
                break;
            }
            let payload = self.buf[2..frame_total].to_vec();
            self.buf.drain(..frame_total);
            callback(payload, &mut ());
        }

        Ok(PostAction::Continue)
    }

    fn register(&mut self, poll: &mut Poll, factory: &mut TokenFactory) -> calloop::Result<()> {
        unsafe { poll.register(self.as_fd(), Interest::READ, Mode::Level, factory.token()) }
    }

    fn reregister(&mut self, poll: &mut Poll, factory: &mut TokenFactory) -> calloop::Result<()> {
        poll.reregister(self.as_fd(), Interest::READ, Mode::Level, factory.token())
    }

    fn unregister(&mut self, poll: &mut Poll) -> calloop::Result<()> {
        poll.unregister(self.as_fd())
    }
}
