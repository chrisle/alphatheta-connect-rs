//! Track metadata lookups.

use crate::db::utils::anlz_loader;
use crate::entities::Track;
use crate::localdb::rekordbox::{load_anlz, AnlzKind};
use crate::localdb::{DatabaseType, LocalDatabase, TrackLookupHint};
use crate::logger::Logger;
use crate::remotedb::queries::MetadataResponse;
use crate::remotedb::{MenuTarget, QueryDescriptor, QueryInterface, RemoteDatabase};
use crate::types::{Device, DeviceId, MediaSlot, TrackType};
use crate::utils::{get_slot_name, get_track_type_name};
use crate::{Error, Result};

/// Options for [`crate::db::Database::get_metadata`].
#[derive(Debug, Clone, PartialEq)]
pub struct Options {
    /// The device to query the track metadata from.
    pub device_id: DeviceId,
    /// The media slot the track is present in.
    pub track_slot: MediaSlot,
    /// The type of track we are querying for.
    pub track_type: TrackType,
    /// The track id to retrieve metadata for.
    pub track_id: u32,
    /// The track's BPM as the player reports it in its status packet, when
    /// known. Used to check that the local database row for `track_id` is
    /// really the track the player is showing (see
    /// [`LocalDatabase::find_track`]).
    pub track_bpm: Option<f64>,
}

/// Why a local database lookup produced no track.
///
/// `via_local` used to answer both cases with a bare null, so a metadata
/// failure in the field was indistinguishable from a slot that never
/// hydrated — the reason NP3-361 could not be diagnosed from the logs a user
/// sent in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalMiss {
    /// No rekordbox database is loaded for that device slot.
    NoDatabase,
    /// The database is loaded, but holds no track with that id.
    TrackAbsent,
}

/// The outcome of a local database metadata lookup.
#[derive(Debug, Clone, PartialEq)]
pub struct LocalResult {
    pub track: Option<Track>,
    pub miss: Option<LocalMiss>,
    /// Set when the slot had to switch to its other database format to
    /// answer: the format it is now served from.
    pub switched_to: Option<DatabaseType>,
}

/// The longest a single item is allowed to run in a blank-metadata report, so
/// one oversized field cannot swamp the log line.
const MAX_ITEM_REPORT_LENGTH: usize = 200;

/// Explain a remote lookup that came back with neither a title nor an
/// artist: what the player was asked, how many items it sent, and each item's
/// type and fields as they arrived. A player that files a track under an
/// unfamiliar slot can answer this way (NP3-416), and without the raw items
/// there is no telling an empty answer from one we do not know how to read.
pub fn describe_blank_metadata(opts: &Options, response: Option<&MetadataResponse>, track_info: &str) -> String {
    let slot_name = match opts.track_slot {
        MediaSlot::Other(_) => "unknown".to_string(),
        slot => get_slot_name(slot),
    };
    let type_name = match opts.track_type {
        TrackType::Other(_) => "unknown".to_string(),
        t => get_track_type_name(t),
    };

    let items = match response {
        None => "no response recorded".to_string(),
        Some(response) => {
            let mut parts = vec![format!("{} of {} item(s) received", response.items.len(), response.items_available)];
            parts.extend(response.items.iter().map(|item| {
                let report = format!("0x{:04x} {}", item.item_type.as_u32(), item.fields_json());
                if report.chars().count() > MAX_ITEM_REPORT_LENGTH {
                    format!("{}…", report.chars().take(MAX_ITEM_REPORT_LENGTH).collect::<String>())
                } else {
                    report
                }
            }));
            parts.join("; ")
        }
    };

    format!(
        "Device {} answered the metadata query for track {} (slot {} {slot_name}, type {} {type_name}) with no title or artist: {items}; track info: {track_info}",
        opts.device_id,
        opts.track_id,
        opts.track_slot.as_u8(),
        opts.track_type.as_u8(),
    )
}

pub async fn via_remote(remote: &RemoteDatabase, opts: &Options, logger: &dyn Logger) -> Result<Option<Track>> {
    let Some(conn) = remote.get(opts.device_id).await? else {
        return Ok(None);
    };
    via_query(&conn, opts, logger).await.map(Some)
}

