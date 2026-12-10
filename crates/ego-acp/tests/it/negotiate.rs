//! The supported ACP version floor and ceiling.

use agent_client_protocol_schema::ProtocolVersion;
use ego_acp::negotiate::{SERVED, VersionRefusal, negotiate};

// Catches: v2 never selected, or the draft handed out for a newer ask.
#[test]
fn each_ask_gets_the_newest_served_version_at_or_below_it() {
    assert_eq!(SERVED, [ProtocolVersion::V1, ProtocolVersion::V2]);
    for (wanted, answered) in [(1u16, 1u16), (2, 2), (3, 2), (65535, 2)] {
        assert_eq!(
            negotiate(ProtocolVersion::from(wanted)),
            Ok(ProtocolVersion::from(answered)),
            "asked for {wanted}"
        );
    }
    assert_eq!(
        negotiate(ProtocolVersion::V0),
        Err(VersionRefusal {
            wanted: ProtocolVersion::V0
        })
    );
}
