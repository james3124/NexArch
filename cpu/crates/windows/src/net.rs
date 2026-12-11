//! Host-backed Winsock socket state.
//!
//! Guest socket ids map to [`Socket`] entries.  Where the host allows it, an
//! entry owns a real [`std::net`] socket (`TcpStream`, `TcpListener`,
//! `UdpSocket`); every host socket is switched to non-blocking mode so the
//! emulator never blocks the host thread.  When a host socket cannot be
//! created (an address already in use, unsupported family, ...) the entry
//! keeps the original in-memory loopback model so guest code still makes
//! progress and offline code paths terminate.
//!
//! This module holds the platform-independent socket model and the pure
//! helpers around it; the guest-facing API methods live in [`crate::api`]
//! because they read and write guest memory there.

use std::collections::{BTreeMap, VecDeque};
use std::io::ErrorKind;
use std::net::{
    IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, TcpListener, TcpStream,
    ToSocketAddrs, UdpSocket,
};

// Winsock error codes (WSAE*).
/// Operation would block (non-blocking socket).
pub const WSAEWOULDBLOCK: i32 = 10035;
/// A non-blocking connect is in progress.
pub const WSAEINPROGRESS: i32 = 10036;
/// Invalid socket handle.
pub const WSAENOTSOCK: i32 = 10038;
/// Required address missing.
pub const WSAEDESTADDRREQ: i32 = 10039;
/// Datagram too large.
pub const WSAEMSGSIZE: i32 = 10040;
/// Protocol not supported.
pub const WSAEPROTONOSUPPORT: i32 = 10041;
/// Protocol option not supported.
pub const WSAEOPNOTSUPP: i32 = 10045;
/// Address family not supported.
pub const WSAEAFNOSUPPORT: i32 = 10047;
/// Address already in use.
pub const WSAEADDRINUSE: i32 = 10048;
/// Requested address not available.
pub const WSAEADDRNOTAVAIL: i32 = 10049;
/// Network is unreachable.
pub const WSAENETUNREACH: i32 = 10051;
/// Connection aborted.
pub const WSAECONNABORTED: i32 = 10053;
/// Connection reset by peer.
pub const WSAECONNRESET: i32 = 10054;
/// Socket is not connected.
pub const WSAENOTCONN: i32 = 10057;
/// Socket was shut down.
pub const WSAESHUTDOWN: i32 = 10058;
/// Timed out.
pub const WSAETIMEDOUT: i32 = 10060;
/// Connection refused.
pub const WSAECONNREFUSED: i32 = 10061;
/// Host unreachable.
pub const WSAEHOSTUNREACH: i32 = 10065;
/// Bad address argument.
pub const WSAEFAULT: i32 = 10014;
/// Invalid argument.
pub const WSAEINVAL: i32 = 10022;
/// Access denied.
pub const WSAEACCES: i32 = 10013;

// WSA event bits (`FD_*`).
/// Data can be read.
pub const FD_READ: u32 = 0x0001;
/// Data can be written.
pub const FD_WRITE: u32 = 0x0002;
/// Out-of-band data.
pub const FD_OOB: u32 = 0x0004;
/// A connection is pending on a listening socket.
pub const FD_ACCEPT: u32 = 0x0008;
/// Connect completion.
pub const FD_CONNECT: u32 = 0x0010;
/// Peer closed the connection.
pub const FD_CLOSE: u32 = 0x0020;
/// All valid event bits for the surface we model.
pub const FD_ALL_EVENTS: u32 =
    FD_READ | FD_WRITE | FD_OOB | FD_ACCEPT | FD_CONNECT | FD_CLOSE;

/// Index into `WSANETWORKEVENTS::iErrorCode` for an event bit.
#[must_use]
pub const fn event_index(bit: u32) -> usize {
    match bit {
        FD_WRITE => 1,
        FD_OOB => 2,
        FD_ACCEPT => 3,
        FD_CONNECT => 4,
        FD_CLOSE => 5,
        _ => 0,
    }
}

// Address families / socket types (Windows values).
/// `AF_INET`.
pub const AF_INET: u16 = 2;
/// `AF_INET6`.
pub const AF_INET6: u16 = 23;
/// `SOCK_STREAM`.
pub const SOCK_STREAM: u32 = 1;
/// `SOCK_DGRAM`.
pub const SOCK_DGRAM: u32 = 2;
/// `SOCK_RAW`.
pub const SOCK_RAW: u32 = 3;
/// `IPPROTO_TCP`.
pub const IPPROTO_TCP: u32 = 6;
/// `IPPROTO_UDP`.
pub const IPPROTO_UDP: u32 = 17;

