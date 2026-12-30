//! Measured confinement admission for one ACP connection.
//!
//! The controls seat owns the immutable per-session snapshot. This adapter
//! owns only its effectful initialization: one lease, the real process probe,
//! and the durable observation events that make the probe evidence reachable.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use ego_acp_durable::serve::{SessionConfinementAdmission, SessionConfinementFuture};
use ego_core::control::ControlError;
use ego_core::event::domain::EventKind;
use ego_core::event::id::{Producer, SessionId, TurnId};
use ego_core::permit::{CanonPath, Confinement};
use ego_core::run::RunRoot;
use ego_core::sink::NullSink;
use ego_core::turn::{CancelToken, Journal};
use ego_tools::clock::SystemClock;
use ego_tools::exec::{ExecLimits, ExecRunConfig, HttpCallTimeout, RunEffectPorts};
use ego_tools::http::SystemResolver;
use ego_tools::store::JsonlStore;
use futures::future::{BoxFuture, FutureExt as _, Shared};

use crate::acp_controls::AcpSessionControls;
use crate::confinement_diagnostics::Reporter;
use crate::output::Stderr;

const SESSION_EVIDENCE_CAPACITY: u64 = 64 * 1024 * 1024;

type InitializationFuture = Shared<BoxFuture<'static, Result<(), ControlError>>>;

enum Initialization {
    Pending {
        root: RunRoot,
        attempt: Arc<()>,
        future: InitializationFuture,
    },
    Ready {
        root: RunRoot,
    },
}

/// The CLI-owned adapter that measures and pins one session's sandbox offer.
pub struct CliSessionConfinementAdmission {
    store: Arc<JsonlStore>,
    controls: Arc<AcpSessionControls>,
    ceiling: Confinement,
    shape: crate::cli::SessionShape,
    cancel: CancelToken,
    reporter: Arc<Reporter>,
    initializations: Arc<Mutex<HashMap<SessionId, Initialization>>>,
}

impl CliSessionConfinementAdmission {
    pub fn new(
        store: Arc<JsonlStore>,
        controls: Arc<AcpSessionControls>,
        ceiling: Confinement,
        cancel: CancelToken,
    ) -> Self {
        Self::with_reporter(
            store,
            controls,
            ceiling,
            cancel,
            Arc::new(Reporter::new(Arc::new(Stderr))),
        )
    }

