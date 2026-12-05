//! Workspace trust questions and recorded answers.

use super::*;

/// A remembered answer, a new question, or no trustable content.
///
/// Every condition here is synchronous, and that is the point: the caller uses
/// a `Some` to mean "this prompt is about to wait on a person". A prompt that
/// waits on nobody must keep behaving exactly as it did before trust existed,
/// down to where a `session/cancel` lands on it, so the three ways there is no
/// question are answered before anything is awaited.
///
/// A remembered answer is used even without form elicitation. A new answer
/// needs a host that advertises a form.
pub(crate) enum TrustChoice {
    None,
    Remembered(Trust),
    Question(QuestionRequest, String),
}

pub(crate) fn trust_question(
    admission: Option<&Arc<dyn SessionTrustAdmission>>,
    capabilities: CapabilityCapture,
    root: &RunRoot,
) -> TrustChoice {
    let Some(admission) = admission else {
        return TrustChoice::None;
    };
    let (trustable, fingerprint) = match admission.status(root) {
        SessionTrustStatus::Empty => return TrustChoice::None,
        SessionTrustStatus::Remembered(decision) => return TrustChoice::Remembered(decision),
        SessionTrustStatus::Question {
            content,
            fingerprint,
        } => (content, fingerprint),
    };
    if !capabilities.form_available() {
        return TrustChoice::None;
    }
    TrustChoice::Question(
        QuestionRequest::new(
            format!(
                "Trust the workspace at {}?\n\nTrusting it lets this session read its project \
             configuration, its AGENTS.md, its project MCP servers, its skills and its hooks, \
             and run the programs those name. Review:\n{trustable}",
                root.as_path().display()
            ),
            QuestionMode::Single,
            vec![
                QuestionOption::new(TRUST_GRANT, "Trust this workspace"),
                QuestionOption::new(TRUST_REFUSE, "Keep this session bare"),
            ],
            false,
        ),
        fingerprint,
    )
}

/// Put one trust question to the host and read the posture out of the answer.
///
/// Asked here, on the prompt that *starts* the run, for the reason
/// [`selected_confinement`] gives one function up: trust is admitted once, and
/// the config layers, the instruction file, the project MCP servers, the
/// skills and the hooks are all derived from it during preparation. Asked at
/// `session/new` it would be a form raised before the person had asked for
/// anything; asked after preparation it would answer a settled question.
///
/// Explicit answers are written to the same per-root ledger the terminal
/// uses. A matching remembered answer is applied before this function runs.
///
/// Every way of not answering — a decline, a cancel, a host with no form, a
/// transport failure — leaves the session exactly as untrusted as it was
/// before this function existed. Only an explicit `trusted` grants anything.
pub(crate) async fn selected_trust(
    request: QuestionRequest,
    elicitor: AcpQuestionAdapter,
    selections: RunSelections,
    admission: &dyn SessionTrustAdmission,
    root: &RunRoot,
    fingerprint: &str,
) -> RunSelections {
    let question = ItemId::new();
    let outcome = match elicitor.elicit(question, request).await {
        Ok(outcome) => outcome,
        Err(error) => {
            tracing::warn!(%error, outcome = "failed", "the workspace trust question was not answered");
            return selections;
        }
    };
    match outcome {
        QuestionOutcome::Answered(QuestionAnswer::Single(answer)) => {
            let trust = if answer == TRUST_GRANT {
                Trust::Trusted
            } else {
                Trust::Untrusted
            };
            recorded_trust(selections, admission, root, fingerprint, trust)
        }
        // `validate_for` already refused every answer outside the grammar.
        QuestionOutcome::Answered(other) => {
            tracing::warn!(
                ?other,
                outcome = "malformed",
                "the workspace trust answer was not one of the offered options"
            );
            selections
        }
        QuestionOutcome::Declined => {
            trust_unanswered("declined", "the host refused the workspace trust question");
            selections.with_trust(Trust::Untrusted)
        }
        QuestionOutcome::Cancelled => {
            trust_unanswered(
                "cancelled",
                "the workspace trust question was withdrawn unanswered",
            );
            selections
        }
        QuestionOutcome::Unavailable | QuestionOutcome::MemberCompleted { .. } => {
            trust_unanswered(
                "unavailable",
                "this host cannot render the workspace trust form",
            );
            selections
        }
    }
}

pub(crate) fn trust_unanswered(outcome: &str, message: &str) {
    tracing::info!(outcome, "{message}");
}

pub(crate) fn recorded_trust(
    selections: RunSelections,
    admission: &dyn SessionTrustAdmission,
    root: &RunRoot,
    fingerprint: &str,
    trust: Trust,
) -> RunSelections {
    if !admission.record_answer(root, fingerprint, trust) {
        tracing::warn!("the workspace executable surface changed while the trust form was open");
        return selections;
    }
    let (outcome, message) = match trust {
        Trust::Trusted => (
            "trusted",
            "the host trusted this workspace for this session",
        ),
        Trust::Untrusted => ("untrusted", "the host kept this session bare"),
    };
    tracing::info!(outcome, "{message}");
    selections.with_trust(trust)
}
