//! The remote database: querying the database service running on rekordbox
//! and the CDJs themselves over TCP.

pub mod constants;
pub mod fields;
pub mod message;
pub mod queries;
pub mod utils;

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex;

use crate::devices::DeviceManager;
use crate::entities::{CueAndLoop, Track};
use crate::types::{device_snapshot, Device, DeviceId, DeviceType, MediaSlot, SharedDevice, TrackType};
use crate::virtualcdj::device_id::{pick_remote_db_query_id, QueryIdDeviceLike, REMOTEDB_MAX_DEVICE_ID};
use crate::{Error, Result};

use constants::REMOTEDB_SERVER_QUERY_PORT;
use fields::{read_field, Field, FieldType};
use message::{control_request, response_type as response, Message, MessageType};

pub use queries::PlaylistResult;

/// How long the initial TCP connect and handshake may take.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(10_000);

/// Menu target specifies where a menu should be "rendered". This differs
/// based on the request being made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MenuTarget {
    Main,
}

impl MenuTarget {
    pub const fn as_u8(self) -> u8 {
        match self {
            MenuTarget::Main => 0x01,
        }
    }
}

/// Used to specify where to lookup data when making queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct QueryDescriptor {
    pub menu_target: MenuTarget,
    pub track_slot: MediaSlot,
    pub track_type: TrackType,
}

/// Used internally when making queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookupDescriptor {
    pub menu_target: MenuTarget,
    pub track_slot: MediaSlot,
    pub track_type: TrackType,
    pub target_device: Device,
    pub host_device: Device,
}

/// Queries the remote device for the port that the remote database server is
/// listening on for requests.
pub async fn get_remote_db_server_port(device_ip: Ipv4Addr) -> Result<u16> {
    query_db_server_port(device_ip, REMOTEDB_SERVER_QUERY_PORT).await
}

async fn query_db_server_port(device_ip: Ipv4Addr, query_port: u16) -> Result<u16> {
    let addr = SocketAddr::V4(SocketAddrV4::new(device_ip, query_port));
    let mut conn = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await??;

    // Magic request packet asking the device to report its remoteDB port
    let mut data = vec![0x00, 0x00, 0x00, 0x0f];
    data.extend_from_slice(b"RemoteDBServer");
    data.push(0x00);

    conn.write_all(&data).await?;

    let mut resp = [0u8; 2];
    tokio::time::timeout(CONNECT_TIMEOUT, conn.read_exact(&mut resp)).await??;

    Ok(u16::from_be_bytes(resp))
}

/// Manages a connection to a single device.
pub struct Connection {
    socket: Mutex<TcpStream>,
    tx_id: AtomicU32,
    pub device: Device,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection").field("device", &self.device.id).finish()
    }
}

impl Connection {
    pub fn new(device: Device, socket: TcpStream) -> Self {
        Self { socket: Mutex::new(socket), tx_id: AtomicU32::new(0), device }
    }

    /// Send a message, stamping it with the next transaction id.
    pub async fn write_message(&self, mut message: Message) -> Result<()> {
        message.transaction_id = Some(self.tx_id.fetch_add(1, Ordering::SeqCst) + 1);
        let mut socket = self.socket.lock().await;
        socket.write_all(&message.to_bytes()).await?;
        Ok(())
    }

    /// Read the next message, requiring it to be of type `expect`.
    pub async fn read_message(&self, expect: MessageType) -> Result<Message> {
        let mut socket = self.socket.lock().await;
        Message::from_stream(&mut *socket, expect).await
    }

    /// False once the device has closed its end of the connection or the
    /// socket has failed. Every write after that would fail.
    ///
    /// Looks at the socket without reading from it: a pending end-of-stream
    /// or a socket error means the connection is gone, while unread data or
    /// nothing at all means it is still open.
    pub async fn is_open(&self) -> bool {
        let socket = self.socket.lock().await;
        let sock = socket2::SockRef::from(&*socket);
        if matches!(sock.take_error(), Ok(Some(_)) | Err(_)) {
            return false;
        }
        let mut probe = [std::mem::MaybeUninit::<u8>::uninit(); 1];
        match sock.peek(&mut probe) {
            Ok(0) => false,
            Ok(_) => true,
            Err(e) => e.kind() == std::io::ErrorKind::WouldBlock,
        }
    }

