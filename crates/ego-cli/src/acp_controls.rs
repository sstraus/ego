//! The ACP connection's operator seat for model, effort, mode and sandbox.
//!
//! `2026-09-03-acp-host-control-is-negotiated-per-session.md` makes the
//! connected client the person in an ACP-owned turn. This is the other half
//! of that: the picker that person is offered, and what a pick actually does.
//!
//! Model, effort and mode are answered from the same two sources the terminal
//! picker uses — the discovered model catalogue and the workspace's resolved
//! configuration. Sandbox choices come from the process observations the ACP
//! initializer pins before this seat is exposed.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use ego_ai::catalogue::{ModelAvailability, ModelCatalogueSnapshot};
use ego_core::config::{ConnectionConfig, Effective, Mode, ModelRef};
use ego_core::control::{
    AudioInput, ControlError, ControlSelect, SessionControlChange, SessionControlState,
    SessionControls,
};
use ego_core::event::id::SessionId;
use ego_core::generator::types::ThinkingLevel;
use ego_core::permit::{Confinement, ExecObservation, MissingExecCaps};

use crate::model_picker::reasoning_levels;

/// What one ACP session's operator has picked, if anything.
#[derive(Debug, Clone, Default)]
struct Chosen {
    model: Option<ModelRef>,
    effort: Option<ThinkingLevel>,
    mode: Option<Mode>,
    sandbox: Option<Confinement>,
}

/// The measured confinement facts pinned before this session's picker exists.
#[derive(Debug, Clone)]
struct ConfinementMeasurements {
    supported: Vec<(Confinement, ExecObservation)>,
    unsupported: Vec<(Confinement, MissingExecCaps)>,
}

impl ConfinementMeasurements {
    fn observation(&self, confinement: Confinement) -> Option<&ExecObservation> {
        self.supported
            .iter()
            .find_map(|(candidate, observation)| (*candidate == confinement).then_some(observation))
    }

    fn refusal(&self, confinement: Confinement) -> Option<&MissingExecCaps> {
        self.unsupported
            .iter()
            .find_map(|(candidate, refusal)| (*candidate == confinement).then_some(refusal))
    }
}

#[derive(Debug, Clone)]
struct ProfileSeat {
    effective: Effective,
    profile: Option<String>,
    ceiling_profile: Option<String>,
    sandbox_ceiling: Confinement,
}

/// Everything one connection knows and may change for one session.
#[derive(Clone, Default)]
struct SessionSeat {
    capture: Option<Arc<crate::config::FrozenRunConfig>>,
    connection: Option<String>,
    /// The saved accounts a bound seat may move to when its model changes route.
    connections: BTreeMap<String, ConnectionConfig>,
    account_numbers: ego_core::config::AccountNumbers,
    catalogue: Option<ModelCatalogueSnapshot>,
    read_only_dir: Option<std::path::PathBuf>,
    write_scope: Option<std::path::PathBuf>,
    chosen: Chosen,
    confinement: Option<ConfinementMeasurements>,
    profile: Option<ProfileSeat>,
    prompt: Option<ego_core::config::SessionPromptOptions>,
}

impl std::fmt::Debug for SessionSeat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionSeat")
            .field("captured", &self.capture.is_some())
            .field("connection", &self.connection)
            .field("catalogue", &self.catalogue)
            .field("chosen", &self.chosen)
            .field("profile", &self.profile)
            .finish_non_exhaustive()
    }
}

/// One ACP connection's generation controls.
pub struct AcpSessionControls {
    store: Option<Arc<ego_tools::store::JsonlStore>>,
    model: Option<ModelRef>,
    effort: Option<ThinkingLevel>,
    mode: Mode,
    max_mode: Option<Mode>,
    judge_enabled: bool,
    /// The weakest confinement this connection may run at, and the value a
    /// session starts on.
    ///
    /// A ceiling rather than a default:
    /// `docs/guides/permissions.md`.
    /// The operator who spawned the process set it, and no message on this
    /// connection can move it.
    sandbox_ceiling: Confinement,
    catalogue: Option<ModelCatalogueSnapshot>,
    sessions: Mutex<HashMap<SessionId, SessionSeat>>,
}

impl std::fmt::Debug for AcpSessionControls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpSessionControls")
            .field("model", &self.model)
            .field("effort", &self.effort)
            .field("mode", &self.mode)
            .field("sandbox_ceiling", &self.sandbox_ceiling)
            .field("sessions", &self.sessions)
            .finish_non_exhaustive()
    }
}

impl AcpSessionControls {
    /// Seed the seat from the workspace configuration this connection serves.
    ///
    /// The catalogue is optional because discovery is an egress that can
    /// fail: a connection that could not enumerate models still offers mode,
    /// and offers only the configured model when one exists rather than a
    /// list it cannot vouch for.
    /// `ceiling` is the operator's, not the configuration's. It comes from
    /// `ego acp --sandbox`, and where that was not given it is the resolved
    /// `sandbox` — which for a headless untrusted resolution means the user
    /// layer, since Project and Local were discarded before this was read.
    pub fn new(
        effective: &Effective,
        ceiling: Confinement,
        catalogue: Option<ModelCatalogueSnapshot>,
    ) -> Self {
        let mut controls = Self::seeded(
            effective.model.clone(),
            effective.thinking,
            effective.mode.unwrap_or(Mode::Default),
            crate::model::permission_judge_model(
                effective.judge.as_ref(),
                effective.model.as_ref(),
            )
            .is_ok(),
            ceiling,
            catalogue,
        );
        controls.max_mode = effective.max_mode;
        controls
    }

