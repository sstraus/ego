//! Advance one run through its ordered startup phases and into its driver.

use super::*;

pub(super) enum ResumeConnection {
    Retain,
    Unbound,
    ProviderChange { previous: String, selected: String },
}

fn recorded_resume_model(args: &Args, chosen: &Chosen) -> Result<Option<ModelRef>, UsageError> {
    if !matches!(args.session, SessionChoice::Resume(_)) {
        return Ok(None);
    }
    chosen
        .store
        .readable_meta(&chosen.id)
        .map(|meta| meta.and_then(|session| session.model).map(ModelRef))
        .map_err(|error| UsageError(format!("could not read the resumed session model: {error}")))
}

/// Resume binding is shared by ordinary startup and direct preflight, before generation.
pub(super) fn restore_resume_connection(
    args: &mut Args,
    chosen: &Chosen,
) -> Result<ResumeConnection, UsageError> {
    if args.connection.is_some() || !matches!(args.session, SessionChoice::Resume(_)) {
        return Ok(ResumeConnection::Retain);
    }
    let saved = chosen
        .store
        .selected_connection(&chosen.id)
        .map_err(|error| UsageError(error.to_string()))?;
    let Some(saved) = saved else {
        return Ok(ResumeConnection::Unbound);
    };
    if let Some((selected, _)) = args.model.as_ref().and_then(|model| model.split_once('/')) {
        // The journal may have committed selections before their first generation.
        let previous_model = chosen
            .store
            .selected_model(&chosen.id)
            .map_err(|error| UsageError(error.to_string()))?;
        let previous_model = match previous_model {
            Some(model) => Some(model),
            None => recorded_resume_model(args, chosen)?,
        };
        if let Some((previous, _)) = previous_model
            .as_ref()
            .and_then(|model| model.0.split_once('/'))
            && crate::auth::connection_vendor(previous) != crate::auth::connection_vendor(selected)
        {
            // An explicit cross-provider model uses fresh startup account selection.
            return Ok(ResumeConnection::ProviderChange {
                previous: previous.to_owned(),
                selected: selected.to_owned(),
            });
        }
    }
    args.connection = Some(saved);
    Ok(ResumeConnection::Retain)
}

pub(super) fn admit_resume_connection(
    connection: &ResumeConnection,
    effective: &Effective,
    session: &SessionId,
) -> Result<(), UsageError> {
    match connection {
        ResumeConnection::Retain => return Ok(()),
        ResumeConnection::ProviderChange { previous, selected } => {
            return models::instance_discovery_connection(
                &effective.providers,
                &effective.connections,
                &effective.account_numbers,
                effective.connection.as_deref(),
                Some(selected),
            )
            .map(|_| ())
            .map_err(|cause| {
                let model = effective.model.as_ref().expect("resume has an explicit model");
                UsageError(format!(
                    "cannot resume from provider {previous} with provider {selected}: {cause}. Rerunning the same command cannot succeed with this account configuration. Retry 'ego resume {session} --model {model} --account N' with a compatible account number."
                ))
            });
        }
        ResumeConnection::Unbound => {}
    }
    let vendor = effective.model.as_ref().map(|model| {
        crate::auth::connection_vendor(
            model
                .0
                .split_once('/')
                .map_or(model.0.as_str(), |(route, _)| route),
        )
    });
    if effective.connection.is_some()
        || effective
            .connections
            .values()
            .any(|connection| vendor.is_none_or(|vendor| connection.vendor == vendor))
    {
        return Err(UsageError(
            "this session has no committed connection; start a new session to use a saved account"
                .into(),
        ));
    }
    Ok(())
}

struct ResolvedInvocation {
    args: Args,
    settings: Option<Settings>,
    ci: Option<CiInvocation>,
    refresh: Option<ego_mcp::McpRegistryRefresh>,
    mcp_refusals: Vec<ego_core::config::McpServerName>,
    ready: Option<ExecutionReady>,
    auto_preflight: Option<Arc<CliAutoPreflight>>,
    chosen_session: Option<Chosen>,
}

