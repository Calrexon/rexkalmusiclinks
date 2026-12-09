//! DAVE binary WebSocket frames (opcodes 25–30).
//!
//! Server → client: `[seq u16 BE][opcode u8][payload]`.
//! Client → server: `[opcode u8][payload]` (no sequence number).

/// Binary frame from the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerFrame<'a> {
    pub seq: u16,
    pub op: u8,
    pub payload: &'a [u8],
}

/// Parses a binary frame from the server. A frame shorter than 3 bytes is an error.
pub fn parse_server_frame(data: &[u8]) -> Option<ServerFrame<'_>> {
    if data.len() < 3 {
        return None;
    }
    Some(ServerFrame {
        seq: u16::from_be_bytes([data[0], data[1]]),
        op: data[2],
        payload: &data[3..],
    })
}

/// Builds a binary frame for the client to send.
pub fn client_frame(op: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(1 + payload.len());
    v.push(op);
    v.extend_from_slice(payload);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_frame() {
        let c = parse_server_frame(&[0x01, 0x02, 25, 0xAA, 0xBB]).unwrap();
        assert_eq!(c.seq, 0x0102);
        assert_eq!(c.op, 25);
        assert_eq!(c.payload, &[0xAA, 0xBB]);
        assert_eq!(
            parse_server_frame(&[0, 1, 30]).unwrap().payload,
            &[] as &[u8]
        );
        assert!(parse_server_frame(&[0, 1]).is_none());
    }

    #[test]
    fn client_frame_without_seq() {
        assert_eq!(client_frame(26, &[1, 2, 3]), vec![26, 1, 2, 3]);
    }
}
