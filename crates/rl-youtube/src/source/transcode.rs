//! Decoders that turn a container's frames into 48 kHz Opus, and the pipe that runs them.

use super::*;

/// A decoder → 48 kHz → Opus chain fed one compressed frame at a time.
pub(super) trait Transcode: Send + 'static {
    fn feed(&mut self, frame: &[u8], out: &mut Vec<Vec<u8>>) -> Result<(), String>;

    /// When reading started from an estimated position past the target (a seek without an
    /// index): the time of the first audio, so the timeline says where playing really starts.
    fn begins_at(&self) -> Option<u64> {
        None
    }
}

impl Transcode for AacToOpus {
    fn feed(&mut self, frame: &[u8], out: &mut Vec<Vec<u8>>) -> Result<(), String> {
        AacToOpus::feed(self, frame, out)
    }
}

impl Transcode for Mp3ToOpus {
    fn feed(&mut self, frame: &[u8], out: &mut Vec<Vec<u8>>) -> Result<(), String> {
        Mp3ToOpus::feed(self, frame, out)
    }
}

/// Ogg Vorbis bytes → packets → PCM → Opus. The three header packets set the decoder up; a new
/// identification header (a chained file, a radio's next song) sets it up again. The output
/// before `skip_ms` is dropped (a seek decodes from the start).
pub(super) struct VorbisToOpus {
    reader: OggReader,
    ident: Option<Vec<u8>>,
    decoder: Option<rl_media::vorbis::VorbisDecoder>,
    pcm: Option<PcmToOpus>,
    skip_ms: u64,
    samples: Vec<f32>,
    ordered: Vec<f32>,
    /// Reading from the middle of the file (a seek): the sample to start at, and the granule
    /// position of the first page end seen (the timeline is known from there).
    seek: Option<(u64, Option<u64>)>,
    /// The audio after a seek starts past the target ([`Transcode::begins_at`]).
    late_ms: Option<u64>,
    /// The granule position time 0 is at ([`VorbisHead::base`]).
    base: u64,
}

impl Transcode for VorbisToOpus {
    fn feed(&mut self, bytes: &[u8], out: &mut Vec<Vec<u8>>) -> Result<(), String> {
        use rl_media::vorbis::{VorbisDecoder, is_header, wav_order};
        self.reader.feed(bytes);
        while let Some((p, granule)) = self.reader.next_packet_with_granule() {
            if let Some((target, start)) = self.seek {
                let Some(d) = self.decoder.as_mut() else {
                    continue;
                };
                // Header packets (bytes from the file's start) are no anchor: their pages'
                // granule position is 0, not the time of the audio after them.
                if is_header(&p) {
                    continue;
                }
                match start {
                    // Packets before the first page end are dropped: their time is unknown.
                    None => {
                        if granule.is_some() {
                            self.seek = Some((target, granule));
                        }
                    }
                    // The first packet after it fills the overlap (no output); the audio of the
                    // next one starts half a block later (its neighbour taken to be the same
                    // size: at most ~10 ms off).
                    Some(g) => {
                        d.reset();
                        self.samples.clear();
                        let _ = d.decode(&p, &mut self.samples);
                        let begin = g.saturating_add(d.last_block() as u64 / 2);
                        let rate = u64::from(d.info().rate);
                        // Page times are the file's (untrusted): what is dropped is never more
                        // than the target itself, and computed without overflow.
                        let skip = target.saturating_sub(begin).min(target - self.base);
                        let skip_ms = skip.saturating_mul(1000) / rate;
                        if let Some(z) = self.pcm.as_mut() {
                            z.reset(skip_ms);
                        }
                        if begin > target {
                            self.late_ms = Some((begin - self.base).saturating_mul(1000) / rate);
                        }
                        self.seek = None;
                    }
                }
                continue;
            }
            if is_header(&p) {
                match p[0] {
                    1 => {
                        self.ident = Some(p);
                        self.decoder = None;
                    }
                    5 => {
                        let ident = self
                            .ident
                            .as_deref()
                            .ok_or("Vorbis setup before its identification")?;
                        let d = VorbisDecoder::new(ident, &p)?;
                        let i = d.info();
                        // A new song of a radio (a chained stream) keeps the chain unless its
                        // rate or channel count differs: rebuilding it resets the encoder.
                        let same = self.pcm.as_ref().is_some_and(|z| {
                            z.rate() == i.rate && z.channels() == usize::from(i.channels)
                        });
                        if !same {
                            // What the old chain still had to drop (a target past its link)
                            // carries over.
                            let pending = self.pcm.as_ref().map_or(0, PcmToOpus::pending_skip_ms);
                            let mut z = PcmToOpus::new(i.rate, usize::from(i.channels))?;
                            z.reset(self.skip_ms.saturating_add(pending));
                            self.skip_ms = 0;
                            self.pcm = Some(z);
                        }
                        self.decoder = Some(d);
                    }
                    _ => {}
                }
                continue;
            }
            let (Some(d), Some(z)) = (self.decoder.as_mut(), self.pcm.as_mut()) else {
                continue;
            };
            self.samples.clear();
            if let Err(e) = d.decode(&p, &mut self.samples) {
                debug!("Vorbis packet skipped: {e}");
                continue;
            }
            let ch = usize::from(d.info().channels);
            let map = wav_order(ch);
            self.ordered.clear();
            for f in self.samples.chunks_exact(ch) {
                self.ordered.extend(map.iter().map(|&i| f[i]));
            }
            z.feed(&self.ordered, out)?;
        }
        Ok(())
    }

