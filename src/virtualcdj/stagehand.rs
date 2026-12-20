//! Posing as a Pioneer Stagehand iOS app device.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use std::borrow::Cow;
use std::collections::HashMap;
use std::net::Ipv4Addr;

use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::constants::{ANNOUNCE_PORT, PROLINK_HEADER};
use crate::logger::{noop_logger, SharedLogger};
use crate::types::{device_snapshot, Device, DeviceId, DeviceType, SharedDevice};
use crate::utils::udp::UdpFeed;
use crate::utils::{build_name, get_broadcast_address, InterfaceInfo};
use crate::{Error, Result};

pub const STAGEHAND_STARTUP_INTERVAL_MS: u64 = 305;
pub const STAGEHAND_KEEP_ALIVE_INTERVAL_MS: u64 = 2000;

/// Stages of the Stagehand join sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StagehandStartupStage {
    InitialAnnounce,
    SecondStageClaim,
    KeepAlive,
}

/// The protocol-layer MAC a Stagehand device embeds in its 0x02 claim and 0x06
/// keep-alive: the AlphaTheta OUI (c8:3d:fc) followed by the low three bytes of
/// the interface's own MAC.
///
/// This must stay stable for the life of the host. A CDJ-3000 records a peer by
/// the identity in its claim, and once it holds a record for our IP it ignores
/// later claims from the same IP that carry a different MAC or device number:
/// the new peer never receives the unicast status/position stream. Observed on
/// emulated CDJ-3000 firmware 3.20: a freshly randomized identity on every
/// `connect()` was served once and then never again until the player rebooted,
/// while the previously registered identity kept being served immediately.
pub fn get_stagehand_mac(iface: &InterfaceInfo) -> [u8; 6] {
    [0xc8, 0x3d, 0xfc, iface.mac[3], iface.mac[4], iface.mac[5]]
}

/// The device number a Stagehand announces itself as.
///
/// A player takes a Stagehand's number from `0x36` to `0x3f`, which it
/// reserves for this device class; `0x3a` is the one the iPad app uses. The
/// numbers 141 to 211 seen in captures of the app are not numbers: they are
/// the same `0x3a` as a player sees it after [`encode_stagehand_number`] hid
/// it behind a checksum, which differs from packet to packet.
pub const STAGEHAND_DEVICE_ID: DeviceId = 0x3a;
/// The lowest device number a player takes from a Stagehand.
pub const STAGEHAND_MIN_DEVICE_ID: DeviceId = 0x36;
/// The highest device number a player takes from a Stagehand.
pub const STAGEHAND_MAX_DEVICE_ID: DeviceId = 0x3f;

/// The checksum a player mixes into a Stagehand's device number: the sum of
/// the first 64 bytes of the packet (all of it when it is shorter), counting
/// the byte that holds the number as 0, plus the last three bytes of the
/// protocol MAC the sender announced in its keep-alive.
fn number_checksum(packet: &[u8], offset: usize, mac: &[u8; 6]) -> u32 {
    let packet_sum: u32 = packet.iter().take(64).enumerate().map(|(i, b)| if i == offset { 0 } else { u32::from(*b) }).sum();
    let mac_sum: u32 = mac[3..].iter().map(|b| u32::from(*b)).sum();
    packet_sum + mac_sum
}

/// Writes the sender's device number into `packet[offset]` the way a player
/// expects it from a Stagehand: with the top bit set, the low seven bits being
/// the number XOR [`number_checksum`]. The player undoes this on ports 50001
/// and 50002, so every packet that carries the number this way (the
/// keep-alive at 0x24, the type 0x07 key frames and the mixer heartbeat at
/// 0x21) needs it written last, once every other byte is in place. A plain
/// value below 0x80 is taken as it is.
///
/// - `packet`: the finished packet; whatever `packet[offset]` holds is ignored
/// - `offset`: where the number sits in the packet
/// - `id`: the device number, at most 0x7f
/// - `mac`: the protocol-layer MAC announced in the keep-alive
///
/// Fails when `id` does not fit in seven bits (upstream's `RangeError`).
pub fn encode_stagehand_number(packet: &mut [u8], offset: usize, id: DeviceId, mac: &[u8; 6]) -> Result<()> {
    if id > 0x7f {
        return Err(Error::State(format!("Stagehand device number {id} does not fit in 7 bits")));
    }
    let checksum = number_checksum(packet, offset, mac);
    packet[offset] = 0x80 | ((u32::from(id) ^ checksum) & 0x7f) as u8;
    Ok(())
}

