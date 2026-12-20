//! Stagehand remote-control packets.

use crate::constants::PROLINK_HEADER;
use crate::types::Device;
use crate::virtualcdj::heartbeat::build_unicast_name;
use crate::virtualcdj::stagehand::encode_stagehand_number;
use crate::Result;

/// The command word at the start of a Stagehand command packet's body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StagehandCommand {
    /// Key events: buttons pressed or released on the player.
    Keys,
    /// The sender takes control. A player obeys key events from a device
    /// number only after a connect frame from it.
    Connect,
    /// The sender lets go.
    Disconnect,
}

impl StagehandCommand {
    pub const fn as_u16(self) -> u16 {
        match self {
            StagehandCommand::Keys => 0,
            StagehandCommand::Connect => 1,
            StagehandCommand::Disconnect => 2,
        }
    }
}

/// The key numbers of a Stagehand key event (packet 0x07,
/// [`StagehandCommand::Keys`]).
///
/// Only `PlayPause` is confirmed on hardware, from a Mac to two CDJ-3000s on
/// firmware 3.22 (one of them also on stock firmware), and `SkipBackward`
/// moved a player's playhead there as well. The others are the buttons the
/// player's firmware maps those numbers to, read from the firmware and not
/// tried on hardware. `SeekForward`, `SeekBackward` and the skips are also
/// what the iPad app was captured sending.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StagehandKey {
    /// From the firmware: the QUANTIZE button.
    Quantize,
    /// From the firmware: SLIP.
    Slip,
    /// From the firmware: MASTER.
    Master,
    /// From the firmware: SYNC.
    Sync,
    /// From the firmware: MASTER TEMPO.
    MasterTempo,
    /// From the firmware: tempo reset. The app sends it just before PlayPause.
    TempoReset,
    /// One toggle: a press starts a stopped player and stops a playing one,
    /// there is no separate pause. It acts on the press.
    PlayPause,
    /// From the firmware: CUE. Pressed on a playing player it showed no
    /// change in the status; why is not known.
    Cue,
    /// From the firmware: REVERSE.
    Reverse,
    /// From the firmware: SLIP REVERSE.
    SlipReverse,
    /// Track search (the app's skip forward). The direction is the app's, not
    /// confirmed.
    SkipForward,
    /// Track search (the app's skip backward). Moved a player off the end of
    /// its track.
    SkipBackward,
    /// Search forward, held while pressed.
    SeekForward,
    /// Search backward, held while pressed.
    SeekBackward,
    /// From the firmware: loop in.
    LoopIn,
    /// From the firmware: loop out.
    LoopOut,
    /// From the firmware: reloop / exit.
    Reloop,
    /// A key number not named here.
    Other(u16),
}

impl StagehandKey {
    pub const fn from_u16(v: u16) -> Self {
        match v {
            0x0a => StagehandKey::Quantize,
            0x0b => StagehandKey::Slip,
            0x0c => StagehandKey::Master,
            0x0d => StagehandKey::Sync,
            0x0e => StagehandKey::MasterTempo,
            0x0f => StagehandKey::TempoReset,
            0x14 => StagehandKey::PlayPause,
            0x15 => StagehandKey::Cue,
            0x16 => StagehandKey::Reverse,
            0x17 => StagehandKey::SlipReverse,
            0x18 => StagehandKey::SkipForward,
            0x19 => StagehandKey::SkipBackward,
            0x1a => StagehandKey::SeekForward,
            0x1b => StagehandKey::SeekBackward,
            0x1e => StagehandKey::LoopIn,
            0x1f => StagehandKey::LoopOut,
            0x20 => StagehandKey::Reloop,
            other => StagehandKey::Other(other),
        }
    }

    pub const fn as_u16(self) -> u16 {
        match self {
            StagehandKey::Quantize => 0x0a,
            StagehandKey::Slip => 0x0b,
            StagehandKey::Master => 0x0c,
            StagehandKey::Sync => 0x0d,
            StagehandKey::MasterTempo => 0x0e,
            StagehandKey::TempoReset => 0x0f,
            StagehandKey::PlayPause => 0x14,
            StagehandKey::Cue => 0x15,
            StagehandKey::Reverse => 0x16,
            StagehandKey::SlipReverse => 0x17,
            StagehandKey::SkipForward => 0x18,
            StagehandKey::SkipBackward => 0x19,
            StagehandKey::SeekForward => 0x1a,
            StagehandKey::SeekBackward => 0x1b,
            StagehandKey::LoopIn => 0x1e,
            StagehandKey::LoopOut => 0x1f,
            StagehandKey::Reloop => 0x20,
            StagehandKey::Other(v) => v,
        }
    }
}

