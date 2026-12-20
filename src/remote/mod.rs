//! The remote: on the Pro DJ Link network as a Stagehand, the way the iPad
//! app joins, driving players with the transport packets the app's Sound
//! Check sends and remembering the last status each player reported. The
//! REST API over it is in [`server`] and the booth's power switch in [`hue`]
//! (both behind the `remote` feature).

#[cfg(feature = "remote")]
pub mod hue;
#[cfg(feature = "remote")]
pub mod server;

use std::time::Duration;

use crate::control::{Control, LoadSource, StagehandKey};
use crate::logger::SharedLogger;
use crate::network::{bring_online_stagehand, NetworkConfig, NetworkConfigUpdate, ProlinkNetwork};
use crate::status::types::State;
use crate::status::StatusEmitter;
use crate::types::{device_snapshot, Device, DeviceId, DeviceType, MediaSlot, MediaSlotInfo};
use crate::utils::{get_matching_interface, network_interfaces, InterfaceInfo};
use crate::{Error, Result};

/// The Stagehand keys (packet 0x07) the iPad app was captured sending,
/// besides the PLAY/PAUSE toggle, which [`Control`] sends itself. These are
/// held while pressed. All of [`StagehandKey`] is there for
/// [`Remote::transport`].
pub struct TransportOp;

impl TransportOp {
    pub const SKIP_FORWARD: StagehandKey = StagehandKey::SkipForward;
    pub const SKIP_BACKWARD: StagehandKey = StagehandKey::SkipBackward;
    pub const SEEK_FORWARD: StagehandKey = StagehandKey::SeekForward;
    pub const SEEK_BACKWARD: StagehandKey = StagehandKey::SeekBackward;
}

const TAP: Duration = Duration::from_millis(100);

/// Why the remote (or the Hue bridge behind it) could not do what was asked.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RemoteError {
    /// A general remote failure, with a message.
    #[error("{0}")]
    Other(String),
    /// There is no player by that number on the link.
    #[error("no player {0} on the link")]
    NoPlayer(DeviceId),
    /// The cue key's number is not known.
    #[error("cue has no known Stagehand opcode; set the cue opcode once one is found (probe with POST /players/<n>/op)")]
    CueUnknown,
    /// The Hue bridge failed or refused, with a message.
    #[error("{0}")]
    Hue(String),
    /// Nothing has been paired and the environment names no bridge.
    #[error("Hue is not configured: run `alphatheta-remote hue pair` (or set HUE_BRIDGE and HUE_APP_KEY)")]
    HueUnconfigured,
    /// The bridge has no group by the name asked for.
    #[error("no Hue group named {name:?}; the bridge has: {have}")]
    HueNoGroup {
        /// The group asked for.
        name: String,
        /// The groups the bridge has, quoted and comma separated.
        have: String,
    },
}

impl From<RemoteError> for Error {
    fn from(e: RemoteError) -> Self {
        Error::Remote(e)
    }
}

/// Options for [`Remote::join`].
#[derive(Clone, Default)]
pub struct RemoteOptions {
    /// Interface name or address; default: the one the first player heard is on.
    pub iface: Option<String>,
    /// Device number 0x36..0x3f (54..63); default: 0x3a, the iPad app's.
    pub number: Option<DeviceId>,
    /// The Stagehand key number for CUE, once one is found.
    pub cue_op: Option<u16>,
    pub logger: Option<SharedLogger>,
}

/// A player as the API reports it: its identity from the keep-alives and its
/// last status, when it has sent one.
#[derive(Debug, Clone, PartialEq)]
pub struct Player {
    pub number: DeviceId,
    pub name: String,
    pub ip: std::net::Ipv4Addr,
    pub status: Option<State>,
}

fn resolve_iface(hint: &str) -> Result<InterfaceInfo> {
    let external: Vec<InterfaceInfo> = network_interfaces().into_iter().filter(|i| !i.internal).collect();
    if let Some(found) = external.iter().find(|i| i.name == hint || i.address.to_string() == hint) {
        return Ok(found.clone());
    }
    let available: Vec<String> = external.iter().map(|i| format!("{}:{}", i.name, i.address)).collect();
    Err(RemoteError::Other(format!("no interface \"{hint}\"; available: {}", available.join(", "))).into())
}

/// On the link as a Stagehand, driving players.
#[derive(Clone)]
pub struct Remote {
    network: ProlinkNetwork,
    cue_op: Option<u16>,
}

impl Remote {
    fn from_network(network: ProlinkNetwork, cue_op: Option<u16>) -> Self {
        Self { network, cue_op }
    }

    fn status(&self) -> Result<&StatusEmitter> {
        self.network.status_emitter().ok_or_else(|| RemoteError::Other("not connected to the link".into()).into())
    }