/// The device number in `packet[offset]`: what [`encode_stagehand_number`]
/// hid there, or the byte itself when its top bit is clear.
///
/// `mac` is the protocol-layer MAC the packet's sender announced.
pub fn decode_stagehand_number(packet: &[u8], offset: usize, mac: &[u8; 6]) -> DeviceId {
    let value = packet[offset];
    if value & 0x80 != 0 {
        ((u32::from(value) ^ number_checksum(packet, offset, mac)) & 0x7f) as u8
    } else {
        value
    }
}

/// A player sends a Stagehand its frames with its own number in byte 33
/// hidden the same way (see [`encode_stagehand_number`]), summed with the MAC
/// the player announced. The status and position parsers read the number
/// there, so this puts it back: it returns a copy of `message` with the number
/// restored, or `message` itself when byte 33 is plain, or when no announced
/// device has the sender's address, so there is no MAC to decode it with.
///
/// - `address`: where the message came from
/// - `devices`: the devices announced on the link, from the device manager
pub fn restore_sender_number<'a>(
    message: &'a [u8],
    address: Option<Ipv4Addr>,
    devices: &HashMap<DeviceId, Device>,
) -> Cow<'a, [u8]> {
    if message.len() <= 33 || message[33] & 0x80 == 0 {
        return Cow::Borrowed(message);
    }
    let Some(sender) = devices.values().find(|d| Some(d.ip) == address) else {
        return Cow::Borrowed(message);
    };
    let mut restored = message.to_vec();
    restored[33] = decode_stagehand_number(message, 33, &sender.mac_addr);
    Cow::Owned(restored)
}

/// Constructs a virtual Stagehand Device.
///
/// - `iface`: the network interface to use
/// - `id`: the device number to use (defaults to [`STAGEHAND_DEVICE_ID`])
/// - `name`: the device name (defaults to 'Stagehand')
/// - `mac_addr`: the protocol-layer MAC (defaults to one derived from `iface`)
pub fn get_virtual_stagehand(
    iface: &InterfaceInfo,
    id: Option<DeviceId>,
    name: Option<&str>,
    mac_addr: Option<[u8; 6]>,
) -> Device {
    Device {
        id: id.unwrap_or(STAGEHAND_DEVICE_ID),
        name: name.unwrap_or("Stagehand").to_string(),
        device_type: DeviceType::Stagehand,
        ip: iface.address,
        mac_addr: mac_addr.unwrap_or_else(|| get_stagehand_mac(iface)),
        last_active: None,
    }
}

/// Build Stagehand stage 0x0a packet: Initial announcement. Sent 3 times at
/// 305ms intervals.
pub fn make_stagehand_0a_packet(device: &Device) -> Vec<u8> {
    let mut p = Vec::with_capacity(0x25);
    p.extend_from_slice(&PROLINK_HEADER); // 10 bytes
    p.extend_from_slice(&[0x0a, 0x00]); // 2 bytes packet type (0x0a)
    p.extend_from_slice(&build_name(device)); // 20 bytes device name
    p.extend_from_slice(&[0x01, 0x03]); // 2 bytes protocol / structure bytes
    p.extend_from_slice(&[0x00, 0x25]); // 2 bytes packet length (37)
    p.push(DeviceType::Stagehand.as_u8()); // 1 byte device type (0x05)
    p
}

/// Build Stagehand stage 0x02 packet: Second-stage device number claim. Sent
/// 3 times at 305ms intervals with counter N (1, 2, 3).
pub fn make_stagehand_02_packet(device: &Device, mac: &[u8; 6], counter: u8) -> Vec<u8> {
    let mut p = Vec::with_capacity(0x32);
    p.extend_from_slice(&PROLINK_HEADER); // 10 bytes
    p.extend_from_slice(&[0x02, 0x00]); // 2 bytes packet type (0x02)
    p.extend_from_slice(&build_name(device)); // 20 bytes device name
    p.extend_from_slice(&[0x01, 0x03]); // 2 bytes protocol / structure bytes
    p.extend_from_slice(&[0x00, 0x32]); // 2 bytes packet length (50)
    p.extend_from_slice(&device.ip.octets()); // 4 bytes IP
    p.extend_from_slice(mac); // 6 bytes identifier
    p.push(device.id); // 1 byte device number being claimed
    p.push(counter); // 1 byte counter
    p.push(DeviceType::Stagehand.as_u8()); // 1 byte device type (0x05)
    p.push(0x01); // 1 byte constant
    p
}

