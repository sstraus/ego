//! Story 1207-b227: the client side of the SEP-2640 Skills extension against
//! the published beta specification's own wire examples.
//!
//! The server frames below are hand-written from
//! `modelcontextprotocol/ext-skills` `specification/beta/skills.mdx`, not
//! serialized by rmcp, so a field rename on either side fails these tests.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ego_core::config::{McpHttpAuth, McpHttpConfig, McpHttpUrl};
use ego_core::remote_skill::{RemoteSkillError, RemoteSkillServer, verify_file, verify_skill_md};
use serde_json::{Value, json};

use crate::{
    DeliveryCertainty, McpClient, McpClientOptions, McpError, McpFuture, McpHttpEffects,
    McpHttpEnd, McpHttpResponse, McpHttpSettlement, McpRequestId, PreparedMcpHttpCall,
};

const SKILL_MD: &str = "---\nname: pdf-processing\ndescription: Extract, fill, and assemble PDF documents\n---\n\n# PDF processing\n\nChoose the matching template from `templates/`.\n";
const INVOICE: &str = "# Invoice\n\nCustomer:\nAmount:\n";

fn spec_listing() -> Value {
    json!({
        "resultType": "complete",
        "skills": [
            {
                "uri": "skill://git-workflow/SKILL.md",
                "frontmatter": {
                    "name": "git-workflow",
                    "description": "Follow this team's Git conventions for branching and commits"
                },
                "resources": [{
                    "uri": "skill://git-workflow/SKILL.md",
                    "digest": "sha256:b95a384300adeea2d902f7d19cd7c04b378ef58e09759107b9c7db4dcacbaa25",
                    "size": 190
                }]
            },
            {
                "uri": "skill://acme/billing/refunds/SKILL.md",
                "frontmatter": {
                    "name": "refunds",
                    "description": "Process customer refund requests per company policy",
                    "license": "Apache-2.0"
                },
                "resources": [
                    {
                        "uri": "skill://acme/billing/refunds/SKILL.md",
                        "digest": "sha256:ae7bc7e45f44a6381977ef1f772cbad6e38d8ec78903ea7b87abb373815a8f89",
                        "size": 175
                    },
                    {
                        "uri": "skill://acme/billing/refunds/examples/email.md",
                        "digest": "sha256:a724fa5ed3b9e39c0e731fe1f0e866eb46d23969af25ecf0d5f41982e3e36bea",
                        "size": 58
                    }
                ]
            },
            {
                "uri": "skill://reports/daily/SKILL.md",
                "frontmatter": {
                    "name": "daily",
                    "description": "Assemble today's operational report from live data"
                },
                "resources": "dynamic"
            }
        ],
        "ttlMs": 300000,
        "cacheScope": "public"
    })
}

fn spec_get_skill() -> Value {
    json!({
        "resultType": "complete",
        "skill": {
            "uri": "skill://pdf-processing/SKILL.md",
            "frontmatter": {
                "name": "pdf-processing",
                "description": "Extract, fill, and assemble PDF documents"
            },
            "resources": [
                {
                    "uri": "skill://pdf-processing/SKILL.md",
                    "digest": "sha256:99b737495721155ece826d57521e2d66141ebdc1344a400487481ea2642ab19e",
                    "size": 151
                },
                {
                    "uri": "skill://pdf-processing/templates/invoice.md",
                    "digest": "sha256:61f4ea6d2c75fde1b4977219e7e3107d491c3c26aefb6686e84d6281c088d9ee",
                    "size": 29
                },
                {
                    "uri": "skill://pdf-processing/templates/purchase-order.md",
                    "digest": "sha256:f2ff774b1737ff3dec81c47946f9976f18a1a9f69dda0a81f22eabd95173c158",
                    "size": 35
                }
            ]
        },
        "ttlMs": 300000,
        "cacheScope": "public"
    })
}

fn read_result(uri: &str, text: &str) -> Value {
    json!({
        "resultType": "complete",
        "contents": [{ "uri": uri, "mimeType": "text/markdown", "text": text }],
        "ttlMs": 300000,
        "cacheScope": "public"
    })
}

/// A fake skills server: answers by method and records every request body.
struct SkillsServer {
    seen: Mutex<Vec<Value>>,
    read_text: Mutex<String>,
}

impl SkillsServer {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            seen: Mutex::new(Vec::new()),
            read_text: Mutex::new(SKILL_MD.to_owned()),
        })
    }

    fn methods(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter_map(|body| body["method"].as_str().map(str::to_owned))
            .collect()
    }

    fn request(&self, method: &str) -> Value {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .find(|body| body["method"] == method)
            .cloned()
            .expect("request was sent")
    }
}

