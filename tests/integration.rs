// Test harness output (diagnostics on failure) goes through the raw print
// macros by design; the print_stdout/print_stderr lints guard CLI code only.
#![allow(clippy::print_stdout, clippy::print_stderr)]

mod integration {
    mod abi_inhibition_test;
    mod architecture_test;
    mod backup_config_test;
    mod batch_failure_test;
    mod bidirectional_resolution_test;
    mod binary_repo_test;
    mod build_test;
    mod cli_test;
    mod diagnostic_test;
    mod diversion_test;
    mod force_test;
    mod install_pipeline_test;
    mod install_test;
    mod isolation_test;
    mod layering_test;
    #[cfg(target_os = "linux")]
    mod live_upgrade_test;
    mod migration_test;
    mod no_cache_test;
    mod output_test;
    mod permission_boundary_test;
    mod plan_repository_test;
    mod plan_snapshot_test;
    mod provision_test;
    mod remove_test;
    mod support;
    mod sync_test;
    mod system_e2e_test;
}