    fn begins_at(&self) -> Option<u64> {
        self.late_ms
    }
}

impl VorbisToOpus {
    pub(super) fn new(target_ms: u64) -> Self {
        VorbisToOpus {
            reader: OggReader::vorbis(),
            ident: None,
            decoder: None,
            pcm: None,
            skip_ms: target_ms,
            samples: Vec::new(),
            ordered: Vec::new(),
            seek: None,
            late_ms: None,
            base: 0,
        }
    }

    /// Set up from header packets read elsewhere, to continue stream `serial` from the middle
    /// of the file at `target_ms`.
    pub(super) fn from_middle(head: &VorbisHead, target_ms: u64) -> Result<Self, String> {
        let d = rl_media::vorbis::VorbisDecoder::new(&head.ident, &head.setup)?;
        let i = d.info();
        let mut z = Self::new(0);
        z.pcm = Some(PcmToOpus::new(i.rate, usize::from(i.channels))?);
        let target = target_ms.saturating_mul(u64::from(i.rate)) / 1000;
        z.seek = Some((target.saturating_add(head.base), None));
        z.base = head.base;
        z.ident = Some(head.ident.clone());
        z.decoder = Some(d);
        z.reader.continue_stream(head.serial);
        Ok(z)
    }
}

/// FLAC bytes (any split, possibly from the middle of the file) → frames → PCM → Opus. An
/// empty feed marks the end of the stream (the last frame is taken).
pub(super) struct FlacToOpus {
    pub(super) reader: rl_media::flac::FrameReader,
    pub(super) pcm: PcmToOpus,
    /// The sample to start at; what comes before it in the first frames is dropped.
    pub(super) target_sample: u64,
    pub(super) started: bool,
    pub(super) samples: Vec<f32>,
    /// The first frame came after the target ([`Transcode::begins_at`]).
    pub(super) late_ms: Option<u64>,
}

impl Transcode for FlacToOpus {
    fn feed(&mut self, bytes: &[u8], out: &mut Vec<Vec<u8>>) -> Result<(), String> {
        if bytes.is_empty() {
            self.reader.end();
        } else {
            self.reader.feed(bytes);
        }
        while let Some(f) = self.reader.next_frame()? {
            if !self.started {
                self.started = true;
                let rate = u64::from(self.pcm.rate());
                let skip = self.target_sample.saturating_sub(f.sample) * 1000 / rate;
                self.pcm.reset(skip);
                if f.sample > self.target_sample {
                    self.late_ms = Some(f.sample.saturating_mul(1000) / rate);
                }
            }
            self.samples.clear();
            rl_media::flac::to_f32(&f.samples, f.bits, &mut self.samples);
            self.pcm.feed(&self.samples, out)?;
        }
        Ok(())
    }

    fn begins_at(&self) -> Option<u64> {
        self.late_ms
    }
}

/// WAV bytes (any split) → PCM → Opus.
pub(super) struct WavToOpus {
    pub(super) format: rl_media::wav::WavFormat,
    pub(super) pcm: PcmToOpus,
    /// A partial frame left from the last chunk.
    pub(super) rest: Vec<u8>,
    pub(super) samples: Vec<f32>,
}