// Socket options (Windows values).
/// `SOL_SOCKET`.
pub const SOL_SOCKET: u64 = 0xffff;
/// `SO_ACCEPTCONN`.
pub const SO_ACCEPTCONN: u64 = 0x0002;
/// `SO_REUSEADDR`.
pub const SO_REUSEADDR: u64 = 0x0004;
/// `SO_KEEPALIVE`.
pub const SO_KEEPALIVE: u64 = 0x0008;
/// `SO_LINGER`.
pub const SO_LINGER: u64 = 0x0080;
/// `SO_SNDBUF`.
pub const SO_SNDBUF: u64 = 0x1001;
/// `SO_RCVBUF`.
pub const SO_RCVBUF: u64 = 0x1002;
/// `SO_SNDTIMEO`.
pub const SO_SNDTIMEO: u64 = 0x1005;
/// `SO_RCVTIMEO`.
pub const SO_RCVTIMEO: u64 = 0x1006;
/// `SO_ERROR`.
pub const SO_ERROR: u64 = 0x1007;
/// `SO_TYPE`.
pub const SO_TYPE: u64 = 0x1008;
/// `TCP_NODELAY`.
pub const TCP_NODELAY: u64 = 0x0001;
/// `IP_TTL`.
pub const IP_TTL: u64 = 0x0004;

// WSAIoctl control codes.
/// `FIONBIO`.
pub const FIONBIO: u32 = 0x8004_667E;
/// `FIONREAD`.
pub const FIONREAD: u32 = 0x4004_667F;
/// `FIOASYNC`.
pub const FIOASYNC: u32 = 0x8004_667D;

// WSA wait results.
/// `WSA_WAIT_EVENT_0`.
pub const WSA_WAIT_EVENT_0: u64 = 0;
/// `WSA_WAIT_TIMEOUT`.
pub const WSA_WAIT_TIMEOUT: u64 = 258;
/// `WSA_WAIT_FAILED`.
pub const WSA_WAIT_FAILED: u64 = u64::MAX;
/// `WSA_INFINITE`.
pub const WSA_INFINITE: u32 = u32::MAX;

/// A host socket owned by a guest socket entry.
#[derive(Debug)]
pub enum HostSocket {
    /// Connected (or connecting) TCP stream.
    Tcp(TcpStream),
    /// Bound/listening TCP listener.
    Listener(TcpListener),
    /// Bound UDP socket.
    Udp(UdpSocket),
}

/// One guest socket.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug)]
pub struct Socket {
    /// Address family (`AF_INET` / `AF_INET6`).
    pub family: u16,
    /// Socket type (`SOCK_STREAM` / `SOCK_DGRAM` / `SOCK_RAW`).
    pub kind: u32,
    /// Protocol number.
    pub protocol: u32,
    /// Host-backed socket when one could be created.
    pub host: Option<HostSocket>,
    /// Local address, when known.
    pub local: Option<SocketAddr>,
    /// Peer address of a connected socket.
    pub peer_addr: Option<SocketAddr>,
    /// Whether `connect` completed (or the socket is in the offline
    /// null-transport model).
    pub connected: bool,
    /// A non-blocking connect is still in progress.
    pub connect_pending: bool,
    /// The listener-less offline model: sends are accepted and discarded,
    /// receives report an orderly shutdown.
    pub null_transport: bool,
    /// In-memory loopback peer socket id.
    pub peer: Option<u64>,
    /// Bytes queued for in-memory delivery.
    pub inbound: VecDeque<u8>,
    /// The in-memory peer was closed.
    pub peer_closed: bool,
    /// Sockets in the listening state.
    pub listening: bool,
    /// Pending in-memory connections for a listening socket.
    pub backlog: VecDeque<u64>,
    /// Host-accepted streams waiting for `accept`.
    pub accept_queue: VecDeque<TcpStream>,
    /// Event object associated by `WSAEventSelect`.
    pub event: u64,
    /// Registered `FD_*` mask.
    pub event_mask: u32,
    /// Network events recorded since the last `WSAEnumNetworkEvents`.
    pub pending_events: u32,
    /// Per-event error codes (`FD_MAX_EVENTS` slots).
    pub errors: [i32; 10],
    /// Guest-requested blocking mode (host sockets stay non-blocking).
    pub nonblocking: bool,
    /// `shutdown(SD_RECEIVE)` was called.
    pub shutdown_read: bool,
    /// `shutdown(SD_SEND)` was called.
    pub shutdown_write: bool,
    /// `SO_LINGER` value `(enabled, seconds)`.
    pub linger: Option<(u16, u16)>,
    /// Sticky socket error reported through `SO_ERROR`.
    pub error: i32,
    /// `FD_WRITE` has already been reported once.
    pub write_reported: bool,
    /// `FD_CLOSE` has already been reported.
    pub close_reported: bool,
    /// `SO_RCVBUF` value.
    pub rcvbuf: u32,
    /// `SO_SNDBUF` value.
    pub sndbuf: u32,
    /// `SO_REUSEADDR` value.
    pub reuseaddr: bool,
    /// `SO_KEEPALIVE` value.
    pub keepalive: bool,
    /// `TCP_NODELAY` value.
    pub nodelay: bool,
    /// `IP_TTL` value.
    pub ttl: u32,
}

