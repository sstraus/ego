//! contract for story 047-c3e7's interactive compaction boundary.
//!
//! `/compact` is a host-owned session command. It must not enter the normal
//! prompt ingress, which owns ordinary user turns and their queue.

use ego_cli::catalogue::Listing;
use ego_cli::repl::actions::{ActionId, ActionRegistry, Availability, Dispatch, InputOrigin};

// Catches: the typed compact command taking the ordinary prompt route.
#[test]
fn compact_is_a_typed_host_command_and_never_prompt_text() {
    let registry = ActionRegistry::final_surface();
    let submission = registry.submit("/compact", InputOrigin::Typed);
    assert_eq!(
        registry.classify(submission),
        Dispatch::Action(ActionId::Compact)
    );
    assert_eq!(
        registry.route(ActionId::Compact, false),
        Dispatch::Immediate
    );
}

// Catches: dispatch starting compaction while pending work is still active.
#[test]
fn compact_availability_remains_disabled_until_pending_work_is_consumed() {
    let registry =
        ActionRegistry::final_surface().with_availability(ActionId::Compact, Availability::Busy);
    assert_eq!(
        registry.dispatch(ActionId::Compact, &registry.snapshot()),
        Dispatch::Refused {
            reason: "ego is busy; wait for the current work to finish"
        }
    );
    registry.set_availability(ActionId::Compact, Availability::Enabled);
    assert_eq!(
        registry.dispatch(ActionId::Compact, &registry.snapshot()),
        Dispatch::Immediate
    );
}

#[test]
fn ephemeral_source_refuses_to_dispatch_compaction() {
    let registry = ActionRegistry::final_surface().with_availability(
        ActionId::Compact,
        Availability::Disabled {
            owner: "compaction requires a durable source session",
        },
    );
    assert_eq!(
        registry.dispatch(ActionId::Compact, &registry.snapshot()),
        Dispatch::Refused {
            reason: "action is no longer available",
        }
    );
}

// Catches: a catalogue producer omitting or writing the wrong wire version.
#[test]
fn compaction_catalogue_publication_uses_catalogue_schema_v3() {
    let wire = serde_json::to_value(Listing::of(&[])).expect("catalogue JSON");
    assert_eq!(wire, serde_json::json!({"v": 3, "sessions": []}));
}
