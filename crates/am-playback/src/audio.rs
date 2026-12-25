//! Local audio engine: symphonia decode → rodio output.
//!
//! Single-track engine: each play call replaces the queue with one song.

use crate::error::{PlaybackError, Result};
use std::io::{self, Read, Seek, SeekFrom};
use std::num::{NonZeroU16, NonZeroU32};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, SeekMode, SeekTo, Track, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::{Time, TimeBase, Timestamp};

/// Zero-copy `MediaSource` backed by a prefix `0..len` of an `Arc<Vec<u8>>`.
/// Eliminates the quadratic `bytes.to_vec()` copies when `PrefixDecoder`
/// re-probes a growing decrypted m4a buffer per chunklet.
struct ArcSliceSource {
    buf: Arc<Vec<u8>>,
    len: usize,
    pos: usize,
}

impl ArcSliceSource {
    fn new(buf: Arc<Vec<u8>>, len: usize) -> Self {
        let len = len.min(buf.len());
        Self { buf, len, pos: 0 }
    }
}

impl Read for ArcSliceSource {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.len {
            return Ok(0);
        }
        let avail = &self.buf[self.pos..self.len];
        let n = avail.len().min(out.len());
        out[..n].copy_from_slice(&avail[..n]);
        self.pos += n;
        Ok(n)
    }
}

impl Seek for ArcSliceSource {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let base: i64 = match style {
            SeekFrom::Start(n) => n as i64,
            SeekFrom::End(off) => self.len as i64 + off,
            SeekFrom::Current(off) => self.pos as i64 + off,
        };
        if base < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "negative seek"));
        }
        self.pos = (base as usize).min(self.len);
        Ok(self.pos as u64)
    }
}

impl MediaSource for ArcSliceSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.len as u64)
    }
}

/// True only while the output callback is alive, the player is unpaused,
/// and either the mixer still has samples or a progressive track is allowed
/// to report playing with an empty queue (not finished yet). A dead stream
/// is silence even if the queue is non-empty.
fn audible(stream_dead: bool, paused: bool, queue_empty: bool, allow_empty: bool) -> bool {
    !stream_dead && !paused && (!queue_empty || allow_empty)
}

/// Whether a cpal stream error means the device can never produce samples
/// again. An xrun (`BufferUnderrun`) is recovered in place by cpal — it is
/// an audible glitch, not a dead sink — so treating it as fatal used to
/// freeze playback (and the clock) after a single missed buffer.
fn stream_fatal(err: &rodio::cpal::StreamError) -> bool {
    !matches!(err, rodio::cpal::StreamError::BufferUnderrun)
}

#[derive(Debug, Clone, Default)]
pub struct NativeStatus {
    pub playing: bool,
    pub track_id: Option<String>,
    pub position_ms: u64,
    pub duration_ms: u64,
    /// Live loudness 0..1 (chunk RMS for progressive tracks, ±0.75s window
    /// for single-source ones). Drives the dynamic-bg animation speed.
    pub energy: f32,
    /// Active DJ mix progress in `0.0..=1.0`, or `None` outside an overlap.
    pub mix_progress: Option<f32>,
}

/// Decode audio bytes to interleaved f32 PCM + `(rate, channels, duration_ms)`.
pub fn decode_mem(bytes: &[u8]) -> Result<(Vec<f32>, u32, u16, u64)> {
    let mut pcm: Vec<f32> = Vec::new();
    let (rate, channels, duration_ms) = decode_each(bytes, &mut |buf: &[f32]| {
        pcm.extend_from_slice(buf);
        Ok(())
    })?;
    if pcm.is_empty() {
        return Err(PlaybackError::Decode("decoded zero samples".into()));
    }
    Ok((pcm, rate, channels, duration_ms))
}

/// Decode, invoking `f` with each decoded packet's interleaved f32 samples.
/// One probe + one persistent decoder (unlike the old per-prefix decode);
/// lets prefetch stream straight to the PCM file with no full-size transient.
pub fn decode_each(
    bytes: &[u8],
    f: &mut impl FnMut(&[f32]) -> Result<()>,
) -> Result<(u32, u16, u64)> {
    let opened = open_decoder(bytes, Some("m4a"))?;
    decode_opened(opened, f)
}

fn decode_opened(
    (mut format, track_id, rate, channels, mut decoder): OpenedDecoder,
    f: &mut impl FnMut(&[f32]) -> Result<()>,
) -> Result<(u32, u16, u64)> {
    let mut samples = 0u64;
    let mut tmp: Vec<f32> = Vec::new();
    while let Ok(Some(packet)) = format.next_packet() {
        if packet.track_id != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(buf) => {
                tmp.resize(buf.samples_interleaved(), 0.0);
                buf.copy_to_slice_interleaved(&mut tmp);
                samples += tmp.len() as u64;
                f(&tmp)?;
            }
            Err(_) => continue,
        }
    }
    let frames = samples / channels.max(1) as u64;
    Ok((rate, channels, frames * 1000 / rate.max(1) as u64))
}

/// Probe `bytes` and build an audio decoder for its default audio track.
/// `ext` is an advisory container hint (`Some("m4a")` for decrypted tracks,
/// `None` to sniff purely by content).
type OpenedDecoder = (
    Box<dyn symphonia::core::formats::FormatReader>,
    u32,
    u32,
    u16,
    Box<dyn symphonia::core::codecs::audio::AudioDecoder>,
);

fn open_decoder(bytes: &[u8], ext: Option<&str>) -> Result<OpenedDecoder> {
    let buf = Arc::new(bytes.to_vec());
    let len = buf.len();
    open_decoder_shared(buf, len, ext)
}

fn open_decoder_shared(buf: Arc<Vec<u8>>, len: usize, ext: Option<&str>) -> Result<OpenedDecoder> {
    let source = ArcSliceSource::new(buf, len);
    let mss = MediaSourceStream::new(Box::new(source), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = ext {
        hint.with_extension(ext);
    }
    let format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| PlaybackError::Decode(format!("probe: {e}")))?;
    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| PlaybackError::Decode("no audio track".into()))?;
    let track_id = track.id;
    let audio_params = track
        .codec_params
        .as_ref()
        .and_then(|p| p.audio())
        .ok_or_else(|| PlaybackError::Decode("no audio params".into()))?;
    let rate = audio_params.sample_rate.unwrap_or(44_100);
    let channels = audio_params
        .channels
        .as_ref()
        .map(|c| c.count() as u16)
        .unwrap_or(2);
    let decoder = symphonia::default::get_codecs()
        .make_audio_decoder(audio_params, &AudioDecoderOptions::default())
        .map_err(|e| PlaybackError::Decode(format!("codec: {e}")))?;
    Ok((format, track_id, rate, channels, decoder))
}

/// A probed on-disk container plus its audio track, kept owned so callers
/// can both inspect metadata and take the reader for playback.
struct OpenedFile {
    format: Box<dyn symphonia::core::formats::FormatReader>,
    track: Track,
}

fn open_file_format(path: &std::path::Path) -> Result<OpenedFile> {
    let file = std::fs::File::open(path).map_err(|e| PlaybackError::Decode(e.to_string()))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| PlaybackError::Decode(format!("probe: {e}")))?;
    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| PlaybackError::Decode("no audio track".into()))?
        .clone();
    Ok(OpenedFile { format, track })
}

fn duration_from_track(track: &Track) -> u64 {
    match (track.time_base, track.duration) {
        (Some(tb), Some(dur)) => tb
            .calc_duration(dur)
            .map(|t| t.as_millis().max(0) as u64)
            .unwrap_or(0),
        _ => 0,
    }
}

/// Total length of a local file in milliseconds, without decoding audio.
///
/// Lofty's tag reader is the first source in `files_lib`; this is the
/// fallback for containers whose tags omit a length. It reads the container
/// duration when present, otherwise scans packet timestamps (headers only,
/// so it stays cheap on large files).
pub fn probe_duration_ms(path: &std::path::Path) -> u64 {
    let Ok(mut opened) = open_file_format(path) else {
        return 0;
    };
    let length = duration_from_track(&opened.track);
    if length > 0 {
        return length;
    }
    let Some(tb) = opened.track.time_base else {
        return 0;
    };
    let track_id = opened.track.id;
    let mut end_ts = 0u64;
    while let Ok(Some(packet)) = opened.format.next_packet() {
        if packet.track_id == track_id {
            let end = (packet.pts.get().max(0) as u64).saturating_add(packet.dur.get());
            end_ts = end_ts.max(end);
        }
    }
    tb.calc_time(Timestamp::new(end_ts as i64))
        .map(|t| t.as_millis().max(0) as u64)
        .unwrap_or(0)
}

/// Streaming decoder for a file on disk. Used by local-file playback so a
/// long FLAC is not loaded into one buffer. The reader stays on the thread
/// that opened it.
pub struct FileDecoder {
    format: Box<dyn symphonia::core::formats::FormatReader>,
    decoder: Box<dyn symphonia::core::codecs::audio::AudioDecoder>,
    track_id: u32,
    rate: u32,
    channels: u16,
    time_base: Option<TimeBase>,
    duration_ms: u64,
}

impl FileDecoder {
    pub fn open(path: &std::path::Path) -> Result<Self> {
        let opened = open_file_format(path)?;
        let track = &opened.track;
        let track_id = track.id;
        let time_base = track.time_base;
        let duration_ms = duration_from_track(track);
        let audio_params = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .ok_or_else(|| PlaybackError::Decode("no audio params".into()))?;
        let rate = audio_params.sample_rate.unwrap_or(44_100);
        let channels = audio_params
            .channels
            .as_ref()
            .map(|c| c.count() as u16)
            .unwrap_or(2);
        let decoder = symphonia::default::get_codecs()
            .make_audio_decoder(audio_params, &AudioDecoderOptions::default())
            .map_err(|e| PlaybackError::Decode(format!("codec: {e}")))?;
        Ok(Self {
            format: opened.format,
            decoder,
            track_id,
            rate,
            channels,
            time_base,
            duration_ms,
        })
    }

    /// Container-reported length; 0 when the format does not provide one.
    pub fn duration_ms(&self) -> u64 {
        self.duration_ms
    }

    /// Jump the demuxer. Returns the timestamp actually landed on (a codec
    /// keyframe may sit slightly before the request).
    pub fn seek_ms(&mut self, ms: u64) -> Result<u64> {
        let seeked = self
            .format
            .seek(
                // Coarse lands on the previous keyframe. Accurate then
                // decodes forward to the exact sample, which on a long VBR
                // file scans so far that the seek gives up first.
                SeekMode::Coarse,
                SeekTo::Time {
                    time: Time::from_millis_u64(ms),
                    track_id: Some(self.track_id),
                },
            )
            .map_err(|e| PlaybackError::Decode(format!("seek: {e}")))?;
        self.decoder.reset();
        let actual = self
            .time_base
            .and_then(|tb| tb.calc_time(seeked.actual_ts))
            .map(|t| t.as_millis().max(0) as u64)
            .unwrap_or(ms);
        Ok(actual)
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// Decode up to `max_frames` audio frames. `Ok(None)` is end of file.
    pub fn next_chunk(&mut self, max_frames: u64) -> Result<Option<Vec<f32>>> {
        let max_frames = max_frames.max(1);
        let mut fresh: Vec<f32> = Vec::new();
        let width = self.channels.max(1) as u64;
        loop {
            let frames = fresh.len() as u64 / width;
            if frames >= max_frames {
                break;
            }
            let packet = match self.format.next_packet() {
                Ok(Some(packet)) => packet,
                Ok(None) | Err(_) => break,
            };
            if packet.track_id != self.track_id {
                continue;
            }
            match self.decoder.decode(&packet) {
                Ok(buf) => {
                    let start = fresh.len();
                    fresh.resize(start + buf.samples_interleaved(), 0.0);
                    buf.copy_to_slice_interleaved(&mut fresh[start..]);
                }
                Err(_) => continue,
            }
        }
        if fresh.is_empty() {
            Ok(None)
        } else {
            Ok(Some(fresh))
        }
    }
}

/// Incremental prefix decoder for the progressive pipeline.
///
/// The old per-chunklet `decode_mem(prefix)` re-decoded the whole prefix
/// from scratch every iteration: O(N²) total decode work per track, and a
/// full-track-size `pcm_full` transient alive on every iteration — that
/// transient is what spiked RSS by ~100MB+ mid-track. This keeps one
/// persistent decoder and feeds it only packets it hasn't seen, so each
/// chunklet decodes O(new). The format reader is re-probed per call (cheap
/// demux-only work); packet order from a growing prefix is deterministic,
/// so skipping `fed` audio packets lands exactly on the new tail.
pub struct PrefixDecoder {
    track_id: u32,
    rate: u32,
    channels: u16,
    decoder: Box<dyn symphonia::core::codecs::audio::AudioDecoder>,
    /// Audio packets already consumed (decoded or skipped after failure).
    /// Failed packets count as consumed — decode failures are deterministic
    /// for fixed bytes, so retrying them would stall the pipeline while
    /// duplicating later chunks (matches `decode_mem`'s omit-on-error).
    fed: usize,
}

impl PrefixDecoder {
    pub fn new(prefix: &[u8]) -> Result<Self> {
        let buf = Arc::new(prefix.to_vec());
        let len = buf.len();
        Self::new_shared(buf, len)
    }

    pub fn new_shared(buf: Arc<Vec<u8>>, len: usize) -> Result<Self> {
        let (_, track_id, rate, channels, decoder) = open_decoder_shared(buf, len, None)?;
        Ok(Self {
            track_id,
            rate,
            channels,
            decoder,
            fed: 0,
        })
    }

