//! Documentation contracts: the prose that names code must name the code that exists.
//!
//! The event list follows the durable decoder's accepted tags.

use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

use ego_core::event::domain::EventKind;
use serde::Deserialize as _;
use serde::de::value::MapDeserializer;

const ARCHITECTURE: &str = include_str!("../../../../ARCHITECTURE.md");
const REEDLINE_PATCHES: &str = include_str!("../../../../vendor/reedline/EGO_PATCHES.md");

#[derive(Debug)]
enum EventDecodeError {
    UnknownTag(&'static [&'static str]),
    Other(String),
}

impl fmt::Display for EventDecodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownTag(_) => formatter.write_str("unknown event tag"),
            Self::Other(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for EventDecodeError {}

impl serde::de::Error for EventDecodeError {
    fn custom<T: std::fmt::Display>(message: T) -> Self {
        Self::Other(message.to_string())
    }

    fn unknown_variant(_variant: &str, expected: &'static [&'static str]) -> Self {
        Self::UnknownTag(expected)
    }
}

/// Ask the durable event decoder which tags it recognizes.
fn declared_event_kinds() -> BTreeSet<String> {
    let input =
        MapDeserializer::<_, EventDecodeError>::new([("kind", "NeverARealEventTag")].into_iter());
    let error = EventKind::deserialize(input).expect_err("the invalid tag must be rejected");
    let EventDecodeError::UnknownTag(tags) = error else {
        panic!("expected the decoder's known tags, got {error:?}");
    };
    tags.iter()
        // An accepted tag which serializes under a different name is a read-only
        // alias, not a kind we write. Field-bearing canonical kinds cannot be
        // decoded from this minimal object and are kept in the list.
        .filter(|&&tag| {
            match serde_json::from_value::<EventKind>(serde_json::json!({"kind": tag})) {
                Ok(kind) => serde_json::to_value(kind).unwrap()["kind"] == tag,
                Err(_) => true,
            }
        })
        .map(|tag| (*tag).to_owned())
        .collect()
}

fn names_in_list(list: &str) -> BTreeSet<String> {
    list.split('|')
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .collect()
}

/// The first fenced block after `anchor`.
fn fenced_block_after<'a>(text: &'a str, anchor: &str) -> &'a str {
    let after = text.split(anchor).nth(1).expect("the anchor is present");
    let after = after.split("```").nth(1).expect("a fence opens");
    after.split("```").next().expect("the fence closes")
}

fn architecture_event_list() -> BTreeSet<String> {
    let block = fenced_block_after(ARCHITECTURE, "reduction over an append-only event log");
    names_in_list(block)
}

fn section_3_4() -> &'static str {
    let start = ARCHITECTURE
        .find("### 3.4 Permissions and sandbox")
        .expect("section 3.4 exists");
    let rest = &ARCHITECTURE[start..];
    let end = rest.find("\n### 3.5").expect("section 3.5 follows");
    &rest[..end]
}

fn difference(left: &BTreeSet<String>, right: &BTreeSet<String>) -> Vec<String> {
    left.difference(right).cloned().collect()
}

// Catches: the architecture describes tags the durable decoder cannot read, or omits valid tags.
#[test]
fn architecture_event_list_names_exactly_the_declared_event_kinds() {
    let declared = declared_event_kinds();
    let listed = architecture_event_list();
    assert!(
        declared.len() > 40,
        "the oracle found {} kinds",
        declared.len()
    );
    assert_eq!(
        difference(&declared, &listed),
        Vec::<String>::new(),
        "missing from ARCHITECTURE.md §1"
    );
    assert_eq!(
        difference(&listed, &declared),
        Vec::<String>::new(),
        "unknown in ARCHITECTURE.md §1"
    );
}

// Catches: the documented event count disagrees with the tags the durable decoder accepts.
#[test]
fn architecture_event_count_matches_the_declared_event_kinds() {
    let declared = declared_event_kinds().len();
    let stated = format!("{declared} variants in the current schema");
    assert!(
        ARCHITECTURE.contains(&stated),
        "ARCHITECTURE.md §1 must state `{stated}`"
    );
}

#[test]
fn section_3_4_describes_adaptive_and_readmission() {
    let section = section_3_4();
    for required in [
        "`adaptive`",
        "ExecutionObserved",
        "ExecutionMeasured",
        "re-admission",
    ] {
        assert!(section.contains(required), "§3.4 must mention {required}");
    }
}

#[test]
fn reedline_patches_cite_only_existing_repository_paths() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let cited: Vec<&str> = REEDLINE_PATCHES
        .split('`')
        .skip(1)
        .step_by(2)
        .filter(|span| span.starts_with("docs/") && span.ends_with(".md"))
        .collect();
    assert!(
        !cited.is_empty(),
        "EGO_PATCHES.md cites a decision document"
    );
    for path in cited {
        assert!(
            root.join(path).is_file(),
            "EGO_PATCHES.md cites a missing path: {path}"
        );
    }
}
