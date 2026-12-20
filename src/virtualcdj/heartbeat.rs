//! The Stagehand unicast keep-alive.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::task::JoinHandle;

use crate::constants::{PROLINK_HEADER, STATUS_PORT};
use crate::devices::DeviceManager;
use crate::logger::{noop_logger, SharedLogger};
use crate::types::{device_snapshot, Device, DeviceType, SharedDevice};
use crate::utils::udp::UdpFeed;
use crate::virtualcdj::stagehand::encode_stagehand_number;
use crate::Result;

/// Cadence of the Stagehand unicast keep-alive, in milliseconds.
///
/// The real iOS Stagehand app heartbeats every discovered player and the
/// mixer at ~4 Hz (250ms median inter-packet gap in captured traffic). This
/// is the stream that keeps AlphaTheta hardware unicasting live state (`0x39`
/// mixer fader/EQ, `0x58` VU on the mixer; `0x69` slim status, waveform
/// families on the CDJs) to our IP — subnet-broadcast presence alone (the
/// `0x06` keep-alive) is not enough to bootstrap it.
pub const STAGEHAND_HEARTBEAT_INTERVAL_MS: u64 = 250;

/// Builds a Stagehand name field for a unicast frame.
///
/// Unlike the 20-byte `build_name` used by the broadcast announce/claim
/// frames, unicast frames carry a 19-byte name field (offsets 11..29) with
/// the device type / model bytes beginning at offset 30. The name is ASCII,
/// NUL padded.
pub(crate) fn build_unicast_name(name: &str) -> [u8; 19] {
    let mut field = [0u8; 19];
    for (dst, src) in field.iter_mut().zip(name.bytes()) {
        *dst = src;
    }
    field
}

/// Build the Stagehand mixer keep-alive (`0x3a`, 40 bytes).
///
/// Verified byte-for-byte against the real iOS Stagehand app unicasting to a
/// DJM-A9 at 4 Hz (Phase 4/5 captures §4.14.2). The trailer is `21 02 00 xx
/// 00 04 00 1c 00 00` with `xx` at byte 33: the sender's device number,
/// encoded (see [`encode_stagehand_number`]). The app's constant `0xfe`
/// decodes to its own number `0x3a`.
///
/// Fails when the device number does not fit in seven bits.
pub fn make_stagehand_mixer_heartbeat(vcdj: &Device) -> Result<Vec<u8>> {
    let mut p = Vec::with_capacity(40);
    p.extend_from_slice(&PROLINK_HEADER); // 0-9: magic
    p.push(0x3a); // 10: type 0x3a (mixer keep-alive)
    p.extend_from_slice(&build_unicast_name(&vcdj.name)); // 11-29: name (19 bytes)
                                                          // 30-39: trailer; 33 is the device number, encoded below
    p.extend_from_slice(&[0x21, 0x02, 0x00, 0x00, 0x00, 0x04, 0x00, 0x1c, 0x00, 0x00]);
    encode_stagehand_number(&mut p, 33, vcdj.id, &vcdj.mac_addr)?;
    Ok(p)
}

/// Build the Stagehand player keep-alive (`0x68`, 36 bytes).
///
/// Verified byte-for-byte against the real iOS Stagehand app unicasting to a
/// CDJ-3000 at ~2-4 Hz. Body (offsets 30-35) is `03 01 00 3a 00 00`: `0x03`
/// persona/channel, `0x01` device subkind, `0x00` flag, `0x3a` the sender's
/// device number (sent plain, which a player takes as it is), two reserved
/// bytes. Constant across every observed sample.
pub fn make_stagehand_player_heartbeat(vcdj: &Device) -> Vec<u8> {
    let mut p = Vec::with_capacity(36);
    p.extend_from_slice(&PROLINK_HEADER); // 0-9: magic
    p.push(0x68); // 10: type 0x68 (player keep-alive)
    p.extend_from_slice(&build_unicast_name(&vcdj.name)); // 11-29: name (19 bytes)
    p.extend_from_slice(&[0x03, 0x01, 0x00, vcdj.id, 0x00, 0x00]); // 30-35: body; 33 is the device number
    p
}

struct Inner {
    status_feed: Arc<UdpFeed>,
    vcdj: SharedDevice,
    device_manager: DeviceManager,
    logger: SharedLogger,
    task: Mutex<Option<JoinHandle<()>>>,
}

/// Unicasts Stagehand keep-alive frames to every discovered player and mixer
/// so that AlphaTheta hardware begins (and keeps) pushing live state to our
/// IP.
///
/// The [`StagehandAnnouncer`](super::StagehandAnnouncer) makes us *visible*
/// on the network via subnet broadcast; this heartbeat is what makes hardware
/// actually *talk back*. It targets the mixer with `0x3a` and each CDJ with
/// `0x68`, mirroring the real iOS Stagehand app. Frames are sent from the
/// status socket (port 50002) to each device's port 50002, which is where
/// their unicast state replies land and where the status emitter listens for
/// them.
#[derive(Clone)]
pub struct StagehandHeartbeat {
    inner: Arc<Inner>,
}

