//! Epic sign-in, using the launcher client exactly as Legendary does (see docs/reference/epic-api.md).

use serde::Deserialize;

use crate::store::StoreError;

pub const CLIENT_ID: &str = "34a02cf8f4414e29b15921876da36f9a";
pub const CLIENT_SECRET: &str = "daafbccc737745039dffe53d94fc76cf";
pub const USER_AGENT: &str = "UELauncher/11.0.1-14907503+++Portal+Release-Live Windows/10.0.19041.1.256.64bit";

pub const LOGIN_URL: &str = "https://www.epicgames.com/id/login?redirectUrl=https%3A%2F%2Fwww.epicgames.com%2Fid%2Fapi%2Fredirect%3FclientId%3D34a02cf8f4414e29b15921876da36f9a%26responseType%3Dcode";

/// The page Epic redirects to after sign-in; its body is JSON holding the code.
pub const REDIRECT_PATH: &str = "/id/api/redirect";

/// A made-up address (the `.invalid` TLD never resolves). The sign-in window's script navigates
/// here with the code; WGL intercepts the navigation before anything is requested.
pub const CALLBACK_HOST: &str = "wgl-callback.invalid";

pub fn is_callback(url: &url::Url) -> bool {
    url.host_str() == Some(CALLBACK_HOST)
}

/// The code from `https://wgl-callback.invalid/epic?code=...`, and nothing else.
pub fn callback_code(url: &url::Url) -> Option<String> {
    if url.scheme() != "https" || !is_callback(url) {
        return None;
    }
    url.query_pairs().find(|(k, _)| k == "code").map(|(_, v)| v.into_owned()).filter(|c| !c.is_empty())
}

/// Finds the authorization code in whatever the user pastes: the redirect page's JSON (with any
/// extra text a browser adds around it), the `...?code=` redirect URL, or a bare 32-char code.
pub fn extract_code(body: &str) -> Option<String> {
    use std::sync::OnceLock;
    static JSON: OnceLock<regex::Regex> = OnceLock::new();
    static URL: OnceLock<regex::Regex> = OnceLock::new();
    let json = JSON.get_or_init(|| regex::Regex::new(r#""authorizationCode"\s*:\s*"([0-9A-Za-z_-]{6,})""#).unwrap());
    let url = URL.get_or_init(|| regex::Regex::new(r"[?&]code=([0-9A-Za-z_-]{6,})").unwrap());
    if let Some(c) = json.captures(body).or_else(|| url.captures(body)) {
        return Some(c[1].to_string());
    }
    let t = body.trim();
    (t.len() == 32 && t.chars().all(|c| c.is_ascii_hexdigit())).then(|| t.to_string())
}

#[derive(Debug, Clone, Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    #[serde(default)]
    pub expires_in: Option<u64>,
    pub refresh_token: String,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(rename = "displayName", default)]
    pub display_name: Option<String>,
}

/// Epic sometimes needs the user to do something on its website first (accept terms, etc.).
fn corrective_action_message(body: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    if v.get("errorCode")?.as_str()? != "errors.com.epicgames.oauth.corrective_action_required" {
        return None;
    }
    let action = v.pointer("/metadata/correctiveAction").and_then(|a| a.as_str()).unwrap_or("");
    Some(match action {
        "EULA_ACCEPTANCE" => "Epic needs you to accept its terms first. Sign in at store.epicgames.com in your browser, accept the terms when asked (or click Get on any free game to trigger it), then link again.".to_string(),
        "PRIVACY_POLICY_ACCEPTANCE" => "Epic needs you to accept its privacy policy first. Sign in at store.epicgames.com in your browser, accept it, then link again.".to_string(),
        other => format!("Epic needs you to finish a step on its website first ({other}). Sign in at store.epicgames.com in your browser, follow the prompt, then link again."),
    })
}

