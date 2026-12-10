use crate::config::Mode;

/// Native path reach after canonical root lookup and the independent floors.
/// The resulting admission still goes through explicit denies and settlement.
#[derive(Clone, Copy)]
pub(super) enum PathClass {
    ClosedPath,
    BroadRead,
    ProtectedWrite,
    ConfinedWrite,
    AdaptiveWrite,
    UnrestrictedWrite,
    BroadMaintenance,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Decision {
    Allow,
    Ask,
    AllowWithRootOffer,
    RefuseBoundary,
    RefuseMode,
}

impl PathClass {
    pub(super) const fn decision(self, mode: Mode) -> Decision {
        use Decision::{Allow, AllowWithRootOffer, Ask, RefuseBoundary, RefuseMode};

        // Columns: Plan, Default, Auto, Edits, Yolo.
        let row = match self {
            Self::ClosedPath | Self::ProtectedWrite => [RefuseBoundary; 5],
            Self::BroadRead => [Allow; 5],
            Self::ConfinedWrite => [RefuseMode, Ask, Ask, Ask, RefuseBoundary],
            Self::AdaptiveWrite => [RefuseMode, Ask, Ask, Ask, AllowWithRootOffer],
            Self::UnrestrictedWrite => [RefuseMode, Ask, Ask, Ask, Allow],
            Self::BroadMaintenance => [RefuseMode, Ask, Ask, Ask, Ask],
        };
        row[match mode {
            Mode::Plan => 0,
            Mode::Default => 1,
            Mode::Auto => 2,
            Mode::Edits => 3,
            Mode::Yolo => 4,
        }]
    }
}
