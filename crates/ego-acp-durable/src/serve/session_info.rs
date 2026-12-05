//! Session metadata, info and config-option announcements.

use super::*;

/// One session as the host lists and labels it.
///
/// `updated_at` is `SessionMeta::updated` — the observation time of the last
/// event appended to that session — spelled RFC 3339 because that is what the
/// field is defined to carry. It is not decoration: `session/list` returns
/// sessions in no protocol-defined order, so recency is the only thing a host
/// can sort a session picker by, and an agent that omits it hands back a list
/// nobody can order.
pub(crate) fn session_meta(
    state: HoldState,
    summary: Option<&str>,
    lineage: Option<SessionLineageInfo>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut ego = ego_acp::ns::one("hold", serde_json::json!({"state": state}));
    if let Some(summary) = summary {
        ego_acp::ns::set(
            &mut ego,
            "summary",
            serde_json::Value::String(summary.to_owned()),
        );
    }
    if let Some(info) = lineage {
        use ego_core::session::SessionLineage;
        let (kind, source) = match info.lineage {
            SessionLineage::Fork { source, .. } => ("fork", source),
            SessionLineage::Compaction { source, .. } => ("compaction", source),
        };
        let mut lineage = serde_json::json!({"kind": kind, "sourceSessionId": source,
            "rootSessionId": info.root, "sourceDeleted": info.source_deleted});
        if let Some(message) = info.at_message {
            lineage["atMessageId"] = serde_json::json!(message)
        }
        ego_acp::ns::set(&mut ego, "lineage", lineage);
    }
    ego
}

pub(crate) fn session_info(
    meta: SessionMeta,
    hold: HoldState,
    lineage: Option<SessionLineageInfo>,
) -> v1::SessionInfo {
    let extension = session_meta(hold, meta.summary.as_deref(), lineage);
    v1::SessionInfo::new(meta.id.to_string(), meta.workspace_root)
        .title(meta.title)
        .updated_at(meta.updated.to_rfc3339())
        .meta(extension)
}

pub(crate) fn emit_info(
    connection: &ConnectionTo<Client>,
    id: &v1::SessionId,
    meta: &SessionMeta,
    lifecycle: Option<&dyn LifecycleOperations>,
) -> Result<(), Error> {
    let lineage = lifecycle
        .map(|lifecycle| lifecycle.lineage_info(meta.id))
        .transpose()
        .map_err(|error| lifecycle_error(&error))?
        .flatten();
    let hold = lifecycle
        .map(|lifecycle| lifecycle.hold(meta.id))
        .transpose()
        .map_err(|error| lifecycle_error(&error))?
        .unwrap_or(HoldState::Running);
    connection.send_notification(v1::SessionNotification::new(
        id.clone(),
        v1::SessionUpdate::SessionInfoUpdate(
            v1::SessionInfoUpdate::new()
                .title(meta.title.clone())
                .updated_at(meta.updated.to_rfc3339())
                .meta(session_meta(hold, meta.summary.as_deref(), lineage)),
        ),
    ))?;
    if let Some(lifecycle) = lifecycle {
        let plan = lifecycle
            .plan(meta.id)
            .map_err(|error| lifecycle_error(&error))?;
        connection.send_notification(v1::SessionNotification::new(
            id.clone(),
            crate::project::project_plan_v1(&plan),
        ))?;
        let goal = lifecycle
            .goal(meta.id)
            .map_err(|error| lifecycle_error(&error))?;
        if let Some(plan) = project_objective_v1(goal.as_ref()) {
            connection.send_notification(v1::SessionNotification::new(id.clone(), plan))?;
        }
    }
    Ok(())
}

/// The v2 `session_info_update` a resume announces: title and activity time,
/// then the ego keys v1 carries on a load (hold, summary, lineage) and the
/// current goal.
///
/// `named` is the session the client resumed and `durable` the one it drives
/// after a compaction. Lineage is the client's session's: a compaction is not
/// a session of its own on v2. The hold, summary and goal are where the
/// conversation continues.
pub(crate) fn info_v2(
    meta: &SessionMeta,
    named: SessionId,
    durable: SessionId,
    lifecycle: &dyn LifecycleOperations,
) -> Result<Vec<agent_client_protocol_schema::v2::SessionUpdate>, Error> {
    use agent_client_protocol_schema::v2;
    let lineage = lifecycle
        .lineage_info(named)
        .map_err(|error| lifecycle_error(&error))?;
    let hold = lifecycle
        .hold(durable)
        .map_err(|error| lifecycle_error(&error))?;
    let mut info = v2::SessionInfoUpdate::new()
        .updated_at(meta.updated.to_rfc3339())
        .meta(session_meta(hold, meta.summary.as_deref(), lineage));
    // Absent leaves the client's title alone; `null` would clear it.
    if let Some(title) = &meta.title {
        info = info.title(title.clone());
    }
    let mut updates = vec![v2::SessionUpdate::SessionInfoUpdate(info)];
    let goal = lifecycle
        .goal(durable)
        .map_err(|error| lifecycle_error(&error))?;
    updates.extend(crate::project::project_objective_v2(goal.as_ref()));
    Ok(updates)
}

pub(crate) fn emit_config_options(
    connection: &ConnectionTo<Client>,
    id: &v1::SessionId,
    controls: Option<&Arc<dyn SessionControls>>,
    admission: Option<&Arc<dyn SessionConfinementAdmission>>,
    session: SessionId,
) -> Result<(), Error> {
    let Some(update) = configuration_update(controls, admission, session) else {
        return Ok(());
    };
    connection.send_notification(v1::SessionNotification::new(
        id.clone(),
        v1::SessionUpdate::ConfigOptionUpdate(update),
    ))
}

/// The measured offer as one update marked `ready`, or the failure marked
/// `failed`; nothing without controls.
pub(crate) fn configuration_update(
    controls: Option<&Arc<dyn SessionControls>>,
    admission: Option<&Arc<dyn SessionConfinementAdmission>>,
    session: SessionId,
) -> Option<v1::ConfigOptionUpdate> {
    Some(match controls?.state(session) {
        Ok(state) => {
            v1::ConfigOptionUpdate::new(configuration::options(&state, admission, session))
                .meta(configuration::readiness("ready"))
        }
        Err(error) => failed_config_options(&error),
    })
}

pub(crate) fn failed_config_options(error: &ControlError) -> v1::ConfigOptionUpdate {
    let mut meta = configuration::readiness("failed");
    ego_acp::ns::set(
        &mut meta,
        "error",
        serde_json::to_value(control_error(error)).expect("ACP errors serialize to JSON"),
    );
    v1::ConfigOptionUpdate::new(Vec::new()).meta(meta)
}

pub(crate) fn emit_attachment(
    connection: &ConnectionTo<Client>,
    id: &v1::SessionId,
    attachment: &SessionAttachment,
    child_activity: bool,
    lifecycle: Option<&dyn LifecycleOperations>,
) -> Result<(), Error> {
    for update in project_replay_v1(
        &attachment.replay,
        attachment.context_window,
        &attachment.root,
        &attachment.id.to_string(),
    ) {
        connection.send_notification(v1::SessionNotification::new(id.clone(), update))?;
    }
    if child_activity {
        connection.send_notification(v1::SessionNotification::new(
            id.clone(),
            crate::project::project_child_snapshot_v1(&attachment.child_activity),
        ))?;
    }
    emit_info(connection, id, &attachment.meta, lifecycle)
}