/// POSTs to the OAuth token endpoint. 400/401 means the code or refresh token is no good.
pub async fn request_token(
    http: &reqwest::Client,
    oauth_base: &str,
    form: &[(&str, &str)],
) -> Result<TokenResponse, StoreError> {
    let resp = http
        .post(format!("{oauth_base}/account/api/oauth/token"))
        .basic_auth(CLIENT_ID, Some(CLIENT_SECRET))
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .form(form)
        .send()
        .await
        .map_err(|e| StoreError::Network(e.to_string()))?;
    let status = resp.status();
    if status == reqwest::StatusCode::BAD_REQUEST || status == reqwest::StatusCode::UNAUTHORIZED {
        let body = resp.text().await.unwrap_or_default();
        tracing::warn!(%status, body = %crate::logging::redact(&body), "epic token request rejected");
        if let Some(msg) = corrective_action_message(&body) {
            return Err(StoreError::Other(msg));
        }
        return Err(StoreError::AuthExpired);
    }
    if !status.is_success() {
        return Err(StoreError::Network(format!("Epic sign-in returned {status}")));
    }
    resp.json::<TokenResponse>().await.map_err(|e| StoreError::Other(format!("Epic token response: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_code_reads_authorization_code() {
        let body = r#"{"warning":"Do not share this code with any 3rd party service.","redirectUrl":"https://localhost/launcher/authorized?code=abc123","authorizationCode":"abc123","exchangeCode":null,"sid":null}"#;
        assert_eq!(extract_code(body), Some("abc123".to_string()));
    }

    #[test]
    fn extract_code_null_or_missing_is_none() {
        assert_eq!(extract_code(r#"{"authorizationCode":null,"sid":null}"#), None);
        assert_eq!(extract_code(r#"{"sid":null}"#), None);
        assert_eq!(extract_code("<html>not json</html>"), None);
    }

    #[test]
    fn extract_code_accepts_a_bare_code() {
        assert_eq!(extract_code("  0123456789abcdef0123456789abcdef \n"), Some("0123456789abcdef0123456789abcdef".to_string()));
    }

    #[test]
    fn extract_code_finds_the_code_in_copied_page_text() {
        // Chromium browsers add a "Pretty-print" checkbox label above JSON pages.
        let copied = "Pretty-print \u{2610}\n{\"warning\":\"Do not share this code\",\"redirectUrl\":\"https://localhost/launcher/authorized?code=0123456789abcdef0123456789abcdef\",\"authorizationCode\":\"0123456789abcdef0123456789abcdef\",\"exchangeCode\":null,\"sid\":null}\n";
        assert_eq!(extract_code(copied), Some("0123456789abcdef0123456789abcdef".to_string()));
        let pretty = "{\n  \"authorizationCode\": \"0123456789ABCDEF0123456789abcdef\",\n  \"sid\": null\n}";
        assert_eq!(extract_code(pretty), Some("0123456789ABCDEF0123456789abcdef".to_string()));
    }

    #[test]
    fn extract_code_accepts_the_redirect_url() {
        assert_eq!(
            extract_code("https://localhost/launcher/authorized?code=0123456789abcdef0123456789abcdef"),
            Some("0123456789abcdef0123456789abcdef".to_string())
        );
    }

    #[test]
    fn callback_code_reads_only_our_callback_address() {
        let ok = url::Url::parse("https://wgl-callback.invalid/epic?code=0123456789abcdef0123456789abcdef").unwrap();
        assert_eq!(callback_code(&ok), Some("0123456789abcdef0123456789abcdef".to_string()));
        let other_host = url::Url::parse("https://evil.example/epic?code=0123456789abcdef0123456789abcdef").unwrap();
        assert_eq!(callback_code(&other_host), None);
        let http = url::Url::parse("http://wgl-callback.invalid/epic?code=0123456789abcdef0123456789abcdef").unwrap();
        assert_eq!(callback_code(&http), None);
        let no_code = url::Url::parse("https://wgl-callback.invalid/epic").unwrap();
        assert_eq!(callback_code(&no_code), None);
    }

    #[test]
    fn is_callback_matches_the_host_whatever_the_code() {
        assert!(is_callback(&url::Url::parse("https://wgl-callback.invalid/epic").unwrap()));
        assert!(!is_callback(&url::Url::parse("https://www.epicgames.com/id/api/redirect").unwrap()));
    }

    #[test]
    fn login_url_points_back_to_the_redirect_page() {
        assert!(LOGIN_URL.starts_with("https://www.epicgames.com/id/login?redirectUrl="));
        assert!(LOGIN_URL.contains("clientId%3D34a02cf8f4414e29b15921876da36f9a"));
        assert!(LOGIN_URL.contains("responseType%3Dcode"));
    }
}
