use futures::executor::block_on;

use super::*;
use crate::permit::{Confinement, ReadPerimeter, RunConfinement};

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum Outcome {
    ReadAllowed,
    WriteAllowed,
    WriteAllowedWithRootOffer,
    RootQuestion,
    OwnerMaintenance,
    OutsideRefusal,
    ModeRefusal,
}

#[test]
fn policy_decision_outside_path_by_mode() {
    use Confinement::{Adaptive, Off, Ro, Workspace};
    use Outcome::*;

    let base = std::fs::canonicalize(env!("CARGO_MANIFEST_DIR")).unwrap();
    let workspace = CanonPath::new(base.join("src"));
    let ordinary = base.join("outside-path.txt");
    let maintenance = base.join("AGENTS.md");
    let protected = base.join(".ssh").join("id_rsa");
    let non_file_control = base.join("Cargo.toml").join("AGENTS.md");

    // Plan, Default, Auto, Edits, Yolo. Expectations are for the policy engine
    // and its root-offer target, before any human answer or OS operation.
    let cases = [
        (Workspace, &ordinary, false, [OutsideRefusal; 5]),
        (Adaptive, &ordinary, false, [ReadAllowed; 5]),
        (Off, &ordinary, false, [ReadAllowed; 5]),
        (Ro, &ordinary, true, [OutsideRefusal; 5]),
        (Off, &protected, true, [OutsideRefusal; 5]),
        (Off, &non_file_control, true, [OutsideRefusal; 5]),
        (
            Workspace,
            &ordinary,
            true,
            [
                ModeRefusal,
                RootQuestion,
                RootQuestion,
                RootQuestion,
                OutsideRefusal,
            ],
        ),
        (
            Workspace,
            &maintenance,
            true,
            [
                ModeRefusal,
                OwnerMaintenance,
                OwnerMaintenance,
                OwnerMaintenance,
                OutsideRefusal,
            ],
        ),
        (
            Adaptive,
            &ordinary,
            true,
            [
                ModeRefusal,
                RootQuestion,
                RootQuestion,
                RootQuestion,
                WriteAllowedWithRootOffer,
            ],
        ),
        (
            Off,
            &ordinary,
            true,
            [
                ModeRefusal,
                RootQuestion,
                RootQuestion,
                RootQuestion,
                WriteAllowed,
            ],
        ),
        (
            Adaptive,
            &maintenance,
            true,
            [
                ModeRefusal,
                OwnerMaintenance,
                OwnerMaintenance,
                OwnerMaintenance,
                OwnerMaintenance,
            ],
        ),
        (
            Off,
            &maintenance,
            true,
            [
                ModeRefusal,
                OwnerMaintenance,
                OwnerMaintenance,
                OwnerMaintenance,
                OwnerMaintenance,
            ],
        ),
    ];
    let modes = [
        Mode::Plan,
        Mode::Default,
        Mode::Auto,
        Mode::Edits,
        Mode::Yolo,
    ];
    for (confinement, path, write, expected) in cases {
        let confinement = RunConfinement::new(confinement, false, workspace.clone()).unwrap();
        for (mode, expected) in modes.into_iter().zip(expected) {
            let engine = PolicyEngine::new(workspace.clone(), mode, Ruleset::default())
                .with_read_perimeter(ReadPerimeter::from_confinement(&confinement));
            let target = CanonPath::new(path.as_path());
            let op = if write {
                Op::Write {
                    path: target,
                    change: Change::Whole(b"changed".to_vec()),
                }
            } else {
                Op::Read { path: target }
            };
            let call = PreparedCall::new(if write { "write" } else { "read" }, op);
            let actual = match engine.classify(call) {
                Classification::Settled(Err(PolicyDenied::OutsideWorkspace { .. })) => {
                    OutsideRefusal
                }
                Classification::Settled(Err(PolicyDenied::ModeForbids { .. })) => ModeRefusal,
                Classification::Ask(pending) => {
                    let root_offer = engine.outside_write_target(pending.call()).is_some();
                    let maintenance = pending.request().requires_explicit_answer();
                    match block_on(engine.settle(pending)) {
                        Resolution::Settled(Ok(_)) if !write => ReadAllowed,
                        Resolution::Settled(Ok(_)) if root_offer => WriteAllowedWithRootOffer,
                        Resolution::Settled(Ok(_)) => WriteAllowed,
                        Resolution::Ask(_) if root_offer && maintenance => OwnerMaintenance,
                        Resolution::Ask(_) if root_offer => RootQuestion,
                        _ => panic!("unexpected mode settlement"),
                    }
                }
                _ => panic!("unexpected classification"),
            };
            assert_eq!(
                actual,
                expected,
                "{:?}, {mode:?}, {path:?}",
                confinement.level()
            );
        }
    }
}