    /// Like [`Self::new`], but the first `skip` audio packets are treated as
    /// already decoded. A seek uses this to start decoding at the target
    /// sample without decrypting/decoding everything before it.
    pub fn new_at(prefix: &[u8], skip: usize) -> Result<Self> {
        let mut decoder = Self::new(prefix)?;
        decoder.fed = skip;
        Ok(decoder)
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// Decode only the packets beyond those already fed. Returns the fresh
    /// interleaved f32 tail + its duration; empty means "nothing new yet".
    pub fn decode_new(&mut self, prefix: &[u8]) -> Result<(Vec<f32>, u64)> {
        let buf = Arc::new(prefix.to_vec());
        let len = buf.len();
        self.decode_new_shared(buf, len)
    }

    /// Zero-copy variant of [`Self::decode_new`] reading `0..len` of `buf`.
    pub fn decode_new_shared(&mut self, buf: Arc<Vec<u8>>, len: usize) -> Result<(Vec<f32>, u64)> {
        let (mut format, track_id, rate, channels, _) = open_decoder_shared(buf, len, None)?;
        if track_id != self.track_id || rate != self.rate || channels != self.channels {
            return Err(PlaybackError::Decode("track changed mid-stream".into()));
        }
        let mut fresh: Vec<f32> = Vec::new();
        // 1-based position of the current audio packet in this probe; packets
        // at positions <= fed were already fed to the decoder earlier.
        let mut pos = 0usize;
        while let Ok(Some(packet)) = format.next_packet() {
            if packet.track_id != self.track_id {
                continue;
            }
            pos += 1;
            if pos <= self.fed {
                continue;
            }
            self.fed = pos;
            match self.decoder.decode(&packet) {
                Ok(buf) => {
                    let start = fresh.len();
                    fresh.resize(start + buf.samples_interleaved(), 0.0);
                    buf.copy_to_slice_interleaved(&mut fresh[start..]);
                }
                Err(_) => continue,
            }
        }
        let frames = fresh.len() as u64 / self.channels.max(1) as u64;
        let duration_ms = frames * 1000 / self.rate.max(1) as u64;
        Ok((fresh, duration_ms))
    }
}

#[derive(Clone)]
enum Current {
    /// Replay of a PCM file. The mixer source owns a few seconds of samples;
    /// this state only tracks where that source sits in the song.
    File {
        id: String,
        path: PathBuf,
        duration_ms: u64,
        rate: u32,
        channels: u16,
        frames: u64,
        /// Absolute start of the queued source. rodio's `get_pos` counts
        /// from the start of that window, so a seek that rebuilds the
        /// source at 40s would otherwise report 0 and climb from there
        /// while the audio plays at 40s.
        offset_ms: u64,
        /// Initial silence pre-delay (FadeThrough) subtracted from raw `get_pos`.
        delay_ms: u64,
        /// When this source was queued. For a short settle window the
        /// mixer may still be pulling the retired source, whose `get_pos`
        /// is not relative to `offset_ms`.
        queued_at: Instant,
        /// Last ±0.75s loudness read. Refilled from the file when playback
        /// walks out of it, so status does not reopen the file every frame.
        energy: EnergyWin,
    },
    /// Progressively-appended chunks (streaming decrypt path).
    Prog(ProgState),
}

/// PCM file a progressive pipeline is writing (or has just renamed).
/// Seek into audio whose chunklet was already dropped reads this file.
#[derive(Clone)]
struct PartPlay {
    path: PathBuf,
    rate: u32,
    channels: u16,
}

/// A file-backed gap queued in front of the chunklets the mixer still holds.
#[derive(Clone)]
struct Gap {
    start_ms: u64,
    end_ms: u64,
    queued_at: Instant,
    energy: EnergyWin,
}

/// Cached s16 window for the dynamic-background loudness read.
#[derive(Clone, Default)]
struct EnergyWin {
    pcm: Vec<i16>,
    start_frame: u64,
    channels: u16,
}

/// Position reported by the player, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeekOutcome {
    Applied,
    /// Target lies past the decoded span (pipeline hasn't covered it yet).
    BeyondSpan,
}

#[derive(Clone)]
struct ProgState {
    id: String,
    /// Pipeline generation that owns this state. A superseded pipeline
    /// replaying the SAME track id must still be rejected — track-id checks
    /// alone can't tell it apart, and its stale chunks would corrupt both
    /// audio order and position accounting.
    gen: u64,
    /// Chunklets the mixer is still pulling. Played ones are dropped once
    /// their samples are in [`Self::part`]; `cum_ms` / `cum_frames` keep
    /// the full timeline so a seek can find them on disk.
    chunks: Vec<std::sync::Arc<Decoded>>,
    /// Original index of `chunks[0]`. Everything before this was released.
    dropped: usize,
    /// Per-chunk RMS loudness, parallel to the original chunk sequence
    /// (not truncated when PCM is released).
    energies: Vec<f32>,
    /// Cumulative end-ms per chunk (absolute, never truncated).
    cum_ms: Vec<u64>,
    /// Cumulative end-frame per chunk, parallel to `cum_ms`. Exact, so a
    /// file seek does not drift the way millisecond rounding would.
    cum_frames: Vec<u64>,
    /// Part (or finished) PCM file. `None` for local/downloaded files, which
    /// satisfy backward seeks through `FileDecoder::seek_ms` (`drop_played`).
    part: Option<PartPlay>,
    /// True for disk-backed local/downloaded files: played chunklets can be
    /// dropped as the mixer drains them because backward seek re-seeks the
    /// source file on disk instead of holding the whole decoded song in RAM.
    drop_played: bool,
    /// Set while a file-backed source is queued ahead of `chunks`.
    gap: Option<Gap>,
    /// Index into `chunks` of the current queue head.
    base: usize,
    /// Sources appended since `base` was set (queue content is
    /// `chunks[base..base + appended]`).
    appended: usize,
    /// Full track length (metadata); falls back to decoded span when unknown.
    total_ms: u64,
    /// Timestamp of `chunks[0]`. Zero for a track played from the start.
    /// A file seek replaces the chunk list and sets this to the landing spot.
    origin_ms: u64,
    /// All chunklets appended.
    done: bool,
    /// Seek landing spot: position counts `offset` into chunk `idx`.
    /// For 200ms after landing, the exact spot is reported (the mixer
    /// needs a tick to switch sources, so the clock may still show the
    /// retired source). Cleared on new playback; ignored once playback
    /// moves past it.
    seek_pos: Option<(usize, u64, Instant)>,
}

impl ProgState {
    fn decoded_span_ms(&self) -> u64 {
        self.cum_ms.last().copied().unwrap_or(0)
    }

    /// Length the UI should show. While chunks are still arriving this is
    /// the metadata length, so the bar is the whole song. Once the file is
    /// fully decoded it is the real span: a catalog duration that runs past
    /// the audio would otherwise leave seek and loop waiting for samples
    /// that do not exist.
    fn report_duration(&self) -> u64 {
        if self.done {
            let span = self.decoded_span_ms();
            if span > 0 {
                return span;
            }
        }
        if self.total_ms > 0 {
            self.total_ms
        } else {
            self.decoded_span_ms()
        }
    }

    fn prefix_ms(&self, idx: usize) -> u64 {
        if idx == 0 {
            self.origin_ms
        } else {
            self.cum_ms[idx - 1]
        }
    }

    /// Loudness at `position_ms`, from the samples around the playhead.
    /// The retained chunklet is still in memory while it plays; a released
    /// one falls back to that chunk's average.
    fn instant_energy(&self, position_ms: u64) -> f32 {
        let Some((idx, off_ms)) = self.locate(position_ms) else {
            return 0.0;
        };
        if idx >= self.dropped {
            if let Some(chunk) = self.chunks.get(idx - self.dropped) {
                return rms_at(&chunk.pcm, chunk.channels, chunk.rate, off_ms);
            }
        }
        self.energies.get(idx).copied().unwrap_or(0.0)
    }

    /// `(chunk, offset)` for an absolute timestamp. `None` when `ms` is
    /// outside the decoded window (before `origin_ms`, or past the span).
    fn locate(&self, ms: u64) -> Option<(usize, u64)> {
        if self.cum_ms.is_empty() {
            return None;
        }
        // A keyframe may land slightly after the request. Play from the
        // start of the window instead of waiting for audio that was skipped.
        if ms < self.origin_ms {
            return (ms + 3_000 >= self.origin_ms).then_some((0, 0));
        }
        self.cum_ms
            .iter()
            .enumerate()
            .find(|(_, end)| ms < **end)
            .map(|(i, _)| (i, ms.saturating_sub(self.prefix_ms(i))))
    }

    /// True while the file-backed gap source is still in front of the
    /// chunklet queue. `remaining` is rodio's source count, which includes
    /// that gap as one extra source.
    fn in_gap(&self, remaining: usize) -> bool {
        self.gap.is_some() && remaining > self.appended
    }

    /// Currently-playing chunk from the live queue length. Recently-stopped
    /// predecessors may still be draining, which only lags the index
    /// briefly — it heals as they drop out, with no observation state
    /// that a status gap could strand. The index is into the original
    /// sequence (`cum_ms`), not the retained tail.
    fn live_index(&self, remaining: usize) -> usize {
        let chunk_remaining = if self.in_gap(remaining) {
            self.appended
        } else {
            remaining.min(self.appended)
        };
        let consumed = self.appended.saturating_sub(chunk_remaining);
        let idx = self.base + consumed;
        let last = self.dropped + self.chunks.len().saturating_sub(1);
        idx.min(last)
    }

    /// Drop PCM the mixer has finished, once either the part file or the
    /// disk-backed `FileDecoder` (`drop_played`) can serve a later backward
    /// seek. The playing chunklet and anything still queued stay.
    ///
    /// A part path is not proof the bytes were written. Streaming playback
    /// keeps appending chunklets after the file stalls; dropping those
    /// throws away the outro the mix scanner has to read.
    fn release_played(&mut self, remaining: usize) {
        if (self.part.is_none() && !self.drop_played) || self.chunks.is_empty() {
            return;
        }
        // `None` means "no length to compare" (missing file, or a source
        // that seeks the original audio). Only a short file holds chunks back.
        let covered = if self.drop_played {
            None
        } else {
            self.part
                .as_ref()
                .and_then(|part| crate::pcm_cache::frames_on_disk(&part.path, part.channels))
        };
        let live = self.live_index(remaining);
        while self.dropped < live && !self.chunks.is_empty() {
            if let Some(covered) = covered {
                let end = self.cum_frames.get(self.dropped).copied().unwrap_or(0);
                if end > covered {
                    break;
                }
            }
            self.chunks.remove(0);
            self.dropped += 1;
        }
    }
}

/// Locate `(chunk_index, offset_in_chunk)` for `ms` over cumulative ends.
/// Pure helper, unit-tested.
pub fn locate_chunk(cum_ms: &[u64], ms: u64) -> Option<(usize, u64)> {
    cum_ms
        .iter()
        .enumerate()
        .find(|(_, end)| ms < **end)
        .map(|(i, _)| {
            let base = if i == 0 { 0 } else { cum_ms[i - 1] };
            (i, ms - base)
        })
}

/// Fully decoded track, shared by value via `Arc`.
/// Stored as s16: a 5-min stereo track is ~55MB instead of ~110MB of f32,
/// and 16-bit (-96dB noise floor) is transparent for playback. The mixer
/// pulls f32 via `SharedPcm` (one multiply per sample); the file cache
/// stores the same s16 bytes with no further conversion.
#[derive(Clone)]
pub struct Decoded {
    pub pcm: Vec<i16>,
    pub rate: u32,
    pub channels: u16,
    pub duration_ms: u64,
}

/// f32 ([-1,1]) → s16, clamped and rounded. Decoder overshoots are clamped;
/// the -96dB quantization floor is inaudible under real recordings.
pub fn f32_to_s16(samples: &[f32]) -> Vec<i16> {
    samples
        .iter()
        .map(|v| (v.clamp(-1.0, 1.0) * 32767.0).round() as i16)
        .collect()
}

/// RMS loudness of s16 PCM in 0..1. Music lands ~0.03 (quiet) to ~0.4
/// (slammed masters); silence is 0. One pass; decode dwarfs the cost.
pub fn rms_i16(pcm: &[i16]) -> f32 {
    if pcm.is_empty() {
        return 0.0;
    }
    let sum: f64 = pcm
        .iter()
        .map(|&v| {
            let x = v as f64 / 32768.0;
            x * x
        })
        .sum();
    (sum / pcm.len() as f64).sqrt() as f32
}

/// Half-width of the live loudness window. A chunklet is ~9s, so the
/// chunk RMS hides a drop inside it; this is the moment at the playhead.
const ENERGY_HALF_MS: u64 = 60;

/// RMS of the ~120ms around `center_ms` inside one buffer.
fn rms_at(pcm: &[i16], channels: u16, rate: u32, center_ms: u64) -> f32 {
    let ch = channels.max(1) as usize;
    let rate = rate.max(1) as usize;
    if pcm.is_empty() {
        return 0.0;
    }
    let center = (center_ms as usize).saturating_mul(rate) / 1000 * ch;
    let half = rate * ch * ENERGY_HALF_MS as usize / 1000;
    let start = center.saturating_sub(half).min(pcm.len());
    let end = center.saturating_add(half).min(pcm.len()).max(start);
    rms_i16(pcm.get(start..end).unwrap_or(&[]))
}

/// How long after queueing a single-source window to trust `get_pos`.
/// The mixer needs a tick to drop the retired source; until then its
/// position is not relative to the new offset.
const SINGLE_SETTLE_MS: u64 = 200;

/// How much decoded audio each read of a file-backed source pulls in.
/// Stereo 44.1 kHz s16 is ~0.35 MB.
const WINDOW_SECS: u64 = 2;

/// Chunks the reader thread keeps queued ahead of the device callback
/// (~4s + active 2s chunk = 6s). It blocks once the queue is full, so it
/// stays compact (~1 MB per active deck) instead of buffering extra audio.
const READ_AHEAD: usize = 2;

/// Position of a fully-decoded source. `raw_ms` is rodio's `get_pos`, which
/// counts from the start of the queued window. A seek rebuilds that window
/// at `offset_ms`, so the song position is the sum. Until the mixer has
/// settled onto the new source, report the landing spot by itself — a stale
/// `get_pos` from the previous window would otherwise jump the clock.
fn single_position(offset_ms: u64, raw_ms: u64, duration_ms: u64, settled: bool) -> u64 {
    if !settled {
        return offset_ms;
    }
    let absolute = offset_ms.saturating_add(raw_ms);
    if duration_ms > 0 {
        absolute.min(duration_ms)
    } else {
        absolute
    }
}

/// RMS over a ±0.75s window around `pos_ms`. Alignment is irrelevant to RMS.
#[cfg(test)]
fn window_energy(decoded: &Decoded, pos_ms: u64) -> f32 {
    let ch = decoded.channels.max(1) as usize;
    let rate = decoded.rate.max(1) as usize;
    let center = (pos_ms as usize).saturating_mul(rate).saturating_mul(ch) / 1000;
    let half = rate * ch * 3 / 4;
    let start = center.saturating_sub(half).min(decoded.pcm.len());
    let end = center.saturating_add(half).min(decoded.pcm.len());
    rms_i16(decoded.pcm.get(start..end).unwrap_or(&[]))
}

/// Zero-copy PCM source: shares the decoded buffer via `Arc` instead of
/// cloning it into every queued rodio source. A 3-min stereo track is
/// ~69MB of f32 — the old `pcm[from..].to_vec()` per append kept a second
/// full copy alive in the mixer (cache copy + mixer copy + in-flight
/// chunks), and every seek rebuild duplicated the queue again.
pub struct SharedPcm {
    decoded: std::sync::Arc<Decoded>,
    /// Absolute sample index into `decoded.pcm`.
    pos: usize,
    /// Start of this source's window (seek offsets land here, not at 0).
    start: usize,
    /// Window length in samples.
    len: usize,
}

impl SharedPcm {
    fn suffix(decoded: std::sync::Arc<Decoded>, skip_ms: u64) -> Self {
        let skip = (skip_ms as usize * decoded.rate as usize / 1000) * decoded.channels as usize;
        let start = skip.min(decoded.pcm.len());
        let len = decoded.pcm.len() - start;
        Self {
            decoded,
            pos: start,
            start,
            len,
        }
    }
}

impl Iterator for SharedPcm {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if self.pos >= self.start + self.len {
            return None;
        }
        // s16 → f32 on the pull path (one multiply per sample).
        let v = *self.decoded.pcm.get(self.pos)? as f32 / 32768.0;
        self.pos += 1;
        Some(v)
    }
}