async fn resolve_invocation_phase(
    args: &Args,
    driver: &Driver<'_>,
    diagnostics: &dyn Diagnostics,
    cancel: &CancelToken,
    preflight: Option<ExecutionPreflight>,
) -> Result<ResolvedInvocation, RunTermination> {
    let usage = |err: UsageError| RunTermination::UsageError {
        message: err.to_string(),
    };
    match preflight {
        Some(ExecutionPreflight {
            mut settings,
            ci,
            refresh,
            mcp_refusals,
            ready,
            chosen,
        }) => {
            if matches!(args.session, crate::cli::SessionChoice::Resume(_)) {
                use ego_core::store::session_store::{SessionEntry, SessionStore};
                use futures::TryStreamExt as _;
                let entries = SessionStore::read(chosen.store.as_ref(), &chosen.id)
                    .map_err(|error| RunTermination::Failed {
                        message: format!(
                            "cannot read session roots before direct preflight: {error}"
                        ),
                    })?
                    .try_collect::<Vec<_>>()
                    .await
                    .map_err(|error| RunTermination::Failed {
                        message: format!(
                            "cannot replay session roots before direct preflight: {error}"
                        ),
                    })?;
                let saved = entries.iter().rev().find_map(|entry| match entry {
                    SessionEntry::Event(event) => match &event.kind {
                        EventKind::SessionSelectionsSelected { selections } => {
                            selections.write_scope()
                        }
                        _ => None,
                    },
                    _ => None,
                });
                let scope = ego_tools::exec::intersect_write_scopes(
                    &settings.root,
                    args.write_scope.as_deref(),
                    saved,
                )
                .map_err(|message| usage(UsageError(message)))?;
                settings.confinement =
                    ego_tools::exec::scoped_confinement(settings.confinement, scope.as_deref())
                        .map_err(|message| usage(UsageError(message)))?;
                if entries.iter().any(|entry| matches!(entry, SessionEntry::Event(event) if matches!(event.kind, EventKind::SessionRootGranted { .. }))) {
                    return Err(RunTermination::Failed {
                        message: "direct CI preflight cannot restore session roots before confinement; use an ordinary fresh-process resume".into(),
                    });
                }
            }
            Ok(ResolvedInvocation {
                args: args.clone(),
                settings: Some(settings),
                ci,
                refresh: Some(refresh),
                mcp_refusals,
                ready,
                auto_preflight: None,
                chosen_session: Some(chosen),
            })
        }
        None => {
            let home = config::ego_home();
            let cwd = workspace(args.directory.as_ref()).map_err(usage)?;
            let chosen_session = chosen(args, &cwd, None).map_err(usage)?;
            let mut resumed = args.clone();
            let mut session_roots = Vec::new();
            let resume_connection =
                restore_resume_connection(&mut resumed, &chosen_session).map_err(usage)?;
            if matches!(args.session, crate::cli::SessionChoice::Resume(_)) {
                use ego_core::store::session_store::SessionEntry;
                use futures::TryStreamExt as _;
                let entries = ego_core::store::session_store::SessionStore::read(
                    chosen_session.store.as_ref(),
                    &chosen_session.id,
                )
                .map_err(|error| usage(UsageError(error.to_string())))?
                .try_collect::<Vec<_>>()
                .await
                .map_err(|error| usage(UsageError(error.to_string())))?;
                for entry in &entries {
                    if let SessionEntry::Event(event) = entry {
                        match &event.kind {
                            EventKind::SessionRootGranted { root }
                                if !session_roots.contains(root) =>
                            {
                                session_roots.push(root.clone());
                            }
                            EventKind::RootRevoked { path } => {
                                session_roots.retain(|root| root.path() != path);
                            }
                            _ => {}
                        }
                    }
                }
                for entry in entries.into_iter().rev() {
                    if let SessionEntry::Event(event) = entry
                        && let EventKind::SessionSelectionsSelected { selections } = event.kind
                    {
                        resumed.write_scope = ego_tools::exec::intersect_write_scopes(
                            &cwd,
                            resumed.write_scope.as_deref(),
                            selections.write_scope(),
                        )
                        .map_err(|message| usage(UsageError(message)))?;
                        if resumed.model.is_none() {
                            resumed.model = selections.model().map(|model| model.0.clone());
                        }
                        if resumed.thinking.is_none() {
                            resumed.thinking = selections.thinking();
                        }
                        if resumed.mode.is_none() {
                            resumed.mode = selections.mode();
                        }
                        if resumed.sandbox.is_none() {
                            resumed.sandbox = selections.sandbox();
                        }
                        if resumed.tools.is_none() {
                            resumed.tools = selections.tools().cloned();
                        }
                        break;
                    }
                }
            }
            let mut settings = rooted_settings(
                &resumed,
                cwd,
                |root| run_trust(args, driver, root, home.as_deref(), diagnostics),
                diagnostics,
            )
            .map_err(usage)?;
            // Direct materialization consumes the original argv and these settings,
            // not the restored argv retained for child preparation below.
            if let Some(tools) = &resumed.tools {
                settings.effective.tools = Some(tools.clone());
            }
            admit_resume_connection(&resume_connection, &settings.effective, &chosen_session.id)
                .map_err(usage)?;
            restore_session_roots(&mut settings, &session_roots, diagnostics).map_err(usage)?;
            admit_windows_unconfined_start(
                args,
                &mut settings,
                driver,
                home.as_deref(),
                diagnostics,
            )
            .map_err(usage)?;
            enable_trusted_interactive_auto(&mut settings, driver);
            let auto_preflight = Arc::new(CliAutoPreflight::capture(
                &settings.effective,
                &settings.confinement,
            ));
            let ci = ci_invocation(args, &settings, driver).map_err(usage)?;
            if ci.is_some() {
                return Err(RunTermination::Failed {
                    message: "direct CI execution is missing its preflight token".to_owned(),
                });
            }
            let recorded_model = recorded_resume_model(args, &chosen_session).map_err(usage)?;
            if resumed.model.is_none() && recorded_model.is_some() {
                settings.effective.model = recorded_model.clone();
            }
            if matches!(args.session, SessionChoice::New)
                && matches!(driver, Driver::Interactive(InteractiveDriver { seat, .. }) if seat.has_human())
                && settings.effective.connection.is_none()
            {
                settings.effective.connection =
                    crate::auth::remembered_account(&settings.effective);
            }
            select_startup_model(args, &mut settings, driver, cancel, diagnostics).await?;
            if !args.quiet
                && let Some(previous) = recorded_model.as_ref()
                && let Some(selected) = settings.effective.model.as_ref()
                && previous != selected
            {
                diagnostics.note(&format!(
                    "Resume model changed: {previous} -> {selected} (current configuration or flags)."
                ));
            }
            let attachment = attach_mcp(
                args,
                &settings.effective,
                &settings.confinement,
                &settings.cwd,
            )
            .map_err(usage)?;
            if !args.quiet {
                note_mcp_attachment(diagnostics, &attachment);
            }
            settings.confinement = super::composition_root::with_selected_mcp_executables(
                settings.confinement.clone(),
                &attachment.attached,
            );
            let mcp_refusals = attachment
                .refused
                .into_iter()
                .map(|(name, _)| name)
                .collect();
            let selected_mcp = attachment.attached;
            let selected_mcp = ego_tools::mcp::materialize_admissions(selected_mcp);
            let refresh = ego_mcp::McpRegistryRefresh::new(
                selected_mcp,
                ego_mcp::RegistryTrigger::ConfigChanged,
                ego_mcp::RegistryScope::All,
            )
            .map_err(|error| RunTermination::Failed {
                message: error.to_string(),
            })?;
            if settings.effective.mode.unwrap_or(Mode::Default) == Mode::Auto {
                auto_preflight.validate_startup()?;
            }
            Ok(ResolvedInvocation {
                args: resumed,
                settings: Some(settings),
                ci,
                refresh: Some(refresh),
                mcp_refusals,
                ready: None,
                auto_preflight: Some(auto_preflight),
                chosen_session: Some(chosen_session),
            })
        }
    }
}

/// Re-admit saved authority before either the generation policy or OS guard
/// is constructed for a fresh process. A changed symlink fails closed. A root
/// removed from disk is dropped: that only narrows the session's reach.
fn restore_session_roots(
    settings: &mut Settings,
    grants: &[ego_core::permit::ProfileRoot],
    diagnostics: &dyn Diagnostics,
) -> Result<(), UsageError> {
    if grants.is_empty() {
        return Ok(());
    }
    let admitted = assemble_session_roots(
        &mut settings.effective,
        grants,
        settings.confinement.workspace(),
        |message| diagnostics.note(message),
    )?;
    settings.confinement = settings.confinement.clone().with_roots(admitted);
    Ok(())
}

