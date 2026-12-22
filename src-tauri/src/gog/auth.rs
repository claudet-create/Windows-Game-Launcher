//! GOG sign-in with the Galaxy client id (see docs/reference/gog-api.md).

use url::Url;

use crate::store::StoreError;

pub const CLIENT_ID: &str = "46899977096215655";
pub const CLIENT_SECRET: &str = "9d85c43b1482497dbbce61f6e4aa173a433796eeae2ca8c5f6129f2dc4de46d9";
pub const REDIRECT: &str = "https://embed.gog.com/on_login_success?origin=client";
/// Unconfirmed against a live sign-in (manual check pending); the redirect above is what matters.
pub const LOGIN_URL: &str = "https://auth.gog.com/auth?client_id=46899977096215655&redirect_uri=https%3A%2F%2Fembed.gog.com%2Fon_login_success%3Forigin%3Dclient&response_type=code&layout=client2";

/// The navigation GOG makes after sign-in: `https://embed.gog.com/on_login_success?...`.
pub fn is_redirect(url: &Url) -> bool {
    url.scheme() == "https" && url.host_str() == Some("embed.gog.com") && url.path() == "/on_login_success"
}

/// The `code` on GOG's redirect URL, and nothing from any other address.
pub fn code_from_redirect(url: &Url) -> Option<String> {
    if !is_redirect(url) {
        return None;
    }
    url.query_pairs().find(|(k, _)| k == "code").map(|(_, v)| v.into_owned()).filter(|c| !c.is_empty())
}

pub enum Grant<'a> {
    Code(&'a str),
    Refresh(&'a str),
}

#[derive(Debug, Clone)]
pub struct GogToken {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_in: u64,
    pub user_id: String,
}

pub async fn request_token(http: &reqwest::Client, base: &str, grant: Grant<'_>) -> Result<GogToken, StoreError> {
    let mut query = vec![("client_id", CLIENT_ID), ("client_secret", CLIENT_SECRET)];
    match grant {
        Grant::Code(code) => query.extend([("grant_type", "authorization_code"), ("redirect_uri", REDIRECT), ("code", code)]),
        Grant::Refresh(token) => query.extend([("grant_type", "refresh_token"), ("refresh_token", token)]),
    }
    let resp = http
        .get(format!("{base}/token"))
        .query(&query)
        .send()
        .await
        .map_err(|e| StoreError::Network(e.without_url().to_string()))?;
    let status = resp.status();
    if status == reqwest::StatusCode::BAD_REQUEST || status == reqwest::StatusCode::UNAUTHORIZED {
        let body = resp.text().await.unwrap_or_default();
        tracing::warn!(%status, body = %crate::logging::redact(&body), "gog token request rejected");
        return Err(StoreError::AuthExpired);
    }
    if !status.is_success() {
        return Err(StoreError::Network(format!("GOG sign-in returned {status}")));
    }
    let v: serde_json::Value =
        resp.json().await.map_err(|e| StoreError::Other(format!("GOG token response: {}", e.without_url())))?;
    let text = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
    // `user_id` is a string today; accept a number too.
    let user_id = text("user_id").or_else(|| v.get("user_id").and_then(|x| x.as_u64()).map(|n| n.to_string()));
    match (text("access_token"), text("refresh_token"), user_id) {
        (Some(access_token), Some(refresh_token), Some(user_id)) => Ok(GogToken {
            access_token,
            refresh_token,
            expires_in: v.get("expires_in").and_then(|x| x.as_u64()).unwrap_or(3600),
            user_id,
        }),
        _ => Err(StoreError::Other("GOG token response was missing fields".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn code_is_read_from_the_redirect() {
        assert_eq!(
            code_from_redirect(&u("https://embed.gog.com/on_login_success?origin=client&code=abc")),
            Some("abc".to_string())
        );
    }

    #[test]
    fn other_addresses_give_no_code() {
        assert_eq!(code_from_redirect(&u("https://evil.example/on_login_success?code=abc")), None);
        assert_eq!(code_from_redirect(&u("https://embed.gog.com/other?code=abc")), None);
        assert_eq!(code_from_redirect(&u("http://embed.gog.com/on_login_success?code=abc")), None);
        assert_eq!(code_from_redirect(&u("https://embed.gog.com/on_login_success?origin=client")), None);
        assert_eq!(code_from_redirect(&u("https://embed.gog.com/on_login_success?code=")), None);
    }

    #[test]
    fn is_redirect_matches_host_and_path_only() {
        assert!(is_redirect(&u("https://embed.gog.com/on_login_success?origin=client")));
        assert!(!is_redirect(&u("https://embed.gog.com/userData.json")));
        assert!(!is_redirect(&u("https://auth.gog.com/on_login_success")));
    }

    #[test]
    fn login_url_carries_client_and_redirect() {
        assert!(LOGIN_URL.contains("client_id=46899977096215655"));
        assert!(LOGIN_URL.contains("redirect_uri=https%3A%2F%2Fembed.gog.com%2Fon_login_success%3Forigin%3Dclient"));
        assert_eq!(
            urlencoding::decode("https%3A%2F%2Fembed.gog.com%2Fon_login_success%3Forigin%3Dclient").unwrap(),
            REDIRECT
        );
    }
}
