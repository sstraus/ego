//! Session confinement, profiles and prompt selections.

use super::*;

/// The generation controls this session offers, or nothing.
///
/// Absent controls stay absent rather than becoming an empty picker, which is
/// the same fallback rule `docs/integrations/acp.md` applies to usage and cost. A
/// seat that cannot be read is a warning and an omission, not a refusal to
/// open the session: creating a session has never depended on the picker.
pub(crate) fn config_options(
    controls: Option<&Arc<dyn SessionControls>>,
    admission: Option<&Arc<dyn SessionConfinementAdmission>>,
    session: SessionId,
) -> Option<Vec<v1::SessionConfigOption>> {
    match controls?.state(session) {
        Ok(state) => Some(configuration::options(&state, admission, session)),
        Err(error) => {
            tracing::warn!(%error, "the session config options could not be read");
            None
        }
    }
}

pub(crate) fn admit_read_directory(
    admission: Option<&Arc<dyn SessionConfinementAdmission>>,
    root: &RunRoot,
    directories: &[std::path::PathBuf],
) -> Result<Option<std::path::PathBuf>, Error> {
    match admission {
        Some(admission) => admission
            .admit_read_directory(root, directories)
            .map_err(|error| control_error(&error)),
        None if directories.is_empty() => Ok(None),
        None => Err(Error::invalid_params().data("read-only launch directories are not supported")),
    }
}

/// Establish the session's measured offer before any option can expose it.
pub(crate) async fn initialize_confinement(
    admission: Option<&Arc<dyn SessionConfinementAdmission>>,
    session: SessionId,
    root: &RunRoot,
) -> Result<(), Error> {
    let Some(admission) = admission else {
        return Ok(());
    };
    admission
        .initialize(session, root.clone())
        .await
        .map_err(|error| control_error(&error))
}

/// Recover creation authority and run selections, following durable ancestry
/// for successors that have not started their own run yet.
pub(crate) async fn restore_session_profiles<S, E, C, I>(
    controller: &RunController<S, E, C, I>,
    lifecycle: &dyn LifecycleOperations,
    admission: Option<&Arc<dyn SessionConfinementAdmission>>,
    source: SessionId,
    target: SessionId,
    root: &RunRoot,
) -> Result<(), Error>
where
    S: SessionStore,
    E: RunExecutor,
    C: Clock,
    I: IdSource,
{
    let Some(admission) = admission else {
        return Ok(());
    };
    let mut current = source;
    let mut visited = std::collections::HashSet::new();
    let mut selected = RunSelections::empty();
    let mut prompt_options = None;
    let mut write_scope = None;
    loop {
        if !visited.insert(current) {
            return Err(Error::internal_error().data("cyclic session profile lineage"));
        }
        let profiles = lifecycle
            .profiles(current)
            .map_err(|error| lifecycle_error(&error))?;
        let mut selections = match controller.status_by_session(current).await {
            Ok(snapshot) => snapshot.selections().clone(),
            Err(RunError::Store(StoreError::NotFound)) => admission
                .profile_selections(current, RunSelections::empty())
                .map_err(|error| control_error(&error))?,
            Err(error) => return Err(Error::internal_error().data(error.to_string())),
        };
        if write_scope.is_none() {
            write_scope = selections
                .write_scope()
                .map(std::path::Path::to_path_buf)
                .or(profiles.write_scope);
        }
        if prompt_options.is_none() {
            prompt_options = selections
                .prompt_options()
                .cloned()
                .or(profiles.prompt_options);
        }
        if let Some(profile) = profiles.profile {
            selections = selections.with_profile_name(profile);
        }
        if let Some(ceiling) = profiles.ceiling_profile {
            selections = selections.with_ceiling_profile(ceiling);
        }
        if selected.profile().is_none() {
            selected = selections.clone();
        }
        if let Some(ceiling) = selections.ceiling_profile() {
            selected = selected.with_ceiling_profile(ceiling);
            break;
        }
        let Some(lineage) = lifecycle
            .lineage_info(current)
            .map_err(|error| lifecycle_error(&error))?
        else {
            break;
        };
        current = match lineage.lineage {
            ego_core::session::SessionLineage::Fork { source, .. }
            | ego_core::session::SessionLineage::Compaction { source, .. } => source,
        };
    }
    admission
        .configure_write_scope(target, root, write_scope.as_deref())
        .map_err(|error| control_error(&error))?;
    if let Some(options) = prompt_options {
        admission
            .configure_prompt(target, options)
            .map_err(|error| control_error(&error))?;
    }
    if selected.profile().is_some() || selected.ceiling_profile().is_some() {
        admission
            .configure_profiles(target, root, selected.profile(), selected.ceiling_profile())
            .map_err(|error| control_error(&error))?;
    }
    if let Some(directory) = selected.read_only_dir() {
        admission
            .configure_read_directory(target, root, directory)
            .map_err(|error| control_error(&error))?;
    }
    Ok(())
}