/// Final root assembly shared by real re-admission and pre-answer proposals.
/// Session receipts are restored after configured roots in durable grant order.
pub(super) fn assemble_session_roots(
    effective: &mut Effective,
    grants: &[ego_core::permit::ProfileRoot],
    workspace: &CanonPath,
    notice: impl Fn(&str),
) -> Result<Vec<ego_core::permit::ProfileRoot>, UsageError> {
    let mut restored = Vec::with_capacity(grants.len());
    for grant in grants {
        let actual = match ego_core::permit::resolve_root(
            grant.path().as_path(),
            grant.access(),
            &ego_tools::fs::OsFs,
        )
        .or_else(|error| {
            // A missing read receipt remains a restriction in both the measured
            // proposal and fresh restoration. The canonical equality check below
            // still rejects a changed ancestor or symlink target.
            if grant.access() == ego_core::permit::RootAccess::Read
                && matches!(std::fs::symlink_metadata(grant.path().as_path()), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
            {
                super::profile_roots::through_existing_ancestor(grant.path().as_path())
                    .ok_or(error)
            } else {
                Err(error)
            }
        }) {
            Ok(actual) => actual,
            Err(error) => {
                notice(&format!(
                    "saved session root {} is unavailable ({error}); this session continues without it",
                    ego_core::permit::terminal_safe(&grant.path().to_string())
                ));
                continue;
            }
        };
        if actual != *grant.path() {
            return Err(UsageError(format!(
                "saved session root {} changed since approval",
                grant.path()
            )));
        }
        effective.roots.retain(|root| root.path != actual.as_path());
        effective.roots.push(ego_core::permit::RootCfg {
            consent: None,
            path: actual.as_path().to_path_buf(),
            access: grant.access(),
        });
        restored.push(grant);
    }
    let mut admitted = super::profile_roots::admit(effective, workspace).map_err(UsageError)?;
    for root in &mut admitted {
        if restored.iter().any(|grant| *grant == root) {
            *root = root.clone().with_terminal_write();
        }
    }
    for grant in restored {
        if !admitted.contains(grant) {
            return Err(UsageError(format!(
                "saved session root {} was not admitted",
                grant.path()
            )));
        }
    }
    Ok(admitted)
}

/// The terminal's normal trusted-workspace flow is automatic analysis. An
/// explicit command/config choice remains authoritative, and noninteractive
/// runs keep their existing default because they have no human fallback.
fn enable_trusted_interactive_auto(settings: &mut Settings, driver: &Driver<'_>) {
    if settings.trust == Trust::Trusted
        && settings.effective.mode.is_none()
        && settings
            .effective
            .max_mode
            .is_none_or(|maximum| Mode::Auto.within(maximum))
        && matches!(driver, Driver::Interactive (InteractiveDriver { seat, .. }) if seat.has_human())
    {
        settings.effective.mode = Some(Mode::Auto);
        settings.effective.mode_provenance =
            ego_core::config::SettingProvenance::TrustedInteractive;
    }
}

pub(super) struct ScopedInvocation {
    pub(super) mcp_scope: crate::provider_http::McpProcessScope,
    pub(super) mcp_task_ledger: Option<Arc<ego_core::mcp::McpTaskLedger>>,
    pub(super) mcp_runtime: Arc<ego_mcp::McpRegistryRuntime>,
    pub(super) mcp_registry: Arc<McpRegistryController>,
    pub(super) artifact_store: Option<JsonlStore>,
    pub(super) jsonl_store: Arc<JsonlStore>,
    pub(super) session_id: SessionId,
    pub(super) clock: SystemClock,
}

async fn open_scope_phase(
    args: &mut Args,
    host: &RunHost<'_>,
    cancel: &CancelToken,
    resolved: &mut ResolvedInvocation,
) -> Result<ScopedInvocation, RunTermination> {
    let settings = resolved
        .settings
        .as_ref()
        .expect("the resolved invocation owns its settings until materialization");
    if !args.quiet
        && let Driver::Interactive(InteractiveDriver { seat, .. }) = &host.driver
        && seat.has_human()
        && let Some(model) = args.model.as_deref().or_else(|| {
            settings
                .effective
                .model
                .as_ref()
                .map(|model| model.0.as_str())
        })
    {
        let effective = &settings.effective;
        if !args.plain {
            let provider = model
                .split_once('/')
                .map_or(model, |(provider, _)| provider);
            let auth = crate::auth::startup::summary(provider, effective);
            host.diagnostics.startup_block(&format!(
                "{}\n{}",
                super::startup_layout::render(
                    model,
                    &auth,
                    effective,
                    &settings.confinement,
                    args.read_only_dir.as_deref(),
                    seat.width(),
                ),
                seat.startup_key_hints(),
            ));
        } else {
            host.diagnostics.note(&format!(
                "model {model}\nmode {} ({}) · sandbox {} ({})\n{}",
                effective.mode.unwrap_or(Mode::Default),
                effective.mode_provenance,
                settings.confinement.level(),
                effective.sandbox_provenance,
                seat.key_hints()
            ));
        }
    }
    let mcp_scope = crate::provider_http::McpProcessScope::for_run(
        settings.confinement.clone(),
        cancel.clone(),
        settings.run_deadline,
        // MCP Tasks need a session that outlives the turn: a human terminal.
        settings.effective.mcp_tasks
            && matches!(&host.driver, Driver::Interactive (InteractiveDriver { seat, .. }) if seat.has_human()),
    )
    .await
    .map_err(|error| match error {
        crate::provider_http::McpProcessScopeError::Effects(error) => {
            process_error_termination(error, &settings.confinement, cancel)
        }
        crate::provider_http::McpProcessScopeError::Setup(message) => {
            RunTermination::Failed { message }
        }
    })?;
    let mcp_task_ledger = mcp_scope.task_ledger();
    let mcp_runtime = Arc::clone(mcp_scope.runtime());
    let mcp_registry = Arc::clone(mcp_runtime.controller());
    if let Some(ci) = &resolved.ci {
        args.session_dir = Some(ci.session_root.clone());
    }
    let artifact_store = resolved
        .ci
        .as_ref()
        .map(|ci| session::jsonl(ci.artifact_root.clone(), settings.root.clone()));
    let Chosen {
        store: jsonl_store,
        id: session_id,
    } = resolved
        .chosen_session
        .take()
        .expect("the effect scope consumes the chosen session once");
    Ok(ScopedInvocation {
        mcp_scope,
        mcp_task_ledger,
        mcp_runtime,
        mcp_registry,
        artifact_store,
        jsonl_store,
        session_id,
        clock: SystemClock,
    })
}

struct ResumePreparation<'store> {
    early_opened: Option<Opened<'store>>,
    mode: Mode,
    policy_selection: GenerationPolicySelection,
    policy_source: Arc<dyn GenerationPolicySource>,
    perimeter: crate::perimeter::Perimeter,
    config_notes: Vec<String>,
    invocation: RunInvocationId,
    run_id: RunId,
    resume_plan: Option<ResumePlan>,
    recovered_capture: Option<ego_core::turn::GenerationPolicyCapture>,
}

