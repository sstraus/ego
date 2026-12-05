//! What `initialize` advertises for a durable connection.

use super::*;
use agent_client_protocol_schema::v2;

/// What `durable_agent_with_compaction` puts in its `initialize` answer.
///
/// Exposed so a local surface can say what this build advertises without
/// connecting to it. Story 092 is why: TUICommander read the pause extension
/// as two separately versioned entries while this crate publishes one `hold`
/// naming both methods, and because nothing local could report the shape, the
/// only way to find the mismatch was to run a second implementation and watch
/// it fail.
///
/// `true, true` is a fact of the signature it mirrors and not a guess:
/// [`durable_agent_with_compaction`] takes `compaction` and `lifecycle` as
/// plain `Arc`s rather than `Option`s, so it passes `Some` for both on every
/// path there is.
pub fn durable_advertisement() -> v1::AgentCapabilities {
    capabilities(true, true, true, true)
}

pub(crate) fn capabilities(
    compaction: bool,
    lifecycle: bool,
    fork: bool,
    audio: bool,
) -> v1::AgentCapabilities {
    let capabilities = v1::AgentCapabilities::new()
        .load_session(lifecycle)
        // `image` is a statement about this protocol surface: an image block
        // sent here is decoded, bounded and published like an `--attach` would
        // be. It is deliberately not a promise about the model a session ends
        // up on, which `initialize` cannot know — no session exists yet, and a
        // session can change model mid-flight. A model that takes no pictures
        // still refuses, with its own name in the sentence.
        .prompt_capabilities(
            v1::PromptCapabilities::new()
                .image(true)
                // `audio` is true only when every selectable model takes audio: a
                // block the advertisement invites must reach a model that reads it.
                .audio(lifecycle && audio)
                .embedded_context(true),
        )
        .mcp_capabilities(v1::McpCapabilities::new().http(true).sse(true).acp(true));
    let capabilities = if lifecycle {
        capabilities.session_capabilities(
            v1::SessionCapabilities::new()
                .list(v1::SessionListCapabilities::new())
                .delete(
                    v1::SessionDeleteCapabilities::new()
                        .meta(ego_acp::ns::one("force", serde_json::json!(true))),
                )
                // Unstable: only to a client that declared the feature.
                .fork(fork.then(|| {
                    v1::SessionForkCapabilities::new()
                        .meta(ego_acp::ns::one("atMessage", serde_json::json!(true)))
                }))
                .resume(v1::SessionResumeCapabilities::new())
                .close(v1::SessionCloseCapabilities::new()),
        )
    } else {
        capabilities
    };
    // Built entry by entry rather than as one literal, so an extension is
    // advertised exactly when the port that serves it exists. A host that
    // negotiated a build with lifecycle and no compaction is told about
    // `_it.straus.ego/pause` and not `_it.straus.ego/compact`, which is the truth; a single
    // literal gated on one flag would have made the two stand or fall
    // together and one of the two claims would always be a lie.
    let mut ego = ego_acp::ns::Meta::new();
    ego.insert(ego_acp::ns::key("childActivity"), serde_json::json!({"version":1,"update":"session_info_update","field":"_meta[it.straus.ego/childActivity]"}));
    ego.insert(ego_acp::ns::key("steer"),
        serde_json::json!({"version": 1, "method": "_it.straus.ego/steer", "contentTypes": ["text", "image"]}),
    );
    ego.insert(
        ego_acp::ns::key("retry"),
        serde_json::json!({"version": 1, "method": "_it.straus.ego/retry"}),
    );
    if compaction {
        ego.insert(
            ego_acp::ns::key("compact"),
            serde_json::json!({"version": 1, "method": "_it.straus.ego/compact"}),
        );
        // A prompt past the threshold compacts in process; this update names the successor.
        ego.insert(ego_acp::ns::key("compacted"),
            serde_json::json!({"version": 1, "update": "session_info_update", "field": "_meta[it.straus.ego/compacted]"}),
        );
    }
    if lifecycle {
        ego.insert(
            ego_acp::ns::key("hold"),
            serde_json::json!({
                "version": 1,
                "pause": "_it.straus.ego/pause",
                "resume": "_it.straus.ego/resume",
            }),
        );
    }
    if ego.is_empty() {
        return capabilities;
    }
    capabilities.meta(ego)
}