impl Transcode for WavToOpus {
    fn feed(&mut self, bytes: &[u8], out: &mut Vec<Vec<u8>>) -> Result<(), String> {
        self.rest.extend_from_slice(bytes);
        self.samples.clear();
        let used = rl_media::wav::decode(&self.format, &self.rest, &mut self.samples);
        self.rest.drain(..used);
        self.pcm.feed(&self.samples, out)
    }
}

/// AAC / MP3 → Opus for one opening: batches on tokio's blocking pool (see `run_mp4`), the
/// packets sent with consecutive 20 ms times from the target.
pub(super) struct Pipe {
    /// `None` only while a batch is on the blocking pool (or after a failed one).
    z: Option<Box<dyn Transcode>>,
    first_time: u64,
    k: u64,
}

impl Pipe {
    /// Any chain, fed from `start_ms` (at most `target_ms`; the part before the target is
    /// dropped by the chain itself).
    pub(super) fn with(z: Box<dyn Transcode>, target_ms: u64, start_ms: u64) -> Self {
        Pipe {
            z: Some(z),
            first_time: target_ms.max(start_ms),
            k: 0,
        }
    }

    /// MP3 frames from `start_ms` (at most `target_ms`; the part before the target is dropped).
    pub(super) async fn mp3(
        target_ms: u64,
        start_ms: u64,
        sender: &mpsc::Sender<SourceEvent>,
    ) -> Option<Self> {
        let mut z = match Mp3ToOpus::new() {
            Ok(z) => z,
            Err(e) => {
                let _ = sender.send(SourceEvent::Error(e)).await;
                return None;
            }
        };
        info!("re-encoding MP3 → Opus");
        z.reset(target_ms.saturating_sub(start_ms));
        Some(Pipe {
            z: Some(Box::new(z)),
            first_time: target_ms.max(start_ms),
            k: 0,
        })
    }

    /// `start_ms`: time of the first AAC frame that will be fed (at most `target_ms`; the part
    /// before the target is dropped). `None`: the decoder could not be made (the error is sent).
    pub(super) async fn new(
        asc: &[u8],
        target_ms: u64,
        start_ms: u64,
        sender: &mpsc::Sender<SourceEvent>,
    ) -> Option<Self> {
        let mut z = match AacToOpus::new(asc) {
            Ok(z) => z,
            Err(e) => {
                let _ = sender.send(SourceEvent::Error(e)).await;
                return None;
            }
        };
        if z.core_only() {
            tracing::warn!("HE-AAC: SBR not decoded, only the core (~11 kHz band) will play");
        } else if z.aac_rate() <= 24_000 {
            // Implicit (unsignalled) SBR HE-AAC also looks like this: if an SBR payload is seen
            // in the first frame, the decoder enables SBR and the rate doubles.
            tracing::warn!(
                rate = z.aac_rate(),
                "AAC with low sample rate: without an SBR payload the treble band will be missing"
            );
        } else {
            info!(rate = z.aac_rate(), "re-encoding AAC → Opus");
        }
        z.reset(target_ms.saturating_sub(start_ms));
        Some(Pipe {
            z: Some(Box::new(z)),
            first_time: target_ms.max(start_ms),
            k: 0,
        })
    }

    /// Encodes `job` (AAC frames) and sends the packets. `false`: the receiver is gone.
    pub(super) async fn push(
        &mut self,
        job: Vec<Vec<u8>>,
        sender: &mpsc::Sender<SourceEvent>,
    ) -> Result<bool, String> {
        let mut z = self.z.take().ok_or("AAC pipe used after a failure")?;
        let permit = aac_workers()
            .acquire()
            .await
            .map_err(|e| format!("AAC pool: {e}"))?;
        let (z, packets) = tokio::task::spawn_blocking(move || {
            let mut packets = Vec::new();
            for c in &job {
                // A single corrupt frame should not stop the stream.
                if let Err(e) = z.feed(c, &mut packets) {
                    debug!("audio frame skipped: {e}");
                }
            }
            (z, packets)
        })
        .await
        .map_err(|e| format!("AAC worker: {e}"))?;
        drop(permit);
        if self.k == 0
            && let Some(t) = z.begins_at()
        {
            self.first_time = self.first_time.max(t);
        }
        self.z = Some(z);
        for p in packets {
            let event = SourceEvent::Frame {
                data: p,
                time_ms: self.first_time + self.k * 20,
            };
            self.k += 1;
            if sender.send(event).await.is_err() {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
