//! Explicit resident lifecycle around the unchanged per-attempt v1 frames.
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ego_ai::protocol_filter::{ChildFailure, MAX_ENVELOPE_BYTES, ProtocolFilterResponse};
use ego_core::config::ProtocolFilterConfig;
use ego_core::credentials::SecretMaterial;
use ego_core::turn::CancelToken;
use ego_tools::exec::{ProtocolChild, SecretChildRequest};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use crate::protocol_filter::child_error;

type Slot = Arc<AsyncMutex<IdleChild>>;

/// Shared by a model source and all of its provider/egress filter factories.
/// Its lifetime spans ordinary generations; no process-global daemon is used.
#[derive(Default)]
pub(crate) struct Registry {
    slots: Mutex<BTreeMap<(PathBuf, u64), Slot>>,
}

#[derive(Default)]
struct IdleChild(Option<ProtocolChild>);

impl Drop for IdleChild {
    fn drop(&mut self) {
        if let Some(child) = self.0.take() {
            // ProtocolChild owns a private runtime: cleanup does not depend on
            // the caller's Tokio runtime, including during runtime shutdown.
            if futures::executor::block_on(child.stop()).is_err() {
                tracing::warn!("resident protocol-filter cleanup could not be confirmed");
            }
        }
    }
}

impl Registry {
    pub(crate) fn open(
        &self,
        config: &ProtocolFilterConfig,
        cancel: CancelToken,
        deadline: Option<Instant>,
    ) -> Result<Box<dyn ProtocolFilterResponse>, ChildFailure> {
        let slot = self
            .slots
            .lock()
            .map_err(|_| ChildFailure::Host)?
            .entry((config.command.clone(), config.timeout_ms))
            .or_default()
            .clone();
        Ok(Box::new(ResidentResponse {
            slot,
            lease: None,
            child: None,
            startup_cancel: None,
            starting: None,
            attempt: None,
            config: config.clone(),
            cancel,
            deadline,
            finished: false,
        }))
    }
}

struct ResidentResponse {
    slot: Slot,
    lease: Option<OwnedMutexGuard<IdleChild>>,
    child: Option<ProtocolChild>,
    startup_cancel: Option<CancelToken>,
    starting:
        Option<tokio::task::JoinHandle<Result<ProtocolChild, ego_tools::exec::SecretChildError>>>,
    attempt: Option<Value>,
    config: ProtocolFilterConfig,
    cancel: CancelToken,
    deadline: Option<Instant>,
    finished: bool,
}

impl Drop for ResidentResponse {
    fn drop(&mut self) {
        if let Some(cancel) = &self.startup_cancel {
            cancel.cancel(ego_core::event::domain::CancelCause::Host);
        }
        // An unfinished exchange never returns its child to the shared slot.
        // ProtocolChild's drop cancels its independent process owner.
    }
}

impl ResidentResponse {
    fn remaining(&self) -> Result<Duration, ChildFailure> {
        if self.cancel.is_cancelled() {
            return Err(ChildFailure::Cancelled);
        }
        let timeout = Duration::from_millis(self.config.timeout_ms);
        match self.deadline {
            Some(end) => end
                .checked_duration_since(Instant::now())
                .map(|left| left.min(timeout))
                .ok_or(ChildFailure::RunTimeout),
            None => Ok(timeout),
        }
    }

    async fn raw(&mut self, input: Vec<u8>) -> Result<Vec<u8>, ChildFailure> {
        self.child
            .as_mut()
            .ok_or(ChildFailure::InvalidResult)?
            .exchange(SecretMaterial::new(input))
            .await
            .map(|result| result.expose_secret_bytes().to_vec())
            .map_err(child_error)
    }

    async fn control(&mut self, input: Value, expected: Value) -> Result<(), ChildFailure> {
        let bytes = serde_json::to_vec(&input).map_err(|_| ChildFailure::Host)?;
        let output = self.raw(bytes).await?;
        let output: Value = serde_json::from_slice(&output).map_err(|_| ChildFailure::Framing)?;
        if output != expected {
            return Err(ChildFailure::InvalidResult);
        }
        Ok(())
    }

