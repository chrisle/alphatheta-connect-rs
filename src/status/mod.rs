//! CDJ status reporting: the status socket (50002) parsed into events.

pub mod media;
pub mod position;
pub mod types;
pub mod utils;

use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::constants::STATUS_PORT;
use crate::devices::DeviceManager;
use crate::emitter::{Emitter, Listener};
use crate::status::types::{MixerState, OnAirStatus, State};
use crate::types::{Device, MediaSlot, MediaSlotInfo};
use crate::utils::udp::{Datagram, UdpFeed};
use crate::virtualcdj::stagehand::restore_sender_number;
use crate::{Error, Result};

pub use media::make_media_slot_request;
pub use utils::{
    media_slot_from_packet, mixer_state_from_packet, on_air_from_packet, position_from_packet, status_from_packet, vu_from_packet,
};

/// How long to wait for a media slot response.
const MEDIA_SLOT_TIMEOUT: Duration = Duration::from_millis(10_000);

struct Inner {
    /// Fired each time the CDJ reports its status.
    status: Emitter<State>,
    /// Fired when the CDJ reports its media slot status.
    media_slot: Emitter<MediaSlotInfo>,
    /// Fired when the mixer broadcasts on-air channel status.
    on_air: Emitter<OnAirStatus>,
    /// Fired when the Stagehand-connected mixer reports fader/EQ/control positions.
    mixer_state: Emitter<MixerState>,
    /// Lock used to avoid media slot query races.
    media_slot_query_lock: Mutex<()>,
    /// Whether the experimental Stagehand mixer-state (0x39) parsing is
    /// active. Only true when the network was brought online in 'stagehand'
    /// mode.
    stagehand_mode: bool,
    /// The devices announced on the link. In Stagehand mode a player's
    /// packets carry its number behind a checksum of its MAC, which is looked
    /// up here.
    device_manager: Option<DeviceManager>,
}

/// The status emitter will report every time a device status is received.
///
/// Cloning yields another handle on the same emitter.
#[derive(Clone)]
pub struct StatusEmitter {
    inner: Arc<Inner>,
    feed: Arc<UdpFeed>,
    _feed_task: Arc<JoinHandle<()>>,
}

impl std::fmt::Debug for StatusEmitter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StatusEmitter").field("stagehand_mode", &self.inner.stagehand_mode).finish()
    }
}