fn prepare_resume_phase<'store>(
    args: &Args,
    host: &RunHost<'_>,
    scoped: &'store ScopedInvocation,
    resolved: &ResolvedInvocation,
    startup: &startup_failure::StartupFailure<'_>,
) -> Result<ResumePreparation<'store>, RunTermination> {
    let settings = resolved
        .settings
        .as_ref()
        .expect("resume preparation observes resolved settings before materialization");
    let direct_ci_ready = resolved.ready.is_some();
    let terminal_resume = matches!(host.driver, Driver::Interactive(_))
        && matches!(args.session, crate::cli::SessionChoice::Resume(_));
    let early_opened = if direct_ci_ready || !args.answers.is_empty() || terminal_resume {
        Some(Opened(Box::new(
            session::open(
                scoped.jsonl_store.as_ref(),
                &scoped.session_id,
                &scoped.clock,
            )
            .map_err(|err| RunTermination::Failed {
                message: err.to_string(),
            })?,
        )))
    } else {
        None
    };
    if early_opened.is_some() {
        startup.opened();
    }
    let mode = settings.effective.mode.unwrap_or(Mode::Default);
    let human: Option<Arc<dyn HumanApprover>> = match &host.driver {
        Driver::Interactive(InteractiveDriver { seat, .. }) => {
            seat_human(seat, settings.effective.deny_prompts)
        }
        Driver::Once => None,
    };
    let policy_selection =
        GenerationPolicySelection::new(mode, settings.effective.permissions.clone());
    let (profile_roots, config_notes) =
        super::profile_roots::admit_for_generation(&settings.effective, &settings.confinement)
            .map_err(|message| RunTermination::Failed { message })?;
    let perimeter = crate::perimeter::Perimeter::session(
        &settings.confinement,
        &settings.effective,
        &profile_roots,
    );
    let policy_source: Arc<dyn GenerationPolicySource> = Arc::new(
        CliGenerationPolicySource::new(
            policy_selection.clone(),
            CanonPath::new(&settings.root),
            human,
        )
        .with_profile_roots(profile_roots)
        .with_read_perimeter(&settings.confinement)
        .with_root_ceilings(super::profile_roots::write_ceilings(&settings.effective).0),
    );
    let invocation = RunInvocationId::new();
    let run_id = RunId::new(scoped.session_id, invocation.uuid());
    let finalize = |termination| {
        finalize_ci_error(
            scoped.jsonl_store.as_ref(),
            scoped.artifact_store.as_ref(),
            run_id,
            termination,
            host.diagnostics,
        )
    };
    let resume_plan = if args.answers.is_empty() {
        if terminal_resume {
            early_opened
                .as_ref()
                .and_then(|opened| plan_resume_answer(&opened.state(), &[]).ok())
        } else {
            None
        }
    } else {
        let opened = early_opened
            .as_ref()
            .expect("a resume answer opens its session before planning");
        Some(plan_resume_answer(&opened.state(), &args.answers).map_err(finalize)?)
    };
    let recovered_capture = match resume_plan.as_ref() {
        Some(ResumePlan::Foreign {
            continuation_id, ..
        }) => {
            let snapshot = scoped
                .mcp_runtime
                .load_pending_foreign_policy(continuation_id)
                .map_err(|message| finalize(RunTermination::Failed { message }))?;
            Some(
                policy_source
                    .restore(snapshot)
                    .map_err(|message| finalize(RunTermination::Failed { message }))?,
            )
        }
        Some(ResumePlan::Model { .. }) | None => None,
    };
    Ok(ResumePreparation {
        early_opened,
        mode,
        policy_selection,
        policy_source,
        perimeter,
        config_notes,
        invocation,
        run_id,
        resume_plan,
        recovered_capture,
    })
}

pub(super) struct MaterializedRun<'store> {
    pub(super) opened: Option<Opened<'store>>,
    pub(super) system: Option<SystemPrompt>,
    pub(super) registry: Vec<RegisteredTool>,
    pub(super) skills: Option<Arc<crate::skill::SkillCatalogue>>,
    pub(super) compiled: Option<schema::Schema>,
    pub(super) text: String,
    pub(super) slug: Option<String>,
    pub(super) generation: Option<GenerationReady>,
    pub(super) skill_trust: Trust,
    pub(super) skill_profile_layers: Option<Vec<Sourced<ConfigLayer>>>,
    pub(super) no_hooks: bool,
    pub(super) run_deadline: Option<Instant>,
    pub(super) root: PathBuf,
    pub(super) cwd: PathBuf,
    pub(super) confinement: RunConfinement,
    pub(super) effective: Effective,
    pub(super) currency: CurrencyCode,
    pub(super) child_root: RunRoot,
    pub(super) child_executor: Arc<CliRunExecutor>,
    pub(super) context: Option<RunContextEvidence>,
    pub(super) mode: Mode,
    pub(super) policy_selection: GenerationPolicySelection,
    pub(super) policy_source: Arc<dyn GenerationPolicySource>,
    pub(super) perimeter: crate::perimeter::Perimeter,
    pub(super) config_notes: Vec<String>,
    pub(super) invocation: RunInvocationId,
    pub(super) run_id: RunId,
    pub(super) resume_plan: Option<ResumePlan>,
    pub(super) recovered_capture: Option<ego_core::turn::GenerationPolicyCapture>,
}

