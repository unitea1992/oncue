use crate::domain::models::AppError;
use crate::AppState;
use tauri::State;
use tracing::{error, info, warn};

async fn connect_websocket_from_saved_session(state: &AppState) {
    if let Some(auth_cookie) = state.sdk_auth_client.current_auth_cookie() {
        let _ = state.websocket_service.connect(&auth_cookie).await;
    } else {
        warn!("[command:websocket] WebSocket接続用の認証Cookieがありません");
    }
}

/// メモリ認証を正本としてHttpClientへCookie伝搬する。保存の再投入はしない。
/// 直列化と最新読取はSDK側へ委譲し、logout完了後の旧値復活を防ぐ。
pub(crate) async fn propagate_auth_cookie(state: &AppState) -> Result<(), AppError> {
    state
        .sdk_auth_client
        .propagate_cookie_to(&state.http_client)
        .await
}

#[tauri::command]
pub async fn check_session(
    state: State<'_, AppState>,
) -> Result<Option<crate::infra::http_client::CurrentUser>, AppError> {
    // 共通command境界。SDK操作→HTTP/WS伝搬完了まで保持する。
    let _lifecycle = state.auth_lifecycle.lock().await;
    let result = state.sdk_auth_client.check_existing_session().await;
    match &result {
        Ok(Some(user)) => {
            info!(
                "[command:check_session] Session valid for: {}",
                user.display_name
            );
            // 復元セッションを現行HTTP/WSへ一度だけ伝搬する。以降の呼び出しは冪等。
            if let Err(e) = propagate_auth_cookie(&state).await {
                warn!("[command:check_session] Cookie伝搬に失敗: {}", e);
            }
            connect_websocket_from_saved_session(&state).await;
        }
        Ok(None) => info!("[command:check_session] No valid session"),
        Err(e) => error!("[command:check_session] Session check failed: {}", e),
    }
    result
}

#[tauri::command]
pub async fn login(
    state: State<'_, AppState>,
    username: String,
    password: String,
    remember_session: bool,
) -> Result<serde_json::Value, AppError> {
    // 共通command境界。開始時のWS切断と旧正本破棄から伝搬完了まで保持する。
    let _lifecycle = state.auth_lifecycle.lock().await;
    // 別userへの取り違え防止: 旧WSを切り、旧Cookieとメモリ正本を捨てる(保存は残す)。
    state.websocket_service.disconnect().await;
    state.sdk_auth_client.reset_for_new_login().await;
    match state
        .sdk_auth_client
        .login(&username, &password, remember_session)
        .await?
    {
        crate::services::SdkLoginResult::Success { user } => {
            info!(
                "[command:login] Login successful for: {}",
                user.display_name
            );
            propagate_auth_cookie(&state).await?;
            connect_websocket_from_saved_session(&state).await;
            Ok(serde_json::json!({
                "success": true,
                "requiresTwoFactor": [],
                "user": {
                    "id": user.id,
                    "username": user.username,
                    "displayName": user.display_name,
                    "twoFactorAuthEnabled": user.two_factor_auth_enabled,
                    "profileIconUrl": user.profile_icon_url
                }
            }))
        }
        crate::services::SdkLoginResult::RequiresTwoFactor { username, methods } => {
            info!("[command:login] 2FA required for: {}", username);
            Ok(serde_json::json!({
                "success": true,
                "requiresTwoFactor": methods,
                "username": username
            }))
        }
    }
}

fn user_json(user: &crate::infra::http_client::CurrentUser) -> serde_json::Value {
    serde_json::json!({
        "success": true,
        "user": {
            "id": user.id,
            "username": user.username,
            "displayName": user.display_name,
            "twoFactorAuthEnabled": user.two_factor_auth_enabled,
            "profileIconUrl": user.profile_icon_url
        }
    })
}

pub(crate) async fn verify_two_factor_inner(
    state: &AppState,
    code: &str,
    method: &str,
    remember_session: bool,
) -> Result<serde_json::Value, AppError> {
    // 共通command境界。SDK操作→HTTP/WS伝搬完了まで保持する。
    let _lifecycle = state.auth_lifecycle.lock().await;
    let user = match state
        .sdk_auth_client
        .verify_two_factor(code, method, remember_session)
        .await
    {
        Ok(user) => user,
        Err(err) => {
            // 保留Cookieが破棄済みなら2FA再送信は成立しないため、UIへログイン画面復帰を通知する。
            if state.sdk_auth_client.current_auth_cookie().is_none() {
                state
                    .sdk_auth_client
                    .clear_http_cookie(&state.http_client)
                    .await;
                return Ok(serde_json::json!({
                    "success": false,
                    "sessionReset": true,
                    "error": err.to_string(),
                }));
            }
            return Err(err);
        }
    };

    propagate_auth_cookie(state).await?;
    connect_websocket_from_saved_session(state).await;

    Ok(user_json(&user))
}

#[tauri::command]
pub async fn verify_two_factor(
    state: State<'_, AppState>,
    code: String,
    method: String,
    remember_session: bool,
) -> Result<serde_json::Value, AppError> {
    verify_two_factor_inner(&state, &code, &method, remember_session).await
}

#[tauri::command]
pub async fn cancel_two_factor(state: State<'_, AppState>) -> Result<(), AppError> {
    cancel_two_factor_inner(&state).await;
    Ok(())
}