    fn control(&self) -> Result<Control> {
        self.network.control().ok_or_else(|| RemoteError::Other("not connected to the link".into()).into())
    }

    fn me_or_err(&self) -> Result<Device> {
        self.me().ok_or_else(|| RemoteError::Other("not connected to the link".into()).into())
    }

    /// Join the link and start collecting status. Resolves once the
    /// Stagehand join sequence is through and keep-alives are running.
    pub async fn join(opts: RemoteOptions) -> Result<Remote> {
        let network = bring_online_stagehand(Some(NetworkConfig { logger: opts.logger.clone(), ..Default::default() })).await?;

        let iface = match &opts.iface {
            Some(hint) => resolve_iface(hint)?,
            None => {
                if let Some(logger) = &opts.logger {
                    logger.info("waiting for a player to pick the interface");
                }
                let first = network
                    .device_manager()
                    .connected()
                    .once(|_| true)
                    .await
                    .ok_or_else(|| RemoteError::Other("the device manager stopped".into()))?;
                get_matching_interface(first.ip)
                    .ok_or_else(|| RemoteError::Other(format!("no local interface matches {}", first.ip)))?
            }
        };

        Self::connect(network, iface, opts).await
    }

    async fn connect(network: ProlinkNetwork, iface: InterfaceInfo, opts: RemoteOptions) -> Result<Remote> {
        let address = iface.address;
        network.configure(NetworkConfigUpdate { iface: Some(iface), vcdj_id: opts.number, ..Default::default() });
        network.connect().await?;
        if !network.is_connected() {
            return Err(RemoteError::Other("failed to connect to the link".into()).into());
        }
        network.startup_ready().await;

        if let (Some(logger), Some(me)) = (&opts.logger, network.virtual_device()) {
            let me = device_snapshot(&me);
            logger.info(&format!("on the link as \"{}\" #{} at {address}", me.name, me.id));
        }
        Ok(Self::from_network(network, opts.cue_op))
    }

    /// The network the remote is on.
    pub fn network(&self) -> &ProlinkNetwork {
        &self.network
    }

    /// Our own device as announced.
    pub fn me(&self) -> Option<Device> {
        self.network.virtual_device().map(|d| device_snapshot(&d))
    }

    /// Every device heard on the link, by number.
    pub fn devices(&self) -> Vec<Device> {
        let mut devices: Vec<Device> = self.network.device_manager().devices().into_values().collect();
        devices.sort_by_key(|d| d.id);
        devices
    }

    /// The players, with the last status each one sent.
    pub fn players(&self) -> Result<Vec<Player>> {
        let control = self.control()?;
        Ok(self
            .devices()
            .into_iter()
            .filter(|d| d.device_type == DeviceType::Cdj)
            .map(|d| Player { number: d.id, name: d.name.clone(), ip: d.ip, status: control.get_status(&d) })
            .collect())
    }

    /// The player with this number.
    pub fn player(&self, number: DeviceId) -> Result<Device> {
        match self.network.device_manager().device(number) {
            Some(d) if d.device_type == DeviceType::Cdj => Ok(d),
            _ => Err(RemoteError::NoPlayer(number).into()),
        }
    }

    /// Start a player, unless it is playing already.
    pub async fn play(&self, number: DeviceId) -> Result<()> {
        self.control()?.play(&self.player(number)?).await
    }

    /// Stop a player, unless it is stopped already.
    pub async fn pause(&self, number: DeviceId) -> Result<()> {
        self.control()?.pause(&self.player(number)?).await
    }

    /// Press and release the cue button, once its key number is known.
    pub async fn cue(&self, number: DeviceId) -> Result<()> {
        let Some(op) = self.cue_op else {
            return Err(RemoteError::CueUnknown.into());
        };
        self.tap(number, StagehandKey::from_u16(op), TAP).await
    }

    /// Hold fast-forward for `hold`.
    pub async fn fast_forward(&self, number: DeviceId, hold: Duration) -> Result<()> {
        self.tap(number, TransportOp::SEEK_FORWARD, hold).await
    }

    /// Hold rewind for `hold`.
    pub async fn rewind(&self, number: DeviceId, hold: Duration) -> Result<()> {
        self.tap(number, TransportOp::SEEK_BACKWARD, hold).await
    }

    /// Tap track search forward.
    pub async fn skip_forward(&self, number: DeviceId) -> Result<()> {
        self.tap(number, TransportOp::SKIP_FORWARD, TAP).await
    }

    /// Tap track search backward.
    pub async fn skip_backward(&self, number: DeviceId) -> Result<()> {
        self.tap(number, TransportOp::SKIP_BACKWARD, TAP).await
    }