    async fn acquire(&mut self, input: &[u8]) -> Result<(), ChildFailure> {
        let first: Value = serde_json::from_slice(input).map_err(|_| ChildFailure::Framing)?;
        if first["version"] != 1 {
            return Err(ChildFailure::InvalidResult);
        }
        self.attempt = Some(match first["direction"].as_str() {
            Some("hello") if first["attempt_id"].is_string() => first["attempt_id"].clone(),
            // Single-frame egress has no v1 attempt identity. Give its exclusive
            // lease a fresh completion identity rather than reusing a session id.
            Some("mcp_call" | "hook_payload") => json!(uuid::Uuid::new_v4().to_string()),
            _ => return Err(ChildFailure::InvalidResult),
        });
        let mut lease = self.slot.clone().lock_owned().await;
        self.child = lease.0.take();
        self.lease = Some(lease);
        if self.child.is_none() {
            let cancel = CancelToken::new();
            self.startup_cancel = Some(cancel.clone());
            let request = SecretChildRequest {
                argv: vec![self.config.command.as_os_str().to_owned()],
                cwd: None,
                stdin: None,
                cancel,
                run_deadline: None,
                command_timeout: Duration::from_millis(self.config.timeout_ms),
                termination_grace: Duration::from_millis(100),
            };
            self.starting = Some(tokio::task::spawn_blocking(move || {
                ego_tools::exec::start_protocol_session(request, MAX_ENVELOPE_BYTES)
            }));
            let started = self.starting.as_mut().ok_or(ChildFailure::Host)?.await;
            self.starting = None;
            self.child = Some(
                started
                    .map_err(|_| ChildFailure::Host)?
                    .map_err(child_error)?,
            );
            self.startup_cancel = None;
            self.control(
                json!({"version":2,"direction":"start"}),
                json!({"version":2,"ready":true}),
            )
            .await?;
        }
        Ok(())
    }

    async fn retire(&mut self) -> Result<(), ChildFailure> {
        if let Some(cancel) = self.startup_cancel.take() {
            cancel.cancel(ego_core::event::domain::CancelCause::Host);
        }
        // Keep ownership of a launch even if the operation was cancelled while
        // awaiting spawn_blocking. Await its outcome before claiming cleanup.
        if let Some(starting) = self.starting.take() {
            match starting.await {
                Ok(Ok(child)) => self.child = Some(child),
                Ok(Err(error)) => {
                    self.lease = None;
                    self.finished = true;
                    return Err(child_error(error));
                }
                Err(_) => {
                    self.lease = None;
                    self.finished = true;
                    return Err(ChildFailure::CleanupUncertain);
                }
            }
        }
        let cleanup = match self.child.take() {
            Some(child) => child.stop().await.map_err(child_error),
            None => Ok(()),
        };
        self.lease = None;
        self.finished = true;
        cleanup
    }

    async fn operation(&mut self, input: Option<Vec<u8>>) -> Result<Vec<u8>, ChildFailure> {
        if self.finished {
            return Err(ChildFailure::InvalidResult);
        }
        let timeout = self.remaining()?;
        let cancel = self.cancel.clone();
        let expired = self.deadline;
        let operation = async {
            if let Some(input) = input {
                if self.lease.is_none() {
                    self.acquire(&input).await?;
                }
                self.raw(input).await
            } else {
                let attempt = self.attempt.clone().ok_or(ChildFailure::InvalidResult)?;
                self.control(
                    json!({"version":2,"direction":"finish","attempt_id":attempt}),
                    json!({"version":2,"finished":attempt}),
                )
                .await?;
                self.lease.as_mut().ok_or(ChildFailure::Host)?.0 = self.child.take();
                self.lease = None;
                self.finished = true;
                Ok(Vec::new())
            }
        };
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(ChildFailure::Cancelled),
            result = tokio::time::timeout(timeout, operation) => result.unwrap_or_else(|_| {
                Err(if expired.is_some_and(|end| end <= Instant::now()) {
                    ChildFailure::RunTimeout
                } else {
                    ChildFailure::CommandTimeout
                })
            }),
        };
        if result.is_err() {
            self.retire().await?;
        }
        result
    }
}

impl ProtocolFilterResponse for ResidentResponse {
    fn exchange(&mut self, input: Vec<u8>) -> BoxFuture<'_, Result<Vec<u8>, ChildFailure>> {
        Box::pin(self.operation(Some(input)))
    }

    fn finish(&mut self) -> BoxFuture<'_, Result<(), ChildFailure>> {
        Box::pin(async move { self.operation(None).await.map(|_| ()) })
    }
}
