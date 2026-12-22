//! `content-system.gog.com/products/<id>/os/windows/builds`: which build to install.

use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildRef {
    pub build_id: String,
    pub generation: u32,
    /// Candidate URLs of the build manifest (zlib JSON), best first, fallback-only endpoints last.
    pub links: Vec<String>,
    pub version: String,
}

/// Manifest URLs of a build item: `urls[]` (non-fallback first, highest `priority` first), then
/// the legacy single `link` if it isn't already listed.
fn manifest_links(item: &Value) -> Vec<String> {
    let mut urls: Vec<(bool, i64, String)> = item
        .get("urls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|u| {
            let url = u.get("url").and_then(Value::as_str).filter(|s| !s.is_empty())?;
            let fallback = u.get("fallback_only").and_then(Value::as_bool).unwrap_or(false);
            Some((fallback, u.get("priority").and_then(Value::as_i64).unwrap_or(0), url.to_string()))
        })
        .collect();
    urls.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    let mut out: Vec<String> = urls.into_iter().map(|(_, _, u)| u).collect();
    if let Some(l) = item.get("link").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        if !out.iter().any(|u| u == l) {
            out.push(l.to_string());
        }
    }
    out
}

/// A JSON string or number as text (GOG sends ids both ways).
pub(crate) fn text(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// An item's `generation`, or `asked` if it doesn't say.
fn generation_of(item: &Value, asked: u32) -> u32 {
    item.get("generation").and_then(Value::as_u64).map(|g| g as u32).unwrap_or(asked)
}

/// The public build of `generation`: the first item with no `branch` of that generation (an item
/// that doesn't say counts as the generation asked for).
pub fn pick_build(json: &Value, generation: u32) -> Option<BuildRef> {
    let item = json
        .get("items")?
        .as_array()?
        .iter()
        .find(|i| i.get("branch").is_none_or(Value::is_null) && generation_of(i, generation) == generation)?;
    let links = manifest_links(item);
    if links.is_empty() {
        return None;
    }
    Some(BuildRef {
        build_id: text(item.get("build_id")).filter(|s| !s.is_empty())?,
        generation,
        links,
        version: item.get("version_name").and_then(Value::as_str).unwrap_or("").to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn urls(a: &str, b: &str) -> Value {
        json!([
            {"endpoint_name": "fastly", "url": a, "url_format": a, "parameters": {}, "priority": 10, "max_fails": 100, "supports_generation": [1, 2], "fallback_only": false},
            {"endpoint_name": "gcore", "url": b, "url_format": b, "parameters": {}, "priority": 1, "max_fails": 100, "supports_generation": [2], "fallback_only": true}
        ])
    }

    #[test]
    fn real_response_shape_uses_urls() {
        let v = json!({"count": 1, "has_private_branches": false, "total_count": 3, "items": [
            {"build_id": "54403068001930241", "product_id": "1207660064", "os": "windows", "branch": null,
             "version_name": "1.0(A)", "tags": ["csb_10_6_1_w_147"], "public": true, "generation": 2,
             "urls": urls("https://f/meta/72/9c/729c", "https://g/meta/72/9c/729c")},
            {"build_id": "8001", "branch": null, "generation": 1, "link": "https://x/old"}
        ]});
        assert_eq!(
            pick_build(&v, 2),
            Some(BuildRef {
                build_id: "54403068001930241".into(),
                generation: 2,
                links: vec!["https://f/meta/72/9c/729c".into(), "https://g/meta/72/9c/729c".into()],
                version: "1.0(A)".into()
            })
        );
    }

    #[test]
    fn urls_are_ordered_by_fallback_then_priority() {
        let v = json!({"items": [{"build_id": "b", "urls": [
            {"url": "https://fb-hi", "priority": 99, "fallback_only": true},
            {"url": "https://lo", "priority": 1, "fallback_only": false},
            {"url": "https://hi", "priority": 5},
            {"url": ""}
        ]}]});
        assert_eq!(pick_build(&v, 2).unwrap().links, vec!["https://hi", "https://lo", "https://fb-hi"]);
    }

    #[test]
    fn legacy_link_still_works() {
        let v = json!({"items": [
            {"build_id": "b-beta", "branch": "beta", "generation": 2, "link": "https://x/beta", "version_name": "2.0b"},
            {"build_id": "b-2", "branch": null, "generation": 2, "link": "https://x/2", "version_name": "1.2"},
            {"build_id": "b-1", "generation": 2, "link": "https://x/1", "version_name": "1.1"}
        ]});
        assert_eq!(
            pick_build(&v, 2),
            Some(BuildRef { build_id: "b-2".into(), generation: 2, links: vec!["https://x/2".into()], version: "1.2".into() })
        );
    }

    #[test]
    fn generation_comes_from_the_item_and_ids_may_be_numbers() {
        let v = json!({"items": [{"build_id": 123456, "generation": 1, "urls": urls("https://x/l", "https://y/l"), "version_name": null}]});
        let b = pick_build(&v, 1).unwrap();
        assert_eq!((b.build_id.as_str(), b.generation, b.version.as_str()), ("123456", 1, ""));
    }

    #[test]
    fn only_builds_of_the_asked_generation_count() {
        // GOG's real generation 1 item, as answered to `generation=2` for an old game.
        let old = json!({"items": [
            {"build_id": "8001", "legacy_build_id": "777", "generation": 1, "branch": null, "version_name": "",
             "urls": urls("https://x/repository.json", "https://y/repository.json")}
        ]});
        assert_eq!(pick_build(&old, 2), None, "a generation 1 build isn't a generation 2 build");
        let b = pick_build(&old, 1).unwrap();
        assert_eq!((b.build_id.as_str(), b.generation), ("8001", 1));
        assert_eq!(b.links[0], "https://x/repository.json");
        // The first public build of the asked generation, past builds of the other.
        let mixed = json!({"items": [
            {"build_id": "g1", "generation": 1, "urls": urls("https://x/1", "https://y/1")},
            {"build_id": "g2", "generation": 2, "urls": urls("https://x/2", "https://y/2")}
        ]});
        assert_eq!(pick_build(&mixed, 2).unwrap().build_id, "g2");
        assert_eq!(pick_build(&mixed, 1).unwrap().build_id, "g1");
        // An item that doesn't say is taken to be of the generation asked for.
        let unsaid = json!({"items": [{"build_id": "b", "urls": urls("https://x", "https://y")}]});
        assert_eq!(pick_build(&unsaid, 1).unwrap().generation, 1);
        assert_eq!(pick_build(&unsaid, 2).unwrap().generation, 2);
    }

    #[test]
    fn no_public_build_is_none() {
        assert_eq!(pick_build(&json!({"items": [{"build_id": "x", "branch": "beta", "generation": 2, "link": "l"}]}), 2), None);
        assert_eq!(pick_build(&json!({"items": [{"build_id": "x", "generation": 2}]}), 2), None);
        assert_eq!(pick_build(&json!({"items": []}), 2), None);
        assert_eq!(pick_build(&json!({}), 2), None);
    }
}