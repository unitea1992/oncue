use crate::domain::models::AppError;
/// User-Agentの正本。版はCargo版へ追随し、連絡先はCargo.tomlの`repository`を使う
/// (VRChat APIはアプリ名・版・連絡先を含むUser-Agentを求める)。
pub const APP_USER_AGENT: &str = concat!(
    "OnCue/",
    env!("CARGO_PKG_VERSION"),
    " (Windows; contact: ",
    env!("CARGO_PKG_REPOSITORY"),
    ")"
);
use reqwest::{cookie::Jar, header::HeaderMap, Client, ClientBuilder, Url};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;

pub const VRCHAT_API_BASE_URL: &str = "https://api.vrchat.cloud/api/1";
pub const VRCHAT_API_HOST: &str = "api.vrchat.cloud";
const MAX_REDIRECTS: usize = 5;

pub(crate) fn is_allowed_redirect_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case(VRCHAT_API_HOST))
        && url.port_or_known_default() == Some(443)
}

pub(crate) fn vrchat_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            return attempt.stop();
        }
        if is_allowed_redirect_url(attempt.url()) {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

pub(crate) fn build_reqwest_client(cookie_jar: Arc<Jar>) -> Result<Client, reqwest::Error> {
    ClientBuilder::new()
        .timeout(Duration::from_secs(30))
        .cookie_provider(cookie_jar)
        .user_agent(APP_USER_AGENT)
        .https_only(true)
        .redirect(vrchat_redirect_policy())
        .build()
}

#[cfg(test)]
pub(crate) fn build_test_reqwest_client(cookie_jar: Arc<Jar>) -> Result<Client, reqwest::Error> {
    ClientBuilder::new()
        .timeout(Duration::from_secs(30))
        .cookie_provider(cookie_jar)
        .user_agent(APP_USER_AGENT)
        .redirect(vrchat_redirect_policy())
        .build()
}

/// 自前注入する認証 Cookie 値の検証。属性注入やヘッダ分割を防ぐ。
pub(crate) fn validate_cookie_value(value: &str) -> Result<&str, AppError> {
    if value.is_empty()
        || value
            .chars()
            .any(|c| matches!(c, ';' | '\r' | '\n') || c.is_whitespace() || c.is_control())
    {
        return Err(AppError::InvalidInput(
            "認証Cookieの形式が正しくありません。".to_string(),
        ));
    }
    Ok(value)
}

/// HostOnly・Secure 属性付きで `auth` Cookie を注入する（Domain 属性は付与しない）。
pub(crate) fn add_host_only_secure_auth_cookie(
    jar: &Jar,
    url: &Url,
    cookie_value: &str,
) -> Result<(), AppError> {
    let valid = validate_cookie_value(cookie_value)?;
    let cookie = format!("auth={}; Path=/; Secure", valid);
    jar.add_cookie_str(&cookie, url);
    Ok(())
}

#[derive(Debug, Error)]
pub enum HttpError {
    #[error("Request failed: {0}")]
    Request(#[from] reqwest::Error),
    #[error("Invalid JSON response: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Rate limit exceeded")]
    RateLimited { retry_after_secs: Option<u64> },
    #[error("Unauthorized: {0}")]
    Unauthorized(String),
    #[error("Access forbidden: {0}")]
    Forbidden(String),
    #[error("Not found")]
    NotFound,
    #[error("Server error: {0}")]
    ServerError(u16),
}

impl HttpError {
    pub fn retry_after_secs(&self) -> Option<u64> {
        match self {
            HttpError::RateLimited { retry_after_secs } => *retry_after_secs,
            _ => None,
        }
    }
}

impl From<HttpError> for AppError {
    fn from(e: HttpError) -> Self {
        match e {
            HttpError::RateLimited { retry_after_secs } => AppError::rate_limited(retry_after_secs),
            // VRChatの応答本文は英語の生データのため画面へ出さない。
            HttpError::Unauthorized(_) => AppError::Auth(
                "VRChatのログイン状態が無効になりました。ログインし直してください。".to_string(),
            ),
            HttpError::Forbidden(_) => AppError::Forbidden(FORBIDDEN_MESSAGE.to_string()),
            HttpError::NotFound => AppError::NotFound(
                "VRChat上で対象が見つかりませんでした。グループIDなどを確認してください。"
                    .to_string(),
            ),
            HttpError::ServerError(code) if code >= 500 => AppError::Api(format!(
                "VRChatサーバーでエラーが発生しました（HTTP {}）。しばらく待ってから再試行してください。",
                code
            )),
            HttpError::ServerError(code) => AppError::Api(format!(
                "VRChat APIへの要求が受け付けられませんでした（HTTP {}）。",
                code
            )),
            HttpError::Request(err) if err.is_timeout() => AppError::Network(
                "接続がタイムアウトしました。インターネット接続を確認してください。".to_string(),
            ),
            HttpError::Request(_) => AppError::Network(
                "VRChatに接続できませんでした。インターネット接続を確認してください。".to_string(),
            ),
            HttpError::Json(_) => AppError::Api(
                "VRChatからの応答を読み取れませんでした。VRChat側の仕様変更の可能性があります。"
                    .to_string(),
            ),
        }
    }
}

/// 403の表示文。グループ関連の取得で起きることが大半のため、確認先を添える。
pub const FORBIDDEN_MESSAGE: &str =
    "VRChatにアクセスを拒否されました。対象グループのメンバーか、閲覧権限があるかを確認してください。";

#[derive(Debug, serde::Deserialize)]
struct ErrorEnvelope {
    error: Option<ErrorDetail>,
}

#[derive(Debug, serde::Deserialize)]
struct ErrorDetail {
    message: Option<String>,
}

fn extract_error_message(body: &str) -> Option<String> {
    serde_json::from_str::<ErrorEnvelope>(body)
        .ok()
        .and_then(|envelope| envelope.error)
        .and_then(|error| error.message)
}

/// Retry-Afterの上限（1日）。監視窓はこれよりずっと短いので、上限を超える値は
/// どれも窓外停止になり、日時計算の範囲外にも届かない。
const MAX_RETRY_AFTER_SECS: u64 = 86_400;

/// Retry-Afterヘッダを秒数へ変換する。秒数またはHTTP-dateを受理し、
/// 解析不能・過去時刻はNone。上限を超える値は上限に切り詰める（u64に収まらない桁数も含む）。
fn parse_retry_after(headers: &HeaderMap) -> Option<u64> {
    let value = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        let secs = value.parse::<u64>().unwrap_or(u64::MAX);
        return Some(secs.min(MAX_RETRY_AFTER_SECS));
    }
    if let Ok(date) = chrono::DateTime::parse_from_rfc2822(value) {
        let delta = date.timestamp() - chrono::Utc::now().timestamp();
        if delta > 0 {
            return Some((delta as u64).min(MAX_RETRY_AFTER_SECS));
        }
    }
    None
}

fn map_status(status: u16, headers: &HeaderMap, body: Option<&str>) -> Result<(), HttpError> {
    match status {
        429 => Err(HttpError::RateLimited {
            retry_after_secs: parse_retry_after(headers),
        }),
        401 => Err(HttpError::Unauthorized(
            body.and_then(extract_error_message)
                .unwrap_or_else(|| "Unauthorized".to_string()),
        )),
        403 => Err(HttpError::Forbidden(
            body.and_then(extract_error_message)
                .unwrap_or_else(|| "Forbidden".to_string()),
        )),
        404 => Err(HttpError::NotFound),
        code if code >= 300 => Err(HttpError::ServerError(code)),
        _ => Ok(()),
    }
}

/// VRChat API用HTTPクライアント。接続再利用のため要求ごとに作り直さない。
/// reqwestのClientは内部でコネクションプールを持ちCloneは安価だが、
/// ここではAppStateが単一インスタンスを保持し、各メソッドが&selfで並行利用する。
pub struct HttpClient {
    client: Client,
    base_url: String,
    cookie_jar: Arc<Jar>,
}

impl HttpClient {
    pub fn new() -> Result<Self, HttpError> {
        let cookie_jar = Arc::new(Jar::default());
        let client = build_reqwest_client(cookie_jar.clone())?;
        Ok(Self {
            client,
            base_url: VRCHAT_API_BASE_URL.to_string(),
            cookie_jar,
        })
    }

    #[cfg(test)]
    pub(crate) fn with_base_url(base_url: String) -> Result<Self, HttpError> {
        let cookie_jar = Arc::new(Jar::default());
        let client = Self::build_client_for_base_url(&base_url, cookie_jar.clone())?;
        Ok(Self {
            client,
            base_url,
            cookie_jar,
        })
    }

    fn build_client_for_base_url(
        base_url: &str,
        cookie_jar: Arc<Jar>,
    ) -> Result<Client, reqwest::Error> {
        #[cfg(test)]
        if base_url.starts_with("http://127.0.0.1") || base_url.starts_with("http://localhost") {
            return build_test_reqwest_client(cookie_jar);
        }
        let _ = base_url;
        build_reqwest_client(cookie_jar)
    }

    /// メモリ認証を正本とし、保存Cookieの再投入は行わない。
    /// 呼び出し側(SDK認証クライアント由来のCookie伝搬)が直列化する。
    pub fn with_auth_cookie(&self, cookie_value: &str) -> Result<(), AppError> {
        let url: Url = self
            .base_url
            .parse()
            .map_err(|_| AppError::InvalidInput("APIのURLが不正です。".to_string()))?;
        add_host_only_secure_auth_cookie(&self.cookie_jar, &url, cookie_value)
    }

    #[cfg(test)]
    pub(crate) fn has_cookies(&self) -> bool {
        use reqwest::cookie::CookieStore;
        self.base_url
            .parse()
            .ok()
            .and_then(|url| self.cookie_jar.cookies(&url))
            .is_some()
    }

    /// CookieJar と reqwest::Client を再構築し、全 Cookie を消去する。
    pub fn clear_auth(&mut self) {
        let new_jar = Arc::new(Jar::default());
        match Self::build_client_for_base_url(&self.base_url, new_jar.clone()) {
            Ok(new_client) => {
                self.cookie_jar = new_jar;
                self.client = new_client;
            }
            Err(_) => {
                if let Ok(url) = self.base_url.parse() {
                    self.cookie_jar.add_cookie_str(
                        "auth=; Path=/; Secure; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
                        &url,
                    );
                }
            }
        }
    }

    pub async fn get<T: for<'de> Deserialize<'de>>(&self, endpoint: &str) -> Result<T, HttpError> {
        let url = format!("{}{}", self.base_url, endpoint);

        let response = self.client.get(&url).send().await?;
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body = response.bytes().await?;

        if status >= 300 {
            let error_body = String::from_utf8_lossy(&body);
            map_status(status, &headers, Some(&error_body))?;
        }

        let data = serde_json::from_slice::<T>(&body)?;
        Ok(data)
    }

    pub async fn post<T: for<'de> Deserialize<'de>, B: Serialize>(
        &self,
        endpoint: &str,
        body: &B,
    ) -> Result<T, HttpError> {
        let url = format!("{}{}", self.base_url, endpoint);

        let response = self.client.post(&url).json(body).send().await?;
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body = response.bytes().await?;

        if status >= 300 {
            let error_body = String::from_utf8_lossy(&body);
            map_status(status, &headers, Some(&error_body))?;
        }

        let data = serde_json::from_slice::<T>(&body)?;
        Ok(data)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CurrentUser {
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub two_factor_auth_enabled: bool,
    /// VRChatのユーザー画像URL。取得不可のときはNone。
    #[serde(default)]
    pub profile_icon_url: Option<String>,
    pub presence: Option<Presence>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Presence {
    pub world: String,
    pub instance: String,
    pub traveling_to_world: Option<String>,
    pub traveling_to_instance: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::{HeaderValue, RETRY_AFTER};

    fn headers_with_retry_after(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_str(value).unwrap());
        headers
    }

    #[test]
    fn retry_after_parser_table() {
        // 秒数 / 不正 / 欠落 / HTTP-date未来 / 過去 の parser 分類を1本で確認する。
        let cases: Vec<(&str, Option<u64>)> = vec![
            ("20", Some(20)),
            ("3600", Some(3600)),
            ("86400", Some(MAX_RETRY_AFTER_SECS)),
            ("86401", Some(MAX_RETRY_AFTER_SECS)),
            ("99999999999999999", Some(MAX_RETRY_AFTER_SECS)),
            ("99999999999999999999999", Some(MAX_RETRY_AFTER_SECS)),
            ("soon", None),
            ("-5", None),
            ("", None),
        ];
        for (value, expected) in cases {
            let headers = if value.is_empty() {
                HeaderMap::new()
            } else {
                headers_with_retry_after(value)
            };
            assert_eq!(parse_retry_after(&headers), expected, "value={:?}", value);
        }
        assert_eq!(parse_retry_after(&HeaderMap::new()), None);
        let future = (chrono::Utc::now() + chrono::Duration::seconds(45))
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        let parsed = parse_retry_after(&headers_with_retry_after(&future)).unwrap();
        assert!((40..=50).contains(&parsed), "got {}", parsed);
        let past = (chrono::Utc::now() - chrono::Duration::seconds(60))
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        assert_eq!(
            parse_retry_after(&headers_with_retry_after(&past)),
            None,
            "past HTTP-date"
        );
    }

    #[test]
    fn rate_limit_retry_after_propagates_unmodified() {
        // 上限内のRetry-Afterが HttpError → AppError まで改変されないことを1本で確認する。
        // 尊重と窓外停止はscheduler側の判定。
        let headers = headers_with_retry_after("3600");
        match map_status(429, &headers, None) {
            Err(HttpError::RateLimited { retry_after_secs }) => {
                assert_eq!(retry_after_secs, Some(3600))
            }
            other => panic!("unexpected: {:?}", other),
        }
        let app: AppError = HttpError::RateLimited {
            retry_after_secs: Some(3600),
        }
        .into();
        assert_eq!(app.retry_after_secs(), Some(3600));
        // ヘッダなし429はNoneのまま伝搬する。
        match map_status(429, &HeaderMap::new(), None) {
            Err(HttpError::RateLimited { retry_after_secs }) => {
                assert_eq!(retry_after_secs, None)
            }
            other => panic!("unexpected: {:?}", other),
        }
        let app: AppError = HttpError::RateLimited {
            retry_after_secs: None,
        }
        .into();
        assert_eq!(app.retry_after_secs(), None);
        // 上限内の遠い未来のHTTP-dateも端まで通し、上限を超える日時は上限に切り詰める。
        let far_future = (chrono::Utc::now() + chrono::Duration::seconds(7200))
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        let parsed = parse_retry_after(&headers_with_retry_after(&far_future)).unwrap();
        assert!((7100..=7300).contains(&parsed), "got {}", parsed);
        let beyond_cap = (chrono::Utc::now() + chrono::Duration::days(30))
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        assert_eq!(
            parse_retry_after(&headers_with_retry_after(&beyond_cap)),
            Some(MAX_RETRY_AFTER_SECS)
        );
    }

    #[test]
    fn map_status_classifies_expected_errors() {
        let headers = HeaderMap::new();
        assert!(matches!(
            map_status(401, &headers, None),
            Err(HttpError::Unauthorized(_))
        ));
        assert!(matches!(
            map_status(403, &headers, None),
            Err(HttpError::Forbidden(_))
        ));
        assert!(matches!(
            map_status(404, &headers, None),
            Err(HttpError::NotFound)
        ));
        assert!(matches!(
            map_status(503, &headers, None),
            Err(HttpError::ServerError(503))
        ));
        assert!(map_status(200, &headers, None).is_ok());
    }

    #[test]
    fn forbidden_maps_to_forbidden_not_auth() {
        let app: AppError = HttpError::Forbidden("private group".to_string()).into();
        assert!(matches!(app, AppError::Forbidden(_)));
        assert!(!matches!(app, AppError::Auth(_)));
    }

    // map_status_429_carries_retry_after / rate_limited_maps_with_retry_after /
    // explicit_retry_after_is_never_truncated は上記2本へ集約したため削除。

    #[test]
    fn deserialize_current_user_minimal_shape() {
        let json = serde_json::json!({
            "id": "usr_123",
            "username": "test-user",
            "displayName": "Test User",
            "twoFactorAuthEnabled": true,
            "presence": {
                "world": "wrld_123",
                "instance": "12345",
                "travelingToWorld": null,
                "travelingToInstance": null
            }
        });

        let parsed: CurrentUser = serde_json::from_value(json).unwrap();

        assert_eq!(parsed.display_name, "Test User");
        assert!(parsed.two_factor_auth_enabled);
    }

    #[test]
    fn redirect_url_allowlist_permits_only_https_vrchat_api_host() {
        let cases = [
            ("https://api.vrchat.cloud/api/1/auth/user", true),
            ("https://API.VRCHAT.CLOUD/api/1/users", true),
            ("http://api.vrchat.cloud/api/1/auth/user", false),
            ("https://sub.api.vrchat.cloud/api/1/auth/user", false),
            ("https://api.vrchat.cloud.evil.example/api/1", false),
            ("https://example.com/api/1", false),
            ("https://api.vrchat.cloud:8443/api/1", false),
        ];
        for (raw, expected) in cases {
            let url = Url::parse(raw).unwrap();
            assert_eq!(is_allowed_redirect_url(&url), expected, "url={raw}");
        }
    }

    #[test]
    fn auth_cookie_injection_is_host_only_secure_and_rejects_invalid_chars() {
        use reqwest::cookie::CookieStore;

        let client = HttpClient::new().unwrap();
        for bad in [
            "",
            "abc; Path=/evil",
            "abc\r\nX-Injected: 1",
            "abc\ndef",
            "abc def",
            "abc\tdef",
        ] {
            assert!(
                matches!(client.with_auth_cookie(bad), Err(AppError::InvalidInput(_))),
                "bad={bad:?}"
            );
        }

        client.with_auth_cookie("authcookie_valid_123").unwrap();
        let api_https = Url::parse("https://api.vrchat.cloud/api/1").unwrap();
        let api_http = Url::parse("http://api.vrchat.cloud/api/1").unwrap();
        let subdomain_https = Url::parse("https://sub.api.vrchat.cloud/api/1").unwrap();

        let sent = client
            .cookie_jar
            .cookies(&api_https)
            .expect("must send over https to api.vrchat.cloud");
        assert_eq!(sent.to_str().unwrap(), "auth=authcookie_valid_123");
        assert!(
            client.cookie_jar.cookies(&api_http).is_none(),
            "Secure cookie must not be sent over http"
        );
        assert!(
            client.cookie_jar.cookies(&subdomain_https).is_none(),
            "HostOnly cookie must not be sent to subdomains"
        );
    }

    #[test]
    fn clear_auth_rebuilds_jar_and_removes_all_cookies() {
        use reqwest::cookie::CookieStore;

        let mut client = HttpClient::new().unwrap();
        let api_https = Url::parse("https://api.vrchat.cloud/api/1").unwrap();
        client.with_auth_cookie("auth_val").unwrap();
        client
            .cookie_jar
            .add_cookie_str("twoFactorAuth=device_token; Path=/; Secure", &api_https);
        let old_jar = client.cookie_jar.clone();
        assert!(client.cookie_jar.cookies(&api_https).is_some());

        client.clear_auth();
        assert!(!Arc::ptr_eq(&old_jar, &client.cookie_jar));
        assert!(client.cookie_jar.cookies(&api_https).is_none());
    }

    #[tokio::test]
    async fn production_client_rejects_plain_http() {
        let jar = Arc::new(Jar::default());
        let client = build_reqwest_client(jar).unwrap();
        let err = client
            .get("http://127.0.0.1:1/should-not-connect")
            .send()
            .await
            .expect_err("https_only must reject http:// URL");
        assert!(err.is_builder() || err.to_string().contains("HTTPS"));
    }

    #[tokio::test]
    async fn redirect_to_disallowed_host_is_stopped() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let target_hits = Arc::new(AtomicUsize::new(0));
        let server_target_hits = target_hits.clone();
        let redirect_target = format!("http://{}/leaked", addr);

        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut raw = Vec::new();
                let mut buf = [0u8; 1024];
                loop {
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let req = String::from_utf8_lossy(&raw);
                let first_line = req.lines().next().unwrap_or("");
                let response = if first_line.contains("/leaked") {
                    server_target_hits.fetch_add(1, Ordering::SeqCst);
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_string()
                } else {
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        redirect_target
                    )
                };
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });

        let client = HttpClient::with_base_url(format!("http://{}", addr)).unwrap();
        let result: Result<serde_json::Value, HttpError> = client.get("/start").await;
        assert!(matches!(result, Err(HttpError::ServerError(302))));
        assert_eq!(target_hits.load(Ordering::SeqCst), 0);

        server.abort();
    }
}
