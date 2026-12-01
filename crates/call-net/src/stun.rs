//! A minimal STUN (RFC 5389) client used for NAT discovery.
//!
//! We only ever need one thing from STUN: *what does my UDP socket look like
//! from the internet?* That is a Binding Request → Binding Success Response
//! carrying an XOR-MAPPED-ADDRESS. No media ever flows through the STUN
//! server; after discovery, all voice traffic goes directly peer-to-peer
//! over UDP. This is fundamentally different from VPN-style proxies
//! (ExitLag etc.), which sit in the path and forward every packet.

use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::Duration;

const MAGIC_COOKIE: u32 = 0x2112_A442;
const BINDING_REQUEST: u16 = 0x0001;
const BINDING_SUCCESS: u16 = 0x0101;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;

/// Public STUN servers used for server-reflexive candidate discovery.
/// These are free, well-known, and see nothing but a single binding request.
pub const STUN_SERVERS: &[&str] = &[
    "stun.l.google.com:19302",
    "stun.cloudflare.com:3478",
    "stun.nextcloud.com:443",
];

use rand::RngCore;

/// Ask `server` for the public mapping of `socket`'s local endpoint.
///
/// The request is sent *from the RTC socket itself*, because NAT mappings
/// are per (local ip, local port) — the discovered address is only useful
/// as an ICE candidate if it maps the exact socket the call will use.
pub fn public_mapping(socket: &UdpSocket, server: &str) -> Option<SocketAddr> {
    let server_addr = server
        .to_socket_addrs()
        .ok()?
        .find(|a| a.is_ipv4())?;
    if socket.send_to(&binding_request(), server_addr).ok()? != 20 {
        return None;
    }
    let mut buf = [0u8; 512];
    socket.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    let (n, from) = socket.recv_from(&mut buf).ok()?;
    if from != server_addr {
        return None;
    }
    parse_mapped_address(&buf[..n])
}

/// Try every configured STUN server until one answers.
pub fn discover_public_mapping(socket: &UdpSocket) -> Option<SocketAddr> {
    for server in STUN_SERVERS {
        match public_mapping(socket, server) {
            Some(addr) => return Some(addr),
            None => tracing::warn!(server, "STUN server did not answer"),
        }
    }
    None
}

fn binding_request() -> [u8; 20] {
    let mut msg = [0u8; 20];
    msg[0..2].copy_from_slice(&BINDING_REQUEST.to_be_bytes());
    msg[2..4].copy_from_slice(&0u16.to_be_bytes()); // no attributes
    msg[4..8].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
    // 96-bit transaction id
    rand::rng().fill_bytes(&mut msg[8..20]);
    msg
}

/// Extract XOR-MAPPED-ADDRESS (falling back to MAPPED-ADDRESS) from a
/// Binding Success Response.
fn parse_mapped_address(msg: &[u8]) -> Option<SocketAddr> {
    if msg.len() < 20 {
        return None;
    }
    let msg_type = u16::from_be_bytes([msg[0], msg[1]]);
    if msg_type != BINDING_SUCCESS {
        return None;
    }
    let len = u16::from_be_bytes([msg[2], msg[3]]) as usize;
    let end = 20 + len.min(msg.len() - 20);
    let mut ip = std::net::Ipv4Addr::UNSPECIFIED;
    let mut port = 0u16;

    let mut off = 20;
    while off + 4 <= end {
        let attr_type = u16::from_be_bytes([msg[off], msg[off + 1]]);
        let attr_len = u16::from_be_bytes([msg[off + 2], msg[off + 3]]) as usize;
        let value = msg.get(off + 4..off + 4 + attr_len)?;
        match attr_type {
            ATTR_XOR_MAPPED_ADDRESS if attr_len >= 8 => {
                let xport = u16::from_be_bytes([value[2], value[3]]) ^ (MAGIC_COOKIE >> 16) as u16;
                let xip = u32::from_be_bytes([value[4], value[5], value[6], value[7]])
                    ^ MAGIC_COOKIE;
                ip = std::net::Ipv4Addr::from(xip);
                port = xport;
            }
            ATTR_MAPPED_ADDRESS if attr_len >= 8 => {
                port = u16::from_be_bytes([value[2], value[3]]);
                ip = std::net::Ipv4Addr::new(value[4], value[5], value[6], value[7]);
            }
            _ => {}
        }
        // Attributes are padded to 4-byte boundaries.
        off += 4 + attr_len.div_ceil(4) * 4;
    }

    if ip.is_unspecified() {
        None
    } else {
        Some(SocketAddr::new(ip.into(), port))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_xor_mapped_address() {
        let cookie = MAGIC_COOKIE.to_be_bytes();
        // 20-byte header + 4-byte attr header + 8-byte value.
        let mut msg = vec![0u8; 20 + 4 + 8];
        msg[0..2].copy_from_slice(&BINDING_SUCCESS.to_be_bytes());
        msg[2..4].copy_from_slice(&12u16.to_be_bytes()); // attrs only
        msg[4..8].copy_from_slice(&cookie);

        // Attribute header: type 0x0020, value length 8.
        let v = &mut msg[20..];
        v[0] = 0x00;
        v[1] = 0x20;
        v[2] = 0x00;
        v[3] = 0x08;
        // Value: reserved, family IPv4, XORed port, XORed address.
        let port: u16 = 51313;
        let xport = port ^ (MAGIC_COOKIE >> 16) as u16;
        v[6..8].copy_from_slice(&xport.to_be_bytes());
        let ip: u32 = u32::from(std::net::Ipv4Addr::new(203, 0, 113, 7));
        let xip = ip ^ MAGIC_COOKIE;
        v[8..12].copy_from_slice(&xip.to_be_bytes());

        let addr = parse_mapped_address(&msg).expect("should parse");
        assert_eq!(addr.port(), port);
        assert_eq!(
            addr.ip(),
            std::net::IpAddr::V4(std::net::Ipv4Addr::new(203, 0, 113, 7))
        );
    }
}