    /// The resolved values and whether the permission judge is enabled, including
    /// the main-model fallback, without the rest of the configuration.
    /// This is the whole of what the seat needs, and
    /// saying so is what lets it be tested without building a workspace.
    pub fn seeded(
        model: Option<ModelRef>,
        effort: Option<ThinkingLevel>,
        mode: Mode,
        judge_enabled: bool,
        sandbox_ceiling: Confinement,
        catalogue: Option<ModelCatalogueSnapshot>,
    ) -> Self {
        Self {
            store: None,
            model,
            effort,
            mode,
            max_mode: None,
            judge_enabled,
            sandbox_ceiling,
            catalogue,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    /// Keep explicit model choices in the session journal across ACP connections.
    pub(crate) fn with_store(mut self, store: Arc<ego_tools::store::JsonlStore>) -> Self {
        self.store = Some(store);
        self
    }

    /// Reuse the seat's immutable policy rather than re-reading edited configuration.
    pub(crate) fn profile_effective(
        &self,
        session: SessionId,
        profile: Option<&str>,
        ceiling: Option<&str>,
    ) -> Result<Option<Effective>, ControlError> {
        let sessions = self.lock_sessions()?;
        let Some(pinned) = sessions
            .get(&session)
            .and_then(|seat| seat.profile.as_ref())
        else {
            return Ok(None);
        };
        if pinned.profile.as_deref() != profile || pinned.ceiling_profile.as_deref() != ceiling {
            return Err(ControlError::Refused {
                control: "profile",
                why: "session profile names are already pinned".into(),
            });
        }
        Ok(Some(pinned.effective.clone()))
    }

    pub(crate) fn captured_config(
        &self,
        session: SessionId,
    ) -> Result<Option<Arc<crate::config::FrozenRunConfig>>, ControlError> {
        Ok(self
            .lock_sessions()?
            .get(&session)
            .and_then(|seat| seat.capture.clone()))
    }

    /// Instance-capable seats retain one authority through live model switches.
    /// A seat bound to an ordinary account keeps its existing execution path.
    pub(crate) async fn execution_config(
        &self,
        request: &ego_core::run::RunPreparation,
    ) -> Result<Option<Arc<crate::config::FrozenRunConfig>>, ControlError> {
        let (capture, model, connection, profile) = {
            let sessions = self.lock_sessions()?;
            let Some(seat) = sessions.get(&request.run_id.session_id()) else {
                return Ok(None);
            };
            let Some(capture) = seat.capture.clone() else {
                return Ok(None);
            };
            (
                capture,
                seat.chosen.model.clone(),
                seat.connection.clone(),
                seat.profile
                    .as_ref()
                    .map(|profile| (profile.profile.clone(), profile.ceiling_profile.clone())),
            )
        };
        let mut args = crate::run::protocol_args(None, crate::cli::SessionShape::default());
        args.directory = Some(request.root.as_path().to_path_buf());
        args.model = request
            .selections
            .model()
            .or(model.as_ref())
            .map(|model| model.0.clone());
        args.connection = request
            .selections
            .connection()
            .map(str::to_owned)
            .or_else(|| connection.clone());
        if let Some((profile, ceiling)) = profile {
            args.profile = profile;
            args.profile_source = args
                .profile
                .as_ref()
                .map(|_| ego_core::config::Source::Flags);
            args.ceiling_profile = ceiling;
        }
        let effective = capture
            .resolve(&args)
            .map_err(|error| ControlError::Refused {
                control: "model",
                why: error.to_string(),
            })?;
        if connection.is_some() && crate::models::selected_instance_provider(&effective).is_none() {
            return Ok(None);
        }
        let trust = request
            .selections
            .trust()
            .unwrap_or(ego_core::config::Trust::Untrusted);
        let workspace = request.root.as_path().to_path_buf();
        let capture =
            tokio::task::spawn_blocking(move || capture.admit_workspace(&workspace, trust))
                .await
                .map_err(|error| {
                    ControlError::Internal(format!("workspace configuration task failed: {error}"))
                })?
                .map_err(|error| ControlError::Refused {
                    control: "model",
                    why: error.to_string(),
                })?;
        Ok(Some(Arc::new(capture)))
    }

    /// Pin profile policy before measurement or any prompt can start.
    pub(crate) fn seed_profile(
        &self,
        session: SessionId,
        effective: Effective,
        profile: Option<String>,
        ceiling_profile: Option<String>,
        capture: Option<Arc<crate::config::FrozenRunConfig>>,
    ) -> Result<(), ControlError> {
        let restored = self
            .store
            .as_ref()
            .map(|store| store.selected_connection(&session))
            .transpose()
            .map_err(|error| ControlError::Internal(error.to_string()))?
            .flatten();
        let selected =
            if let Some(provider) = crate::models::selected_instance_provider(&effective) {
                crate::models::instance_discovery_connection(
                    &effective.providers,
                    &effective.connections,
                    &effective.account_numbers,
                    restored.as_deref().or(effective.connection.as_deref()),
                    Some(provider),
                )
                .map(|connection| connection.map(|(id, _)| id))
            } else {
                let vendor = effective
                    .model
                    .as_ref()
                    .and_then(|model| model.0.split_once('/'))
                    .map(|(route, _)| crate::auth::connection_vendor(route));
                ego_core::config::select_connection(
                    &effective.connections,
                    &effective.account_numbers,
                    restored.as_deref().or(effective.connection.as_deref()),
                    if restored.is_some() { None } else { vendor },
                )
                .map(|connection| connection.map(|(id, _)| id.to_owned()))
            }
            .map_err(|why| ControlError::Refused {
                control: "connection",
                why,
            })?;
        let mut sessions = self.lock_sessions()?;
        let seat = sessions.entry(session).or_default();
        if let Some(pinned) = &seat.profile {
            return if pinned.profile == profile
                && pinned.ceiling_profile == ceiling_profile
                && pinned.effective == effective
            {
                Ok(())
            } else {
                Err(ControlError::Refused {
                    control: "profile",
                    why: "profile settings changed after this session started; start a new session to use them"
                        .into(),
                })
            };
        }
        if seat.confinement.is_some() || seat.profile.is_some() {
            return Err(ControlError::Refused {
                control: "profile",
                why: "session policy is already pinned".into(),
            });
        }
        let selected_sandbox = effective.sandbox.unwrap_or_default();
        let sandbox_ceiling = if selected_sandbox.within(self.sandbox_ceiling) {
            selected_sandbox
        } else {
            self.sandbox_ceiling
        };
        let catalogue = if selected.is_some() || !effective.providers.instances.is_empty() {
            Some(
                crate::models::saved_catalogue_snapshot(&effective, selected.as_deref()).map_err(
                    |why| ControlError::Refused {
                        control: "connection",
                        why,
                    },
                )?,
            )
        } else {
            None
        };
        if selected.is_none()
            && !effective.providers.instances.is_empty()
            && capture.is_none()
            && seat.capture.is_none()
        {
            return Err(ControlError::Refused {
                control: "model",
                why: "instance-capable sessions require captured configuration authority".into(),
            });
        }
        if crate::models::selected_instance_provider(&effective).is_some() {
            let model = effective
                .model
                .as_ref()
                .expect("instance selection has a model");
            let entry = catalogue.as_ref().and_then(|catalogue| {
                catalogue
                    .models
                    .iter()
                    .find(|entry| entry.slug.to_string() == model.0)
            });
            if !entry.is_some_and(|entry| entry.availability == ModelAvailability::Available) {
                return Err(ControlError::Refused {
                    control: "model",
                    why: format!(
                        "configured instance model '{}' has no available admitted definition or credential",
                        model.0
                    ),
                });
            }
        }
        seat.catalogue = catalogue;
        if !effective.providers.instances.is_empty() && seat.capture.is_none() {
            seat.capture = capture;
        }
        seat.connection = selected;
        seat.connections.clone_from(&effective.connections);
        seat.account_numbers.clone_from(&effective.account_numbers);
        // Ordinary accounts retain their existing policy. Configured instances also
        // pin default-profile settings so a later save cannot rebind the seat.
        if profile.is_some()
            || ceiling_profile.is_some()
            || (seat.connection.is_none() && !effective.providers.instances.is_empty())
        {
            seat.profile = Some(ProfileSeat {
                effective,
                profile,
                ceiling_profile,
                sandbox_ceiling,
            });
        }
        Ok(())
    }

    pub(crate) fn seed_write_scope(
        &self,
        session: SessionId,
        path: std::path::PathBuf,
    ) -> Result<(), ControlError> {
        let mut sessions = self.lock_sessions()?;
        let seat = sessions.entry(session).or_default();
        if seat.write_scope.as_ref().is_some_and(|old| old != &path) {
            return Err(ControlError::Refused {
                control: "writeScope",
                why: "the session write scope is immutable".into(),
            });
        }
        seat.write_scope = Some(path);
        Ok(())
    }

    pub(crate) fn seed_read_only_dir(
        &self,
        session: SessionId,
        path: std::path::PathBuf,
    ) -> Result<(), ControlError> {
        let mut sessions = self.lock_sessions()?;
        let seat = sessions.entry(session).or_default();
        if seat
            .read_only_dir
            .as_ref()
            .is_some_and(|pinned| pinned != &path)
        {
            return Err(ControlError::Refused {
                control: "additionalDirectories",
                why: "the session read-only directory is already pinned".into(),
            });
        }
        seat.read_only_dir = Some(path);
        Ok(())
    }

    /// Replace an admitted session's read-only directory and drop the
    /// confinement measured for the old one, so the session is measured again
    /// before its next run.
    pub(crate) fn replace_read_only_dir(
        &self,
        session: SessionId,
        path: std::path::PathBuf,
    ) -> Result<(), ControlError> {
        let mut sessions = self.lock_sessions()?;
        let seat = sessions.entry(session).or_default();
        seat.read_only_dir = Some(path);
        seat.confinement = None;
        Ok(())
    }

    pub(crate) fn seed_prompt(
        &self,
        session: SessionId,
        options: ego_core::config::SessionPromptOptions,
    ) -> Result<(), ControlError> {
        self.lock_sessions()?.entry(session).or_default().prompt = Some(options);
        Ok(())
    }

    pub(crate) fn profile_selections(
        &self,
        session: SessionId,
        mut selections: ego_core::run::RunSelections,
    ) -> Result<ego_core::run::RunSelections, ControlError> {
        let sessions = self.lock_sessions()?;
        if let Some(id) = sessions
            .get(&session)
            .and_then(|seat| seat.connection.as_ref())
        {
            selections = selections.with_connection(Some(id.clone()));
        }
        if let Some(path) = sessions
            .get(&session)
            .and_then(|seat| seat.read_only_dir.as_ref())
        {
            selections = selections.with_read_only_dir(path.clone());
        }
        if let Some(path) = sessions
            .get(&session)
            .and_then(|seat| seat.write_scope.as_ref())
        {
            selections = selections.with_write_scope(path.clone());
        }
        if let Some(prompt) = sessions.get(&session).and_then(|seat| seat.prompt.as_ref()) {
            selections = selections.with_prompt_options(prompt.clone());
        }
        if let Some(profile) = sessions
            .get(&session)
            .and_then(|seat| seat.profile.as_ref())
        {
            if let Some(name) = &profile.profile {
                selections = selections.with_profile_name(name);
            }
            if let Some(name) = &profile.ceiling_profile {
                selections = selections.with_ceiling_profile(name);
            }
        }
        Ok(selections)
    }

    pub(crate) fn confinement_ceiling(
        &self,
        session: SessionId,
    ) -> Result<Confinement, ControlError> {
        let sessions = self.lock_sessions()?;
        Ok(sessions
            .get(&session)
            .map_or(self.sandbox_ceiling, |seat| self.session_ceiling(seat)))
    }

    fn session_ceiling(&self, seat: &SessionSeat) -> Confinement {
        seat.profile
            .as_ref()
            .map_or(self.sandbox_ceiling, |profile| profile.sandbox_ceiling)
    }

    fn session_max_mode(&self, seat: &SessionSeat) -> Option<Mode> {
        seat.profile
            .as_ref()
            .map_or(self.max_mode, |profile| profile.effective.max_mode)
    }

    fn lock_sessions(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, HashMap<SessionId, SessionSeat>>, ControlError> {
        self.sessions
            .lock()
            .map_err(|_| ControlError::Internal("the ACP control lock is poisoned".to_owned()))
    }

    fn uninitialized() -> ControlError {
        ControlError::Internal(
            "the ACP sandbox options were read before confinement initialization completed"
                .to_owned(),
        )
    }

    /// Install the complete measured offer exactly once.
    ///
    /// Validation happens before the session map is touched, so duplicate or
    /// contradictory rows cannot leave a partial offer behind. The adapter
    /// calls this only after every corresponding observation event is durable.
    pub fn seed_confinement(
        &self,
        session: SessionId,
        supported: Vec<(Confinement, ExecObservation)>,
        unsupported: Vec<(Confinement, MissingExecCaps)>,
    ) -> Result<(), ControlError> {
        let mut seen = Vec::new();
        for confinement in supported
            .iter()
            .map(|(confinement, _)| *confinement)
            .chain(unsupported.iter().map(|(confinement, _)| *confinement))
        {
            if seen.contains(&confinement) {
                return Err(ControlError::Internal(format!(
                    "the ACP confinement measurement contains duplicate `{confinement}` rows"
                )));
            }
            seen.push(confinement);
        }

        let measurements = ConfinementMeasurements {
            supported: Confinement::ALL
                .into_iter()
                .filter_map(|candidate| {
                    supported
                        .iter()
                        .find(|(confinement, _)| *confinement == candidate)
                        .cloned()
                })
                .collect(),
            unsupported: Confinement::ALL
                .into_iter()
                .filter_map(|candidate| {
                    unsupported
                        .iter()
                        .find(|(confinement, _)| *confinement == candidate)
                        .cloned()
                })
                .collect(),
        };
        let selected_model = self
            .store
            .as_ref()
            .map(|store| store.selected_model(&session))
            .transpose()
            .map_err(|error| ControlError::Internal(error.to_string()))?
            .flatten();
        let mut sessions = self.lock_sessions()?;
        let seat = sessions.entry(session).or_default();
        if seat.confinement.is_some() {
            return Err(ControlError::Internal(
                "the ACP confinement measurements for this session are already pinned".to_owned(),
            ));
        }
        if let Some(model) = &selected_model
            && let Some(account) = rebinding(
                &seat.connections,
                &seat.account_numbers,
                seat.connection.as_deref(),
                model,
            )?
        {
            seat.connection = account;
        }
        seat.chosen.model = selected_model.or_else(|| seat.chosen.model.clone());
        seat.confinement = Some(measurements);
        Ok(())
    }

    /// Read the immutable observation paired with one supported picker value.
    pub fn observation(
        &self,
        session: SessionId,
        confinement: Confinement,
    ) -> Result<ExecObservation, ControlError> {
        let sessions = self.lock_sessions()?;
        let seat = sessions.get(&session).ok_or_else(Self::uninitialized)?;
        if !confinement.within(self.session_ceiling(seat)) {
            return Err(self.ceiling_refusal());
        }
        let measurements = seat.confinement.as_ref().ok_or_else(Self::uninitialized)?;
        if let Some(observation) = measurements.observation(confinement) {
            return Ok(observation.clone());
        }
        if let Some(missing) = measurements.refusal(confinement) {
            return Err(ControlError::MissingCapabilities {
                control: "sandbox",
                value: confinement.as_str().to_owned(),
                missing: Box::new(missing.clone()),
            });
        }
        Err(ControlError::Unavailable {
            control: "sandbox",
            value: confinement.as_str().to_owned(),
        })
    }

    fn ceiling_refusal(&self) -> ControlError {
        ControlError::Refused {
            control: "sandbox",
            why: format!(
                "this connection was started at `{}`, and a session can only be confined further than that, never less",
                self.sandbox_ceiling
            ),
        }
    }

    /// Every model this connection can actually run, current one included
    /// when selection has resolved one.
    ///
    /// A configured model remains present even when discovery never saw it: a
    /// host that cannot re-select what the session started with would be
    /// looking at a picker that disagrees with the run.
    fn models(
        &self,
        current: Option<&ModelRef>,
        catalogue: Option<&ModelCatalogueSnapshot>,
    ) -> Vec<ModelRef> {
        let mut models: Vec<_> = current.cloned().into_iter().collect();
        if let Some(catalogue) = catalogue {
            for model in catalogue
                .models
                .iter()
                .filter(|entry| matches!(entry.availability, ModelAvailability::Available))
                .map(|entry| ModelRef(entry.slug.to_string()))
            {
                if !models.contains(&model) {
                    models.push(model);
                }
            }
        }
        models
    }

    /// Exactly the efforts this model accepts, or `None` when nobody knows.
    ///
    /// `None` is not "all seven": a model whose reasoning support is unknown,
    /// or that discovery never saw, has nobody vouching for any level, and an
    /// effort the provider rejects would break the next generation. This is
    /// the list a change is validated against, so it must never be widened to
    /// accommodate what is already set.
    fn accepted(
        &self,
        model: &ModelRef,
        catalogue: Option<&ModelCatalogueSnapshot>,
    ) -> Option<Vec<ThinkingLevel>> {
        reasoning_levels(catalogue?, &model.0).ok()
    }

    fn resolved_effort(
        &self,
        model: &ModelRef,
        explicit: Option<ThinkingLevel>,
        catalogue: Option<&ModelCatalogueSnapshot>,
    ) -> Option<ThinkingLevel> {
        let row = catalogue?
            .models
            .iter()
            .find(|entry| entry.slug.to_string() == model.0)?;
        row.capabilities.resolve_reasoning_effort(explicit).ok()
    }

    /// What the effort picker offers for this model, with the value in force
    /// always present.
    ///
    /// Distinct from [`Self::accepted`] on purpose. Configuration can seed a
    /// session on an effort its model does not accept; dropping that value
    /// from the offer would leave a host looking at a picker whose current
    /// value is not one of the choices, which no client can render honestly.
    /// Showing it is not endorsing it — [`Self::stage`] still refuses to move
    /// *to* a level the model rejects.
    fn efforts(
        &self,
        model: Option<&ModelRef>,
        current: Option<ThinkingLevel>,
        catalogue: Option<&ModelCatalogueSnapshot>,
    ) -> Vec<ThinkingLevel> {
        let current = current.filter(|level| *level != ThinkingLevel::ProviderDefault);
        let Some(model) = model else {
            return Vec::new();
        };
        let Some(mut efforts) = self.accepted(model, catalogue) else {
            return current.into_iter().collect();
        };
        if let Some(current) = current
            && !efforts.contains(&current)
        {
            efforts.push(current);
            efforts.sort_unstable();
        }
        efforts
    }

    fn selected_connection(&self, session: SessionId) -> Result<Option<String>, ControlError> {
        self.store
            .as_ref()
            .map(|store| store.selected_connection(&session))
            .transpose()
            .map(Option::flatten)
            .map_err(|error| ControlError::Internal(error.to_string()))
    }

    fn current_model<'a>(&'a self, seat: &'a SessionSeat) -> Option<&'a ModelRef> {
        seat.chosen.model.as_ref().or_else(|| {
            seat.profile
                .as_ref()
                .map_or(self.model.as_ref(), |profile| {
                    profile.effective.model.as_ref()
                })
        })
    }

    /// One model-selection policy for both the offer and its admission.
    fn model_change(
        &self,
        seat: &SessionSeat,
        model: &ModelRef,
        ran: Option<&str>,
    ) -> Result<Option<Option<String>>, ControlError> {
        // Keeping the current model changes neither account nor effort. It must
        // remain selectable even when discovery cannot establish its support.
        if self.current_model(seat) == Some(model) {
            return Ok(None);
        }
        let profile = seat.profile.as_ref().map(|profile| &profile.effective);
        let default_effort = profile.map_or(self.effort, |effective| effective.thinking);
        let catalogue = seat.catalogue.as_ref().or(if seat.connection.is_none() {
            self.catalogue.as_ref()
        } else {
            None
        });
        // Re-validating here is not distrust of the adapter: the seat
        // is the only thing that knows the catalogue, and a model
        // change can leave the effort behind on a model that does not
        // accept it.
        let explicit_effort = seat.chosen.effort.or(default_effort);
        if explicit_effort.is_some()
            && self
                .resolved_effort(model, explicit_effort, catalogue)
                .is_none()
        {
            return Err(ControlError::Refused {
                control: "model",
                why: format!("`{model}` does not accept the explicit reasoning effort in force"),
            });
        }
        let account = rebinding(
            &seat.connections,
            &seat.account_numbers,
            seat.connection.as_deref(),
            model,
        )?;
        // A protocol session admits its account once, with its run.
        // After that, a pick on another provider could only fail at
        // the next generation, so it is refused while it can be.
        if account.is_some()
            && let Some(ran) = ran
        {
            let account = seat.connections.get(ran).map_or_else(
                || ran.to_owned(),
                |account| format!("{} ({ran})", account.name),
            );
            return Err(ControlError::Refused {
                control: "model",
                why: format!(
                    "this session already runs on account {account}, and `{model}` needs another provider's account; start a new session with that model"
                ),
            });
        }
        Ok(account)
    }

    fn compose(
        &self,
        session: SessionId,
        seat: &SessionSeat,
    ) -> Result<SessionControlState, ControlError> {
        let catalogue = seat.catalogue.as_ref().or(if seat.connection.is_none() {
            self.catalogue.as_ref()
        } else {
            None
        });
        let measured = seat.confinement.as_ref().ok_or_else(Self::uninitialized)?;
        let chosen = &seat.chosen;
        let profile = seat.profile.as_ref().map(|profile| &profile.effective);
        let model = self.current_model(seat).cloned();
        let explicit_effort = chosen
            .effort
            .or_else(|| profile.map_or(self.effort, |effective| effective.thinking))
            .filter(|level| *level != ThinkingLevel::ProviderDefault);
        let effort = model.as_ref().and_then(|model| {
            explicit_effort.or_else(|| self.resolved_effort(model, None, catalogue))
        });
        let mode = chosen.mode.unwrap_or_else(|| {
            profile.map_or(self.mode, |effective| {
                effective.mode.unwrap_or(Mode::Default)
            })
        });
        let ran = self.selected_connection(session)?;
        let available: Vec<ModelRef> = self
            .models(model.as_ref(), catalogue)
            .into_iter()
            .filter(|model| self.model_change(seat, model, ran.as_deref()).is_ok())
            .collect();
        Ok(SessionControlState {
            auto_unavailable_reason: self.auto_unavailable_reason(seat),
            model_labels: model_labels(&available, catalogue),
            model: ControlSelect {
                available,
                current: model.clone(),
                chosen: chosen.model.clone(),
            },
            effort: ControlSelect {
                available: self.efforts(model.as_ref(), effort, catalogue),
                current: effort.filter(|level| *level != ThinkingLevel::ProviderDefault),
                chosen: chosen
                    .effort
                    .filter(|level| *level != ThinkingLevel::ProviderDefault),
            },
            mode: ControlSelect {
                available: self
                    .modes(self.permission_judge_enabled(seat))
                    .into_iter()
                    .filter(|mode| {
                        self.session_max_mode(seat)
                            .is_none_or(|maximum| mode.within(maximum))
                    })
                    .collect(),
                current: Some(mode),
                chosen: chosen.mode,
            },
            sandbox: ControlSelect {
                available: self.sandboxes(measured, self.session_ceiling(seat)),
                current: Some(chosen.sandbox.unwrap_or(self.session_ceiling(seat))),
                chosen: chosen.sandbox,
            },
        })
    }

    /// Every measured confinement at least as strong as the ceiling.
    ///
    /// An unsupported configured ceiling remains the effective current value
    /// so the next prompt can refuse it with its typed measurement. It is not
    /// silently replaced by a different sandbox merely to keep the current
    /// value inside the picker offer.
    fn sandboxes(
        &self,
        measured: &ConfinementMeasurements,
        ceiling: Confinement,
    ) -> Vec<Confinement> {
        measured
            .supported
            .iter()
            .map(|(confinement, _)| *confinement)
            .filter(|confinement| confinement.within(ceiling))
            .collect()
    }

    fn permission_judge_enabled(&self, seat: &SessionSeat) -> bool {
        seat.profile.as_ref().map_or(self.judge_enabled, |profile| {
            crate::model::permission_judge_model(
                profile.effective.judge.as_ref(),
                profile.effective.model.as_ref(),
            )
            .is_ok()
        })
    }

    fn auto_unavailable_reason(&self, seat: &SessionSeat) -> Option<String> {
        if let Some(maximum) = self.session_max_mode(seat)
            && !Mode::Auto.within(maximum)
        {
            return Some(format!("mode auto exceeds session max_mode {maximum}"));
        }
        (!self.permission_judge_enabled(seat))
            .then(|| crate::model::PERMISSION_JUDGE_DISABLED.to_owned())
    }

    /// An unset judge uses the main model; only explicit disablement removes auto.
    fn modes(&self, judge_enabled: bool) -> Vec<Mode> {
        Mode::SELECTABLE
            .into_iter()
            .filter(|mode| judge_enabled || *mode != Mode::Auto)
            .collect()
    }
}

impl AcpSessionControls {
    /// Whether the catalogue says `model` takes audio; `None` when it does not know the row.
    fn model_takes_audio(
        model: &ModelRef,
        catalogue: Option<&ModelCatalogueSnapshot>,
    ) -> Option<bool> {
        let row = catalogue?
            .models
            .iter()
            .find(|entry| entry.slug.to_string() == model.0)?;
        Some(
            row.capabilities.audio_input
                == ego_core::generator::capabilities::AudioInputSupport::SupportedWav,
        )
    }
}

impl SessionControls for AcpSessionControls {
    fn audio_input(&self, session: Option<SessionId>) -> AudioInput {
        let Some(session) = session else {
            // Before any session: every model the connection could offer.
            let models = self.models(self.model.as_ref(), self.catalogue.as_ref());
            let mut all = !models.is_empty();
            for model in &models {
                match Self::model_takes_audio(model, self.catalogue.as_ref()) {
                    Some(true) => {}
                    Some(false) => {
                        return AudioInput::Unsupported {
                            model: model.0.clone(),
                        };
                    }
                    None => all = false,
                }
            }
            return if all {
                AudioInput::Supported
            } else {
                AudioInput::Unknown
            };
        };
        let Ok(sessions) = self.lock_sessions() else {
            return AudioInput::Unknown;
        };
        let Some(seat) = sessions.get(&session) else {
            return AudioInput::Unknown;
        };
        let catalogue = seat.catalogue.as_ref().or(if seat.connection.is_none() {
            self.catalogue.as_ref()
        } else {
            None
        });
        let Some(model) = self
            .compose(session, seat)
            .ok()
            .and_then(|state| state.model.current)
        else {
            return AudioInput::Unknown;
        };
        match Self::model_takes_audio(&model, catalogue) {
            Some(true) => AudioInput::Supported,
            Some(false) => AudioInput::Unsupported { model: model.0 },
            None => AudioInput::Unknown,
        }
    }

    fn state(&self, session: SessionId) -> Result<SessionControlState, ControlError> {
        let sessions = self.lock_sessions()?;
        let seat = sessions.get(&session).ok_or_else(Self::uninitialized)?;
        self.compose(session, seat)
    }

    fn stage(
        &self,
        session: SessionId,
        change: SessionControlChange,
    ) -> Result<SessionControlState, ControlError> {
        let mut sessions = self.lock_sessions()?;
        let seat = sessions.get_mut(&session).ok_or_else(Self::uninitialized)?;
        let measured = seat.confinement.as_ref().ok_or_else(Self::uninitialized)?;
        let max_mode = self.session_max_mode(seat);
        let sandbox_ceiling = self.session_ceiling(seat);
        let profile = seat.profile.as_ref().map(|profile| &profile.effective);
        let default_model =
            profile.map_or(self.model.as_ref(), |effective| effective.model.as_ref());
        let catalogue = seat.catalogue.as_ref().or(if seat.connection.is_none() {
            self.catalogue.as_ref()
        } else {
            None
        });
        let judge_enabled = self.permission_judge_enabled(seat);
        match change {
            SessionControlChange::Model(model) => {
                if self.current_model(seat) == Some(&model) {
                    return self.compose(session, seat);
                }
                let ran = self.selected_connection(session)?;
                let account = self.model_change(seat, &model, ran.as_deref())?;
                if let Some(store) = &self.store {
                    store
                        .record_model_selection(&session, model.clone())
                        .map_err(|error| ControlError::Internal(error.to_string()))?;
                }
                if let Some(account) = account {
                    seat.connection = account;
                }
                seat.chosen.model = Some(model);
            }
            SessionControlChange::Effort(effort) => {
                let model = seat.chosen.model.as_ref().or(default_model);
                if effort == ThinkingLevel::ProviderDefault
                    || model
                        .and_then(|model| self.resolved_effort(model, Some(effort), catalogue))
                        .is_none()
                {
                    return Err(ControlError::Unavailable {
                        control: "effort",
                        value: effort.as_str().to_owned(),
                    });
                }
                seat.chosen.effort = Some(effort);
            }
            SessionControlChange::Mode(mode) => {
                if let Some(maximum) = max_mode
                    && !mode.within(maximum)
                {
                    return Err(ControlError::Refused {
                        control: "mode",
                        why: format!("mode {mode} exceeds session max_mode {maximum}"),
                    });
                }
                if !self.modes(judge_enabled).contains(&mode) {
                    return Err(ControlError::Refused {
                        control: "mode",
                        why: match mode {
                            Mode::Auto => crate::model::PERMISSION_JUDGE_DISABLED.to_owned(),
                            other => format!("`{other}` is not offered on this connection"),
                        },
                    });
                }
                seat.chosen.mode = Some(mode);
            }
            SessionControlChange::Sandbox(confinement) => {
                // `Refused`, not `Unavailable`. A weaker confinement is a real
                // value that this connection may not reach, and telling the
                // host to "pick from the list" would suggest the list is
                // merely incomplete rather than deliberately capped.
                if !confinement.within(sandbox_ceiling) {
                    return Err(self.ceiling_refusal());
                }
                if let Some(missing) = measured.refusal(confinement) {
                    return Err(ControlError::MissingCapabilities {
                        control: "sandbox",
                        value: confinement.as_str().to_owned(),
                        missing: Box::new(missing.clone()),
                    });
                }
                if measured.observation(confinement).is_none() {
                    return Err(ControlError::Unavailable {
                        control: "sandbox",
                        value: confinement.as_str().to_owned(),
                    });
                }
                seat.chosen.sandbox = Some(confinement);
            }
        }
        self.compose(session, seat)
    }
}

/// The catalogue label of every offered model that has one. Same formatter as
/// the terminal picker, so both selectors spell a model alike.
fn model_labels(
    available: &[ModelRef],
    catalogue: Option<&ModelCatalogueSnapshot>,
) -> BTreeMap<String, String> {
    let Some(catalogue) = catalogue else {
        return BTreeMap::new();
    };
    catalogue
        .models
        .iter()
        .filter_map(|entry| {
            let id = entry.slug.to_string();
            available.iter().any(|model| model.0 == id).then_some(())?;
            let label =
                ego_ai::service_tier::picker_label(entry.display_name.as_deref(), &entry.slug)?;
            Some((id, label))
        })
        .collect()
}

/// Where a bound seat's account moves when its model moves to `model`.
///
/// `None` keeps the binding. A bound seat runs each route on that route's own
/// account, selected as an explicit `--model` on `ego run` or `ego resume`
/// selects it, so the next run never carries an account that cannot serve
/// its model. An unbound seat has nothing to move: its run selects by vendor.
fn rebinding(
    connections: &BTreeMap<String, ConnectionConfig>,
    numbers: &ego_core::config::AccountNumbers,
    bound: Option<&str>,
    model: &ModelRef,
) -> Result<Option<Option<String>>, ControlError> {
    let (Some(bound), Some((route, _))) = (bound, model.0.split_once('/')) else {
        return Ok(None);
    };
    if connections
        .get(bound)
        .is_some_and(|account| crate::auth::connection_route(account) == route)
    {
        return Ok(None);
    }
    crate::models::route_account(connections, numbers, route)
        .map(|account| Some(account.map(|(id, _)| id)))
        .map_err(|why| ControlError::Refused {
            control: "model",
            why: format!("`{model}` has no single saved account for route {route}: {why}"),
        })
}

#[cfg(test)]
mod named_connection_tests {
    use super::*;
    use ego_core::config::{ConfigLayer, Source, Trust, resolve};
    use ego_core::event::domain::{DomainEvent, Envelope, EventKind};
    use ego_core::event::id::{EventId, Producer, Seq, TurnId};
    use ego_core::event::time::Timestamp;
    use ego_core::run::RunSelections;
    use ego_core::store::session_store::SessionStore;

    // Catches: a queued workspace read holding the shared ACP seat lock.
    #[test]
    fn execution_config_releases_seats_before_workspace_read() {
        use ego_core::run::{RunId, RunOrigin, RunPreparation, RunRoot};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let workspace = tempfile::tempdir().unwrap();
            let args = crate::run::protocol_args(None, crate::cli::SessionShape::default());
            let controls = AcpSessionControls::seeded(
                None,
                None,
                Mode::Default,
                false,
                Confinement::default(),
                None,
            );
            let session = SessionId::new();
            controls
                .lock_sessions()
                .unwrap()
                .entry(session)
                .or_default()
                .capture = Some(Arc::new(crate::config::FrozenRunConfig::from_layers(
                Vec::new(),
                &args,
                Trust::Untrusted,
            )));
            let request = RunPreparation {
                run_id: RunId::new(session, uuid::Uuid::now_v7()),
                invocation: ego_core::evidence::RunInvocationId::new(),
                root: RunRoot::new(workspace.path()).unwrap(),
                selections: RunSelections::new(None, None, None, None, None)
                    .with_trust(Trust::Trusted),
                continuation: false,
                origin: RunOrigin::TopLevel,
            };
            let (release, queued) = std::sync::mpsc::channel::<()>();
            let busy = tokio::task::spawn_blocking(move || queued.recv());
            let prepare = controls.execution_config(&request);
            tokio::pin!(prepare);
            let first = futures::poll!(&mut prepare);
            let available = controls.sessions.try_lock().is_ok();
            drop(release);
            assert!(first.is_pending(), "workspace read ran on the async worker");
            assert!(available, "pending workspace read holds every seat");
            assert!(prepare.await.unwrap().is_some());
            assert!(busy.await.unwrap().is_err());
        });
    }

    // Catches: a seat bound to one account offering only that account's route,
    // a pick on another signed-in route that keeps the old account (the next
    // run then fails on the route mismatch), and a route nobody signed in to
    // being offered.
    #[test]
    fn bound_seat_offers_and_follows_other_signed_in_routes() {
        const CHILD: &str = "EGO_ACP_ROUTE_SEAT_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let home = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "acp_controls::named_connection_tests::bound_seat_offers_and_follows_other_signed_in_routes",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("EGO_HOME", home.path())
                .env("ACP_ROUTE_OPENAI_KEY", "key-openai")
                .env("ACP_ROUTE_ANTHROPIC_KEY", "key-anthropic")
                .env_remove("ACP_ROUTE_GEMINI_KEY")
                .env_remove("GEMINI_API_KEY")
                .env_remove("GOOGLE_API_KEY")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let text = "model='openai/gpt-6.1-sol'\n[connections.work_openai]\nname='Work'\nvendor='openai'\naccess='key'\nkey_env='ACP_ROUTE_OPENAI_KEY'\n[connections.work_anthropic]\nname='Work'\nvendor='anthropic'\naccess='key'\nkey_env='ACP_ROUTE_ANTHROPIC_KEY'\n[connections.work_gemini]\nname='Work'\nvendor='gemini'\naccess='key'\nkey_env='ACP_ROUTE_GEMINI_KEY'\n";
        let effective = resolve(
            &[ConfigLayer::parse(Source::User, text).unwrap()],
            Trust::Untrusted,
            None,
        )
        .unwrap();
        let session = SessionId::new();
        let controls = AcpSessionControls::new(&effective, Confinement::Off, None);
        controls
            .seed_profile(session, effective.clone(), None, None, None)
            .unwrap();
        controls
            .seed_confinement(session, Vec::new(), Vec::new())
            .unwrap();
        let connection = |controls: &AcpSessionControls| {
            controls
                .profile_selections(session, RunSelections::empty())
                .unwrap()
                .connection()
                .map(str::to_owned)
        };
        assert_eq!(connection(&controls).as_deref(), Some("work_openai"));
        let offered: Vec<String> = controls
            .state(session)
            .unwrap()
            .model
            .available
            .into_iter()
            .map(|model| model.0)
            .collect();
        assert!(
            offered.iter().any(|model| model == "openai/gpt-6.1-sol"),
            "{offered:?}"
        );
        assert!(
            offered
                .iter()
                .any(|model| model == "anthropic/claude-opus-5-5"),
            "a signed-in route must be offered: {offered:?}"
        );
        assert!(
            !offered.iter().any(|model| model.starts_with("gemini/")),
            "a route without a credential must not be offered: {offered:?}"
        );

        let staged = controls
            .stage(
                session,
                SessionControlChange::Model(ModelRef("anthropic/claude-opus-5-5".into())),
            )
            .unwrap();
        assert_eq!(staged.model.current.unwrap().0, "anthropic/claude-opus-5-5");
        assert_eq!(connection(&controls).as_deref(), Some("work_anthropic"));
        assert!(
            staged
                .model
                .available
                .iter()
                .any(|model| model.0 == "openai/gpt-6.1-sol"),
            "the original route stays selectable after a switch"
        );

        controls
            .stage(
                session,
                SessionControlChange::Model(ModelRef("openai/gpt-6.1-sol".into())),
            )
            .unwrap();
        assert_eq!(connection(&controls).as_deref(), Some("work_openai"));

        // A session whose run already admitted its account cannot move it.
        let journal = tempfile::tempdir().unwrap();
        let store = Arc::new(ego_tools::store::JsonlStore::new(
            journal.path(),
            journal.path(),
            Box::new(ego_tools::store::OsIo),
        ));
        let ran = SessionId::new();
        store
            .append(
                &ran,
                &DomainEvent {
                    env: Envelope {
                        seq: { Seq::ZERO }.next(),
                        id: EventId::new(),
                        turn: TurnId::new(),
                        item: None,
                        parent: None,
                        ts: Timestamp::from_millis(1),
                        producer: Producer::Main,
                    },
                    kind: EventKind::SessionSelectionsSelected {
                        selections: RunSelections::empty()
                            .with_connection(Some("work_openai".into())),
                    },
                },
            )
            .unwrap();
        let controls =
            AcpSessionControls::new(&effective, Confinement::Off, None).with_store(store);
        controls
            .seed_profile(ran, effective, None, None, None)
            .unwrap();
        controls
            .seed_confinement(ran, Vec::new(), Vec::new())
            .unwrap();
        let refused = controls
            .stage(
                ran,
                SessionControlChange::Model(ModelRef("anthropic/claude-opus-5-5".into())),
            )
            .unwrap_err();
        assert!(
            matches!(
                refused,
                ControlError::Refused {
                    control: "model",
                    ..
                }
            ),
            "{refused:?}"
        );
        assert_eq!(
            controls
                .profile_selections(ran, RunSelections::empty())
                .unwrap()
                .connection(),
            Some("work_openai")
        );
        assert_eq!(
            controls.state(ran).unwrap().model.current.unwrap().0,
            "openai/gpt-6.1-sol",
            "a refused pick must not land"
        );
    }

    // Catches: reconnect adopts a changed default or resolves a renamed/missing account by label.
    #[test]
    fn named_connections_acp_reconnect_restores_account_before_preparation() {
        let home = tempfile::tempdir().unwrap();
        let store = Arc::new(ego_tools::store::JsonlStore::new(
            home.path(),
            home.path(),
            Box::new(ego_tools::store::OsIo),
        ));
        let session = SessionId::new();
        let mut seq = Seq::ZERO;
        store
            .append(
                &session,
                &DomainEvent {
                    env: Envelope {
                        seq: seq.next(),
                        id: EventId::new(),
                        turn: TurnId::new(),
                        item: None,
                        parent: None,
                        ts: Timestamp::from_millis(1),
                        producer: Producer::Main,
                    },
                    kind: EventKind::SessionSelectionsSelected {
                        selections: RunSelections::new(
                            Some(ModelRef("anthropic/claude-opus-5-5".into())),
                            None,
                            None,
                            None,
                            None,
                        )
                        .with_connection(Some("account_b".into())),
                    },
                },
            )
            .unwrap();
        let text = "connection='account_a'\nmodel='anthropic/claude-opus-5-5'\n[connections.account_a]\nname='Personal'\nvendor='anthropic'\naccess='key'\nkey_env='ACP_MISSING_KEY_A'\n[connections.account_b]\nname='Renamed'\nvendor='anthropic'\naccess='key'\nkey_env='ACP_MISSING_KEY_B'\n";
        let effective = resolve(
            &[ConfigLayer::parse(Source::User, text).unwrap()],
            Trust::Untrusted,
            None,
        )
        .unwrap();
        let controls =
            AcpSessionControls::new(&effective, Confinement::Off, None).with_store(store.clone());
        controls
            .seed_profile(session, effective.clone(), None, None, None)
            .unwrap();
        assert_eq!(
            controls.confinement_ceiling(session).unwrap(),
            Confinement::Off,
            "resolving the account must not turn the platform default into a profile ceiling"
        );
        let selections = controls
            .profile_selections(session, RunSelections::empty())
            .unwrap();
        assert_eq!(selections.connection(), Some("account_b"));
        // A saved account is authoritative even when the process default model has another vendor.
        let mut other_vendor = effective.clone();
        other_vendor.model = Some(ModelRef("openai/gpt-6-luna".into()));
        let restored_controls =
            AcpSessionControls::new(&other_vendor, Confinement::default(), None)
                .with_store(store.clone());
        restored_controls
            .seed_profile(session, other_vendor, None, None, None)
            .unwrap();
        assert_eq!(
            restored_controls
                .profile_selections(session, RunSelections::empty())
                .unwrap()
                .connection(),
            Some("account_b")
        );
        restored_controls
            .seed_confinement(session, Vec::new(), Vec::new())
            .unwrap();
        assert_eq!(
            restored_controls
                .state(session)
                .unwrap()
                .model
                .current
                .unwrap()
                .0,
            "anthropic/claude-opus-5-5"
        );
        let mut missing = effective;
        missing.connections.remove("account_b");
        let controls =
            AcpSessionControls::new(&missing, Confinement::default(), None).with_store(store);
        assert!(
            controls
                .seed_profile(session, missing, None, None, None)
                .is_err()
        );
    }
}
