//! Absolute playhead position reporting from the beat socket (50001).

use std::borrow::Cow;
use std::sync::Arc;

use tokio::task::JoinHandle;

use crate::devices::DeviceManager;
use crate::emitter::{Emitter, Listener};
use crate::status::types::{PositionState, VUState};
use crate::status::utils::{position_from_packet, vu_from_packet};
use crate::utils::udp::{Datagram, UdpFeed};
use crate::virtualcdj::stagehand::restore_sender_number;

struct Inner {
    /// Fired when an absolute position packet is received from a CDJ-3000+.
    /// These packets are sent approximately every 30ms while a track is loaded.
    position: Emitter<PositionState>,
    /// Fired when real-time VU levels are received from the mixer under
    /// Stagehand connection.
    vu: Emitter<VUState>,
    /// Whether experimental Stagehand VU-meter (0x58) parsing is active.
    stagehand_mode: bool,
    /// The devices announced on the link. In Stagehand mode a player's
    /// packets carry its number behind a checksum of its MAC, which is looked
    /// up here.
    device_manager: Option<DeviceManager>,
}

/// The position emitter reports absolute playhead position updates from
/// CDJ-3000+ devices. These packets provide precise track position
/// independent of beat grids, enabling accurate timecode, lighting cue, and
/// video synchronization even during scratching, reverse play, loops, and
/// needle jumps.
#[derive(Clone)]
pub struct PositionEmitter {
    inner: Arc<Inner>,
    _feed_task: Arc<JoinHandle<()>>,
}

impl std::fmt::Debug for PositionEmitter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PositionEmitter").field("stagehand_mode", &self.inner.stagehand_mode).finish()
    }
}

impl PositionEmitter {
    /// Listen on the beat socket. `stagehand_mode` enables Stagehand-only
    /// VU-meter parsing. Off by default so non-Stagehand connections behave
    /// as they did before Stagehand. `device_manager` lets Stagehand mode
    /// restore the sender's device number in a position packet, which
    /// players send hidden behind a checksum.
    pub fn new(beat_feed: &UdpFeed, stagehand_mode: bool, device_manager: Option<DeviceManager>) -> Self {
        Self::from_packets(beat_feed.packets(), stagehand_mode, device_manager)
    }

