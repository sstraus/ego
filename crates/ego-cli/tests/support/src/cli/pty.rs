//! Shared PTY transport for real CLI tests.

use std::{
    io::{self, Read, Write},
    sync::{Arc, Mutex, atomic::AtomicBool, mpsc},
    thread,
    time::{Duration, Instant},
};

mod live_session;

pub use live_session::PROGRESS_DEADLINE;

use portable_pty::{ExitStatus, NativePtySystem, PtySize, PtySystem};

pub const DSR_RESPONSE: &[u8] = b"\x1b[4;1R";
pub const DSR_QUERY: &[u8] = b"\x1b[6n";
pub enum WriteRequest {
    Bytes(Vec<u8>),
    Flush,
}

pub struct PtyWriter {
    pub sender: mpsc::SyncSender<WriteRequest>,
}

impl Write for PtyWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.sender
            .send(WriteRequest::Bytes(bytes.to_vec()))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "PTY writer stopped"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.sender
            .send(WriteRequest::Flush)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "PTY writer stopped"))
    }
}

/// Own the child and terminal threads while a scenario drives the I/O.
pub struct PtySession {
    pub child: Box<dyn portable_pty::Child + Send + Sync>,
    pub master: Box<dyn portable_pty::MasterPty + Send>,
    pub(super) reader_join: thread::JoinHandle<()>,
    pub(super) writer_join: thread::JoinHandle<()>,
}

impl PtySession {
    /// Adopt a fixture that decorates the raw terminal reader or writer.
    pub fn from_parts(
        child: Box<dyn portable_pty::Child + Send + Sync>,
        pair: portable_pty::PtyPair,
        reader_join: thread::JoinHandle<()>,
        writer_join: thread::JoinHandle<()>,
    ) -> Self {
        Self {
            child,
            master: pair.master,
            reader_join,
            writer_join,
        }
    }

    pub fn spawn(
        command: portable_pty::CommandBuilder,
        (rows, cols): (u16, u16),
        screen: Option<Arc<Mutex<(u16, u16)>>>,
        cursor_replies: Option<Arc<AtomicBool>>,
        wrap_reader: impl FnOnce(
            Box<dyn Read + Send>,
            mpsc::SyncSender<WriteRequest>,
        ) -> Box<dyn Read + Send>,
    ) -> (Self, PtyWriter, mpsc::Receiver<Vec<u8>>) {
        let pair = NativePtySystem::default()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("pty");
        let child = pair.slave.spawn_command(command).expect("spawn");
        drop(pair.slave);
        let master = pair.master;
        let (input, responder, writer_join) =
            writer_owner_with_cursor_replies(master.take_writer().expect("writer"), cursor_replies);
        let reader = wrap_reader(
            master.try_clone_reader().expect("reader"),
            responder.clone(),
        );
        let (reader, reader_join) = stream_with_resizable_screen(reader, responder, screen);
        (
            Self {
                child,
                master,
                reader_join,
                writer_join,
            },
            input,
            reader,
        )
    }

    pub fn finish(self, input: PtyWriter, deadline: Duration, transcript: &[u8]) -> ExitStatus {
        let Self {
            child,
            master,
            reader_join,
            writer_join,
        } = self;
        let status = super::wait_pty_child(child, deadline, transcript)
            .unwrap_or_else(|diagnostic| panic!("{diagnostic}"));
        drop(input);
        drop(master);
        join_io(reader_join, writer_join);
        status
    }
}

pub fn join_io(reader: thread::JoinHandle<()>, writer: thread::JoinHandle<()>) {
    reader.join().expect("reader thread");
    writer.join().expect("writer thread");
}

pub fn writer_owner(
    writer: Box<dyn Write + Send>,
) -> (
    PtyWriter,
    mpsc::SyncSender<WriteRequest>,
    thread::JoinHandle<()>,
) {
    writer_owner_with_cursor_replies(writer, None)
}