impl Socket {
    /// A fresh unbound socket.
    #[must_use]
    pub fn new(family: u16, kind: u32, protocol: u32) -> Self {
        Self {
            family,
            kind,
            protocol,
            host: None,
            local: None,
            peer_addr: None,
            connected: false,
            connect_pending: false,
            null_transport: false,
            peer: None,
            inbound: VecDeque::new(),
            peer_closed: false,
            listening: false,
            backlog: VecDeque::new(),
            accept_queue: VecDeque::new(),
            event: 0,
            event_mask: 0,
            pending_events: 0,
            errors: [0; 10],
            nonblocking: true,
            shutdown_read: false,
            shutdown_write: false,
            linger: None,
            error: 0,
            write_reported: false,
            close_reported: false,
            rcvbuf: 65_536,
            sndbuf: 65_536,
            reuseaddr: false,
            keepalive: false,
            nodelay: false,
            ttl: 128,
        }
    }

    /// Whether this is a stream socket.
    #[must_use]
    pub fn is_stream(&self) -> bool {
        self.kind == SOCK_STREAM
    }

    /// Whether this is a datagram socket.
    #[must_use]
    pub fn is_datagram(&self) -> bool {
        self.kind == SOCK_DGRAM
    }

    /// Take one pending host connection, if any (from the queue filled by
    /// readiness checks, or by accepting on the listener).
    pub fn try_host_accept(&mut self) -> Option<(TcpStream, SocketAddr)> {
        if let Some(stream) = self.accept_queue.pop_front() {
            let peer = stream
                .peer_addr()
                .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], 0)));
            return Some((stream, peer));
        }
        let HostSocket::Listener(listener) = self.host.as_ref()? else {
            return None;
        };
        match listener.accept() {
            Ok((stream, peer)) => {
                let _ = stream.set_nonblocking(true);
                Some((stream, peer))
            }
            Err(_) => None,
        }
    }

    /// Whether a `select` read would report this socket ready.  Accepts a
    /// pending host connection into the accept queue as a side effect.
    pub fn readable(&mut self) -> bool {
        if self.listening {
            if self.accept_queue.is_empty() && self.backlog.is_empty() {
                if let Some((stream, _)) = self.try_host_accept() {
                    self.accept_queue.push_back(stream);
                }
            }
            return !self.accept_queue.is_empty() || !self.backlog.is_empty();
        }
        if !self.inbound.is_empty() || self.peer_closed {
            return true;
        }
        if self.connect_pending && matches!(self.complete_connect(), ConnectOutcome::Pending) {
            return false;
        }
        match self.host.as_mut() {
            Some(HostSocket::Tcp(stream)) => {
                let mut byte = [0u8; 1];
                match stream.peek(&mut byte) {
                    // Ok(0) is an orderly close, which is readable (EOF).
                    Ok(_) => true,
                    Err(e) => e.kind() != ErrorKind::WouldBlock,
                }
            }
            Some(HostSocket::Udp(udp)) => {
                let mut byte = [0u8; 1];
                match udp.peek(&mut byte) {
                    Ok(_) => true,
                    Err(e) => e.kind() != ErrorKind::WouldBlock,
                }
            }
            _ => false,
        }
    }

    /// Whether a `select` write would report this socket ready.
    pub fn writable(&mut self) -> bool {
        if self.listening {
            return false;
        }
        if self.peer.is_some() || self.null_transport {
            return self.connected;
        }
        if self.connect_pending {
            return matches!(self.complete_connect(), ConnectOutcome::Connected);
        }
        match &self.host {
            Some(HostSocket::Tcp(_)) => self.connected && !self.shutdown_write,
            Some(HostSocket::Udp(_)) => true,
            _ => false,
        }
    }

    /// Whether `select` should report an exception condition.
    pub fn exceptional(&mut self) -> bool {
        if self.connect_pending {
            let _ = self.complete_connect();
        }
        self.error != 0
    }

    /// Resolve a pending non-blocking connect.
    pub fn complete_connect(&mut self) -> ConnectOutcome {
        if !self.connect_pending {
            return if self.connected {
                ConnectOutcome::Connected
            } else {
                ConnectOutcome::Pending
            };
        }
        let Some(HostSocket::Tcp(stream)) = &self.host else {
            self.connect_pending = false;
            self.connected = true;
            return ConnectOutcome::Connected;
        };
        match stream.take_error() {
            Ok(Some(e)) => {
                self.connect_pending = false;
                let code = wsa_error(&e);
                self.error = code;
                // Offline compatibility: a failed outbound connection is
                // still reported as established so single-player code paths
                // proceed; recv then reports EOF.
                self.null_transport = true;
                self.connected = true;
                self.host = None;
                ConnectOutcome::Failed(code)
            }
            Ok(None) => match stream.peer_addr() {
                Ok(peer) => {
                    self.connect_pending = false;
                    self.connected = true;
                    self.peer_addr = Some(peer);
                    self.local = stream.local_addr().ok();
                    ConnectOutcome::Connected
                }
                Err(_) => ConnectOutcome::Pending,
            },
            Err(e) => {
                self.connect_pending = false;
                let code = wsa_error(&e);
                self.error = code;
                self.null_transport = true;
                self.connected = true;
                self.host = None;
                ConnectOutcome::Failed(code)
            }
        }
    }

    /// Refresh the network-event mask from the current socket state and
    /// return the newly raised (registered) events.
    pub fn refresh_events(&mut self) -> u32 {
        let mut fresh = 0u32;
        if self.connect_pending {
            match self.complete_connect() {
                ConnectOutcome::Pending => {}
                ConnectOutcome::Connected => fresh |= FD_CONNECT,
                ConnectOutcome::Failed(code) => {
                    fresh |= FD_CONNECT;
                    self.errors[event_index(FD_CONNECT)] = code;
                }
            }
        }
        if self.listening {
            if self.accept_queue.is_empty() && self.backlog.is_empty() {
                if let Some((stream, _)) = self.try_host_accept() {
                    self.accept_queue.push_back(stream);
                }
            }
            if !self.accept_queue.is_empty() || !self.backlog.is_empty() {
                fresh |= FD_ACCEPT;
            }
        }
        if self.connected && !self.listening {
            if !self.write_reported {
                self.write_reported = true;
                fresh |= FD_WRITE;
            }
            if !self.inbound.is_empty() {
                fresh |= FD_READ;
            } else if let Some(HostSocket::Tcp(stream)) = self.host.as_mut() {
                let mut byte = [0u8; 1];
                match stream.peek(&mut byte) {
                    Ok(0) => fresh |= FD_CLOSE,
                    Ok(_) => fresh |= FD_READ,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(_) => fresh |= FD_CLOSE,
                }
            } else if let Some(HostSocket::Udp(udp)) = self.host.as_mut() {
                let mut byte = [0u8; 1];
                match udp.peek(&mut byte) {
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    _ => fresh |= FD_READ,
                }
            } else if (self.peer_closed || self.null_transport) && !self.close_reported {
                fresh |= FD_CLOSE;
            }
        }
        if self.error != 0 && !self.close_reported {
            fresh |= FD_CLOSE;
            self.errors[event_index(FD_CLOSE)] = self.error;
        }
        fresh &= self.event_mask;
        if fresh & FD_CLOSE != 0 {
            self.close_reported = true;
        }
        self.pending_events |= fresh;
        fresh
    }

    /// Bytes immediately readable (`FIONREAD`); peeks without consuming.
    pub fn available_bytes(&mut self) -> u32 {
        if !self.inbound.is_empty() {
            return u32::try_from(self.inbound.len()).unwrap_or(u32::MAX);
        }
        match self.host.as_mut() {
            Some(HostSocket::Tcp(stream)) => {
                let mut buffer = vec![0u8; 64 * 1024];
                match stream.peek(&mut buffer) {
                    Ok(n) => u32::try_from(n).unwrap_or(u32::MAX),
                    Err(_) => 0,
                }
            }
            Some(HostSocket::Udp(udp)) => {
                let mut buffer = vec![0u8; 64 * 1024];
                match udp.peek(&mut buffer) {
                    Ok(n) => u32::try_from(n).unwrap_or(u32::MAX),
                    Err(_) => 0,
                }
            }
            _ => 0,
        }
    }

    /// Map a host `io::Error` into the sticky socket error.
    pub fn record_error(&mut self, error: &std::io::Error) -> i32 {
        let code = wsa_error(error);
        if code != WSAEWOULDBLOCK && code != WSAEINPROGRESS {
            self.error = code;
        }
        code
    }
}