/// The remote lookup on a connection already open to the device.
async fn via_query(conn: &QueryInterface, opts: &Options, logger: &dyn Logger) -> Result<Track> {
    let descriptor = QueryDescriptor { track_slot: opts.track_slot, track_type: opts.track_type, menu_target: MenuTarget::Main };

    let is_unanalyzed = matches!(opts.track_type, TrackType::Unanalyzed | TrackType::AudioCd);
    let is_streaming = opts.track_type == TrackType::Streaming;
    let skip_local_file_lookups = is_unanalyzed || is_streaming;

    // Unanalyzed tracks use GetGenericMetadata (reads ID3 tags from the audio
    // file). Streaming tracks (Beatport) use the regular GetMetadata query.
    let (mut track, response) = if is_unanalyzed {
        (conn.get_generic_metadata(&descriptor, opts.track_id).await?, None)
    } else {
        let (track, response) = conn.get_metadata_with_response(&descriptor, opts.track_id).await?;
        (track, Some(response))
    };

    // Try to get file path — for streaming tracks this returns the Beatport
    // track ID (e.g. "/26883657.m4a") which we use for Beatport API lookups
    let mut track_info_error = None;
    match conn.get_track_info(&descriptor, opts.track_id).await {
        Ok(path) => track.file_path = path,
        Err(e) if skip_local_file_lookups => track_info_error = Some(e.to_string()),
        Err(e) => return Err(e),
    }

    let artist_blank = track.artist.as_ref().is_none_or(|a| a.name.trim().is_empty());
    if track.title.trim().is_empty() && artist_blank {
        let track_info = match &track_info_error {
            None => serde_json::to_string(&track.file_path).unwrap_or_default(),
            Some(e) => format!("failed ({e})"),
        };
        logger.warn(&describe_blank_metadata(opts, response.as_ref(), &track_info));
    }

    // Beat grid is only available for analyzed local tracks
    if !skip_local_file_lookups {
        track.beat_grid = Some(conn.get_beatgrid(&descriptor, opts.track_id).await?);
    }

    Ok(track)
}

pub async fn via_local(local: &LocalDatabase, device: &Device, opts: &Options) -> Result<LocalResult> {
    if !opts.track_slot.is_database_slot() {
        return Err(Error::State("Expected USB or SD slot for local database query".into()));
    }

    let lookup =
        local.find_track(opts.device_id, opts.track_slot, opts.track_id, TrackLookupHint { track_bpm: opts.track_bpm }).await?;
    if lookup.adapter.is_none() {
        return Ok(LocalResult { track: None, miss: Some(LocalMiss::NoDatabase), switched_to: None });
    }

    let Some(mut track) = lookup.track else {
        return Ok(LocalResult { track: None, miss: Some(LocalMiss::TrackAbsent), switched_to: None });
    };

    let loader = anlz_loader(device, opts.track_slot);
    let anlz = match &track.analyze_path {
        Some(path) => load_anlz(path, AnlzKind::Dat, &loader).await?,
        None => Default::default(),
    };

    track.beat_grid = anlz.dat.beat_grid;
    track.waveform_hd = None;

    Ok(LocalResult { track: Some(track), miss: None, switched_to: lookup.switched_to })
}

#[cfg(test)]
mod tests {
    //! These tests replay a player's remotedb answers as raw wire bytes
    //! through a real `Connection`, so every item goes through the same
    //! parsing a live player's response does.
    //!
    //! Slot 15 is what an XDJ-AZ reported for direct Beatport Streaming in
    //! NP3-416. Its 0x0099 item carries the title and artist together.

    use super::*;
    use crate::remotedb::fields::Field;
    use crate::remotedb::message::{data_request, response_type as response, Message, MessageType};
    use crate::remotedb::Connection;
    use crate::types::DeviceType;
    use std::net::Ipv4Addr;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    const XDJ_AZ_STREAMING_SLOT: MediaSlot = MediaSlot::Other(0x0f);

    #[derive(Default)]
    struct Recording(Mutex<Vec<String>>);

    impl Logger for Recording {
        fn trace(&self, _: &str) {}
        fn debug(&self, _: &str) {}
        fn info(&self, _: &str) {}
        fn warn(&self, msg: &str) {
            self.0.lock().unwrap().push(msg.to_string());
        }
        fn error(&self, _: &str) {}
    }

    fn success(request: MessageType, items_available: u32) -> Message {
        Message::new(response::SUCCESS, vec![Field::UInt32(u32::from(request)), Field::UInt32(items_available)])
    }

    fn menu_item(item_type: u32, label1: &str, label2: &str, main_id: u32) -> Message {
        let len = |s: &str| Field::UInt32(((s.encode_utf16().count() + 1) * 2) as u32);
        Message::new(
            response::MENU_ITEM,
            vec![
                Field::UInt32(0),
                Field::UInt32(main_id),
                len(label1),
                Field::String(label1.into()),
                len(label2),
                Field::String(label2.into()),
                Field::UInt32(item_type),
                Field::UInt32(0),
                Field::UInt32(0),
                Field::UInt32(0),
                Field::UInt32(0),
                Field::UInt32(0),
            ],
        )
    }

