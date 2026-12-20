//! Menu items: the rows a menu render returns.

use crate::remotedb::fields::Field;

/// Item types associated to the MenuItem message type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ItemType {
    Path,
    Folder,
    AlbumTitle,
    Disc,
    TrackTitle,
    Genre,
    Artist,
    Playlist,
    Rating,
    Duration,
    Tempo,
    Label,
    Key,
    BitRate,
    Year,
    Comment,
    HistoryPlaylist,
    OriginalArtist,
    Remixer,
    DateAdded,
    Unknown01,
    Unknown02,
    ColorNone,
    ColorPink,
    ColorRed,
    ColorOrange,
    ColorYellow,
    ColorGreen,
    ColorAqua,
    ColorBlue,
    ColorPurple,
    MenuGenre,
    MenuArtist,
    MenuAlbum,
    MenuTrack,
    MenuPlaylist,
    MenuBPM,
    MenuRating,
    MenuYear,
    MenuRemixer,
    MenuLabel,
    MenuOriginal,
    MenuKey,
    MenuColor,
    MenuFolder,
    MenuSearch,
    MenuTime,
    MenuBit,
    MenuFilename,
    MenuHistory,
    /// Native streaming players return the track title and artist together
    /// in this otherwise undocumented item instead of the normal
    /// 0x0004/0x0007 pair. Observed from direct Beatport streaming (NP3-591).
    StreamingTrackMetadata,
    MenuAll,
    TrackTitleAlbum,
    TrackTitleGenre,
    TrackTitleArtist,
    TrackTitleRating,
    TrackTitleTime,
    TrackTitleBPM,
    TrackTitleLabel,
    TrackTitleKey,
    TrackTitleBitRate,
    TrackTitleColor,
    TrackTitleComment,
    TrackTitleOriginalArtist,
    TrackTitleRemixer,
    TrackTitleDJPlayCount,
    MenuTrackTitleDateAdded,
    /// An item type this crate does not know.
    Other(u32),
}

impl ItemType {
    pub const fn from_u32(v: u32) -> Self {
        match v {
            0x0000 => ItemType::Path,
            0x0001 => ItemType::Folder,
            0x0002 => ItemType::AlbumTitle,
            0x0003 => ItemType::Disc,
            0x0004 => ItemType::TrackTitle,
            0x0006 => ItemType::Genre,
            0x0007 => ItemType::Artist,
            0x0008 => ItemType::Playlist,
            0x000a => ItemType::Rating,
            0x000b => ItemType::Duration,
            0x000d => ItemType::Tempo,
            0x000e => ItemType::Label,
            0x000f => ItemType::Key,
            0x0010 => ItemType::BitRate,
            0x0011 => ItemType::Year,
            0x0023 => ItemType::Comment,
            0x0024 => ItemType::HistoryPlaylist,
            0x0028 => ItemType::OriginalArtist,
            0x0029 => ItemType::Remixer,
            0x002e => ItemType::DateAdded,
            0x002f => ItemType::Unknown01,
            0x002a => ItemType::Unknown02,
            0x0013 => ItemType::ColorNone,
            0x0014 => ItemType::ColorPink,
            0x0015 => ItemType::ColorRed,
            0x0016 => ItemType::ColorOrange,
            0x0017 => ItemType::ColorYellow,
            0x0018 => ItemType::ColorGreen,
            0x0019 => ItemType::ColorAqua,
            0x001a => ItemType::ColorBlue,
            0x001b => ItemType::ColorPurple,
            0x0080 => ItemType::MenuGenre,
            0x0081 => ItemType::MenuArtist,
            0x0082 => ItemType::MenuAlbum,
            0x0083 => ItemType::MenuTrack,
            0x0084 => ItemType::MenuPlaylist,
            0x0085 => ItemType::MenuBPM,
            0x0086 => ItemType::MenuRating,
            0x0087 => ItemType::MenuYear,
            0x0088 => ItemType::MenuRemixer,
            0x0089 => ItemType::MenuLabel,
            0x008a => ItemType::MenuOriginal,
            0x008b => ItemType::MenuKey,
            0x008e => ItemType::MenuColor,
            0x0090 => ItemType::MenuFolder,
            0x0091 => ItemType::MenuSearch,
            0x0092 => ItemType::MenuTime,
            0x0093 => ItemType::MenuBit,
            0x0094 => ItemType::MenuFilename,
            0x0095 => ItemType::MenuHistory,
            0x0099 => ItemType::StreamingTrackMetadata,
            0x00a0 => ItemType::MenuAll,
            0x0204 => ItemType::TrackTitleAlbum,
            0x0604 => ItemType::TrackTitleGenre,
            0x0704 => ItemType::TrackTitleArtist,
            0x0a04 => ItemType::TrackTitleRating,
            0x0b04 => ItemType::TrackTitleTime,
            0x0d04 => ItemType::TrackTitleBPM,
            0x0e04 => ItemType::TrackTitleLabel,
            0x0f04 => ItemType::TrackTitleKey,
            0x1004 => ItemType::TrackTitleBitRate,
            0x1a04 => ItemType::TrackTitleColor,
            0x2304 => ItemType::TrackTitleComment,
            0x2804 => ItemType::TrackTitleOriginalArtist,
            0x2904 => ItemType::TrackTitleRemixer,
            0x2a04 => ItemType::TrackTitleDJPlayCount,
            0x2e04 => ItemType::MenuTrackTitleDateAdded,
            other => ItemType::Other(other),
        }
    }

