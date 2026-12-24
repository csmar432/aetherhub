//! Nexus Mesh 命令 (去中心化对等网络与住宅出口通道共享)。

use crate::state::AppState;
use aetherhub_core::Result;
use aetherhub_mesh::{HostChannel, MeshConfig, MeshPeer, MeshStatus, PairingCodeInfo};
use tauri::State;

#[tauri::command]
pub async fn mesh_get_status(state: State<'_, AppState>) -> Result<MeshStatus> {
    Ok(state.mesh.get_status().await)
}

#[tauri::command]
pub async fn mesh_set_sharing(state: State<'_, AppState>, enabled: bool) -> Result<MeshStatus> {
    state.mesh.set_sharing_enabled(enabled).await;
    Ok(state.mesh.get_status().await)
}

#[tauri::command]
pub async fn mesh_update_config(
    state: State<'_, AppState>,
    config: MeshConfig,
) -> Result<MeshStatus> {
    state.mesh.update_config(config).await;
    Ok(state.mesh.get_status().await)
}

#[tauri::command]
pub async fn mesh_generate_pairing_code(
    state: State<'_, AppState>,
    max_uses: Option<u32>,
    ttl_secs: Option<u64>,
) -> Result<PairingCodeInfo> {
    // 注册不成功就不给码：给用户一个没人能用的码比报错更糟。
    let res = if max_uses.is_some() || ttl_secs.is_some() {
        state
            .mesh
            .generate_pairing_code_with_options(max_uses.unwrap_or(1), ttl_secs.unwrap_or(600))
            .await
    } else {
        state.mesh.generate_pairing_code().await
    };
    res.map_err(aetherhub_core::AppError::network)
}

#[tauri::command]
pub async fn mesh_pair_device(
    state: State<'_, AppState>,
    code: String,
    peer_name: Option<String>,
) -> Result<MeshPeer> {
    state
        .mesh
        .pair_device(&code, peer_name)
        .await
        .map_err(aetherhub_core::AppError::invalid)
}

#[tauri::command]
pub async fn mesh_unpair_device(state: State<'_, AppState>, peer_node_id: String) -> Result<bool> {
    Ok(state.mesh.unpair_device(&peer_node_id).await)
}

/// 出借方撤销一台使用方设备的授权（按它的公钥）。立即生效。
#[tauri::command]
pub async fn mesh_revoke_authorized_peer(
    state: State<'_, AppState>,
    pubkey: String,
) -> Result<bool> {
    Ok(state.mesh.revoke_authorized_peer(&pubkey).await)
}

#[tauri::command]
pub async fn mesh_update_peer_channels(
    state: State<'_, AppState>,
    peer_node_id: String,
    shared_channels: Vec<String>,
) -> Result<bool> {
    Ok(state
        .mesh
        .update_peer_channels(&peer_node_id, shared_channels)
        .await)
}

/// 出借方修改某台已授权使用方设备（按它的公钥）可调用的通道列表。
#[tauri::command]
pub async fn mesh_update_authorized_peer_channels(
    state: State<'_, AppState>,
    pubkey: String,
    channels: Vec<String>,
) -> Result<bool> {
    Ok(state
        .mesh
        .update_authorized_peer_channels(&pubkey, channels)
        .await)
}

/// 使用方经加密隧道同步某台远端出借节点最新开放给我的通道与模型清单。
#[tauri::command]
pub async fn mesh_sync_peer(state: State<'_, AppState>, peer_node_id: String) -> Result<MeshPeer> {
    state
        .mesh
        .sync_peer_catalog(&peer_node_id)
        .await
        .map_err(aetherhub_core::AppError::network)
}

#[tauri::command]
pub async fn mesh_update_host_channel(
    state: State<'_, AppState>,
    channel: HostChannel,
) -> Result<bool> {
    Ok(state.mesh.update_host_channel(channel).await)
}

#[tauri::command]
pub async fn mesh_update_device_name(
    state: State<'_, AppState>,
    name: String,
) -> Result<MeshStatus> {
    state.mesh.update_device_name(name).await;
    Ok(state.mesh.get_status().await)
}
