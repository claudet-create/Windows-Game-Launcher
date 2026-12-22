//! Maps Epic launcher assets + catalog items to `OwnedGame`s.

use serde::Deserialize;
use serde_json::Value;

use crate::store::{GameKey, OwnedGame, StoreId};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Asset {
    pub app_name: String,
    pub namespace: String,
    pub catalog_item_id: String,
    #[serde(default)]
    pub build_version: String,
}

/// Drops Unreal Engine assets and duplicate app names.
pub fn game_assets(assets: Vec<Asset>) -> Vec<Asset> {
    let mut seen = std::collections::HashSet::new();
    assets
        .into_iter()
        .filter(|a| a.namespace != "ue")
        .filter(|a| seen.insert(a.app_name.clone()))
        .collect()
}

fn third_party(item: &Value) -> Option<String> {
    let attrs = item.get("customAttributes")?;
    let value = ["ThirdPartyManagedApp", "ThirdPartyManagedProvider"]
        .iter()
        .find_map(|k| attrs.get(*k)?.get("value")?.as_str().filter(|v| !v.is_empty()))?;
    Some(match value.to_lowercase().as_str() {
        "origin" | "the ea app" | "ea app" => "EA app".to_string(),
        "ubisoftconnect" | "uplay" | "ubisoft connect" => "Ubisoft Connect".to_string(),
        _ => value.to_string(),
    })
}

fn art(item: &Value) -> Option<String> {
    let images = item.get("keyImages")?.as_array()?;
    ["DieselGameBoxTall", "DieselGameBox", "Thumbnail"].iter().find_map(|t| {
        images
            .iter()
            .find(|i| i.get("type").and_then(Value::as_str) == Some(*t))
            .and_then(|i| i.get("url")?.as_str())
            .map(str::to_string)
    })
}

/// `None` for DLC and mods.
pub fn to_owned_game(asset: &Asset, catalog_item: &Value) -> Option<OwnedGame> {
    if catalog_item.get("mainGameItem").is_some() {
        return None;
    }
    let is_mod = catalog_item
        .get("categories")
        .and_then(Value::as_array)
        .is_some_and(|cats| cats.iter().any(|c| c.get("path").and_then(Value::as_str) == Some("mods")));
    if is_mod {
        return None;
    }
    Some(OwnedGame {
        key: GameKey { store: StoreId::Epic, id: asset.app_name.clone() },
        title: catalog_item.get("title").and_then(Value::as_str).unwrap_or(&asset.app_name).to_string(),
        art_url: art(catalog_item),
        install_size: None,
        third_party_launcher: third_party(catalog_item),
        prerequisites: vec![],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> serde_json::Value {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/epic").join(name);
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn assets() -> Vec<Asset> {
        serde_json::from_value(fixture("assets.json")).unwrap()
    }

    fn catalog(id: &str) -> serde_json::Value {
        fixture("catalog.json")[id].clone()
    }

    #[test]
    fn base_game_maps_to_owned_game_with_tall_art() {
        let a = assets().into_iter().find(|a| a.app_name == "Fortnite_Hades").unwrap();
        let g = to_owned_game(&a, &catalog("cat-hades")).unwrap();
        assert_eq!(g.key.id, "Fortnite_Hades");
        assert_eq!(g.title, "Hades");
        assert_eq!(g.art_url.as_deref(), Some("https://cdn1.epicgames.com/hades-tall.jpg"));
        assert_eq!(g.third_party_launcher, None);
    }

    #[test]
    fn dlc_is_skipped() {
        let a = assets().into_iter().find(|a| a.app_name == "HadesDLC").unwrap();
        assert!(to_owned_game(&a, &catalog("cat-hades-dlc")).is_none());
    }

    #[test]
    fn mods_are_skipped() {
        let a = assets().into_iter().find(|a| a.app_name == "SomeMod").unwrap();
        assert!(to_owned_game(&a, &catalog("cat-mod")).is_none());
    }

    #[test]
    fn ubisoft_title_is_flagged() {
        let a = assets().into_iter().find(|a| a.app_name == "AC_Valhalla").unwrap();
        let g = to_owned_game(&a, &catalog("cat-acv")).unwrap();
        assert_eq!(g.third_party_launcher.as_deref(), Some("Ubisoft Connect"));
    }

    #[test]
    fn ea_title_is_flagged_and_falls_back_to_thumbnail_art() {
        let a = assets().into_iter().find(|a| a.app_name == "EA_Game").unwrap();
        let g = to_owned_game(&a, &catalog("cat-ea")).unwrap();
        assert_eq!(g.third_party_launcher.as_deref(), Some("EA app"));
        assert_eq!(g.art_url.as_deref(), Some("https://cdn1.epicgames.com/ea-thumb.jpg"));
    }

    #[test]
    fn unreal_engine_assets_are_filtered_out() {
        let kept: Vec<_> = game_assets(assets()).into_iter().map(|a| a.app_name).collect();
        assert!(!kept.contains(&"UE_5.4".to_string()));
        assert!(kept.contains(&"Fortnite_Hades".to_string()));
    }
}