fn materialize_run_phase<'store>(
    args: &Args,
    host: &RunHost<'_>,
    scoped: &'store ScopedInvocation,
    resolved: &mut ResolvedInvocation,
    resume: ResumePreparation<'store>,
    startup: &startup_failure::StartupFailure<'_>,
    defer_open: bool,
) -> Result<MaterializedRun<'store>, RunTermination> {
    let settings = resolved
        .settings
        .take()
        .expect("materialization consumes resolved settings once");
    let ready = resolved.ready.take();
    let ResumePreparation {
        early_opened,
        mode,
        policy_selection,
        policy_source,
        perimeter,
        config_notes,
        invocation,
        run_id,
        resume_plan,
        recovered_capture,
    } = resume;
    let usage = |err: UsageError| RunTermination::UsageError {
        message: err.to_string(),
    };
    let (system, registry, skills, compiled, text, slug, generation) = match ready {
        Some(ExecutionReady {
            system,
            registry,
            skills,
            compiled,
            text,
            generation,
        }) => (
            system,
            registry,
            skills,
            compiled,
            text,
            None,
            Some(generation),
        ),
        None => {
            let Materials {
                system,
                registry,
                skills,
                compiled,
                text,
                slug,
            } = materials(
                &settings,
                args,
                &host.driver,
                Arc::new(scoped.jsonl_store.history()),
                host.diagnostics,
            )
            .map_err(|err| {
                super::composition::expired(settings.run_deadline).unwrap_or_else(|| usage(err))
            })?;
            (system, registry, skills, compiled, text, Some(slug), None)
        }
    };
    let skill_trust = settings.trust;
    let skill_profile_layers = settings.profile_layers.clone();
    let Settings {
        run_deadline,
        root,
        cwd,
        confinement,
        effective,
        ..
    } = settings;
    let currency = CurrencyCode::new(SETTLEMENT).expect("a constant this file controls");
    let opened = if defer_open {
        None
    } else {
        let opened = match early_opened {
            Some(opened) => opened,
            None => open_materialized_session(scoped)?,
        };
        startup.opened();
        Some(opened)
    };
    let child_root = RunRoot::new(root.clone()).map_err(|error| RunTermination::Failed {
        message: error.to_string(),
    })?;
    let child_artifacts: Arc<dyn RunArtifactStore> = scoped.jsonl_store.clone();
    let mut child_args = resolved.args.clone();
    child_args.session_dir = args.session_dir.clone();
    child_args.connection = effective.connection.clone();
    // Children inherit the admitted identity, not the user-facing selector.
    child_args.account = None;
    let child_executor = Arc::new(CliRunExecutor {
        launch_prompts: None,
        args: child_args.clone(),
        store: Arc::clone(&scoped.jsonl_store),
        concurrency: None,
        frozen: Some(Arc::new(
            config::FrozenRunConfig::capture(&root, &child_args, skill_trust).map_err(usage)?,
        )),
        acp_controls: None,
        artifacts: Some(child_artifacts),
        admission: Arc::clone(&host.evidence),
        child_authority: Some(Arc::new(ChildAuthorityCeiling::from_parent(
            &effective,
            &confinement,
        ))),
        child: true,
        token_family: None,
    });
    let instruction_descriptors = system
        .as_ref()
        .map(|prompt| prompt.sources.clone())
        .unwrap_or_default();
    let context = complete_run_context(
        args,
        &effective,
        &confinement,
        &cwd,
        invocation,
        run_id,
        instruction_descriptors,
    )
    .map_err(usage)?;
    Ok(MaterializedRun {
        opened,
        system,
        registry,
        skills,
        compiled,
        text,
        slug,
        generation,
        skill_trust,
        skill_profile_layers,
        no_hooks: args.no_hooks,
        run_deadline,
        root,
        cwd,
        confinement,
        effective,
        currency,
        child_root,
        child_executor,
        context: Some(context),
        mode,
        policy_selection,
        policy_source,
        perimeter,
        config_notes,
        invocation,
        run_id,
        resume_plan,
        recovered_capture,
    })
}

fn open_materialized_session(scoped: &ScopedInvocation) -> Result<Opened<'_>, RunTermination> {
    session::open(
        scoped.jsonl_store.as_ref(),
        &scoped.session_id,
        &scoped.clock,
    )
    .map(|opened| Opened(Box::new(opened)))
    .map_err(|error| RunTermination::Failed {
        message: error.to_string(),
    })
}

struct AdmittedRun<'store> {
    opened: Opened<'store>,
    resume: Option<RuntimeResume>,
    mcp_errors: Vec<String>,
    admitted_tools: Option<Arc<dyn AdmittedToolSource>>,
}

async fn admit_run_phase<'store>(
    host: &RunHost<'_>,
    scoped: &ScopedInvocation,
    resolved: &mut ResolvedInvocation,
    materialized: &mut MaterializedRun<'store>,
) -> Result<AdmittedRun<'store>, RunTermination> {
    let run_id = materialized.run_id;
    let finalize = |termination| {
        finalize_ci_error(
            scoped.jsonl_store.as_ref(),
            scoped.artifact_store.as_ref(),
            run_id,
            termination,
            host.diagnostics,
        )
    };
    let admit_context = |opened: &Opened<'_>, context: RunContextEvidence| {
        let Opened(opened_session) = opened;
        match host
            .evidence
            .admit_run_context(&opened_session.writer, context)
        {
            Ok(EvidenceWrite::PublishedWithProjectionWarning { diagnostic }) => {
                host.diagnostics.note(&format!(
                    "run evidence was durable but its manifest projection failed: {diagnostic}"
                ));
                Ok(())
            }
            Ok(EvidenceWrite::Published | EvidenceWrite::AlreadyRecorded) => Ok(()),
            Err(error) => Err(RunTermination::Failed {
                message: error.to_string(),
            }),
        }
    };
    let (mut resume, foreign_plan) = match materialized.resume_plan.take() {
        Some(ResumePlan::Model {
            answer,
            continuation,
            request_event,
        }) => {
            let continuation = apply_model_resume_once(
                materialized
                    .opened
                    .as_mut()
                    .expect("the materialized run owns its opened session"),
                answer,
                *continuation,
                request_event,
            )
            .map_err(finalize)?;
            (Some(RuntimeResume::Model(continuation.turn)), None)
        }
        Some(plan @ ResumePlan::Foreign { .. }) => (None, Some(plan)),
        None => (None, None),
    };
    scoped
        .mcp_registry
        .reconcile(
            resolved
                .refresh
                .take()
                .expect("run admission consumes the registry refresh once"),
        )
        .await
        .map_err(|error| {
            finalize(RunTermination::Failed {
                message: error.to_string(),
            })
        })?;
    match (materialized.recovered_capture.take(), foreign_plan) {
        (None, None) => admit_context(
            materialized
                .opened
                .as_ref()
                .expect("the materialized run owns its opened session"),
            materialized
                .context
                .clone()
                .expect("the run context is admitted exactly once"),
        )?,
        (
            Some(capture),
            Some(ResumePlan::Foreign {
                question,
                continuation_id,
                answer,
            }),
        ) => {
            scoped
                .mcp_runtime
                .bind_pending_foreign_continuation(&continuation_id, capture.snapshot())
                .map_err(|message| finalize(RunTermination::Failed { message }))?;
            admit_context(
                materialized
                    .opened
                    .as_ref()
                    .expect("the materialized run owns its opened session"),
                materialized
                    .context
                    .clone()
                    .expect("the foreign run context is admitted after recovery"),
            )?;
            resume = Some(RuntimeResume::Foreign {
                question,
                answer,
                policy: capture.policy(),
            });
        }
        (None, Some(ResumePlan::Foreign { .. })) => {
            unreachable!("foreign recovery always restores its policy capture")
        }
        (Some(_), None) | (Some(_), Some(ResumePlan::Model { .. })) => {
            unreachable!("only foreign recovery restores a policy capture")
        }
        (None, Some(ResumePlan::Model { .. })) => {
            unreachable!("model recovery is converted before context admission")
        }
    }
    if let Some(status) = host.status.as_ref() {
        status
            .seat
            .action_registry()
            .bind_mcp_view(scoped.mcp_runtime.clone());
    }
    if let (Some(status), Some(skills)) = (host.status.as_ref(), materialized.skills.as_ref()) {
        status
            .seat
            .action_registry()
            .bind_skill_view(skills.view())
            .map_err(|error| RunTermination::Failed {
                message: format!("interactive skill actions could not be installed: {error}"),
            })?;
    }
    if let Some(note_text) = materialized
        .opened
        .as_ref()
        .expect("the materialized run owns its opened session")
        .repair_note()
    {
        host.diagnostics.note(&note_text);
    }
    if !materialized.text.trim().is_empty()
        && let Driver::Interactive(InteractiveDriver { seat, .. }) = &host.driver
    {
        // The command-line prompt bypasses the composer: show its receipt
        // before setup marks the seat busy, so Working never precedes it.
        seat.echo_submission(&materialized.text);
        seat.busy();
    }
    debug_assert!(materialized.context.is_some());
    let mcp_status = scoped.mcp_registry.status();
    let admitted_tools = scoped.mcp_registry.admitted_tools();
    let refused = std::mem::take(&mut resolved.mcp_refusals);
    let admitted_tools = if refused.is_empty() {
        admitted_tools
    } else {
        Arc::new(McpTransportRefusalNotes {
            admitted_tools,
            refused,
        })
    };
    Ok(AdmittedRun {
        opened: materialized
            .opened
            .take()
            .expect("the admitted run takes its opened session once"),
        resume,
        mcp_errors: mcp_status.mcp_errors(),
        admitted_tools: Some(admitted_tools),
    })
}

