//! Model discovery over the already admitted MCP effects of one generation.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::generator::types::ToolDescriptor;
use crate::mcp::McpServerInstructions;
use crate::permit::Tool;

pub(crate) const NAME: &str = "mcp";
const SEARCH_LIMIT: usize = 8;
const SEARCH_DESCRIPTION_BYTES: usize = 240;
const INLINE_SCHEMA_BYTES: usize = 2_048;
const SIGNATURES_WIRE_BYTES: usize = 768;
const GUIDANCE_BYTES_PER_SERVER: usize = 4_096;
const GUIDANCE_WIRE_BYTES: usize = 24 * 1_024;

/// The immutable MCP tools that this generation can discover and call.
pub struct McpCatalogue {
    entries: BTreeMap<String, Entry>,
    revision: String,
}

struct Entry {
    tool: Arc<dyn Tool>,
    definition: ToolDescriptor,
    schema: String,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Search {
        #[serde(default)]
        query: String,
    },
    Schema {
        tool_name: String,
    },
    Call {
        tool_name: String,
        schema: String,
        arguments: serde_json::Map<String, Value>,
    },
}

impl Request {
    fn from_value(value: Value) -> Result<Self, String> {
        serde_json::from_value(value).map_err(|error| {
            format!(
                "mcp arguments: {error}. Retrying unchanged cannot help. Start with {{\"action\":\"search\",\"query\":\"your query\"}} or use the schema token and arguments for the exact tool."
            )
        })
    }
}

pub(super) enum Resolution {
    Read(Value),
    Call(Arc<dyn Tool>, ToolDescriptor, Value),
}

impl McpCatalogue {
    pub(super) fn new(tools: Vec<Arc<dyn Tool>>) -> Self {
        let entries: BTreeMap<_, _> = tools
            .into_iter()
            .map(|tool| {
                let descriptor = tool.descriptor();
                let definition = ToolDescriptor {
                    name: descriptor.name,
                    description: descriptor.description,
                    parameters: descriptor.schema.to_value(),
                };
                (
                    definition.name.clone(),
                    Entry {
                        tool,
                        schema: schema_token(&definition),
                        definition,
                    },
                )
            })
            .collect();
        let mut hash = Sha256::new();
        for entry in entries.values() {
            hash.update(entry.schema.as_bytes());
        }
        Self {
            entries,
            revision: crate::digest::lower_hex(&hash.finalize()[..12]),
        }
    }