impl rodio::Source for SharedPcm {
    fn current_span_len(&self) -> Option<usize> {
        let end = self.start + self.len;
        if self.pos >= end {
            Some(0)
        } else {
            Some(end - self.pos)
        }
    }

    fn channels(&self) -> NonZeroU16 {
        NonZeroU16::new(self.decoded.channels.max(1)).expect("channels clamped to >= 1")
    }

    fn sample_rate(&self) -> NonZeroU32 {
        NonZeroU32::new(self.decoded.rate.max(1)).expect("rate clamped to >= 1")
    }

    fn total_duration(&self) -> Option<Duration> {
        // Same math as rodio's SamplesBuffer so duration reports match.
        const NANOS_PER_SEC: u64 = 1_000_000_000;
        let duration_ns = NANOS_PER_SEC.checked_mul(self.len as u64)?
            / self.decoded.rate.max(1) as u64
            / self.decoded.channels.max(1) as u64;
        Some(Duration::new(
            duration_ns / NANOS_PER_SEC,
            (duration_ns % NANOS_PER_SEC) as u32,
        ))
    }

    fn try_seek(&mut self, pos: Duration) -> std::result::Result<(), rodio::source::SeekError> {
        // Single-source tracks seek here (same contract SamplesBuffer had:
        // saturate at the window end, stay frame-aligned).
        let frames = (pos.as_secs_f64() * self.decoded.rate.max(1) as f64) as usize;
        let ch = self.decoded.channels.max(1) as usize;
        let rel = frames.saturating_mul(ch).min(self.len);
        self.pos = self.start + rel;
        Ok(())
    }
}

/// File-backed PCM source. The device callback never touches the disk: a
/// reader thread keeps [`READ_AHEAD`] chunks of [`WINDOW_SECS`] queued and
/// the callback only pops samples. A read that falls behind degrades to
/// silence for that tick instead of blocking the output and causing an
/// ALSA underrun (which kills the whole stream).
struct FilePcm {
    path: PathBuf,
    rate: u32,
    channels: u16,
    /// First frame this source emits (its window start).
    start_frame: u64,
    /// Exclusive end frame.
    end_frame: u64,
    /// Samples this source can still emit from its current start. Shrinks
    /// after a seek so `current_span_len` stays exact.
    span_samples: u64,
    /// Samples already emitted from buffers the mixer has drained.
    emitted: u64,
    /// Chunk the callback is reading right now.
    buf: Vec<i16>,
    pos: usize,
    /// Prefetched chunks; `None` once the reader has finished.
    rx: Option<std::sync::mpsc::Receiver<Vec<i16>>>,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl FilePcm {
    fn open(
        path: &std::path::Path,
        rate: u32,
        channels: u16,
        start_frame: u64,
        end_frame: u64,
    ) -> Result<Self> {
        Self::open_with_read_ahead(path, rate, channels, start_frame, end_frame, READ_AHEAD)
    }

    /// Lower read-ahead (`2` chunks = 4 s) for staged incoming tracks to keep
    /// transient transition RAM peak compact (~1.0 MB).
    fn open_staged(
        path: &std::path::Path,
        rate: u32,
        channels: u16,
        start_frame: u64,
        end_frame: u64,
    ) -> Result<Self> {
        Self::open_with_read_ahead(path, rate, channels, start_frame, end_frame, 2)
    }

    fn open_with_read_ahead(
        path: &std::path::Path,
        rate: u32,
        channels: u16,
        start_frame: u64,
        end_frame: u64,
        read_ahead: usize,
    ) -> Result<Self> {
        let file = std::fs::File::open(path)
            .map_err(|e| PlaybackError::Audio(format!("pcm open: {e}")))?;
        let rate = rate.max(1);
        let channels = channels.max(1);
        let end_frame = end_frame.max(start_frame);
        let (rx, reader) =
            spawn_reader_cap(file, rate, channels, start_frame, end_frame, read_ahead);
        // Prime the first chunk here (UI/seek thread), so playback starts
        // with audio instead of a callback tick of silence.
        let buf = rx.recv().unwrap_or_default();
        Ok(Self {
            path: path.to_path_buf(),
            rate,
            channels,
            start_frame,
            end_frame,
            span_samples: (end_frame - start_frame) * channels as u64,
            emitted: 0,
            buf,
            pos: 0,
            rx: Some(rx),
            reader: Some(reader),
        })
    }

    /// Part path first (still being written), then the renamed final file
    /// (pipeline already finished). Either inode has the same samples.
    fn open_part(id: &str, part: &PartPlay, start_frame: u64, end_frame: u64) -> Result<Self> {
        Self::open(&part.path, part.rate, part.channels, start_frame, end_frame).or_else(|_| {
            Self::open(
                &crate::pcm_cache::final_path(id),
                part.rate,
                part.channels,
                start_frame,
                end_frame,
            )
        })
    }

    /// Drop the old reader and prefetch again from `frame`.
    fn restart(&mut self, frame: u64) {
        // Closing the queue unblocks a reader waiting to send.
        self.rx = None;
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
        self.buf.clear();
        self.pos = 0;
        self.emitted = 0;
        self.span_samples = self.end_frame.saturating_sub(frame) * self.channels as u64;
        let Ok(file) = std::fs::File::open(&self.path) else {
            return;
        };
        let (rx, reader) = spawn_reader(file, self.rate, self.channels, frame, self.end_frame);
        if let Ok(buf) = rx.recv() {
            self.buf = buf;
        }
        self.rx = Some(rx);
        self.reader = Some(reader);
    }

    fn remaining_samples(&self) -> usize {
        self.span_samples
            .saturating_sub(self.emitted + self.pos as u64) as usize
    }

    /// Block-free: takes the next queued chunk, or silence if the reader
    /// has not caught up yet. Returns `None` only once the reader is done.
    fn next_sample(&mut self) -> Option<i16> {
        loop {
            if let Some(&v) = self.buf.get(self.pos) {
                self.pos += 1;
                return Some(v);
            }
            if !self.buf.is_empty() {
                self.emitted += self.buf.len() as u64;
                self.buf.clear();
                self.pos = 0;
            }
            let rx = self.rx.as_ref()?;
            match rx.try_recv() {
                Ok(chunk) => {
                    self.buf = chunk;
                    self.pos = 0;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return Some(0),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.rx = None;
                    return None;
                }
            }
        }
    }

    /// Test-only: wait for the reader to finish so a non-real-time
    /// consumer cannot outrun the prefetch. Only safe when the queue can
    /// hold everything left (small test files).
    #[cfg(test)]
    fn wait_prefetch(&mut self) {
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for FilePcm {
    fn drop(&mut self) {
        // Closing the queue makes a reader blocked on `send` exit on its
        // own. Deliberately no join: this can run on the device callback,
        // which must never wait for disk I/O.
        self.rx = None;
        drop(self.reader.take());
    }
}

/// Read `[from, end)` sequentially on a background thread, sending chunks
/// through a bounded queue. Errors and short files end the source.
fn spawn_reader(
    file: std::fs::File,
    rate: u32,
    channels: u16,
    from: u64,
    end: u64,
) -> (
    std::sync::mpsc::Receiver<Vec<i16>>,
    std::thread::JoinHandle<()>,
) {
    spawn_reader_cap(file, rate, channels, from, end, READ_AHEAD)
}

fn spawn_reader_cap(
    mut file: std::fs::File,
    rate: u32,
    channels: u16,
    from: u64,
    end: u64,
    read_ahead: usize,
) -> (
    std::sync::mpsc::Receiver<Vec<i16>>,
    std::thread::JoinHandle<()>,
) {
    let (tx, rx) = std::sync::mpsc::sync_channel(read_ahead.max(1));
    let chunk_frames = (rate as u64 * WINDOW_SECS).max(1);
    let handle = std::thread::Builder::new()
        .name("pcm-read".into())
        .spawn(move || {
            let ch = channels.max(1) as u64;
            let mut next = from;
            while next < end {
                let frames = chunk_frames.min(end - next);
                let Ok(pcm) = crate::pcm_cache::read_at(&mut file, channels, next, frames) else {
                    break;
                };
                let got = pcm.len() as u64 / ch;
                if got == 0 {
                    break;
                }
                next += got;
                if tx.send(pcm).is_err() {
                    break;
                }
            }
        })
        .expect("spawn pcm reader thread");
    (rx, handle)
}

impl Iterator for FilePcm {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        self.next_sample().map(|v| v as f32 / 32768.0)
    }
}

impl rodio::Source for FilePcm {
    fn current_span_len(&self) -> Option<usize> {
        Some(self.remaining_samples())
    }

    fn channels(&self) -> NonZeroU16 {
        NonZeroU16::new(self.channels).expect("channels clamped to >= 1")
    }

    fn sample_rate(&self) -> NonZeroU32 {
        NonZeroU32::new(self.rate).expect("rate clamped to >= 1")
    }

    fn total_duration(&self) -> Option<Duration> {
        const NANOS_PER_SEC: u64 = 1_000_000_000;
        let frames = self.end_frame.saturating_sub(self.start_frame);
        let duration_ns = NANOS_PER_SEC.checked_mul(frames)? / self.rate as u64;
        Some(Duration::new(
            duration_ns / NANOS_PER_SEC,
            (duration_ns % NANOS_PER_SEC) as u32,
        ))
    }

    fn try_seek(&mut self, pos: Duration) -> std::result::Result<(), rodio::source::SeekError> {
        let rel = (pos.as_secs_f64() * self.rate as f64) as u64;
        let frame = self.start_frame.saturating_add(rel).min(self.end_frame);
        self.restart(frame);
        Ok(())
    }
}

/// RMS of ~120ms around `pos_ms`. The cached span is that same sliver, so
/// the next poll past it reads the current moment instead of a long average.
fn file_energy(
    path: &std::path::Path,
    rate: u32,
    channels: u16,
    pos_ms: u64,
    cache: &mut EnergyWin,
) -> f32 {
    let ch = channels.max(1);
    let rate = rate.max(1) as u64;
    let center = pos_ms.saturating_mul(rate) / 1000;
    if energy_fresh(cache, center, rate) {
        return rms_i16(&cache.pcm);
    }
    let half = rate / 16;
    let start = center.saturating_sub(half);
    let frames = half * 2;
    let Ok(mut file) = std::fs::File::open(path) else {
        return 0.0;
    };
    let pcm = crate::pcm_cache::read_at(&mut file, ch, start, frames).unwrap_or_default();
    let energy = rms_i16(&pcm);
    *cache = EnergyWin {
        pcm,
        start_frame: start,
        channels: ch,
    };
    energy
}

fn energy_fresh(cache: &EnergyWin, frame: u64, rate: u64) -> bool {
    let ch = cache.channels.max(1) as u64;
    if cache.pcm.is_empty() || ch == 0 {
        return false;
    }
    let frames = cache.pcm.len() as u64 / ch;
    let margin = rate / 4;
    frames > margin * 2
        && frame >= cache.start_frame.saturating_add(margin)
        && frame < cache.start_frame + frames - margin
}

/// Point-in-time retention snapshot: every f32 PCM buffer the engine pins.
/// Logged per track so RSS growth can be attributed (heap-pinned vs
/// allocator/native retention) instead of guessed at.
#[derive(Debug, Default)]
pub struct Retention {
    pub cache_entries: usize,
    pub cache_bytes: usize,
    pub current_chunks: usize,
    pub current_bytes: usize,
    /// Mixer backlog (queued SharedPcm sources share the counted buffers).
    pub pending: usize,
}

/// Configure Linux glibc malloc before threads spawn: cap arenas to 2
/// (default is 8 * nproc = 128 on a 16-core box) and lower mmap/trim
/// thresholds so freed multi-hundred-KB audio/image/video buffers return
/// physical pages to the OS immediately. No-op off glibc-Linux.
pub fn tune_allocator() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: mallopt with documented M_* constants touches only glibc's
        // allocator parameters; safe at startup before threads spawn.
        unsafe {
            libc::mallopt(libc::M_ARENA_MAX, 2);
            libc::mallopt(libc::M_MMAP_THRESHOLD, 128 * 1024);
            libc::mallopt(libc::M_TRIM_THRESHOLD, 128 * 1024);
        }
    }
}

/// Return freed heap pages to the OS (glibc arenas otherwise hold freed
/// blocks indefinitely, which reads as ever-growing RSS). No-op when there
/// is nothing to release, and a no-op stub off glibc-Linux.
pub fn trim_allocator() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: malloc_trim(0) releases all reclaimable pages; it takes
        // the allocator lock internally and touches no Rust state.
        unsafe {
            libc::malloc_trim(0);
        }
    }
}
struct StagedNextMeta {
    id: String,
    path: PathBuf,
    meta: crate::pcm_cache::PcmMeta,
    offset_ms: u64,
    delay_ms: u64,
}

struct EngineState {
    primary: rodio::Player,
    /// Secondary deck on the same `MixerDeviceSink`, idle (0 RAM) except
    /// during the brief transition overlap window for non-inline transitions
    /// (e.g. `Prog` tracks or sample-rate changes).
    outgoing: rodio::Player,
    outgoing_deadline: Option<Instant>,
    /// Dual-deck fallback mix clock `(started_at, total_ms)` for live UI progress.
    outgoing_span: Option<(Instant, u64)>,
    /// Lock-free handle to arm a fade-out on the live `primary` source.
    primary_fade: Arc<crate::transition::FadeControl>,
    /// Sample-exact inline mixer handle when `primary` is playing a `FilePcm`.
    mix: Option<Arc<crate::transition::MixHandle<FilePcm>>>,
    /// Metadata for the next track staged into `mix`, promoted to `current`
    /// as soon as the audio callback crosses `trigger_frame`.
    staged_next: Option<StagedNextMeta>,
    current: Option<Current>,
}

impl EngineState {
    fn cancel_staged(&mut self) {
        if let Some(m) = self.mix.as_ref() {
            m.cancel_staged();
        }
        self.staged_next = None;
    }

    fn stop_outgoing(&mut self) -> bool {
        self.cancel_staged();
        self.outgoing_span = None;
        if self.outgoing_deadline.take().is_some() || !self.outgoing.empty() {
            self.outgoing.stop();
            return true;
        }
        false
    }

