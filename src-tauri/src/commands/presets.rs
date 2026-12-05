use crate::domain::models::AppError;
use crate::services::vrchat_api::{CalendarEvent, GroupSummary};
use crate::storage::{AppConfig, Preset, SessionError};
use crate::AppState;
use chrono::Utc;
use serde::Serialize;
use tauri::State;

/// メモリ認証を正本とする。保存Cookieの復元も/auth検証もここでは行わず、
/// auth_op→cached_user順で確立済みセッションを確認してCookie伝搬する。
/// 未ログインや2FA未完了時はエラーを返し、UIに再ログインを促す。
pub(crate) async fn prepare_authenticated_api(state: &AppState) -> Result<(), AppError> {
    super::auth::propagate_auth_cookie(state)
        .await
        .map_err(|err| match err {
            AppError::Auth(_) => AppError::Auth("ログインが必要です".to_string()),
            other => other,
        })
}

fn storage_error(e: SessionError) -> AppError {
    match e {
        SessionError::InvalidInput(message) => AppError::InvalidInput(message),
        other => AppError::Storage(format!("イベント設定を保存できませんでした: {}", other)),
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarEventSummary {
    pub id: String,
    pub title: String,
    pub starts_at: chrono::DateTime<Utc>,
    pub ends_at: chrono::DateTime<Utc>,
    pub description: Option<String>,
}

#[tauri::command]
pub async fn get_presets(state: State<'_, AppState>) -> Result<Vec<Preset>, AppError> {
    state.config_store.load_presets().map_err(storage_error)
}

#[tauri::command]
pub async fn save_preset(state: State<'_, AppState>, preset: Preset) -> Result<(), AppError> {
    let mut owned = preset;
    owned.normalize();
    owned.validate().map_err(storage_error)?;
    let preset_id = owned.id.clone();
    state
        .config_store
        .update_presets(|presets| {
            if let Some(existing) = presets.iter_mut().find(|p| p.id == preset_id) {
                *existing = owned.clone();
            } else {
                presets.push(owned.clone());
            }
            Ok(())
        })
        .map_err(storage_error)
}

#[tauri::command]
pub async fn delete_preset(state: State<'_, AppState>, preset_id: String) -> Result<(), AppError> {
    state
        .config_store
        .update_presets(|presets| {
            presets.retain(|p| p.id != preset_id);
            Ok(())
        })
        .map_err(storage_error)
}

#[tauri::command]
pub async fn get_config(state: State<'_, AppState>) -> Result<AppConfig, AppError> {
    state.config_store.load_config().map_err(storage_error)
}

#[tauri::command]
pub async fn lookup_group_summary(
    state: State<'_, AppState>,
    group_id: String,
) -> Result<GroupSummary, AppError> {
    prepare_authenticated_api(&state).await?;

    state.vrchat_api.get_group_summary(&group_id).await
}

/// 設定の部分更新パッチ。存在するキーだけ読み替えて書き戻し、他は保持する。
/// `selectedPresetId` は3値(欠落=維持/null=解除/文字列=設定)を区別する。
/// `presets` キーは受け付けない(プリセット系コマンドが正本)。
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfigPatch {
    #[serde(default)]
    pub selected_preset_id: Option<Option<String>>,
    #[serde(default)]
    pub debug_mode: Option<bool>,
    #[serde(default)]
    pub theme: Option<String>,
}

pub(crate) async fn save_config_inner(
    state: &AppState,
    patch: AppConfigPatch,
) -> Result<(), AppError> {
    if patch.selected_preset_id.is_none() && patch.debug_mode.is_none() && patch.theme.is_none() {
        return Ok(());
    }
    let debug_mode = patch.debug_mode;
    state
        .config_store
        .update_config(|current| {
            if let Some(selected) = patch.selected_preset_id.clone() {
                current.selected_preset_id = selected;
            }
            if let Some(debug) = debug_mode {
                current.debug_mode = debug;
            }
            if let Some(theme) = patch.theme.clone() {
                current.theme = theme;
            }
            Ok(())
        })
        .map_err(storage_error)?;

    if let Some(debug) = debug_mode {
        state.log_writer.lock().await.set_debug_mode(debug);
    }

    Ok(())
}

#[tauri::command]
pub async fn save_config(
    state: State<'_, AppState>,
    patch: AppConfigPatch,
) -> Result<(), AppError> {
    save_config_inner(&state, patch).await
}

#[tauri::command]
pub async fn get_group_calendar_events(
    state: State<'_, AppState>,
    group_id: String,
) -> Result<Vec<CalendarEventSummary>, AppError> {
    prepare_authenticated_api(&state).await?;

    let now = Utc::now();
    let mut events: Vec<CalendarEvent> = state
        .vrchat_api
        .get_group_calendar(&group_id, Some(now))
        .await?
        .into_iter()
        .filter(|event| event.starts_at >= now)
        .collect();

    events.sort_by_key(|a| a.starts_at);

    Ok(events
        .into_iter()
        .take(5)
        .map(|event| CalendarEventSummary {
            id: event.id,
            title: event.title,
            starts_at: event.starts_at,
            ends_at: event.ends_at,
            description: event.description,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::{LogEvent, LogLevel};
    use tempfile::TempDir;

    #[tokio::test]
    async fn save_config_syncs_log_writer_level() {
        let dir = TempDir::new().expect("tempdir");
        let state = AppState::new_with_base_dir(dir.path()).expect("state");

        assert_eq!(state.log_writer.lock().await.level(), LogLevel::Info);

        save_config_inner(
            &state,
            AppConfigPatch {
                selected_preset_id: None,
                debug_mode: Some(true),
                theme: None,
            },
        )
        .await
        .expect("enable debug_mode");
        assert_eq!(state.log_writer.lock().await.level(), LogLevel::Debug);

        save_config_inner(
            &state,
            AppConfigPatch {
                selected_preset_id: None,
                debug_mode: Some(false),
                theme: None,
            },
        )
        .await
        .expect("disable debug_mode");
        {
            let mut writer = state.log_writer.lock().await;
            assert_eq!(writer.level(), LogLevel::Info);
            writer
                .log(LogEvent::debug("test", "should be dropped"))
                .unwrap();
            assert!(writer.get_recent_logs(10).is_empty());
        }
    }

    #[tokio::test]
    async fn prepare_authenticated_api_rejects_cookie_without_cached_user() {
        let dir = TempDir::new().expect("tempdir");
        let state = AppState::new_with_base_dir(dir.path()).expect("state");
        state
            .sdk_auth_client
            .set_test_auth_cookie_without_user("pending_2fa_cookie")
            .await;

        let result = prepare_authenticated_api(&state).await;
        assert!(matches!(result, Err(AppError::Auth(_))));
    }
}
