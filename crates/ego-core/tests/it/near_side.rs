//! The near side of the provider seam names no provider and no protocol.
//!
//! `ARCHITECTURE.md`
//! calls this the *necessary* condition of its three invariants, and it is
//! necessary in the strict sense: passing proves nothing on its own, and
//! failing proves the seam has been crossed. The *sufficient* condition — that
//! a stranger can add a provider or a whole protocol from outside — is
//! `crates/ego-ai/tests/it/invariants.rs`, and the two catch different mistakes.
//! This one catches the sloppy violation, in the pull request that introduces
//! it rather than in review; that one catches the subtle violation, and is far
//! too coarse to say which line caused it.
//!
//! **It is a grep in a test**, which is inelegant, and this repository already
//! keeps one where the property is worth more than the elegance:
//! `crates/ego-ai/tests/it/http.rs` pins that `reqwest`'s `system-proxy` feature
//! stays off. The same trade applies here.
//!
//! **Comment lines are exempt, code lines are not.** Every rationale in this
//! codebase is written by naming the provider whose behaviour forced it —
//! "Anthropic charges 1.25x to write the cache", "OpenRouter's `usage.cost`
//! and xAI's `usage.cost_in_usd_ticks` differ in the unit" — and those
//! sentences are the *reason* the near side is provider-neutral, not a breach
//! of it. What is forbidden is a name the compiler can see: an identifier, a
//! string literal, a match arm. So a line whose first non-whitespace is `//`
//! is prose and is skipped, and every other line is read whole, string
//! literals included.

use std::path::{Path, PathBuf};

/// The files this invariant is about: the turn loop, the budget gate, the
/// pricing, and the port every mapping delivers events through.
///
/// Named rather than globbed over `src/`, because the claim is about these
/// four and a glob would quietly extend it to files it was never argued for —
/// `config.rs` may legitimately mention a provider id it is parsing.
const NEAR_SIDE: &[&str] = &[
    "src/turn/mod.rs",
    "src/turn/tools.rs",
    "src/turn/journal.rs",
    "src/budget.rs",
    "src/cost.rs",
    "src/generator/port.rs",
];

/// Every provider id and protocol name this build could be tempted to branch
/// on.
///
/// The six providers of `docs/guides/providers.md`
/// , plus the two wire-level spellings that identify a protocol without
/// naming a vendor: a path only one family serves, and a header only one
/// family sends. Matched case-insensitively, so `OpenAI`, `openai` and
/// `OPENAI` are one needle.
const FORBIDDEN: &[&str] = &[
    "openai",
    "openrouter",
    "anthropic",
    "gemini",
    "xai",
    "grok",
    "ollama",
    "chat/completions",
    "x-api-key",
];

/// Whether this line is prose rather than code.
fn is_comment(line: &str) -> bool {
    line.trim_start().starts_with("//")
}

fn near_side_file(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(relative)
}

/// No file on the near side of the seam names a provider or a protocol in
/// code.
#[test]
fn the_near_side_names_no_provider_and_no_protocol() {
    let mut breaches = Vec::new();

    for relative in NEAR_SIDE {
        let path = near_side_file(relative);
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("{}: {err}", path.display()));

        for (number, line) in source.lines().enumerate() {
            if is_comment(line) {
                continue;
            }
            let lowered = line.to_lowercase();
            for needle in FORBIDDEN {
                if lowered.contains(needle) {
                    breaches.push(format!(
                        "{relative}:{}: names `{needle}` in code — {}",
                        number + 1,
                        line.trim()
                    ));
                }
            }
        }
    }

    assert!(
        breaches.is_empty(),
        "the near side of the provider seam must not name a provider or a protocol.\n\
         A difference between providers belongs in `ego-ai`: a model fact in \
         `ModelCapabilities`, a transport fact in the row's headers, or a wire \
         format of its own \
         (`ARCHITECTURE.md`).\n\n{}",
        breaches.join("\n")
    );
}
