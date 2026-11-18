//! `rupu-cli` integration tests, linked as ONE test binary. Every top-level
//! `tests/*.rs` file is its own binary that links the whole dependency
//! graph, so each file here is a module instead. Add new tests as a module
//! below, not as a new `tests/*.rs` — `rupu-cli`'s `tests/it/test_layout.rs`
//! enforces this.
//!
//! Nothing here may mutate process-global state — env vars or the working
//! directory. Every test shares this process, and every `rupu` child spawned
//! meanwhile inherits both. Tests that need to do that belong in
//! `tests/serial/`; `test_layout.rs` rejects `set_var` / `remove_var` /
//! `set_current_dir` here.

mod argv_roundtrip;
mod auth_login_gemini;
mod auth_login_gitlab;
mod auth_login_modes;
mod auth_status_table;
mod cli_auth_backend_retired;
mod cli_cleanup;
mod cli_generate;
mod cli_list_customers;
mod cli_man;
mod cli_scm_bind_walkthrough;
mod cli_session;
mod cli_skill;
mod cli_ui;
mod cli_update_platform;
mod cli_usage;
mod cli_workflow_summary;
mod command_supervisor;
mod cp_managed_bootstrap;
mod cp_serve_mcp_smoke;
mod findings_export;
mod findings_import;
mod findings_schema;
mod findings_tags;
mod fleet_bundle_coverage;
mod flow_tools_outside_a_flow;
mod host_features;
mod init_create_skeleton;
mod init_force;
mod init_git_flag;
mod init_gitignore;
mod init_manifest_in_sync;
mod init_merge_behavior;
mod init_smoke;
mod init_with_samples;
mod models_subcommand;
mod multi_provider_e2e;
mod netflow_capture_wiring;
mod netflow_prune_live;
mod no_stream_flag;
mod output_line_stream;
mod remote_netflow_e2e;
mod run_continue;
mod run_header;
mod run_model_limits;
mod run_target_parse;
mod session_context_gauge;
mod sigterm_exit;
mod skills_helper;
mod test_layout;
mod update_notice_env;
