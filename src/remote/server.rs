//! The REST API over a [`Remote`]. JSON in and out; every error is
//! `{"error": "…"}` with a status that says whose fault it was.
//!
//! ```text
//! GET  /                       who we are, every device heard, the booth's power
//! GET  /players                the players with their last status
//! GET  /players/{n}/media      what is in the player's USB and SD slots
//! POST /players/{n}/play
//! POST /players/{n}/pause
//! POST /players/{n}/cue
//! POST /players/{n}/ff         {"hold_ms": 500}   hold fast-forward, then release
//! POST /players/{n}/rew        {"hold_ms": 500}
//! POST /players/{n}/skip       {"direction": "forward" | "backward"}
//! POST /players/{n}/op         {"op": 26, "press": true}   one raw transport packet
//! POST /players/{n}/load       {"track_id": 1, "source": {"device": 2, "slot": "usb"}}
//! GET  /booth                  the Hue group and whether it is on
//! PUT  /booth                  {"on": true}
//! POST /booth/on
//! POST /booth/off
//! GET  /hue/groups             every room and zone the bridge has
//! ```

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use tokio::net::TcpListener;

use super::hue::Hue;
use super::{Player, Remote, RemoteError};
use crate::control::LoadSource;
use crate::logger::SharedLogger;
use crate::status::types::State;
use crate::types::{Device, MediaSlot, MediaSlotInfo};
use crate::{Error, Result};

/// What the server needs.
#[derive(Clone)]
pub struct ServerOptions {
    pub remote: Remote,
    pub hue: Option<Hue>,
    /// The Hue room or zone the booth's gear is plugged into.
    pub booth_group: String,
    pub logger: Option<SharedLogger>,
}

const MAX_HOLD_MS: f64 = 30_000.0;
const DEFAULT_HOLD_MS: u64 = 500;

/// A failure with the HTTP status that says whose fault it was.
struct HttpError {
    status: u16,
    message: String,
}

fn http(status: u16, message: impl Into<String>) -> HttpError {
    HttpError { status, message: message.into() }
}

impl From<Error> for HttpError {
    fn from(e: Error) -> Self {
        let status = match &e {
            Error::Remote(RemoteError::NoPlayer(_) | RemoteError::HueNoGroup { .. }) => 404,
            Error::Remote(RemoteError::CueUnknown | RemoteError::HueUnconfigured) => 501,
            _ => 502,
        };
        // Upstream's errors carry their bare message; so do ours.
        let message = match e {
            Error::State(m) | Error::Other(m) => m,
            other => other.to_string(),
        };
        http(status, message)
    }
}

type Routed = std::result::Result<Value, HttpError>;

fn slot_named(name: &str) -> Option<MediaSlot> {
    match name {
        "rekordbox" | "rb" => Some(MediaSlot::Rb),
        "usb" => Some(MediaSlot::Usb),
        "sd" => Some(MediaSlot::Sd),
        _ => None,
    }
}

fn integer(value: Option<&Value>, name: &str, min: f64, max: f64) -> std::result::Result<f64, HttpError> {
    match value.and_then(Value::as_f64) {
        Some(v) if v.fract() == 0.0 && v >= min && v <= max => Ok(v),
        _ => Err(http(400, format!("{name} must be an integer in {min}..{max}"))),
    }
}

fn hold(body: &Value) -> std::result::Result<Duration, HttpError> {
    match body.get("hold_ms") {
        None => Ok(Duration::from_millis(DEFAULT_HOLD_MS)),
        Some(v) => Ok(Duration::from_millis(integer(Some(v), "hold_ms", 0.0, MAX_HOLD_MS)? as u64)),
    }
}

fn read_json(body: &[u8]) -> Routed {
    let text = String::from_utf8_lossy(body);
    let text = text.trim();
    if text.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(text).map_err(|e| http(400, format!("body is not JSON: {e}")))
}

/// JavaScript's `parseInt(s, 10)`: the leading decimal digits.
fn parse_int(s: &str) -> Option<i64> {
    let s = s.trim_start();
    let (sign, digits) = match s.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, s.strip_prefix('+').unwrap_or(s)),
    };
    let end = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
    digits[..end].parse::<i64>().ok().map(|n| sign * n)
}

