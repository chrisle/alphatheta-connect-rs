//! The Load Track command.

use crate::constants::PROLINK_HEADER;
use crate::types::{Device, DeviceId, MediaSlot, TrackType};
use crate::utils::build_name;

/// Where the track a Load Track command names lives: the device holding the
/// media, its slot, and the track type as the player's status reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadSource {
    pub device_id: DeviceId,
    pub slot: MediaSlot,
    /// Defaults to [`TrackType::Rb`].
    pub track_type: Option<TrackType>,
}

/// Byte length of a Load Track command.
pub const LOAD_TRACK_LENGTH: usize = 0x58;

/// Generates the Load Track command (0x19, 88 bytes), unicast to a player's
/// status port.
///
/// Byte for byte what rekordbox 7.2 sends a CDJ-3000 (captured 2026-09-13 and
/// verified live on two CDJ-3000s): the status-style header with a 20-byte
/// name, `01 01`, our device number, the length `0034` of what follows, our
/// number again, then the source device, slot and track type, the track ID
/// big-endian, `32` at 0x33, the destination player counted from zero at
/// 0x40, and `32` at 0x4b.
///
/// A player only honours the command from the address its keep-alives
/// announced and from port 50002.
pub fn make_load_track_packet(host_device: &Device, device: &Device, track_id: u32, source: LoadSource) -> Vec<u8> {
    let mut packet = vec![0u8; LOAD_TRACK_LENGTH];

    // 0-9: magic header
    packet[..10].copy_from_slice(&PROLINK_HEADER);
    // 10: kind 0x19
    packet[10] = 0x19;
    // 11-30: device name (20 bytes)
    packet[11..31].copy_from_slice(&build_name(host_device));
    // 31-35: 01, subtype 01, our number, then the length 0x0034 of what follows
    packet[31] = 0x01;
    packet[32] = 0x01;
    packet[33] = host_device.id;
    packet[34] = 0x00;
    packet[35] = 0x34;
    // 36: our number again
    packet[36] = host_device.id;
    // 40-42: the source device, its slot and the track type
    packet[40] = source.device_id;
    packet[41] = source.slot.as_u8();
    packet[42] = source.track_type.unwrap_or(TrackType::Rb).as_u8();
    // 44-47: the track ID, big-endian
    packet[44..48].copy_from_slice(&track_id.to_be_bytes());
    packet[0x33] = 0x32;
    // 0x40: the player to load onto, counted from zero; a player accepts the
    // command by address regardless
    packet[0x40] = device.id.saturating_sub(1);
    packet[0x4b] = 0x32;

    packet
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::DeviceType;
    use std::net::Ipv4Addr;

    fn hex(p: &[u8]) -> String {
        p.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn rekordbox() -> Device {
        Device::new("rekordbox", 17, DeviceType::Rekordbox, [0; 6], Ipv4Addr::new(192, 168, 1, 14))
    }

    fn player(id: DeviceId) -> Device {
        Device::new("CDJ-3000", id, DeviceType::Cdj, [0; 6], Ipv4Addr::new(192, 168, 1, id))
    }

    /// rekordbox 7.2.11 loading two tracks of its library (device 17, the
    /// rekordbox slot) onto players 1 and 2, captured 2026-09-13 on real
    /// CDJ-3000s.
    #[test]
    fn is_rekordboxs_command_byte_for_byte() {
        let library = LoadSource { device_id: 17, slot: MediaSlot::Rb, track_type: Some(TrackType::Rb) };
        assert_eq!(
            hex(&make_load_track_packet(&rekordbox(), &player(1), 19_925_719, library)),
            "5173707431576d4a4f4c1972656b6f7264626f7800000000000000000000000101110034110000001104010001300ad700000032000000000000000000000000000000000000000000000032000000000000000000000000"
        );
        assert_eq!(
            hex(&make_load_track_packet(&rekordbox(), &player(2), 73_561_055, library)),
            "5173707431576d4a4f4c1972656b6f7264626f78000000000000000000000001011100341100000011040100046273df00000032000000000000000000000000010000000000000000000032000000000000000000000000"
        );
    }

    #[test]
    fn names_another_source_and_defaults_the_track_type_to_rekordbox() {
        let stagehand = Device { id: 150, name: "Stagehand".into(), device_type: DeviceType::Stagehand, ..rekordbox() };
        let packet = make_load_track_packet(
            &stagehand,
            &player(1),
            0x1234_5678,
            LoadSource { device_id: 2, slot: MediaSlot::Usb, track_type: None },
        );
        assert_eq!(packet.len(), 88);
        assert_eq!(packet[33], 150);
        assert_eq!(packet[36], 150);
        assert_eq!(packet[40], 2);
        assert_eq!(packet[41], MediaSlot::Usb.as_u8());
        assert_eq!(packet[42], TrackType::Rb.as_u8());
        assert_eq!(&packet[44..48], &[0x12, 0x34, 0x56, 0x78]);
        assert_eq!(packet[0x40], 0);
    }
}
