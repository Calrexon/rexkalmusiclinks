//! AudioSpecificConfig (ISO/IEC 14496-3 §1.6.2.1) and GASpecificConfig: object type, sample
//! rate, channels, SBR signalling (explicit hierarchical or the backward compatible 0x2B7 sync
//! extension).

use super::bit::{AacResult, BitReader};

pub const SAMPLE_RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asc {
    /// Core object type (2 = AAC-LC).
    pub object_type: u8,
    /// Sample rate of the core and its index.
    pub sample_rate: u32,
    pub rate_index: usize,
    pub channels: u8,
    /// Output (extended) sample rate if there is SBR. `None`: no SBR signalling (may be implicit).
    pub sbr_rate: Option<u32>,
    /// Parametric stereo (HE-AAC v2) signalling.
    pub ps: bool,
}

fn read_object_type(b: &mut BitReader) -> AacResult<u8> {
    let t = b.read(5)? as u8;
    Ok(if t == 31 { 32 + b.read(6)? as u8 } else { t })
}

fn read_sample_rate(b: &mut BitReader) -> AacResult<(u32, usize)> {
    let i = b.read(4)? as usize;
    if i == 15 {
        let o = b.read(24)?;
        // Explicit rate: the nearest standard index.
        let s = SAMPLE_RATES
            .iter()
            .enumerate()
            .min_by_key(|(_, r)| (i64::from(**r) - i64::from(o)).abs())
            .map(|(k, _)| k)
            .unwrap_or(4);
        return Ok((o, s));
    }
    let o = *SAMPLE_RATES
        .get(i)
        .ok_or_else(|| format!("invalid sample rate index {i}"))?;
    Ok((o, i))
}

pub fn parse(data: &[u8]) -> AacResult<Asc> {
    let mut b = BitReader::new(data);
    let mut object_type = read_object_type(&mut b)?;
    let (mut sample_rate, mut rate_index) = read_sample_rate(&mut b)?;
    let channels = b.read(4)? as u8;
    let mut sbr_rate = None;
    let mut ps = false;
    if object_type == 5 || object_type == 29 {
        ps = object_type == 29;
        let (o, _) = read_sample_rate(&mut b)?;
        sbr_rate = Some(o);
        object_type = read_object_type(&mut b)?;
    }
    if object_type != 2 {
        return Err(format!(
            "AAC object type {object_type} is not supported (LC only)"
        ));
    }
    // GASpecificConfig
    if b.bit()? {
        return Err("960-sample frames are not supported".into());
    }
    if b.bit()? {
        b.skip(14)?; // core coder delay
    }
    let _extension = b.bit()?;
    if channels == 0 {
        return Err("channel layout via PCE is not supported".into());
    }
    // Backward compatible SBR signalling (sync extension).
    if sbr_rate.is_none() && b.remaining() >= 16 {
        let mut c = b.clone();
        if c.read(11)? == 0x2B7 && read_object_type(&mut c)? == 5 && c.bit()? {
            let (o, _) = read_sample_rate(&mut c)?;
            sbr_rate = Some(o);
            if c.remaining() >= 12 && c.read(11)? == 0x548 && c.bit()? {
                ps = true;
            }
        }
    }
    // The core rate was already read in the explicit hierarchical signalling.
    if let Some(_s) = sbr_rate {
        // Some files give the core index as 15; the index was rounded to the nearest one above.
        rate_index = rate_index.min(SAMPLE_RATES.len() - 1);
        sample_rate = sample_rate.max(1);
    }
    Ok(Asc {
        object_type,
        sample_rate,
        rate_index,
        channels,
        sbr_rate,
        ps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn examples() {
        // LC 44.1 kHz stereo.
        let a = parse(&[0x12, 0x10]).unwrap();
        assert_eq!(
            (a.object_type, a.sample_rate, a.channels, a.sbr_rate),
            (2, 44_100, 2, None)
        );
        // YouTube itag 18 HE-AAC: SBR, core 22.05 kHz, extension 44.1 kHz.
        let a = parse(&[0x2B, 0x92, 0x08, 0x00]).unwrap();
        assert_eq!(
            (a.object_type, a.sample_rate, a.channels, a.sbr_rate),
            (2, 22_050, 2, Some(44_100))
        );
        // As written by ffmpeg (LC + 3-byte sync extension: no SBR).
        let a = parse(&[0x12, 0x10, 0x56, 0xE5, 0x00]).unwrap();
        assert_eq!(a.sbr_rate, None);
        // Backward compatible SBR signalling: LC 24 kHz + 0x2B7 + SBR 48 kHz.
        let a = parse(&[0x13, 0x10, 0x56, 0xE5, 0x98]).unwrap();
        assert_eq!((a.sample_rate, a.sbr_rate), (24_000, Some(48_000)));
    }
}