impl StagehandHeartbeat {
    pub fn new(
        vcdj: SharedDevice,
        status_feed: Arc<UdpFeed>,
        device_manager: DeviceManager,
        logger: Option<SharedLogger>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                status_feed,
                vcdj,
                device_manager,
                logger: logger.unwrap_or_else(noop_logger),
                task: Mutex::new(None),
            }),
        }
    }

    pub fn start(&self) {
        let mut task = self.inner.task.lock().unwrap_or_else(|e| e.into_inner());
        if task.is_some() {
            return;
        }

        self.inner.logger.info("Starting Stagehand heartbeat (unicast keep-alive)");
        let inner = Arc::clone(&self.inner);
        *task = Some(tokio::spawn(async move {
            loop {
                Self::send_heartbeats(&inner).await;
                tokio::time::sleep(Duration::from_millis(STAGEHAND_HEARTBEAT_INTERVAL_MS)).await;
            }
        }));
    }

    async fn send_heartbeats(inner: &Inner) {
        let vcdj = device_snapshot(&inner.vcdj);
        for device in inner.device_manager.devices().into_values() {
            // Never heartbeat ourselves.
            if device.id == vcdj.id {
                continue;
            }

            let packet = match device.device_type {
                DeviceType::Mixer => match make_stagehand_mixer_heartbeat(&vcdj) {
                    Ok(p) => p,
                    Err(e) => {
                        inner.logger.debug(&format!("Stagehand heartbeat to {} not sent: {e}", device.name));
                        continue;
                    }
                },
                DeviceType::Cdj => make_stagehand_player_heartbeat(&vcdj),
                // Rekordbox / other Stagehand peers are not heartbeat targets.
                _ => continue,
            };

            if let Err(e) = inner.status_feed.send_to(&packet, device.ip, STATUS_PORT).await {
                inner.logger.debug(&format!("Stagehand heartbeat to {} ({}) failed: {e}", device.name, device.ip));
            }
        }
    }

    pub fn stop(&self) {
        self.inner.logger.info("Stopping Stagehand heartbeat");
        if let Some(t) = self.inner.task.lock().unwrap_or_else(|e| e.into_inner()).take() {
            t.abort();
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(t) = self.task.get_mut().unwrap_or_else(|e| e.into_inner()).take() {
            t.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtualcdj::stagehand::decode_stagehand_number;
    use std::net::Ipv4Addr;

    /// The iPad's MAC is not known, only that the last three bytes of it sum
    /// to 0x36 (mod 128): with that, the captured mixer frame's `fe` is the
    /// number 0x3a.
    const STAGEHAND_MAC: [u8; 6] = [0xc8, 0x3d, 0xfc, 0x10, 0x12, 0x14];

    fn stagehand() -> Device {
        Device::new("Stagehand", 0x3a, DeviceType::Stagehand, STAGEHAND_MAC, Ipv4Addr::new(192, 168, 1, 130))
    }

    #[test]
    fn mixer_heartbeat_is_the_captured_40_bytes() {
        let p = make_stagehand_mixer_heartbeat(&stagehand()).unwrap();
        assert_eq!(p.len(), 40);
        assert_eq!(p[10], 0x3a);
        assert_eq!(&p[11..20], b"Stagehand");
        assert_eq!(&p[20..30], &[0; 10]);
        assert_eq!(&p[30..40], &[0x21, 0x02, 0x00, 0xfe, 0x00, 0x04, 0x00, 0x1c, 0x00, 0x00]);
    }

    #[test]
    fn carries_the_sender_number_in_byte_33_encoded() {
        let vcdj = stagehand();
        let packet = make_stagehand_mixer_heartbeat(&vcdj).unwrap();
        assert_eq!(packet[33], 0xfe);
        assert_eq!(decode_stagehand_number(&packet, 33, &vcdj.mac_addr), 0x3a);

        // another name changes the checksum, so the byte; the number does not
        let named = make_stagehand_mixer_heartbeat(&Device { name: "Booth".into(), ..vcdj.clone() }).unwrap();
        assert_ne!(named[33], 0xfe);
        assert_eq!(decode_stagehand_number(&named, 33, &vcdj.mac_addr), 0x3a);
    }

    #[test]
    fn player_heartbeat_carries_the_sender_number_plain_in_byte_33() {
        let p = make_stagehand_player_heartbeat(&stagehand());
        assert_eq!(p.len(), 36);
        assert_eq!(p[10], 0x68);
        assert_eq!(&p[30..36], &[0x03, 0x01, 0x00, 0x3a, 0x00, 0x00]);
        assert_eq!(make_stagehand_player_heartbeat(&Device { id: 0x37, ..stagehand() })[33], 0x37);
    }

    #[test]
    fn truncates_an_over_long_name_to_the_19_byte_field_without_overrunning() {
        let long = make_stagehand_mixer_heartbeat(&Device { name: "A".repeat(40), ..stagehand() }).unwrap();
        assert_eq!(long.len(), 40);
        // Trailer still lands at offset 30; byte 33 is the encoded number.
        assert_eq!(&long[30..33], &[0x21, 0x02, 0x00]);
        assert_eq!(&long[34..], &[0x00, 0x04, 0x00, 0x1c, 0x00, 0x00]);
        assert_eq!(decode_stagehand_number(&long, 33, &STAGEHAND_MAC), 0x3a);
    }

    #[test]
    fn unicast_name_truncates_to_19_bytes() {
        let n = build_unicast_name("A-very-long-device-name-here");
        assert_eq!(&n[..], b"A-very-long-device-");
    }
}