fn writer_owner_with_cursor_replies(
    mut writer: Box<dyn Write + Send>,
    cursor_replies: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> (
    PtyWriter,
    mpsc::SyncSender<WriteRequest>,
    thread::JoinHandle<()>,
) {
    let (sender, requests) = mpsc::sync_channel(32);
    let responder = sender.clone();
    let join = thread::spawn(move || {
        // portable-pty creates ConPTY with INHERIT_CURSOR. Its first report
        // completes the host startup handshake, before the child can run;
        // withholding application reports must not suppress that handshake.
        let mut native_host_report_pending = cfg!(windows);
        for request in requests {
            let result = match request {
                WriteRequest::Bytes(bytes) => {
                    let cursor_report = bytes.starts_with(b"\x1b[") && bytes.ends_with(b"R");
                    let native_host_report =
                        cursor_report && std::mem::take(&mut native_host_report_pending);
                    if cursor_report
                        && !native_host_report
                        && cursor_replies.as_ref().is_some_and(|enabled| {
                            !enabled.load(std::sync::atomic::Ordering::SeqCst)
                        })
                    {
                        continue;
                    }
                    writer.write_all(&bytes)
                }
                WriteRequest::Flush => writer.flush(),
            };
            if result.is_err() {
                break;
            }
        }
    });
    (PtyWriter { sender }, responder, join)
}

pub fn stream(
    reader: Box<dyn Read + Send>,
    dsr_responder: mpsc::SyncSender<WriteRequest>,
) -> (mpsc::Receiver<Vec<u8>>, thread::JoinHandle<()>) {
    stream_with_screen(reader, dsr_responder, None)
}

pub fn stream_with_screen(
    reader: Box<dyn Read + Send>,
    dsr_responder: mpsc::SyncSender<WriteRequest>,
    screen_size: Option<(u16, u16)>,
) -> (mpsc::Receiver<Vec<u8>>, thread::JoinHandle<()>) {
    stream_with_resizable_screen(
        reader,
        dsr_responder,
        screen_size.map(|size| Arc::new(Mutex::new(size))),
    )
}

/// [`stream_with_screen`] whose emulated screen follows `screen_size`, so the
/// cursor reports stay true after the test resizes the PTY.
pub fn stream_with_resizable_screen(
    reader: Box<dyn Read + Send>,
    dsr_responder: mpsc::SyncSender<WriteRequest>,
    screen_size: Option<Arc<Mutex<(u16, u16)>>>,
) -> (mpsc::Receiver<Vec<u8>>, thread::JoinHandle<()>) {
    let (sender, receiver) = mpsc::channel();
    let join = thread::spawn(move || {
        let mut reader = reader;
        let mut chunk = [0; 1024];
        let mut pending = Vec::new();
        #[cfg(windows)]
        let mut native_host_query_pending = true;
        let mut screen = screen_size.map(|size| {
            let (rows, cols) = *size.lock().expect("screen size lock");
            (vt100::Parser::new(rows, cols, 0), size)
        });
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(length) => {
                    if let Some((screen, size)) = &mut screen {
                        let (rows, cols) = *size.lock().expect("screen size lock");
                        if screen.screen().size() != (rows, cols) {
                            screen.screen_mut().set_size(rows, cols);
                        }
                        screen.process(&chunk[..length]);
                    }
                    pending.extend_from_slice(&chunk[..length]);
                    while let Some(index) = pending
                        .windows(DSR_QUERY.len())
                        .position(|window| window == DSR_QUERY)
                    {
                        pending.drain(..index + DSR_QUERY.len());
                        let response = screen.as_ref().map_or_else(
                            || DSR_RESPONSE.to_vec(),
                            |(screen, _)| {
                                let (row, col) = screen.screen().cursor_position();
                                super::cursor_report(row, col).into_bytes()
                            },
                        );
                        // The independent native producer accepts the actual
                        // initial first-row cursor, including in a one-row PTY.
                        // A clamped or fixed later-row reply would give ConPTY
                        // an origin different from this blank terminal model.
                        #[cfg(windows)]
                        let response = if std::mem::take(&mut native_host_query_pending) {
                            b"\x1b[1;1R".to_vec()
                        } else {
                            response
                        };
                        if dsr_responder.send(WriteRequest::Bytes(response)).is_err()
                            || dsr_responder.send(WriteRequest::Flush).is_err()
                        {
                            return;
                        }
                    }
                    if pending.len() > DSR_QUERY.len() - 1 {
                        let keep = DSR_QUERY.len() - 1;
                        pending.drain(..pending.len() - keep);
                    }
                    if sender.send(chunk[..length].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    (receiver, join)
}

/// Wait for an observed transcript state with one deadline for the whole wait.
/// Redraws append evidence; they never renew the progress budget.
pub fn wait_for_output(
    receiver: &mpsc::Receiver<Vec<u8>>,
    output: &mut Vec<u8>,
    budget: Duration,
    mut ready: impl FnMut(&[u8]) -> bool,
) -> Result<(), mpsc::RecvTimeoutError> {
    let deadline = Instant::now() + budget;
    while !ready(output) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(mpsc::RecvTimeoutError::Timeout);
        }
        output.extend(receiver.recv_timeout(remaining)?);
    }
    Ok(())
}

/// Read PTY chunks into the existing transcript until the rendered screen
/// reaches the named state. Parse incoming bytes once during the wait.
pub fn wait_for_screen(
    receiver: &mpsc::Receiver<Vec<u8>>,
    output: &mut Vec<u8>,
    (rows, cols): (u16, u16),
    budget: Duration,
    label: &str,
    mut ready: impl FnMut(&str) -> bool,
) -> String {
    let mut parser = vt100::Parser::new(rows, cols, 0);
    let mut parsed = 0;
    let result = wait_for_output(receiver, output, budget, |output| {
        parser.process(&output[parsed..]);
        parsed = output.len();
        ready(&parser.screen().contents())
    });
    let visible = parser.screen().contents();
    result
        .unwrap_or_else(|error| panic!("waiting for {label} failed: {error}; screen:\n{visible}"));
    visible
}