    /// Reclaim the outgoing deck once its fade-out finishes, and promote
    /// `staged_next` to `current` when the title flips (`p >= MIX_META_SWITCH`)
    /// or upon `HANDOFF_COMPLETED`.
    fn reap_and_promote(&mut self) -> bool {
        let mut trimmed = false;
        if let Some(deadline) = self.outgoing_deadline {
            if self.outgoing.empty() || Instant::now() >= deadline {
                self.outgoing.stop();
                self.outgoing_deadline = None;
                self.outgoing_span = None;
                trimmed = true;
            }
        }
        if let Some(mix) = self.mix.as_ref() {
            let hs = mix.state();
            let mp = mix.mix_progress();
            let should_promote = hs == crate::transition::HANDOFF_COMPLETED
                || (hs == crate::transition::HANDOFF_OVERLAPPING
                    && mp.is_some_and(|p| p >= crate::transition::MIX_META_SWITCH));
            if should_promote {
                if let Some(next) = self.staged_next.take() {
                    self.current = Some(Current::File {
                        id: next.id,
                        path: next.path,
                        duration_ms: next.meta.duration_ms,
                        rate: next.meta.rate,
                        channels: next.meta.channels,
                        frames: next.meta.frames,
                        offset_ms: next.offset_ms,
                        delay_ms: next.delay_ms,
                        queued_at: Instant::now(),
                        energy: EnergyWin::default(),
                    });
                    pin_pcm(&self.current);
                }
            }
            if hs == crate::transition::HANDOFF_COMPLETED {
                mix.handoff_state
                    .store(crate::transition::HANDOFF_IDLE, Ordering::Release);
                trimmed = true;
            }
        }
        trimmed
    }
}

/// Pin the PCM file for whatever is current so a later `evict_old` (prefetch
/// of the next track, cache cap 8) cannot unlink it out from under the mixer
/// or the SmartMix scanner.
fn pin_pcm(current: &Option<Current>) {
    match current.as_ref() {
        Some(Current::File { id, .. }) => crate::pcm_cache::pin([id.as_str()]),
        Some(Current::Prog(p)) => crate::pcm_cache::pin([p.id.as_str()]),
        None => crate::pcm_cache::pin(std::iter::empty::<&str>()),
    }
}

/// PCM the SmartMix scanner can actually read.
///
/// `temporary` files are live-tail snapshots. They are not cache entries and
/// are deleted when this value is dropped — including when the scan task fails.
pub struct AnalysisPcm {
    pub path: PathBuf,
    pub meta: crate::pcm_cache::PcmMeta,
    /// Song-timeline milliseconds of frame 0. Zero when `path` is the track
    /// from the start. A live tail snapshot is the ending only, so bar times
    /// from that file have to be shifted by this before they schedule a mix.
    pub origin_ms: u64,
    temporary: bool,
}

