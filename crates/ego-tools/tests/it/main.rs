//! The consolidated integration-test binary of `ego-tools`.
//!
//! Every file in `tests/` used to be its own binary, and each one linked the
//! whole dependency graph. One binary links it once. Each former binary is a
//! module here, so `cargo nextest run -p ego-tools --test it -E 'test(/^<file>::/)'`
//! selects what `--test <file>` selected before.
//!
//! Standalone process-contract targets:
//! - `config_floor_admission` re-executes a child to probe configuration admission.
//! - `exec_contract` re-executes the test executable to exercise guarded child process paths.
//! - `foreign_transport` re-executes isolated process transport and guard probes.
//! - `windows_process_ownership` re-executes Windows-only process tree and job probes.

#[cfg(target_os = "macos")]
#[path = "../support/admission_fixture.rs"]
mod admission_support;
#[cfg(target_os = "macos")]
#[path = "../support/macos_fixture_git.rs"]
mod macos_fixture_git;
use ego_test_support::fixed_clock;
#[path = "../support/private_logs.rs"]
mod private_logs;
#[path = "../support/reexec.rs"]
mod reexec;
#[path = "../support/store_io.rs"]
mod store_io;

mod adaptive_admission;
mod adaptive_critic;
mod adaptive_git_critic;
mod blob_store;
mod checkpoint_contract;
mod clock;
mod codec12_log;
mod compaction_store;
mod compaction_target;
mod config_edit;
mod config_management;
mod config_projection;
mod config_rules;
mod config_transaction;
mod dev_reach;
mod diagnostic_exec_caps;
mod editor_process;
mod evidence_contract;
mod execution_observation_contract;
mod export_publication;
mod faults;
mod fork_at_critic;
mod fork_publication;
mod fs;
mod history;
mod hook_adapters;
mod hook_lifecycle;
mod hooks_snapshot_contract;
mod hooks_store_contract;
mod ignore_critic;
mod instructions;
mod lease;
mod legacy_elicitation_fixture;
mod list_from_log_critic;
mod lsp;
mod managed_batch;
mod mcp_config;
mod mcp_continuation;
mod mcp_registry_journal;
mod mcp_registry_private_critic;
mod model_catalogue_cache;
mod pid_index;
mod preflight_timeout;
mod pricing_cache;
mod private_diagnostic_log_confinement;
mod private_log_owner;
mod probe_cleanup;
mod prompt_image_replay;
mod protocol_session;
#[cfg(windows)]
mod protocol_session_windows;
mod quarantine_critic;
mod read_tool_result_contract;
mod reexec_tests;
mod resume;
mod run_artifact_publication;
mod run_evidence;
mod sandbox_grants;
mod sandbox_grants_critic;
mod secret_masking;
mod session_codec_snapshot;
mod session_lifecycle;
mod session_order;
mod setup_probe;
mod shipped_fixtures;
mod snapshot;
mod store;
mod store_io_line_reads;
mod system_root_ceilings;
mod tools;
mod usage_manifest;
mod windows_private_paths;
mod windows_stream_names;

mod secret_inventory;