/// A player's status as upstream serializes `CDJStatus.State`.
pub fn state_json(s: &State) -> Value {
    json!({
        "deviceId": s.device_id,
        "trackId": s.track_id,
        "trackDeviceId": s.track_device_id,
        "trackSlot": s.track_slot.as_u8(),
        "trackType": s.track_type.as_u8(),
        "playState": s.play_state.as_u8(),
        "isOnAir": s.is_on_air,
        "isSync": s.is_sync,
        "isBpmSync": s.is_bpm_sync,
        "isMaster": s.is_master,
        "isEmergencyMode": s.is_emergency_mode,
        "trackBPM": s.track_bpm,
        "effectivePitch": s.effective_pitch,
        "sliderPitch": s.slider_pitch,
        "beatInMeasure": s.beat_in_measure,
        "beatsUntilCue": s.beats_until_cue,
        "beat": s.beat,
        "deviceType": s.device_type,
        "packetNum": s.packet_num,
    })
}

fn player_json(p: &Player) -> Value {
    let mut v = json!({ "number": p.number, "name": p.name, "ip": p.ip.to_string() });
    if let Some(status) = &p.status {
        v["status"] = state_json(status);
    }
    v
}

/// A media slot as upstream serializes `MediaSlotInfo`. The byte counts are
/// plain numbers (upstream's are `bigint`s, which `JSON.stringify` refuses).
pub fn media_slot_json(m: &MediaSlotInfo) -> Value {
    json!({
        "deviceId": m.device_id,
        "slot": m.slot.as_u8(),
        "name": m.name,
        "color": m.color.as_u8(),
        "createdDate": m.created_date.map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
        "freeBytes": m.free_bytes,
        "totalBytes": m.total_bytes,
        "tracksType": m.tracks_type.as_u8(),
        "trackCount": m.track_count,
        "playlistCount": m.playlist_count,
        "hasSettings": m.has_settings,
    })
}

fn device_json(d: &Device) -> Value {
    json!({ "number": d.id, "name": d.name, "type": d.device_type.as_u8(), "ip": d.ip.to_string() })
}

/// The REST API. [`serve`](Self::serve) it on a listener, or call
/// [`route`](Self::route) directly.
#[derive(Clone)]
pub struct RemoteServer {
    options: Arc<ServerOptions>,
}

/// Build the REST API over a remote.
pub fn create_server(options: ServerOptions) -> RemoteServer {
    RemoteServer { options: Arc::new(options) }
}

impl RemoteServer {
    fn need_hue(&self) -> std::result::Result<&Hue, HttpError> {
        self.options.hue.as_ref().ok_or_else(|| Error::from(RemoteError::HueUnconfigured).into())
    }

    async fn booth_state(&self) -> Routed {
        let group = self.need_hue()?.group_named(&self.options.booth_group).await?;
        Ok(json!({
            "group": group.name,
            "id": group.id,
            "type": group.group_type,
            "on": group.any_on,
            "all_on": group.all_on,
            "lights": group.lights,
        }))
    }

    async fn set_booth(&self, on: bool) -> Routed {
        let bridge = self.need_hue()?;
        let group = bridge.group_named(&self.options.booth_group).await?;
        bridge.set_group_on(&group.id, on).await?;
        if let Some(logger) = &self.options.logger {
            logger.info(&format!("booth \"{}\" switched {}", group.name, if on { "on" } else { "off" }));
        }
        Ok(json!({ "group": group.name, "on": on }))
    }

    fn players(&self) -> Routed {
        Ok(Value::Array(self.options.remote.players()?.iter().map(player_json).collect()))
    }

