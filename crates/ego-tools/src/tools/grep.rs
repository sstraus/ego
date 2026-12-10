//! `grep`: the lines under a root that match, without the files they came
//! from ever reaching the tool.

use ego_core::permit::{GuardedIo, Op, PrepareCtx, PreparedCall, ToolError, ToolResult, TypedTool};
use futures::future::BoxFuture;
use regex::Regex;
use schemars::JsonSchema;
use serde::Deserialize;

use super::{note_truncation, only_op, root_of, scan_of, wrong_op};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GrepParams {
    /// A regular expression, matched against each line.
    pub query: String,
    /// The file or directory to search. Defaults to the working directory.
    #[serde(default)]
    pub path: Option<String>,
}

/// Searches file contents. Holds `search` authority and no `read` authority:
/// the guarded seam opens the files and this tool only supplies the
/// judgement, so a grep approved to look for `TODO` cannot go read `.env`
/// instead (`docs/guides/sessions.md`
/// ).
pub struct GrepTool;

impl TypedTool for GrepTool {
    type Params = GrepParams;

    fn name(&self) -> &str {
        ego_core::tool_catalogue::GREP.name
    }

    fn description(&self) -> &str {
        "Search file contents with a line-oriented regular expression; use glob for path names and read for surrounding content. Returns path:line:text for matching lines. Respects ignore rules and traversal limits; an incomplete result is not proof of absence. Narrow the directory or query when truncated."
    }

    fn prepare_typed(
        &self,
        params: GrepParams,
        ctx: &PrepareCtx<'_>,
    ) -> Result<PreparedCall, ToolError> {
        // See `glob`: a query that does not compile is the model's mistake and
        // is worth reporting before a permit is minted for it.
        compile(&params.query)?;
        Ok(PreparedCall::new(
            self.name(),
            Op::Search {
                root: root_of(ctx, params.path.as_ref())?,
                query: params.query,
            },
        ))
    }

    fn execute<'a, 'io>(
        &'a self,
        call: PreparedCall,
        io: &'a dyn GuardedIo<'io>,
    ) -> BoxFuture<'a, Result<ToolResult, ToolError>>
    where
        'io: 'a,
    {
        Box::pin(async move {
            let Op::Search { root, query } = only_op(call)? else {
                return Err(wrong_op(self.name()));
            };
            let regex = compile(&query)?;
            // The matcher is the whole of this tool's contribution: the seam
            // reads, this judges, and only the judgements come back.
            let matcher = move |line: &str| regex.is_match(line);
            let found = io.search(&scan_of(root.clone()), &matcher)?;

            let lines: Vec<String> = found
                .matches
                .iter()
                .map(|hit| {
                    // Relative where it can be, absolute where it cannot: a
                    // hit in a file symlinked out of the root has no relative
                    // name under it, and showing one would hide where the
                    // content actually lives.
                    let path = hit
                        .path
                        .as_path()
                        .strip_prefix(root.as_path())
                        .ok()
                        .filter(|path| !path.as_os_str().is_empty())
                        .unwrap_or_else(|| {
                            if hit.path == root {
                                hit.path
                                    .as_path()
                                    .file_name()
                                    .map(std::path::Path::new)
                                    .unwrap_or(hit.path.as_path())
                            } else {
                                hit.path.as_path()
                            }
                        });
                    format!("{}:{}:{}", path.display(), hit.line, hit.text)
                })
                .collect();

            let mut content = if lines.is_empty() {
                format!("no line under {root} matches {query}")
            } else {
                bounded(&lines)
            };
            note_truncation(&mut content, found.truncated);
            Ok(ToolResult::builtin(content))
        })
    }
}

/// Bytes of match lines one result carries into the model context.
const RESULT_BYTES: usize = 32 * 1024;

/// Bytes of one match line the model sees; a minified bundle is one huge line.
const LINE_BYTES: usize = 1024;

/// One match line cut at a character boundary, with a marker saying how much was cut.
fn cut_line(line: &str) -> String {
    if line.len() <= LINE_BYTES {
        return line.to_owned();
    }
    let end = ego_core::text_bound::prefix(line, LINE_BYTES);
    format!("{}[line cut, {} bytes]", &line[..end], line.len() - end)
}

/// The match lines up to [`RESULT_BYTES`], with a notice of how many were left out.
fn bounded(lines: &[String]) -> String {
    let cut: Vec<String> = lines.iter().map(|line| cut_line(line)).collect();
    let mut shown = 0;
    let mut bytes = 0;
    for line in &cut {
        if bytes + line.len() + 1 > RESULT_BYTES {
            break;
        }
        bytes += line.len() + 1;
        shown += 1;
    }
    let mut text = cut[..shown].join("\n");
    if shown < cut.len() {
        text.push_str(&format!(
            "\n\n({} more matching lines omitted: narrow the query or the path)",
            cut.len() - shown
        ));
    }
    text
}

/// One place that turns a query into a regex, so `prepare`'s validation and
/// `execute`'s use can never disagree about what compiles.
fn compile(query: &str) -> Result<Regex, ToolError> {
    Regex::new(query).map_err(|err| ToolError::InvalidParams(err.to_string()))
}

#[cfg(test)]
mod tests {
    use super::{RESULT_BYTES, bounded};

    // Catches: one matching minified line of megabytes passing the result budget uncut.
    #[test]
    fn a_single_huge_line_is_cut_to_a_bounded_answer() {
        let text = bounded(&[format!("bundle.js:1:{}", "x".repeat(2 * 1024 * 1024))]);
        assert!(text.len() < 2048, "{} bytes", text.len());
        assert!(text.contains("[line cut,"), "{text}");
    }

    // Catches: one search over a large tree putting megabytes of matches into the model window.
    #[test]
    fn a_result_over_the_budget_is_cut_with_an_omitted_count() {
        let lines: Vec<String> = (0..40_000)
            .map(|n| format!("src/file.rs:{n}:a matching line of ordinary length"))
            .collect();
        let text = bounded(&lines);
        assert!(text.len() < RESULT_BYTES + 200, "{} bytes", text.len());
        assert!(text.starts_with("src/file.rs:0:"));
        assert!(text.contains("more matching lines omitted"), "{text}");
        let small = bounded(&lines[..3]);
        assert!(!small.contains("omitted"));
    }
}