/// Result of resolving a non-blocking connect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectOutcome {
    /// Still in progress.
    Pending,
    /// Connected.
    Connected,
    /// Failed with the given WSA error (the socket falls back to the
    /// offline null-transport model).
    Failed(i32),
}

/// Map a host I/O error to a Winsock error code.
#[must_use]
pub fn wsa_error(error: &std::io::Error) -> i32 {
    match error.kind() {
        ErrorKind::ConnectionRefused => WSAECONNREFUSED,
        ErrorKind::AddrInUse => WSAEADDRINUSE,
        ErrorKind::AddrNotAvailable => WSAEADDRNOTAVAIL,
        ErrorKind::WouldBlock => WSAEWOULDBLOCK,
        ErrorKind::ConnectionAborted => WSAECONNABORTED,
        ErrorKind::ConnectionReset | ErrorKind::BrokenPipe => WSAECONNRESET,
        ErrorKind::TimedOut => WSAETIMEDOUT,
        ErrorKind::NotConnected => WSAENOTCONN,
        ErrorKind::PermissionDenied => WSAEACCES,
        ErrorKind::Unsupported => WSAEOPNOTSUPP,
        _ => WSAEINVAL,
    }
}

/// Decode a guest `sockaddr` byte image into a host address.
#[must_use]
pub fn decode_sockaddr(bytes: &[u8]) -> Option<SocketAddr> {
    if bytes.len() < 8 {
        return None;
    }
    let family = u16::from_le_bytes([bytes[0], bytes[1]]);
    let port = u16::from_be_bytes([bytes[2], bytes[3]]);
    match family {
        AF_INET => Some(SocketAddr::V4(SocketAddrV4::new(
            Ipv4Addr::new(bytes[4], bytes[5], bytes[6], bytes[7]),
            port,
        ))),
        AF_INET6 if bytes.len() >= 28 => {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&bytes[8..24]);
            let flowinfo = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
            let scope = u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]);
            Some(SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::from(octets),
                port,
                flowinfo,
                scope,
            )))
        }
        _ => None,
    }
}