impl From<u16> for StagehandKey {
    fn from(v: u16) -> Self {
        Self::from_u16(v)
    }
}

/// Generates a Stagehand command packet (0x07).
///
/// The iPad app's packet to a CDJ-3000 (captured 2026-05-23,
/// `stagehand-allproto-20260523T142615.pcap`, pinned in the tests): the
/// unicast header `03 01 00`, the sender's device number in byte 33 (encoded,
/// see [`encode_stagehand_number`]; this is the byte that looked like a
/// per-command value), the total length at 34, then the body: 16-bit command,
/// 16-bit device number, 16-bit count and `count` entries of 16-bit key,
/// 8-bit kind (0), 8-bit state (1 pressed, 0 released) and 16-bit value (0).
///
/// - `host_device`: the Stagehand device posing as sender
/// - `command`: what the packet is (key events, connect or disconnect)
/// - `key`: for key events, the one key and whether it is pressed
fn make_stagehand_command_packet(
    host_device: &Device,
    command: StagehandCommand,
    key: Option<(StagehandKey, bool)>,
) -> Result<Vec<u8>> {
    let mut packet = vec![0u8; if key.is_none() { 42 } else { 48 }];
    let len = packet.len() as u16;

    // 0-9: magic header
    packet[..10].copy_from_slice(&PROLINK_HEADER);
    // 10: opcode 0x07
    packet[10] = 0x07;
    // 11-29: device name
    packet[11..30].copy_from_slice(&build_unicast_name(&host_device.name));
    // 30-32: unicast header 03 01 00
    packet[30] = 0x03;
    packet[31] = 0x01;
    packet[32] = 0x00;
    // 34-35: packet length
    packet[34..36].copy_from_slice(&len.to_be_bytes());
    // 36-41: command, device number, number of keys
    packet[36..38].copy_from_slice(&command.as_u16().to_be_bytes());
    packet[38..40].copy_from_slice(&u16::from(host_device.id).to_be_bytes());
    packet[40..42].copy_from_slice(&u16::from(key.is_some()).to_be_bytes());
    // 42-47: the key, kind 0, state, value 0
    if let Some((key, press)) = key {
        packet[42..44].copy_from_slice(&key.as_u16().to_be_bytes());
        packet[45] = u8::from(press);
    }

    // 33: our device number, last, since the packet's bytes are in its checksum
    encode_stagehand_number(&mut packet, 33, host_device.id, &host_device.mac_addr)?;

    Ok(packet)
}

/// Generates a Stagehand key packet: one key pressed or released.
///
/// - `host_device`: the Stagehand device posing as sender
/// - `key`: the key number, see [`StagehandKey`]
/// - `press`: whether the action is press (true) or release (false)
///
/// Fails when the host's device number does not fit in seven bits.
pub fn make_stagehand_transport_packet(host_device: &Device, key: impl Into<StagehandKey>, press: bool) -> Result<Vec<u8>> {
    make_stagehand_command_packet(host_device, StagehandCommand::Keys, Some((key.into(), press)))
}

/// Generates the packet that opens (or closes) a Stagehand's control of a
/// player (0x07, 42 bytes). A player ignores key events from a device number
/// that has not sent one.
///
/// - `host_device`: the Stagehand device posing as sender
/// - `connect`: true to connect, false to disconnect
pub fn make_stagehand_connect_packet(host_device: &Device, connect: bool) -> Result<Vec<u8>> {
    let command = if connect { StagehandCommand::Connect } else { StagehandCommand::Disconnect };
    make_stagehand_command_packet(host_device, command, None)
}

/// On-air preference value for [`make_stagehand_pref_write_packet`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnAirPref {
    On,
    Off,
}

/// Preferences a Stagehand write packet can carry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StagehandPreferences {
    pub on_air: Option<OnAirPref>,
    pub quantize: Option<u8>,
}