/// Build Stagehand stage 0x06 packet: Keep-alive. Sent every 2.0s after
/// startup complete.
///
/// The device number at 0x24 is encoded (see [`encode_stagehand_number`]): a
/// plain number there, or one that does not decode to 0x36..0x3f, files the
/// peer under another number and the players never answer it. Fails when the
/// device number does not fit in seven bits.
pub fn make_stagehand_06_packet(device: &Device, mac: &[u8; 6]) -> Result<Vec<u8>> {
    let mut p = Vec::with_capacity(0x36);
    p.extend_from_slice(&PROLINK_HEADER); // 10 bytes
    p.extend_from_slice(&[0x06, 0x00]); // 2 bytes packet type (0x06)
    p.extend_from_slice(&build_name(device)); // 20 bytes device name
    p.extend_from_slice(&[0x01, 0x03]); // 2 bytes protocol / structure bytes
    p.extend_from_slice(&[0x00, 0x36]); // 2 bytes packet length (54)
    p.push(0x00); // 1 byte device number, encoded below
    p.push(0x01); // 1 byte constant
    p.extend_from_slice(mac); // 6 bytes identifier
    p.extend_from_slice(&device.ip.octets()); // 4 bytes IP
    p.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]); // 4 bytes constant
    p.push(DeviceType::Stagehand.as_u8()); // 1 byte device-type (0x05)
    p.push(0x20); // 1 byte trailing byte
    encode_stagehand_number(&mut p, 0x24, device.id, mac)?;
    Ok(p)
}

struct Inner {
    announce_feed: Arc<UdpFeed>,
    vcdj: SharedDevice,
    iface: InterfaceInfo,
    logger: SharedLogger,
    mac: [u8; 6],
    task: Mutex<Option<JoinHandle<()>>>,
    ready: watch::Sender<bool>,
}

/// Broadcasts the Stagehand join sequence, then keep-alives.
#[derive(Clone)]
pub struct StagehandAnnouncer {
    inner: Arc<Inner>,
}

impl StagehandAnnouncer {
    pub fn new(vcdj: SharedDevice, announce_feed: Arc<UdpFeed>, iface: InterfaceInfo, logger: Option<SharedLogger>) -> Self {
        let mac = device_snapshot(&vcdj).mac_addr;
        let (ready, _) = watch::channel(false);
        Self {
            inner: Arc::new(Inner {
                announce_feed,
                vcdj,
                iface,
                logger: logger.unwrap_or_else(noop_logger),
                mac,
                task: Mutex::new(None),
                ready,
            }),
        }
    }

    /// Resolves when the join sequence completes.
    pub async fn ready(&self) {
        let mut rx = self.inner.ready.subscribe();
        if *rx.borrow() {
            return;
        }
        while rx.changed().await.is_ok() {
            if *rx.borrow() {
                return;
            }
        }
    }

    /// True once the announcer is in keep-alive mode.
    pub fn is_ready(&self) -> bool {
        *self.inner.ready.borrow()
    }

