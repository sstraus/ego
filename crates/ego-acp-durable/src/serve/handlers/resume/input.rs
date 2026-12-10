//! Parse the v2 resume inputs without changing guard/validation precedence.

use super::*;
use crate::serve::sessions::ResumeReservation;
use agent_client_protocol_schema::v2;

impl<S, E, C, I> DurableBackend<S, E, C, I>
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    pub(super) async fn prepare_resume_v2(
        &self,
        request: v2::ResumeSessionRequest,
        lifecycle: &dyn LifecycleOperations,
        cx: &ConnectionTo<Client>,
    ) -> Result<(PreparedAttachment, bool, ResumeReservation), Error> {
        let wire = v1::SessionId::new(request.session_id.0.clone());
        let (named, id) = self.select_attachment(&wire, true, lifecycle).await?;
        let reservation = self.sessions.reserve_resume(&wire).ok_or_else(|| {
            Error::new(
                SESSION_BUSY,
                format!(
                    "session {wire} already has work or a resume in progress on this connection"
                ),
            )
        })?;
        let replay = match &request.replay_from {
            None => false,
            Some(v2::ReplayFrom::Start(_)) => true,
            Some(_) => return Err(Error::invalid_params().data(
                "replayFrom supports only {\"type\":\"start\"}; omit it to resume without history",
            )),
        };
        let mut roots = session_roots_v2(&request.cwd, &request.additional_directories)?;
        let mcp_servers = mcp_servers_v2(&request.mcp_servers)?;
        let prompt = system_prompt_v2(request.system_prompt.as_ref())?;
        if prompt.is_some() && self.confinement.is_none() {
            return Err(Error::invalid_params().data("systemPrompt is not supported by this agent"));
        }
        let additional_directories = roots.split_off(1);
        let prepared = self
            .prepare_selected_attachment(
                AttachmentInput {
                    wire,
                    cwd: roots.remove(0),
                    additional_directories,
                    mcp_servers,
                    meta: request.meta,
                    prompt,
                    replay: if replay {
                        Replay::Conversation
                    } else {
                        Replay::Resume
                    },
                    bind_successor: true,
                },
                lifecycle,
                named,
                id,
                cx,
            )
            .await?;
        Ok((prepared, replay, reservation))
    }
}