    /// A full menu answer: the success header, then the items in one page.
    fn menu(request: MessageType, items: Vec<Message>) -> Vec<Message> {
        if items.is_empty() {
            return vec![success(request, 0)];
        }
        let mut out = vec![success(request, items.len() as u32), Message::new(response::MENU_HEADER, vec![])];
        out.extend(items);
        out.push(Message::new(response::MENU_FOOTER, vec![]));
        out
    }

    /// A query interface whose connection to the player replays `responses`
    /// in order, byte for byte.
    async fn replaying(responses: Vec<Message>) -> QueryInterface {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            for m in &responses {
                socket.write_all(&m.to_bytes()).await.unwrap();
            }
            // Swallow the requests until the client goes away.
            let mut sink = vec![0u8; 1024];
            while matches!(socket.read(&mut sink).await, Ok(n) if n > 0) {}
        });
        let socket = TcpStream::connect(addr).await.unwrap();
        let player = Device::new("XDJ-AZ", 1, DeviceType::Cdj, [0; 6], Ipv4Addr::LOCALHOST);
        let host = Device::new("ProLink-Connect", 2, DeviceType::Cdj, [0; 6], Ipv4Addr::LOCALHOST);
        QueryInterface::new(Arc::new(Connection::new(player, socket)), Arc::new(tokio::sync::Mutex::new(())), host)
    }

    fn streaming_track() -> Options {
        Options {
            device_id: 1,
            track_slot: XDJ_AZ_STREAMING_SLOT,
            track_type: TrackType::Streaming,
            track_id: 119,
            track_bpm: None,
        }
    }

    fn wire(parts: [Vec<Message>; 2]) -> Vec<Message> {
        parts.into_iter().flatten().collect()
    }

    #[tokio::test]
    async fn reports_that_the_player_sent_no_items_at_all() {
        let conn = replaying(wire([menu(data_request::GET_METADATA, vec![]), menu(data_request::GET_TRACK_INFO, vec![])])).await;
        let logger = Recording::default();

        let track = via_query(&conn, &streaming_track(), &logger).await.unwrap();

        assert_eq!(track.title, "");
        assert!(track.artist.is_none());
        let warnings = logger.0.lock().unwrap().clone();
        assert_eq!(
            warnings,
            vec![
                "Device 1 answered the metadata query for track 119 (slot 15 unknown, type 6 streaming) with no title or \
                 artist: 0 of 0 item(s) received; track info: failed (remotedb: Player sent no file path (0 item(s) \
                 available))"
            ]
        );
    }

    #[tokio::test]
    async fn uses_native_streaming_title_and_artist_metadata() {
        let conn = replaying(wire([
            menu(data_request::GET_METADATA, vec![menu_item(0x0099, "Dancing", "Bittermind", 0), menu_item(0x000b, "", "", 300)]),
            menu(data_request::GET_TRACK_INFO, vec![]),
        ]))
        .await;
        let logger = Recording::default();

        let track = via_query(&conn, &streaming_track(), &logger).await.unwrap();

        assert_eq!(track.title, "Dancing");
        assert_eq!(track.artist.map(|a| a.name).as_deref(), Some("Bittermind"));
        assert_eq!(track.duration, 300.0);
        assert!(logger.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn shortens_an_oversized_item_so_the_report_stays_readable() {
        let conn = replaying(wire([
            menu(data_request::GET_METADATA, vec![menu_item(0x009a, &"x".repeat(500), "", 0)]),
            menu(data_request::GET_TRACK_INFO, vec![]),
        ]))
        .await;
        let logger = Recording::default();

        via_query(&conn, &streaming_track(), &logger).await.unwrap();

        let report = logger.0.lock().unwrap()[0].clone();
        let item = report.split("; ").nth(1).unwrap();
        assert_eq!(item.chars().count(), 201);
        assert!(item.ends_with('…'));
    }

    #[tokio::test]
    async fn reads_the_title_artist_and_beatport_path_without_reporting_anything() {
        let conn = replaying(wire([
            menu(
                data_request::GET_METADATA,
                vec![menu_item(0x0004, "Automatic Love", "", 2), menu_item(0x0007, "Fury Weekend", "", 7)],
            ),
            menu(data_request::GET_TRACK_INFO, vec![menu_item(0x0000, "/26883657.m4a", "", 0)]),
        ]))
        .await;
        let logger = Recording::default();
        let opts = Options { track_slot: MediaSlot::Beatport, track_id: 2, ..streaming_track() };

        let track = via_query(&conn, &opts, &logger).await.unwrap();

        assert_eq!(track.title, "Automatic Love");
        assert_eq!(track.artist.map(|a| a.name).as_deref(), Some("Fury Weekend"));
        assert_eq!(track.file_path, "/26883657.m4a");
        assert!(logger.0.lock().unwrap().is_empty());
    }
}