    pub fn start(&self) {
        let vcdj = device_snapshot(&self.inner.vcdj);
        self.inner.logger.info(&format!("Starting Stagehand announcer: device name \"{}\", ID {}", vcdj.name, vcdj.id));

        let mut task = self.inner.task.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = task.take() {
            t.abort();
        }
        let inner = Arc::clone(&self.inner);
        *task = Some(tokio::spawn(async move {
            let _ = inner.ready.send(false);
            for stage in [StagehandStartupStage::InitialAnnounce, StagehandStartupStage::SecondStageClaim] {
                for counter in 1..=3u8 {
                    let device = device_snapshot(&inner.vcdj);
                    let packet = match stage {
                        StagehandStartupStage::InitialAnnounce => {
                            inner.logger.debug(&format!("Stagehand sending stage 0x0a (announce) packet {counter}/3"));
                            make_stagehand_0a_packet(&device)
                        }
                        StagehandStartupStage::SecondStageClaim => {
                            inner.logger.debug(&format!("Stagehand sending stage 0x02 (claim) packet {counter}/3"));
                            make_stagehand_02_packet(&device, &inner.mac, counter)
                        }
                        StagehandStartupStage::KeepAlive => unreachable!(),
                    };
                    Self::send_packet(&inner, &packet).await;
                    tokio::time::sleep(Duration::from_millis(STAGEHAND_STARTUP_INTERVAL_MS)).await;
                }
            }

            inner.logger.info("Stagehand join sequence complete, transitioning to keep-alive");
            let _ = inner.ready.send(true);

            loop {
                let device = device_snapshot(&inner.vcdj);
                inner.logger.debug("Stagehand sending keep-alive packet");
                match make_stagehand_06_packet(&device, &inner.mac) {
                    Ok(packet) => Self::send_packet(&inner, &packet).await,
                    Err(e) => inner.logger.debug(&format!("Stagehand keep-alive not sent: {e}")),
                }
                tokio::time::sleep(Duration::from_millis(STAGEHAND_KEEP_ALIVE_INTERVAL_MS)).await;
            }
        }));
    }

    async fn send_packet(inner: &Inner, packet: &[u8]) {
        let broadcast = get_broadcast_address(&inner.iface);
        if let Err(e) = inner.announce_feed.send_to(packet, broadcast, ANNOUNCE_PORT).await {
            inner.logger.debug(&format!("Stagehand broadcast to {broadcast} failed: {e}"));
        }
    }