/// Encode a host address as a guest `sockaddr` image (`sockaddr_in` or
/// `sockaddr_in6`).
#[must_use]
pub fn encode_sockaddr(addr: SocketAddr) -> Vec<u8> {
    match addr {
        SocketAddr::V4(v4) => {
            let mut bytes = vec![0u8; 16];
            bytes[0..2].copy_from_slice(&AF_INET.to_le_bytes());
            bytes[2..4].copy_from_slice(&v4.port().to_be_bytes());
            bytes[4..8].copy_from_slice(&v4.ip().octets());
            bytes
        }
        SocketAddr::V6(v6) => {
            let mut bytes = vec![0u8; 28];
            bytes[0..2].copy_from_slice(&AF_INET6.to_le_bytes());
            bytes[2..4].copy_from_slice(&v6.port().to_be_bytes());
            bytes[4..8].copy_from_slice(&v6.flowinfo().to_le_bytes());
            bytes[8..24].copy_from_slice(&v6.ip().octets());
            bytes[24..28].copy_from_slice(&v6.scope_id().to_le_bytes());
            bytes
        }
    }
}

/// Length of the `sockaddr` image for an address.
#[must_use]
pub const fn sockaddr_len(addr: &SocketAddr) -> u32 {
    match addr {
        SocketAddr::V4(_) => 16,
        SocketAddr::V6(_) => 28,
    }
}

/// Resolve a service name or numeric port string.
#[must_use]
pub fn service_port(service: &str) -> Option<u16> {
    if let Ok(port) = service.parse::<u16>() {
        return Some(port);
    }
    let port = match service.to_ascii_lowercase().as_str() {
        "echo" => 7,
        "discard" => 9,
        "daytime" => 13,
        "ftp-data" => 20,
        "ftp" => 21,
        "ssh" => 22,
        "telnet" => 23,
        "smtp" => 25,
        "domain" | "dns" => 53,
        "tftp" => 69,
        "http" | "www" => 80,
        "sunrpc" | "portmap" => 111,
        "ntp" => 123,
        "netbios-ns" => 137,
        "netbios-dgm" => 138,
        "netbios-ssn" => 139,
        "imap" => 143,
        "snmp" => 161,
        "snmptrap" => 162,
        "irc" => 194,
        "ldap" => 389,
        "https" => 443,
        "socks" => 1080,
        "mqtt" => 1883,
        "xmpp-client" => 5222,
        "imaps" => 993,
        "pop3s" => 995,
        "http-alt" => 8080,
        _ => return None,
    };
    Some(port)
}