    /// The item type's number on the wire.
    pub const fn as_u32(self) -> u32 {
        match self {
            ItemType::Path => 0x0000,
            ItemType::Folder => 0x0001,
            ItemType::AlbumTitle => 0x0002,
            ItemType::Disc => 0x0003,
            ItemType::TrackTitle => 0x0004,
            ItemType::Genre => 0x0006,
            ItemType::Artist => 0x0007,
            ItemType::Playlist => 0x0008,
            ItemType::Rating => 0x000a,
            ItemType::Duration => 0x000b,
            ItemType::Tempo => 0x000d,
            ItemType::Label => 0x000e,
            ItemType::Key => 0x000f,
            ItemType::BitRate => 0x0010,
            ItemType::Year => 0x0011,
            ItemType::Comment => 0x0023,
            ItemType::HistoryPlaylist => 0x0024,
            ItemType::OriginalArtist => 0x0028,
            ItemType::Remixer => 0x0029,
            ItemType::DateAdded => 0x002e,
            ItemType::Unknown01 => 0x002f,
            ItemType::Unknown02 => 0x002a,
            ItemType::ColorNone => 0x0013,
            ItemType::ColorPink => 0x0014,
            ItemType::ColorRed => 0x0015,
            ItemType::ColorOrange => 0x0016,
            ItemType::ColorYellow => 0x0017,
            ItemType::ColorGreen => 0x0018,
            ItemType::ColorAqua => 0x0019,
            ItemType::ColorBlue => 0x001a,
            ItemType::ColorPurple => 0x001b,
            ItemType::MenuGenre => 0x0080,
            ItemType::MenuArtist => 0x0081,
            ItemType::MenuAlbum => 0x0082,
            ItemType::MenuTrack => 0x0083,
            ItemType::MenuPlaylist => 0x0084,
            ItemType::MenuBPM => 0x0085,
            ItemType::MenuRating => 0x0086,
            ItemType::MenuYear => 0x0087,
            ItemType::MenuRemixer => 0x0088,
            ItemType::MenuLabel => 0x0089,
            ItemType::MenuOriginal => 0x008a,
            ItemType::MenuKey => 0x008b,
            ItemType::MenuColor => 0x008e,
            ItemType::MenuFolder => 0x0090,
            ItemType::MenuSearch => 0x0091,
            ItemType::MenuTime => 0x0092,
            ItemType::MenuBit => 0x0093,
            ItemType::MenuFilename => 0x0094,
            ItemType::MenuHistory => 0x0095,
            ItemType::StreamingTrackMetadata => 0x0099,
            ItemType::MenuAll => 0x00a0,
            ItemType::TrackTitleAlbum => 0x0204,
            ItemType::TrackTitleGenre => 0x0604,
            ItemType::TrackTitleArtist => 0x0704,
            ItemType::TrackTitleRating => 0x0a04,
            ItemType::TrackTitleTime => 0x0b04,
            ItemType::TrackTitleBPM => 0x0d04,
            ItemType::TrackTitleLabel => 0x0e04,
            ItemType::TrackTitleKey => 0x0f04,
            ItemType::TrackTitleBitRate => 0x1004,
            ItemType::TrackTitleColor => 0x1a04,
            ItemType::TrackTitleComment => 0x2304,
            ItemType::TrackTitleOriginalArtist => 0x2804,
            ItemType::TrackTitleRemixer => 0x2904,
            ItemType::TrackTitleDJPlayCount => 0x2a04,
            ItemType::MenuTrackTitleDateAdded => 0x2e04,
            ItemType::Other(v) => v,
        }
    }