    pub fn stop(&self) {
        self.inner.logger.info("Stopping Stagehand announcer");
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

    fn stagehand() -> Device {
        Device::new(
            "Stagehand",
            STAGEHAND_DEVICE_ID,
            DeviceType::Stagehand,
            [0xc8, 0x3d, 0xfc, 1, 2, 3],
            Ipv4Addr::new(10, 0, 0, 9),
        )
    }

    /// Upstream's `mockIface`: 192.168.1.100 with MAC 00:11:22:33:44:55.
    fn iface() -> InterfaceInfo {
        InterfaceInfo {
            name: "en0".into(),
            address: Ipv4Addr::new(192, 168, 1, 100),
            netmask: Ipv4Addr::new(255, 255, 255, 0),
            mac: [0x00, 0x11, 0x22, 0x33, 0x44, 0x55],
            internal: false,
        }
    }

    #[test]
    fn defaults_to_the_device_number_0x3a_inside_the_range_players_accept() {
        assert_eq!(STAGEHAND_DEVICE_ID, 0x3a);
        assert_eq!(STAGEHAND_MIN_DEVICE_ID, 0x36);
        assert_eq!(STAGEHAND_MAX_DEVICE_ID, 0x3f);
        assert_eq!(get_virtual_stagehand(&iface(), None, None, None).id, STAGEHAND_DEVICE_ID);
    }

    #[test]
    fn virtual_stagehand_takes_the_given_identity() {
        let mac = [0xc8, 0x3d, 0xfc, 0xaa, 0xbb, 0xcc];
        let d = get_virtual_stagehand(&iface(), Some(0x37), Some("Stagehand-Test"), Some(mac));
        assert_eq!(d.device_type, DeviceType::Stagehand);
        assert_eq!(d.mac_addr, mac);
        assert_eq!(d.ip, iface().address);
        assert_eq!(d.id, 0x37);
        assert_eq!(d.name, "Stagehand-Test");
    }

    #[test]
    fn mac_is_derived_from_the_interface() {
        assert_eq!(get_stagehand_mac(&iface()), [0xc8, 0x3d, 0xfc, 0x33, 0x44, 0x55]);
    }

    #[test]
    fn mac_is_stable_for_the_same_interface() {
        assert_eq!(get_stagehand_mac(&iface()), get_stagehand_mac(&iface().clone()));
        assert_eq!(get_virtual_stagehand(&iface(), Some(0x37), None, None).mac_addr, get_stagehand_mac(&iface()));
    }

    const MAC: [u8; 6] = [0xc8, 0x3d, 0xfc, 0x33, 0x44, 0x55];

    fn packet() -> Vec<u8> {
        (0..54u32).map(|i| ((i * 7 + 1) & 0xff) as u8).collect()
    }

    #[test]
    fn hides_the_number_behind_a_checksum_of_the_packet_and_the_mac() {
        let mut p = packet();
        encode_stagehand_number(&mut p, 0x24, 0x3a, &MAC).unwrap();

        // an independent sum: all bytes but the number's, then the MAC's last 3
        let mut sum = 0u32;
        for (i, b) in packet().iter().enumerate() {
            sum += if i == 0x24 { 0 } else { u32::from(*b) };
        }
        sum += 0x33 + 0x44 + 0x55;
        assert_eq!(u32::from(p[0x24]), 0x80 | ((0x3a ^ sum) & 0x7f));
        assert_eq!(decode_stagehand_number(&p, 0x24, &MAC), 0x3a);
    }

    #[test]
    fn round_trips_every_number_a_stagehand_may_use() {
        for id in STAGEHAND_MIN_DEVICE_ID..=STAGEHAND_MAX_DEVICE_ID {
            let mut p = packet();
            encode_stagehand_number(&mut p, 33, id, &MAC).unwrap();
            assert_eq!(p[33] & 0x80, 0x80);
            assert_eq!(decode_stagehand_number(&p, 33, &MAC), id);
        }
    }

    #[test]
    fn ignores_the_byte_it_writes_whatever_was_there() {
        let (mut a, mut b) = (packet(), packet());
        a[33] = 0x00;
        b[33] = 0xff;
        encode_stagehand_number(&mut a, 33, 0x3a, &MAC).unwrap();
        encode_stagehand_number(&mut b, 33, 0x3a, &MAC).unwrap();
        assert_eq!(a[33], b[33]);
    }

    #[test]
    fn sums_only_the_first_64_bytes_of_a_longer_packet() {
        let long = |tail: u8| {
            let mut p: Vec<u8> = (0..116u8).map(|i| if i < 64 { i } else { tail }).collect();
            encode_stagehand_number(&mut p, 33, 0x3a, &MAC).unwrap();
            p[33]
        };
        assert_eq!(long(0x00), long(0xff));

        let mut p: Vec<u8> = (0..116u8).collect();
        encode_stagehand_number(&mut p, 33, 0x3a, &MAC).unwrap();
        let before = p[33];
        p[63] += 1; // the last byte that counts
        encode_stagehand_number(&mut p, 33, 0x3a, &MAC).unwrap();
        assert_ne!(p[33], before);
    }

    #[test]
    fn uses_the_last_three_bytes_of_the_mac_only() {
        let (mut a, mut b, mut c) = (packet(), packet(), packet());
        encode_stagehand_number(&mut a, 33, 0x3a, &MAC).unwrap();
        encode_stagehand_number(&mut b, 33, 0x3a, &[0, 0, 0, 0x33, 0x44, 0x55]).unwrap();
        assert_eq!(a[33], b[33]);
        encode_stagehand_number(&mut c, 33, 0x3a, &[0xc8, 0x3d, 0xfc, 0x33, 0x44, 0x56]).unwrap();
        assert_ne!(c[33], a[33]);
    }

    #[test]
    fn reads_a_value_below_0x80_as_it_is() {
        let mut p = packet();
        p[33] = 0x3a;
        assert_eq!(decode_stagehand_number(&p, 33, &MAC), 0x3a);
    }

    #[test]
    fn refuses_a_number_that_does_not_fit_in_7_bits() {
        assert!(encode_stagehand_number(&mut packet(), 33, 150, &MAC).is_err());
    }

    #[test]
    fn stagehand_packet_layouts() {
        let d = stagehand();
        let p0a = make_stagehand_0a_packet(&d);
        assert_eq!(p0a.len(), 0x25);
        assert_eq!(&p0a[0x20..0x25], &[0x01, 0x03, 0x00, 0x25, 0x05]);

        let p02 = make_stagehand_02_packet(&d, &d.mac_addr, 2);
        assert_eq!(p02.len(), 0x32);
        assert_eq!(&p02[0x24..0x28], &[10, 0, 0, 9]);
        // the device number claimed, the counter, the type and a constant
        assert_eq!(&p02[0x2e..0x32], &[0x3a, 2, 0x05, 0x01]);

        let p06 = make_stagehand_06_packet(&d, &d.mac_addr).unwrap();
        assert_eq!(p06.len(), 0x36);
        assert_eq!(p06[0x24] & 0x80, 0x80); // device number, encoded
        assert_eq!(decode_stagehand_number(&p06, 0x24, &d.mac_addr), 0x3a);
        assert_eq!(&p06[0x26..0x2c], &d.mac_addr);
        assert_eq!(&p06[0x30..0x36], &[0x01, 0x00, 0x00, 0x00, 0x05, 0x20]);
    }

    /// Built by an independent implementation of the formula (Python): name
    /// "Stagehand", the MAC and address of upstream's mock interface, number
    /// 0x3a.
    #[test]
    fn is_the_keep_alive_a_player_files_under_0x3a_byte_for_byte() {
        let mac = get_stagehand_mac(&iface());
        let device = get_virtual_stagehand(&iface(), Some(STAGEHAND_DEVICE_ID), Some("Stagehand"), Some(mac));
        let hex: String = make_stagehand_06_packet(&device, &mac).unwrap().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "5173707431576d4a4f4c0600537461676568616e64000000000000000000000001030036e401c83dfc334455c0a80164010000000520"
        );
    }

