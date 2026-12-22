//! Maps GOG library releases + gamesdb metadata to `OwnedGame`s.

use serde_json::Value;

use crate::store::{GameKey, OwnedGame, StoreId};

/// `None` for DLC, mods and games hidden from the library.
pub fn to_owned_game(external_id: &str, meta: &Value) -> Option<OwnedGame> {
    if meta.get("type").and_then(Value::as_str) != Some("game") {
        return None;
    }
    let game = meta.get("game")?;
    if game.get("visible_in_library").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let star = |v: &Value| v.get("title")?.get("*")?.as_str().filter(|t| !t.is_empty()).map(str::to_string);
    let title = star(meta).or_else(|| star(game))?;
    let art_url = game
        .get("vertical_cover")
        .and_then(|c| c.get("url_format"))
        .and_then(Value::as_str)
        .map(|u| u.replace("{formatter}", "").replace("{ext}", "jpg"));
    Some(OwnedGame {
        key: GameKey { store: StoreId::Gog, id: external_id.to_string() },
        title,
        art_url,
        install_size: None,
        third_party_launcher: None,
        prerequisites: vec![],
    })
}

/// The `api.gog.com/products/<id>` fallback. `None` for DLC/packs (`game_type` other than "game").
pub fn from_product(external_id: &str, product: &Value) -> Option<OwnedGame> {
    if product.get("game_type").and_then(Value::as_str).is_some_and(|t| t != "game") {
        return None;
    }
    let title = product.get("title").and_then(Value::as_str).filter(|t| !t.is_empty())?.to_string();
    let images = product.get("images");
    let art_url = ["logo2x", "logo"]
        .iter()
        .find_map(|k| images?.get(*k)?.as_str())
        .map(|u| if u.starts_with("//") { format!("https:{u}") } else { u.to_string() });
    Some(OwnedGame {
        key: GameKey { store: StoreId::Gog, id: external_id.to_string() },
        title,
        art_url,
        install_size: None,
        third_party_launcher: None,
        prerequisites: vec![],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Value {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/gog").join(name);
        serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
    }

    #[test]
    fn a_visible_game_maps_with_formatted_cover() {
        let g = to_owned_game("1001", &fixture("gamesdb_1001.json")).unwrap();
        assert_eq!(g.key.to_string(), "gog:1001");
        assert_eq!(g.title, "Alpha Quest");
        assert_eq!(g.art_url.as_deref(), Some("https://images.gog-statics.com/aaa.jpg"));
        assert_eq!(g.third_party_launcher, None);
    }

    #[test]
    fn dlc_and_hidden_games_are_skipped() {
        assert!(to_owned_game("1002", &fixture("gamesdb_1002.json")).is_none());
        assert!(to_owned_game("1003", &fixture("gamesdb_1003.json")).is_none());
    }

    #[test]
    fn the_title_falls_back_to_the_game_object_and_no_cover_is_fine() {
        let g = to_owned_game("1004", &fixture("gamesdb_1004.json")).unwrap();
        assert_eq!(g.title, "Beta Racer");
        assert_eq!(g.art_url, None);
    }
}