/// Generates a Stagehand preference write packet (0x6b, 116 bytes).
///
/// As captured from the iPad app (same capture as the transport packet): the
/// unicast header `03 01 00 3a`, the length `0050`, the write flag, then the
/// preference slots.
pub fn make_stagehand_pref_write_packet(host_device: &Device, options: StagehandPreferences) -> Vec<u8> {
    let mut packet = vec![0u8; 116];

    // 0-9: magic header
    packet[..10].copy_from_slice(&PROLINK_HEADER);
    // 10: opcode 0x6b
    packet[10] = 0x6b;
    // 11-29: device name
    packet[11..30].copy_from_slice(&build_unicast_name(&host_device.name));
    // 30-32: unicast header 03 01 00
    packet[30] = 0x03;
    packet[31] = 0x01;
    packet[32] = 0x00;
    // 33: our device number, sent plain
    packet[33] = host_device.id;
    // 34-35: body length 0x0050 (80 bytes)
    packet[34] = 0x00;
    packet[35] = 0x50;
    // 36: transaction flag (0x01 = write)
    packet[36] = 0x01;
    // 44: on_air slot (0x80 = OFF, 0x81 = ON, 0x00 = untouched)
    match options.on_air {
        Some(OnAirPref::On) => packet[44] = 0x81,
        Some(OnAirPref::Off) => packet[44] = 0x80,
        None => {}
    }
    // 60: quantize slot (0x80 | enum_index, e.g. 0x81, 0x82 etc.)
    if let Some(q) = options.quantize {
        packet[60] = 0x80 | q;
    }

    packet
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::DeviceType;
    use crate::virtualcdj::stagehand::decode_stagehand_number;
    use std::net::Ipv4Addr;

    /// The iPad's own MAC is not known, only that the last three bytes of it
    /// sum to 0x36 (mod 128) in every capture below. These sum to 54, 0x36.
    fn host() -> Device {
        Device::new(
            "Stagehand",
            0x3a,
            DeviceType::Stagehand,
            [0xc8, 0x3d, 0xfc, 0x10, 0x12, 0x14],
            Ipv4Addr::new(192, 168, 1, 130),
        )
    }

    fn hex(p: &[u8]) -> String {
        p.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    fn u16_at(p: &[u8], at: usize) -> u16 {
        u16::from_be_bytes([p[at], p[at + 1]])
    }

    // The iPad app's PLAY pair to a CDJ-3000, as captured 2026-05-23
    // (stagehand-allproto-20260523T142615.pcap): 0x0f then 0x14, both
    // pressed. Byte 33 is the app's device number, 0x3a, behind a checksum
    // that changes with every packet.
    const CAPTURED_PLAY_0F: &str =
        "5173707431576d4a4f4c07537461676568616e6400000000000000000000030100f700300000003a0001000f00010000";
    const CAPTURED_PLAY_14: &str =
        "5173707431576d4a4f4c07537461676568616e6400000000000000000000030100e800300000003a0001001400010000";
    // Seek forward released.
    const CAPTURED_SEEK_FORWARD_RELEASE: &str =
        "5173707431576d4a4f4c07537461676568616e6400000000000000000000030100ed00300000003a0001001a00000000";

    #[test]
    fn is_the_ipad_apps_packet_byte_for_byte() {
        assert_eq!(hex(&make_stagehand_transport_packet(&host(), 0x0f, true).unwrap()), CAPTURED_PLAY_0F);
        assert_eq!(hex(&make_stagehand_transport_packet(&host(), 0x14, true).unwrap()), CAPTURED_PLAY_14);
        assert_eq!(hex(&make_stagehand_transport_packet(&host(), 0x1a, false).unwrap()), CAPTURED_SEEK_FORWARD_RELEASE);
    }

    #[test]
    fn carries_the_sender_number_0x3a_behind_the_checksum_in_every_capture() {
        for captured in [CAPTURED_PLAY_0F, CAPTURED_PLAY_14, CAPTURED_SEEK_FORWARD_RELEASE] {
            let packet = unhex(captured);
            assert_eq!(packet[33] & 0x80, 0x80);
            assert_eq!(decode_stagehand_number(&packet, 33, &host().mac_addr), 0x3a);
        }
    }

    /// Built the same way by an independent implementation (the formula, in
    /// Python), from the MAC above.
    #[test]
    fn is_the_play_key_pressed_and_released_then_connect_and_disconnect() {
        assert_eq!(
            hex(&make_stagehand_transport_packet(&host(), StagehandKey::PlayPause, false).unwrap()),
            "5173707431576d4a4f4c07537461676568616e6400000000000000000000030100eb00300000003a0001001400000000"
        );
        assert_eq!(
            hex(&make_stagehand_connect_packet(&host(), true).unwrap()),
            "5173707431576d4a4f4c07537461676568616e64000000000000000000000301008d002a0001003a0000"
        );
        assert_eq!(
            hex(&make_stagehand_connect_packet(&host(), false).unwrap()),
            "5173707431576d4a4f4c07537461676568616e640000000000000000000003010082002a0002003a0000"
        );
    }

    #[test]
    fn builds_the_body_from_command_device_number_and_key_list() {
        let connect = make_stagehand_connect_packet(&host(), true).unwrap();
        assert_eq!(connect.len(), 42);
        assert_eq!(u16_at(&connect, 34), 42);
        assert_eq!(u16_at(&connect, 36), 1); // connect
        assert_eq!(u16_at(&connect, 38), 0x3a);
        assert_eq!(u16_at(&connect, 40), 0); // no keys

        let key = make_stagehand_transport_packet(&host(), StagehandKey::SeekBackward, true).unwrap();
        assert_eq!(u16_at(&key, 34), 48);
        assert_eq!(u16_at(&key, 36), 0); // key events
        assert_eq!(u16_at(&key, 40), 1);
        assert_eq!(u16_at(&key, 42), StagehandKey::SeekBackward.as_u16());
        assert_eq!(key[44], 0);
        assert_eq!(key[45], 1);
    }

    #[test]
    fn transport_packet_layout() {
        let p = make_stagehand_transport_packet(&host(), 0x0f, true).unwrap();
        assert_eq!(p.len(), 48);
        assert_eq!(&p[..10], &PROLINK_HEADER);
        assert_eq!(p[10], 0x07);
        // 19-byte name field, then the unicast header
        assert_eq!(p[11], b'S');
        assert_eq!(p[19], b'd');
        assert_eq!(p[20], 0);
        assert_eq!(&p[30..33], &[0x03, 0x01, 0x00]);
        assert_eq!(decode_stagehand_number(&p, 33, &host().mac_addr), 0x3a);
        assert_eq!(&p[34..36], &[0x00, 0x30]);
        assert_eq!(p[39], 0x3a);
        assert_eq!(p[41], 0x01);
        assert_eq!(p[43], 0x0f);
        assert_eq!(p[45], 0x01);
        assert_eq!(make_stagehand_transport_packet(&host(), 0x1a, false).unwrap()[45], 0x00);
    }

    #[test]
    fn keys_round_trip_through_their_numbers() {
        for n in 0..0x30u16 {
            assert_eq!(StagehandKey::from_u16(n).as_u16(), n);
        }
        assert_eq!(StagehandKey::from(0x14), StagehandKey::PlayPause);
    }

    /// The iPad app switching on-air display ON, same capture.
    const CAPTURED_ON_AIR_ON: &str = "5173707431576d4a4f4c6b537461676568616e64000000000000000000000301003a00500100000000000000810000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000";

    #[test]
    fn pref_write_is_the_ipad_apps_packet_byte_for_byte() {
        let p = make_stagehand_pref_write_packet(&host(), StagehandPreferences { on_air: Some(OnAirPref::On), quantize: None });
        assert_eq!(hex(&p), CAPTURED_ON_AIR_ON);
    }

    #[test]
    fn pref_write_packet_layout() {
        let p =
            make_stagehand_pref_write_packet(&host(), StagehandPreferences { on_air: Some(OnAirPref::On), quantize: Some(2) });
        assert_eq!(p.len(), 116);
        assert_eq!(p[10], 0x6b);
        assert_eq!(p[11], b'S');
        assert_eq!(&p[30..37], &[0x03, 0x01, 0x00, 0x3a, 0x00, 0x50, 0x01]);
        assert_eq!(p[44], 0x81);
        assert_eq!(p[60], 0x82);
        let off =
            make_stagehand_pref_write_packet(&host(), StagehandPreferences { on_air: Some(OnAirPref::Off), quantize: None });
        assert_eq!(off[44], 0x80);
        assert_eq!(off[60], 0x00);
        let none = make_stagehand_pref_write_packet(&host(), StagehandPreferences::default());
        assert_eq!(none[44], 0x00);
    }
}