impl McpHttpEffects for SkillsServer {
    fn execute(
        &self,
        call: PreparedMcpHttpCall,
    ) -> McpFuture<'static, Result<McpHttpResponse, McpError>> {
        let body: Value = serde_json::from_slice(call.request().body()).expect("JSON body");
        self.seen.lock().unwrap().push(body.clone());
        let id = body["id"].clone();
        let result = match body["method"].as_str().unwrap_or_default() {
            "server/discover" => json!({
                "resultType": "complete",
                "supportedVersions": ["2026-07-28"],
                "capabilities": {
                    "resources": {},
                    "extensions": { "io.modelcontextprotocol/skills": { "directoryRead": true } }
                },
                "ttlMs": 0,
                "cacheScope": "private",
                "_meta": { "io.modelcontextprotocol/serverInfo": { "name": "docs-server", "version": "1.0.0" } }
            }),
            "resources/list" => json!({
                "resultType": "complete", "resources": [], "ttlMs": 300000, "cacheScope": "public"
            }),
            "skills/list" => spec_listing(),
            "skills/get" if body["params"]["uri"] == "skill://pdf-processing/SKILL.md" => {
                spec_get_skill()
            }
            "skills/get" => {
                let frame = json!({"jsonrpc":"2.0","id":id,"error":{
                    "code": -32602,
                    "message": "No skill is served at skill://acme/billing/chargebacks/SKILL.md"
                }});
                return Box::pin(async move {
                    Ok(McpHttpResponse::json(
                        200,
                        serde_json::to_vec(&frame).unwrap(),
                    ))
                });
            }
            "resources/read" => read_result(
                body["params"]["uri"].as_str().unwrap_or_default(),
                &self.read_text.lock().unwrap(),
            ),
            other => panic!("unexpected method {other}"),
        };
        let frame = json!({"jsonrpc":"2.0","id":id,"result":result});
        Box::pin(async move {
            Ok(McpHttpResponse::json(
                200,
                serde_json::to_vec(&frame).unwrap(),
            ))
        })
    }

    fn cancel(&self, id: McpRequestId) -> McpFuture<'static, Result<McpHttpSettlement, McpError>> {
        settle(id, McpHttpEnd::Cancelled)
    }

    fn timeout(&self, id: McpRequestId) -> McpFuture<'static, Result<McpHttpSettlement, McpError>> {
        settle(id, McpHttpEnd::TimedOut)
    }

    fn settle(&self, id: McpRequestId) -> McpFuture<'static, Result<McpHttpSettlement, McpError>> {
        settle(id, McpHttpEnd::Completed)
    }
}

fn settle(
    id: McpRequestId,
    end: McpHttpEnd,
) -> McpFuture<'static, Result<McpHttpSettlement, McpError>> {
    Box::pin(async move { McpHttpSettlement::new(id, end, DeliveryCertainty::PossiblySent) })
}

async fn client(server: &Arc<SkillsServer>, skills: bool) -> McpClient {
    let config = McpHttpConfig::new(
        McpHttpUrl::from("https://docs.example.test/mcp".parse::<url::Url>().unwrap()),
        McpHttpAuth::None,
        false,
    )
    .unwrap();
    let options = McpClientOptions::new(1024 * 1024, Instant::now() + Duration::from_secs(30))
        .unwrap()
        .with_skills(skills);
    let mut client = McpClient::connect_http(
        "docs".parse().unwrap(),
        config,
        options,
        Arc::clone(server) as Arc<dyn McpHttpEffects>,
    )
    .unwrap();
    client.discover().await.expect("discover");
    client
}

fn identity() -> RemoteSkillServer {
    RemoteSkillServer {
        label: "docs".into(),
        fingerprint: "sha256:fixture".into(),
    }
}

