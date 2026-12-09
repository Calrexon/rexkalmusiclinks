//! Ogg Opus reader (RFC 3533 Ogg container + RFC 7845 Ogg Opus). The "play from file" source of
//! M3; YouTube's WebM/Opus comes in M5 with a separate parser.
//!
//! Pages are verified with CRC-32; packets are joined from the segment table (including packets
//! that cross a page boundary). The first packet is `OpusHead`, the second `OpusTags`; the rest
//! are audio packets.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OggError {
    /// No "OggS" marker, or the page is truncated.
    BadPage(usize),
    /// The page's CRC does not match.
    Crc(usize),
    /// The first packet is not OpusHead.
    NotOpus,
}

impl fmt::Display for OggError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OggError::BadPage(k) => write!(f, "Ogg page is corrupt (byte {k})"),
            OggError::Crc(k) => write!(f, "Ogg page has a bad CRC (byte {k})"),
            OggError::NotOpus => write!(f, "Ogg stream is not Opus (no OpusHead)"),
        }
    }
}

impl std::error::Error for OggError {}

/// A parsed Ogg Opus stream.
#[derive(Debug, Clone)]
pub struct OggOpus {
    pub channels: u8,
    /// Number of samples the decoder drops at the start (48 kHz).
    pub pre_skip: u16,
    /// Audio packets (each one an Opus packet, put into RTP as is).
    pub packets: Vec<Vec<u8>>,
}