    /// Listen on any feed of beat-port datagrams.
    pub fn from_packets(packets: &Emitter<Datagram>, stagehand_mode: bool, device_manager: Option<DeviceManager>) -> Self {
        let inner = Arc::new(Inner { position: Emitter::new(), vu: Emitter::new(), stagehand_mode, device_manager });

        let feed_task = {
            let inner = Arc::clone(&inner);
            let mut rx = packets.subscribe();
            tokio::spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(datagram) => Self::handle_position(&inner, &datagram),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            })
        };

        Self { inner, _feed_task: Arc::new(feed_task) }
    }

    /// Fired for every absolute position packet.
    pub fn position(&self) -> &Emitter<PositionState> {
        &self.inner.position
    }

    /// Fired for every VU packet (Stagehand mode only).
    pub fn vu(&self) -> &Emitter<VUState> {
        &self.inner.vu
    }

    /// Register a callback for position events.
    pub fn on_position<F: FnMut(PositionState) + Send + 'static>(&self, f: F) -> Listener {
        self.inner.position.on(f)
    }

    /// Register a callback for VU events.
    pub fn on_vu<F: FnMut(VUState) + Send + 'static>(&self, f: F) -> Listener {
        self.inner.vu.on(f)
    }

    /// Stop listening to the feed.
    pub fn stop(&self) {
        self._feed_task.abort();
    }

    fn handle_position(inner: &Inner, datagram: &Datagram) {
        let message = match (&inner.device_manager, inner.stagehand_mode) {
            (Some(dm), true) => restore_sender_number(&datagram.data, Some(datagram.src_ipv4()), &dm.devices()),
            _ => Cow::Borrowed(&datagram.data[..]),
        };
        let message: &[u8] = &message;

        // Stagehand VU meter (type 0x58) — only parsed in Stagehand mode.
        if inner.stagehand_mode && message.len() >= 11 && message[10] == 0x58 {
            if let Some(vu) = vu_from_packet(message) {
                inner.vu.emit(vu);
                return;
            }
        }

        if let Some(position) = position_from_packet(message) {
            inner.position.emit(position);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::PROLINK_HEADER;
    use crate::types::{Device, DeviceType};
    use crate::virtualcdj::stagehand::encode_stagehand_number;
    use std::net::{Ipv4Addr, SocketAddr};
    use std::time::Duration;
    use tokio::sync::broadcast::error::TryRecvError;

    fn position_packet() -> Vec<u8> {
        let mut p = vec![0u8; 0x40];
        p[..10].copy_from_slice(&PROLINK_HEADER);
        p[0x0a] = 0x0b;
        p[0x20] = 0x00;
        p[0x21] = 0x03;
        p[0x22..0x24].copy_from_slice(&0x0038u16.to_be_bytes());
        p
    }

    fn from(ip: Ipv4Addr) -> SocketAddr {
        SocketAddr::new(ip.into(), 50001)
    }

    #[tokio::test]
    async fn ignores_datagrams_that_are_not_position_packets() {
        let mut shifted = vec![0x00];
        shifted.extend_from_slice(&PROLINK_HEADER);
        shifted.push(0x06);
        let foreign = [
            vec![],
            vec![0xde, 0xad, 0xbe, 0xef],
            b"not a prolink packet".to_vec(),
            shifted,
            vec![0x39; 0x300],
            vec![0x58; 0x300],
        ];

        for stagehand_mode in [false, true] {
            let feed: Emitter<Datagram> = Emitter::new();
            let emitter = PositionEmitter::from_packets(&feed, stagehand_mode, None);
            let mut position = emitter.position().subscribe();
            let mut vu = emitter.vu().subscribe();

            let p = position_packet();
            for packet in foreign.iter().cloned().chain((0..0x34).map(|n| p[..n].to_vec())) {
                feed.emit(Datagram::new(packet, from(Ipv4Addr::LOCALHOST)));
            }

            // The listener is still attached and still reports real positions
            feed.emit(Datagram::new(p, from(Ipv4Addr::LOCALHOST)));
            let first = tokio::time::timeout(Duration::from_secs(1), position.recv()).await.unwrap().unwrap();
            assert_eq!(first.device_id, 3);
            assert!(matches!(position.try_recv(), Err(TryRecvError::Empty)));
            assert!(matches!(vu.try_recv(), Err(TryRecvError::Empty)));
        }
    }

    #[tokio::test]
    async fn reports_the_right_player_in_a_stagehand_position() {
        let player =
            Device::new("CDJ-3000", 3, DeviceType::Cdj, [0x00, 0x11, 0x22, 0x33, 0x44, 0x55], Ipv4Addr::new(192, 168, 1, 35));
        let other =
            Device::new("CDJ-3000", 4, DeviceType::Cdj, [0xc8, 0x3d, 0xfc, 0x10, 0x20, 0x30], Ipv4Addr::new(192, 168, 1, 36));
        let hidden = |from: &Device| {
            let mut p = position_packet();
            p[0x24..0x28].copy_from_slice(&180u32.to_be_bytes());
            p[0x28..0x2c].copy_from_slice(&45500u32.to_be_bytes());
            encode_stagehand_number(&mut p, 33, from.id, &from.mac_addr).unwrap();
            p
        };
        // Both players announce themselves, so their MACs are known.
        let dm = DeviceManager::new(&Emitter::new(), None);
        for d in [&player, &other] {
            let mut announce = include_bytes!("../../tests/data/announce-cdj-2.dat").to_vec();
            announce[0x24] = d.id;
            announce[0x26..0x2c].copy_from_slice(&d.mac_addr);
            announce[0x2c..0x30].copy_from_slice(&d.ip.octets());
            dm.handle_packet(&announce);
        }

        let feed: Emitter<Datagram> = Emitter::new();
        let emitter = PositionEmitter::from_packets(&feed, true, Some(dm));
        let mut position = emitter.position().subscribe();
        feed.emit(Datagram::new(hidden(&other), from(other.ip)));
        feed.emit(Datagram::new(hidden(&player), from(player.ip)));

        let mut ids = Vec::new();
        for _ in 0..2 {
            ids.push(tokio::time::timeout(Duration::from_secs(1), position.recv()).await.unwrap().unwrap().device_id);
        }
        assert_eq!(ids, [4, 3]);
    }
}
