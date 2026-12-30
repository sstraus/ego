use super::*;
use ego_core::turn::{AdmittedToolSource, CapturedToolCatalogue, ToolCatalogueError};

struct NamedRead(&'static str);
impl TypedTool for NamedRead {
    type Params = ReadParams;
    fn name(&self) -> &str {
        self.0
    }
    fn description(&self) -> &str {
        "reads through a server"
    }
    fn prepare_typed(
        &self,
        params: ReadParams,
        ctx: &PrepareCtx<'_>,
    ) -> Result<PreparedCall, ToolError> {
        FakeReadTool.prepare_typed(params, ctx)
    }
    fn execute<'a, 'io>(
        &'a self,
        call: PreparedCall,
        io: &'a dyn GuardedIo<'io>,
    ) -> BoxFuture<'a, Result<ToolResult, ToolError>>
    where
        'io: 'a,
    {
        FakeReadTool.execute(call, io)
    }
}

#[derive(Clone, Copy)]
enum Server {
    Connected,
    Unconnected,
    Removed,
}
impl AdmittedToolSource for Server {
    fn capture(&self) -> Result<CapturedToolCatalogue, ToolCatalogueError> {
        let tools = match self {
            Self::Connected => vec![RegisteredTool::Effect(Arc::new(Typed(NamedRead("lookup"))))],
            Self::Unconnected | Self::Removed => vec![],
        };
        CapturedToolCatalogue::new("fixture", tools)
    }
    fn has_unconnected_server(&self) -> bool {
        matches!(self, Self::Unconnected)
    }
}

/// One Codex request body per generation; each server state is a new process
/// that resumes the same log. `own` names the ego tools of the first process
/// that the later ones no longer offer.
fn requests(
    scripts: Vec<Vec<AiEvent>>,
    servers: &[Server],
    own: &[&'static str],
) -> (Fixture, Vec<serde_json::Value>) {
    let fx = Fixture::new(scripts);
    for (process, server) in servers.iter().enumerate() {
        let mut gate = fx.gate.borrow_mut();
        let mut registry = vec![RegisteredTool::Effect(Arc::new(Typed(FakeReadTool)))];
        if process == 0 {
            registry.extend(
                own.iter()
                    .map(|name| RegisteredTool::Effect(Arc::new(Typed(NamedRead(name))))),
            );
        }
        let tools = Tools::from_registry_with_source(
            &registry,
            Arc::new(*server),
            ToolEffectPorts::new(
                &fx.fs,
                fx.process.as_ref(),
                &fx.evidence,
                Arc::new(NoResolver),
                Arc::new(NoHop),
                Arc::new(NoDuplex),
            ),
            CanonPath::new("/ws"),
        )
        .unwrap();
        let mut turn = TurnLoop::open(
            session(
                SessionState::replay(fx.store.events()),
                &fx.store,
                &fx.clock,
                &fx.sink,
                CancelToken::new(),
            ),
            model_for(&fx, &fx.generator, &mut gate),
            tools,
        );
        block_on(turn.run("continue")).unwrap();
    }
    let bodies = fx
        .generator
        .calls()
        .iter()
        .map(|request| {
            serde_json::from_slice(
                &ego_ai::wire::openai_codex_responses::request_body(request).unwrap(),
            )
            .unwrap()
        })
        .collect();
    (fx, bodies)
}

fn tool_names(body: &serde_json::Value) -> Vec<&str> {
    body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect()
}

// Catches: an MCP server that fails to connect on one resume changes `tools`
// twice, so the provider drops the reasoning made before it and during it.
#[test]
fn a_server_that_does_not_connect_on_resume_keeps_the_request_prefix() {
    let stop = || vec![AiEvent::Stop(StopReason::Stop)];
    let (fx, bodies) = requests(
        vec![
            stop(),
            vec![
                AiEvent::ToolCall {
                    call_id: "gone".into(),
                    name: "lookup".into(),
                    args: r#"{"path":"/ws/a"}"#.into(),
                },
                AiEvent::Stop(StopReason::ToolUse),
            ],
            stop(),
            stop(),
        ],
        &[Server::Connected, Server::Unconnected, Server::Connected],
        &[],
    );
    assert_eq!(bodies.len(), 4);
    assert_eq!(tool_names(&bodies[0]), ["read", "lookup"]);
    for pair in bodies.windows(2) {
        assert_eq!(pair[1]["tools"], pair[0]["tools"]);
        assert!(
            pair[1]["input"]
                .as_array()
                .unwrap()
                .starts_with(pair[0]["input"].as_array().unwrap())
        );
    }
    let refusals: Vec<_> = fx
        .store
        .events()
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::ToolCallCompleted { ok, result } => Some((ok, result.model_text())),
            _ => None,
        })
        .collect();
    assert_eq!(refusals.len(), 1);
    assert!(!refusals[0].0);
    assert!(
        refusals[0]
            .1
            .contains("lookup did not run: no connected MCP server offers it"),
        "{refusals:?}"
    );
}

// Catches: a server the user removed stays announced to the model.
#[test]
fn a_removed_server_still_leaves_the_request() {
    let (_, bodies) = requests(
        vec![vec![AiEvent::Stop(StopReason::Stop)]; 2],
        &[Server::Connected, Server::Removed],
        &[],
    );
    assert_eq!(tool_names(&bodies[0]), ["read", "lookup"]);
    assert_eq!(tool_names(&bodies[1]), ["read"]);
}

// Catches: an ego tool that the user turned off stays announced while an MCP
// server is unconnected, and its refusal blames that server.
#[test]
fn a_disabled_ego_tool_leaves_the_request_while_a_server_is_unconnected() {
    let own = [
        "build_recipe",
        "context",
        "exec",
        "goal",
        "history.open",
        "history.search",
        "lsp",
        "memory",
        "model_catalogue",
        "skill",
        "worklist",
    ];
    let (_, bodies) = requests(
        vec![vec![AiEvent::Stop(StopReason::Stop)]; 2],
        &[Server::Connected, Server::Unconnected],
        &own,
    );
    assert_eq!(tool_names(&bodies[0]).len(), own.len() + 2);
    assert_eq!(tool_names(&bodies[1]), ["read", "lookup"]);
}