    /// One transport packet: `op` pressed or released.
    pub async fn transport(&self, number: DeviceId, op: impl Into<StagehandKey>, press: bool) -> Result<()> {
        self.control()?.transport(&self.player(number)?, op, press).await
    }

    /// Press `op`, hold it for `hold`, release it.
    pub async fn tap(&self, number: DeviceId, op: impl Into<StagehandKey>, hold: Duration) -> Result<()> {
        let op = op.into();
        self.transport(number, op, true).await?;
        tokio::time::sleep(hold).await;
        self.transport(number, op, false).await
    }

    /// What is in a player's USB and SD slots, as the player answers a media
    /// query; a slot it does not answer for is left out.
    pub async fn media(&self, number: DeviceId) -> Result<Vec<MediaSlotInfo>> {
        let device = self.player(number)?;
        let me = self.me_or_err()?;
        let status = self.status()?;
        let mut slots = Vec::new();
        for slot in [MediaSlot::Usb, MediaSlot::Sd] {
            // an empty slot is not answered for
            if let Ok(info) = status.query_media_slot(&me, &device, slot).await {
                slots.push(info);
            }
        }
        Ok(slots)
    }

    /// Tell a player to load a track from `source` (another player's stick,
    /// or a library served over the link).
    pub async fn load_track(&self, number: DeviceId, track_id: u32, source: LoadSource) -> Result<()> {
        self.control()?.load_track(&self.player(number)?, track_id, source).await
    }

    /// Leave the link and close the sockets.
    pub async fn leave(&self) -> Result<()> {
        self.network.disconnect().await?;
        self.network.close();
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::network::test_stagehand_network;
    use crate::status::types::PlayState;
    use crate::status::utils::status_from_packet;
    use std::net::Ipv4Addr;

    pub(crate) fn iface() -> InterfaceInfo {
        InterfaceInfo {
            name: "test".into(),
            address: Ipv4Addr::new(192, 0, 2, 10),
            netmask: Ipv4Addr::new(255, 255, 255, 0),
            mac: [0x00, 0x11, 0x22, 0x33, 0x44, 0x55],
            internal: false,
        }
    }

    /// A remote joined to a network on ephemeral sockets.
    pub(crate) async fn test_remote(cue_op: Option<u16>) -> Remote {
        let network = test_stagehand_network(iface()).await;
        Remote::connect(network, iface(), RemoteOptions { cue_op, ..Default::default() }).await.expect("joined")
    }

    /// Player 2 (a CDJ-2000nexus) announcing itself from TEST-NET-1.
    pub(crate) fn announce_player(remote: &Remote) -> Device {
        let mut packet = include_bytes!("../../tests/data/announce-cdj-2.dat").to_vec();
        packet[0x2c..0x30].copy_from_slice(&[192, 0, 2, 35]);
        remote.network().device_manager().handle_packet(&packet);
        remote.network().device_manager().device(2).expect("announced")
    }

    pub(crate) fn report(remote: &Remote, play_state: PlayState) {
        let mut status = status_from_packet(include_bytes!("../../tests/data/status-simple.dat")).unwrap().unwrap();
        status.device_id = 2;
        status.play_state = play_state;
        remote.network().status_emitter().unwrap().status().emit(status);
    }

    pub(crate) async fn wait_for(mut done: impl FnMut() -> bool) {
        for _ in 0..200 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("condition not reached");
    }

    #[tokio::test]
    async fn joins_as_0x3a_and_lists_players_with_their_last_status() {
        let remote = test_remote(None).await;
        assert_eq!(remote.me().map(|d| d.id), Some(0x3a));
        assert!(remote.players().unwrap().is_empty());

        announce_player(&remote);
        report(&remote, PlayState::Paused);
        wait_for(|| remote.players().unwrap().first().is_some_and(|p| p.status.is_some())).await;
        let players = remote.players().unwrap();
        assert_eq!(players.len(), 1);
        assert_eq!(players[0].number, 2);
        assert_eq!(players[0].ip, Ipv4Addr::new(192, 0, 2, 35));
        assert_eq!(players[0].status.as_ref().unwrap().play_state, PlayState::Paused);
        remote.leave().await.unwrap();
    }

    #[tokio::test]
    async fn refuses_players_that_are_not_there_and_a_cue_it_does_not_know() {
        let remote = test_remote(None).await;
        assert!(matches!(remote.play(4).await, Err(Error::Remote(RemoteError::NoPlayer(4)))));
        announce_player(&remote);
        assert!(matches!(remote.cue(2).await, Err(Error::Remote(RemoteError::CueUnknown))));
        let err = remote.play(2).await.unwrap_err();
        assert!(err.to_string().contains("no status heard"), "{err}");
        remote.leave().await.unwrap();
    }
}