    pub async fn close(&self) {
        let mut socket = self.socket.lock().await;
        let _ = socket.shutdown().await;
    }
}

/// The query interface for one device. Every query runs under the device's
/// lock, so queries on a device are serialised.
#[derive(Clone)]
pub struct QueryInterface {
    conn: Arc<Connection>,
    host_device: Device,
    lock: Arc<Mutex<()>>,
}

impl std::fmt::Debug for QueryInterface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QueryInterface").field("device", &self.conn.device.id).finish()
    }
}

macro_rules! query_method {
    ($(#[$meta:meta])* $name:ident -> $ret:ty) => {
        $(#[$meta])*
        pub async fn $name(&self, descriptor: &QueryDescriptor, track_id: u32) -> Result<$ret> {
            let lookup = self.lookup(descriptor);
            let _guard = self.lock.lock().await;
            queries::$name(&self.conn, &lookup, track_id).await
        }
    };
}

impl QueryInterface {
    pub fn new(conn: Arc<Connection>, lock: Arc<Mutex<()>>, host_device: Device) -> Self {
        Self { conn, lock, host_device }
    }

    /// The device this interface queries.
    pub fn device(&self) -> &Device {
        &self.conn.device
    }

    fn lookup(&self, d: &QueryDescriptor) -> LookupDescriptor {
        LookupDescriptor {
            menu_target: d.menu_target,
            track_slot: d.track_slot,
            track_type: d.track_type,
            host_device: self.host_device.clone(),
            target_device: self.conn.device.clone(),
        }
    }

    query_method!(
        /// Lookup track metadata from rekordbox and coerce it into a Track entity.
        get_metadata -> Track
    );
    query_method!(
        /// [`get_metadata`](Self::get_metadata), with everything the player
        /// sent back, for callers that need to explain a lookup that produced
        /// no title or artist.
        get_metadata_with_response -> (Track, queries::MetadataResponse)
    );
    query_method!(
        /// Lookup generic metadata for an unanalyzed track.
        get_generic_metadata -> Track
    );
    query_method!(
        /// Lookup the beatgrid for the specified track id.
        get_beatgrid -> crate::types::BeatGrid
    );
    query_method!(
        /// Lookup the waveform preview for the specified track id.
        get_waveform_preview -> crate::types::WaveformPreview
    );
    query_method!(
        /// Lookup the detailed waveform for the specified track id.
        get_waveform_detailed -> crate::types::WaveformDetailed
    );
    query_method!(
        /// Lookup the HD (nexus2) waveform for the specified track id.
        get_waveform_hd -> crate::types::WaveformHD
    );
    query_method!(
        /// Lookup the [hot]cue points and [hot]loops for a track.
        get_cue_and_loops -> Vec<CueAndLoop>
    );
    query_method!(
        /// Lookup the "advanced" (nexus2) [hot]cue points and [hot]loops for a track.
        get_cue_and_loops_adv -> Vec<CueAndLoop>
    );
    query_method!(
        /// Lookup the track information, currently just returns the track path.
        get_track_info -> String
    );

    /// Lookup the artwork image given the artwork id obtained from a track.
    pub async fn get_artwork(&self, descriptor: &QueryDescriptor, artwork_id: u32) -> Result<Vec<u8>> {
        let lookup = self.lookup(descriptor);
        let _guard = self.lock.lock().await;
        queries::get_artwork(&self.conn, &lookup, artwork_id).await
    }

    /// Lookup playlist entries. See [`queries::get_playlist`].
    pub async fn get_playlist(
        &self,
        descriptor: &QueryDescriptor,
        id: Option<u32>,
        is_folder_request: bool,
    ) -> Result<PlaylistResult> {
        let lookup = self.lookup(descriptor);
        let _guard = self.lock.lock().await;
        queries::get_playlist(&self.conn, &lookup, id, is_folder_request).await
    }
}

struct RemoteInner {
    host_device: SharedDevice,
    device_manager: DeviceManager,
    /// Active device connection map, with the device ID each connection
    /// introduced itself with. Queries on that connection must carry the same
    /// ID.
    connections: std::sync::Mutex<HashMap<DeviceId, (Arc<Connection>, DeviceId)>>,
    /// Locks for each device when locating the connection.
    device_locks: std::sync::Mutex<HashMap<DeviceId, Arc<Mutex<()>>>>,
    /// Whether to substitute an in-range query ID when the host device sits
    /// outside 1-6. Disabled only by protocol probes that need to observe how
    /// a device treats the raw announced ID.
    pick_query_id: bool,
    /// Where a device answers which port its database listens on:
    /// [`REMOTEDB_SERVER_QUERY_PORT`], except in tests.
    query_port: u16,
}

/// Service that maintains remote database connections with devices on the
/// network.
#[derive(Clone)]
pub struct RemoteDatabase {
    inner: Arc<RemoteInner>,
}

impl RemoteDatabase {
    pub fn new(device_manager: DeviceManager, host_device: SharedDevice) -> Self {
        Self::with_options(device_manager, host_device, true)
    }

    /// `pick_query_id`: whether to substitute an in-range query ID when the
    /// host device sits outside 1-6.
    pub fn with_options(device_manager: DeviceManager, host_device: SharedDevice, pick_query_id: bool) -> Self {
        Self {
            inner: Arc::new(RemoteInner {
                host_device,
                device_manager,
                connections: std::sync::Mutex::new(HashMap::new()),
                device_locks: std::sync::Mutex::new(HashMap::new()),
                pick_query_id,
                query_port: REMOTEDB_SERVER_QUERY_PORT,
            }),
        }
    }

    /// The device this service belongs to — the virtual CDJ announced on the
    /// network. Note that this is NOT necessarily the ID carried inside
    /// remotedb messages: CDJs only answer queries whose in-protocol device-ID
    /// byte is 1-6, so when this device sits outside that range (announced
    /// above the player range to avoid collisions), each connection picks an
    /// in-range query ID via [`pick_remote_db_query_id`] instead.
    pub fn host_device(&self) -> Device {
        device_snapshot(&self.inner.host_device)
    }

    /// The device ID to introduce ourselves with, and to carry in every
    /// query, on a connection to the given device.
    fn query_id_for(&self, device: &Device) -> DeviceId {
        let host_id = self.host_device().id;

        // An announced ID already inside the answered range keeps working
        // exactly as it always has. Rekordbox (which numbers itself far above
        // 6) answers queries regardless, so only CDJ targets need an in-range
        // stand-in.
        if !self.inner.pick_query_id || host_id <= REMOTEDB_MAX_DEVICE_ID || device.device_type != DeviceType::Cdj {
            return host_id;
        }

        let devices = self.inner.device_manager.devices();
        pick_remote_db_query_id(device.id, devices.values().map(QueryIdDeviceLike::from))
    }

    fn lock_for(&self, id: DeviceId) -> Arc<Mutex<()>> {
        let mut locks = self.inner.device_locks.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(locks.entry(id).or_insert_with(|| Arc::new(Mutex::new(()))))
    }

    /// Open a connection to the specified device for querying.
    pub async fn connect_to_device(&self, device: &Device) -> Result<()> {
        let db_port = query_db_server_port(device.ip, self.inner.query_port).await?;

        let addr = SocketAddr::V4(SocketAddrV4::new(device.ip, db_port));
        // A connection timeout prevents hanging forever
        let mut socket = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
            .await
            .map_err(|_| Error::Timeout(format!("RemoteDB connection to {addr} timed out")))??;
        socket.set_nodelay(true)?;

        let handshake = async {
            // Send required preamble to open communications with the device
            socket.write_all(&Field::UInt32(0x01).to_bytes()).await?;

            // Read the response. It should be a UInt32 field with the value
            // 0x01. There is some kind of problem if not.
            let data = read_field(&mut socket, FieldType::UInt32).await?;
            if data.as_number() != Some(0x01) {
                return Err(Error::RemoteDb(format!("Expected 0x01 during preamble handshake. Got {:?}", data.as_number())));
            }

            // Send introduction message to set context for querying
            let query_id = self.query_id_for(device);
            let intro =
                Message::with_transaction(0xffff_fffe, control_request::INTRODUCE, vec![Field::UInt32(u32::from(query_id))]);
            socket.write_all(&intro.to_bytes()).await?;
            let resp = Message::from_stream(&mut socket, response::SUCCESS).await?;
            if resp.message_type != response::SUCCESS {
                return Err(Error::RemoteDb(format!("Failed to introduce self to device ID: {}", device.id)));
            }
            Ok(query_id)
        };

        let query_id = tokio::time::timeout(CONNECT_TIMEOUT, handshake)
            .await
            .map_err(|_| Error::Timeout(format!("RemoteDB handshake with {addr} timed out")))??;

        self.inner
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(device.id, (Arc::new(Connection::new(device.clone(), socket)), query_id));
        Ok(())
    }

    /// Disconnect from the specified device.
    pub async fn disconnect_from_device(&self, device: &Device) -> Result<()> {
        let conn = self.inner.connections.lock().unwrap_or_else(|e| e.into_inner()).remove(&device.id);
        let Some((conn, _)) = conn else {
            return Ok(());
        };

        let goodbye = Message::with_transaction(0xffff_fffe, control_request::DISCONNECT, vec![]);

        // The goodbye is a courtesy. A device that has already closed the
        // connection can't receive it, and its socket still has to be
        // released.
        if let Err(e) = conn.write_message(goodbye).await {
            tracing::debug!(target: "alphatheta_connect", "remotedb goodbye to device {} failed: {e}", device.id);
        }

        conn.close().await;
        Ok(())
    }

    /// Gets the remote database query interface for the given device.
    ///
    /// If we have not already established a connection with the specified
    /// device, we will attempt to first connect.
    ///
    /// Returns `None` if the device is not on the network.
    pub async fn get(&self, device_id: DeviceId) -> Result<Option<QueryInterface>> {
        let Some(device) = self.inner.device_manager.device(device_id) else {
            return Ok(None);
        };

        let lock = self.lock_for(device.id);
        let guard = lock.lock().await;

        let mut existing = self.inner.connections.lock().unwrap_or_else(|e| e.into_inner()).get(&device_id).cloned();

        // A device that closed its end of the connection (it restarted, or it
        // dropped off the network and came back) would fail every query on
        // it. Open a new one instead.
        if let Some((conn, _)) = &existing {
            if !conn.is_open().await {
                conn.close().await;
                self.inner.connections.lock().unwrap_or_else(|e| e.into_inner()).remove(&device_id);
                existing = None;
            }
        }

        let (conn, query_id) = match existing {
            Some(c) => c,
            None => {
                self.connect_to_device(&device).await?;
                self.inner
                    .connections
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&device_id)
                    .cloned()
                    .ok_or_else(|| Error::RemoteDb("connection vanished after connect".into()))?
            }
        };
        drop(guard);

        // NOTE: We pass the same lock we use for this device to the query
        // interface to ensure all query interfaces use the same lock.
        //
        // Queries must carry the same device ID the connection introduced
        // itself with, which is not always the announced host ID.
        let mut host = self.host_device();
        host.id = query_id;

        Ok(Some(QueryInterface::new(conn, lock, host)))
    }

    /// Drop the cached connection for a device (after a failed query, so the
    /// next call reconnects).
    pub fn forget(&self, device_id: DeviceId) {
        self.inner.connections.lock().unwrap_or_else(|e| e.into_inner()).remove(&device_id);
    }
}

#[cfg(test)]
mod tests {
    //! A real `RemoteDatabase` against a player's remote database served on
    //! localhost, so a connection the player closes behaves exactly like one
    //! a real player closes.
    //!
    //! In NP3-445 a player closed its end of the connection. Every query
    //! after that failed with "write after end" until the whole network was
    //! restarted, and disconnecting from the player failed the same way.

    use super::*;
    use crate::emitter::Emitter;
    use crate::types::shared_device;
    use crate::utils::udp::Datagram;
    use tokio::net::TcpListener;
    use tokio::sync::Notify;

    /// One connection as the player sees it.
    struct PlayerConnection {
        /// Everything the client sent after the handshake.
        received: Arc<std::sync::Mutex<Vec<u8>>>,
        /// Set once the client has closed its end.
        closed: Arc<Notify>,
        is_closed: Arc<std::sync::atomic::AtomicBool>,
        /// Closes the player's end.
        hang_up: Arc<Notify>,
    }

    /// The remote database of a single player. It tells the client which
    /// port the database listens on, answers the handshake, and keeps
    /// whatever the client sends after that.
    struct FakePlayer {
        query_port: u16,
        connections: Arc<std::sync::Mutex<Vec<PlayerConnection>>>,
    }

    impl FakePlayer {
        async fn start() -> Self {
            let db = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let db_port = db.local_addr().unwrap().port();
            let query = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let query_port = query.local_addr().unwrap().port();

            tokio::spawn(async move {
                while let Ok((mut socket, _)) = query.accept().await {
                    let mut buf = [0u8; 64];
                    let _ = socket.read(&mut buf).await;
                    let _ = socket.write_all(&db_port.to_be_bytes()).await;
                    let _ = socket.shutdown().await;
                }
            });

            let connections = Arc::new(std::sync::Mutex::new(Vec::new()));
            let conns = Arc::clone(&connections);
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = db.accept().await {
                    let conn = PlayerConnection {
                        received: Arc::default(),
                        closed: Arc::new(Notify::new()),
                        is_closed: Arc::default(),
                        hang_up: Arc::new(Notify::new()),
                    };
                    let (received, closed, is_closed, hang_up) = (
                        Arc::clone(&conn.received),
                        Arc::clone(&conn.closed),
                        Arc::clone(&conn.is_closed),
                        Arc::clone(&conn.hang_up),
                    );
                    conns.lock().unwrap().push(conn);
                    tokio::spawn(async move {
                        // The preamble, which the player answers in kind
                        let _ = read_field(&mut socket, FieldType::UInt32).await;
                        let _ = socket.write_all(&Field::UInt32(0x01).to_bytes()).await;
                        // The client introducing itself
                        let _ = Message::from_stream(&mut socket, control_request::INTRODUCE).await;
                        let ok =
                            Message::with_transaction(0xffff_fffe, response::SUCCESS, vec![Field::UInt32(0), Field::UInt32(0)]);
                        let _ = socket.write_all(&ok.to_bytes()).await;

                        let mut buf = vec![0u8; 1024];
                        let mut hung_up = false;
                        loop {
                            tokio::select! {
                                n = socket.read(&mut buf) => match n {
                                    Ok(n) if n > 0 => received.lock().unwrap().extend_from_slice(&buf[..n]),
                                    _ => break,
                                },
                                _ = hang_up.notified(), if !hung_up => {
                                    hung_up = true;
                                    let _ = socket.shutdown().await;
                                }
                            }
                        }
                        is_closed.store(true, Ordering::SeqCst);
                        closed.notify_waiters();
                    });
                }
            });

            Self { query_port, connections }
        }

        fn count(&self) -> usize {
            self.connections.lock().unwrap().len()
        }

        /// Closes the player's end of every connection, as a player does
        /// when it restarts.
        fn hang_up(&self) {
            for c in self.connections.lock().unwrap().iter() {
                c.hang_up.notify_one();
            }
        }

        /// Wait until the client has closed connection `i`, then return what
        /// it sent after the handshake.
        async fn received_when_closed(&self, i: usize) -> Vec<u8> {
            let (closed, is_closed, received) = {
                let conns = self.connections.lock().unwrap();
                (Arc::clone(&conns[i].closed), Arc::clone(&conns[i].is_closed), Arc::clone(&conns[i].received))
            };
            let wait = closed.notified();
            if !is_closed.load(Ordering::SeqCst) {
                tokio::time::timeout(Duration::from_secs(2), wait).await.expect("client closed the connection");
            }
            let bytes = received.lock().unwrap().clone();
            bytes
        }
    }

    /// The goodbye a client sends. It carries the connection's next
    /// transaction ID, which is 1 when nothing else was sent on it.
    fn goodbye(transaction_id: u32) -> Vec<u8> {
        Message::with_transaction(transaction_id, control_request::DISCONNECT, vec![]).to_bytes()
    }

    async fn setup() -> (FakePlayer, RemoteDatabase, Device) {
        let player = FakePlayer::start().await;
        let announce: Emitter<Datagram> = Emitter::new();
        let dm = DeviceManager::new(&announce, None);
        // A CDJ-2000nexus, number 2, announced from localhost.
        let mut packet = include_bytes!("../../tests/data/announce-cdj-2.dat").to_vec();
        packet[0x2c..0x30].copy_from_slice(&[127, 0, 0, 1]);
        dm.handle_packet(&packet);
        let device = dm.device(2).expect("announced");

        let host = shared_device(Device::new("ProLink-Connect", 5, DeviceType::Cdj, [0; 6], Ipv4Addr::LOCALHOST));
        let mut remotedb = RemoteDatabase::new(dm, host);
        Arc::get_mut(&mut remotedb.inner).expect("sole handle").query_port = player.query_port;
        (player, remotedb, device)
    }

    async fn wait_until_closed_by_player(remotedb: &RemoteDatabase, id: DeviceId) {
        let conn = remotedb.inner.connections.lock().unwrap().get(&id).map(|(c, _)| Arc::clone(c)).unwrap();
        for _ in 0..200 {
            if !conn.is_open().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the client never saw the player hang up");
    }

    #[tokio::test]
    async fn reuses_the_connection_to_a_player_while_it_stays_open() {
        let (player, remotedb, device) = setup().await;
        remotedb.get(device.id).await.unwrap().unwrap();
        remotedb.get(device.id).await.unwrap().unwrap();
        assert_eq!(player.count(), 1);
    }

    #[tokio::test]
    async fn opens_a_new_connection_once_the_player_has_closed_the_old_one() {
        let (player, remotedb, device) = setup().await;
        remotedb.get(device.id).await.unwrap().unwrap();
        player.hang_up();
        wait_until_closed_by_player(&remotedb, device.id).await;

        remotedb.get(device.id).await.unwrap().unwrap();
        assert_eq!(player.count(), 2);

        // The new connection reaches the player
        remotedb.disconnect_from_device(&device).await.unwrap();
        assert_eq!(player.received_when_closed(1).await, goodbye(1));
    }

    #[tokio::test]
    async fn disconnects_from_a_player_that_has_already_closed_the_connection() {
        let (player, remotedb, device) = setup().await;
        remotedb.get(device.id).await.unwrap().unwrap();
        player.hang_up();
        wait_until_closed_by_player(&remotedb, device.id).await;

        remotedb.disconnect_from_device(&device).await.unwrap();

        // Nothing of the old connection is left behind
        remotedb.get(device.id).await.unwrap().unwrap();
        assert_eq!(player.count(), 2);
    }

    #[tokio::test]
    async fn says_goodbye_to_a_player_before_closing_the_connection() {
        let (player, remotedb, device) = setup().await;
        remotedb.get(device.id).await.unwrap().unwrap();
        remotedb.disconnect_from_device(&device).await.unwrap();
        assert_eq!(player.received_when_closed(0).await, goodbye(1));
    }
}
