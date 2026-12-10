//! Single-writer integration state for transcript rows and ephemeral status.

use std::sync::Mutex;

use reedline::RepaintSignal;

use super::status::StatusLine;

#[derive(Debug, Default)]
struct PaintedSurface {
    status: Option<StatusLine>,
}

/// The sole logical writer for an interactive transcript and status row.
///
/// The terminal adapter may feed these operations into Reedline's existing
/// painter. This type deliberately requests neither alternate-screen nor
/// mouse mode, so an ephemeral status never changes transcript semantics.
#[derive(Debug)]
pub struct InteractivePainter {
    painted: Mutex<PaintedSurface>,
    repaint: Option<RepaintSignal>,
}

impl InteractivePainter {
    /// Build an ordinary inline painter.
    pub fn new() -> Self {
        Self {
            painted: Mutex::new(PaintedSurface::default()),
            repaint: None,
        }
    }

    /// Bind status replacement to Reedline's existing terminal owner.
    pub(crate) fn live(repaint: RepaintSignal) -> Self {
        Self {
            painted: Mutex::new(PaintedSurface::default()),
            repaint: Some(repaint),
        }
    }

    /// Replace the ephemeral status row without adding it to the transcript.
    pub fn paint_status(&self, status: StatusLine) {
        self.painted
            .lock()
            .expect("interactive painter lock")
            .status = Some(status);
        if let Some(repaint) = &self.repaint {
            repaint.request_repaint();
        }
    }

    /// Read the complete latest row for Reedline's prompt projection.
    pub(crate) fn current_status(&self) -> Option<StatusLine> {
        self.painted
            .lock()
            .expect("interactive painter lock")
            .status
            .clone()
    }

    /// Remove the native row while retaining the same Reedline owner.
    pub(crate) fn clear_status(&self) {
        self.painted
            .lock()
            .expect("interactive painter lock")
            .status = None;
        if let Some(repaint) = &self.repaint {
            repaint.request_repaint();
        }
    }
}

impl Default for InteractivePainter {
    fn default() -> Self {
        Self::new()
    }
}