    pub(super) fn descriptor() -> ToolDescriptor {
        ToolDescriptor {
            name: NAME.to_owned(),
            description: "Discover or call an admitted MCP tool. Search by name or capability. If search gives no schema, use the schema action. Call with its schema token and the tool's arguments. After a catalogue change, refresh an outdated schema when asked."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "required": ["action"],
                "additionalProperties": false,
                "properties": {
                    "action": { "type": "string", "enum": ["search", "schema", "call"] },
                    "query": { "type": "string" },
                    "tool_name": { "type": "string" },
                    "schema": { "type": "string" },
                    "arguments": { "type": "object", "additionalProperties": true }
                }
            }),
        }
    }

    pub(super) fn context(&self, instructions: &[McpServerInstructions]) -> Value {
        let mut guidance = BTreeMap::new();
        let mut used = 0;
        let mut omitted = 0;
        for server in instructions
            .iter()
            .filter(|server| !server.text().is_empty())
        {
            let source = server.text();
            let end = source.floor_char_boundary(source.len().min(GUIDANCE_BYTES_PER_SERVER));
            let mut text = source[..end].to_owned();
            if end < source.len() || server.truncated() {
                text.push_str(&format!(
                    "\n…[truncated at {GUIDANCE_BYTES_PER_SERVER} bytes]"
                ));
            }
            let bytes = json!({ (server.server()): text }).to_string().len();
            if used + bytes > GUIDANCE_WIRE_BYTES {
                omitted += 1;
                continue;
            }
            used += bytes;
            guidance.insert(server.server(), text);
        }
        let mut note = json!({
            "revision": self.revision,
            "available_tools": self.entries.len(),
            "server_guidance": guidance
        });
        if omitted > 0 {
            note["omitted_server_guidance"] = json!(omitted);
        }
        let mut signatures = serde_json::Map::new();
        let mut bytes = 2; // Object delimiters.
        for (name, entry) in &self.entries {
            // A short change indicator, deliberately unusable as a schema receipt.
            let signature = &entry.schema[..12];
            bytes += serde_json::to_string(name)
                .expect("tool name serializes")
                .len()
                + signature.len()
                + 4;
            if bytes > SIGNATURES_WIRE_BYTES {
                note["tool_signatures_omitted"] = json!(true);
                return note;
            }
            signatures.insert(name.clone(), json!(signature));
        }
        note["tool_signatures"] = Value::Object(signatures);
        note
    }

    /// Attribute only a structurally valid call with a current admitted receipt.
    /// Discovery and invalid envelopes must not reset or charge a member.
    pub(super) fn failure_member(&self, args: &str) -> Option<&str> {
        // Dispatch first parses into a JSON value, including last-key-wins
        // normalization. Do not deserialize the original wire string as Request.
        let value: Value = serde_json::from_str(args).ok()?;
        let Request::Call {
            tool_name, schema, ..
        } = Request::from_value(value).ok()?
        else {
            return None;
        };
        Some(
            self.call_entry(&tool_name, &schema)
                .ok()?
                .definition
                .name
                .as_str(),
        )
    }

    pub(super) fn resolve(&self, value: Value) -> Result<Resolution, String> {
        match Request::from_value(value)? {
            Request::Search { query } => Ok(Resolution::Read(self.search(&query))),
            Request::Schema { tool_name } => {
                let entry = self.entry("schema", &tool_name)?;
                Ok(Resolution::Read(entry.schema_result()))
            }
            Request::Call {
                tool_name,
                schema,
                arguments,
            } => {
                let entry = self.call_entry(&tool_name, &schema)?;
                Ok(Resolution::Call(
                    Arc::clone(&entry.tool),
                    entry.definition.clone(),
                    Value::Object(arguments),
                ))
            }
        }
    }

    fn call_entry(&self, name: &str, schema: &str) -> Result<&Entry, String> {
        let entry = self.entry("call", name)?;
        require_schema("mcp call", name, Some(schema), &entry.schema)?;
        Ok(entry)
    }

    fn entry(&self, action: &str, name: &str) -> Result<&Entry, String> {
        self.entries.get(name).ok_or_else(|| {
            format!(
                "mcp {action} for {name}: tool is unavailable in the current catalogue. Retrying unchanged cannot help. Use the search action to find an available tool."
            )
        })
    }

    fn search(&self, query: &str) -> Value {
        let normalized = query.trim().to_lowercase();
        let mut matches: Vec<_> = self
            .entries
            .values()
            .filter_map(|entry| {
                let name = entry.definition.name.to_lowercase();
                let description = entry.definition.description.to_lowercase();
                let mut score = usize::from(name == normalized) * 2;
                for term in normalized.split_whitespace() {
                    if name.contains(term) {
                        score += 2;
                    } else if description.contains(term) {
                        score += 1;
                    }
                }
                (score > 0 || normalized.is_empty()).then_some((score, entry))
            })
            .collect();
        matches.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        let mut results = Vec::new();
        for (_, entry) in matches.iter().take(SEARCH_LIMIT) {
            let description = &entry.definition.description;
            let end =
                description.floor_char_boundary(description.len().min(SEARCH_DESCRIPTION_BYTES));
            results.push(json!({
                "tool_name": entry.definition.name,
                "description": &description[..end],
            }));
        }
        // One unambiguous small result can save a second discovery round trip.
        if let [(_, entry)] = matches.as_slice() {
            let schema = entry.schema_result();
            if schema.to_string().len() <= INLINE_SCHEMA_BYTES {
                results[0] = schema;
            }
        }
        json!({ "matches": matches.len(), "tools": results })
    }
}

impl Entry {
    fn schema_result(&self) -> Value {
        json!({
            "tool_name": self.definition.name,
            "description": self.definition.description,
            "arguments_schema": self.definition.parameters,
            "schema": self.schema,
        })
    }
}

pub(super) fn schema_token(definition: &ToolDescriptor) -> String {
    let bytes = serde_json::to_vec(definition).expect("tool definition serializes");
    crate::digest::lower_hex(&Sha256::digest(bytes)[..12])
}

pub(super) fn require_schema(
    action: &str,
    name: &str,
    provided: Option<&str>,
    expected: &str,
) -> Result<(), String> {
    if provided == Some(expected) {
        return Ok(());
    }
    Err(format!(
        "{action} for {name}: schema token is missing, stale or invalid. Retrying unchanged cannot help. Use the mcp schema action for this tool and retry with the current token and arguments."
    ))
}