/// The v2 `capabilities.session.prompt` advertisement. The single source of
/// both the `initialize` answer and the refusal of a block type it leaves
/// out ([`unadvertised_block_v2`]), so the two cannot drift.
///
/// `audio` follows the v1 rule: only when every selectable model takes audio.
pub(crate) fn prompt_capabilities_v2(audio: bool) -> v2::PromptCapabilities {
    v2::PromptCapabilities::new()
        .image(v2::PromptImageCapabilities::new())
        .audio(audio.then(v2::PromptAudioCapabilities::new))
        .embedded_context(v2::PromptEmbeddedContextCapabilities::new())
}

/// The type of the first prompt block that `advertised` does not admit.
///
/// Text and resource links are baseline. Every other type needs its prompt
/// capability; a type this build does not know (`skill` included, as it is
/// never advertised) is refused the same way.
pub(crate) fn unadvertised_block_v2(
    advertised: &v2::PromptCapabilities,
    blocks: &[v2::ContentBlock],
) -> Option<String> {
    blocks.iter().find_map(|block| {
        let (name, admitted) = match block {
            v2::ContentBlock::Text(_) | v2::ContentBlock::ResourceLink(_) => return None,
            v2::ContentBlock::Image(_) => ("image", advertised.image.is_some()),
            v2::ContentBlock::Audio(_) => ("audio", advertised.audio.is_some()),
            v2::ContentBlock::Resource(_) => ("resource", advertised.embedded_context.is_some()),
            v2::ContentBlock::Other(other) => (other.type_.as_str(), false),
            _ => ("unknown", false),
        };
        (!admitted).then(|| name.to_owned())
    })
}

/// Which optional ports a v2 connection has, for [`extensions_v2`].
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct V2Ports {
    pub(crate) compaction: bool,
    pub(crate) lifecycle: bool,
    pub(crate) profiles: bool,
    pub(crate) trust: bool,
    pub(crate) rate_limits: bool,
}

/// The ego extensions a v2 `initialize` advertises in `capabilities._meta`,
/// one namespaced entry per extension with its version, each present exactly
/// when the port that serves it exists.
///
/// Only what the standard has no form for is here. Child activity, automatic
/// compaction, the read-only upload directory and steering are standard on v2
/// (`subagent_update`, `compaction_update`, `additionalDirectories`, a prompt
/// queued during work) and are not advertised.
pub(crate) fn extensions_v2(ports: V2Ports) -> ego_acp::ns::Meta {
    let info = |field: &str| serde_json::json!({"version": 1, "update": "session_info_update", "field": format!("_meta[it.straus.ego/{field}]")});
    let mut ego = ego_acp::ns::Meta::new();
    ego.insert(
        ego_acp::ns::key("retry"),
        serde_json::json!({"version": 1, "method": "_it.straus.ego/retry"}),
    );
    ego.insert(ego_acp::ns::key("providerRetry"), info("providerRetry"));
    if ports.compaction {
        ego.insert(
            ego_acp::ns::key("compact"),
            serde_json::json!({"version": 1, "method": "_it.straus.ego/compact", "update": "compaction_update"}),
        );
    }
    if ports.lifecycle {
        ego.insert(
            ego_acp::ns::key("hold"),
            serde_json::json!({
                "version": 1,
                "pause": "_it.straus.ego/pause",
                "resume": "_it.straus.ego/resume",
                "stopReason": crate::project::PAUSED_STOP_REASON,
                "update": "session_info_update",
                "field": "_meta[it.straus.ego/hold]",
            }),
        );
        ego.insert(ego_acp::ns::key("goal"), info("objective"));
        ego.insert(
            ego_acp::ns::key("sessionInfo"),
            serde_json::json!({"version": 1, "fields": ["hold", "summary", "lineage"]}),
        );
        ego.insert(
            ego_acp::ns::key("inherited"),
            serde_json::json!({"version": 1}),
        );
    }
    let mut inputs = vec!["mcpRetry"];
    if ports.profiles {
        inputs.extend(["profile", "ceilingProfile"]);
    }
    if ports.trust {
        inputs.push("trust");
    }
    ego.insert(
        ego_acp::ns::key("sessionInputs"),
        serde_json::json!({"version": 1, "fields": inputs}),
    );
    if ports.rate_limits {
        ego.insert(ego_acp::ns::key("rateLimits"), info("rateLimits"));
    }
    ego
}
