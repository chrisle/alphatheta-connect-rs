//! Announce packet parsing.

use std::net::Ipv4Addr;

use crate::constants::has_prolink_header;
use crate::types::{Device, DeviceType};
use crate::utils::string_from_nul_padded;
use crate::Result;

/// Converts a stage-3 Pro DJ Link announce (0x06) to a device object.
///
/// Returns `Ok(None)` for foreign traffic and incomplete announces. It never
/// fails; the `Result` is kept so existing callers do not break.
pub fn device_from_packet(packet: &[u8]) -> Result<Option<Device>> {
    if !has_prolink_header(packet) {
        return Ok(None);
    }

    if packet.get(0x0a) != Some(&0x06) {
        return Ok(None);
    }

    // The device type at 0x34 is the last byte needed to populate the device.
    if packet.len() < 0x35 {
        return Ok(None);
    }

    let name = string_from_nul_padded(&packet[0x0c..0x0c + 20]);

    let mut mac_addr = [0u8; 6];
    mac_addr.copy_from_slice(&packet[0x26..0x26 + 6]);

    let ip = Ipv4Addr::from(u32::from_be_bytes([packet[0x2c], packet[0x2d], packet[0x2e], packet[0x2f]]));

    Ok(Some(Device { name, id: packet[0x24], device_type: DeviceType::from_u8(packet[0x34]), mac_addr, ip, last_active: None }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::PROLINK_HEADER;

    const ANNOUNCE: &[u8] = include_bytes!("../../tests/data/announce-cdj-2.dat");

    #[test]
    fn ignores_packets_without_the_prolink_header() {
        assert!(device_from_packet(&[]).unwrap().is_none());
        assert!(device_from_packet(b"not a prolink packet").unwrap().is_none());
        let mut shifted = vec![0x00];
        shifted.extend_from_slice(&PROLINK_HEADER);
        shifted.push(0x06);
        assert!(device_from_packet(&shifted).unwrap().is_none());
    }

    #[test]
    fn only_handles_announce_packets() {
        let mut packet = ANNOUNCE.to_vec();
        packet[0x0a] = 0x05;
        assert!(device_from_packet(&packet).unwrap().is_none());
    }

    #[test]
    fn ignores_truncated_announce_packets() {
        for length in 0..0x35 {
            assert!(device_from_packet(&ANNOUNCE[..length]).unwrap().is_none(), "length {length}");
        }
    }

    #[test]
    fn handles_a_real_announce_packet() {
        let device = device_from_packet(ANNOUNCE).unwrap().unwrap();
        assert_eq!(device.id, 2);
        assert_eq!(device.device_type, DeviceType::Cdj);
        assert_eq!(device.name, "CDJ-2000nexus");
        assert_eq!(device.ip, Ipv4Addr::new(10, 0, 0, 207));
        assert_eq!(device.mac_addr, [116, 94, 28, 87, 130, 216]);
        assert_eq!(device_from_packet(&ANNOUNCE[..0x35]).unwrap(), Some(device));
    }
}