    /// True for the nine colour item types.
    pub const fn is_color(self) -> bool {
        matches!(
            self,
            ItemType::ColorNone
                | ItemType::ColorPink
                | ItemType::ColorRed
                | ItemType::ColorOrange
                | ItemType::ColorYellow
                | ItemType::ColorGreen
                | ItemType::ColorAqua
                | ItemType::ColorBlue
                | ItemType::ColorPurple
        )
    }
}

/// A menu item, the structured intermediate object upstream builds from the
/// 12 item arguments. Typed accessors give the per-type meaning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub item_type: ItemType,
    /// Parent ID, such as an artist for a track item.
    pub parent_id: u32,
    /// Main ID, such as rekordbox for a track item.
    pub main_id: u32,
    /// Label 1 main text.
    pub label1: String,
    /// Label 2 (secondary text, e.g. artist name for playlist entries).
    pub label2: String,
    /// Only holds artwork ID?
    pub artwork_id: u32,
}

impl Item {
    /// The generic `{id, name}` shape (albums, artists, genres, labels, keys,
    /// colors, folders, playlists, ...).
    pub fn id(&self) -> u32 {
        self.main_id
    }

    pub fn name(&self) -> &str {
        &self.label1
    }

    /// Track title items.
    pub fn title(&self) -> &str {
        &self.label1
    }

    /// Path items.
    pub fn path(&self) -> &str {
        &self.label1
    }

    /// Comment items.
    pub fn comment(&self) -> &str {
        &self.label1
    }

    /// BitRate items.
    pub fn bitrate(&self) -> u32 {
        self.main_id
    }

    /// Year items.
    pub fn year(&self) -> Option<u32> {
        self.label1.trim().parse().ok()
    }

    /// Rating items.
    pub fn rating(&self) -> u32 {
        self.main_id
    }

    /// Tempo items.
    pub fn bpm(&self) -> f64 {
        f64::from(self.main_id) / 100.0
    }

    /// Duration items (seconds).
    pub fn duration(&self) -> u32 {
        self.main_id
    }

    /// A `{id, name}` entity of any of the id/name kinds.
    pub fn id_name(&self) -> (u32, String) {
        (self.main_id, self.label1.clone())
    }

    /// Streaming metadata items: the artist, carried in label 2.
    pub fn artist(&self) -> &str {
        &self.label2
    }

