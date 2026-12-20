//! Remote control of CDJs on the network.

pub mod load;
pub mod stagehand;

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::constants::{BEAT_PORT, PROLINK_HEADER, STATUS_PORT};
use crate::devices::DeviceManager;
use crate::mixstatus::utils::is_playing;
use crate::status::types::{PlayState, State};
use crate::status::StatusEmitter;
use crate::types::{device_snapshot, Device, DeviceId, DeviceType, SharedDevice};
use crate::utils::build_name;
use crate::utils::udp::UdpFeed;
use crate::{Error, Result};

pub use load::{make_load_track_packet, LoadSource, LOAD_TRACK_LENGTH};
pub use stagehand::{
    make_stagehand_connect_packet, make_stagehand_pref_write_packet, make_stagehand_transport_packet, OnAirPref,
    StagehandCommand, StagehandKey, StagehandPreferences,
};

/// Allow several status intervals for a toggle to take effect before retrying.
const PLAY_CONFIRMATION: Duration = Duration::from_millis(1000);

/// Generates the packet used to control the playstate of CDJs in active
/// connection mode. `play_state` must be [`PlayState::Cued`] or
/// [`PlayState::Playing`].
pub fn make_playstate_packet(host_device: &Device, device: &Device, play_state: PlayState) -> Result<Vec<u8>> {
    let state_byte = match play_state {
        PlayState::Cued => 0x01,
        PlayState::Playing => 0x00,
        other => return Err(Error::State(format!("cannot set play state {other:?}; only Cued and Playing are supported"))),
    };

    let mut p = Vec::with_capacity(0x2c);
    p.extend_from_slice(&PROLINK_HEADER);
    p.push(0x02);
    p.extend_from_slice(&build_name(host_device));
    p.extend_from_slice(&[0x01, 0x00]);
    p.push(host_device.id);
    p.extend_from_slice(&[0x00, 0x04]);
    // One byte per player slot 0-3; upstream indexes by the device id.
    for i in 0..4u8 {
        p.push(if i == device.id { state_byte } else { 0 });
    }
    Ok(p)
}

/// Where control packets leave from: a socket, or (in tests) a recorder.
#[derive(Clone)]
enum Outlet {
    Feed(Arc<UdpFeed>),
    #[cfg(test)]
    Recorder(Arc<tests::Recorder>),
}

impl Outlet {
    async fn send(&self, data: &[u8], ip: Ipv4Addr, port: u16) -> Result<()> {
        match self {
            Outlet::Feed(feed) => feed.send_to(data, ip, port).await.map(|_| ()),
            #[cfg(test)]
            Outlet::Recorder(r) => r.send(data, ip, port).await,
        }
    }
}

/// The same failure for every caller waiting on one send. `Error` is not
/// `Clone`, so each waiter gets a rebuilt copy of the same kind and message.
fn share_error(e: &Error) -> Error {
    match e {
        Error::Io(io) => Error::Io(std::io::Error::new(io.kind(), io.to_string())),
        Error::State(m) => Error::State(m.clone()),
        Error::Timeout(m) => Error::Timeout(m.clone()),
        other => Error::Other(other.to_string()),
    }
}

type Outcome = Option<std::result::Result<(), Arc<Error>>>;

/// A send that runs on its own task and that any number of callers can wait
/// on, upstream's shared promise. It runs to the end even when every caller
/// stops waiting.
#[derive(Clone)]
struct SharedSend {
    done: watch::Receiver<Outcome>,
}

impl SharedSend {
    fn spawn<F>(work: F) -> Self
    where
        F: std::future::Future<Output = Result<()>> + Send + 'static,
    {
        let (tx, done) = watch::channel(None);
        tokio::spawn(async move {
            let outcome = work.await.map_err(Arc::new);
            let _ = tx.send(Some(outcome));
        });
        Self { done }
    }

    async fn wait(&self) -> Result<()> {
        let mut done = self.done.clone();
        let outcome = done.wait_for(Option::is_some).await.map_err(|_| Error::State("control send was cancelled".into()))?;
        match outcome.as_ref() {
            Some(Ok(())) => Ok(()),
            Some(Err(e)) => Err(share_error(e)),
            None => unreachable!("wait_for returned an unfinished outcome"),
        }
    }
}

struct PendingToggle {
    token: u64,
    playing: bool,
    sent: SharedSend,
    /// `None` while the toggle is still being sent (upstream's `Infinity`).
    expires_at: Option<Instant>,
}

struct PlayerConnection {
    token: u64,
    device: Device,
    ready: SharedSend,
}

