//! UDP socket plumbing.
//!
//! A tokio [`UdpSocket`] has one reader, but several services listen on each
//! Pro DJ Link socket (the device manager and the announcer both watch the
//! announce socket, for example). A [`UdpFeed`] owns the socket, reads it on
//! a background task and re-broadcasts every datagram to any number of
//! subscribers, mirroring Node's `socket.on('message', …)`.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::task::JoinHandle;

use crate::emitter::Emitter;
use crate::utils::InterfaceInfo;
use crate::Result;

/// One received datagram. Cheap to clone: the payload is shared.
#[derive(Debug, Clone)]
pub struct Datagram {
    /// The UDP payload.
    pub data: Arc<[u8]>,
    /// Who sent it.
    pub from: SocketAddr,
}

impl Datagram {
    /// A datagram from a bare payload and source, for tests and for the
    /// passive capture path.
    pub fn new(data: impl Into<Arc<[u8]>>, from: SocketAddr) -> Self {
        Self { data: data.into(), from }
    }

    /// The source IPv4 address, `0.0.0.0` when the source was IPv6.
    pub fn src_ipv4(&self) -> Ipv4Addr {
        match self.from {
            SocketAddr::V4(a) => *a.ip(),
            SocketAddr::V6(_) => Ipv4Addr::UNSPECIFIED,
        }
    }
}

/// A bound UDP socket whose incoming datagrams are broadcast to subscribers.
#[derive(Debug)]
pub struct UdpFeed {
    socket: Arc<UdpSocket>,
    packets: Emitter<Datagram>,
    reader: JoinHandle<()>,
}

impl UdpFeed {
    /// Bind `port` on all interfaces with `SO_REUSEADDR`, matching upstream's
    /// `dgram.createSocket({type: 'udp4', reuseAddr: true})`, and start
    /// reading.
    pub async fn bind(port: u16) -> Result<Self> {
        Self::bind_on(port, None).await
    }

    /// [`bind`](Self::bind), pinned to one interface when `iface` names it:
    /// datagrams leave by that interface from its address, and only what
    /// arrives on it is read.
    ///
    /// Without the pin a host with two interfaces on the player's subnet
    /// sends from whichever one holds the default route, which may not be
    /// the address the announcer claimed — and a CDJ-3000 ignores commands
    /// from an address other than the announced one.
    ///
    /// Pinned by interface rather than by binding its address because on
    /// macOS and Linux a socket bound to one address hears no broadcasts,
    /// and the keep-alives are broadcasts. Windows delivers broadcasts to
    /// such a socket and has no interface pin, so there the address is
    /// bound instead.
    pub async fn bind_on(port: u16, iface: Option<&InterfaceInfo>) -> Result<Self> {
        let bind_to = match iface {
            Some(iface) if cfg!(windows) => iface.address,
            _ => Ipv4Addr::UNSPECIFIED,
        };
        let addr = SocketAddr::V4(SocketAddrV4::new(bind_to, port));
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        socket.set_reuse_address(true)?;
        #[cfg(all(unix, not(target_os = "solaris"), not(target_os = "illumos")))]
        socket.set_reuse_port(true)?;
        socket.set_nonblocking(true)?;
        socket.bind(&addr.into())?;
        if let Some(iface) = iface {
            pin_to_interface(&socket, &iface.name)?;
        }
        let socket = UdpSocket::from_std(socket.into())?;
        Ok(Self::from_socket(socket))
    }

    /// Wrap an already-bound socket.
    pub fn from_socket(socket: UdpSocket) -> Self {
        let socket = Arc::new(socket);
        let packets: Emitter<Datagram> = Emitter::with_capacity(1024);
        let reader = {
            let socket = Arc::clone(&socket);
            let packets = packets.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65_535];
                loop {
                    match socket.recv_from(&mut buf).await {
                        Ok((n, from)) => {
                            packets.emit(Datagram { data: Arc::from(&buf[..n]), from });
                        }
                        Err(e) => {
                            tracing::debug!(target: "alphatheta_connect", "udp read failed: {e}");
                            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        }
                    }
                }
            })
        };
        Self { socket, packets, reader }
    }

    /// Allow sending to the subnet broadcast address.
    pub fn set_broadcast(&self, on: bool) -> Result<()> {
        self.socket.set_broadcast(on)?;
        Ok(())
    }

    /// The socket, for sending.
    pub fn socket(&self) -> &Arc<UdpSocket> {
        &self.socket
    }

    /// Every datagram received from now on.
    pub fn packets(&self) -> &Emitter<Datagram> {
        &self.packets
    }

    /// Send `data` to `ip:port`.
    pub async fn send_to(&self, data: &[u8], ip: Ipv4Addr, port: u16) -> Result<usize> {
        Ok(self.socket.send_to(data, SocketAddr::V4(SocketAddrV4::new(ip, port))).await?)
    }

    /// The local address the socket is bound to.
    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.socket.local_addr()?)
    }

    /// Stop reading. The socket closes when the last `Arc` to it is dropped.
    pub fn close(&self) {
        self.reader.abort();
    }
}

/// `IP_BOUND_IF`, which takes the interface's index.
#[cfg(target_vendor = "apple")]
fn pin_to_interface(socket: &Socket, name: &str) -> Result<()> {
    let index = if_addrs::get_if_addrs()?
        .into_iter()
        .find(|i| i.name == name)
        .and_then(|i| i.index)
        .and_then(std::num::NonZeroU32::new)
        .ok_or_else(|| crate::Error::State(format!("no network interface called {name}")))?;
    Ok(socket.bind_device_by_index_v4(Some(index))?)
}

/// `SO_BINDTODEVICE`, the same by name.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn pin_to_interface(socket: &Socket, name: &str) -> Result<()> {
    Ok(socket.bind_device(Some(name.as_bytes()))?)
}

/// Bound to the interface's address instead, in [`UdpFeed::bind_on`].
#[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
fn pin_to_interface(_socket: &Socket, _name: &str) -> Result<()> {
    Ok(())
}

impl Drop for UdpFeed {
    fn drop(&mut self) {
        self.reader.abort();
    }
}