    #[test]
    fn encodes_another_device_number_in_the_same_byte() {
        let mac = get_stagehand_mac(&iface());
        let device = get_virtual_stagehand(&iface(), Some(0x37), Some("Stagehand"), Some(mac));
        let packet = make_stagehand_06_packet(&device, &mac).unwrap();
        assert_eq!(packet[36], 0xe9);
        assert_eq!(decode_stagehand_number(&packet, 36, &mac), 0x37);
    }

    fn player(id: DeviceId, ip: Ipv4Addr, mac: [u8; 6]) -> Device {
        Device::new("CDJ-3000", id, DeviceType::Cdj, mac, ip)
    }

    fn devices() -> HashMap<DeviceId, Device> {
        [
            player(3, Ipv4Addr::new(192, 168, 1, 35), [0x00, 0x11, 0x22, 0x33, 0x44, 0x55]),
            player(4, Ipv4Addr::new(192, 168, 1, 36), [0xc8, 0x3d, 0xfc, 0x10, 0x20, 0x30]),
        ]
        .into_iter()
        .map(|d| (d.id, d))
        .collect()
    }

    fn hidden(packet: &[u8], from: &Device) -> Vec<u8> {
        let mut copy = packet.to_vec();
        encode_stagehand_number(&mut copy, 33, from.id, &from.mac_addr).unwrap();
        copy
    }

    #[test]
    fn restores_the_number_the_sender_hid_using_its_mac() {
        let devices = devices();
        let packet = hidden(include_bytes!("../../tests/data/status-simple.dat"), &devices[&3]);
        assert_eq!(packet[33] & 0x80, 0x80);

        let restored = restore_sender_number(&packet, Some(Ipv4Addr::new(192, 168, 1, 35)), &devices);
        assert_eq!(restored[33], 3);
        assert_eq!(&restored[..33], &packet[..33]);
        assert_eq!(&restored[34..], &packet[34..]);
        // the received buffer is left as it came
        assert_eq!(packet[33] & 0x80, 0x80);

        // it goes by the address the packet came from
        let other = hidden(&packet, &devices[&4]);
        assert_eq!(restore_sender_number(&other, Some(Ipv4Addr::new(192, 168, 1, 36)), &devices)[33], 4);
    }

    #[test]
    fn leaves_a_plain_number_an_unknown_sender_and_a_short_packet_alone() {
        let devices = devices();
        let plain = include_bytes!("../../tests/data/status-simple.dat");
        assert!(matches!(restore_sender_number(plain, Some(Ipv4Addr::new(192, 168, 1, 35)), &devices), Cow::Borrowed(_)));

        let packet = hidden(plain, &devices[&3]);
        assert!(matches!(restore_sender_number(&packet, Some(Ipv4Addr::new(192, 168, 1, 99)), &devices), Cow::Borrowed(_)));
        assert!(matches!(restore_sender_number(&packet, None, &devices), Cow::Borrowed(_)));
        assert!(matches!(restore_sender_number(&packet[..20], Some(Ipv4Addr::new(192, 168, 1, 35)), &devices), Cow::Borrowed(_)));
    }
}
