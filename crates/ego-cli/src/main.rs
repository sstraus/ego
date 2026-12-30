//! The process.
//!
//! Short on purpose. The only thing that happens here which cannot happen
//! anywhere else is the last line: a `u8` from
//! [`RunTermination::exit_code`](ego_core::run::RunTermination::exit_code)
//! becoming the status the shell sees. That mapping lives in `ego-core` and is
//! never re-derived here — `CLI.md` §4.3 is one table, and a second copy in a
//! binary would be a second chance to disagree with an ACP host about what
//! "budget" exits with.

use ego_cli::cli::{self, Invocation};
use ego_cli::output::{self, Stdout};
use ego_cli::run::{self, Ended};
use ego_core::evidence::EvidenceAdmissionService;
use ego_core::run::RunTermination;
use ego_core::turn::CancelToken;
use std::io::IsTerminal;

pub(crate) fn main() -> std::process::ExitCode {
    // Behavioural network probes are hidden child modes, not CLI commands.
    // Dispatch them before clap or any provider/configuration work.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(delivered) = ego_tools::exec::dispatch_network_probe(std::env::args_os()) {
        return if delivered {
            std::process::ExitCode::SUCCESS
        } else {
            std::process::ExitCode::from(125)
        };
    }

    // Landlock restricts the calling thread. Dispatch before constructing the
    // multithreaded Tokio runtime so the private helper has exactly one thread
    // to confine before it replaces itself with the authorised process.
    #[cfg(target_os = "linux")]
    if let Some(exit) = ego_tools::exec::dispatch_landlock_helper(std::env::args_os()) {
        return exit;
    }

    // The exclusive read-only policy replaces this process under a cleared environment before any
    // thread exists.
    if let Some(exit) = ego_cli::exclusive_env::enforce(std::env::args().collect()) {
        return exit;
    }

    // An ACP prompt polls the run controller, the turn loop and an MCP
    // operation inline on one worker. Unoptimised builds give each of those
    // poll frames hundreds of KiB, and that chain reached Tokio's 2 MiB
    // default stack. Give workers the main thread's 8 MiB.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .thread_stack_size(8 * 1024 * 1024)
        .enable_all()
        .build()
        .expect("the process runtime can be created");
    let (exit, bounded_shutdown) = runtime.block_on(ordinary_main());
    if bounded_shutdown {
        // The invocation has settled and released its leases. Tokio's stdin
        // reader cannot cancel a blocking OS read while the host keeps its
        // pipe open, so do not wait indefinitely for that reader at exit.
        runtime.shutdown_timeout(std::time::Duration::from_millis(100));
    }
    exit
}

