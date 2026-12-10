//! Render the creation receipt and deferred options on each wire version.

use std::time::Duration;

use super::super::controls::{config_option_update_v2, config_options_v2};
use super::*;

const MEASUREMENT_TIMEOUT: Duration = Duration::from_secs(120);

async fn measure_initial(pending: SessionConfinementFuture) -> Result<(), ControlError> {
    tokio::time::timeout(MEASUREMENT_TIMEOUT, pending)
        .await
        .unwrap_or_else(|_| {
            Err(ControlError::Internal(
                "the initial sandbox measurement timed out".to_owned(),
            ))
        })
}

impl<S, E, C, I> DurableBackend<S, E, C, I>
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    pub(super) fn created_v1(
        &self,
        created: Created,
        responder: Responder<v1::NewSessionResponse>,
        cx: ConnectionTo<Client>,
    ) -> Result<(), Error> {
        let Created {
            session,
            wire,
            root,
            profile_meta,
            announcement,
            pending,
            options,
        } = created;
        // The client learns the id from the response, before any updates.
        responder.respond(
            v1::NewSessionResponse::new(wire.clone())
                .meta(profile_meta)
                .config_options(options),
        )?;
        if let Some(trust) = &self.trust {
            let commands = trust
                .available_commands(&root)
                .into_iter()
                .map(|descriptor| {
                    let command =
                        v1::AvailableCommand::new(descriptor.name, descriptor.description);
                    match descriptor.argument_hint {
                        Some(hint) => command.input(v1::AvailableCommandInput::Unstructured(
                            v1::UnstructuredCommandInput::new(hint),
                        )),
                        None => command,
                    }
                })
                .collect();
            cx.send_notification(v1::SessionNotification::new(
                wire.clone(),
                v1::SessionUpdate::AvailableCommandsUpdate(v1::AvailableCommandsUpdate::new(
                    commands,
                )),
            ))?;
        }
        if let Some(meta) = announcement {
            emit_info(&cx, &wire, &meta, self.lifecycle.as_deref())?;
        }
        if let Some(pending) = pending {
            let connection = cx.clone();
            let controls = self.controls.clone();
            let confinement = self.confinement.clone();
            if let Err(error) = cx.spawn(async move {
                match measure_initial(pending).await {
                    Ok(()) => {
                        if let Err(error) = emit_config_options(&connection, &wire, controls.as_ref(), confinement.as_ref(), session) {
                            tracing::warn!(%error, "measured ACP config options could not be delivered");
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "ACP confinement measurement failed after session/new");
                        connection.send_notification(v1::SessionNotification::new(
                            wire,
                            v1::SessionUpdate::ConfigOptionUpdate(failed_config_options(&error)),
                        ))?;
                    }
                }
                Ok(())
            }) {
                tracing::warn!(%error, "ACP confinement update task could not start");
            }
        }
        Ok(())
    }

    pub(super) fn created_v2(
        &self,
        created: Created,
        responder: Responder<v2::NewSessionResponse>,
        cx: ConnectionTo<Client>,
    ) -> Result<(), Error> {
        let Created {
            wire,
            session,
            profile_meta,
            pending,
            options,
            ..
        } = created;
        if pending.is_some() {
            self.notices.start(wire.clone(), cx.clone());
        }
        if let Err(error) = responder.respond(
            v2::NewSessionResponse::new(v2::SessionId::new(wire.0.clone()))
                .config_options(options.map(config_options_v2).unwrap_or_default())
                .meta(profile_meta),
        ) {
            self.notices.discard(&wire);
            return Err(error);
        }
        if let Some(pending) = pending {
            let notices = self.notices.clone();
            let controls = self.controls.clone();
            let confinement = self.confinement.clone();
            self.spawner.spawn(Box::pin(async move {
                let result = measure_initial(pending).await;
                let (update, notice) = match result {
                    Ok(()) => (
                        configuration_update(controls.as_ref(), confinement.as_ref(), session),
                        None,
                    ),
                    Err(error) => {
                        tracing::warn!(%error, "ACP confinement measurement failed after v2 session/new");
                        (
                            Some(failed_config_options(&error)),
                            Some(v2::Notice::new(v2::NoticeSeverity::Error, "Initial sandbox measurement failed")),
                        )
                    }
                };
                notices.publish(&wire, update.map(config_option_update_v2), notice);
            }));
        }
        Ok(())
    }
}