#[derive(Default)]
struct ControlState {
    /// The status of every player, as last reported.
    statuses: HashMap<DeviceId, State>,
    pending: HashMap<DeviceId, PendingToggle>,
    connected: HashMap<DeviceId, Arc<PlayerConnection>>,
}

impl ControlState {
    fn on_status(&mut self, device_manager: Option<&DeviceManager>, status: State) {
        let id = status.device_id;
        if device_manager.is_some_and(|dm| dm.device(id).is_none()) {
            return;
        }
        let playing = is_playing(&status);
        self.statuses.insert(id, status);
        if self.pending.get(&id).is_some_and(|p| p.expires_at.is_some() && p.playing == playing) {
            self.pending.remove(&id);
        }
    }

    fn on_disconnected(&mut self, id: DeviceId) {
        self.statuses.remove(&id);
        self.pending.remove(&id);
        self.connected.remove(&id);
    }
}

struct Inner {
    host_device: SharedDevice,
    /// The socket used to send control packets.
    beat: Outlet,
    /// The socket bound to the status port, which the Load Track command must
    /// leave from: a CDJ-3000 ignores it from any other port. Absent when the
    /// control service was built without one.
    status: Option<Outlet>,
    /// A Stagehand has one play/pause key and no other way to start or stop
    /// a player, so `play` and `pause` read the state from here.
    state: Arc<Mutex<ControlState>>,
    /// Follows the status emitter and the device manager's disconnects.
    listener: Mutex<Option<JoinHandle<()>>>,
    next_token: AtomicU64,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(t) = self.listener.get_mut().unwrap_or_else(|e| e.into_inner()).take() {
            t.abort();
        }
    }
}

/// The control service can be used to control the play state of CDJs on the
/// network, and in Stagehand mode to press their keys.
///
/// Cloning yields another handle on the same service.
#[derive(Clone)]
pub struct Control {
    inner: Arc<Inner>,
}

impl Control {
    /// - `beat_feed`: the socket control packets leave from
    /// - `host_device`: the device we announce as
    /// - `status_feed`: the socket bound to the status port, needed by
    ///   [`load_track`](Self::load_track)
    /// - `status_emitter`: the status of every player, needed by
    ///   [`play`](Self::play) and [`pause`](Self::pause)
    /// - `device_manager`: lets the service forget a player that left
    pub fn new(
        beat_feed: Arc<UdpFeed>,
        host_device: SharedDevice,
        status_feed: Option<Arc<UdpFeed>>,
        status_emitter: Option<&StatusEmitter>,
        device_manager: Option<DeviceManager>,
    ) -> Self {
        Self::with_outlets(Outlet::Feed(beat_feed), host_device, status_feed.map(Outlet::Feed), status_emitter, device_manager)
    }