struct McpTransportRefusalNotes {
    admitted_tools: Arc<dyn AdmittedToolSource>,
    refused: Vec<ego_core::config::McpServerName>,
}

impl AdmittedToolSource for McpTransportRefusalNotes {
    fn capture(
        &self,
    ) -> Result<ego_core::turn::CapturedToolCatalogue, ego_core::turn::ToolCatalogueError> {
        self.admitted_tools.capture()
    }

    fn context_notes(&self) -> Vec<String> {
        let mut notes = self.admitted_tools.context_notes();
        // Configured transport refusals here only arise under offline confinement.
        notes.extend(self.refused.iter().map(|name| format!(
            "MCP server '{name}' is unavailable under offline confinement. No tool call was attempted. Do not retry under the current confinement."
        )));
        notes
    }

    fn has_unconnected_server(&self) -> bool {
        !self.refused.is_empty() || self.admitted_tools.has_unconnected_server()
    }
}

async fn prepare_generation_phase(
    proxy: Option<ego_tools::http::ProviderProxy>,
    host: &mut RunHost<'_>,
    cancel: &CancelToken,
    scoped: &ScopedInvocation,
    resolved: &ResolvedInvocation,
    materialized: &MaterializedRun<'_>,
) -> Result<(GenerationReady, Option<Arc<PolicyApplicationOwner>>), RunTermination> {
    let generation = match &materialized.generation {
        Some(generation) => GenerationReady {
            source: Arc::clone(&generation.source),
            selection: Arc::clone(&generation.selection),
            main_capabilities: generation.main_capabilities.clone(),
            judge_available: generation.judge_available,
        },
        None => {
            let GenerationPreflight {
                source,
                selection,
                capabilities: main_capabilities,
                judge_available,
                proof_directory,
                proof_evidence,
            } = generation_preflight(
                GenerationPreflightInput {
                    proxy,
                    session_id: scoped.session_id,
                    confinement: &materialized.confinement,
                    effective: &materialized.effective,
                    connection_binding: None,
                    slug: materialized
                        .slug
                        .clone()
                        .expect("ordinary execution prepared its model slug"),
                    cancel,
                    run_deadline: materialized.run_deadline,
                    mcp_registry: Some(Arc::clone(&scoped.mcp_registry)),
                    native_tools: &materialized.registry,
                },
                &mut host.status,
            )
            .await
            .map_err(|termination| {
                finalize_ci_error(
                    scoped.jsonl_store.as_ref(),
                    scoped.artifact_store.as_ref(),
                    materialized.run_id,
                    ci_preflight_termination(resolved.ci.is_some(), termination),
                    host.diagnostics,
                )
            })?;
            drop(proof_directory);
            drop(proof_evidence);
            GenerationReady {
                source,
                selection,
                main_capabilities,
                judge_available,
            }
        }
    };
    let policy_application = match (
        host.status.as_ref().filter(|status| status.human),
        resolved.auto_preflight.as_ref(),
        materialized.skill_profile_layers.as_ref(),
    ) {
        (Some(status), Some(preflight), Some(layers)) => {
            status.model_config_store.as_ref().map(|store| {
                let preflight = Arc::clone(preflight) as Arc<dyn PreflightPort>;
                let resolver = Arc::new(FrozenRuleResolver::new(
                    layers.clone(),
                    materialized.skill_trust,
                    materialized
                        .effective
                        .active_profile
                        .as_ref()
                        .map(|profile| (profile.name.clone(), profile.selected_by)),
                    materialized.policy_selection.clone(),
                ));
                Arc::new(PolicyApplicationOwner::new(
                    materialized.policy_selection.clone(),
                    Arc::clone(store),
                    preflight,
                    resolver,
                ))
            })
        }
        _ => None,
    };
    if let (Some(status), Some(owner)) = (host.status.as_ref(), policy_application.as_ref()) {
        status.seat.enable_policy_controls(Arc::clone(owner));
    }
    Ok((generation, policy_application))
}

pub(super) struct ActivatedRun<'store, S: EventSink> {
    pub(super) active: ActiveSession<'store>,
    pub(super) opening: SessionState,
    pub(super) sink: S,
    pub(super) resume: Option<RuntimeResume>,
    pub(super) mcp_errors: Vec<String>,
    pub(super) admitted_tools: Option<Arc<dyn AdmittedToolSource>>,
}

