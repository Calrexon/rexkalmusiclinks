//! UDP IP discovery: we ask the Discord voice server for our own external IP and port.
//!
//! 74-byte packet, numbers big-endian (`docs/ses-agi-dave-notlari.md` §6):
//! `[type u16][length u16 = 70][ssrc u32][address 64 bytes, null-terminated][port u16]`.
//! Type 0x1 is a request, 0x2 a response.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, bail};
use tokio::net::UdpSocket;

pub const PACKET_SIZE: usize = 74;
const REQUEST: u16 = 0x1;
const RESPONSE: u16 = 0x2;
const LENGTH: u16 = 70;

pub fn request_packet(ssrc: u32) -> [u8; PACKET_SIZE] {
    let mut p = [0u8; PACKET_SIZE];
    p[0..2].copy_from_slice(&REQUEST.to_be_bytes());
    p[2..4].copy_from_slice(&LENGTH.to_be_bytes());
    p[4..8].copy_from_slice(&ssrc.to_be_bytes());
    p
}

/// Extracts the external address and port from the response.
pub fn parse_response(data: &[u8], expected_ssrc: u32) -> anyhow::Result<(String, u16)> {
    if data.len() < PACKET_SIZE {
        bail!("IP discovery response too short: {} bytes", data.len());
    }
    let kind = u16::from_be_bytes([data[0], data[1]]);
    if kind != RESPONSE {
        bail!("unexpected IP discovery response type: {kind:#x}");
    }
    let ssrc = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
    if ssrc != expected_ssrc {
        bail!("IP discovery response is for another SSRC: {ssrc}");
    }
    let address_field = &data[8..72];
    let end = address_field.iter().position(|&b| b == 0).unwrap_or(64);
    let address = std::str::from_utf8(&address_field[..end])
        .context("IP discovery address is not UTF-8")?
        .to_owned();
    if address.is_empty() {
        bail!("IP discovery response has an empty address");
    }
    let port = u16::from_be_bytes([data[72], data[73]]);
    Ok((address, port))
}

/// Sends a discovery packet from the socket to the server and waits for the response (3 tries,
/// 2 s each).
///
/// The socket must be kept for the whole connection: RTP (M3) leaves from the same local port,
/// and Discord matches this port with the address we learned from the discovery response.
pub async fn discover(
    socket: &UdpSocket,
    server: SocketAddr,
    ssrc: u32,
) -> anyhow::Result<(String, u16)> {
    let request = request_packet(ssrc);
    let mut buf = [0u8; 128];
    for attempt in 1..=3 {
        socket.send_to(&request, server).await?;
        match tokio::time::timeout(Duration::from_secs(2), socket.recv_from(&mut buf)).await {
            Ok(Ok((n, from))) if from == server => return parse_response(&buf[..n], ssrc),
            Ok(Ok((_, from))) => {
                tracing::warn!(%from, "IP discovery: packet from unexpected source")
            }
            Ok(Err(error)) => return Err(error.into()),
            Err(_) => tracing::warn!(attempt, "no IP discovery response"),
        }
    }
    bail!("IP discovery got no response in 3 attempts ({server})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_format() {
        let p = request_packet(0x0102_0304);
        assert_eq!(&p[..8], &[0, 1, 0, 70, 1, 2, 3, 4]);
        assert!(p[8..].iter().all(|&b| b == 0));
    }

    fn response(ssrc: u32, address: &str, port: u16) -> [u8; PACKET_SIZE] {
        let mut p = [0u8; PACKET_SIZE];
        p[0..2].copy_from_slice(&RESPONSE.to_be_bytes());
        p[2..4].copy_from_slice(&LENGTH.to_be_bytes());
        p[4..8].copy_from_slice(&ssrc.to_be_bytes());
        p[8..8 + address.len()].copy_from_slice(address.as_bytes());
        p[72..74].copy_from_slice(&port.to_be_bytes());
        p
    }

    #[test]
    fn response_is_parsed() {
        let (a, p) = parse_response(&response(7, "203.0.113.5", 50123), 7).unwrap();
        assert_eq!(a, "203.0.113.5");
        assert_eq!(p, 50123);
    }

    #[test]
    fn bad_responses() {
        assert!(parse_response(&[0; 10], 7).is_err());
        assert!(parse_response(&response(8, "1.2.3.4", 1), 7).is_err());
        assert!(parse_response(&response(7, "", 1), 7).is_err());
        let mut request_type = response(7, "1.2.3.4", 1);
        request_type[1] = 1;
        assert!(parse_response(&request_type, 7).is_err());
    }
}