    /// The item's fields as upstream's item transformer shapes them, as a
    /// JSON object without the type: `{"id":…,"name":…}` for the id/name
    /// kinds, `{"title":…,"artist":…}` for streaming metadata, and the raw
    /// item data for the kinds upstream keeps as they came.
    pub fn fields_json(&self) -> String {
        use serde_json::{json, Value};
        let id_name = || json!({ "id": self.main_id, "name": self.label1 });
        let fields: Vec<(&str, Value)> = match self.item_type {
            ItemType::Path => vec![("path", json!(self.label1))],
            ItemType::TrackTitle => {
                vec![("id", json!(self.main_id)), ("title", json!(self.label1)), ("artworkId", json!(self.artwork_id))]
            }
            ItemType::StreamingTrackMetadata => vec![("title", json!(self.label1)), ("artist", json!(self.label2))],
            ItemType::BitRate => vec![("bitrate", json!(self.main_id))],
            ItemType::Comment => vec![("comment", json!(self.label1))],
            ItemType::Year => vec![("year", self.year().map_or(Value::Null, |y| json!(y)))],
            ItemType::Rating => vec![("rating", json!(self.main_id))],
            ItemType::Tempo => vec![("bpm", json!(self.bpm()))],
            ItemType::Duration => vec![("duration", json!(self.main_id))],
            t if t.is_color()
                || matches!(
                    t,
                    ItemType::AlbumTitle
                        | ItemType::Artist
                        | ItemType::Genre
                        | ItemType::Label
                        | ItemType::Key
                        | ItemType::OriginalArtist
                        | ItemType::Remixer
                        | ItemType::Folder
                        | ItemType::Playlist
                ) =>
            {
                return id_name().to_string();
            }
            _ => vec![
                ("parentId", json!(self.parent_id)),
                ("mainId", json!(self.main_id)),
                ("label1", json!(self.label1)),
                ("label2", json!(self.label2)),
                ("artworkId", json!(self.artwork_id)),
            ],
        };
        let body: Vec<String> = fields.iter().map(|(k, v)| format!("{}:{v}", json!(k))).collect();
        format!("{{{}}}", body.join(","))
    }
}

/// Translate a list of fields for an item response into a structured item.
pub fn fields_to_item(args: &[Field]) -> Item {
    let num = |i: usize| args.get(i).and_then(Field::as_number).unwrap_or(0);
    let s = |i: usize| args.get(i).and_then(Field::as_str).unwrap_or("").to_string();

    let raw_type = num(6);
    let item_type = ItemType::from_u32(raw_type);
    // There may be an item type we're not aware of yet. Its raw fields are
    // kept so whoever reads the response can still see what the player sent.
    if let ItemType::Other(t) = item_type {
        tracing::warn!(target: "alphatheta_connect", "No item transformer registered for item type {t}");
    }

    Item { item_type, parent_id: num(0), main_id: num(1), label1: s(3), label2: s(5), artwork_id: num(8) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(raw: u32) -> Item {
        Item {
            item_type: ItemType::from_u32(raw),
            parent_id: 1,
            main_id: 2,
            label1: "Dancing".into(),
            label2: "Bittermind".into(),
            artwork_id: 3,
        }
    }

    #[test]
    fn item_types_round_trip_through_their_numbers() {
        for raw in 0..0x3000u32 {
            assert_eq!(ItemType::from_u32(raw).as_u32(), raw);
        }
        assert_eq!(ItemType::from_u32(0x0099), ItemType::StreamingTrackMetadata);
    }

    #[test]
    fn fields_are_shaped_like_upstreams_items() {
        assert_eq!(item(0x0099).fields_json(), r#"{"title":"Dancing","artist":"Bittermind"}"#);
        assert_eq!(item(0x0007).fields_json(), r#"{"id":2,"name":"Dancing"}"#);
        assert_eq!(item(0x0004).fields_json(), r#"{"id":2,"title":"Dancing","artworkId":3}"#);
        assert_eq!(item(0x000b).fields_json(), r#"{"duration":2}"#);
        assert_eq!(
            item(0x009a).fields_json(),
            r#"{"parentId":1,"mainId":2,"label1":"Dancing","label2":"Bittermind","artworkId":3}"#
        );
    }
}
