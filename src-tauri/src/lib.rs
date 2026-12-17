mod commands;
mod desktop;
mod environment;
mod error;
mod features;
mod services;

use desktop::tray;
use services::settings;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use tauri::{Emitter, Manager};
use tauri_plugin_autostart::MacosLauncher;

pub fn try_run_ssh_askpass() -> bool {
    features::remote_bridge::credential_cache::try_run_askpass()
}

#[cfg(windows)]
pub fn run_windows_authority_cli(args: &[String]) -> Result<(), String> {
    features::remote_bridge::run_windows_authority_cli(args)
}

pub fn run() {
    let exit_ready = Arc::new(AtomicBool::new(false));
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            tray::show_main_window(app);
            let _ = app.emit("second-instance-opened", ());
        }))
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec!["--autostart"]),
        ))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            if let Ok(directory) = app.path().app_log_dir() {
                features::remote_bridge::logging::initialize(directory.join("remote-bridge"));
            }
            desktop::notifications::setup(app.handle().clone());
            features::remote_bridge::start_monitor();
            let settings = settings::load().unwrap_or_default();
            tray::setup(app.handle(), &settings)?;
            if tray::should_start_silent() {
                tray::hide_main_window(app.handle());
            } else {
                tray::show_main_window(app.handle());
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if matches!(event, tauri::WindowEvent::Focused(_)) {
                desktop::notifications::wake();
            }
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if tray::should_hide_on_close() {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            desktop::update_metadata::fetch_update_metadata,
            desktop::updates::prepare_update_install,
            desktop::updates::validate_update_install,
            desktop::updates::release_update_install,
            desktop::updates::record_update_diagnostic,
            commands::remote_bridge::remote_bridge_targets,
            commands::remote_bridge::remote_bridge_add_connection,
            commands::remote_bridge::remote_bridge_pick_identity_file,
            commands::remote_bridge::remote_bridge_update_connection,
            commands::remote_bridge::remote_bridge_remove_connection,
            commands::remote_bridge::remote_bridge_summary,
            commands::remote_bridge::remote_bridge_events,
            commands::remote_bridge::remote_bridge_run_diagnostics,
            commands::remote_bridge::remote_bridge_diagnostics_snapshot,
            commands::remote_bridge::remote_bridge_log_status,
            commands::remote_bridge::remote_bridge_clear_logs,
            commands::remote_bridge::remote_bridge_open_log_directory,
            commands::remote_bridge::remote_bridge_skills,
            commands::remote_bridge::remote_bridge_enable_skill,
            commands::remote_bridge::remote_bridge_disable_skill,
            commands::remote_bridge::remote_bridge_model_settings,
            commands::remote_bridge::remote_bridge_save_model_settings,
            commands::remote_bridge::remote_bridge_check,
            commands::remote_bridge::remote_bridge_probe_target_os,
            commands::remote_bridge::remote_bridge_cancel_probe,
            commands::remote_bridge::remote_bridge_windows_status,
            commands::remote_bridge::remote_bridge_windows_enrollment_status,
            commands::remote_bridge::remote_bridge_windows_init_client_key,
            commands::remote_bridge::remote_bridge_windows_import_enrollment,
            commands::remote_bridge::remote_bridge_windows_remove_enrollment,
            commands::remote_bridge::remote_bridge_launch_windows_terminal,
            commands::remote_bridge::remote_bridge_close_windows_terminal,
            commands::remote_bridge::remote_bridge_check_network,
            commands::remote_bridge::ssh_auth_begin,
            commands::remote_bridge::ssh_auth_state,
            commands::remote_bridge::ssh_auth_submit,
            commands::remote_bridge::ssh_auth_confirm_host,
            commands::remote_bridge::ssh_auth_finish,
            commands::remote_bridge::ssh_auth_cancel,
            commands::remote_bridge::remote_bridge_allocate_ports,
            commands::remote_bridge::remote_bridge_detect_cc,
            commands::remote_bridge::remote_bridge_preview,
            commands::remote_bridge::remote_bridge_connect,
            commands::remote_bridge::remote_bridge_disconnect,
            commands::remote_bridge::remote_bridge_disconnect_preview,
            commands::remote_bridge::remote_bridge_restore_retained_preview,
            commands::remote_bridge::remote_bridge_disconnect_with_mode,
            commands::remote_bridge::remote_bridge_device_recovery_profile,
            commands::remote_bridge::remote_bridge_save_restore_preference,
            commands::remote_bridge::remote_bridge_restore_retained,
            commands::remote_bridge::remote_bridge_probe_candidate_endpoints,
            commands::remote_bridge::remote_bridge_set_capability,
            commands::remote_bridge::remote_bridge_migrate_proxy,
            commands::remote_bridge::remote_bridge_migrate_ai,
            commands::remote_bridge::remote_bridge_retry_reconnect,
            commands::remote_bridge::remote_bridge_test,
            commands::remote_bridge::remote_bridge_launch_proxy_terminal,
            commands::remote_bridge::remote_bridge_session_environment_command,
            commands::remote_bridge::remote_bridge_launch_manual_terminal,
            commands::remote_bridge::remote_bridge_clear_session_credential,
            commands::remote_bridge::remote_bridge_config_preview,
            commands::remote_bridge::remote_bridge_config_apply,
            commands::remote_bridge::remote_bridge_config_restore,
            commands::remote_bridge::remote_bridge_config_restore_preview,
            commands::remote_bridge::remote_bridge_tool_verify,
            commands::remote_bridge::remote_bridge_discover_tools,
            commands::remote_bridge::remote_bridge_open_vscode,
            commands::remote_bridge::remote_bridge_set_vscode_network_policy,
            commands::remote_bridge::remote_bridge_open_vscode_settings,
            commands::remote_bridge::remote_bridge_reveal_target_config,
            commands::remote_bridge::remote_bridge_open_target_config,
            commands::remote_bridge::remote_bridge_launch_mobaxterm,
            commands::remote_bridge::remote_bridge_extension_inspect,
            commands::remote_bridge::remote_bridge_extension_preview,
            commands::remote_bridge::remote_bridge_extension_apply,
            commands::diagnostic_report::generate_diagnostic_report,
            commands::application_assistant::list_running_applications,
            commands::application_assistant::pick_application,
            commands::application_assistant::renew_application_authorization,
            commands::application_assistant::launch_application_with_current_proxy,
            commands::environment::get_environment_status,
            commands::environment::enable_proxy_environment,
            commands::environment::sync_proxy_environment,
            commands::environment::select_and_apply_proxy,
            commands::environment::sync_manual_proxy_environment,
            commands::environment::disable_proxy_environment,
            commands::environment::restore_proxy_environment,
            commands::network_observation::get_tun_observation,
            commands::proxy::detect_proxies,
            commands::proxy::select_active_proxy,
            commands::proxy::get_active_proxy_context,
            commands::proxy::inspect_proxy_endpoint,
            commands::proxy::test_current_proxy_connectivity,
            commands::proxy::get_last_proxy_connectivity_result,
            commands::settings::get_app_settings,
            commands::settings::save_app_settings,
            commands::settings::get_desktop_alerts,
            commands::settings::set_desktop_alerts,
        ])
        .build(tauri::generate_context!())
        .expect("failed to run RouteSpan")
        .run(move |app, event| handle_application_exit(app, event, &exit_ready));
}

fn handle_application_exit(
    app: &tauri::AppHandle,
    event: tauri::RunEvent,
    exit_ready: &Arc<AtomicBool>,
) {
    use features::remote_bridge as bridge;
    match event {
        tauri::RunEvent::ExitRequested { code, api, .. }
            if code != Some(tauri::RESTART_EXIT_CODE) && !exit_ready.load(Ordering::Acquire) =>
        {
            api.prevent_exit();
            let app = app.clone();
            let exit_ready = exit_ready.clone();
            bridge::coordinate_shutdown(move |_| {
                exit_ready.store(true, Ordering::Release);
                app.exit(code.unwrap_or(0));
            });
        }
        tauri::RunEvent::Exit => bridge::shutdown(),
        _ => (),
    }
}
