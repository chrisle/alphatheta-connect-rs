//! The Hue bridge: the room or zone the booth's gear is plugged into,
//! switched as one group over the bridge's v1 API (plain HTTP, no certificate
//! dance).
//!
//! The application key comes from `hue pair`, which asks the bridge for one
//! while its link button is pressed, and is kept in a config file.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::RemoteError;
use crate::Result;

/// Where the bridge is and the application key it issued us.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HueConfig {
    pub bridge: String,
    #[serde(rename = "appKey")]
    pub app_key: String,
}

/// One group as the bridge lists it: a room or a zone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HueGroup {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub group_type: String,
    pub lights: Vec<String>,
    /// Every light in the group is on.
    #[serde(rename = "allOn")]
    pub all_on: bool,
    /// At least one light in the group is on.
    #[serde(rename = "anyOn")]
    pub any_on: bool,
}

const REQUEST_TIMEOUT: Duration = Duration::from_millis(10_000);

fn hue_error(msg: impl Into<String>) -> crate::Error {
    RemoteError::Hue(msg.into()).into()
}

/// Where `hue pair` keeps the bridge's address and key:
/// `$XDG_CONFIG_HOME/alphatheta-remote/hue.json`, or under `~/.config`.
pub fn hue_config_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| ".".into())).join(".config"));
    base.join("alphatheta-remote").join("hue.json")
}

/// The environment first (`HUE_BRIDGE`, `HUE_APP_KEY`), then the file `hue
/// pair` wrote; `None` when neither is there.
pub async fn load_hue_config() -> Result<Option<HueConfig>> {
    if let (Ok(bridge), Ok(app_key)) = (std::env::var("HUE_BRIDGE"), std::env::var("HUE_APP_KEY")) {
        if !bridge.is_empty() && !app_key.is_empty() {
            return Ok(Some(HueConfig { bridge, app_key }));
        }
    }
    let path = hue_config_path();
    let text = match tokio::fs::read_to_string(&path).await {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let parsed: Value = serde_json::from_str(&text).map_err(|e| hue_error(format!("{}: {e}", path.display())))?;
    match (parsed.get("bridge").and_then(Value::as_str), parsed.get("appKey").and_then(Value::as_str)) {
        (Some(bridge), Some(app_key)) => Ok(Some(HueConfig { bridge: bridge.into(), app_key: app_key.into() })),
        _ => Err(hue_error(format!("{}: expected {{bridge, appKey}}", path.display()))),
    }
}

/// Write the config where [`load_hue_config`] finds it, readable by the
/// owner only, and return its path.
pub async fn save_hue_config(config: &HueConfig) -> Result<PathBuf> {
    let file = hue_config_path();
    if let Some(dir) = file.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let text = format!("{}\n", serde_json::to_string_pretty(config).map_err(|e| hue_error(e.to_string()))?);
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut f = options.open(&file).await?;
    tokio::io::AsyncWriteExt::write_all(&mut f, text.as_bytes()).await?;
    Ok(file)
}

/// One HTTP request to the bridge (or the discovery service), answered with
/// JSON. Runs on the blocking pool.
async fn request(method: &'static str, url: String, body: Option<String>) -> Result<Value> {
    tokio::task::spawn_blocking(move || {
        let agent: ureq::Agent =
            ureq::Agent::config_builder().timeout_global(Some(REQUEST_TIMEOUT)).http_status_as_error(false).build().into();
        let response = match (method, body) {
            ("PUT", Some(body)) => agent.put(&url).send(body),
            ("POST", Some(body)) => agent.post(&url).send(body),
            _ => agent.get(&url).call(),
        };
        let mut response = response.map_err(|e| hue_error(format!("hue bridge: {e}")))?;
        let status = response.status();
        let text = response.body_mut().read_to_string().map_err(|e| hue_error(format!("hue bridge: {e}")))?;
        if !status.is_success() {
            return Err(hue_error(format!("hue bridge: HTTP {} {text}", status.as_u16())));
        }
        serde_json::from_str(&text).map_err(|e| hue_error(format!("hue bridge: {e}")))
    })
    .await
    .map_err(|e| hue_error(format!("hue bridge: {e}")))?
}

/// A v1 reply is a list of `{success: …}` / `{error: …}` items; any error
/// item fails the call.
fn bridge_errors(reply: &Value) -> Result<()> {
    let Some(items) = reply.as_array() else {
        return Ok(());
    };
    let errors: Vec<&str> = items.iter().filter_map(|item| item.get("error")?.get("description")?.as_str()).collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(hue_error(format!("hue bridge answered: {}", errors.join("; "))))
    }
}

/// A paired Hue bridge.
#[derive(Debug, Clone)]
pub struct Hue {
    config: HueConfig,
}

impl Hue {
    pub fn new(config: HueConfig) -> Self {
        Self { config }
    }

    /// The bridge's address.
    pub fn bridge(&self) -> &str {
        &self.config.bridge
    }

    fn url(&self, tail: &str) -> String {
        format!("http://{}/api/{}/{tail}", self.config.bridge, self.config.app_key)
    }

    /// Every room and zone on the bridge, by name.
    pub async fn groups(&self) -> Result<Vec<HueGroup>> {
        let raw = request("GET", self.url("groups"), None).await?;
        bridge_errors(&raw)?;
        Ok(parse_groups(&raw))
    }

