use ego_acp_durable::project::{project_v1, project_v2};
use ego_core::event::id::{ItemId, TurnId};
use ego_core::public::{ItemKind, PublicEvent};

// Catches: version-specific tool cards that render an edit, fetch, or search
// as another kind, or mistake a foreign tool for a builtin.
#[test]
fn acp_tool_projection_uses_standard_kinds_in_both_versions() {
    for (name, kind) in [
        ("notebook_edit", "edit"),
        ("web_fetch", "fetch"),
        ("web_search", "search"),
        ("web_search_external", "search"),
        ("mcp__test__web_fetch", "other"),
    ] {
        let event = PublicEvent::ItemStarted {
            turn: TurnId::new(),
            item: ItemId::new(),
            kind: ItemKind::Tool,
            name: Some(name.to_owned()),
            text: Some("{}".to_owned()),
        };
        let v1 = serde_json::to_value(project_v1(&event).expect("v1 tool call")).unwrap();
        let v2 = serde_json::to_value(project_v2(&event).expect("v2 tool call")).unwrap();
        let v1_kind = (kind != "other").then_some(kind);
        assert_eq!(v1["kind"].as_str(), v1_kind, "{name} in v1: {v1}");
        assert_eq!(v2["kind"], kind, "{name} in v2: {v2}");
    }
}