async fn ordinary_main() -> (std::process::ExitCode, bool) {
    let cancel = CancelToken::new();
    let evidence = std::sync::Arc::new(EvidenceAdmissionService::new());

    let mut invocation = cli::parse(std::env::args().collect());
    let no_color = matches!(
        &invocation,
        Ok(Invocation::Run(args) | Invocation::Resume(args) | Invocation::Interactive(args))
            if args.no_color
    );
    let out = Stdout::with_no_color(cancel.clone(), no_color);
    let ci_profile = if let Ok(
        Invocation::Run(args) | Invocation::Resume(args) | Invocation::Interactive(args),
    ) = &mut invocation
    {
        ego_cli::config::capture_profile(args);
        ego_core::config::is_ci(args.profile.as_deref())
    } else {
        false
    };
    invocation = invocation.map(|invocation| {
        invocation.with_terminal(
            std::io::stdin().is_terminal(),
            std::io::stdout().is_terminal(),
        )
    });
    if let Ok(Invocation::SessionMetadata(args)) = &mut invocation {
        ego_cli::config::capture_metadata_profile(args);
    }
    if ci_profile && matches!(&invocation, Ok(Invocation::Interactive(_))) {
        invocation = Err(cli::UsageError(
            "profile 'ci' is available only through 'ego run' or 'ego resume'".to_owned(),
        ));
    }
    // Before any run work, so a malformed `EGO_LOG` is a usage error rather
    // than a run that quietly reports nothing — the one failure an operator
    // cannot detect by looking. Only when the command line itself parsed: a
    // usage error already in hand is the one worth printing, and replacing it
    // with a complaint about an environment variable would answer a question
    // nobody asked.
    //
    // `Interactive` is the sole invocation that paints its own prompt, and that
    // is what decides whether stderr is free. See `diagnostics::plan`.
    if invocation.is_ok()
        && let Err(message) = ego_cli::diagnostics::install_from_environment(matches!(
            &invocation,
            Ok(Invocation::Interactive(_))
        ))
    {
        invocation = Err(cli::UsageError(message));
    }
    // Before preflight and every session read: a queued turn is admitted
    // against the session as the previous writer left it. The place in the
    // queue is held until the process exits. It waits before the checkout
    // lease below: the owner of a --worktree session holds that lease for its
    // whole life, so taking it first would refuse instead of waiting.
    let mut _queued_turn = None;
    let mut queue_refusal = None;
    if let Ok(Invocation::Resume(args)) = &mut invocation
        && args.queue
    {
        let mut waiting = Box::pin(ego_cli::queue::wait_for_turn(args));
        let waited = tokio::select! {
            biased;
            cause = run::stop_signal(None) => {
                cancel.cancel(cause);
                Err(run::cancelled_termination(&cancel))
            }
            waited = &mut waiting => waited,
        };
        match waited {
            Ok(turn) => _queued_turn = Some(turn),
            Err(termination) => queue_refusal = Some(termination),
        }
    }
    // Keep the checkout lease through session shutdown. A resumed standalone
    // checkout acquires the same lease; cleanup cannot race an owned process.
    let mut _worktree_lease = None;
    if queue_refusal.is_none()
        && _queued_turn.is_none()
        && let Ok(Invocation::Run(args) | Invocation::Resume(args) | Invocation::Interactive(args)) =
            &mut invocation
    {
        match ego_cli::worktree::launch(args) {
            Ok(lease) => _worktree_lease = lease,
            Err(message) => invocation = Err(cli::UsageError(message.to_string())),
        }
    }
    let fork_refusal = match &mut invocation {
        Ok(Invocation::Resume(args)) if args.fork_for_prompt => {
            run::publish_resume_fork(args, &out).await.err()
        }
        _ => None,
    };
    let mut ci_preflight = match &invocation {
        Ok(Invocation::Run(args) | Invocation::Resume(args))
            if ci_profile && queue_refusal.is_none() && fork_refusal.is_none() =>
        {
            Some(run::preflight_ci(args, &cancel).await)
        }
        _ => None,
    };
    let is_acp = matches!(&invocation, Ok(Invocation::Acp(_)));
    let is_auth = matches!(&invocation, Ok(Invocation::Auth(_)));
    let needs_mcp_runtime = matches!(&invocation, Ok(Invocation::Mcp(_)));
    let mcp = if needs_mcp_runtime {
        Some(ego_cli::provider_http::McpProcessScope::online(cancel.clone()).await)
    } else {
        None
    };

    let ended = if let Some(Err(error)) = mcp.as_ref() {
        Ended {
            termination: RunTermination::Failed {
                message: error.clone(),
            },
            session: ego_core::event::id::SessionId::new(),
            state: ego_core::state::SessionState::default(),
            result: serde_json::Value::String(String::new()),
            selected_session: None,
            mcp_errors: Vec::new(),
        }
    } else {
        match invocation {
            Ok(Invocation::BuildRecipes(action)) => {
                let termination = match ego_cli::build_recipes::execute(&action) {
                    Ok(text) => {
                        out.line(&text);
                        RunTermination::Done
                    }
                    Err(message) => RunTermination::Failed { message },
                };
                Ended {
                    termination,
                    session: ego_core::event::id::SessionId::new(),
                    state: ego_core::state::SessionState::default(),
                    result: serde_json::Value::String(String::new()),
                    selected_session: None,
                    mcp_errors: Vec::new(),
                }
            }
            Ok(Invocation::Worktree(action)) => {
                let termination = match ego_cli::worktree::execute(&action) {
                    Ok(receipt) => {
                        out.line(&receipt);
                        RunTermination::Done
                    }
                    Err(message) => RunTermination::Failed { message },
                };
                Ended {
                    termination,
                    session: ego_core::event::id::SessionId::new(),
                    state: ego_core::state::SessionState::default(),
                    result: serde_json::Value::String(String::new()),
                    selected_session: None,
                    mcp_errors: Vec::new(),
                }
            }
            Ok(Invocation::Config(args)) => {
                let mut running = Box::pin(ego_cli::config::execute(&args, &out, &cancel));
                let termination = tokio::select! {
                    biased;
                    cause = run::stop_signal(None) => {
                        cancel.cancel(cause);
                        let _ = running.as_mut().await;
                        run::cancelled_termination(&cancel)
                    }
                    result = &mut running => result,
                };
                Ended {
                    termination,
                    session: ego_core::event::id::SessionId::new(),
                    state: ego_core::state::SessionState::default(),
                    result: serde_json::Value::String(String::new()),
                    selected_session: None,
                    mcp_errors: Vec::new(),
                }
            }
            Ok(Invocation::Rules(args)) => Ended {
                termination: ego_cli::rules::execute(&args, &out),
                session: ego_core::event::id::SessionId::new(),
                state: ego_core::state::SessionState::default(),
                result: serde_json::Value::String(String::new()),
                selected_session: None,
                mcp_errors: Vec::new(),
            },
            Ok(Invocation::Auth(args)) => {
                let mut running = Box::pin(ego_cli::auth::execute(&args, &cancel));
                let termination = tokio::select! {
                    biased;
                    cause = run::stop_signal(None) => {
                        cancel.cancel(cause);
                        let _ = running.as_mut().await;
                        run::cancelled_termination(&cancel)
                    }
                    result = &mut running => {
                        if cancel.is_cancelled() {
                            run::cancelled_termination(&cancel)
                        } else {
                            match result {
                                Ok(text) => {
                                    out.write(&text);
                                    RunTermination::Done
                                }
                                Err(err) => RunTermination::UsageError {
                                    message: err.to_string(),
                                },
                            }
                        }
                    }
                };
                Ended {
                    termination,
                    session: ego_core::event::id::SessionId::new(),
                    state: ego_core::state::SessionState::default(),
                    result: serde_json::Value::String(String::new()),
                    selected_session: None,
                    mcp_errors: Vec::new(),
                }
            }
            // Configuration management has no session and owns its explicitly
            // online command authority. Runs construct their separate effect
            // authority only after resolving confinement.
            Ok(Invocation::Mcp(args)) => {
                let mut running = Box::pin(ego_cli::mcp::execute(
                    &args,
                    &out,
                    mcp.as_ref()
                        .and_then(|runtime| runtime.as_ref().ok())
                        .expect("MCP invocation constructed its runtime")
                        .controller(),
                ));
                let termination = tokio::select! {
                    biased;
                    cause = run::stop_signal(None) => {
                        cancel.cancel(cause);
                        run::cancelled_termination(&cancel)
                    }
                    result = &mut running => result,
                };
                Ended {
                    termination,
                    session: ego_core::event::id::SessionId::new(),
                    state: ego_core::state::SessionState::default(),
                    result: serde_json::Value::String(String::new()),
                    selected_session: None,
                    mcp_errors: Vec::new(),
                }
            }
            // `ls` starts no session and takes no turn, so it has no `Ended` to
            // report — only a termination. The two absent fields are stated as
            // what they are rather than filled with a session id nothing wrote.
            Ok(Invocation::Ls(args)) => Ended {
                termination: run::ls(&args, &out),
                session: ego_core::event::id::SessionId::new(),
                state: ego_core::state::SessionState::default(),
                result: serde_json::Value::String(String::new()),
                selected_session: None,
                mcp_errors: Vec::new(),
            },
            Ok(Invocation::SessionMetadata(args)) => Ended {
                termination: ego_cli::metadata::execute(&args, &out),
                session: args.session,
                state: ego_core::state::SessionState::default(),
                result: serde_json::Value::String(String::new()),
                selected_session: None,
                mcp_errors: Vec::new(),
            },
            Ok(Invocation::Usage(args)) => Ended {
                termination: ego_cli::usage::execute(&args, &out).await,
                session: ego_core::event::id::SessionId::new(),
                state: ego_core::state::SessionState::default(),
                result: serde_json::Value::String(String::new()),
                selected_session: None,
                mcp_errors: Vec::new(),
            },
            Ok(Invocation::Rm(args)) => run::rm(&args, &out).await,
            Ok(Invocation::Fork(args)) => run::fork(&args, &out).await,
            Ok(Invocation::Rewind(args)) => run::rewind(&args, &out).await,
            Ok(Invocation::Compact(args)) => {
                run::compact(&args, &out, std::sync::Arc::clone(&evidence)).await
            }
            Ok(Invocation::Export(args)) => Ended {
                termination: run::export(&args, &out),
                session: args.source,
                state: ego_core::state::SessionState::default(),
                result: serde_json::Value::String(String::new()),
                selected_session: None,
                mcp_errors: Vec::new(),
            },
            Ok(Invocation::Models(args)) => {
                let termination = match ego_cli::models::execute(&args, &cancel).await {
                    Ok(rendered) => {
                        out.line(&rendered);
                        RunTermination::Done
                    }
                    Err(termination) => termination,
                };
                Ended {
                    termination,
                    session: ego_core::event::id::SessionId::new(),
                    state: ego_core::state::SessionState::default(),
                    result: serde_json::Value::String(String::new()),
                    selected_session: None,
                    mcp_errors: Vec::new(),
                }
            }
            Ok(Invocation::Setup(args)) => {
                let termination = tokio::select! {
                    biased;
                    cause = run::stop_signal(None) => {
                        cancel.cancel(cause);
                        run::cancelled_termination(&cancel)
                    }
                    result = ego_cli::setup::execute(&args, &out) => result,
                };
                Ended {
                    termination,
                    session: ego_core::event::id::SessionId::new(),
                    state: ego_core::state::SessionState::default(),
                    result: serde_json::Value::String(String::new()),
                    selected_session: None,
                    mcp_errors: Vec::new(),
                }
            }
            Ok(Invocation::Checkpoint(args)) => Ended {
                termination: ego_cli::checkpoint::execute(&args, &out),
                session: args.session,
                state: ego_core::state::SessionState::default(),
                result: serde_json::Value::String(String::new()),
                selected_session: None,
                mcp_errors: Vec::new(),
            },
            Ok(Invocation::Doctor(args)) => Ended {
                termination: ego_cli::doctor::execute(&args, &out),
                session: ego_core::event::id::SessionId::new(),
                state: ego_core::state::SessionState::default(),
                result: serde_json::Value::String(String::new()),
                selected_session: None,
                mcp_errors: Vec::new(),
            },
            Ok(Invocation::Hooks(args)) => Ended {
                termination: ego_cli::hooks::execute(&args, &out),
                session: ego_core::event::id::SessionId::new(),
                state: ego_core::state::SessionState::default(),
                result: serde_json::Value::String(String::new()),
                selected_session: None,
                mcp_errors: Vec::new(),
            },
            // `acp` serves many sessions over one connection, so there is no single
            // one to report — the same shape of absence `ls` has, for the opposite
            // reason. Its termination says whether the connection ended cleanly.
            Ok(Invocation::Acp(args)) => Ended {
                termination: ego_cli::acp::serve(&args, std::sync::Arc::clone(&evidence)).await,
                session: ego_core::event::id::SessionId::new(),
                state: ego_core::state::SessionState::default(),
                result: serde_json::Value::String(String::new()),
                selected_session: None,
                mcp_errors: Vec::new(),
            },
            // `mcp-server` owns stdout as its JSON-RPC transport and serves many
            // rooted runs, so the ordinary process projection must stay silent.
            // `a2a` binds a socket and serves many callers over it, so it has
            // no single session to report either. Its termination says whether
            // the listener refused to start or ended badly.
            Ok(Invocation::A2a(args)) => Ended {
                termination: ego_cli::a2a::serve(&args).await,
                session: ego_core::event::id::SessionId::new(),
                state: ego_core::state::SessionState::default(),
                result: serde_json::Value::String(String::new()),
                selected_session: None,
                mcp_errors: Vec::new(),
            },
            Ok(Invocation::McpServer(args)) => Ended {
                termination: ego_cli::mcp_server::serve(&args, std::sync::Arc::clone(&evidence))
                    .await,
                session: ego_core::event::id::SessionId::new(),
                state: ego_core::state::SessionState::default(),
                result: serde_json::Value::String(String::new()),
                selected_session: None,
                mcp_errors: Vec::new(),
            },
            // `--help` and `--version`. On **stdout** and exit 0, because the
            // question was answered: `CLI.md` §4.3's exit 2 is a usage error, and
            // asking what a command does is not misusing it. The text is written
            // whole rather than through `out.line`, which appends a newline clap's
            // rendering already has.
            Ok(Invocation::Answered(text)) => {
                out.write(&text);
                Ended {
                    termination: RunTermination::Done,
                    session: ego_core::event::id::SessionId::new(),
                    state: ego_core::state::SessionState::default(),
                    result: serde_json::Value::String(String::new()),
                    selected_session: None,
                    mcp_errors: Vec::new(),
                }
            }
            Ok(Invocation::Interactive(args)) => {
                run::interactive_with_mcp_registry(
                    *args,
                    &out,
                    cancel,
                    std::sync::Arc::clone(&evidence),
                )
                .await
            }
            Ok(Invocation::Run(args) | Invocation::Resume(args)) => {
                let json = args.output == cli::Output::Json;
                let refused = queue_refusal
                    .take()
                    .or(fork_refusal)
                    .map(Err)
                    .or_else(|| ci_preflight.take());
                let ended = match refused {
                    Some(Err(termination)) => Ended {
                        termination,
                        session: ego_core::event::id::SessionId::new(),
                        state: ego_core::state::SessionState::default(),
                        result: serde_json::Value::String(String::new()),
                        selected_session: None,
                        mcp_errors: Vec::new(),
                    },
                    Some(Ok(preflight)) => {
                        run::run_with_ci_preflight(
                            *args,
                            &out,
                            cancel,
                            std::sync::Arc::clone(&evidence),
                            preflight,
                        )
                        .await
                    }
                    None => {
                        run::run_with_mcp_registry(
                            *args,
                            &out,
                            cancel,
                            std::sync::Arc::clone(&evidence),
                        )
                        .await
                    }
                };
                if json {
                    let report = run::report(&ended);
                    match serde_json::to_string(&report) {
                        Ok(line) => out.line(&line),
                        Err(err) => {
                            output::note(&format!("the result could not be rendered: {err}"))
                        }
                    }
                }
                ended
            }
            Err(usage) => Ended {
                termination: RunTermination::UsageError {
                    message: usage.to_string(),
                },
                session: ego_core::event::id::SessionId::new(),
                state: ego_core::state::SessionState::default(),
                result: serde_json::Value::String(String::new()),
                selected_session: None,
                mcp_errors: Vec::new(),
            },
        }
    };

    run::diagnose(&ended.termination, &out);
    let bounded_shutdown =
        is_auth || (is_acp && matches!(ended.termination, RunTermination::Signalled(_)));
    (
        std::process::ExitCode::from(ended.termination.exit_code()),
        bounded_shutdown,
    )
}