impl StatusEmitter {
    /// Listen on the status socket.
    ///
    /// `stagehand_mode` enables Stagehand-only mixer-state parsing. Off by
    /// default so 'active' and passive connections behave exactly as they did
    /// before Stagehand was added — the 0x39 layout is reverse-engineered
    /// from a DJM-A9 and must not be applied to other mixers (e.g. XDJ-AZ)
    /// that were never captured.
    ///
    /// `device_manager` lets Stagehand mode restore the sender's device
    /// number in a status packet, which players send hidden behind a
    /// checksum.
    pub fn new(status_feed: Arc<UdpFeed>, stagehand_mode: bool, device_manager: Option<DeviceManager>) -> Self {
        let inner = Arc::new(Inner {
            status: Emitter::new(),
            media_slot: Emitter::new(),
            on_air: Emitter::new(),
            mixer_state: Emitter::new(),
            media_slot_query_lock: Mutex::new(()),
            stagehand_mode,
            device_manager,
        });

        let feed_task = {
            let inner = Arc::clone(&inner);
            let mut rx = status_feed.packets().subscribe();
            tokio::spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(datagram) => Self::handle_status(&inner, &datagram),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            })
        };

        Self { inner, feed: status_feed, _feed_task: Arc::new(feed_task) }
    }

    /// Fired each time a CDJ reports its status.
    pub fn status(&self) -> &Emitter<State> {
        &self.inner.status
    }

    /// Fired when a CDJ reports its media slot status.
    pub fn media_slot(&self) -> &Emitter<MediaSlotInfo> {
        &self.inner.media_slot
    }

    /// Fired when the mixer broadcasts on-air channel status.
    pub fn on_air(&self) -> &Emitter<OnAirStatus> {
        &self.inner.on_air
    }

    /// Fired when the Stagehand-connected mixer reports fader/EQ/control positions.
    pub fn mixer_state(&self) -> &Emitter<MixerState> {
        &self.inner.mixer_state
    }

    /// A receiver of every status event.
    pub fn subscribe_status(&self) -> tokio::sync::broadcast::Receiver<State> {
        self.inner.status.subscribe()
    }

    /// Register a callback for every status event.
    pub fn on_status<F: FnMut(State) + Send + 'static>(&self, f: F) -> Listener {
        self.inner.status.on(f)
    }

    /// Register a callback for every media slot event.
    pub fn on_media_slot<F: FnMut(MediaSlotInfo) + Send + 'static>(&self, f: F) -> Listener {
        self.inner.media_slot.on(f)
    }

    /// Register a callback for every on-air event.
    pub fn on_on_air<F: FnMut(OnAirStatus) + Send + 'static>(&self, f: F) -> Listener {
        self.inner.on_air.on(f)
    }

    /// Register a callback for every mixer-state event.
    pub fn on_mixer_state<F: FnMut(MixerState) + Send + 'static>(&self, f: F) -> Listener {
        self.inner.mixer_state.on(f)
    }

    fn handle_status(inner: &Inner, datagram: &Datagram) {
        let message = match (&inner.device_manager, inner.stagehand_mode) {
            (Some(dm), true) => restore_sender_number(&datagram.data, Some(datagram.src_ipv4()), &dm.devices()),
            _ => Cow::Borrowed(&datagram.data[..]),
        };
        let message: &[u8] = &message;

        // Stagehand mixer state (type 0x39). Only parsed in Stagehand mode —
        // the layout is DJM-A9-specific and applying it to other mixers
        // misreads their faders (NP3-327). In 'active'/passive mode we fall
        // back to the on-air flag, which is how on-air detection worked
        // before Stagehand.
        if inner.stagehand_mode && message.len() >= 11 && message[10] == 0x39 {
            if let Some(mixer_state) = mixer_state_from_packet(message) {
                inner.mixer_state.emit(mixer_state);
                return;
            }
        }

        if let Ok(Some(status)) = status_from_packet(message) {
            inner.status.emit(status);
            return;
        }

        // Media slot status is also reported on this socket
        if let Ok(Some(media_slot)) = media_slot_from_packet(message) {
            inner.media_slot.emit(media_slot);
            return;
        }

        // On-air status from mixer is also reported on this socket
        if let Some(on_air) = on_air_from_packet(message) {
            inner.on_air.emit(on_air);
        }
    }

    /// Retrieve media slot status information.
    ///
    /// - `host_device`: the device asking for media info.
    /// - `device`: the target device to query.
    /// - `slot`: the specific slot.
    pub async fn query_media_slot(&self, host_device: &Device, device: &Device, slot: MediaSlot) -> Result<MediaSlotInfo> {
        let request = make_media_slot_request(host_device, device, slot);

        let _guard = self.inner.media_slot_query_lock.lock().await;

        // Subscribe before sending so the reply cannot slip past us.
        let mut rx = self.inner.media_slot.subscribe();
        self.feed.send_to(&request, device.ip, STATUS_PORT).await?;

        let device_id = device.id;
        let wait = async {
            loop {
                match rx.recv().await {
                    // Only resolve if this is for our device and slot
                    Ok(info) if info.device_id == device_id && info.slot == slot => return Ok(info),
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        return Err(Error::State("status emitter closed".into()))
                    }
                }
            }
        };

        match tokio::time::timeout(MEDIA_SLOT_TIMEOUT, wait).await {
            Ok(r) => r,
            Err(_) => Err(Error::Timeout(format!("Timeout waiting for media slot response from device {device_id}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    //! The Pro DJ Link ports are ordinary UDP ports, and other software on
    //! the network can send anything to them. Datagrams that are not ours, or
    //! that are cut short, must be dropped without emitting anything.

    use super::*;
    use crate::constants::PROLINK_HEADER;
    use crate::devices::DeviceManagerConfig;
    use crate::emitter::Emitter;
    use crate::virtualcdj::stagehand::encode_stagehand_number;
    use std::net::{Ipv4Addr, SocketAddr};
    use tokio::sync::broadcast::error::TryRecvError;

    const STATUS: &[u8] = include_bytes!("../../tests/data/status-simple.dat");
    const MEDIA_SLOT: &[u8] = include_bytes!("../../tests/data/media-slot-usb.dat");

    /// Datagrams that are not Pro DJ Link packets. The last two are long
    /// enough to reach the Stagehand parsers and carry their type bytes at
    /// offset 0x0a.
    pub(crate) fn foreign_datagrams() -> Vec<Vec<u8>> {
        let mut shifted = vec![0x00];
        shifted.extend_from_slice(&PROLINK_HEADER);
        shifted.push(0x06);
        vec![
            vec![],
            vec![0xde, 0xad, 0xbe, 0xef],
            b"not a prolink packet".to_vec(),
            shifted,
            vec![0x39; 0x300],
            vec![0x58; 0x300],
        ]
    }

    pub(crate) fn from(ip: Ipv4Addr) -> SocketAddr {
        SocketAddr::new(ip.into(), 50002)
    }

    #[tokio::test]
    async fn ignores_datagrams_that_are_not_status_packets() {
        for stagehand_mode in [false, true] {
            let feed = Arc::new(UdpFeed::bind(0).await.unwrap());
            let emitter = StatusEmitter::new(Arc::clone(&feed), stagehand_mode, None);
            let mut status = emitter.status().subscribe();
            let mut media = emitter.media_slot().subscribe();
            let mut on_air = emitter.on_air().subscribe();
            let mut mixer = emitter.mixer_state().subscribe();

            let mut packets = foreign_datagrams();
            packets.extend((0..0xcc).map(|n| STATUS[..n].to_vec()));
            packets.extend((0..MEDIA_SLOT.len()).map(|n| MEDIA_SLOT[..n].to_vec()));
            for p in packets {
                feed.packets().emit(Datagram::new(p, from(Ipv4Addr::LOCALHOST)));
            }

            // The listener is still attached and still reports real status
            feed.packets().emit(Datagram::new(STATUS.to_vec(), from(Ipv4Addr::LOCALHOST)));
            let first = tokio::time::timeout(Duration::from_secs(1), status.recv()).await.unwrap().unwrap();
            assert_eq!(first.packet_num, 74108);
            assert!(matches!(status.try_recv(), Err(TryRecvError::Empty)));
            assert!(matches!(media.try_recv(), Err(TryRecvError::Empty)));
            assert!(matches!(on_air.try_recv(), Err(TryRecvError::Empty)));
            assert!(matches!(mixer.try_recv(), Err(TryRecvError::Empty)));
        }
    }

    /// A player sends a Stagehand its own number in byte 33 hidden behind a
    /// checksum of the packet and the MAC it announced; the status parser
    /// reads the number from there.
    #[tokio::test]
    async fn reports_the_right_player_in_stagehand_mode_only() {
        let announce: Emitter<Datagram> = Emitter::new();
        let dm = DeviceManager::new(&announce, Some(DeviceManagerConfig::default()));
        dm.handle_packet(include_bytes!("../../tests/data/announce-cdj-2.dat"));
        let player = dm.device(2).unwrap();

        let mut hidden = STATUS.to_vec();
        encode_stagehand_number(&mut hidden, 33, player.id, &player.mac_addr).unwrap();

        for (stagehand_mode, want) in [(true, 2), (false, hidden[33])] {
            let feed = Arc::new(UdpFeed::bind(0).await.unwrap());
            let emitter = StatusEmitter::new(Arc::clone(&feed), stagehand_mode, Some(dm.clone()));
            let mut status = emitter.status().subscribe();
            feed.packets().emit(Datagram::new(hidden.clone(), from(player.ip)));
            let s = tokio::time::timeout(Duration::from_secs(1), status.recv()).await.unwrap().unwrap();
            assert_eq!(s.device_id, want, "stagehand mode {stagehand_mode}");
        }
    }
}