// Catches: skills listed for a server the owner did not opt in, a body fetched
// during discovery, or a listing field (resources, digest, size, frontmatter)
// misread from the published wire shape.
#[tokio::test(flavor = "current_thread")]
async fn discovery_lists_metadata_only_and_only_for_an_opted_in_server() {
    let server = SkillsServer::new();
    let inventory = client(&server, false).await.inventory().await.unwrap();
    assert!(inventory.skills.is_none());
    assert!(
        !server
            .methods()
            .iter()
            .any(|method| method == "skills/list")
    );

    let server = SkillsServer::new();
    let inventory = client(&server, true).await.inventory().await.unwrap();
    let methods = server.methods();
    assert!(
        methods.iter().any(|method| method == "skills/list"),
        "{methods:?}"
    );
    assert!(
        !methods
            .iter()
            .any(|method| method == "resources/read" || method == "skills/get"),
        "discovery must not fetch a skill: {methods:?}"
    );
    let request = server.request("skills/list");
    assert!(
        request["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"].is_string(),
        "{request}"
    );
    let listed = inventory.skills.expect("listed");
    let mut diagnostics = Vec::new();
    let entries = crate::skills::admit_listing(&identity(), &listed, &mut diagnostics);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let names: Vec<_> = ego_core::remote_skill::qualified_names(&entries);
    assert_eq!(names, ["docs:refunds", "docs:git-workflow", "docs:daily"]);
    let refunds = &entries[0];
    assert_eq!(refunds.frontmatter()["license"], "Apache-2.0");
    assert_eq!(
        refunds
            .file("skill://acme/billing/refunds/examples/email.md")
            .map(|f| f.size),
        Some(58)
    );
    assert!(matches!(
        entries[2].check_loadable(),
        Err(RemoteSkillError::Dynamic { .. })
    ));
}

// Catches: an unlisted skill not resolvable by uri, a SKILL.md read whose raw
// bytes do not verify against the spec manifest, or a tampered read accepted.
#[tokio::test(flavor = "current_thread")]
async fn an_unlisted_skill_resolves_by_uri_and_its_files_verify_by_raw_bytes() {
    let server = SkillsServer::new();
    let got = client(&server, true)
        .await
        .get_skill_once("skill://pdf-processing/SKILL.md")
        .await
        .expect("skills/get");
    assert_eq!(
        server.request("skills/get")["params"]["uri"],
        "skill://pdf-processing/SKILL.md"
    );
    let entry = crate::skills::admit_entry(&identity(), &got.skill).expect("entry");

    let read = |uri: &'static str| {
        let server = Arc::clone(&server);
        async move {
            let mut client = client(&server, true).await;
            let result = client
                .read_resource_once(rmcp::model::ReadResourceRequestParams::new(uri))
                .await
                .expect("resources/read");
            let crate::McpManualOutcome::Complete(result) = result else {
                panic!("complete read");
            };
            result
        }
    };
    let result = read("skill://pdf-processing/SKILL.md").await;
    let bytes =
        crate::skills::resource_bytes(&result, "skill://pdf-processing/SKILL.md", 151).unwrap();
    let body = verify_skill_md(&entry, &bytes).expect("spec SKILL.md verifies");
    assert!(body.contains("Choose the matching template"));

    *server.read_text.lock().unwrap() = INVOICE.to_owned();
    let result = read("skill://pdf-processing/templates/invoice.md").await;
    let uri = "skill://pdf-processing/templates/invoice.md";
    let bytes = crate::skills::resource_bytes(&result, uri, 29).unwrap();
    verify_file(entry.file(uri).unwrap(), &bytes).expect("spec invoice verifies");

    *server.read_text.lock().unwrap() = SKILL_MD.replace("matching", "MATCHING");
    let result = read("skill://pdf-processing/SKILL.md").await;
    let bytes =
        crate::skills::resource_bytes(&result, "skill://pdf-processing/SKILL.md", 151).unwrap();
    assert!(matches!(
        verify_skill_md(&entry, &bytes),
        Err(RemoteSkillError::DigestMismatch { .. })
    ));
}

// Catches: a skills/get refusal (-32602) taken as an entry, or an error that
// does not name the unknown uri.
#[tokio::test(flavor = "current_thread")]
async fn an_unknown_skill_uri_is_refused_with_the_servers_reason() {
    let server = SkillsServer::new();
    let error = client(&server, true)
        .await
        .get_skill_once("skill://acme/billing/chargebacks/SKILL.md")
        .await
        .expect_err("unknown skill");
    assert!(error.to_string().contains("chargebacks"), "{error}");
}

// Catches: a blob larger than its listed size decoded before refusal, or a
// base64 blob whose decoded bytes are not the raw bytes the digest covers.
#[test]
fn blob_content_decodes_to_raw_bytes_within_the_listed_size() {
    use base64::Engine;
    let uri = "skill://pdf-processing/templates/invoice.md";
    let blob = base64::engine::general_purpose::STANDARD.encode(INVOICE);
    let result: rmcp::model::ReadResourceResult = serde_json::from_value(json!({
        "resultType": "complete",
        "contents": [{ "uri": uri, "blob": blob }],
        "ttlMs": 0, "cacheScope": "private"
    }))
    .unwrap();
    assert_eq!(
        crate::skills::resource_bytes(&result, uri, 29).unwrap(),
        INVOICE.as_bytes()
    );
    assert!(matches!(
        crate::skills::resource_bytes(&result, uri, 8),
        Err(RemoteSkillError::SizeMismatch { .. })
    ));
}