fn activate_session_phase<'store, S: EventSink>(
    admitted: AdmittedRun<'store>,
    destination: impl FnOnce(&ModelCapabilities) -> S,
    generation: &GenerationReady,
    host: &RunHost<'_>,
    materialized: &MaterializedRun<'_>,
    scoped: &ScopedInvocation,
) -> Result<ActivatedRun<'store, S>, RunTermination> {
    let AdmittedRun {
        opened,
        resume,
        mcp_errors,
        admitted_tools,
    } = admitted;
    let opening = opened.state();
    let active = ActiveSession::durable(
        opened,
        opening.clone(),
        EVIDENCE_CAP,
        materialized.effective.checkpoints,
    )
    .map_err(|err| {
        finalize_ci_error(
            scoped.jsonl_store.as_ref(),
            scoped.artifact_store.as_ref(),
            materialized.run_id,
            RunTermination::Failed {
                message: format!("could not open this session's tool evidence: {err}"),
            },
            host.diagnostics,
        )
    })?;
    let sink = destination(&generation.main_capabilities);
    if let Some(status) = host.status.as_ref() {
        status.seat.set_file_picker(
            materialized.confinement.workspace().as_path().to_path_buf(),
            ego_core::permit::ReadPerimeter::from_confinement(&materialized.confinement),
        );
    }
    if let Some(status) = host.status.as_ref()
        && status.human
    {
        match generation.selection.snapshot() {
            Ok(selected) => status.seat.configure_status(repl::StatusSetup {
                session: active.id(),
                state: opening.clone(),
                selection: selected,
                mode: materialized.mode,
                cwd: materialized.cwd.clone(),
                trust: materialized.skill_trust,
                template: repl::effective_statusline_template(
                    materialized.effective.ui.statusline.as_ref(),
                ),
                width: status.width,
                native: status.native,
                git: Some(Arc::new(repl::status::GitCommand::status(
                    &materialized.cwd,
                ))),
            }),
            Err(error) => host.diagnostics.note(&format!(
                "the native status selection could not be read: {error}"
            )),
        }
    }
    sink.publish(
        &PublicEvent::SessionStarted {
            v: PUBLIC_EVENT_VERSION,
            session: active.id(),
            capabilities: capabilities(
                &materialized.registry,
                materialized.system.is_some(),
                materialized.compiled.is_some(),
                materialized.no_hooks,
            ),
            mcp_errors: mcp_errors.clone(),
            hook_errors: Vec::new(),
            instructions: materialized
                .system
                .as_ref()
                .map(|prompt| prompt.sources.clone())
                .unwrap_or_default(),
        },
        &opening,
    );
    Ok(ActivatedRun {
        active,
        opening,
        sink,
        resume,
        mcp_errors,
        admitted_tools,
    })
}
pub(super) async fn execute<S: EventSink>(
    args: Args,
    destination: impl FnOnce(&ModelCapabilities) -> S,
    cancel: CancelToken,
    preflight: Option<ExecutionPreflight>,
    host: RunHost<'_>,
) -> Result<Ended, RunTermination> {
    execute_with_admission(args, destination, cancel, preflight, host, None).await
}

pub(super) async fn execute_with_admission<S: EventSink>(
    mut args: Args,
    destination: impl FnOnce(&ModelCapabilities) -> S,
    cancel: CancelToken,
    preflight: Option<ExecutionPreflight>,
    mut host: RunHost<'_>,
    provider_switch: Option<(&ProviderSwitch, &mut bool)>,
) -> Result<Ended, RunTermination> {
    // Phase order: resolve invocation, open effect scope, restore resumptions,
    // materialize inputs, admit context, prepare generation, activate, drive.
    let mut resolved =
        resolve_invocation_phase(&args, &host.driver, host.diagnostics, &cancel, preflight).await?;
    let scoped = open_scope_phase(&mut args, &host, &cancel, &mut resolved).await?;
    let mut startup = startup_failure::StartupFailure::new(
        scoped.jsonl_store.root(),
        scoped.session_id,
        host.diagnostics,
    );
    let outcome = async {
        let resume = prepare_resume_phase(&args, &host, &scoped, &resolved, &startup)?;
        startup.phase("materialize inputs");
        let pending_fork = provider_switch
            .as_ref()
            .and_then(|(change, _)| change.fork.as_ref());
        let mut materialized = materialize_run_phase(
            &args,
            &host,
            &scoped,
            &mut resolved,
            resume,
            &startup,
            pending_fork.is_some(),
        )?;
        let switch_generation = if let Some((change, _)) = provider_switch.as_ref() {
            change
                .destination
                .verify(&materialized.effective, &change.request.target())?;
            startup.phase("admit provider switch");
            let generation = prepare_generation_phase(
                args.proxy.clone(),
                &mut host,
                &cancel,
                &scoped,
                &resolved,
                &materialized,
            )
            .await?;
            if !change
                .destination
                .matches_admitted_account(&generation.0.selection)
            {
                return Err(RunTermination::UsageError {
                    message:
                        "the admitted account differs from the selected destination; reopen /model"
                            .into(),
                });
            }
            if let Some(fork) = pending_fork {
                let lifecycle = ego_core::session_lifecycle::SessionLifecycle::new(
                    Arc::clone(&scoped.jsonl_store),
                    Arc::new(super::session_commands::NoLiveRuns),
                    Arc::new(scoped.clock),
                );
                let publication = lifecycle
                    .publish_prepared_fork(scoped.session_id, fork)
                    .map_err(|error| RunTermination::Failed {
                        message: error.to_string(),
                    })?;
                if let Some(diagnostic) = publication.diagnostic() {
                    host.diagnostics.note(diagnostic);
                }
                materialized.opened = Some(open_materialized_session(&scoped)?);
                startup.opened();
            }
            Some(generation)
        } else {
            None
        };
        startup.phase("admit context");
        let admitted = admit_run_phase(&host, &scoped, &mut resolved, &mut materialized).await?;
        startup.phase("prepare generation");
        let (generation, policy_application) = match switch_generation {
            Some(generation) => generation,
            None => {
                prepare_generation_phase(
                    args.proxy.clone(),
                    &mut host,
                    &cancel,
                    &scoped,
                    &resolved,
                    &materialized,
                )
                .await?
            }
        };
        startup.phase("activate session");
        let activated = activate_session_phase(
            admitted,
            destination,
            &generation,
            &host,
            &materialized,
            &scoped,
        )?;
        drive_execution(DriverExecution {
            provider_switch,
            args,
            cancel,
            host,
            scoped: &scoped,
            materialized,
            generation,
            activated,
            policy_application,
        })
        .await
    }
    .await;
    startup.finish(outcome.as_ref().err());
    scoped.mcp_scope.close().await;
    outcome
}

#[cfg(all(test, unix))]
mod missing_file_grant_tests {
    use super::*;
    use ego_core::permit::{ProfileRoot, RootAccess};

    struct Silent;
    impl Diagnostics for Silent {
        fn note(&self, _: &str) {}
    }

