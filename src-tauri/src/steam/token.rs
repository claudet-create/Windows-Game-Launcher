//! A saved Steam sign-in: the account's sign-in name and Steam's refresh token, kept together as
//! one Credential Manager entry because Steam wants both.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::Value;

#[derive(Clone, PartialEq, Eq)]
pub struct Saved {
    pub name: String,
    pub token: String,
}

/// Never shows the token, even if something logs it.
impl std::fmt::Debug for Saved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Saved(..)")
    }
}

impl Saved {
    pub fn to_secret(&self) -> String {
        format!("{}\n{}", self.name, self.token)
    }

    pub fn parse(secret: &str) -> Option<Saved> {
        let (name, token) = secret.split_once('\n')?;
        (!name.is_empty() && !token.is_empty()).then(|| Saved { name: name.into(), token: token.into() })
    }

    fn claims(&self) -> Option<Value> {
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(self.token.split('.').nth(1)?).ok()?).ok()
    }

    /// The account's SteamID64.
    pub fn steam_id(&self) -> Option<String> {
        self.claims()?.get("sub")?.as_str().map(String::from)
    }

    /// Whether the token runs out within 60 days (`now` in Unix seconds).
    pub fn should_renew(&self, now: u64) -> bool {
        self.claims().and_then(|c| c.get("exp")?.as_u64()).is_some_and(|exp| exp < now + 60 * 86_400)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    fn jwt(claims: &str) -> String {
        format!("eyJh.{}.sig", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims))
    }

    #[test]
    fn round_trips_through_one_secret() {
        let s = Saved { name: "ed".into(), token: jwt(r#"{"sub":"76561197960287930","exp":1800000000}"#) };
        assert_eq!(Saved::parse(&s.to_secret()), Some(s.clone()));
        assert_eq!(s.steam_id().as_deref(), Some("76561197960287930"));
        assert_eq!(Saved::parse("no newline"), None);
        assert_eq!(Saved::parse("\ntoken"), None);
    }

    #[test]
    fn asks_for_a_new_token_two_months_before_it_runs_out() {
        let s = |exp: u64| Saved { name: "ed".into(), token: jwt(&format!(r#"{{"sub":"1","exp":{exp}}}"#)) };
        let day = 86_400;
        assert!(!s(1000 * day).should_renew(900 * day));
        assert!(s(1000 * day).should_renew(950 * day));
        assert!(!Saved { name: "x".into(), token: "junk".into() }.should_renew(0));
        assert_eq!(Saved { name: "x".into(), token: "junk".into() }.steam_id(), None);
    }
}
