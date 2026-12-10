//! Shared declaration for typed extension routes and their wire advertisement.

use agent_client_protocol_schema::ProtocolVersion;
use serde_json::json;

use ego_acp::ns;

use ego_acp::wire::{AcpCompactRequest, AcpHoldRequest, AcpRetryRequest, AcpSteerRequest};

// Method types remain the wire-name authority; only steering is v1-only.
const ROUTES: &[(CapabilityField, &str, bool)] = &[
    (CapabilityField::Steer, AcpSteerRequest::METHOD, false),
    (CapabilityField::Retry, AcpRetryRequest::METHOD, true),
    (CapabilityField::Compact, AcpCompactRequest::METHOD, true),
    (
        CapabilityField::Pause,
        AcpHoldRequest::<false>::METHOD,
        true,
    ),
    (
        CapabilityField::Resume,
        AcpHoldRequest::<true>::METHOD,
        true,
    ),
];

/// Optional backend ports that serve extension methods.
#[derive(Clone, Copy)]
pub(in crate::serve) struct ExtensionPorts {
    pub compaction: bool,
    pub lifecycle: bool,
}

/// Append capabilities for the extension routes served by this backend.
pub(in crate::serve) fn extension_capabilities(
    version: ProtocolVersion,
    ports: ExtensionPorts,
    meta: &mut ns::Meta,
) {
    for &(field, method, v2) in ROUTES {
        if version == ProtocolVersion::V1 || (v2 && version == ProtocolVersion::V2) {
            field.advertise(version, ports, meta, method);
        }
    }
}

#[derive(Clone, Copy)]
enum CapabilityField {
    Steer,
    Retry,
    Compact,
    Pause,
    Resume,
}

impl CapabilityField {
    fn advertise(
        self,
        version: ProtocolVersion,
        ports: ExtensionPorts,
        meta: &mut ns::Meta,
        method: &str,
    ) {
        match self {
            Self::Steer => ns::set(
                meta,
                "steer",
                json!({
                    "version": 1, "method": method, "contentTypes": ["text", "image"]
                }),
            ),
            Self::Retry => ns::set(meta, "retry", json!({"version": 1, "method": method})),
            Self::Compact if ports.compaction => {
                let mut compact = json!({"version": 1, "method": method});
                if version == ProtocolVersion::V2 {
                    compact["update"] = json!("compaction_update");
                }
                ns::set(meta, "compact", compact);
            }
            Self::Pause | Self::Resume if ports.lifecycle => {
                let hold = meta.entry(ns::key("hold")).or_insert_with(|| {
                    if version == ProtocolVersion::V2 {
                        json!({
                            "version": 1,
                            "stopReason": ns::PAUSED,
                            "update": "session_info_update",
                            "field": ns::field("hold"),
                        })
                    } else {
                        json!({"version": 1})
                    }
                });
                let field = match self {
                    Self::Pause => "pause",
                    _ => "resume",
                };
                hold[field] = json!(method);
            }
            Self::Compact | Self::Pause | Self::Resume => {}
        }
    }
}