/// Name of the service conventionally bound to `port` (numeric when
/// unknown); the inverse of [`service_port`] for the common entries.
#[must_use]
pub fn service_name(port: u16) -> String {
    let name = match port {
        7 => "echo",
        9 => "discard",
        13 => "daytime",
        20 => "ftp-data",
        21 => "ftp",
        22 => "ssh",
        23 => "telnet",
        25 => "smtp",
        53 => "domain",
        69 => "tftp",
        80 => "http",
        111 => "sunrpc",
        123 => "ntp",
        137 => "netbios-ns",
        138 => "netbios-dgm",
        139 => "netbios-ssn",
        143 => "imap",
        161 => "snmp",
        162 => "snmptrap",
        194 => "irc",
        389 => "ldap",
        443 => "https",
        993 => "imaps",
        995 => "pop3s",
        1080 => "socks",
        1883 => "mqtt",
        5222 => "xmpp-client",
        8080 => "http-alt",
        _ => return port.to_string(),
    };
    name.to_string()
}

/// Whether `port` has a conventional service name in [`service_name`].
#[must_use]
pub const fn service_is_known(port: u16) -> bool {
    matches!(
        port,
        7 | 9 | 13 | 20 | 21 | 22 | 23 | 25 | 53 | 69 | 80 | 111 | 123 | 137 | 138 | 139 | 143
            | 161 | 162 | 194 | 389 | 443 | 993 | 995 | 1080 | 1883 | 5222 | 8080
    )
}

/// Protocol number for a known protocol name (`getprotobyname`).
#[must_use]
pub fn protocol_number(name: &str) -> Option<i32> {
    let number = match name.to_ascii_lowercase().as_str() {
        "ip" => 0,
        "icmp" => 1,
        "igmp" => 2,
        "ipip" => 4,
        "tcp" => 6,
        "egp" => 8,
        "pup" => 12,
        "udp" => 17,
        "idp" => 22,
        "tp" => 29,
        "ipv6" | "ipv6-icmp" | "icmpv6" => 41,
        "routing" => 43,
        "fragment" => 44,
        "rsvp" => 46,
        "gre" => 47,
        "esp" => 50,
        "ah" => 51,
        "ipv6-nonxt" => 59,
        "ipv6-opts" => 60,
        "ospf" => 89,
        "pim" => 103,
        "sctp" => 132,
        "udplite" => 136,
        _ => return None,
    };
    Some(number)
}

/// Canonical protocol name for a known protocol number.
#[must_use]
pub const fn protocol_name(number: i32) -> Option<&'static str> {
    let name = match number {
        0 => "ip",
        1 => "icmp",
        2 => "igmp",
        4 => "ipip",
        6 => "tcp",
        8 => "egp",
        12 => "pup",
        17 => "udp",
        22 => "idp",
        29 => "tp",
        41 => "ipv6",
        43 => "routing",
        44 => "fragment",
        46 => "rsvp",
        47 => "gre",
        50 => "esp",
        51 => "ah",
        58 => "icmpv6",
        59 => "ipv6-nonxt",
        60 => "ipv6-opts",
        89 => "ospf",
        103 => "pim",
        132 => "sctp",
        136 => "udplite",
        _ => return None,
    };
    Some(name)
}

/// The host name reported by `gethostname`.
#[must_use]
pub fn host_name() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "localhost".to_string())
}

/// Format an `in_addr` value (network-order bytes stored little-endian) as
/// dotted quad.
#[must_use]
pub fn format_in_addr(value: u32) -> String {
    Ipv4Addr::from(value.to_le_bytes()).to_string()
}

/// Parse a dotted-quad string into an `in_addr` value (the inverse of
/// [`format_in_addr`]).
#[must_use]
pub fn parse_in_addr(text: &str) -> Option<u32> {
    text.parse::<Ipv4Addr>().ok().map(|ip| u32::from_le_bytes(ip.octets()))
}