    pub(crate) fn with_reporter(
        store: Arc<JsonlStore>,
        controls: Arc<AcpSessionControls>,
        ceiling: Confinement,
        cancel: CancelToken,
        reporter: Arc<Reporter>,
    ) -> Self {
        Self {
            store,
            controls,
            ceiling,
            shape: crate::cli::SessionShape::default(),
            cancel,
            reporter,
            initializations: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub(crate) fn with_shape(mut self, shape: crate::cli::SessionShape) -> Self {
        self.shape = shape;
        self
    }

    fn measurement_policies(
        &self,
        session: SessionId,
        root: &RunRoot,
    ) -> Result<Vec<ego_core::permit::RunConfinement>, ControlError> {
        let selected = self
            .controls
            .profile_selections(session, ego_core::run::RunSelections::empty())?;
        let ceiling = self.controls.confinement_ceiling(session)?;
        let mut policies = Vec::new();
        for level in offered(ceiling).filter(|level| level.within(self.ceiling)) {
            if selected.write_scope().is_some() && level == Confinement::Off {
                continue;
            }
            let policy = {
                let mut shape = self.shape.clone();
                shape.read_only_dir = selected.read_only_dir().map(std::path::Path::to_path_buf);
                shape.write_scope = selected.write_scope().map(std::path::Path::to_path_buf);
                if let Some(profile) = selected.profile() {
                    shape.profile = Some(profile.to_owned());
                    shape.profile_source = Some(ego_core::config::Source::Flags);
                }
                let mut args = crate::run::protocol_args(None, shape);
                args.sandbox = Some(level);
                args.ceiling_profile = selected.ceiling_profile().map(str::to_owned);
                match self.controls.captured_config(session)? {
                    Some(capture) => crate::run::captured_session_policy(root, &args, &capture),
                    None => crate::run::read_directory::session_policy(root, &args),
                }
                .map_err(|error| read_directory_refusal(&error.to_string()))
            };
            let Some(policy) = measurement_policy(level, ceiling, policy)? else {
                continue;
            };
            if !policies
                .iter()
                .any(|existing: &ego_core::permit::RunConfinement| {
                    existing.level() == policy.level()
                })
            {
                policies.push(policy);
            }
        }
        Ok(policies)
    }

    fn root_refusal(pinned: &RunRoot, requested: &RunRoot) -> ControlError {
        ControlError::Refused {
            control: "sandbox",
            why: format!(
                "session confinement is pinned to `{}` and cannot be reinitialized for `{}`",
                pinned.as_path().display(),
                requested.as_path().display()
            ),
        }
    }
}

impl SessionConfinementAdmission for CliSessionConfinementAdmission {
    fn supports_write_scope(&self) -> bool {
        true
    }

    fn configure_write_scope(
        &self,
        session: SessionId,
        root: &RunRoot,
        scope: Option<&Path>,
    ) -> Result<Option<std::path::PathBuf>, ControlError> {
        let refused = |why| ControlError::Refused {
            control: "writeScope",
            why,
        };
        let scope = ego_tools::exec::intersect_write_scopes(
            root.as_path(),
            self.shape.write_scope.as_deref(),
            scope,
        )
        .map_err(refused)?;
        let policy = ego_core::permit::RunConfinement::new(
            self.ceiling,
            false,
            ego_core::permit::CanonPath::new(root.as_path()),
        )
        .map_err(|error| refused(error.to_string()))?;
        let policy =
            ego_tools::exec::scoped_confinement(policy, scope.as_deref()).map_err(refused)?;
        if let Some(scope) = policy.write_scope() {
            self.controls
                .seed_write_scope(session, scope.root().as_path().to_path_buf())?;
        }
        Ok(scope)
    }

    fn admit_read_directory(
        &self,
        root: &RunRoot,
        directories: &[std::path::PathBuf],
    ) -> Result<Option<std::path::PathBuf>, ControlError> {
        if directories.len() > 1 {
            return Err(read_directory_refusal(
                "only one session upload directory may be granted",
            ));
        }
        let directory = directories.first().or(self.shape.read_only_dir.as_ref());
        let Some(directory) = directory else {
            return Ok(None);
        };
        if self
            .shape
            .read_only_dir
            .as_ref()
            .is_some_and(|launch| launch != directory)
        {
            return Err(read_directory_refusal(
                "the process launch already names a different read-only directory",
            ));
        }
        let mut shape = self.shape.clone();
        shape.read_only_dir = Some(directory.clone());
        let args = crate::run::protocol_args(None, shape);
        crate::run::read_directory::validate_session(root, &args)
            .map_err(|error| read_directory_refusal(&error.to_string()))?;
        Ok(Some(directory.clone()))
    }

    fn configure_read_directory(
        &self,
        session: SessionId,
        root: &RunRoot,
        directory: &std::path::Path,
    ) -> Result<(), ControlError> {
        let selected = self
            .controls
            .profile_selections(session, ego_core::run::RunSelections::empty())?;
        let changed = selected.read_only_dir() != Some(directory);
        let mut shape = self.shape.clone();
        shape.read_only_dir = Some(directory.to_path_buf());
        if let Some(profile) = selected.profile() {
            shape.profile = Some(profile.to_owned());
            shape.profile_source = Some(ego_core::config::Source::Flags);
        }
        let mut args = crate::run::protocol_args(None, shape);
        args.ceiling_profile = selected.ceiling_profile().map(str::to_owned);
        crate::run::read_directory::validate_session(root, &args)
            .map_err(|error| read_directory_refusal(&error.to_string()))?;
        if !changed {
            return self
                .controls
                .seed_read_only_dir(session, directory.to_path_buf());
        }
        // `session/resume` sends the complete root set again, and it may
        // differ from the one the session was admitted with. The measured
        // confinement covers the old set, so a changed directory drops it and
        // the next `initialize` measures the session again.
        let mut initializations = self.initializations.lock().map_err(|_| {
            ControlError::Internal("the ACP confinement initialization lock is poisoned".into())
        })?;
        match initializations.get(&session) {
            None => self
                .controls
                .seed_read_only_dir(session, directory.to_path_buf()),
            Some(Initialization::Pending { .. }) => Err(read_directory_refusal(
                "the session sandbox is still being measured; send the request again \
                 once the session setup in flight has answered",
            )),
            Some(Initialization::Ready { .. }) => {
                self.controls
                    .replace_read_only_dir(session, directory.to_path_buf())?;
                initializations.remove(&session);
                Ok(())
            }
        }
    }

    fn configure_prompt(
        &self,
        session: SessionId,
        options: ego_core::config::SessionPromptOptions,
    ) -> Result<(), ControlError> {
        ego_core::config::validate_prompt_options(
            self.shape.bare || options.bare.unwrap_or(false),
            self.shape.instructions.is_some(),
        )
        .map_err(|why| ControlError::Refused {
            control: "bare",
            why: why.to_owned(),
        })?;
        self.controls.seed_prompt(session, options)
    }

    fn configure_profiles(
        &self,
        session: SessionId,
        root: &RunRoot,
        profile: Option<&str>,
        ceiling: Option<&str>,
    ) -> Result<serde_json::Value, ControlError> {
        let mut shape = self.shape.clone();
        if let Some(profile) = profile {
            shape.profile = Some(profile.to_owned());
            shape.profile_source = Some(ego_core::config::Source::Flags);
        }
        let profile = shape.profile.clone();
        let mut args = crate::run::protocol_args(None, shape);
        args.ceiling_profile = ceiling.map(str::to_owned);
        args.directory = Some(root.as_path().to_path_buf());
        let pinned = self
            .controls
            .profile_effective(session, profile.as_deref(), ceiling)?;
        let capture = match self.controls.captured_config(session)? {
            Some(capture) => capture,
            None => Arc::new(
                crate::config::FrozenRunConfig::capture(
                    root.as_path(),
                    &args,
                    ego_core::config::Trust::Untrusted,
                )
                .map_err(|error| ControlError::Refused {
                    control: "profile",
                    why: error.to_string(),
                })?,
            ),
        };
        let effective = match pinned {
            Some(pinned) => pinned,
            None => capture
                .resolve(&args)
                .map_err(|error| ControlError::Refused {
                    control: "profile",
                    why: error.to_string(),
                })?,
        };
        let selected = effective.sandbox.unwrap_or_default();
        let sandbox = if selected.within(self.ceiling) {
            selected
        } else {
            self.ceiling
        };
        let result = serde_json::json!({"profile": profile, "ceilingProfile": ceiling,
            "effective": {"mode": effective.mode.unwrap_or(ego_core::config::Mode::Default),
                "sandbox": sandbox, "roots": effective.roots, "execPaths": effective.exec_paths},
            "warnings": effective.profile_warnings});
        self.controls.seed_profile(
            session,
            effective,
            profile,
            ceiling.map(str::to_owned),
            Some(capture),
        )?;
        Ok(result)
    }

    fn profile_selections(
        &self,
        session: SessionId,
        selections: ego_core::run::RunSelections,
    ) -> Result<ego_core::run::RunSelections, ControlError> {
        self.controls.profile_selections(session, selections)
    }

    fn initialize(&self, session: SessionId, root: RunRoot) -> SessionConfinementFuture {
        let mut initializations = match self.initializations.lock() {
            Ok(initializations) => initializations,
            Err(_) => {
                return Box::pin(async {
                    Err(ControlError::Internal(
                        "the ACP confinement initialization lock is poisoned".to_owned(),
                    ))
                });
            }
        };

        let (attempt, future) = match initializations.get(&session) {
            Some(Initialization::Ready { root: pinned }) => {
                if pinned != &root {
                    let refusal = Self::root_refusal(pinned, &root);
                    return Box::pin(async move { Err(refusal) });
                }
                return Box::pin(async { Ok(()) });
            }
            Some(Initialization::Pending {
                root: pinned,
                attempt,
                future,
            }) => {
                if pinned != &root {
                    let refusal = Self::root_refusal(pinned, &root);
                    return Box::pin(async move { Err(refusal) });
                }
                (Arc::clone(attempt), future.clone())
            }
            None => {
                // Every seat needs its account/profile snapshot, even when the
                // host supplied no optional profile metadata on new or load.
                let configured = self
                    .controls
                    .profile_selections(session, ego_core::run::RunSelections::empty())
                    .and_then(|selected| {
                        // A successor may already own its immutable profile snapshot.
                        // Do not re-resolve it from a subsequently edited config.
                        if selected.profile().is_some() || selected.ceiling_profile().is_some() {
                            return Ok(());
                        }
                        self.configure_profiles(session, &root, None, None)
                            .map(|_| ())
                    });
                if let Err(error) = configured {
                    return Box::pin(async move { Err(error) });
                }
                let attempt = Arc::new(());
                let future = initialize_once(
                    Arc::clone(&self.store),
                    Arc::clone(&self.controls),
                    match self.measurement_policies(session, &root) {
                        Ok(policies) => policies,
                        Err(error) => return Box::pin(async move { Err(error) }),
                    },
                    match self.controls.confinement_ceiling(session) {
                        Ok(ceiling) => ceiling,
                        Err(error) => return Box::pin(async move { Err(error) }),
                    },
                    self.cancel.clone(),
                    Arc::clone(&self.reporter),
                    session,
                )
                .boxed()
                .shared();
                initializations.insert(
                    session,
                    Initialization::Pending {
                        root: root.clone(),
                        attempt: Arc::clone(&attempt),
                        future: future.clone(),
                    },
                );
                (attempt, future)
            }
        };
        drop(initializations);

        let initializations = Arc::clone(&self.initializations);
        Box::pin(async move {
            let result = future.await;
            let mut states = initializations.lock().map_err(|_| {
                ControlError::Internal(
                    "the ACP confinement initialization lock is poisoned".to_owned(),
                )
            })?;
            let is_current = matches!(
                states.get(&session),
                Some(Initialization::Pending {
                    attempt: current,
                    ..
                }) if Arc::ptr_eq(current, &attempt)
            );
            if is_current {
                if result.is_ok() {
                    states.insert(session, Initialization::Ready { root });
                } else {
                    states.remove(&session);
                }
            }
            result
        })
    }

    fn observation(
        &self,
        session: SessionId,
        confinement: Confinement,
    ) -> Result<ego_core::permit::ExecObservation, ControlError> {
        self.controls.observation(session, confinement)
    }
}

fn read_directory_refusal(why: &str) -> ControlError {
    ControlError::Refused {
        control: "additionalDirectories",
        why: why.to_owned(),
    }
}

fn offered(ceiling: Confinement) -> impl Iterator<Item = Confinement> {
    Confinement::ALL.into_iter().filter(move |candidate| {
        candidate.within(ceiling)
            && (*candidate != Confinement::Adaptive
                || cfg!(target_os = "macos")
                || *candidate == ceiling)
    })
}

/// A failed optional offer is unavailable, not authority to replace the
/// selected ceiling. Its construction failure must not disable a valid seat.
fn measurement_policy<E: std::fmt::Display>(
    candidate: Confinement,
    ceiling: Confinement,
    policy: Result<ego_core::permit::RunConfinement, E>,
) -> Result<Option<ego_core::permit::RunConfinement>, E> {
    match policy {
        Ok(policy) => Ok(Some(policy)),
        Err(error) if candidate != ceiling => {
            tracing::debug!(%candidate, %error, "an optional ACP confinement policy is unavailable");
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Measure every confinement a session under `ceiling` may be offered, into
/// the process-wide capability cache. Safe to run ahead of any session: the
/// cache holds measurement facts only, and single-flights concurrent callers.
pub(crate) async fn warm_process_cache(
    ceiling: Confinement,
    cancel: CancelToken,
    root: &std::path::Path,
) -> Result<(), ControlError> {
    // Policies are built in offer order up to the first one that cannot be;
    // those before it are measured at once. The first error in offer order
    // wins, as if each level had been measured in turn.
    let mut policies = Vec::new();
    let mut refused = None;
    for confinement in offered(ceiling) {
        let policy = ego_tools::exec::admit_confinement(confinement, false, CanonPath::new(root))
            .map_err(|error| {
                ControlError::Internal(format!(
                    "the ACP confinement policy could not be constructed: {error}"
                ))
            });
        match measurement_policy(confinement, ceiling, policy) {
            Ok(Some(policy)) => policies.push(policy),
            Ok(None) => {}
            Err(error) => {
                refused = Some(error);
                break;
            }
        }
    }
    measure_levels(&policies, &cancel).await?;
    refused.map_or(Ok(()), Err)
}

/// Measure independent confinement levels at once, failing with the first
/// error in level order.
///
/// Each level owns its backend, scratch, fixtures and transcript, and the
/// process probe pool bounds the children of all of them together.
async fn measure_levels(
    policies: &[ego_core::permit::RunConfinement],
    cancel: &CancelToken,
) -> Result<(), ControlError> {
    let measured = futures::future::join_all(policies.iter().map(|policy| {
        RunEffectPorts::diagnostic_capabilities(policy, cancel.clone(), ExecLimits::default())
    }))
    .await;
    for (policy, result) in policies.iter().zip(measured) {
        result.map_err(|error| {
            ControlError::Internal(format!(
                "the `{}` ACP confinement could not be measured: {error}",
                policy.level()
            ))
        })?;
    }
    Ok(())
}

async fn initialize_once(
    store: Arc<JsonlStore>,
    controls: Arc<AcpSessionControls>,
    policies: Vec<ego_core::permit::RunConfinement>,
    ceiling: Confinement,
    cancel: CancelToken,
    reporter: Arc<Reporter>,
    session: SessionId,
) -> Result<(), ControlError> {
    // A background `session/new` probe must not hold the session writer lease:
    // the host may pause or close the newly returned session while measuring.
    // Warm the process cache first, then replay its transcript into this
    // session's ordinary evidence store under the short writer lease.
    // The per-level replay below hits the warmed cache and stays in order.
    let measured = futures::future::join_all(policies.iter().map(|policy| {
        RunEffectPorts::diagnostic_capabilities(policy, cancel.clone(), ExecLimits::default())
    }))
    .await;
    for result in measured {
        result.map_err(|error| ControlError::Internal(error.to_string()))?;
    }

    let clock = SystemClock;
    let opened = crate::session::open(store.as_ref(), &session, &clock).map_err(|error| {
        ControlError::Internal(format!(
            "the ACP session could not be opened for confinement measurement: {error}"
        ))
    })?;
    let evidence = opened
        .writer
        .evidence_store(SESSION_EVIDENCE_CAPACITY)
        .map_err(|error| {
            ControlError::Internal(format!(
                "the ACP session evidence store could not be opened: {error}"
            ))
        })?;

    let mut measured = Vec::new();
    for policy in policies {
        let confinement = policy.level();
        let config = ExecRunConfig::new(
            policy.clone(),
            evidence.clone(),
            cancel.clone(),
            ExecLimits::default(),
            HttpCallTimeout::default(),
            None,
            Arc::new(SystemResolver::new()),
        );
        let (observation, probe_evidence) =
            RunEffectPorts::observe(&config).await.map_err(|error| {
                ControlError::Internal(format!(
                    "the `{confinement}` ACP confinement could not be measured: {error}"
                ))
            })?;
        measured.push((confinement, policy, observation, probe_evidence));
    }

    let sink = NullSink;
    let mut journal = Journal::new(
        session,
        &opened.writer,
        &clock,
        &sink,
        Producer::Main,
        opened.state.clone(),
    );
    let turn = TurnId::new();
    let mut supported = Vec::new();
    let mut unsupported = Vec::new();
    let mut ceiling_capabilities = None;
    for (confinement, policy, observation, probe_evidence) in measured {
        journal
            .append(
                turn,
                None,
                None,
                EventKind::ExecutionMeasured {
                    observation: observation.clone(),
                    probe_evidence: probe_evidence.clone(),
                },
            )
            .map_err(|error| {
                ControlError::Internal(format!(
                    "the `{confinement}` ACP confinement observation could not be recorded: {error}"
                ))
            })?;

        if confinement == ceiling {
            ceiling_capabilities = Some(observation.capabilities());
        }

        match policy.requirements().check(observation.capabilities()) {
            Ok(()) => supported.push((confinement, observation)),
            Err(missing) => unsupported.push((
                confinement,
                missing
                    .with_probe_evidence(probe_evidence)
                    .from_backend(observation.backend().clone()),
            )),
        }
    }

    let ceiling_capabilities = ceiling_capabilities.ok_or_else(|| {
        ControlError::Internal("the effective ACP confinement ceiling was not measured".to_owned())
    })?;
    controls.seed_confinement(session, supported, unsupported)?;
    reporter.report(Ok(ceiling_capabilities));
    drop(journal);
    drop(evidence);
    drop(opened);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Catches: warmup stops at an invalid optional Adaptive source, or ignores
    // the same error when Adaptive is the selected ceiling.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn warmup_skips_invalid_optional_policy_but_refuses_selected_policy() {
        const TEST: &str = "acp_confinement::tests::warmup_skips_invalid_optional_policy_but_refuses_selected_policy";
        if std::env::var_os("EGO_ISOLATED_WARMUP_TEST").is_none() {
            let base = tempfile::tempdir().unwrap();
            let home = base.path().join("home");
            let root = base.path().join("workspace");
            std::fs::create_dir(&home).unwrap();
            std::fs::create_dir(&root).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env_clear()
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .env("HOME", &home)
                .env("EGO_HOME", &home)
                .env("TMPDIR", base.path())
                .env("EGO_ISOLATED_WARMUP_TEST", &root)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            return;
        }
        let root = std::path::PathBuf::from(std::env::var_os("EGO_ISOLATED_WARMUP_TEST").unwrap());
        warm_process_cache(Confinement::Off, CancelToken::new(), &root)
            .await
            .expect("invalid optional Adaptive must not stop Off warmup");
        let error = warm_process_cache(Confinement::Adaptive, CancelToken::new(), &root)
            .await
            .expect_err("the selected Adaptive policy must still refuse");
        assert!(
            error
                .to_string()
                .contains("adaptive source crosses a hard write floor"),
            "{error}"
        );
    }

    // Catches: warmup and session measurement offer different confinement sets.
    #[test]
    fn offered_confinements_preserve_each_ceiling_and_platform() {
        use Confinement::{Adaptive, Off, Ro, Workspace};
        for (ceiling, expected) in [
            (Ro, vec![Ro]),
            (Workspace, vec![Ro, Workspace]),
            (Adaptive, vec![Ro, Workspace, Adaptive]),
            (
                Off,
                if cfg!(target_os = "macos") {
                    vec![Ro, Workspace, Adaptive, Off]
                } else {
                    vec![Ro, Workspace, Off]
                },
            ),
        ] {
            assert_eq!(offered(ceiling).collect::<Vec<_>>(), expected, "{ceiling}");
        }
    }
}