pub(crate) async fn cancel_two_factor_inner(state: &AppState) {
    let _lifecycle = state.auth_lifecycle.lock().await;
    state
        .sdk_auth_client
        .cancel_two_factor(&state.http_client)
        .await;
}

pub(crate) async fn logout_inner(state: &AppState) -> Result<(), AppError> {
    // 共通command境界。監視停止→WS切断→SDK→HTTP clear全体を保持する。
    // stop_monitoring側は取得しない合意のためデッドロックしない。
    let _lifecycle = state.auth_lifecycle.lock().await;
    // 順序: 監視停止→WS切断→SDKログアウト→HTTP認証クリア→ログレベル復元
    state.monitor_service.stop_monitoring().await;
    state.websocket_service.disconnect().await;

    let result = state.sdk_auth_client.logout().await;
    // SDK側の成否にかかわらずHTTP側を直列化クリアし、旧値残留を断つ。
    state
        .sdk_auth_client
        .clear_http_cookie(&state.http_client)
        .await;
    state
        .log_writer
        .lock()
        .await
        .set_level(crate::logging::LogLevel::Info);
    result
}

#[tauri::command]
pub async fn logout(state: State<'_, AppState>) -> Result<(), AppError> {
    logout_inner(&state).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::LogLevel;
    use tempfile::TempDir;

    #[tokio::test]
    async fn logout_resets_log_writer_level_to_info() {
        let dir = TempDir::new().expect("tempdir");
        let state = AppState::new_with_base_dir(dir.path()).expect("state");
        state.log_writer.lock().await.set_level(LogLevel::Debug);

        logout_inner(&state).await.expect("logout");

        assert_eq!(state.log_writer.lock().await.level(), LogLevel::Info);
    }

    #[tokio::test]
    async fn cancel_two_factor_clears_pending_cookie_only() {
        let dir = TempDir::new().expect("tempdir");
        let state = AppState::new_with_base_dir(dir.path()).expect("state");

        state
            .sdk_auth_client
            .set_test_auth_cookie_without_user("pending_2fa_cookie")
            .await;
        assert!(state.sdk_auth_client.current_auth_cookie().is_some());

        cancel_two_factor_inner(&state).await;
        assert_eq!(state.sdk_auth_client.current_auth_cookie(), None);
    }

    async fn spawn_two_factor_mock_server(
        responses: Vec<&'static str>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for response in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut req = Vec::new();
                let mut buf = [0u8; 1024];
                let mut expected_total: Option<usize> = None;
                loop {
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                    if expected_total.is_none() {
                        if let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                            let header_end = pos + 4;
                            let headers = String::from_utf8_lossy(&req[..header_end]);
                            let content_len = headers
                                .lines()
                                .find_map(|line| {
                                    let (k, v) = line.split_once(':')?;
                                    if k.eq_ignore_ascii_case("content-length") {
                                        v.trim().parse::<usize>().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            expected_total = Some(header_end + content_len);
                        }
                    }
                    if expected_total.is_some_and(|total| req.len() >= total) {
                        break;
                    }
                }
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (format!("http://{}", addr), server)
    }

    #[tokio::test]
    async fn verify_two_factor_keeps_cookie_and_returns_err_on_invalid_code() {
        let (base_url, server) = spawn_two_factor_mock_server(vec![
            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: 18\r\nConnection: close\r\n\r\n{\"verified\":false}",
        ])
        .await;
        let dir = TempDir::new().expect("tempdir");
        let state = AppState::new_with_base_dir(dir.path()).expect("state");
        state.sdk_auth_client.set_test_base_path(base_url).await;
        state
            .sdk_auth_client
            .set_test_auth_cookie_without_user("pending_2fa_cookie")
            .await;

        let result = verify_two_factor_inner(&state, "000000", "totp", false).await;
        assert!(matches!(result, Err(AppError::Auth(_))));
        assert_eq!(
            state.sdk_auth_client.current_auth_cookie().as_deref(),
            Some("pending_2fa_cookie")
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn verify_two_factor_returns_session_reset_when_post_verify_user_fetch_fails() {
        let cases = [
            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 34\r\nConnection: close\r\n\r\n{\"requiresTwoFactorAuth\":[\"totp\"]}",
        ];
        for second_response in cases {
            let (base_url, server) = spawn_two_factor_mock_server(vec![
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 17\r\nConnection: close\r\n\r\n{\"verified\":true}",
                second_response,
            ])
            .await;
            let dir = TempDir::new().expect("tempdir");
            let state = AppState::new_with_base_dir(dir.path()).expect("state");
            state.sdk_auth_client.set_test_base_path(base_url).await;
            state
                .sdk_auth_client
                .set_test_auth_cookie_without_user("pending_2fa_cookie")
                .await;

            let value = verify_two_factor_inner(&state, "123456", "totp", false)
                .await
                .expect("sessionReset response");
            assert_eq!(value["success"], serde_json::json!(false));
            assert_eq!(value["sessionReset"], serde_json::json!(true));
            assert!(value["error"].as_str().is_some_and(|s| !s.is_empty()));
            assert_eq!(state.sdk_auth_client.current_auth_cookie(), None);
            assert!(state.sdk_auth_client.cached_user().await.is_none());
            server.await.unwrap();
        }
    }
}