    async fn route_inner(&self, method: &str, path: &str, body: &[u8]) -> Routed {
        let remote = &self.options.remote;
        let ok = || json!({ "ok": true });
        let no_route = || http(404, format!("no route {method} {path}"));
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();

        if parts.is_empty() && method == "GET" {
            let booth = match self.booth_state().await {
                Ok(b) => b,
                Err(e) => json!({ "group": self.options.booth_group, "error": e.message }),
            };
            return Ok(json!({
                "stagehand": remote.me().map(|me| json!({ "name": me.name, "number": me.id, "ip": me.ip.to_string() })),
                "devices": remote.devices().iter().map(device_json).collect::<Vec<_>>(),
                "players": self.players()?,
                "booth": booth,
            }));
        }

        if parts.first() == Some(&"players") {
            if parts.len() == 1 && method == "GET" {
                return self.players();
            }
            let n = parts.get(1).and_then(|p| parse_int(p)).ok_or_else(no_route)?;
            if parts.len() != 3 {
                return Err(no_route());
            }
            // A number no device can have is a player that is not there.
            let n = u8::try_from(n).map_err(|_| Error::from(RemoteError::NoPlayer(0)))?;
            let action = parts[2];
            if method == "GET" && action == "media" {
                let slots = remote.media(n).await?;
                return Ok(Value::Array(slots.iter().map(media_slot_json).collect()));
            }
            if method != "POST" {
                return Err(http(405, format!("{method} not allowed on {path}")));
            }
            match action {
                "play" => remote.play(n).await?,
                "pause" => remote.pause(n).await?,
                "cue" => remote.cue(n).await?,
                "ff" => remote.fast_forward(n, hold(&read_json(body)?)?).await?,
                "rew" => remote.rewind(n, hold(&read_json(body)?)?).await?,
                "skip" => match read_json(body)?.get("direction").and_then(Value::as_str) {
                    Some("forward") => remote.skip_forward(n).await?,
                    Some("backward") => remote.skip_backward(n).await?,
                    _ => return Err(http(400, "direction must be \"forward\" or \"backward\"")),
                },
                "op" => {
                    let b = read_json(body)?;
                    let op = integer(b.get("op"), "op", 0.0, 255.0)? as u16;
                    remote.transport(n, op, b.get("press") != Some(&Value::Bool(false))).await?;
                }
                "load" => {
                    let b = read_json(body)?;
                    let track_id = integer(b.get("track_id"), "track_id", 1.0, f64::from(u32::MAX))? as u32;
                    let source = b.get("source").cloned().unwrap_or_else(|| json!({}));
                    let device = integer(source.get("device"), "source.device", 1.0, 255.0)? as u8;
                    let slot_name = match source.get("slot") {
                        None | Some(Value::Null) => "rekordbox".to_string(),
                        Some(Value::String(s)) => s.to_lowercase(),
                        Some(other) => other.to_string().to_lowercase(),
                    };
                    let slot = slot_named(&slot_name)
                        .ok_or_else(|| http(400, "source.slot must be \"rekordbox\", \"usb\" or \"sd\""))?;
                    remote.load_track(n, track_id, LoadSource { device_id: device, slot, track_type: None }).await?;
                }
                _ => return Err(no_route()),
            }
            return Ok(ok());
        }

        if parts.first() == Some(&"booth") {
            if parts.len() == 1 {
                if method == "GET" {
                    return self.booth_state().await;
                }
                if method == "PUT" {
                    let Some(on) = read_json(body)?.get("on").and_then(Value::as_bool) else {
                        return Err(http(400, "on must be true or false"));
                    };
                    return self.set_booth(on).await;
                }
            }
            if parts.len() == 2 && method == "POST" {
                match parts[1] {
                    "on" => return self.set_booth(true).await,
                    "off" => return self.set_booth(false).await,
                    _ => {}
                }
            }
        }

        if parts == ["hue", "groups"] && method == "GET" {
            let groups = self.need_hue()?.groups().await?;
            return serde_json::to_value(groups).map_err(|e| http(502, e.to_string()));
        }

        Err(no_route())
    }

    /// Answer one request: the status and the JSON to send back.
    pub async fn route(&self, method: &str, path: &str, body: &[u8]) -> (u16, Value) {
        match self.route_inner(method, path, body).await {
            Ok(v) => (200, v),
            Err(e) => {
                if e.status >= 500 {
                    if let Some(logger) = &self.options.logger {
                        logger.warn(&format!("{method} {path}: {}", e.message));
                    }
                }
                (e.status, json!({ "error": e.message }))
            }
        }
    }

    async fn handle(&self, req: Request<Incoming>) -> Response<Full<Bytes>> {
        let method = req.method().as_str().to_string();
        let path = req.uri().path().to_string();
        let body = req.into_body().collect().await.map(|b| b.to_bytes()).unwrap_or_default();
        let (status, payload) = self.route(&method, &path, &body).await;
        let mut response = Response::new(Full::new(Bytes::from(format!("{payload}\n"))));
        *response.status_mut() = hyper::StatusCode::from_u16(status).unwrap_or(hyper::StatusCode::BAD_GATEWAY);
        response.headers_mut().insert(hyper::header::CONTENT_TYPE, hyper::header::HeaderValue::from_static("application/json"));
        response
    }