/// Ogg's CRC-32: polynomial 0x04C11DB7, not reflected, initial value 0 (a page's checksum is
/// this over the page with its checksum field zeroed).
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0;
    for &b in data {
        crc ^= u32::from(b) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04C1_1DB7
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// Extracts all packets (headers included) in order.
fn packets(data: &[u8]) -> Result<Vec<Vec<u8>>, OggError> {
    let mut result = Vec::new();
    let mut open: Vec<u8> = Vec::new();
    let mut k = 0;
    while k < data.len() {
        if data.len() < k + 27 || &data[k..k + 4] != b"OggS" {
            return Err(OggError::BadPage(k));
        }
        let segment_count = data[k + 26] as usize;
        let table_end = k + 27 + segment_count;
        if data.len() < table_end {
            return Err(OggError::BadPage(k));
        }
        let table = &data[k + 27..table_end];
        let body: usize = table.iter().map(|&s| s as usize).sum();
        let page_end = table_end + body;
        if data.len() < page_end {
            return Err(OggError::BadPage(k));
        }
        // The CRC is computed over the page with the CRC field zeroed.
        let mut page = data[k..page_end].to_vec();
        let stored = u32::from_le_bytes(page[22..26].try_into().unwrap());
        page[22..26].fill(0);
        // Under the fuzzer the checksum is skipped, otherwise it never gets past the first page.
        if !cfg!(fuzzing) && crc32(&page) != stored {
            return Err(OggError::Crc(k));
        }
        let mut pos = table_end;
        for &s in table {
            open.extend_from_slice(&data[pos..pos + s as usize]);
            pos += s as usize;
            // A segment smaller than 255 ends the packet; 255 continues in the next segment.
            if s < 255 {
                result.push(std::mem::take(&mut open));
            }
        }
        k = page_end;
    }
    Ok(result)
}

/// Reads an Ogg Opus file.
pub fn read(data: &[u8]) -> Result<OggOpus, OggError> {
    let mut p = packets(data)?.into_iter();
    let head = p.next().ok_or(OggError::NotOpus)?;
    if head.len() < 19 || &head[..8] != b"OpusHead" {
        return Err(OggError::NotOpus);
    }
    let _tags = p.next();
    Ok(OggOpus {
        channels: head[9],
        pre_skip: u16::from_le_bytes([head[10], head[11]]),
        packets: p.collect(),
    })
}

/// Duration of an Opus packet in 48 kHz samples (RFC 6716 §3.1, TOC byte).
pub fn packet_samples(packet: &[u8]) -> Option<u32> {
    let toc = *packet.first()?;
    let config = toc >> 3;
    // Duration of a single frame (48 kHz samples): SILK 10/20/40/60, hybrid 10/20, CELT 2.5/5/10/20 ms.
    let frame = match config {
        0..=11 => [480, 960, 1920, 2880][(config % 4) as usize],
        12..=15 => [480, 960][(config % 2) as usize],
        _ => [120, 240, 480, 960][(config % 4) as usize],
    };
    let count = match toc & 0x03 {
        0 => 1,
        1 | 2 => 2,
        _ => u32::from(*packet.get(1)? & 0x3f),
    };
    Some(frame * count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_second_file() {
        let data = include_bytes!("../tests/data/one-second.opus");
        let o = read(data).unwrap();
        assert_eq!(o.channels, 2);
        // 1 s / 20 ms = 50 packets (the encoder may add one packet at the end).
        assert!((50..=52).contains(&o.packets.len()), "{}", o.packets.len());
        assert!(
            o.packets.iter().all(|p| packet_samples(p) == Some(960)),
            "all 20 ms"
        );
    }

    #[test]
    fn bad_page_and_crc() {
        let mut data = include_bytes!("../tests/data/one-second.opus").to_vec();
        assert!(matches!(read(&data[1..]), Err(OggError::BadPage(0))));
        let n = data.len() - 10;
        data[n] ^= 1;
        assert!(matches!(read(&data), Err(OggError::Crc(_))));
    }

    #[test]
    fn toc_durations() {
        assert_eq!(packet_samples(&[0xFC]), Some(960)); // CELT FB 20 ms, single frame
        assert_eq!(packet_samples(&[0xF8, 0xFF, 0xFE]), Some(960)); // silence frame
        assert_eq!(packet_samples(&[0x19]), Some(2880 * 2)); // SILK 60 ms (config 3), two frames
    }
}

/// Ogg Opus read as it arrives (internet radio, files over HTTP): pages may come in any pieces.
/// Junk and broken pages are skipped (it resyncs on the next "OggS"). Header packets are left
/// out wherever they appear: an Icecast stream starts a new logical stream (new `OpusHead`,
/// `OpusTags`) at every song. A logical stream that is not Opus (Vorbis, FLAC, video) is ignored;
/// if no Opus stream is ever found, [`OggReader::unsupported`] says what was there.
#[derive(Default)]
pub struct OggReader {
    /// Read Vorbis instead of Opus ([`OggReader::vorbis`]).
    vorbis: bool,
    pending: Vec<u8>,
    /// Serial number of the Opus logical stream being read.
    serial: Option<u32>,
    /// A packet continuing on the next page.
    open: Vec<u8>,
    /// The packet being read went past [`MAX_PACKET`]: its rest is skipped.
    oversized: bool,
    /// Complete packets, each with the page's granule position if it is the last packet
    /// completed on its page.
    packets: std::collections::VecDeque<(Vec<u8>, Option<u64>)>,
    other: Option<&'static str>,
}

/// Most bytes kept while looking for a page (a page is at most ~64 KiB).
const MAX_PENDING: usize = 128 * 1024;
/// Largest packet kept (a comment header with cover art is the largest real one); a longer one
/// is dropped as it arrives instead of growing without end.
const MAX_PACKET: usize = 16 * 1024 * 1024;

impl OggReader {
    pub fn new() -> Self {
        Self::default()
    }

    /// A reader of Ogg Vorbis: its packets come out with the three header packets kept (a new
    /// identification header starts a new logical stream: chained files, radio).
    pub fn vorbis() -> Self {
        OggReader {
            vorbis: true,
            ..Self::default()
        }
    }

    /// The next Opus audio packet.
    pub fn next_packet(&mut self) -> Option<Vec<u8>> {
        self.packets.pop_front().map(|(p, _)| p)
    }

    /// The next packet and, if it is the last one completed on its page, the page's granule
    /// position (for Vorbis: the stream's sample count at the end of this packet).
    pub fn next_packet_with_granule(&mut self) -> Option<(Vec<u8>, Option<u64>)> {
        self.packets.pop_front()
    }

    /// The serial number of the stream being read.
    pub fn serial(&self) -> Option<u32> {
        self.serial
    }

    /// Reads the logical stream `serial` from the middle (after a seek): its pages are taken
    /// without waiting for a beginning-of-stream page.
    pub fn continue_stream(&mut self, serial: u32) {
        self.serial = Some(serial);
        self.open.clear();
        self.oversized = false;
        self.pending.clear();
        self.packets.clear();
        self.other = None;
    }

    /// What the stream holds instead of Opus, while no Opus stream has been seen.
    pub fn unsupported(&self) -> Option<&'static str> {
        if self.serial.is_some() {
            None
        } else {
            self.other
        }
    }

    pub fn feed(&mut self, data: &[u8]) {
        self.pending.extend_from_slice(data);
        let mut k = 0;
        loop {
            let Some(at) = find(&self.pending[k..], b"OggS") else {
                // Keep the last 3 bytes: "OggS" may be split.
                k = self.pending.len().saturating_sub(3).max(k);
                break;
            };
            k += at;
            let d = &self.pending[k..];
            if d.len() < 27 {
                break;
            }
            let segments = d[26] as usize;
            if d.len() < 27 + segments {
                break;
            }
            let table = &d[27..27 + segments];
            let size = 27 + segments + table.iter().map(|&s| s as usize).sum::<usize>();
            if d.len() < size {
                break;
            }
            let mut page = d[..size].to_vec();
            let stored = u32::from_le_bytes(page[22..26].try_into().unwrap());
            page[22..26].fill(0);
            if !cfg!(fuzzing) && crc32(&page) != stored {
                k += 1; // not a real page start
                continue;
            }
            page[22..26].copy_from_slice(&stored.to_le_bytes());
            self.page(&page);
            k += size;
        }
        self.pending.drain(..k);
        if self.pending.len() > MAX_PENDING {
            self.pending.clear();
        }
    }

    fn page(&mut self, p: &[u8]) {
        let flags = p[5];
        let serial = u32::from_le_bytes(p[14..18].try_into().unwrap());
        let segments = p[26] as usize;
        let table = &p[27..27 + segments];
        let mut pos = 27 + segments;
        let first_body = &p[pos..];
        // Beginning of a logical stream: Opus or something else.
        if flags & 0x02 != 0 {
            let wanted = if self.vorbis {
                first_body.first() == Some(&1) && first_body.get(1..7) == Some(b"vorbis")
            } else {
                first_body.starts_with(b"OpusHead")
            };
            if wanted {
                self.serial = Some(serial);
                self.open.clear();
            } else if self.serial.is_none() {
                self.other = Some(if first_body.starts_with(b"OpusHead") {
                    "Ogg Opus"
                } else if first_body.get(1..7) == Some(b"vorbis") {
                    "Ogg Vorbis"
                } else if first_body.get(1..5) == Some(b"FLAC") {
                    "Ogg FLAC"
                } else {
                    "an Ogg stream that is not Opus"
                });
            }
        }
        if self.serial != Some(serial) {
            return;
        }
        // A page that does not continue a packet drops a dangling one.
        if flags & 0x01 == 0 {
            self.open.clear();
            self.oversized = false;
        }
        let mut completed = false;
        for &s in table {
            if self.oversized || self.open.len() + usize::from(s) > MAX_PACKET {
                self.open = Vec::new();
                self.oversized = true;
            } else {
                self.open.extend_from_slice(&p[pos..pos + s as usize]);
            }
            pos += s as usize;
            if s < 255 {
                let packet = std::mem::take(&mut self.open);
                if std::mem::take(&mut self.oversized) {
                    continue;
                }
                let header = !self.vorbis
                    && (packet.starts_with(b"OpusHead") || packet.starts_with(b"OpusTags"));
                if !header && !packet.is_empty() {
                    self.packets.push_back((packet, None));
                    completed = true;
                }
            }
        }
        // The page's granule position belongs to the last packet completed on it.
        let granule = u64::from_le_bytes(p[6..14].try_into().unwrap_or([0xFF; 8]));
        if completed && granule != u64::MAX {
            if let Some(last) = self.packets.back_mut() {
                last.1 = Some(granule);
            }
        }
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod reader_tests {
    use super::*;

    const FILE: &[u8] = include_bytes!("../tests/data/one-second.opus");

    fn all(r: &mut OggReader) -> Vec<Vec<u8>> {
        std::iter::from_fn(|| r.next_packet()).collect()
    }

    /// One page of stream 7 with the given segment table and body.
    fn page(flags: u8, table: &[u8], body: &[u8]) -> Vec<u8> {
        let mut p = b"OggS\x00".to_vec();
        p.push(flags);
        p.extend_from_slice(&[0; 8]);
        p.extend_from_slice(&7u32.to_le_bytes());
        p.extend_from_slice(&[0; 8]);
        p.push(table.len() as u8);
        p.extend_from_slice(table);
        p.extend_from_slice(body);
        let crc = crc32(&p);
        p[22..26].copy_from_slice(&crc.to_le_bytes());
        p
    }

    #[test]
    fn a_packet_that_never_ends_is_dropped() {
        let mut r = OggReader::new();
        r.feed(&page(
            0x02,
            &[19],
            b"OpusHead\x01\x02\x38\x01\x80\xbb\0\0\0\0\0",
        ));
        // Over MAX_PACKET in 255-byte segments that all continue the same packet.
        let table = [255u8; 255];
        let body = vec![0xAB; 255 * 255];
        let pages = MAX_PACKET / body.len() + 2;
        for _ in 0..pages {
            r.feed(&page(0x01, &table, &body));
            assert!(r.open.len() <= MAX_PACKET);
        }
        // It ends: dropped, and the next packet comes through.
        r.feed(&page(0x01, &[3, 3], b"endnew"));
        assert_eq!(all(&mut r), vec![b"new".to_vec()]);
    }

    #[test]
    fn same_packets_in_any_pieces_and_chained() {
        let want = read(FILE).unwrap().packets;
        for piece in [1, 7, 4096] {
            let mut r = OggReader::new();
            let mut got = Vec::new();
            for c in FILE.chunks(piece) {
                r.feed(c);
                got.extend(all(&mut r));
            }
            assert_eq!(got, want, "pieces of {piece}");
        }
        // Junk before, and the file twice (a radio's next song): headers left out.
        let mut data = b"ICY 200 OK junk".to_vec();
        data.extend_from_slice(FILE);
        data.extend_from_slice(FILE);
        let mut r = OggReader::new();
        r.feed(&data);
        assert_eq!(all(&mut r).len(), 2 * want.len());
        assert!(r.unsupported().is_none());
    }

    #[test]
    fn vorbis_is_reported() {
        // A beginning-of-stream page holding a Vorbis identification header.
        let body = b"\x01vorbis\x00\x00\x00\x00\x02";
        let mut page = b"OggS\x00\x02".to_vec();
        page.extend_from_slice(&[0; 8]); // granule
        page.extend_from_slice(&7u32.to_le_bytes()); // serial
        page.extend_from_slice(&0u32.to_le_bytes()); // sequence
        page.extend_from_slice(&[0; 4]); // crc
        page.push(1);
        page.push(body.len() as u8);
        page.extend_from_slice(body);
        let crc = crc32(&page);
        page[22..26].copy_from_slice(&crc.to_le_bytes());
        let mut r = OggReader::new();
        r.feed(&page);
        assert_eq!(r.unsupported(), Some("Ogg Vorbis"));
        assert!(r.next_packet().is_none());
    }
}