    /// The group called `name`, matched without regard to case.
    pub async fn group_named(&self, name: &str) -> Result<HueGroup> {
        let groups = self.groups().await?;
        find_group(groups, name)
    }

    /// Switch every light (and plug) in the group.
    pub async fn set_group_on(&self, group_id: &str, on: bool) -> Result<()> {
        let reply =
            request("PUT", self.url(&format!("groups/{group_id}/action")), Some(serde_json::json!({ "on": on }).to_string()))
                .await?;
        bridge_errors(&reply)
    }
}

fn parse_groups(raw: &Value) -> Vec<HueGroup> {
    let mut groups: Vec<HueGroup> = raw
        .as_object()
        .map(|o| {
            o.iter()
                .map(|(id, g)| {
                    let text = |k: &str| g.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
                    let state = |k: &str| g.get("state").and_then(|s| s.get(k)).and_then(Value::as_bool).unwrap_or(false);
                    HueGroup {
                        id: id.clone(),
                        name: text("name"),
                        group_type: text("type"),
                        lights: g
                            .get("lights")
                            .and_then(Value::as_array)
                            .map(|l| l.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                            .unwrap_or_default(),
                        all_on: state("all_on"),
                        any_on: state("any_on"),
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    // `localeCompare`, near enough: case-insensitive first.
    groups.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.name.cmp(&b.name)));
    groups
}

fn find_group(groups: Vec<HueGroup>, name: &str) -> Result<HueGroup> {
    let wanted = name.trim().to_lowercase();
    if let Some(group) = groups.iter().find(|g| g.name.trim().to_lowercase() == wanted) {
        return Ok(group.clone());
    }
    let have: Vec<String> = groups.iter().map(|g| serde_json::to_string(&g.name).unwrap_or_default()).collect();
    Err(RemoteError::HueNoGroup { name: name.to_string(), have: have.join(", ") }.into())
}

/// Ask the bridge for an application key. The bridge only issues one in the
/// thirty seconds after its link button is pressed, so this asks once a
/// second until it does or `wait` runs out (upstream's default is a minute).
pub async fn pair_hue(bridge: &str, wait: Duration) -> Result<HueConfig> {
    let deadline = Instant::now() + wait;
    // The bridge takes `<application>#<device>` with the device name at most
    // 19 characters, so the host's name is cut at its first dot and there.
    let hostname = gethostname::gethostname().to_string_lossy().into_owned();
    let host: String = hostname.split('.').next().unwrap_or_default().chars().take(19).collect();
    let body = serde_json::json!({ "devicetype": format!("alphatheta-remote#{host}") }).to_string();
    loop {
        let reply = request("POST", format!("http://{bridge}/api"), Some(body.clone())).await?;
        let first = reply.get(0);
        if let Some(key) = first.and_then(|f| f.get("success")?.get("username")?.as_str()) {
            return Ok(HueConfig { bridge: bridge.to_string(), app_key: key.to_string() });
        }
        let link_button_not_pressed = first.and_then(|f| f.get("error")?.get("type")?.as_i64()) == Some(101);
        if !link_button_not_pressed {
            bridge_errors(&reply)?;
        }
        if Instant::now() >= deadline {
            return Err(hue_error("hue bridge: link button was not pressed in time"));
        }
        tokio::time::sleep(Duration::from_millis(1000)).await;
    }
}

/// Where the bridge is: `HUE_BRIDGE`, else Signify's discovery service,
/// which lists the bridges that have phoned home from this public address.
pub async fn discover_hue_bridge() -> Result<String> {
    if let Ok(bridge) = std::env::var("HUE_BRIDGE") {
        if !bridge.is_empty() {
            return Ok(bridge);
        }
    }
    let found = request("GET", "https://discovery.meethue.com".into(), None).await?;
    found
        .get(0)
        .and_then(|b| b.get("internalipaddress"))
        .and_then(Value::as_str)
        .map(String::from)
        .ok_or_else(|| hue_error("no Hue bridge found; set HUE_BRIDGE to its address"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lists_groups_by_name_with_their_state() {
        let raw = json!({
            "2": {"name": "kitchen", "type": "Room", "lights": ["3"], "state": {"all_on": false, "any_on": true}},
            "1": {"name": "DJ Booth", "type": "Zone", "lights": ["1", "2"], "state": {"all_on": true, "any_on": true}},
            "3": {"name": "Attic", "type": "Room"},
        });
        let groups = parse_groups(&raw);
        let names: Vec<&str> = groups.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["Attic", "DJ Booth", "kitchen"]);
        assert_eq!(groups[1].id, "1");
        assert_eq!(groups[1].lights, ["1", "2"]);
        assert!(groups[1].all_on && groups[1].any_on);
        assert!(!groups[0].any_on && groups[0].lights.is_empty());

        assert_eq!(find_group(groups.clone(), " dj booth ").unwrap().id, "1");
        let err = find_group(groups, "Patio").unwrap_err();
        assert_eq!(err.to_string(), r#"no Hue group named "Patio"; the bridge has: "Attic", "DJ Booth", "kitchen""#);
    }

    #[test]
    fn any_error_item_fails_the_call() {
        assert!(bridge_errors(&json!([{"success": {"/groups/1/action/on": true}}])).is_ok());
        assert!(bridge_errors(&json!({"1": {}})).is_ok());
        let err = bridge_errors(&json!([{"error": {"type": 3, "description": "resource not available"}}])).unwrap_err();
        assert_eq!(err.to_string(), "hue bridge answered: resource not available");
    }
}
