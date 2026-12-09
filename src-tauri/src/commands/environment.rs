use tauri::AppHandle;

use crate::{
    desktop::{tray, updates},
    error::{ProxyEnvError, Result},
    features::proxy::{active, ProxyEndpoint, ProxyEnvironmentService, ProxyEnvironmentStatus},
    services::settings,
};

fn require_update_idle() -> Result<updates::BridgeOperation> {
    updates::bridge_operation().map_err(|_| ProxyEnvError::UpdateInProgress)
}

#[tauri::command]
pub async fn get_environment_status() -> Result<ProxyEnvironmentStatus> {
    let settings = settings::load()?;
    active::status(&settings.proxy_variables)
}

#[tauri::command]
pub async fn enable_proxy_environment(
    app: AppHandle,
    expected_revision: u64,
) -> Result<ProxyEnvironmentStatus> {
    sync_proxy_environment(app, expected_revision).await
}

#[tauri::command]
pub async fn sync_proxy_environment(
    app: AppHandle,
    expected_revision: u64,
) -> Result<ProxyEnvironmentStatus> {
    let _guard = require_update_idle()?;
    let settings = settings::load()?;
    active::with_current(Some(expected_revision), |candidate| {
        ProxyEnvironmentService::sync(
            &candidate.host,
            candidate.port,
            candidate.protocol,
            &settings.proxy_variables,
        )
    })?;
    let status = active::status(&settings.proxy_variables)?;
    tray::update_proxy_state(&app, status.state.is_configured());
    Ok(status)
}

#[tauri::command]
pub async fn select_and_apply_proxy(
    app: AppHandle,
    candidate_id: String,
    expected_revision: Option<u64>,
) -> Result<ProxyEnvironmentStatus> {
    let _guard = require_update_idle()?;
    let settings = settings::load()?;
    let status =
        active::select_and_apply(&candidate_id, expected_revision, &settings.proxy_variables)?;
    tray::update_proxy_state(&app, status.state.is_configured());
    Ok(status)
}

#[tauri::command]
pub async fn sync_manual_proxy_environment(
    app: AppHandle,
    endpoint: ProxyEndpoint,
) -> Result<ProxyEnvironmentStatus> {
    let _guard = require_update_idle()?;
    let settings = settings::load()?;
    let status = active::sync_manual(&endpoint, &settings.proxy_variables)?;
    tray::update_proxy_state(&app, status.state.is_configured());
    Ok(status)
}

#[tauri::command]
pub async fn restore_proxy_environment(app: AppHandle) -> Result<ProxyEnvironmentStatus> {
    let _guard = require_update_idle()?;
    let settings = settings::load()?;
    ProxyEnvironmentService::restore(&settings.proxy_variables)?;
    let status = active::status(&settings.proxy_variables)?;
    tray::update_proxy_state(&app, status.state.is_configured());
    Ok(status)
}

#[tauri::command]
pub async fn disable_proxy_environment(app: AppHandle) -> Result<ProxyEnvironmentStatus> {
    let _guard = require_update_idle()?;
    ProxyEnvironmentService::disable()?;
    let settings = settings::load()?;
    let status = active::status(&settings.proxy_variables)?;
    tray::update_proxy_state(&app, status.state.is_configured());
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_install_gate_allows_idle_and_blocks_during_install() {
        let _serial = updates::serialize_update_gate_test();
        assert!(require_update_idle().is_ok());
        // Prepare update install lock (no active bridge) -> environment mutations must be rejected.
        let lease = updates::acquire_test_update_lease_when_idle(true)
            .expect("prepare should succeed when idle");
        let blocked = require_update_idle();
        let _ = updates::release_update_install(lease);
        assert!(matches!(blocked, Err(ProxyEnvError::UpdateInProgress)));
        assert!(require_update_idle().is_ok());
    }
}