    struct Owner;
    impl ego_core::question::Elicitor for Owner {
        fn elicit<'a>(
            &'a self,
            _: ego_core::event::id::ItemId,
            _: ego_core::question::QuestionRequest,
        ) -> futures::future::BoxFuture<
            'a,
            Result<ego_core::question::QuestionOutcome, ego_core::question::ElicitorError>,
        > {
            Box::pin(async {
                Ok(ego_core::question::QuestionOutcome::Answered(
                    ego_core::question::QuestionAnswer::Single("session".into()),
                ))
            })
        }
    }

    // Catches: warm root proposals retain a removed read receipt but fresh
    // restoration drops it, invalidating the approved policy observation.
    #[test]
    fn missing_read_receipts_match_warm_and_fresh_policy_without_losing_restrictions() {
        let tree = tempfile::tempdir().unwrap();
        let base = tree.path().canonicalize().unwrap();
        let workspace_path = base.join("workspace");
        let gone = base.join("gone");
        std::fs::create_dir(&workspace_path).unwrap();
        std::fs::create_dir(&gone).unwrap();
        let outside_read = gone.join("a.txt");
        let protected_read = workspace_path.join("protected.txt");
        let next_read = base.join("next.txt");
        for path in [&outside_read, &protected_read, &next_read] {
            std::fs::write(path, "fixture").unwrap();
        }
        let workspace = CanonPath::new(workspace_path);
        let mut grants = vec![
            ProfileRoot::new(CanonPath::new(&outside_read), RootAccess::Read),
            ProfileRoot::new(CanonPath::new(&protected_read), RootAccess::Read),
        ];
        let configured = ego_core::config::resolve(&[], Trust::Untrusted, None).unwrap();
        let mut warm = configured.clone();
        assemble_session_roots(&mut warm, &grants, &workspace, |_| {}).unwrap();
        std::fs::remove_dir_all(&gone).unwrap();
        std::fs::remove_file(&protected_read).unwrap();
        grants.push(ProfileRoot::new(
            CanonPath::new(next_read),
            RootAccess::Read,
        ));
        let warm_roots = assemble_session_roots(&mut warm, &grants, &workspace, |_| {}).unwrap();
        let mut fresh = configured;
        let fresh_roots = assemble_session_roots(&mut fresh, &grants, &workspace, |_| {}).unwrap();
        assert_eq!(
            warm_roots, grants,
            "warm proposal lost a saved read restriction"
        );
        assert_eq!(
            fresh_roots, grants,
            "fresh restoration lost a saved read restriction"
        );
        assert!(fresh_roots[1].restricts_writes(&workspace, &fresh_roots));
        let policy =
            RunConfinement::new(ego_core::permit::Confinement::Workspace, false, workspace)
                .unwrap();
        assert_eq!(
            ego_core::permit::ExecutionPolicy::capture(
                &policy.clone().with_roots(warm_roots),
                vec![]
            ),
            ego_core::permit::ExecutionPolicy::capture(&policy.with_roots(fresh_roots), vec![]),
        );
    }

    // Catches: replay drops a grant for a new file before the first write.
    #[tokio::test]
    async fn missing_file_session_grant_survives_readmission_and_write() {
        use ego_core::turn::RootGrantPort;
        let tree = tempfile::tempdir().unwrap();
        let workspace = tree.path().join("workspace");
        let sibling = tree.path().join("sibling");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        let workspace = std::fs::canonicalize(workspace).unwrap();
        let target = std::fs::canonicalize(sibling).unwrap().join("NOTES.md");
        let root = CanonPath::new(&workspace);
        let mut settings = Settings {
            run_deadline: None,
            root: workspace.clone(),
            cwd: workspace,
            confinement: RunConfinement::new(ego_core::permit::Confinement::Workspace, false, root)
                .unwrap(),
            trust: Trust::Untrusted,
            profile_layers: None,
            effective: ego_core::config::resolve(&[], Trust::Untrusted, None).unwrap(),
        };
        let seat = super::super::turns::SeatRootGrants {
            resume_turn: false,
            transition: None,
            elicitor: Arc::new(Owner),
            effective: settings.effective.clone(),
            workspace: CanonPath::new(&settings.root),
            target: ego_core::config::UserConfigTarget::Base,
            rule_writer: None,
            store_root: tree.path().join("store"),
        };
        let answer = seat
            .ask(
                ego_core::event::id::SessionId::new(),
                ego_core::event::id::ItemId::new(),
                ego_core::turn::RootGrantRequest {
                    reason: None,
                    continuation: None,
                    tool: "write".into(),
                    operation: ego_core::permit::OpName::Write,
                    path: CanonPath::new(&target),
                    access: RootAccess::ReadWrite,
                },
            )
            .await
            .unwrap();
        assert_eq!(answer, ego_core::turn::RootGrantChoice::Session);
        let grant = ProfileRoot::new(CanonPath::new(&target), RootAccess::ReadWrite);
        restore_session_roots(&mut settings, std::slice::from_ref(&grant), &Silent).unwrap();
        assert!(settings.confinement.roots().contains(&grant));
        use ego_core::permit::{
            Classification, PrepareCtx, ReadPerimeter, Resolution, Tool, Typed,
        };
        let fs = ego_tools::fs::OsFs;
        let tool = Typed(ego_tools::tools::WriteTool);
        let prepared = tool
            .prepare(
                serde_json::json!({"files": [{"path": target, "contents": "approved"}]}),
                &PrepareCtx {
                    cwd: CanonPath::new(&settings.root),
                    resolver: &fs,
                },
            )
            .unwrap();
        let policy = ego_core::permit::PolicyEngine::new(
            CanonPath::new(&settings.root),
            ego_core::config::Mode::Yolo,
            ego_core::config::Ruleset::default(),
        )
        .with_profile_roots(settings.confinement.roots().to_vec())
        .with_read_perimeter(ReadPerimeter::from_confinement(&settings.confinement));
        let authorized = match policy.classify(prepared) {
            Classification::Settled(result) => result.unwrap(),
            Classification::Ask(pending) => match policy.settle(pending).await {
                Resolution::Settled(result) => result.unwrap(),
                _ => panic!("the restored exact root must authorize the write"),
            },
        };
        let evidence =
            SessionEvidenceStore::open(tree.path(), SessionId::new(), 1024 * 1024).unwrap();
        let (ports, _, _) = run_effect_ports(
            settings.confinement.clone(),
            evidence.clone(),
            CancelToken::new(),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        // Landlock must not replace the missing exact-file grant with its parent.
        let unapproved = target.with_file_name("unapproved");
        let spec = ego_core::permit::SpawnSpec::new(
            vec!["/usr/bin/touch".into(), unapproved.as_os_str().to_owned()],
            Some(CanonPath::new(&settings.root)),
            None,
            ego_core::permit::EnvPolicy::Inherited,
        )
        .unwrap();
        assert!(ports.process().execute(&spec).await.is_err());
        assert!(!unapproved.exists());
        let (call, permit) = authorized.into_parts();
        let guarded = ego_core::permit::GuardedEffects::new(
            permit,
            &fs,
            ports.process(),
            &evidence,
            ports.resolver_handle(),
            ports.one_hop_handle(),
            ports.duplex_handle(),
        );
        let result = tool.execute(call, &guarded).await.unwrap();
        assert!(matches!(result, ego_core::mcp::ToolExecution::Complete(_)));

        assert_eq!(std::fs::read_to_string(target).unwrap(), "approved");
    }
}
