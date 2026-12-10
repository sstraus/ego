use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use portable_pty::ExitStatus;

use super::{PtySession, PtyWriter};
use crate::cli::{CliProgram, Ego};

/// How long the live-terminal suite gives the child to make progress.
///
/// One name for what was ten copies of the same eight seconds. Each use is a
/// liveness bailout and none is a pass condition: a wait that expires panics,
/// and the one deadline that does not — the post-EOF exit wait — kills the
/// child and then asserts on a status a killed child cannot have. So the value
/// only decides how long a genuine hang takes to become legible, and raising
/// it cannot turn a failing run green.
///
/// The gap it must clear is the child's, measured while the whole workspace's
/// test binaries run at once rather than on an idle machine. Eight seconds was
/// the idle figure: `live_surface_esc_expedites_sampling_once_and_reports_interrupt_state`
/// passes alone and failed under `cargo test --workspace` having seen only the
/// two idle prompt renders, on a startup gap rather than on anything it
/// asserts.
pub const PROGRESS_DEADLINE: Duration = Duration::from_secs(60);

impl PtySession {
    pub fn start<P: CliProgram>(
        ego: &Ego<P>,
        rows: u16,
        cols: u16,
        screen: Option<(u16, u16)>,
    ) -> (Self, PtyWriter, mpsc::Receiver<Vec<u8>>) {
        Self::start_command(ego.pty_command(), rows, cols, screen)
    }

    pub fn start_command(
        command: portable_pty::CommandBuilder,
        rows: u16,
        cols: u16,
        screen: Option<(u16, u16)>,
    ) -> (Self, PtyWriter, mpsc::Receiver<Vec<u8>>) {
        Self::start_command_with_cursor_replies(command, rows, cols, screen, None)
    }

    pub fn start_command_with_cursor_replies(
        command: portable_pty::CommandBuilder,
        rows: u16,
        cols: u16,
        screen: Option<(u16, u16)>,
        cursor_replies: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> (Self, PtyWriter, mpsc::Receiver<Vec<u8>>) {
        Self::spawn(
            command,
            (rows, cols),
            screen.map(|size| Arc::new(Mutex::new(size))),
            cursor_replies,
            |reader, _| reader,
        )
    }

    pub fn quit(self, input: PtyWriter) -> ExitStatus {
        self.finish(input, PROGRESS_DEADLINE, &[])
    }
}