    fn with_outlets(
        beat: Outlet,
        host_device: SharedDevice,
        status: Option<Outlet>,
        status_emitter: Option<&StatusEmitter>,
        device_manager: Option<DeviceManager>,
    ) -> Self {
        let state = Arc::new(Mutex::new(ControlState::default()));

        let mut statuses = status_emitter.map(|e| e.status().subscribe());
        let mut disconnects = device_manager.as_ref().map(|dm| dm.disconnected().subscribe());
        let listener = (statuses.is_some() || disconnects.is_some()).then(|| {
            let state = Arc::clone(&state);
            let dm = device_manager;
            tokio::spawn(async move {
                use tokio::sync::broadcast::error::RecvError;
                loop {
                    // Disconnects first, so a status that raced its player's
                    // departure is checked against the device list after it.
                    tokio::select! {
                        biased;
                        d = async { disconnects.as_mut().expect("guarded").recv().await }, if disconnects.is_some() => match d {
                            Ok(device) => lock(&state).on_disconnected(device.id),
                            Err(RecvError::Lagged(_)) => continue,
                            Err(RecvError::Closed) => disconnects = None,
                        },
                        s = async { statuses.as_mut().expect("guarded").recv().await }, if statuses.is_some() => match s {
                            Ok(status) => lock(&state).on_status(dm.as_ref(), status),
                            Err(RecvError::Lagged(_)) => continue,
                            Err(RecvError::Closed) => statuses = None,
                        },
                        else => break,
                    }
                }
            })
        });

        Self {
            inner: Arc::new(Inner {
                host_device,
                beat,
                status,
                state,
                listener: Mutex::new(listener),
                next_token: AtomicU64::new(1),
            }),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, ControlState> {
        lock(&self.inner.state)
    }

    fn token(&self) -> u64 {
        self.inner.next_token.fetch_add(1, Ordering::Relaxed)
    }

    /// The last status reported by this player since it joined the link.
    pub fn get_status(&self, device: &Device) -> Option<State> {
        self.state().statuses.get(&device.id).cloned()
    }

    /// Take control of a player as a Stagehand, so that it obeys our key
    /// events. Sent once, before the first key to a player, by everything
    /// below that sends keys; call it again if a player has been restarted.
    pub async fn connect(&self, device: &Device) -> Result<()> {
        let connection = {
            let mut state = self.state();
            self.start_connection(&mut state, device)?
        };
        connection.ready.wait().await
    }

    fn start_connection(&self, state: &mut ControlState, device: &Device) -> Result<Arc<PlayerConnection>> {
        let packet = make_stagehand_connect_packet(&device_snapshot(&self.inner.host_device), true)?;
        let token = self.token();
        let ready = {
            let beat = self.inner.beat.clone();
            let shared = Arc::clone(&self.inner.state);
            let (id, ip) = (device.id, device.ip);
            SharedSend::spawn(async move {
                let sent = beat.send(&packet, ip, BEAT_PORT).await;
                if sent.is_err() {
                    let mut state = lock(&shared);
                    if state.connected.get(&id).is_some_and(|c| c.token == token) {
                        state.connected.remove(&id);
                    }
                }
                sent
            })
        };
        let connection = Arc::new(PlayerConnection { token, device: device.clone(), ready });
        state.connected.insert(device.id, Arc::clone(&connection));
        Ok(connection)
    }

    fn connection(&self, device: &Device) -> Result<Arc<PlayerConnection>> {
        let mut state = self.state();
        match state.connected.get(&device.id) {
            Some(existing) if existing.device.ip == device.ip => Ok(Arc::clone(existing)),
            _ => self.start_connection(&mut state, device),
        }
    }

    /// Let go of every player we took control of, and stop following their
    /// status.
    pub async fn disconnect(&self) -> Result<()> {
        if let Some(t) = lock(&self.inner.listener).take() {
            t.abort();
        }
        let players: Vec<Device> = {
            let mut state = self.state();
            state.statuses.clear();
            state.pending.clear();
            state.connected.drain().map(|(_, c)| c.device.clone()).collect()
        };
        if players.is_empty() {
            return Ok(());
        }
        let packet = make_stagehand_connect_packet(&device_snapshot(&self.inner.host_device), false)?;
        let sends = players.iter().map(|d| self.inner.beat.send(&packet, d.ip, BEAT_PORT));
        futures_first_error(sends).await
    }

    /// Send one Stagehand key event (0x07) carrying `key` with the press /
    /// release flag, for keys the named methods do not cover. See
    /// [`StagehandKey`].
    pub async fn transport(&self, device: &Device, key: impl Into<StagehandKey>, press: bool) -> Result<()> {
        let connection = self.connection(device)?;
        connection.ready.wait().await?;
        self.send_key(&connection, key.into(), press).await
    }

    async fn send_key(&self, connection: &PlayerConnection, key: StagehandKey, press: bool) -> Result<()> {
        let device = &connection.device;
        // A late connect callback or key release must not reach a replacement player.
        if self.state().connected.get(&device.id).map(|c| c.token) != Some(connection.token) {
            return Err(Error::State(format!("player {} disconnected during transport", device.id)));
        }
        let p = make_stagehand_transport_packet(&device_snapshot(&self.inner.host_device), key, press)?;
        self.inner.beat.send(&p, device.ip, BEAT_PORT).await
    }

    /// Tell a player to load a track, as rekordbox does when a row is dragged
    /// onto a deck: the Load Track command (0x19) from our status port to the
    /// player's. The player answers 0x1a and the load shows in its next
    /// status.
    ///
    /// `source` names where the track lives: a device number and its slot (a
    /// player's USB or SD, or the rekordbox slot of a library served over the
    /// link).
    pub async fn load_track(&self, device: &Device, track_id: u32, source: LoadSource) -> Result<()> {
        let Some(status) = &self.inner.status else {
            return Err(Error::State("load_track needs the status socket; connect through ProlinkNetwork".into()));
        };
        let p = make_load_track_packet(&device_snapshot(&self.inner.host_device), device, track_id, source);
        status.send(&p, device.ip, STATUS_PORT).await
    }

    /// Start or stop a CDJ on the network. Delegates automatically to
    /// Stagehand-specific transport control if connected in Stagehand mode.
    pub async fn set_play_state(&self, device: &Device, play_state: PlayState) -> Result<()> {
        let host = device_snapshot(&self.inner.host_device);
        if host.device_type == DeviceType::Stagehand {
            return if play_state == PlayState::Playing { self.play(device).await } else { self.pause(device).await };
        }

        let packet = make_playstate_packet(&host, device, play_state)?;
        self.inner.beat.send(&packet, device.ip, BEAT_PORT).await
    }

    /// Press the Stagehand PLAY/PAUSE key once: it starts a stopped player
    /// and stops a playing one.
    pub async fn toggle_play_pause(&self, device: &Device) -> Result<()> {
        self.toggle(device, None).await
    }

    async fn toggle(&self, device: &Device, target: Option<bool>) -> Result<()> {
        let connection = self.connection(device)?;
        connection.ready.wait().await?;
        // A physical key press may have reached the target while we connected.
        if let (Some(status), Some(target)) = (self.get_status(device), target) {
            if is_playing(&status) == target {
                return Ok(());
            }
        }
        self.send_key(&connection, StagehandKey::PlayPause, true).await?;
        self.send_key(&connection, StagehandKey::PlayPause, false).await
    }

    /// Start a player, unless it is playing already: the Stagehand key only
    /// toggles, so this goes by the last status the player reported, and
    /// fails when there has been none.
    pub async fn play(&self, device: &Device) -> Result<()> {
        self.set_playing(device, true).await
    }

    /// Stop a player, unless it is stopped already. Like
    /// [`play`](Self::play) it goes by the last status the player reported,
    /// and fails when there has been none.
    pub async fn pause(&self, device: &Device) -> Result<()> {
        self.set_playing(device, false).await
    }

    async fn set_playing(&self, device: &Device, playing: bool) -> Result<()> {
        let id = device.id;
        let sent = {
            let mut state = self.state();
            let Some(status) = state.statuses.get(&id) else {
                return Err(Error::State(format!(
                    "no status heard from player {id} yet; play and pause need to know whether it is playing"
                )));
            };
            let now = Instant::now();
            let pending = state.pending.get(&id).filter(|p| p.expires_at.is_none_or(|t| now < t));
            if let Some(pending) = pending {
                if pending.playing != playing {
                    return Err(Error::State(format!("player {id} has not confirmed the previous toggle yet")));
                }
                pending.sent.clone()
            } else {
                if is_playing(status) == playing {
                    return Ok(());
                }

                // Reserve the toggle before yielding, including while the
                // connect is in flight.
                let token = self.token();
                let control = self.clone();
                let device = device.clone();
                let sent = SharedSend::spawn(async move {
                    let result = control.toggle(&device, Some(playing)).await;
                    let mut state = control.state();
                    let latest = state.statuses.get(&id).map(is_playing);
                    let ours = state.pending.get(&id).is_some_and(|p| p.token == token);
                    match &result {
                        Ok(()) if ours && latest == Some(playing) => {
                            state.pending.remove(&id);
                        }
                        Ok(()) if ours => {
                            if let Some(p) = state.pending.get_mut(&id) {
                                p.expires_at = Some(Instant::now() + PLAY_CONFIRMATION);
                            }
                        }
                        Err(_) if ours => {
                            state.pending.remove(&id);
                        }
                        _ => {}
                    }
                    result
                });
                state.pending.insert(id, PendingToggle { token, playing, sent: sent.clone(), expires_at: None });
                sent
            }
        };
        sent.wait().await
    }

    /// Send Stagehand SEEK forward command. `press`: true to start seek,
    /// false to release.
    pub async fn seek_forward(&self, device: &Device, press: bool) -> Result<()> {
        self.transport(device, StagehandKey::SeekForward, press).await
    }

    /// Send Stagehand SEEK backward command.
    pub async fn seek_backward(&self, device: &Device, press: bool) -> Result<()> {
        self.transport(device, StagehandKey::SeekBackward, press).await
    }

    /// Send Stagehand SKIP track command.
    pub async fn skip(&self, device: &Device, press: bool) -> Result<()> {
        self.transport(device, StagehandKey::SkipForward, press).await
    }

    /// Send Stagehand preference write command (0x6b packet) to port 50002.
    pub async fn set_preference(&self, device: &Device, options: StagehandPreferences) -> Result<()> {
        let host = device_snapshot(&self.inner.host_device);
        let p = make_stagehand_pref_write_packet(&host, options);
        self.inner.beat.send(&p, device.ip, STATUS_PORT).await
    }
}

#[cfg(test)]
impl Control {
    /// How many players this service holds a Stagehand connection to.
    pub(crate) fn connected_players(&self) -> usize {
        self.state().connected.len()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Run every send, upstream's `Promise.all`: all of them go out, and the
/// first failure is returned.
async fn futures_first_error<F>(sends: impl Iterator<Item = F>) -> Result<()>
where
    F: std::future::Future<Output = Result<()>>,
{
    let mut first = Ok(());
    for send in sends {
        if let Err(e) = send.await {
            if first.is_ok() {
                first = Err(e);
            }
        }
    }
    first
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emitter::Emitter;
    use crate::status::utils::status_from_packet;
    use crate::types::shared_device;
    use crate::utils::udp::Datagram;
    use std::sync::atomic::AtomicUsize;
    use tokio::sync::oneshot;

    /// Records what the control service sends, and can fail or hold a send.
    #[derive(Default)]
    pub(super) struct Recorder {
        sent: Mutex<Vec<(Vec<u8>, Ipv4Addr, u16)>>,
        fail_next: AtomicUsize,
        hold: Mutex<Option<oneshot::Receiver<()>>>,
    }

    impl Recorder {
        pub(super) async fn send(&self, data: &[u8], ip: Ipv4Addr, port: u16) -> Result<()> {
            lock(&self.sent).push((data.to_vec(), ip, port));
            let hold = lock(&self.hold).take();
            if let Some(release) = hold {
                let _ = release.await;
            }
            if self.fail_next.load(Ordering::SeqCst) > 0 {
                self.fail_next.fetch_sub(1, Ordering::SeqCst);
                return Err(Error::Io(std::io::Error::other("send failed")));
            }
            Ok(())
        }

        fn sent(&self) -> Vec<(Vec<u8>, Ipv4Addr, u16)> {
            lock(&self.sent).clone()
        }

        fn clear(&self) {
            lock(&self.sent).clear();
        }

        /// Hold the next send until the returned sender fires (or drops).
        fn hold_next(&self) -> oneshot::Sender<()> {
            let (tx, rx) = oneshot::channel();
            *lock(&self.hold) = Some(rx);
            tx
        }
    }

    /// The command word and, for key events, the key and press flag of each
    /// type 0x07 packet sent so far.
    fn keys(r: &Recorder) -> Vec<(u16, Option<u16>, Option<bool>)> {
        r.sent()
            .iter()
            .filter(|(p, _, _)| p[10] == 0x07)
            .map(|(p, _, _)| {
                let command = u16::from_be_bytes([p[36], p[37]]);
                if p.len() > 42 {
                    (command, Some(u16::from_be_bytes([p[42], p[43]])), Some(p[45] == 1))
                } else {
                    (command, None, None)
                }
            })
            .collect()
    }

    fn presses(r: &Recorder) -> Vec<Option<bool>> {
        keys(r).iter().map(|k| k.2).collect()
    }

    fn commands(r: &Recorder) -> Vec<u16> {
        keys(r).iter().map(|k| k.0).collect()
    }

    fn play_presses(r: &Recorder) -> usize {
        keys(r).iter().filter(|k| k.1 == Some(0x14) && k.2 == Some(true)).count()
    }

    /// The iPad's own MAC is not known, only that the last three bytes of it
    /// sum to 0x36 (mod 128).
    fn host() -> Device {
        Device::new(
            "Stagehand",
            0x3a,
            DeviceType::Stagehand,
            [0xc8, 0x3d, 0xfc, 0x10, 0x12, 0x14],
            Ipv4Addr::new(192, 168, 1, 130),
        )
    }

    fn cdj() -> Device {
        Device::new("CDJ-3000", 1, DeviceType::Cdj, [0; 6], Ipv4Addr::new(192, 168, 1, 35))
    }

    fn control_with(host: Device) -> (Control, Arc<Recorder>) {
        let recorder = Arc::new(Recorder::default());
        let control = Control::with_outlets(Outlet::Recorder(Arc::clone(&recorder)), shared_device(host), None, None, None);
        (control, recorder)
    }

    fn control() -> (Control, Arc<Recorder>) {
        control_with(host())
    }

    fn report(control: &Control, play_state: PlayState, device_id: DeviceId) {
        let mut status = status_from_packet(include_bytes!("../../tests/data/status-simple.dat")).unwrap().unwrap();
        status.device_id = device_id;
        status.play_state = play_state;
        control.state().on_status(None, status);
    }

    /// Let the spawned sends run until `n` packets have gone out.
    async fn until_sent(r: &Recorder, n: usize) {
        for _ in 0..1000 {
            if r.sent().len() >= n {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("only {} packets sent", r.sent().len());
    }

    #[test]
    fn playstate_packet() {
        let host = Device::new("ProLink-Connect", 5, DeviceType::Cdj, [0; 6], Ipv4Addr::new(10, 0, 0, 1));
        let target = Device::new("CDJ", 2, DeviceType::Cdj, [0; 6], Ipv4Addr::new(10, 0, 0, 2));
        let p = make_playstate_packet(&host, &target, PlayState::Cued).unwrap();
        assert_eq!(p.len(), 40);
        assert_eq!(p[0x0a], 0x02);
        assert_eq!(p[33], 5);
        assert_eq!(&p[36..40], &[0, 0, 1, 0]);
        let play = make_playstate_packet(&host, &target, PlayState::Playing).unwrap();
        assert_eq!(&play[36..40], &[0, 0, 0, 0]);
        assert!(make_playstate_packet(&host, &target, PlayState::Paused).is_err());
    }

    #[tokio::test]
    async fn connects_before_the_first_key_to_a_player_and_only_then() {
        let (control, r) = control();
        control.seek_forward(&cdj(), true).await.unwrap();
        control.seek_forward(&cdj(), false).await.unwrap();

        assert_eq!(keys(&r), vec![(1, None, None), (0, Some(0x1a), Some(true)), (0, Some(0x1a), Some(false))]);
        for (_, ip, port) in r.sent() {
            assert_eq!(port, BEAT_PORT);
            assert_eq!(ip, Ipv4Addr::new(192, 168, 1, 35));
        }
    }

    #[tokio::test]
    async fn connects_to_each_player_it_sends_keys_to() {
        let (control, r) = control();
        let other = Device { id: 2, ip: Ipv4Addr::new(192, 168, 1, 36), ..cdj() };
        control.transport(&cdj(), StagehandKey::Sync, true).await.unwrap();
        control.transport(&other, StagehandKey::Sync, true).await.unwrap();

        let sent: Vec<(Ipv4Addr, u16)> = r.sent().iter().map(|(p, ip, _)| (*ip, u16::from_be_bytes([p[36], p[37]]))).collect();
        assert_eq!(
            sent,
            vec![
                (Ipv4Addr::new(192, 168, 1, 35), 1),
                (Ipv4Addr::new(192, 168, 1, 35), 0),
                (Ipv4Addr::new(192, 168, 1, 36), 1),
                (Ipv4Addr::new(192, 168, 1, 36), 0),
            ]
        );
    }

    #[tokio::test]
    async fn toggle_play_pause_presses_and_releases_the_play_pause_key() {
        let (control, r) = control();
        control.toggle_play_pause(&cdj()).await.unwrap();
        assert_eq!(keys(&r), vec![(1, None, None), (0, Some(0x14), Some(true)), (0, Some(0x14), Some(false))]);
    }

    #[tokio::test]
    async fn play_starts_a_stopped_player() {
        for state in [PlayState::Paused, PlayState::Cued, PlayState::Ended] {
            let (control, r) = control();
            report(&control, state, 1);
            control.play(&cdj()).await.unwrap();
            assert_eq!(play_presses(&r), 1, "{state:?}");
        }
    }

    #[tokio::test]
    async fn shares_concurrent_sends_and_ignores_repeats_until_the_requested_state_arrives() {
        let (control, r) = control();
        let d = cdj();
        report(&control, PlayState::Paused, 1);
        let (a, b, c) = tokio::join!(control.play(&d), control.play(&d), control.set_play_state(&d, PlayState::Playing));
        a.unwrap();
        b.unwrap();
        c.unwrap();
        report(&control, PlayState::Paused, 1);
        report(&control, PlayState::Playing, 2);
        control.play(&d).await.unwrap();
        let err = control.pause(&d).await.unwrap_err();
        assert!(err.to_string().contains("not confirmed"), "{err}");
        assert_eq!(presses(&r), vec![None, Some(true), Some(false)]);

        report(&control, PlayState::Looping, 1);
        let (a, b) = tokio::join!(control.pause(&d), control.pause(&d));
        a.unwrap();
        b.unwrap();
        report(&control, PlayState::Playing, 1);
        control.set_play_state(&d, PlayState::Cued).await.unwrap();
        assert_eq!(presses(&r), vec![None, Some(true), Some(false), Some(true), Some(false)]);

        report(&control, PlayState::Cued, 1);
        control.play(&d).await.unwrap();
        assert_eq!(presses(&r).iter().filter(|p| **p == Some(true)).count(), 3);
    }

    #[tokio::test]
    async fn skips_the_toggle_if_the_player_starts_while_connecting() {
        let (control, r) = control();
        report(&control, PlayState::Paused, 1);
        let release = r.hold_next();
        let play = tokio::spawn({
            let control = control.clone();
            async move { control.play(&cdj()).await }
        });
        until_sent(&r, 1).await;
        report(&control, PlayState::Playing, 1);
        release.send(()).unwrap();
        play.await.unwrap().unwrap();
        assert_eq!(commands(&r), vec![1]);

        control.pause(&cdj()).await.unwrap();
        assert_eq!(presses(&r), vec![None, Some(true), Some(false)]);
    }

    #[tokio::test(start_paused = true)]
    async fn allows_a_retry_if_the_toggle_was_lost() {
        let (control, r) = control();
        report(&control, PlayState::Paused, 1);
        control.play(&cdj()).await.unwrap();
        tokio::time::advance(Duration::from_millis(999)).await;
        report(&control, PlayState::Paused, 1);
        control.play(&cdj()).await.unwrap();
        assert_eq!(play_presses(&r), 1);
        tokio::time::advance(Duration::from_millis(1)).await;
        control.play(&cdj()).await.unwrap();
        assert_eq!(play_presses(&r), 2);
    }

    #[tokio::test]
    async fn reports_a_failed_send_to_every_caller_and_lets_the_next_attempt_reconnect() {
        let (control, r) = control();
        report(&control, PlayState::Paused, 1);
        r.fail_next.store(1, Ordering::SeqCst);
        let d = cdj();
        let (a, b) = tokio::join!(control.play(&d), control.play(&d));
        assert!(a.unwrap_err().to_string().contains("send failed"));
        assert!(b.unwrap_err().to_string().contains("send failed"));
        control.play(&cdj()).await.unwrap();
        assert_eq!(commands(&r), vec![1, 1, 0, 0]);
    }

    #[tokio::test]
    async fn does_not_send_a_key_when_disconnected_during_the_connect_frame() {
        let (control, r) = control();
        report(&control, PlayState::Paused, 1);
        let release = r.hold_next();
        let play = tokio::spawn({
            let control = control.clone();
            async move { control.play(&cdj()).await }
        });
        until_sent(&r, 1).await;
        control.disconnect().await.unwrap();
        release.send(()).unwrap();
        let err = play.await.unwrap().unwrap_err();
        assert!(err.to_string().contains("disconnected"), "{err}");
        let err = control.play(&cdj()).await.unwrap_err();
        assert!(err.to_string().contains("no status heard"), "{err}");
        assert_eq!(commands(&r), vec![1, 2]);
    }

    #[tokio::test]
    async fn play_leaves_a_player_that_is_playing_or_looping_alone() {
        let (control, r) = control();
        report(&control, PlayState::Playing, 1);
        control.play(&cdj()).await.unwrap();
        report(&control, PlayState::Looping, 1);
        control.play(&cdj()).await.unwrap();
        assert!(r.sent().is_empty());
    }

    #[tokio::test]
    async fn pause_stops_a_player_that_is_playing_and_leaves_one_that_is_not() {
        let (control, r) = control();
        report(&control, PlayState::Paused, 1);
        control.pause(&cdj()).await.unwrap();
        assert!(r.sent().is_empty());

        report(&control, PlayState::Playing, 1);
        control.pause(&cdj()).await.unwrap();
        assert_eq!(play_presses(&r), 1);
    }

    #[tokio::test]
    async fn goes_by_the_latest_status_and_by_the_right_player() {
        let (control, r) = control();
        report(&control, PlayState::Playing, 2);
        report(&control, PlayState::Paused, 1);
        control.play(&cdj()).await.unwrap();
        assert_eq!(play_presses(&r), 1);

        report(&control, PlayState::Playing, 1);
        let err = control.play(&Device { id: 3, ..cdj() }).await.unwrap_err();
        assert!(err.to_string().contains("no status heard"), "{err}");
    }

    #[tokio::test]
    async fn play_and_pause_refuse_when_the_player_has_reported_no_status() {
        let (control, r) = control();
        assert!(control.play(&cdj()).await.unwrap_err().to_string().contains("no status heard"));
        assert!(control.pause(&cdj()).await.unwrap_err().to_string().contains("no status heard"));
        assert!(r.sent().is_empty());
    }

    #[tokio::test]
    async fn set_play_state_delegates_to_stagehand_play_and_pause_when_host_is_stagehand() {
        let (control, r) = control();
        report(&control, PlayState::Paused, 1);
        control.set_play_state(&cdj(), PlayState::Playing).await.unwrap();
        assert_eq!(play_presses(&r), 1);

        report(&control, PlayState::Playing, 1);
        control.set_play_state(&cdj(), PlayState::Cued).await.unwrap();
        assert_eq!(play_presses(&r), 2);
    }

    #[tokio::test]
    async fn set_play_state_sends_the_standard_packet_when_host_is_a_cdj() {
        let (control, r) = control_with(Device { id: 5, device_type: DeviceType::Cdj, ..host() });
        control.set_play_state(&cdj(), PlayState::Playing).await.unwrap();
        let sent = r.sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0[10], 0x02);
        assert_eq!(sent[0].2, BEAT_PORT);
    }

    #[tokio::test]
    async fn exposes_seek_skip_and_set_preference() {
        let (control, r) = control();
        control.seek_forward(&cdj(), true).await.unwrap();
        control.seek_backward(&cdj(), false).await.unwrap();
        control.skip(&cdj(), true).await.unwrap();
        control.set_preference(&cdj(), StagehandPreferences { on_air: Some(OnAirPref::On), quantize: None }).await.unwrap();

        // connect, then 3 keys and the preference write
        let sent = r.sent();
        assert_eq!(sent.len(), 5);
        // Last call is set_preference on the status port
        assert_eq!(sent[4].2, STATUS_PORT);
        assert_eq!(sent[4].1, Ipv4Addr::new(192, 168, 1, 35));
    }

    #[tokio::test]
    async fn disconnect_lets_go_of_the_players_it_connected_to() {
        let (control, r) = control();
        control.transport(&cdj(), StagehandKey::Sync, true).await.unwrap();
        r.clear();

        control.disconnect().await.unwrap();
        assert_eq!(keys(&r), vec![(2, None, None)]);

        // nothing left to let go of
        control.disconnect().await.unwrap();
        assert_eq!(keys(&r).len(), 1);
    }

    #[tokio::test]
    async fn connects_again_after_a_disconnect() {
        let (control, r) = control();
        control.transport(&cdj(), StagehandKey::Sync, true).await.unwrap();
        control.disconnect().await.unwrap();
        control.transport(&cdj(), StagehandKey::Sync, true).await.unwrap();
        assert_eq!(commands(&r), vec![1, 0, 2, 1, 0]);
    }

    #[tokio::test]
    async fn load_track_needs_the_status_socket_and_leaves_from_it() {
        let (control, _) = control();
        let source = LoadSource { device_id: 2, slot: crate::types::MediaSlot::Usb, track_type: None };
        assert!(control.load_track(&cdj(), 1, source).await.is_err());

        let beat = Arc::new(Recorder::default());
        let status = Arc::new(Recorder::default());
        let control = Control::with_outlets(
            Outlet::Recorder(Arc::clone(&beat)),
            shared_device(host()),
            Some(Outlet::Recorder(Arc::clone(&status))),
            None,
            None,
        );
        control.load_track(&cdj(), 7, source).await.unwrap();
        assert!(beat.sent().is_empty());
        let sent = status.sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0[10], 0x19);
        assert_eq!(sent[0].2, STATUS_PORT);
    }

    /// The service follows the status emitter, and forgets a player the
    /// device manager reports gone: its status, its pending toggle and its
    /// connection.
    #[tokio::test]
    async fn forgets_a_departed_player_and_reconnects_before_its_next_key() {
        let announce: Emitter<Datagram> = Emitter::new();
        let dm = DeviceManager::new(
            &announce,
            Some(crate::devices::DeviceManagerConfig { device_timeout: Duration::from_millis(100), ..Default::default() }),
        );
        let status_feed = Arc::new(UdpFeed::bind(0).await.unwrap());
        let emitter = StatusEmitter::new(Arc::clone(&status_feed), true, None);
        let recorder = Arc::new(Recorder::default());
        let control = Control::with_outlets(
            Outlet::Recorder(Arc::clone(&recorder)),
            shared_device(host()),
            None,
            Some(&emitter),
            Some(dm.clone()),
        );

        let announce_packet = include_bytes!("../../tests/data/announce-cdj-2.dat");
        let mut status = status_from_packet(include_bytes!("../../tests/data/status-simple.dat")).unwrap().unwrap();
        status.device_id = 2;
        status.play_state = PlayState::Paused;

        dm.handle_packet(announce_packet);
        let player = dm.device(2).unwrap();
        emitter.status().emit(status.clone());
        wait_for(|| control.get_status(&player).is_some()).await;
        control.play(&player).await.unwrap();

        // The player leaves: everything about it is forgotten, and a late
        // status while it is absent is ignored.
        wait_for(|| dm.device(2).is_none() && control.get_status(&player).is_none()).await;
        emitter.status().emit(status.clone());
        tokio::time::sleep(Duration::from_millis(20)).await;
        dm.handle_packet(announce_packet);
        assert!(control.get_status(&player).is_none());
        assert!(control.play(&player).await.unwrap_err().to_string().contains("no status heard"));

        emitter.status().emit(status);
        wait_for(|| control.get_status(&player).is_some()).await;
        control.play(&player).await.unwrap();
        assert_eq!(commands(&recorder), vec![1, 0, 0, 1, 0, 0]);

        control.disconnect().await.unwrap();
        assert_eq!(commands(&recorder), vec![1, 0, 0, 1, 0, 0, 2]);
    }

    async fn wait_for(mut done: impl FnMut() -> bool) {
        for _ in 0..200 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("condition not reached");
    }
}
