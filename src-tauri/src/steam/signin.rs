//! Signing in by scanning a QR code with the Steam phone app.

use std::sync::Arc;
use std::time::Duration;

use prost::Message;
use steamroom::client::{Ready, SteamClient};
use steamroom::generated as pb;
use tokio_util::sync::CancellationToken;

use super::refresh_key;
use super::session::{connect, steam_err, Session};
use super::token::Saved;
use crate::secrets::{MemorySecrets, SecretStore};
use crate::store::StoreError;

/// A finished sign-in, not saved yet.
pub struct SignedIn {
    pub steam_id: String,
    pub name: String,
    pub saved: Saved,
}

/// The code as an SVG picture (black on white, so phones read it in dark mode too).
pub fn picture(address: &str) -> Result<String, StoreError> {
    let code = qrcode::QrCode::new(address).map_err(|e| StoreError::Other(format!("couldn't draw the code: {e}")))?;
    Ok(code.render::<qrcode::render::svg::Color>().min_dimensions(240, 240).build())
}

/// Shows codes through `show` (Steam replaces them every so often) until one is approved on the
/// phone or `cancel` fires, then checks that the new sign-in really works.
pub async fn sign_in(show: impl Fn(&str), cancel: CancellationToken) -> Result<SignedIn, StoreError> {
    let saved = tokio::select! {
        _ = cancel.cancelled() => return Err(StoreError::Cancelled),
        saved = approved(show) => saved?,
    };
    let steam_id = saved.steam_id().ok_or_else(|| StoreError::Other("Steam didn't say which account signed in".into()))?;
    let secrets = Arc::new(MemorySecrets::default());
    secrets.set(&refresh_key(&steam_id), &saved.to_secret()).map_err(|e| StoreError::Other(e.to_string()))?;
    let session = Session::new(secrets, steam_id.clone());
    let name = match session.persona(steam_id.parse().unwrap_or_default()).await {
        Err(StoreError::AuthExpired) => return Err(StoreError::Other("Steam didn't accept the new sign-in. Try again.".into())),
        found => found.ok().flatten().unwrap_or_else(|| saved.name.clone()),
    };
    Ok(SignedIn { steam_id, name, saved })
}

async fn approved(show: impl Fn(&str)) -> Result<Saved, StoreError> {
    let mut client = connect().await?;
    loop {
        match one_code(&client, &show).await {
            Ok(Some(saved)) => return Ok(saved),
            Ok(None) => {} // it expired: show another
            Err(StoreError::Network(e)) => {
                tracing::info!(error = %e, "Steam sign-in: connecting again");
                tokio::time::sleep(Duration::from_secs(2)).await;
                client = connect().await?;
            }
            Err(e) => return Err(e),
        }
    }
}

/// `None` when Steam gives up on this code before anyone approves it.
async fn one_code(client: &SteamClient<Ready>, show: impl Fn(&str)) -> Result<Option<Saved>, StoreError> {
    let limit = Duration::from_secs(30);
    let slow = |_| StoreError::Network("Steam: no answer".into());
    let req = pb::CAuthenticationBeginAuthSessionViaQrRequest { device_friendly_name: Some("WGL".into()), platform_type: Some(1), ..Default::default() };
    let session = tokio::time::timeout(limit, client.begin_auth_session_via_qr(req)).await.map_err(slow)?.map_err(steam_err)?;
    show(session.challenge_url.as_deref().ok_or_else(|| StoreError::Other("Steam sent no code".into()))?);
    let mut id = session.client_id;
    loop {
        tokio::time::sleep(Duration::from_secs_f32(session.poll_interval.unwrap_or(5.0).clamp(1.0, 30.0))).await;
        let req = pb::CAuthenticationPollAuthSessionStatusRequest { client_id: id, request_id: session.request_id.clone(), ..Default::default() }.encode_to_vec();
        let answer = tokio::time::timeout(limit, client.call_service_method_non_authed("Authentication.PollAuthSessionStatus#1", &req)).await.map_err(slow)?;
        let answer = match answer {
            Ok(a) => a,
            Err(steamroom::Error::Connection(steamroom::error::ConnectionError::ServiceMethodFailed(why))) => {
                tracing::info!(why = ?why, "Steam sign-in: this code is no longer valid");
                return Ok(None);
            }
            Err(e) => return Err(steam_err(e)),
        };
        let r: pb::CAuthenticationPollAuthSessionStatusResponse = answer.decode().map_err(|e| StoreError::Network(e.to_string()))?;
        if let Some(token) = r.refresh_token.filter(|t| !t.is_empty()) {
            let name = r.account_name.filter(|n| !n.is_empty()).ok_or_else(|| StoreError::Other("Steam didn't say which account signed in".into()))?;
            return Ok(Some(Saved { name, token }));
        }
        id = r.new_client_id.or(id);
        if let Some(address) = r.new_challenge_url {
            show(&address);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_a_code() {
        let svg = picture("https://s.team/q/1/1234567890").unwrap();
        assert!(svg.contains("<svg") && svg.contains("#fff") && !svg.contains("s.team"), "{}", &svg[..200]);
    }

    #[tokio::test]
    #[ignore = "asks the real Steam"]
    async fn shows_a_real_code_and_can_be_cancelled() {
        let cancel = CancellationToken::new();
        let seen = std::sync::Mutex::new(Vec::new());
        let stop = cancel.clone();
        let result = sign_in(|a| { seen.lock().unwrap().push(a.to_string()); let stop = stop.clone(); tokio::spawn(async move { tokio::time::sleep(Duration::from_secs(8)).await; stop.cancel() }); }, cancel).await;
        assert!(matches!(result, Err(StoreError::Cancelled)));
        assert!(seen.lock().unwrap()[0].starts_with("https://s.team/q/"));
    }
}