impl Drop for AnalysisPcm {
    fn drop(&mut self) {
        if self.temporary {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn tail_snapshot_path(id: &str) -> PathBuf {
    let safe: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(48)
        .collect();
    std::env::temp_dir().join(format!("sonora-mix-{safe}-{}.pcm", std::process::id()))
}

/// Last ~50 s of retained chunklets. That is the outro when the part file
/// stopped growing: `release_played` keeps every chunk the file does not hold.
fn snapshot_tail(p: &ProgState) -> Option<(String, u32, u16, u64, Vec<i16>)> {
    let first = p.chunks.first()?;
    let rate = first.rate.max(1);
    let channels = first.channels.max(1);
    if p.chunks
        .iter()
        .any(|c| c.rate.max(1) != rate || c.channels.max(1) != channels)
    {
        return None;
    }
    let decoded = p.cum_frames.last().copied().unwrap_or(0);
    let want_from = decoded.saturating_sub(u64::from(rate) * 50);
    let mut start = 0usize;
    for (i, _) in p.chunks.iter().enumerate() {
        let end = p.cum_frames.get(p.dropped + i).copied().unwrap_or(0);
        if end > want_from {
            start = i;
            break;
        }
    }
    let orig = p.dropped + start;
    let mut pcm = Vec::new();
    for chunk in &p.chunks[start..] {
        pcm.extend_from_slice(&chunk.pcm);
    }
    let frames = (pcm.len() / usize::from(channels)) as u64;
    if frames < u64::from(rate) * 6 {
        return None;
    }
    // `cum_frames` restarts at 0 after a seek. `cum_ms` stays on the song
    // clock the playhead uses. Labeling that tail as file-local time put
    // the mix at 1:05 of a 3:42 track.
    let origin_ms = if orig == 0 {
        p.origin_ms
    } else {
        p.cum_ms.get(orig - 1).copied().unwrap_or(p.origin_ms)
    };
    Some((p.id.clone(), rate, channels, origin_ms, pcm))
}

fn prog_file_analysis(p: &ProgState) -> Option<AnalysisPcm> {
    if let Some(meta) = crate::pcm_cache::probe(&p.id) {
        return Some(AnalysisPcm {
            path: crate::pcm_cache::final_path(&p.id),
            meta,
            origin_ms: 0,
            temporary: false,
        });
    }
    let part = p.part.as_ref()?;
    let on_disk = crate::pcm_cache::frames_on_disk(&part.path, part.channels)?;
    let decoded = p.cum_frames.last().copied().unwrap_or(0);
    let rate = part.rate.max(1);
    // Within a second of the decoded frontier, the file has the outro.
    if decoded == 0 || on_disk + u64::from(rate) < decoded || on_disk < u64::from(rate) * 6 {
        return None;
    }
    let frames = on_disk.min(decoded);
    Some(AnalysisPcm {
        path: part.path.clone(),
        meta: crate::pcm_cache::PcmMeta {
            rate: part.rate,
            channels: part.channels,
            frames,
            duration_ms: frames * 1000 / u64::from(rate),
        },
        origin_ms: 0,
        temporary: false,
    })
}

/// Stereo output bus: a rodio mixer whose final mix passes through the 8D
/// effect before reaching the OS device. Replaces `MixerDeviceSink` so the
/// effect sits after both decks, keeping its orbit continuous across
/// track changes, seeks and transitions.
struct OutputSink {
    mixer: rodio::mixer::Mixer,
    _stream: rodio::cpal::Stream,
}

impl OutputSink {
    fn open(control: crate::spatial::EightDControl, stream_dead: Arc<AtomicBool>) -> Result<Self> {
        use rodio::cpal::traits::{DeviceTrait, HostTrait};
        let host = rodio::cpal::default_host();
        let mut devices: Vec<rodio::cpal::Device> = Vec::new();
        if let Some(dev) = host.default_output_device() {
            devices.push(dev);
        }
        if let Ok(iter) = host.output_devices() {
            for dev in iter {
                if devices.len() >= 8 {
                    break;
                }
                devices.push(dev);
            }
        }

        for device in devices {
            let Ok(default) = device.default_output_config() else {
                continue;
            };
            let format = default.sample_format();
            let mut candidates: Vec<rodio::cpal::StreamConfig> = Vec::new();
            // Match rodio's ~50 ms fixed buffer for the preferred config.
            let mut fixed = default.config();
            let rate = fixed.sample_rate.max(1);
            fixed.buffer_size = rodio::cpal::BufferSize::Fixed(((rate / 20).max(2)) & !1);
            candidates.push(fixed);
            candidates.push(default.config());
            if let Ok(ranges) = device.supported_output_configs() {
                for range in ranges {
                    candidates.push(range.with_max_sample_rate().config());
                    if candidates.len() >= 24 {
                        break;
                    }
                }
            }
            for config in candidates {
                if config.channels == 0 || config.sample_rate == 0 {
                    continue;
                }
                match Self::build(
                    &device,
                    format,
                    config,
                    control.clone(),
                    Arc::clone(&stream_dead),
                ) {
                    Ok((mixer, stream)) => {
                        return Ok(Self {
                            mixer,
                            _stream: stream,
                        })
                    }
                    Err(e) => eprintln!("audio: output attempt failed ({e})"),
                }
            }
        }
        Err(PlaybackError::Audio(
            "output: no usable audio device".into(),
        ))
    }

    fn build(
        device: &rodio::cpal::Device,
        format: rodio::cpal::SampleFormat,
        config: rodio::cpal::StreamConfig,
        control: crate::spatial::EightDControl,
        stream_dead: Arc<AtomicBool>,
    ) -> std::result::Result<(rodio::mixer::Mixer, rodio::cpal::Stream), String> {
        use rodio::cpal::SampleFormat as F;
        macro_rules! build {
            ($($fmt:pat => $ty:ty),+ $(,)?) => {
                match format {
                    $( $fmt => Self::build_typed::<$ty>(device, config, control, stream_dead) ),+,
                    other => Err(format!("unsupported sample format {other:?}")),
                }
            };
        }
        build!(
            F::F32 => f32,
            F::F64 => f64,
            F::I8 => i8,
            F::I16 => i16,
            F::I24 => rodio::cpal::I24,
            F::I32 => i32,
            F::I64 => i64,
            F::U8 => u8,
            F::U16 => u16,
            F::U24 => rodio::cpal::U24,
            F::U32 => u32,
            F::U64 => u64,
        )
    }

    fn build_typed<T>(
        device: &rodio::cpal::Device,
        config: rodio::cpal::StreamConfig,
        control: crate::spatial::EightDControl,
        stream_dead: Arc<AtomicBool>,
    ) -> std::result::Result<(rodio::mixer::Mixer, rodio::cpal::Stream), String>
    where
        T: rodio::cpal::SizedSample + rodio::cpal::FromSample<f32>,
    {
        use rodio::cpal::traits::{DeviceTrait, StreamTrait};
        let channels = NonZeroU16::new(2).expect("stereo bus");
        let rate = NonZeroU32::new(config.sample_rate.max(1)).expect("rate > 0");
        let (mixer, source) = rodio::mixer::mixer(channels, rate);
        let mut source = crate::spatial::EightDSource::new(source, control);
        let out_channels = usize::from(config.channels).max(1);
        let stream = device
            .build_output_stream::<T, _, _>(
                &config,
                move |data: &mut [T], _| {
                    for frame in data.chunks_mut(out_channels) {
                        let l = source.next().unwrap_or(0.0);
                        let r = source.next().unwrap_or(0.0);
                        if out_channels == 1 {
                            frame[0] = rodio::cpal::Sample::from_sample(0.5 * (l + r));
                        } else {
                            frame[0] = rodio::cpal::Sample::from_sample(l);
                            if frame.len() > 1 {
                                frame[1] = rodio::cpal::Sample::from_sample(r);
                            }
                            for s in &mut frame[2..] {
                                *s = <T as rodio::cpal::Sample>::EQUILIBRIUM;
                            }
                        }
                    }
                },
                move |err| {
                    eprintln!("audio stream error: {err}");
                    if stream_fatal(&err) {
                        stream_dead.store(true, Ordering::Relaxed);
                    }
                },
                None,
            )
            .map_err(|e| e.to_string())?;
        stream.play().map_err(|e| e.to_string())?;
        Ok((mixer, stream))
    }
}

pub struct NativeEngine {
    state: Mutex<EngineState>,
    // Owns the output stream; dropping it stops audio. Also owns the mixer
    // whose final mix carries the 8D effect.
    _device: OutputSink,
    volume: Mutex<f32>,
    eight_d: crate::spatial::EightDControl,
    /// Set from the cpal error callback. The device is not rebuilt here;
    /// the next `ensure_engine` drops this engine and opens a new sink.
    stream_dead: Arc<AtomicBool>,
}

impl NativeEngine {
    pub fn new() -> Result<Self> {
        let stream_dead = Arc::new(AtomicBool::new(false));
        let eight_d = crate::spatial::EightDControl::new();
        let device = OutputSink::open(eight_d.clone(), Arc::clone(&stream_dead))?;
        let primary = rodio::Player::connect_new(&device.mixer);
        let outgoing = rodio::Player::connect_new(&device.mixer);
        // Drop crash leftovers from a previous run; enforce the file cap.
        crate::pcm_cache::sweep();
        Ok(Self {
            state: Mutex::new(EngineState {
                primary,
                outgoing,
                outgoing_deadline: None,
                outgoing_span: None,
                primary_fade: crate::transition::FadeControl::new(),
                mix: None,
                staged_next: None,
                current: None,
            }),
            _device: device,
            volume: Mutex::new(1.0),
            eight_d,
            stream_dead,
        })
    }

    /// Enable or bypass the output-stage 8D spatial effect.
    pub fn set_8d_enabled(&self, enabled: bool) {
        self.eight_d.set_enabled(enabled);
    }

    /// The output callback has stopped. Later `play` / `append` only edit
    /// rodio flags until the engine is dropped and reopened.
    pub fn stream_dead(&self) -> bool {
        self.stream_dead.load(Ordering::Relaxed)
    }

    /// A decoded source is queued and the output callback is still alive.
    pub fn has_source(&self) -> bool {
        if self.stream_dead() {
            return false;
        }
        self.current_id().is_some()
    }

    fn source_for(
        decoded: &std::sync::Arc<Decoded>,
        skip_ms: u64,
        fade: Arc<crate::transition::FadeControl>,
    ) -> crate::transition::TransitionSource<SharedPcm> {
        crate::transition::TransitionSource::passthrough(
            SharedPcm::suffix(decoded.clone(), skip_ms),
            fade,
        )
    }

    /// Start playback of a PCM file already on disk. The mixer keeps a
    /// short window; the song itself stays in the file. Returns the
    /// duration for status reporting.
    pub fn play_cached(&self, track_id: String) -> Result<u64> {
        if self.stream_dead() {
            return Err(PlaybackError::Audio("audio stream dead".into()));
        }
        let meta = crate::pcm_cache::probe(&track_id)
            .ok_or_else(|| PlaybackError::Audio("pcm miss".into()))?;
        let path = crate::pcm_cache::final_path(&track_id);
        let src = FilePcm::open(&path, meta.rate, meta.channels, 0, meta.frames)?;
        let vol = self.volume();
        let fade = crate::transition::FadeControl::new();
        let mix_handle = crate::transition::MixHandle::new(0);
        let wrapped = crate::transition::MixSource::new(
            crate::transition::TransitionSource::passthrough(src, fade.clone()),
            fade.clone(),
            mix_handle.clone(),
        );
        // Own `state` before touching the mixer so a seek aimed at the
        // previous track cannot stop the source this call just queued.
        let mut st = self
            .state
            .lock()
            .map_err(|_| PlaybackError::Audio("lock".into()))?;
        st.stop_outgoing();
        st.primary.stop();
        st.primary.set_volume(vol);
        st.primary.append(wrapped);
        st.primary.play();
        st.primary_fade = fade;
        st.mix = Some(mix_handle);
        st.staged_next = None;
        st.current = Some(Current::File {
            id: track_id,
            path,
            duration_ms: meta.duration_ms,
            rate: meta.rate,
            channels: meta.channels,
            frames: meta.frames,
            offset_ms: 0,
            delay_ms: 0,
            queued_at: Instant::now(),
            energy: EnergyWin::default(),
        });
        pin_pcm(&st.current);
        drop(st);
        trim_allocator();
        Ok(meta.duration_ms)
    }

    /// Smoothly transition from the currently playing track into a PCM-cached
    /// next track using the dual-deck mixer. The outgoing track fades out in
    /// place on `outgoing` while the incoming track starts on `primary` with
    /// the configured envelope. Both share the single `MixerDeviceSink`; once
    /// the outgoing fade finishes, `outgoing` is stopped and allocator pages
    /// are trimmed back to baseline.
    pub fn transition_to_cached(
        &self,
        track_id: String,
        plan: crate::transition::TransitionPlan,
    ) -> Result<u64> {
        if self.stream_dead() {
            return Err(PlaybackError::Audio("audio stream dead".into()));
        }
        let meta = crate::pcm_cache::probe(&track_id)
            .ok_or_else(|| PlaybackError::Audio("pcm miss".into()))?;
        let path = crate::pcm_cache::final_path(&track_id);
        let start_frame = plan.incoming_start_frame.min(meta.frames.saturating_sub(1));
        let start_ms = start_frame.saturating_mul(1000) / u64::from(meta.rate.max(1));
        let src = FilePcm::open_staged(&path, meta.rate, meta.channels, start_frame, meta.frames)?;
        let in_loop = if plan.loop_spec.target == crate::transition::LoopTarget::Incoming {
            crate::transition::LoopBuffer::load(&path, &meta, plan.loop_spec)
        } else {
            None
        };
        let vol = self.volume();
        let next_fade = crate::transition::FadeControl::new();
        let mix_handle = crate::transition::MixHandle::new(start_frame);
        let wrapped = crate::transition::MixSource::new(
            crate::transition::TransitionSource::incoming(src, plan, next_fade.clone(), in_loop),
            next_fade.clone(),
            mix_handle.clone(),
        );

        let mut st = self
            .state
            .lock()
            .map_err(|_| PlaybackError::Audio("lock".into()))?;
        // Stop any older outgoing deck before rotating primary -> outgoing.
        st.stop_outgoing();
        if !st.primary.empty() && plan.out_curve != crate::transition::EnvelopeKind::None {
            st.primary_fade.set_mid_open(plan.in_mid_open);
            st.primary_fade
                .arm_fade_out_with_echo(plan.out_curve, plan.out_ms, plan.out_echo_ms);
            let EngineState {
                primary, outgoing, ..
            } = &mut *st;
            std::mem::swap(primary, outgoing);
            st.outgoing.set_volume(vol);
            let total_ms = plan.outgoing_total_ms();
            st.outgoing_deadline = Some(Instant::now() + Duration::from_millis(total_ms));
            st.outgoing_span = Some((Instant::now(), u64::from(plan.mix_span_ms())));
        } else {
            st.primary.stop();
        }
        st.primary.stop();
        st.primary.set_volume(vol);
        st.primary.append(wrapped);
        st.primary.play();
        st.primary_fade = next_fade;
        st.mix = Some(mix_handle);
        st.staged_next = None;
        st.current = Some(Current::File {
            id: track_id,
            path,
            duration_ms: meta.duration_ms,
            rate: meta.rate,
            channels: meta.channels,
            frames: meta.frames,
            offset_ms: start_ms,
            delay_ms: u64::from(plan.in_delay_ms),
            queued_at: Instant::now(),
            energy: EnergyWin::default(),
        });
        pin_pcm(&st.current);
        drop(st);
        Ok(meta.duration_ms)
    }

    /// Pre-open and stage `track_id` inside the live `MixSource` so the audio
    /// callback triggers the transition on the EXACT `trigger_frame` with
    /// 0.00 ms jitter. Returns `Ok(true)` if staged inline, or `Ok(false)` if
    /// the live track is not a format-compatible `FilePcm` (caller should use
    /// the dual-deck fallback).
    pub fn stage_transition_cached(
        &self,
        track_id: String,
        plan: crate::transition::TransitionPlan,
    ) -> Result<bool> {
        if self.stream_dead() {
            return Err(PlaybackError::Audio("audio stream dead".into()));
        }
        let meta = crate::pcm_cache::probe(&track_id)
            .ok_or_else(|| PlaybackError::Audio("pcm miss".into()))?;
        let path = crate::pcm_cache::final_path(&track_id);
        let start_frame = plan.incoming_start_frame.min(meta.frames.saturating_sub(1));
        let start_ms = start_frame.saturating_mul(1000) / u64::from(meta.rate.max(1));
        // Pre-open and prime the first chunk OUTSIDE the engine lock (low read-ahead).
        let src = FilePcm::open_staged(&path, meta.rate, meta.channels, start_frame, meta.frames)?;
        let in_loop = if plan.loop_spec.target == crate::transition::LoopTarget::Incoming {
            crate::transition::LoopBuffer::load(&path, &meta, plan.loop_spec)
        } else {
            None
        };
        let out_loop = if plan.loop_spec.target == crate::transition::LoopTarget::Outgoing {
            self.current_pcm_info().and_then(|(_, out_path, out_meta)| {
                crate::transition::LoopBuffer::load(&out_path, &out_meta, plan.loop_spec)
            })
        } else {
            None
        };
        let next_fade = crate::transition::FadeControl::new();
        let incoming_src =
            crate::transition::TransitionSource::incoming(src, plan, next_fade.clone(), in_loop);
        let incoming_delay_frames =
            u64::from(plan.in_delay_ms).saturating_mul(u64::from(meta.rate)) / 1000;
        let mix_total_frames =
            u64::from(plan.mix_span_ms()).saturating_mul(u64::from(meta.rate)) / 1000;

        let mut st = self
            .state
            .lock()
            .map_err(|_| PlaybackError::Audio("lock".into()))?;
        let (cur_rate, cur_ch) = match st.current.as_ref() {
            Some(Current::File { rate, channels, .. }) => (*rate, *channels),
            _ => return Ok(false),
        };
        if cur_rate != meta.rate || cur_ch != meta.channels {
            return Ok(false);
        }
        let Some(mix) = st.mix.as_ref() else {
            return Ok(false);
        };
        let trigger_frame = plan
            .trigger_at_ms
            .saturating_mul(u64::from(cur_rate.max(1)))
            / 1000;
        mix.stage(
            trigger_frame,
            crate::transition::StagedDeck {
                source: incoming_src,
                fade: next_fade,
                out_curve: plan.out_curve,
                out_ms: plan.out_ms,
                out_echo_ms: plan.out_echo_ms,
                out_loop,
                mix_total_frames: mix_total_frames.max(1),
                incoming_start_frame: start_frame,
                incoming_delay_frames,
            },
        );
        st.staged_next = Some(StagedNextMeta {
            id: track_id,
            path,
            meta,
            offset_ms: start_ms,
            delay_ms: u64::from(plan.in_delay_ms),
        });
        Ok(true)
    }

    /// Cancel any staged (not-yet-triggered) inline transition.
    pub fn cancel_staged_transition(&self) {
        if let Ok(mut st) = self.state.lock() {
            st.cancel_staged();
        }
    }

    /// True while an inline transition is still waiting to cross `trigger_frame`.
    pub fn inline_staged_pending(&self) -> bool {
        self.state
            .lock()
            .map(|st| st.staged_next.is_some())
            .unwrap_or(false)
    }

    /// Briefly fade out the active track on the outgoing deck before a manual
    /// skip (when `fade_on_skip` is enabled). Clears `current` so the new track
    /// can start immediately on `primary`.
    pub fn fade_out_current(&self, duration_ms: u32) {
        if let Ok(mut st) = self.state.lock() {
            st.stop_outgoing();
            if !st.primary.empty() && duration_ms > 0 {
                st.primary_fade
                    .arm_fade_out(crate::transition::EnvelopeKind::Linear, duration_ms);
                let EngineState {
                    primary, outgoing, ..
                } = &mut *st;
                std::mem::swap(primary, outgoing);
                st.outgoing_deadline =
                    Some(Instant::now() + Duration::from_millis(u64::from(duration_ms) + 100));
            } else {
                st.primary.stop();
            }
            st.current = None;
            pin_pcm(&st.current);
        }
    }

    /// Halt audio and drop the current track state, freeing its PCM before
    /// a slow file load — so the old and new buffers never overlap in RSS.
    /// Also makes skips go silent instantly instead of trailing ~200ms.
    pub fn drop_current(&self) {
        if let Ok(mut st) = self.state.lock() {
            st.stop_outgoing();
            st.primary.stop();
            st.current = None;
            pin_pcm(&st.current);
        }
        trim_allocator();
    }

    /// Start progressive playback with the first decoded chunklet.
    /// `total_ms` is the full track length (0 = unknown, span is shown).
    pub fn play_first(
        &self,
        track_id: String,
        first: std::sync::Arc<Decoded>,
        total_ms: u64,
        gen: u64,
    ) -> Result<()> {
        if self.stream_dead() {
            return Err(PlaybackError::Audio("audio stream dead".into()));
        }
        let vol = self.volume();
        let fade = crate::transition::FadeControl::new();
        // Own `state` before `stop` so this queues under the same lock
        // `append_chunk` and `seek` already hold.
        let mut st = self
            .state
            .lock()
            .map_err(|_| PlaybackError::Audio("lock".into()))?;
        st.stop_outgoing();
        st.primary.stop();
        st.primary.set_volume(vol);
        st.primary.append(Self::source_for(&first, 0, fade.clone()));
        st.primary.play();
        st.primary_fade = fade;
        st.mix = None;
        st.staged_next = None;
        let duration_ms = first.duration_ms;
        let first_energy = rms_i16(&first.pcm);
        let frames = first.pcm.len() as u64 / first.channels.max(1) as u64;
        st.current = Some(Current::Prog(ProgState {
            id: track_id,
            gen,
            chunks: vec![first],
            dropped: 0,
            energies: vec![first_energy],
            cum_ms: vec![duration_ms],
            cum_frames: vec![frames],
            part: None,
            drop_played: false,
            gap: None,
            base: 0,
            appended: 1,
            total_ms,
            done: false,
            origin_ms: 0,
            seek_pos: Some((0, 0, Instant::now())),
        }));
        pin_pcm(&st.current);
        drop(st);
        trim_allocator();
        Ok(())
    }

    /// Remember the PCM file this generation is writing, so played
    /// chunklets can be dropped and a backward seek can read them back.
    pub fn note_pcm_part(
        &self,
        track_id: &str,
        gen: u64,
        path: PathBuf,
        rate: u32,
        channels: u16,
    ) -> Result<()> {
        let mut st = self
            .state
            .lock()
            .map_err(|_| PlaybackError::Audio("lock".into()))?;
        match st.current.as_mut() {
            Some(Current::Prog(p)) if p.id == track_id && p.gen == gen => {
                p.part = Some(PartPlay {
                    path,
                    rate,
                    channels,
                });
                Ok(())
            }
            Some(Current::File { .. }) | Some(Current::Prog(_)) | None => Ok(()),
        }
    }

    /// Like [`Self::play_first`], but the first chunk begins at `origin_ms`
    /// (a file seek that did not start at zero).
    pub fn play_first_at(
        &self,
        track_id: String,
        first: std::sync::Arc<Decoded>,
        total_ms: u64,
        gen: u64,
        origin_ms: u64,
    ) -> Result<()> {
        self.play_first(track_id, first, total_ms, gen)?;
        if let Ok(mut st) = self.state.lock() {
            if let Some(Current::Prog(p)) = st.current.as_mut() {
                let dur = p.cum_ms.first().copied().unwrap_or(0);
                p.origin_ms = origin_ms;
                p.drop_played = true;
                if let Some(end) = p.cum_ms.first_mut() {
                    *end = origin_ms + dur;
                }
            }
        }
        Ok(())
    }

    /// Append a decoded chunklet to the in-progress track. Rejects chunks
    /// for a stale track or a superseded generation (same-track replay):
    /// the generation check above in the pipeline is thread-racy, so the
    /// engine re-verifies ownership under its own lock here.
    pub fn append_chunk(
        &self,
        track_id: &str,
        gen: u64,
        chunk: std::sync::Arc<Decoded>,
    ) -> Result<()> {
        let mut st = self
            .state
            .lock()
            .map_err(|_| PlaybackError::Audio("lock".into()))?;
        let fade = st.primary_fade.clone();
        let EngineState {
            primary, current, ..
        } = &mut *st;
        match current.as_mut() {
            Some(Current::Prog(p)) if p.id == track_id && p.gen == gen => {
                primary.append(Self::source_for(&chunk, 0, fade));
                let end = p.decoded_span_ms() + chunk.duration_ms;
                let frames = chunk.pcm.len() as u64 / chunk.channels.max(1) as u64;
                let end_frame = p.cum_frames.last().copied().unwrap_or(0) + frames;
                p.energies.push(rms_i16(&chunk.pcm));
                p.chunks.push(chunk);
                p.cum_ms.push(end);
                p.cum_frames.push(end_frame);
                p.appended += 1;
                p.release_played(primary.len());
                Ok(())
            }
            _ => Err(PlaybackError::Audio("stale pipeline chunk dropped".into())),
        }
    }

    /// Record a decoded chunklet in the timeline without queueing it.
    /// Streaming seeks past the decoded span use this to race the decoder
    /// to the target: the playing queue keeps its current length, so the
    /// backpressure cap sees nothing to wait for, and the seek landing
    /// appends the tail from the target chunk. If the seek never lands
    /// (timeout / a newer seek), [`Self::flush_held`] queues the tail so
    /// playback still has the missing audio.
    pub fn append_chunk_held(
        &self,
        track_id: &str,
        gen: u64,
        chunk: std::sync::Arc<Decoded>,
    ) -> Result<()> {
        let mut st = self
            .state
            .lock()
            .map_err(|_| PlaybackError::Audio("lock".into()))?;
        let queued = st.primary.len();
        match st.current.as_mut() {
            Some(Current::Prog(p)) if p.id == track_id && p.gen == gen => {
                let end = p.decoded_span_ms() + chunk.duration_ms;
                let frames = chunk.pcm.len() as u64 / chunk.channels.max(1) as u64;
                let end_frame = p.cum_frames.last().copied().unwrap_or(0) + frames;
                p.energies.push(rms_i16(&chunk.pcm));
                p.chunks.push(chunk);
                p.cum_ms.push(end);
                p.cum_frames.push(end_frame);
                p.release_played(queued);
                Ok(())
            }
            _ => Err(PlaybackError::Audio("stale pipeline chunk dropped".into())),
        }
    }

    /// Replace a streaming timeline with one that starts at `origin_ms`
    /// (seek fast-forward/rewind). The gap between the old and new position
    /// is skipped, not decoded: the first Chunklet already starts at
    /// `origin_ms`, and `skip_ms` is the offset into it that playback
    /// resumes from. Old chunks and the PCM part file are discarded — the
    /// part file is contiguous from zero and can no longer describe the
    /// tail, so the caller also stops writing it.
    pub fn restart_progressive(
        &self,
        track_id: &str,
        gen: u64,
        chunk: std::sync::Arc<Decoded>,
        origin_ms: u64,
        skip_ms: u64,
    ) -> Result<()> {
        let vol = self.volume();
        let mut st = self
            .state
            .lock()
            .map_err(|_| PlaybackError::Audio("lock".into()))?;
        let fade = crate::transition::FadeControl::new();
        let EngineState {
            primary,
            primary_fade,
            current,
            ..
        } = &mut *st;
        let Some(Current::Prog(p)) = current.as_mut() else {
            return Err(PlaybackError::Audio("stale pipeline chunk dropped".into()));
        };
        if p.id != track_id || p.gen != gen {
            return Err(PlaybackError::Audio("stale pipeline chunk dropped".into()));
        }
        let was_paused = primary.is_paused();
        primary.stop();
        let frames = chunk.pcm.len() as u64 / chunk.channels.max(1) as u64;
        p.chunks.clear();
        p.energies.clear();
        p.cum_ms.clear();
        p.cum_frames.clear();
        p.part = None;
        p.gap = None;
        p.dropped = 0;
        p.base = 0;
        p.appended = 1;
        p.origin_ms = origin_ms;
        p.seek_pos = Some((0, skip_ms, Instant::now()));
        p.energies.push(rms_i16(&chunk.pcm));
        p.cum_ms.push(origin_ms.saturating_add(chunk.duration_ms));
        p.cum_frames.push(frames);
        p.chunks.push(chunk.clone());
        primary.set_volume(vol);
        primary.append(Self::source_for(&chunk, skip_ms, fade.clone()));
        if was_paused {
            primary.pause();
        } else {
            primary.play();
        }
        *primary_fade = fade;
        Ok(())
    }

    /// Queue every decoded-but-unqueued chunklet at the tail. No-op when
    /// the mixer already holds the whole decoded timeline.
    pub fn flush_held(&self, track_id: &str, gen: u64) {
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        let fade = st.primary_fade.clone();
        let EngineState {
            primary, current, ..
        } = &mut *st;
        let Some(Current::Prog(p)) = current.as_mut() else {
            return;
        };
        if p.id != track_id || p.gen != gen {
            return;
        }
        while p.base + p.appended < p.dropped + p.chunks.len() {
            let idx = (p.base + p.appended).saturating_sub(p.dropped);
            let Some(chunk) = p.chunks.get(idx) else {
                break;
            };
            primary.append(Self::source_for(chunk, 0, fade.clone()));
            p.appended += 1;
        }
    }

    /// Mark all chunklets appended (end-of-track detection enabled).
    pub fn finish_chunks(&self, track_id: &str, gen: u64) -> Result<()> {
        let mut st = self
            .state
            .lock()
            .map_err(|_| PlaybackError::Audio("lock".into()))?;
        match st.current.as_mut() {
            Some(Current::Prog(p)) if p.id == track_id && p.gen == gen => {
                p.done = true;
                Ok(())
            }
            _ => Err(PlaybackError::Audio("stale pipeline finish dropped".into())),
        }
    }

    pub fn current_id(&self) -> Option<String> {
        self.state
            .lock()
            .ok()
            .and_then(|st| match st.current.as_ref() {
                Some(Current::File { id, .. }) => Some(id.clone()),
                Some(Current::Prog(p)) => Some(p.id.clone()),
                None => None,
            })
    }

    /// Decoded span in ms (full duration for single-source tracks).
    pub fn decoded_span_ms(&self) -> u64 {
        self.state
            .lock()
            .ok()
            .and_then(|st| match st.current.as_ref() {
                Some(Current::File { duration_ms, .. }) => Some(*duration_ms),
                Some(Current::Prog(p)) => Some(p.decoded_span_ms()),
                None => None,
            })
            .unwrap_or(0)
    }

    /// Return `(track_id, pcm_path, pcm_meta)` for the currently playing track
    /// when it has an on-disk PCM file (`File` playback or finished `Prog` part).
    pub fn current_pcm_info(&self) -> Option<(String, PathBuf, crate::pcm_cache::PcmMeta)> {
        let st = self.state.lock().ok()?;
        match st.current.as_ref()? {
            Current::File {
                id,
                path,
                duration_ms,
                rate,
                channels,
                frames,
                ..
            } => Some((
                id.clone(),
                path.clone(),
                crate::pcm_cache::PcmMeta {
                    rate: *rate,
                    channels: *channels,
                    frames: *frames,
                    duration_ms: *duration_ms,
                },
            )),
            Current::Prog(p) => {
                if let Some(meta) = crate::pcm_cache::probe(&p.id) {
                    return Some((p.id.clone(), crate::pcm_cache::final_path(&p.id), meta));
                }
                let part = p.part.as_ref()?;
                let frames = p.cum_frames.last().copied().unwrap_or(0);
                if frames == 0 {
                    return None;
                }
                let duration_ms = frames.saturating_mul(1000) / u64::from(part.rate.max(1));
                Some((
                    p.id.clone(),
                    part.path.clone(),
                    crate::pcm_cache::PcmMeta {
                        rate: part.rate,
                        channels: part.channels,
                        frames,
                        duration_ms,
                    },
                ))
            }
        }
    }

    /// PCM for phrase analysis. A finished cache file or a part file that
    /// actually contains the decoded tail is used as-is. A part file that
    /// stalled while playback continued is not the outro — the scanner would
    /// read past EOF, get nothing, and schedule a 4 s fade at the metadata
    /// end, after the mixer has already run out of samples. The retained
    /// chunklets are the audio still in the song, so those are written to a
    /// temp file and analyzed instead.
    pub fn analysis_pcm(&self) -> Option<AnalysisPcm> {
        enum Ready {
            File(AnalysisPcm),
            Tail(String, u32, u16, u64, Vec<i16>),
        }
        let ready = {
            let st = self.state.lock().ok()?;
            match st.current.as_ref()? {
                Current::File {
                    path,
                    rate,
                    channels,
                    frames,
                    duration_ms,
                    ..
                } => Ready::File(AnalysisPcm {
                    path: path.clone(),
                    meta: crate::pcm_cache::PcmMeta {
                        rate: *rate,
                        channels: *channels,
                        frames: *frames,
                        duration_ms: *duration_ms,
                    },
                    origin_ms: 0,
                    temporary: false,
                }),
                Current::Prog(p) => {
                    if let Some(ready) = prog_file_analysis(p) {
                        Ready::File(ready)
                    } else {
                        let (id, rate, channels, origin_ms, pcm) = snapshot_tail(p)?;
                        Ready::Tail(id, rate, channels, origin_ms, pcm)
                    }
                }
            }
        };
        match ready {
            Ready::File(src) => Some(src),
            Ready::Tail(id, rate, channels, origin_ms, pcm) => {
                let path = tail_snapshot_path(&id);
                let meta = crate::pcm_cache::write_pcm_file(&path, rate, channels, &pcm).ok()?;
                eprintln!(
                    "sonora native: smart mix scanning live tail ({origin_ms}ms + {}ms, part file has no outro)",
                    meta.duration_ms
                );
                Some(AnalysisPcm {
                    path,
                    meta,
                    origin_ms,
                    temporary: true,
                })
            }
        }
    }

    /// The decoded timeline has caught the end of the track. Metadata can
    /// still be longer; a mix scheduled against that label never arrives.
    pub fn playback_complete(&self) -> bool {
        self.state
            .lock()
            .ok()
            .map(|st| match st.current.as_ref() {
                Some(Current::File { .. }) => true,
                Some(Current::Prog(p)) => p.done,
                None => false,
            })
            .unwrap_or(false)
    }

    /// Stream-decode a local or downloaded audio file straight into `pcm_cache`
    /// without buffering the file in RAM. Returns the decoded duration in ms.
    pub fn prime_audio_file(track_id: String, path: &std::path::Path) -> Result<u64> {
        if let Some(ms) = crate::pcm_cache::duration_ms(&track_id) {
            return Ok(ms);
        }
        let OpenedFile { format, track } = open_file_format(path)?;
        let tid = track.id;
        let audio_params = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .ok_or_else(|| PlaybackError::Decode("no audio params".into()))?;
        let rate = audio_params.sample_rate.unwrap_or(44_100);
        let channels = audio_params
            .channels
            .as_ref()
            .map(|c| c.count() as u16)
            .unwrap_or(2);
        let decoder = symphonia::default::get_codecs()
            .make_audio_decoder(audio_params, &AudioDecoderOptions::default())
            .map_err(|e| PlaybackError::Decode(format!("codec: {e}")))?;
        let mut writer = crate::pcm_cache::PartWriter::create(&track_id, 0, rate, channels)?;
        let result = decode_opened(
            (format, tid, rate, channels, decoder),
            &mut |buf: &[f32]| writer.append(buf),
        );
        match result {
            Ok((_, _, duration_ms)) => {
                writer.finish()?;
                trim_allocator();
                Ok(duration_ms)
            }
            Err(e) => {
                writer.abort();
                Err(e)
            }
        }
    }

    /// Decode into the on-disk PCM cache without playing (background
    /// prefetch of upcoming tracks). Streams straight to the file — no
    /// full-size transient. Returns the duration without touching playback.
    ///
    /// Deliberately an associated function with no `&self`: it touches no
    /// engine state, only the PCM file cache. Prefetch used to call it
    /// while holding the engine mutex — for the length of a whole-song
    /// decode — which froze song changes behind `claim_and_silence`/
    /// `begin_loading` (the "new song stuck at 0:00 paused" bug).
    /// NOTE: blocking; callers run this on a blocking thread.
    pub fn prime_file(track_id: String, bytes: Vec<u8>) -> Result<u64> {
        if let Some(ms) = crate::pcm_cache::duration_ms(&track_id) {
            return Ok(ms);
        }
        let len = bytes.len();
        let opened = open_decoder_shared(Arc::new(bytes), len, Some("m4a"))?;
        let (_, _, rate, channels, _) = &opened;
        let mut writer = crate::pcm_cache::PartWriter::create(&track_id, 0, *rate, *channels)?;
        let result = decode_opened(opened, &mut |buf: &[f32]| writer.append(buf));
        match result {
            Ok((_, _, duration_ms)) => {
                writer.finish()?;
                trim_allocator();
                Ok(duration_ms)
            }
            Err(e) => {
                writer.abort();
                Err(e)
            }
        }
    }

    pub fn is_decoded(&self, track_id: &str) -> bool {
        crate::pcm_cache::is_cached(track_id)
    }

    /// Queued-but-unplayed source count (mixer backlog). The decrypt pipeline
    /// waits when this is high so it can't pile a whole track of PCM into
    /// rodio faster than playback drains it.
    pub fn pending(&self) -> usize {
        self.state.lock().map(|st| st.primary.len()).unwrap_or(0)
    }

    /// Every PCM buffer the engine currently pins (live track only — the
    /// idle cache lives on disk now). The second tuple is (file entries,
    /// file bytes) for telemetry.
    pub fn retention(&self) -> Retention {
        let (cache_entries, cache_bytes) = crate::pcm_cache::stats();
        let (current_chunks, current_bytes, pending) = self
            .state
            .lock()
            .map(|st| {
                let (chunks, bytes) = match st.current.as_ref() {
                    Some(Current::File { rate, channels, .. }) => {
                        // One chunk on the callback plus the reader's queue.
                        let samples = (*rate as usize)
                            * (*channels as usize)
                            * WINDOW_SECS as usize
                            * (READ_AHEAD + 1);
                        (1, samples * std::mem::size_of::<i16>())
                    }
                    Some(Current::Prog(p)) => (
                        p.chunks.len(),
                        p.chunks
                            .iter()
                            .map(|c| c.pcm.len() * std::mem::size_of::<i16>())
                            .sum(),
                    ),
                    None => (0, 0),
                };
                (chunks, bytes, st.primary.len() + st.outgoing.len())
            })
            .unwrap_or_default();
        // File playback pins one window (the mixer source owns it).
        // ProgState pins the chunklets the mixer has not finished.
        Retention {
            cache_entries,
            cache_bytes,
            current_chunks,
            current_bytes,
            pending,
        }
    }

    pub fn pause(&self) -> Result<()> {
        let st = self
            .state
            .lock()
            .map_err(|_| PlaybackError::Audio("lock".into()))?;
        st.primary.pause();
        if st.outgoing_deadline.is_some() {
            st.outgoing.pause();
        }
        Ok(())
    }

    /// The queued audio for the current track has been consumed.
    /// `has_source` stays true — the track is still current — but
    /// unpausing would sit on an empty mixer. A progressive track that
    /// is between chunklets (`done == false`) is not spent.
    pub fn source_spent(&self) -> bool {
        if self.stream_dead() {
            return false;
        }
        let Ok(st) = self.state.lock() else {
            return false;
        };
        if !st.primary.empty() {
            return false;
        }
        match st.current.as_ref() {
            Some(Current::File { .. }) => true,
            Some(Current::Prog(p)) => p.done,
            None => false,
        }
    }

    pub fn resume(&self) -> Result<()> {
        if self.source_spent() {
            return Err(PlaybackError::Audio("track finished".into()));
        }
        let st = self
            .state
            .lock()
            .map_err(|_| PlaybackError::Audio("lock".into()))?;
        st.primary.play();
        if st.outgoing_deadline.is_some() {
            st.outgoing.play();
        }
        Ok(())
    }

    pub fn stop(&self) -> Result<()> {
        let mut st = self
            .state
            .lock()
            .map_err(|_| PlaybackError::Audio("lock".into()))?;
        st.stop_outgoing();
        st.primary.stop();
        st.mix = None;
        st.current = None;
        pin_pcm(&st.current);
        drop(st);
        trim_allocator();
        Ok(())
    }

    pub fn seek(&self, position_ms: u64) -> Result<SeekOutcome> {
        let vol = self.volume();
        let mut st = self
            .state
            .lock()
            .map_err(|_| PlaybackError::Audio("lock".into()))?;
        st.stop_outgoing();
        let fade = crate::transition::FadeControl::new();
        let EngineState {
            primary,
            primary_fade,
            current,
            ..
        } = &mut *st;
        match current.as_mut() {
            None => Ok(SeekOutcome::Applied),
            Some(Current::File {
                path,
                duration_ms,
                rate,
                channels,
                frames,
                offset_ms,
                delay_ms,
                queued_at,
                energy,
                ..
            }) => {
                // Rebuild the source at the new offset. rodio's try_seek
                // reports success when nothing is queued, so a finished or
                // paused buffer used to ignore the seek with no error.
                // The rebuilt source starts at `target`, so remember it:
                // `get_pos` counts from the window start, not the song.
                let mut target = position_ms;
                if *duration_ms > 0 && target >= *duration_ms {
                    target = *duration_ms - 1;
                }
                let start_frame = target.saturating_mul(u64::from((*rate).max(1))) / 1000;
                let start_frame = start_frame.min((*frames).saturating_sub(1));
                let src = FilePcm::open(path, *rate, *channels, start_frame, *frames)?;
                let mix_handle = crate::transition::MixHandle::new(start_frame);
                let wrapped = crate::transition::MixSource::new(
                    crate::transition::TransitionSource::passthrough(src, fade.clone()),
                    fade.clone(),
                    mix_handle.clone(),
                );
                let was_paused = primary.is_paused();
                primary.stop();
                primary.set_volume(vol);
                primary.append(wrapped);
                if was_paused {
                    primary.pause();
                } else {
                    primary.play();
                }
                *primary_fade = fade;
                *offset_ms = target;
                *delay_ms = 0;
                *queued_at = Instant::now();
                *energy = EnergyWin::default();
                st.mix = Some(mix_handle);
                Ok(SeekOutcome::Applied)
            }
            Some(Current::Prog(p)) => {
                p.release_played(primary.len());
                let mut target = position_ms;
                if p.done {
                    let span = p.decoded_span_ms();
                    if span == 0 {
                        return Ok(SeekOutcome::Applied);
                    }
                    // `locate` treats the span end as outside the audio.
                    // A finished track has nothing more to decode, so a
                    // seek there used to wait until the timeout.
                    if target >= span {
                        target = span - 1;
                    }
                }
                let Some((i, offset)) = p.locate(target) else {
                    return Ok(SeekOutcome::BeyondSpan);
                };
                let was_paused = primary.is_paused();
                if i < p.dropped {
                    // Those chunklets were released. Play up to the first
                    // one still in RAM from the part file, then the tail.
                    let Some(part) = p.part.clone() else {
                        return Ok(SeekOutcome::BeyondSpan);
                    };
                    let Some(&end_frame) = p.cum_frames.get(p.dropped.wrapping_sub(1)) else {
                        return Ok(SeekOutcome::BeyondSpan);
                    };
                    if end_frame == 0 {
                        return Ok(SeekOutcome::BeyondSpan);
                    }
                    let start_frame = target.saturating_mul(u64::from(part.rate.max(1))) / 1000;
                    let start_frame = start_frame.min(end_frame - 1);
                    let id = p.id.clone();
                    let src = FilePcm::open_part(&id, &part, start_frame, end_frame)?;
                    let wrapped =
                        crate::transition::TransitionSource::passthrough(src, fade.clone());
                    primary.stop();
                    primary.set_volume(vol);
                    primary.append(wrapped);
                    for chunk in &p.chunks {
                        primary.append(Self::source_for(chunk, 0, fade.clone()));
                    }
                    if was_paused {
                        primary.pause();
                    } else {
                        primary.play();
                    }
                    *primary_fade = fade;
                    let end_ms = p.prefix_ms(p.dropped);
                    p.base = p.dropped;
                    p.appended = p.chunks.len();
                    p.gap = Some(Gap {
                        start_ms: target,
                        end_ms,
                        queued_at: Instant::now(),
                        energy: EnergyWin::default(),
                    });
                    p.seek_pos = Some((p.dropped, 0, Instant::now()));
                    return Ok(SeekOutcome::Applied);
                }
                // Rebuild the queue from the target chunk: stop, then append
                // the tail. Synchronous throughout (no awaits) so a pipeline
                // append cannot interleave mid-rebuild. The queue then holds
                // exactly the retained chunklets from `i`, recorded via
                // base/appended.
                let skip_n = i - p.dropped;
                primary.stop();
                primary.set_volume(vol);
                for (j, chunk) in p.chunks.iter().enumerate().skip(skip_n) {
                    let orig = p.dropped + j;
                    let skip = if orig == i { offset } else { 0 };
                    primary.append(Self::source_for(chunk, skip, fade.clone()));
                }
                if was_paused {
                    primary.pause();
                } else {
                    primary.play();
                }
                *primary_fade = fade;
                p.gap = None;
                p.base = i;
                p.appended = p.chunks.len() - skip_n;
                p.seek_pos = Some((i, offset, Instant::now()));
                Ok(SeekOutcome::Applied)
            }
        }
    }

    pub fn set_volume(&self, level: f32) -> Result<()> {
        let level = level.clamp(0.0, 1.0);
        *self
            .volume
            .lock()
            .map_err(|_| PlaybackError::Audio("lock".into()))? = level;
        let st = self
            .state
            .lock()
            .map_err(|_| PlaybackError::Audio("lock".into()))?;
        st.primary.set_volume(level);
        if st.outgoing_deadline.is_some() {
            st.outgoing.set_volume(level);
        }
        Ok(())
    }

    pub fn volume(&self) -> f32 {
        self.volume.lock().map(|v| *v).unwrap_or(1.0)
    }

    pub fn status(&self) -> NativeStatus {
        let mut st = match self.state.lock() {
            Ok(g) => g,
            Err(_) => return NativeStatus::default(),
        };
        let reaped = st.reap_and_promote();
        let remaining = st.primary.len();
        let stream_dead = self.stream_dead();
        let paused = st.primary.is_paused();
        let empty = st.primary.empty();
        let raw_ms = st.primary.get_pos().as_millis() as u64;
        let mix_progress = st.mix.as_ref().and_then(|m| m.mix_progress()).or_else(|| {
            st.outgoing_span.map(|(started, total)| {
                let el = started.elapsed().as_millis() as f32;
                (el / total.max(1) as f32).clamp(0.0, 1.0)
            })
        });
        // While `staged_next` is still waiting for the title flip (`p < MIX_META_SWITCH`),
        // keep reporting Track A's frame; once promoted, report Track B's frame.
        let mix_frame = st.mix.as_ref().map(|m| {
            if m.state() == crate::transition::HANDOFF_OVERLAPPING && st.staged_next.is_none() {
                m.incoming_frame.load(Ordering::Relaxed)
            } else {
                m.active_frame.load(Ordering::Relaxed)
            }
        });
        if let Some(Current::Prog(p)) = st.current.as_mut() {
            p.release_played(remaining);
        }
        let result = match st.current.as_mut() {
            Some(Current::File {
                id,
                path,
                duration_ms,
                rate,
                channels,
                offset_ms,
                delay_ms,
                queued_at,
                energy,
                ..
            }) => {
                let playing = audible(stream_dead, paused, empty, false);
                let position_ms = if let Some(frame) = mix_frame {
                    (frame.saturating_mul(1000) / u64::from((*rate).max(1))).min(*duration_ms)
                } else {
                    let raw = raw_ms.saturating_sub(*delay_ms);
                    let settled = queued_at.elapsed() >= Duration::from_millis(SINGLE_SETTLE_MS);
                    single_position(*offset_ms, raw, *duration_ms, settled)
                };
                let energy = file_energy(path, *rate, *channels, position_ms, energy);
                NativeStatus {
                    playing,
                    track_id: Some(id.clone()),
                    position_ms,
                    duration_ms: *duration_ms,
                    energy,
                    mix_progress,
                }
            }
            Some(Current::Prog(p)) => {
                let raw = raw_ms;
                if p.in_gap(remaining) {
                    let playing = audible(stream_dead, paused, empty, !p.done);
                    let track_id = p.id.clone();
                    let duration_ms = p.report_duration();
                    let (path, rate, channels) = match p.part.as_ref() {
                        Some(part) => (part.path.clone(), part.rate, part.channels),
                        None => {
                            let position_ms = p.gap.as_ref().map(|g| g.start_ms).unwrap_or(0);
                            drop(st);
                            if reaped {
                                trim_allocator();
                            }
                            return NativeStatus {
                                playing,
                                track_id: Some(track_id),
                                position_ms,
                                duration_ms,
                                energy: 0.0,
                                mix_progress,
                            };
                        }
                    };
                    let Some(gap) = p.gap.as_mut() else {
                        drop(st);
                        if reaped {
                            trim_allocator();
                        }
                        return NativeStatus::default();
                    };
                    let settled =
                        gap.queued_at.elapsed() >= Duration::from_millis(SINGLE_SETTLE_MS);
                    let position_ms = if settled {
                        gap.start_ms
                            .saturating_add(raw)
                            .min(gap.end_ms.saturating_sub(1))
                    } else {
                        gap.start_ms
                    };
                    let energy = file_energy(&path, rate, channels, position_ms, &mut gap.energy);
                    NativeStatus {
                        playing,
                        track_id: Some(track_id),
                        position_ms,
                        duration_ms,
                        energy,
                        mix_progress,
                    }
                } else {
                    let idx = p.live_index(remaining);
                    let chunk_dur = p.cum_ms.get(idx).copied().unwrap_or(0) - p.prefix_ms(idx);
                    // Landing spot just after seek/play: report it exactly for
                    // 200ms (the mixer needs a tick to switch sources, so the
                    // clock may still show the retired one).
                    if let Some((si, so, at)) = p.seek_pos {
                        if si == idx && at.elapsed() < Duration::from_millis(200) {
                            let playing = audible(stream_dead, paused, empty, !p.done);
                            let position_ms = p.prefix_ms(idx) + so;
                            let out = NativeStatus {
                                playing,
                                track_id: Some(p.id.clone()),
                                position_ms,
                                duration_ms: p.report_duration(),
                                energy: p.instant_energy(position_ms),
                                mix_progress,
                            };
                            drop(st);
                            if reaped {
                                trim_allocator();
                            }
                            return out;
                        }
                    }
                    // Seek offset into the current chunk (0 unless landed here).
                    let off = match p.seek_pos {
                        Some((si, so, _)) if si == idx => so,
                        _ => 0,
                    };
                    // Clamp the tail of a stale reading (queue advanced a tick
                    // ahead of the clock); normal readings pass through untouched.
                    let raw = raw.min(chunk_dur.saturating_sub(off));
                    let playing = audible(stream_dead, paused, empty, !p.done);
                    let position_ms = p.prefix_ms(idx) + off + raw;
                    NativeStatus {
                        playing,
                        track_id: Some(p.id.clone()),
                        position_ms,
                        duration_ms: p.report_duration(),
                        energy: p.instant_energy(position_ms),
                        mix_progress,
                    }
                }
            }
            None => NativeStatus::default(),
        };
        drop(st);
        if reaped {
            trim_allocator();
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dead_stream_is_not_playing() {
        assert!(!audible(true, false, false, false));
        assert!(!audible(true, false, true, true));
        assert!(audible(false, false, false, false));
        assert!(audible(false, false, true, true));
        assert!(!audible(false, false, true, false));
        assert!(!audible(false, true, false, true));
    }

    #[test]
    fn xrun_is_not_a_dead_stream() {
        use rodio::cpal::StreamError;
        // cpal recovers an xrun in place; only a lost/invalid stream ends
        // playback. (A recoverable glitch used to freeze the whole track.)
        assert!(!stream_fatal(&StreamError::BufferUnderrun));
        assert!(stream_fatal(&StreamError::DeviceNotAvailable));
        assert!(stream_fatal(&StreamError::StreamInvalidated));
    }

    #[test]
    fn file_pcm_yields_silence_while_the_reader_is_behind() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<i16>>(1);
        let mut src = FilePcm {
            path: PathBuf::new(),
            rate: 8_000,
            channels: 1,
            start_frame: 0,
            end_frame: 8_000,
            span_samples: 8_000,
            emitted: 0,
            buf: Vec::new(),
            pos: 0,
            rx: Some(rx),
            reader: None,
        };
        // Nothing queued yet, reader still alive: a missed tick is silence,
        // never a block (that was the device underrun) and never EOF.
        assert_eq!(src.next(), Some(0.0));
        assert_eq!(src.next(), Some(0.0));
        tx.send(vec![1000]).unwrap();
        drop(tx);
        assert!(src.next().unwrap() > 0.0);
        // Queue drained and the reader is done: the track really ends.
        assert_eq!(src.next(), None);
    }

    #[test]
    fn chunk_helpers() {
        // locate: boundaries belong to the next chunk.
        let cum = [10_000, 21_000, 33_000];
        assert_eq!(locate_chunk(&cum, 0), Some((0, 0)));
        assert_eq!(locate_chunk(&cum, 9_999), Some((0, 9_999)));
        assert_eq!(locate_chunk(&cum, 10_000), Some((1, 0)));
        assert_eq!(locate_chunk(&cum, 32_999), Some((2, 11_999)));
        assert_eq!(locate_chunk(&cum, 33_000), None);
        assert_eq!(locate_chunk(&[], 5), None);
        // live_index: consumed = appended - remaining, from base.
        let chunk = std::sync::Arc::new(Decoded {
            pcm: vec![],
            rate: 44100,
            channels: 2,
            duration_ms: 0,
        });
        let prog = ProgState {
            id: "t".into(),
            gen: 7,
            chunks: vec![chunk.clone(), chunk.clone(), chunk],
            dropped: 0,
            energies: vec![0.1, 0.2, 0.3],
            cum_ms: vec![10_000, 21_000, 33_000],
            cum_frames: vec![100, 210, 330],
            part: None,
            drop_played: false,
            gap: None,
            base: 1,
            appended: 2,
            total_ms: 33_000,
            done: false,
            origin_ms: 0,
            seek_pos: None,
        };
        assert_eq!(prog.live_index(2), 1); // nothing consumed yet
        assert_eq!(prog.live_index(1), 2); // one finished
        assert_eq!(prog.live_index(0), 2); // drained: hold last
        assert_eq!(prog.prefix_ms(2), 21_000);
        assert_eq!(prog.locate(10_000), Some((1, 0)));
    }

    #[test]
    fn release_played_keeps_only_the_mixer_queue() {
        let chunk = |n: i16| {
            std::sync::Arc::new(Decoded {
                pcm: vec![n; 8],
                rate: 8_000,
                channels: 1,
                duration_ms: 1,
            })
        };
        let mut prog = ProgState {
            id: "t".into(),
            gen: 1,
            chunks: vec![chunk(1), chunk(2), chunk(3), chunk(4)],
            dropped: 0,
            energies: vec![0.0; 4],
            cum_ms: vec![1, 2, 3, 4],
            cum_frames: vec![1, 2, 3, 4],
            part: Some(PartPlay {
                path: PathBuf::from("unused"),
                rate: 8_000,
                channels: 1,
            }),
            drop_played: false,
            gap: None,
            base: 0,
            appended: 4,
            total_ms: 4,
            done: false,
            origin_ms: 0,
            seek_pos: None,
        };
        // One source still queued → three played. Those three leave RAM.
        prog.release_played(1);
        assert_eq!(prog.dropped, 3);
        assert_eq!(prog.chunks.len(), 1);
        assert_eq!(prog.chunks[0].pcm[0], 4);
        // The timeline used by seek is still the whole song.
        assert_eq!(prog.locate(0), Some((0, 0)));
        assert_eq!(prog.cum_frames.len(), 4);
        // No part file and drop_played=false: nothing to seek back into, so the PCM stays.
        prog.part = None;
        prog.release_played(0);
        assert_eq!(prog.chunks.len(), 1);
        // Disk-backed file playback (drop_played=true) drops played chunks even without a part file.
        prog.chunks.push(chunk(5));
        prog.appended = 5;
        prog.drop_played = true;
        prog.release_played(1);
        assert_eq!(prog.dropped, 4);
        assert_eq!(prog.chunks.len(), 1);
        assert_eq!(prog.chunks[0].pcm[0], 5);
    }

    #[test]
    fn release_played_keeps_chunks_the_part_file_does_not_hold() {
        let path = std::env::temp_dir().join(format!(
            "sonora-release-{}-{}.bin",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        // Header plus 2 mono frames. Anything past frame 2 is not on disk.
        std::fs::write(&path, vec![0u8; 32 + 4]).unwrap();
        let chunk = |n: i16| {
            std::sync::Arc::new(Decoded {
                pcm: vec![n; 8],
                rate: 8_000,
                channels: 1,
                duration_ms: 1,
            })
        };
        let mut prog = ProgState {
            id: "t".into(),
            gen: 1,
            chunks: vec![chunk(1), chunk(2), chunk(3), chunk(4)],
            dropped: 0,
            energies: vec![0.0; 4],
            cum_ms: vec![1, 2, 3, 4],
            cum_frames: vec![2, 4, 6, 8],
            part: Some(PartPlay {
                path: path.clone(),
                rate: 8_000,
                channels: 1,
            }),
            drop_played: false,
            gap: None,
            base: 0,
            appended: 4,
            total_ms: 4,
            done: false,
            origin_ms: 0,
            seek_pos: None,
        };
        // One source still queued. Chunk 0 ends at the file's last frame and
        // can go. Chunk 1 ends past the file, so the outro stays in RAM.
        prog.release_played(1);
        assert_eq!(prog.dropped, 1);
        assert_eq!(prog.chunks.len(), 3);
        assert_eq!(prog.chunks[0].pcm[0], 2);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn snapshot_tail_uses_the_song_clock_after_a_seek() {
        let rate = 1_000u32;
        let chunk = |n: i16| {
            std::sync::Arc::new(Decoded {
                pcm: vec![n; 8_000],
                rate,
                channels: 1,
                duration_ms: 8_000,
            })
        };
        // Seek landed at 180s. Frame counters restarted; `cum_ms` did not.
        // The retained tail is the second and third chunks.
        let prog = ProgState {
            id: "t".into(),
            gen: 1,
            chunks: vec![chunk(2), chunk(3)],
            dropped: 1,
            energies: vec![0.0; 3],
            cum_ms: vec![188_000, 196_000, 204_000],
            cum_frames: vec![8_000, 16_000, 24_000],
            part: None,
            drop_played: false,
            gap: None,
            base: 1,
            appended: 2,
            total_ms: 222_000,
            done: false,
            origin_ms: 180_000,
            seek_pos: None,
        };
        let (_id, _rate, _ch, origin_ms, pcm) = snapshot_tail(&prog).expect("tail");
        assert_eq!(origin_ms, 188_000, "file-local frames would label this 8s");
        assert_eq!(pcm.len(), 16_000);
    }

    #[test]
    fn file_pcm_refills_without_keeping_the_song() {
        let id = format!("test-window-{}", std::process::id());
        // 5s mono @ 8 kHz. One window is 2s, so playback has to refill.
        let frames = 8_000 * 5;
        let src: Vec<f32> = (0..frames).map(|i| (i % 1000) as f32 / 32768.0).collect();
        let mut w = crate::pcm_cache::PartWriter::create(&id, 1, 8_000, 1).unwrap();
        w.append(&src).unwrap();
        w.finish().unwrap();
        let path = crate::pcm_cache::final_path(&id);
        let mut played = FilePcm::open(&path, 8_000, 1, 0, frames as u64).unwrap();
        // The first window is primed synchronously; the rest is prefetched.
        assert!(!played.buf.is_empty());
        assert!(played.buf.len() <= 8_000 * WINDOW_SECS as usize);
        played.wait_prefetch();
        let got: Vec<f32> = played.collect();
        assert_eq!(got.len(), frames);
        assert!((got[0] - src[0]).abs() < 1e-6);
        assert!((got[frames - 1] - src[frames - 1]).abs() < 1.0 / 32768.0);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn file_pcm_seek_restarts_the_reader_at_the_offset() {
        use rodio::Source;
        let id = format!("test-seek-window-{}", std::process::id());
        // 3s mono @ 8 kHz; seeking to 1s must leave exactly the tail.
        let rate = 8_000u64;
        let frames = rate * 3;
        let src: Vec<f32> = (0..frames).map(|i| (i % 1000) as f32 / 32768.0).collect();
        let mut w = crate::pcm_cache::PartWriter::create(&id, 1, rate as u32, 1).unwrap();
        w.append(&src).unwrap();
        w.finish().unwrap();
        let path = crate::pcm_cache::final_path(&id);
        let mut played = FilePcm::open(&path, rate as u32, 1, 0, frames).unwrap();
        played.try_seek(Duration::from_secs(1)).unwrap();
        played.wait_prefetch();
        let got: Vec<f32> = played.collect();
        assert_eq!(got.len(), (frames - rate) as usize);
        assert!((got[0] - src[rate as usize]).abs() < 1e-6);
        assert!((got[got.len() - 1] - src[frames as usize - 1]).abs() < 1.0 / 32768.0);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn rms_measures_loudness() {
        assert_eq!(rms_i16(&[]), 0.0);
        assert_eq!(rms_i16(&[0, 0, 0]), 0.0);
        // Full-scale square wave ≈ 1.0.
        let full = vec![32767i16; 1000];
        assert!((rms_i16(&full) - 1.0).abs() < 0.01);
        // Half amplitude ≈ 0.5; quiet ≈ small.
        let half = vec![16384i16; 1000];
        assert!((rms_i16(&half) - 0.5).abs() < 0.01);
        // Windowed energy follows the loud part, clamped to the buffer.
        let mut pcm = vec![0i16; 44100 * 2 * 2];
        for v in pcm.iter_mut().skip(44100 * 2).take(44100) {
            *v = 16384;
        }
        let decoded = Decoded {
            pcm,
            rate: 44100,
            channels: 2,
            duration_ms: 2000,
        };
        assert!(window_energy(&decoded, 1500) > 0.2);
        assert_eq!(window_energy(&decoded, 100), 0.0);
        // A short window hears the burst. The whole buffer does not.
        let rate = 8_000u32;
        let mut live = vec![0i16; rate as usize * 2];
        let burst = rate as usize / 2;
        for s in &mut live[burst..burst + rate as usize / 10] {
            *s = 32767;
        }
        let quiet = rms_at(&live, 1, rate, 100);
        let loud = rms_at(&live, 1, rate, 550);
        assert!(quiet < 0.05, "quiet moment {quiet}");
        assert!(loud > 0.5, "drop {loud}");
        assert!(
            rms_i16(&live) < loud * 0.5,
            "the whole buffer must not stand in for the drop"
        );
        assert_eq!(
            window_energy(
                &Decoded {
                    pcm: vec![],
                    rate: 44100,
                    channels: 2,
                    duration_ms: 0
                },
                5000
            ),
            0.0
        );
    }

    #[test]
    fn single_seek_keeps_absolute_position() {
        // From the start, the raw clock is the song position.
        assert_eq!(single_position(0, 40_000, 180_000, true), 40_000);
        // Seek rebuilds the source at 40s, so get_pos restarts at 0.
        // Until the mixer settles, keep the landing spot (a leftover
        // reading from the old window must not be added on).
        assert_eq!(single_position(40_000, 12_000, 180_000, false), 40_000);
        // A few seconds into the suffix is 40s plus the raw clock.
        // Reporting the raw clock alone is the "stuck near 4s while the
        // audio is still where I was" bug.
        assert_eq!(single_position(40_000, 4_000, 180_000, true), 44_000);
        assert_eq!(single_position(40_000, 200_000, 180_000, true), 180_000);
        assert_eq!(single_position(5_000, 1_000, 0, true), 6_000);
    }

    #[test]
    fn status_empty_by_default() {
        let s = NativeStatus::default();
        assert!(!s.playing);
        assert_eq!(s.position_ms, 0);
    }

    #[test]
    fn decode_rejects_garbage() {
        assert!(decode_mem(b"not audio at all").is_err());
    }

    #[test]
    fn shared_pcm_streams_suffix_without_copy() {
        use rodio::Source;
        let decoded = std::sync::Arc::new(Decoded {
            // 1s stereo @48kHz: frame f holds s16 value f in both channels.
            pcm: (0..48_000).flat_map(|f| [f as i16, f as i16]).collect(),
            rate: 48_000,
            channels: 2,
            duration_ms: 1000,
        });
        // Skip 250ms -> starts at frame 12000.
        let mut src = SharedPcm::suffix(decoded.clone(), 250);
        assert_eq!(src.channels().get(), 2);
        assert_eq!(src.sample_rate().get(), 48_000);
        assert_eq!(src.total_duration(), Some(Duration::from_millis(750)));
        let s = |v: i16| v as f32 / 32768.0;
        let first: Vec<f32> = src.by_ref().take(4).collect();
        assert_eq!(first, vec![s(12000), s(12000), s(12001), s(12001)]);
        // Seek back to 0ms of the window, then past the end (saturates).
        src.try_seek(Duration::from_millis(0)).unwrap();
        let back: Vec<f32> = src.by_ref().take(2).collect();
        assert_eq!(back, vec![s(12000), s(12000)]);
        src.try_seek(Duration::from_secs(3600)).unwrap();
        assert!(src.next().is_none());
        // The source shares the buffer: no sample copy was made.
        assert_eq!(std::sync::Arc::strong_count(&decoded), 2); // local + source
    }

    /// Minimal stereo s16le WAV: 8 frames at 48kHz, sample value = index*1000.
    fn tiny_wav() -> Vec<u8> {
        wav_bytes(8)
    }

    /// Longer stereo s16le WAV (4800 frames — the demuxer splits these into
    /// multiple packets, which is what exercises the skip logic).
    fn multi_wav() -> Vec<u8> {
        wav_bytes(4800)
    }

    fn wav_bytes(frames: usize) -> Vec<u8> {
        let samples: Vec<i16> = (0..frames as i16 * 2)
            .map(|i| ((i as i32 * 7) % 30000) as i16)
            .collect();
        let data_len = samples.len() * 2;
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
        v.extend_from_slice(b"WAVEfmt ");
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes()); // PCM
        v.extend_from_slice(&2u16.to_le_bytes()); // stereo
        v.extend_from_slice(&48_000u32.to_le_bytes());
        v.extend_from_slice(&(48_000u32 * 2 * 2).to_le_bytes()); // byte rate
        v.extend_from_slice(&4u16.to_le_bytes()); // block align
        v.extend_from_slice(&16u16.to_le_bytes()); // bits
        v.extend_from_slice(b"data");
        v.extend_from_slice(&(data_len as u32).to_le_bytes());
        for s in samples {
            v.extend_from_slice(&s.to_le_bytes());
        }
        v
    }

    #[test]
    fn probe_duration_reads_container_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("probe.wav");
        std::fs::write(&path, multi_wav()).unwrap();
        // 4800 frames at 48 kHz = 100 ms.
        assert_eq!(probe_duration_ms(&path), 100);
        let decoder = FileDecoder::open(&path).unwrap();
        assert_eq!(decoder.duration_ms(), 100);
    }

    #[test]
    fn prefix_decoder_rejects_garbage() {
        assert!(PrefixDecoder::new(b"not audio at all").is_err());
    }

    #[test]
    fn prefix_decoder_feeds_each_packet_once() {
        let wav = tiny_wav();
        let mut d = PrefixDecoder::new(&wav).expect("wav probes");
        assert_eq!((d.rate(), d.channels()), (48_000, 2));
        // First call yields the whole content with exact sample values.
        let (fresh, _) = d.decode_new(&wav).expect("decodes");
        assert_eq!(fresh.len(), 16);
        for (i, v) in fresh.iter().enumerate() {
            let want = ((i as i32 * 7) % 30000) as f32 / 32768.0;
            assert!((v - want).abs() < 1e-6, "sample {i}: {v} != {want}");
        }
        // Same prefix again: nothing new (skip logic lands on the tail).
        let (fresh2, dur2) = d.decode_new(&wav).expect("re-probe ok");
        assert!(fresh2.is_empty());
        assert_eq!(dur2, 0);
    }

    #[test]
    fn prefix_decoder_split_feed_matches_oneshot() {
        // Multi-packet content in one call must equal the one-shot decode
        // exactly. (A two-counter skip bug here once dropped every other
        // packet — songs played at 2x speed.)
        let wav = multi_wav();
        let (all, _, _, _) = decode_mem(&wav).expect("one-shot wav decode");
        assert!(all.len() > 1000);
        let mut d = PrefixDecoder::new(&wav).expect("probes");
        let (fresh, _) = d.decode_new(&wav).expect("decodes");
        assert_eq!(fresh.len(), all.len());
        for (i, (a, b)) in fresh.iter().zip(all.iter()).enumerate() {
            assert!((a - b).abs() < 1e-6, "sample {i}: {a} != {b}");
        }
        // Re-probe of the same input yields nothing new.
        let (again, _) = d.decode_new(&wav).expect("re-probe ok");
        assert!(again.is_empty());
    }

    #[test]
    fn decode_each_matches_decode_mem() {
        let wav = multi_wav();
        let (all, rate, ch, dur) = decode_mem(&wav).expect("one-shot");
        let mut acc = Vec::new();
        let mut calls = 0usize;
        // Streaming callback sees the same samples in order (packets may be
        // grouped differently than the accumulating loop — only the concat
        // must match).
        let (r2, c2, d2) = decode_each(&wav, &mut |buf: &[f32]| {
            calls += 1;
            acc.extend_from_slice(buf);
            Ok(())
        })
        .expect("streaming");
        assert!(calls > 1, "multi-packet input must stream in pieces");
        assert_eq!((r2, c2, d2), (rate, ch, dur));
        assert_eq!(acc, all);
    }

    #[test]
    fn f32_to_s16_clamps_and_rounds() {
        assert_eq!(f32_to_s16(&[0.0, 1.0, -1.0]), vec![0, 32767, -32767]);
        // Decoder overshoots clamp instead of wrapping.
        assert_eq!(f32_to_s16(&[1.5, -2.0]), vec![32767, -32767]);
        // Rounds to nearest, error bounded by half an LSB.
        let v = f32_to_s16(&[0.5]);
        assert_eq!(v, vec![16384]);
        assert!((v[0] as f32 / 32768.0 - 0.5).abs() <= 0.5 / 32768.0);
    }

    #[test]
    fn prefix_decoder_shared_matches_oneshot() {
        let wav = Arc::new(multi_wav());
        let len = wav.len();
        let (all, _, _, _) = decode_mem(&wav).expect("one-shot wav decode");
        let mut d = PrefixDecoder::new_shared(Arc::clone(&wav), len).expect("probes");
        let (fresh, _) = d.decode_new_shared(Arc::clone(&wav), len).expect("decodes");
        assert_eq!(fresh, all);
        assert_eq!(Arc::strong_count(&wav), 1, "decoder drops its Arc handle");
    }

    #[test]
    fn trim_allocator_does_not_panic() {
        // Releases reclaimable heap pages (glibc-Linux) or no-ops elsewhere.
        tune_allocator();
        trim_allocator();
    }
}