/// The confinement this session's seat holds, as a run selection.
///
/// Read on the prompt that *starts* the run and nowhere else. Unlike model,
/// effort and mode — which the seat re-applies at every generation boundary —
/// confinement is admitted once: the MCP transports this run may open, the
/// effect scope it runs inside and its child authority ceiling are all derived
/// from it during preparation, and none of them can be re-decided afterwards.
///
/// Carry the effective value even when the host has not made an explicit pick:
/// the process ceiling is authority, while `chosen` only records UI intent.
pub(crate) fn selected_confinement(
    controls: Option<&Arc<dyn SessionControls>>,
    admission: Option<&Arc<dyn SessionConfinementAdmission>>,
    session: SessionId,
) -> Result<RunSelections, Error> {
    let Some(controls) = controls else {
        return Ok(RunSelections::empty());
    };
    let state = controls
        .state(session)
        .map_err(|error| control_error(&error))?;
    let sandbox = state.sandbox.current.ok_or_else(|| {
        control_error(&ControlError::Internal(
            "the ACP sandbox control has no current confinement".to_owned(),
        ))
    })?;
    let selections = RunSelections::empty().with_sandbox(sandbox);
    let Some(admission) = admission else {
        return Ok(selections);
    };
    let observation = admission
        .observation(session, sandbox)
        .map_err(|error| control_error(&error))?;
    admission
        .profile_selections(
            session,
            selections.with_sandbox_observation(sandbox, observation),
        )
        .map_err(|error| control_error(&error))
}

/// Resolve the requested profile and ceiling profile for `session` before it
/// starts any effect, answering the result `_meta` keys (`profile`,
/// `ceilingProfile`, `effective`, `warnings`). Requested profiles without a
/// confinement port are refused, never ignored.
pub(crate) fn configure_session_profiles(
    profiles: Option<&SessionProfiles>,
    confinement: Option<&Arc<dyn SessionConfinementAdmission>>,
    session: SessionId,
    root: &RunRoot,
) -> Result<Option<v1::Meta>, Error> {
    let Some(SessionProfiles {
        profile,
        ceiling_profile,
        ..
    }) = profiles
    else {
        return Ok(None);
    };
    let Some(admission) = confinement else {
        return Err(Error::invalid_params().data("session profiles are not supported"));
    };
    admission
        .configure_profiles(
            session,
            root,
            profile.as_deref(),
            ceiling_profile.as_deref(),
        )
        .map(|meta| Some(ego_acp::ns::spread(meta)))
        .map_err(|error| control_error(&error))
}

/// Record the host's `_meta["it.straus.ego/trust"]: "trusted"` attestation
/// for `root`. The trust port decides whether this process honours it.
pub(crate) fn attest_host_trust(
    meta: Option<&v1::Meta>,
    trust: Option<&Arc<dyn SessionTrustAdmission>>,
    root: &RunRoot,
) {
    if ego_acp::ns::get(meta, "trust").and_then(serde_json::Value::as_str) == Some(TRUST_GRANT)
        && let Some(admission) = trust
    {
        admission.attest_trusted(root);
    }
}

/// Parse our optional extension strictly: malformed ceilings never become absent.
pub(crate) fn session_profiles(meta: Option<&v1::Meta>) -> Result<Option<SessionProfiles>, Error> {
    let parse = |key: &str| -> Result<Option<String>, Error> {
        match ego_acp::ns::get(meta, key) {
            None => Ok(None),
            Some(serde_json::Value::String(name)) => ego_core::config::ProfileName::parse(name)
                .map(|_| Some(name.clone()))
                .map_err(|error| Error::invalid_params().data(error.to_string())),
            Some(_) => Err(Error::invalid_params().data(format!(
                "_meta[{}] must be a profile name",
                ego_acp::ns::key(key)
            ))),
        }
    };
    let profile = parse("profile")?;
    let ceiling = parse("ceilingProfile")?;
    Ok(
        (profile.is_some() || ceiling.is_some()).then_some(SessionProfiles {
            profile,
            ceiling_profile: ceiling,
            prompt_options: None,
            write_scope: None,
        }),
    )
}

/// Decode only prompt-owned fields; profile and trust fields have separate owners.
pub(crate) fn session_prompt(
    meta: Option<&v1::Meta>,
) -> Result<Option<ego_core::config::SessionPromptOptions>, Error> {
    let mut fields = serde_json::Map::new();
    for key in ["systemPrompt", "bare"] {
        if let Some(value) = ego_acp::ns::get(meta, key) {
            if value.is_null() {
                return Err(Error::invalid_params()
                    .data(format!("_meta[{}] must not be null", ego_acp::ns::key(key))));
            }
            fields.insert(key.to_owned(), value.clone());
        }
    }
    if fields.is_empty() {
        return Ok(None);
    }
    serde_json::from_value(serde_json::Value::Object(fields))
        .map(Some)
        .map_err(|error| {
            Error::invalid_params().data(format!("{}: {error}", ego_acp::ns::field("*")))
        })
}