/// Resolve a host name to IPv4 addresses (numeric literals, `localhost`,
/// then the host resolver).
#[must_use]
pub fn resolve_ipv4(name: &str) -> Vec<Ipv4Addr> {
    if name.is_empty() || name.eq_ignore_ascii_case("localhost") {
        return vec![Ipv4Addr::LOCALHOST];
    }
    if let Ok(ip) = name.parse::<Ipv4Addr>() {
        return vec![ip];
    }
    (name, 0u16)
        .to_socket_addrs()
        .map(|addrs| {
            addrs
                .filter_map(|addr| match addr {
                    SocketAddr::V4(v4) => Some(*v4.ip()),
                    SocketAddr::V6(_) => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Resolve a host name to every address the host resolver knows.
#[must_use]
pub fn resolve_all(name: &str, port: u16) -> Vec<SocketAddr> {
    if name.is_empty() {
        return Vec::new();
    }
    if name.eq_ignore_ascii_case("localhost") {
        return vec![
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)),
            SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, port, 0, 0)),
        ];
    }
    if let Ok(ip) = name.parse::<IpAddr>() {
        return vec![SocketAddr::new(ip, port)];
    }
    (name, port)
        .to_socket_addrs()
        .map(Iterator::collect)
        .unwrap_or_default()
}

/// All guest sockets and the id allocator.
#[derive(Debug)]
pub struct Winsock {
    sockets: BTreeMap<u64, Socket>,
    next_id: u64,
    /// Guest buffer returned by `inet_ntoa` (static storage on Windows).
    pub ntoa_buffer: u64,
    /// Guest `hostent` returned by `gethostbyname`/`gethostbyaddr`; the
    /// previous result is released on the next call, like Windows' static
    /// per-thread buffer.
    pub hostent_buffer: u64,
    /// Guest `servent` returned by `getservbyname`/`getservbyport`.
    pub servent_buffer: u64,
    /// Guest `protoent` returned by `getprotobyname`.
    pub protoent_buffer: u64,
}

impl Default for Winsock {
    fn default() -> Self {
        Self::new()
    }
}

impl Winsock {
    /// Empty socket table with the historical first socket id.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            sockets: BTreeMap::new(),
            next_id: 0x100,
            ntoa_buffer: 0,
            hostent_buffer: 0,
            servent_buffer: 0,
            protoent_buffer: 0,
        }
    }

    /// Insert a prepared socket and return its guest id.
    pub fn insert(&mut self, socket: Socket) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.sockets.insert(id, socket);
        id
    }

    /// Create a fresh socket entry.
    pub fn create(&mut self, family: u16, kind: u32, protocol: u32) -> u64 {
        self.insert(Socket::new(family, kind, protocol))
    }

    /// Whether `id` names an open socket.
    #[must_use]
    pub fn contains(&self, id: u64) -> bool {
        self.sockets.contains_key(&id)
    }

    /// Look up an open socket.
    #[must_use]
    pub fn get(&self, id: u64) -> Option<&Socket> {
        self.sockets.get(&id)
    }

    /// Mutably look up an open socket.
    pub fn get_mut(&mut self, id: u64) -> Option<&mut Socket> {
        self.sockets.get_mut(&id)
    }

    /// Close and remove a socket.
    pub fn remove(&mut self, id: u64) -> Option<Socket> {
        self.sockets.remove(&id)
    }

    /// Number of open sockets.
    #[must_use]
    pub fn len(&self) -> usize {
        self.sockets.len()
    }

    /// Whether no sockets are open.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sockets.is_empty()
    }

    /// Open socket ids in creation order.
    pub fn ids(&self) -> impl Iterator<Item = u64> + '_ {
        self.sockets.keys().copied()
    }

    /// Find a listening socket whose bound address matches `target`.
    #[must_use]
    pub fn find_listener(&self, target: SocketAddr) -> Option<u64> {
        let target_ip = match target {
            SocketAddr::V4(v4) => IpAddr::V4(*v4.ip()),
            SocketAddr::V6(v6) => IpAddr::V6(*v6.ip()),
        };
        self.sockets.iter().find_map(|(id, socket)| {
            if !socket.listening {
                return None;
            }
            let local = socket.local?;
            if local.port() != target.port() {
                return None;
            }
            let local_ip = match local {
                SocketAddr::V4(v4) => IpAddr::V4(*v4.ip()),
                SocketAddr::V6(v6) => IpAddr::V6(*v6.ip()),
            };
            let unspecified = match local_ip {
                IpAddr::V4(ip) => ip.is_unspecified(),
                IpAddr::V6(ip) => ip.is_unspecified(),
            };
            (unspecified || local_ip == target_ip).then_some(*id)
        })
    }

    /// Find a datagram socket bound to `target`.
    #[must_use]
    pub fn find_bound(&self, target: SocketAddr) -> Option<u64> {
        self.sockets.iter().find_map(|(id, socket)| {
            if socket.listening {
                return None;
            }
            let local = socket.local?;
            if local.port() != target.port() {
                return None;
            }
            let matches = match (local, target) {
                (SocketAddr::V4(a), SocketAddr::V4(b)) => {
                    a.ip().is_unspecified() || a.ip() == b.ip()
                }
                (SocketAddr::V6(a), SocketAddr::V6(b)) => {
                    a.ip().is_unspecified() || a.ip() == b.ip()
                }
                _ => false,
            };
            matches.then_some(*id)
        })
    }

    /// Pair two sockets as an in-memory loopback connection.
    pub fn pair(&mut self, a: u64, b: u64) {
        if let Some(socket) = self.sockets.get_mut(&a) {
            socket.peer = Some(b);
            socket.connected = true;
        }
        if let Some(socket) = self.sockets.get_mut(&b) {
            socket.peer = Some(a);
            socket.connected = true;
        }
    }

    /// Sockets associated with a WSA event handle.
    #[must_use]
    pub fn sockets_for_event(&self, event: u64) -> Vec<u64> {
        self.sockets
            .iter()
            .filter(|(_, socket)| socket.event == event && event != 0)
            .map(|(id, _)| *id)
            .collect()
    }

    /// Signal peers of a closing socket and mark them closed; returns the
    /// former peer id.
    pub fn close_peer(&mut self, id: u64) -> Option<u64> {
        let peer = self.sockets.get_mut(&id).and_then(|socket| socket.peer.take());
        if let Some(peer_id) = peer {
            if let Some(other) = self.sockets.get_mut(&peer_id) {
                other.peer = None;
                other.peer_closed = true;
            }
        }
        peer
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sockaddr_images_round_trip() {
        let v4 = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 20), 8080));
        let bytes = encode_sockaddr(v4);
        assert_eq!(bytes.len(), 16);
        assert_eq!(decode_sockaddr(&bytes), Some(v4));
        assert_eq!(sockaddr_len(&v4), 16);
        let v6 = SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 443, 0, 0));
        let bytes = encode_sockaddr(v6);
        assert_eq!(bytes.len(), 28);
        assert_eq!(decode_sockaddr(&bytes), Some(v6));
        assert_eq!(sockaddr_len(&v6), 28);
        assert_eq!(decode_sockaddr(&[0, 0, 0, 0]), None);
    }

    #[test]
    fn service_names_and_addresses() {
        assert_eq!(service_port("80"), Some(80));
        assert_eq!(service_port("http"), Some(80));
        assert_eq!(service_port("HTTPS"), Some(443));
        assert_eq!(service_port("no-such-service"), None);
        assert_eq!(parse_in_addr("127.0.0.1"), Some(0x0100_007f));
        assert_eq!(format_in_addr(0x0100_007f), "127.0.0.1");
        assert_eq!(parse_in_addr("not-an-address"), None);
    }

    #[test]
    fn host_loopback_stream_events_and_data() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        let addr = listener.local_addr().expect("addr");
        let mut server = Socket::new(AF_INET, SOCK_STREAM, 0);
        server.local = Some(addr);
        server.listening = true;
        server.event_mask = FD_ALL_EVENTS;
        server.host = Some(HostSocket::Listener(listener));
        let client = TcpStream::connect(addr).expect("connect");
        client.set_nonblocking(true).expect("nonblocking");
        let mut client = {
            let mut socket = Socket::new(AF_INET, SOCK_STREAM, 0);
            socket.connected = true;
            socket.host = Some(HostSocket::Tcp(client));
            socket
        };
        assert!(server.readable(), "pending connection is readable");
        let mask = server.refresh_events();
        assert_ne!(mask & FD_ACCEPT, 0);
        let (stream, _) = server.try_host_accept().expect("accept");
        let mut accepted = {
            let mut socket = Socket::new(AF_INET, SOCK_STREAM, 0);
            socket.connected = true;
            socket.host = Some(HostSocket::Tcp(stream));
            socket
        };
        use std::io::{Read, Write};
        accepted
            .host
            .as_mut()
            .and_then(|host| match host {
                HostSocket::Tcp(stream) => stream.write_all(b"hello").ok(),
                _ => None,
            })
            .expect("write");
        assert!(client.readable());
        let mut buffer = [0u8; 5];
        let n = match client.host.as_mut().expect("host") {
            HostSocket::Tcp(stream) => stream.read(&mut buffer).expect("read"),
            _ => 0,
        };
        assert_eq!(n, 5);
        assert_eq!(&buffer, b"hello");
    }

    #[test]
    fn error_mapping_covers_common_kinds() {
        let would_block = std::io::Error::from(ErrorKind::WouldBlock);
        assert_eq!(wsa_error(&would_block), WSAEWOULDBLOCK);
        let refused = std::io::Error::from(ErrorKind::ConnectionRefused);
        assert_eq!(wsa_error(&refused), WSAECONNREFUSED);
        let in_use = std::io::Error::from(ErrorKind::AddrInUse);
        assert_eq!(wsa_error(&in_use), WSAEADDRINUSE);
    }
}