    /// Serve the API on `listener` until the task is dropped.
    pub async fn serve(self, listener: TcpListener) -> Result<()> {
        loop {
            let (stream, _) = listener.accept().await?;
            let server = self.clone();
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |req| {
                    let server = server.clone();
                    async move { Ok::<_, Infallible>(server.handle(req).await) }
                });
                let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), service).await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::tests::{announce_player, report, test_remote, wait_for};
    use crate::status::types::PlayState;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn server(cue_op: Option<u16>) -> RemoteServer {
        create_server(ServerOptions {
            remote: test_remote(cue_op).await,
            hue: None,
            booth_group: "DJ Booth".into(),
            logger: None,
        })
    }

    #[tokio::test]
    async fn describes_the_link_and_the_players() {
        let s = server(None).await;
        let remote = s.options.remote.clone();
        announce_player(&remote);
        report(&remote, PlayState::Cued);
        wait_for(|| remote.players().unwrap().first().is_some_and(|p| p.status.is_some())).await;

        let (status, root) = s.route("GET", "/", b"").await;
        assert_eq!(status, 200);
        assert_eq!(root["stagehand"]["number"], 0x3a);
        assert_eq!(root["devices"][0]["number"], 2);
        assert_eq!(root["devices"][0]["ip"], "192.0.2.35");
        assert_eq!(root["booth"]["group"], "DJ Booth");
        assert!(root["booth"]["error"].as_str().unwrap().starts_with("Hue is not configured"));

        let (status, players) = s.route("GET", "/players", b"").await;
        assert_eq!(status, 200);
        assert_eq!(players[0]["number"], 2);
        assert_eq!(players[0]["status"]["playState"], PlayState::Cued.as_u8());
        assert_eq!(players[0]["status"]["deviceId"], 2);
        remote.leave().await.unwrap();
    }

    #[tokio::test]
    async fn says_whose_fault_a_failure_was() {
        let s = server(None).await;
        announce_player(&s.options.remote);
        let cases: &[(&str, &str, &[u8], u16)] = &[
            ("GET", "/nowhere", b"", 404),
            ("POST", "/players/abc/play", b"", 404),
            ("POST", "/players/2", b"", 404),
            ("POST", "/players/5/play", b"", 404),
            ("GET", "/players/2/play", b"", 405),
            ("POST", "/players/2/jump", b"", 404),
            ("POST", "/players/2/cue", b"", 501),
            ("POST", "/players/2/play", b"", 502),
            ("POST", "/players/2/ff", b"{not json", 400),
            ("POST", "/players/2/ff", br#"{"hold_ms": 30001}"#, 400),
            ("POST", "/players/2/skip", br#"{"direction": "up"}"#, 400),
            ("POST", "/players/2/op", br#"{"op": 256}"#, 400),
            ("POST", "/players/2/load", br#"{"track_id": 0, "source": {"device": 2}}"#, 400),
            ("POST", "/players/2/load", br#"{"track_id": 1, "source": {}}"#, 400),
            ("POST", "/players/2/load", br#"{"track_id": 1, "source": {"device": 2, "slot": "cd"}}"#, 400),
            ("GET", "/booth", b"", 501),
            ("PUT", "/booth", br#"{"on": "yes"}"#, 400),
            ("POST", "/booth/on", b"", 501),
            ("GET", "/hue/groups", b"", 501),
        ];
        for (method, path, body, want) in cases {
            let (status, payload) = s.route(method, path, body).await;
            assert_eq!(status, *want, "{method} {path}: {payload}");
            assert!(payload["error"].is_string(), "{method} {path}: {payload}");
        }
        let (_, payload) = s.route("POST", "/players/2/play", b"").await;
        assert!(payload["error"].as_str().unwrap().starts_with("no status heard from player 2"));
        let (_, payload) = s.route("POST", "/players/5/play", b"").await;
        assert_eq!(payload["error"], "no player 5 on the link");
        s.options.remote.leave().await.unwrap();
    }

    #[tokio::test]
    async fn serves_json_over_http() {
        let s = server(None).await;
        let remote = s.options.remote.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(s.serve(listener));

        let mut conn = tokio::net::TcpStream::connect(addr).await.unwrap();
        conn.write_all(b"GET /players?x=1 HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n").await.unwrap();
        let mut response = String::new();
        conn.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert!(response.contains("content-type: application/json"), "{response}");
        assert!(response.ends_with("[]\n"), "{response}");

        task.abort();
        remote.leave().await.unwrap();
    }

    #[test]
    fn reads_numbers_the_way_parse_int_does() {
        assert_eq!(parse_int("3"), Some(3));
        assert_eq!(parse_int("3abc"), Some(3));
        assert_eq!(parse_int("abc"), None);
        assert_eq!(parse_int("-1"), Some(-1));
    }
}
