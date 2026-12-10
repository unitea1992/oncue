use crate::domain::models::{
    select_candidate, target_calendar_entry_id_for_schedule, AppError, Candidate,
    CandidateSelection, MonitorSnapshot,
};
use crate::infra::http_client::CurrentUser;
use crate::services::vrchat_api::candidates_from_detailed;
use crate::services::{resolve_monitor_window, CONFIRM_TIMEOUT_SECS};
use crate::storage::Preset;
use crate::AppState;
use chrono::Utc;
use serde_json::json;
use tauri::State;

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupInfoTestResult {
    pub group_name: String,
    pub short_code: Option<String>,
    pub member_count: Option<i32>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceCheckTestResult {
    pub group_name: String,
    pub instance_count: usize,
    pub estimated_requests: u32,
    pub should_warn: bool,
    pub target_location: Option<String>,
    pub target_display_name: Option<String>,
    pub can_dispatch: bool,
    pub selection_status: String,
    pub message: String,
    /// 現在候補一覧。複数時はUI選択用（非終端）。
    pub candidates: Vec<Candidate>,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiActionTestResult {
    pub action: String,
    pub target_location: String,
    pub target_display_name: Option<String>,
    pub message: String,
}

fn require_debug_mode(state: &AppState) -> Result<(), AppError> {
    let config = state
        .config_store
        .load_config()
        .map_err(|e| AppError::Storage(format!("設定を読み込めませんでした: {}", e)))?;
    if !config.debug_mode {
        return Err(AppError::Forbidden(
            "この操作はデバッグモードが有効なときだけ実行できます。".to_string(),
        ));
    }
    Ok(())
}

fn load_preset(state: &AppState, preset_id: &str) -> Result<Preset, AppError> {
    let presets = state
        .config_store
        .load_presets()
        .map_err(|e| AppError::Storage(format!("イベント設定を読み込めませんでした: {}", e)))?;

    presets
        .into_iter()
        .find(|p| p.id == preset_id)
        .ok_or_else(|| {
            AppError::NotFound(
                "選択したイベントが見つかりません。イベント一覧を確認してください。".to_string(),
            )
        })
}

/// メモリ認証を正本とする。保存セッションの復元は起動時のみで、
/// 通常コマンドで保存Cookieを再投入しない。
/// Cookie伝搬はSDKの認証更新境界へ一任し、旧認証の再投入を防ぐ。
/// メモリにセッションが無いのは、画面がログイン中のまま監視側で失効を破棄した後なので、
/// 401と同じ `SessionExpired` で画面をログインへ戻す。
async fn prepare_authenticated_client(state: &AppState) -> Result<CurrentUser, AppError> {
    let current_user = state
        .sdk_auth_client
        .get_current_user_from_memory(&state.http_client)
        .await?
        .ok_or(AppError::SessionExpired)?;

    state
        .sdk_auth_client
        .propagate_cookie_to(&state.http_client)
        .await?;

    Ok(current_user)
}

/// 監視と共通の選択規則。calendarEntryIdは自動選択に使わず、曖昧な対象は選ばない。
fn select_action_candidate(preset: &Preset, candidates: &[Candidate]) -> CandidateSelection {
    let target =
        target_calendar_entry_id_for_schedule(&preset.schedule, preset.source_event_id.as_deref());
    select_candidate(
        target.as_deref(),
        preset.preferred_instance_name.as_deref(),
        candidates,
    )
}

#[tauri::command]
pub async fn get_monitor_status(state: State<'_, AppState>) -> Result<MonitorSnapshot, AppError> {
    Ok(state.monitor_service.get_snapshot().await)
}

#[tauri::command]
pub async fn start_monitoring(
    state: State<'_, AppState>,
    preset_id: String,
) -> Result<(), AppError> {
    let presets = state
        .config_store
        .load_presets()
        .map_err(|e| AppError::Storage(format!("イベント設定を読み込めませんでした: {}", e)))?;

    let preset = presets.iter().find(|p| p.id == preset_id).ok_or_else(|| {
        AppError::NotFound(
            "選択したイベントが見つかりません。イベント一覧を確認してください。".to_string(),
        )
    })?;

    // R2境界: 認証準備→WS接続→監視開始まで保持し、logoutとの競合を遮断する。
    // stop_monitoring側では取得しない（logout保持中の再取得はデッドロック）。
    let _auth_guard = state.auth_lifecycle.lock().await;
    let current_user = prepare_authenticated_client(&state).await?;

    // 開始前に現行CookieでWS接続を復活させる（最低2回試行）。run中の無限reconnectはしない。
    // 未接続のまま開始した場合、確認は送信済み・確認不能で終える。
    if !state.websocket_service.is_connected().await {
        let mut connected = false;
        if let Some(cookie) = state.sdk_auth_client.current_auth_cookie() {
            for attempt in 0..2 {
                if state.websocket_service.connect(&cookie).await.is_ok() {
                    connected = true;
                    break;
                }
                if attempt == 0 {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
            }
        }
        if !connected {
            let _ = state.log_writer.lock().await.log(crate::logging::LogEvent::warn(
                "monitor",
                "WebSocketに接続できないまま監視を開始します。入室確認は送信済み・確認不能になります。",
            ));
        }
    }

    // Load config to get debug_mode setting
    let app_config = state
        .config_store
        .load_config()
        .map_err(|e| AppError::Storage(format!("イベント設定を読み込めませんでした: {}", e)))?;

    {
        let mut log_writer = state.log_writer.lock().await;
        log_writer.set_debug_mode(app_config.debug_mode);
    }

    state
        .monitor_service
        .start_monitoring(preset, &current_user.id, app_config.debug_mode)
        .await?;

    Ok(())
}

#[tauri::command]
pub async fn stop_monitoring(state: State<'_, AppState>) -> Result<(), AppError> {
    state.monitor_service.stop_monitoring().await;
    Ok(())
}

#[tauri::command]
pub async fn get_api_budget_estimate(
    state: State<'_, AppState>,
    preset_id: String,
) -> Result<serde_json::Value, AppError> {
    let presets = state
        .config_store
        .load_presets()
        .map_err(|e| AppError::Storage(format!("イベント設定を読み込めませんでした: {}", e)))?;

    let preset = presets.iter().find(|p| p.id == preset_id).ok_or_else(|| {
        AppError::NotFound(
            "選択したイベントが見つかりません。イベント一覧を確認してください。".to_string(),
        )
    })?;

    let window = resolve_monitor_window(&preset.schedule, Utc::now()).ok_or_else(|| {
        AppError::InvalidInput(
            "単発イベントの開始時刻を過ぎています。新しい日時で作り直してください。".to_string(),
        )
    })?;

    let estimate = state.vrchat_api.estimate_api_budget(
        window.event_start,
        window.monitor_start,
        window.monitor_end,
    );

    Ok(json!({
        "profileName": estimate.profile_name,
        "estimatedRequests": estimate.estimated_requests,
        "warnThreshold": estimate.warn_threshold,
        "blockThreshold": estimate.block_threshold,
        "shouldWarn": estimate.should_warn,
        "shouldBlock": estimate.should_block,
        "eventStart": window.event_start.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "monitorStart": window.monitor_start.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "monitorEnd": window.monitor_end.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    }))
}

pub(crate) async fn test_group_info_inner(
    state: &AppState,
    preset_id: &str,
) -> Result<GroupInfoTestResult, AppError> {
    require_debug_mode(state)?;
    let preset = load_preset(state, preset_id)?;
    prepare_authenticated_client(state).await?;

    let group = state.vrchat_api.get_group_summary(&preset.group_id).await?;

    Ok(GroupInfoTestResult {
        group_name: group.name,
        short_code: group.short_code,
        member_count: group.member_count,
    })
}

#[tauri::command]
pub async fn test_group_info(
    state: State<'_, AppState>,
    preset_id: String,
) -> Result<GroupInfoTestResult, AppError> {
    test_group_info_inner(&state, &preset_id).await
}

pub(crate) async fn test_instance_check_inner(
    state: &AppState,
    preset_id: &str,
) -> Result<InstanceCheckTestResult, AppError> {
    require_debug_mode(state)?;
    let preset = load_preset(state, preset_id)?;
    let current_user = prepare_authenticated_client(state).await?;

    let group = state.vrchat_api.get_group_summary(&preset.group_id).await?;
    // group-specific 1GET。旧2GET突合はしない。
    let response = state
        .vrchat_api
        .get_group_instances_for_group(&current_user.id, &preset.group_id)
        .await?;
    let mut candidates = candidates_from_detailed(&response.instances);
    // 監視と同じく、名前が空の会場は詳細から補う。
    state
        .vrchat_api
        .fill_missing_names_once(&mut candidates)
        .await?;
    let selection = select_action_candidate(&preset, &candidates);
    let target = selection.clone().target();
    let window = resolve_monitor_window(&preset.schedule, Utc::now()).ok_or_else(|| {
        AppError::InvalidInput(
            "単発イベントの開始時刻を過ぎています。新しい日時で作り直してください。".to_string(),
        )
    })?;
    let estimate = state.vrchat_api.estimate_api_budget(
        window.event_start,
        window.monitor_start,
        window.monitor_end,
    );

    Ok(InstanceCheckTestResult {
        group_name: group.name,
        instance_count: response.instances.len(),
        estimated_requests: estimate.estimated_requests,
        should_warn: estimate.should_warn,
        target_location: target.as_ref().map(|candidate| candidate.location.clone()),
        target_display_name: target
            .as_ref()
            .and_then(|candidate| candidate.display_name.as_display_str().map(str::to_string)),
        can_dispatch: target.is_some(),
        selection_status: selection.status_key().to_string(),
        message: selection.message(),
        candidates,
    })
}

#[tauri::command]
pub async fn test_instance_check(
    state: State<'_, AppState>,
    preset_id: String,
) -> Result<InstanceCheckTestResult, AppError> {
    test_instance_check_inner(&state, &preset_id).await
}

pub(crate) async fn run_preset_api_action_inner(
    state: &AppState,
    preset_id: &str,
    action: String,
) -> Result<ApiActionTestResult, AppError> {
    require_debug_mode(state)?;
    // R2境界: 認証準備→手動副作用まで保持し、logoutとの競合を遮断する。
    let _auth_guard = state.auth_lifecycle.lock().await;
    let preset = load_preset(state, preset_id)?;
    let current_user = prepare_authenticated_client(state).await?;

    // 起動可否の判定は `join_service` の共通送出処理に集約（監視と同一）。プロトコル未登録は即エラー。
    if action == "selfInvite" && !crate::services::JoinService::check_vrchat_process() {
        return Err(AppError::Operation(
            "VRChatが起動していないため、セルフ招待の確認ができません。先にVRChatを起動してログイン状態にしてください。".to_string(),
        ));
    }

    // group-specific 1GET。旧2GET突合はしない。
    let response = state
        .vrchat_api
        .get_group_instances_for_group(&current_user.id, &preset.group_id)
        .await?;
    let mut candidates = candidates_from_detailed(&response.instances);
    // 監視と同じく、名前が空の会場は詳細から補う。
    state
        .vrchat_api
        .fill_missing_names_once(&mut candidates)
        .await?;
    // 監視と共通の選択規則。曖昧な対象は手動でも起動しない。
    let candidate = match select_action_candidate(&preset, &candidates) {
        CandidateSelection::Target(candidate) => candidate,
        selection => {
            return Err(AppError::Operation(selection.message()));
        }
    };

    match action.as_str() {
        "launch" => {
            state
                .join_service
                .dispatch_launch_checked(&candidate.location)
                .await?;

            Ok(ApiActionTestResult {
                action,
                target_location: candidate.location.clone(),
                target_display_name: candidate.display_name.as_display_str().map(str::to_string),
                message: format!(
                    "vrchat:// 起動リンクを送信しました。VRChat側で遷移を確認してください（確認期限の目安は{}秒です）。",
                    CONFIRM_TIMEOUT_SECS
                ),
            })
        }
        "selfInvite" => {
            state
                .vrchat_api
                .invite_myself(&candidate.world_id, &candidate.instance_id)
                .await?;

            Ok(ApiActionTestResult {
                action,
                target_location: candidate.location.clone(),
                target_display_name: candidate.display_name.as_display_str().map(str::to_string),
                message: "セルフ招待を送信しました。VRChat内の通知を確認してください。自動での招待送信は行いません（手動の救済操作です）。"
                    .to_string(),
            })
        }
        _ => Err(AppError::InvalidInput(
            "Unknown API test action".to_string(),
        )),
    }
}

#[tauri::command]
pub async fn run_preset_api_action(
    state: State<'_, AppState>,
    preset_id: String,
    action: String,
) -> Result<ApiActionTestResult, AppError> {
    run_preset_api_action_inner(&state, &preset_id, action).await
}

/// 現在の実行に対する候補選択。スナップショットの `generation` と `location` を渡す。
/// 世代一致・候補現存・参加/キュー待ち可否を再検証し、実行内に固定する。
/// `preferred` への自動保存はしない。
#[tauri::command]
pub async fn select_monitor_candidate(
    state: State<'_, AppState>,
    generation: u64,
    location: String,
) -> Result<(), AppError> {
    state
        .monitor_service
        .select_pinned_location(generation, &location)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn missing_memory_session_is_reported_as_session_expired() {
        // 監視側で失効を破棄した後の開始。画面をログインへ戻すため専用エラーにする。
        let dir = TempDir::new().expect("tempdir");
        let state = AppState::new_with_base_dir(dir.path()).expect("state");

        assert!(matches!(
            prepare_authenticated_client(&state).await,
            Err(AppError::SessionExpired)
        ));
    }

    #[tokio::test]
    async fn debug_commands_reject_when_debug_mode_is_disabled() {
        let dir = TempDir::new().expect("tempdir");
        let state = AppState::new_with_base_dir(dir.path()).expect("state");

        assert!(matches!(
            test_group_info_inner(&state, "missing").await,
            Err(AppError::Forbidden(_))
        ));
        assert!(matches!(
            test_instance_check_inner(&state, "missing").await,
            Err(AppError::Forbidden(_))
        ));
        assert!(matches!(
            run_preset_api_action_inner(&state, "missing", "launch".to_string()).await,
            Err(AppError::Forbidden(_))
        ));

        state
            .config_store
            .update_config(|config| {
                config.debug_mode = true;
                Ok(())
            })
            .expect("enable debug mode");

        // debug_mode=true なら権限チェックを通過し、後段のプリセット検索へ進む。
        assert!(matches!(
            test_group_info_inner(&state, "missing").await,
            Err(AppError::NotFound(_))
        ));
        assert!(matches!(
            test_instance_check_inner(&state, "missing").await,
            Err(AppError::NotFound(_))
        ));
        assert!(matches!(
            run_preset_api_action_inner(&state, "missing", "launch".to_string()).await,
            Err(AppError::NotFound(_))
        ));
    }
}
