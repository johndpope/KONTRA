//! Dump the sounds of an instrument the caller owns.
//!
//! [`dump_samples`] writes each sample the instrument references as a WAV,
//! through the same reader the engine uses. [`render_notes`] plays MIDI notes
//! through the engine and writes one stereo WAV per note. A library that
//! KONTRA can already open (Kontakt, UVI, SFZ, SF2, and the other registered
//! formats) is read the same way the plugin reads it.

// `thiserror::Error` names `std::error::Error`. The host forbids that type in
// APIs; this module's error is still the typed [`DumpError`].
#![allow(clippy::disallowed_types)]

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use kontra_engine::{Engine, Event, HostNote, HostPattern, Plan, Prepared, SampleTime, Timed};
use kontra_stream::{Encoding, Files, SampleReader, Store, StoreConfig, StreamClient};
use serde::Serialize;

const BLOCK: usize = 512;
const CHUNK_FRAMES: u64 = 8_192;
const MAX_SECONDS: f64 = 600.0;

/// How [`render_notes`] plays each note.
#[derive(Clone, Debug)]
pub struct RenderOptions {
    pub sample_rate: u32,
    /// MIDI velocity, 1..=127.
    pub velocity: u8,
    /// Time the note is held.
    pub hold: Duration,
    /// Time rendered after the note-off, so the release is in the file.
    pub release: Duration,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            velocity: 100,
            hold: Duration::from_millis(1_500),
            release: Duration::from_millis(1_000),
        }
    }
}

/// One sample written by [`dump_samples`].
#[derive(Clone, Debug, Serialize)]
pub struct DumpedSample {
    pub index: usize,
    pub name: String,
    pub path: PathBuf,
    pub frames: u64,
    pub rate: u32,
    pub channels: u8,
    pub encoding: &'static str,
}

/// A sample [`dump_samples`] could not read. The others are still written.
#[derive(Clone, Debug, Serialize)]
pub struct SkippedSample {
    pub index: usize,
    pub name: String,
    pub error: String,
}

/// What [`dump_samples`] wrote, and the `samples.json` next to the WAV files.
#[derive(Clone, Debug, Serialize)]
pub struct SampleDump {
    pub instrument: PathBuf,
    pub out_dir: PathBuf,
    pub written: Vec<DumpedSample>,
    pub skipped: Vec<SkippedSample>,
}

/// One note written by [`render_notes`].
#[derive(Clone, Debug, Serialize)]
pub struct RenderedNote {
    pub key: u8,
    pub path: PathBuf,
    pub frames: u64,
    pub peak: f32,
    /// False when a sample page was still unread after the offline wait.
    pub settled: bool,
}

/// What [`render_notes`] wrote, and the `notes.json` next to the WAV files.
#[derive(Clone, Debug, Serialize)]
pub struct NoteDump {
    pub instrument: PathBuf,
    pub out_dir: PathBuf,
    pub notes: Vec<RenderedNote>,
}

/// A dump could not be finished.
#[derive(Debug, thiserror::Error)]
pub enum DumpError {
    /// The instrument could not be read.
    #[error(transparent)]
    Load(#[from] crate::Error),
    /// A directory or WAV file could not be written.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// Velocity was outside 1..=127.
    #[error("velocity must be 1..=127")]
    Velocity,
    /// Sample rate was outside 8 kHz..=192 kHz.
    #[error("sample rate must be 8000..=192000")]
    Rate,
    /// Hold or release was missing, negative, or longer than ten minutes.
    #[error("hold and release must be from 0 to 600 seconds, and their sum must be greater than 0")]
    Length,
    /// The audio would not fit in a classic WAV file.
    #[error("the WAV is longer than the format allows")]
    TooLong,
    /// `text` was not a note list.
    #[error("{0}")]
    Notes(String),
    /// The command line was not `samples` or `notes`.
    #[error(
        "dump samples <instrument> <out-dir>\n\
         dump notes <instrument> <out-dir> [--notes 60|all|36,48,60-72] [--velocity 100] [--hold 1.5] [--release 1.0] [--rate 48000]"
    )]
    Usage,
    /// Some samples were written and some could not be read.
    #[error("{skipped} of {total} samples failed; the rest are in {dir}")]
    Incomplete {
        /// Samples that failed.
        skipped: usize,
        /// Samples the instrument named.
        total: usize,
        /// Directory that holds the WAV files and `samples.json`.
        dir: PathBuf,
    },
}

/// MIDI notes named by `text`: `60`, `36,48,60`, or `36-40,60`.
///
/// # Errors
/// [`DumpError::Notes`] when a token is empty, reversed, or not a MIDI note.
pub fn parse_note_list(text: &str) -> Result<Vec<u8>, DumpError> {
    let mut notes = Vec::new();
    for part in text.split([',', ' ']) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((start, end)) = part.split_once('-') {
            let lo = midi_note(start)?;
            let hi = midi_note(end)?;
            if hi < lo {
                return Err(DumpError::Notes(format!("{part} is reversed")));
            }
            let mut note = lo;
            loop {
                notes.push(note);
                if note == hi {
                    break;
                }
                note = note.saturating_add(1);
            }
        } else {
            notes.push(midi_note(part)?);
        }
    }
    if notes.is_empty() {
        return Err(DumpError::Notes(
            "name at least one note, for example 60 or 36-40".into(),
        ));
    }
    Ok(unique_notes(&notes))
}

/// Keys a zone of `instrument` covers, low to high.
#[must_use]
pub fn playable_keys(instrument: &kontra_engine::ir::Instrument) -> Vec<u8> {
    let mut on = [false; 128];
    for group in &instrument.groups {
        for zone in &group.zones {
            let start = *zone.keys.start();
            let end = *zone.keys.end();
            if start > end {
                continue;
            }
            let mut key = start;
            loop {
                if let Some(slot) = on.get_mut(usize::from(key)) {
                    *slot = true;
                }
                if key == end {
                    break;
                }
                key = key.saturating_add(1);
            }
        }
    }
    let mut keys = Vec::new();
    for (index, set) in on.iter().copied().enumerate() {
        if set && let Ok(key) = u8::try_from(index) {
            keys.push(key);
        }
    }
    keys
}

/// Writes each sample of `instrument` into `out_dir` as a WAV, plus `samples.json`.
///
/// A sample that cannot be opened is listed in [`SampleDump::skipped`]. The
/// others are still written. The WAV keeps the reader's channel count, rate,
/// and encoding (`i16`, `i24`, or `f32`).
///
/// # Errors
/// When the instrument cannot be read, or the directory or manifest cannot
/// be written.
pub fn dump_samples(instrument: &Path, out_dir: &Path) -> Result<SampleDump, DumpError> {
    let loaded = crate::instrument::read(instrument)?;
    std::fs::create_dir_all(out_dir)?;
    let files = Files::new(loaded.samples.iter().map(|sample| sample.file.as_path()));
    let mut written = Vec::new();
    let mut skipped = Vec::new();
    for (index, sample) in loaded.samples.iter().enumerate() {
        let name = wav_name(index, &sample.name);
        let path = out_dir.join(&name);
        match write_sample(&files, index, sample, &path) {
            Ok(dumped) => written.push(dumped),
            Err(error) => skipped.push(SkippedSample {
                index,
                name: sample.name.clone(),
                error,
            }),
        }
    }
    let report = SampleDump {
        instrument: instrument.to_path_buf(),
        out_dir: out_dir.to_path_buf(),
        written,
        skipped,
    };
    write_json(&out_dir.join("samples.json"), &report)?;
    Ok(report)
}

/// Renders `notes` through `instrument` into `out_dir`, one float stereo WAV each,
/// plus `notes.json`.
///
/// Each file is the note held for [`RenderOptions::hold`], then the release.
/// The same engine plan is loaded once. Each note starts from a fresh engine
/// so the previous release is not in the next file.
///
/// # Errors
/// When the instrument cannot be read, the options are out of range, no note
/// was named, or a WAV cannot be written.
pub fn render_notes(
    instrument: &Path,
    out_dir: &Path,
    notes: &[u8],
    options: &RenderOptions,
) -> Result<NoteDump, DumpError> {
    check_options(options)?;
    let notes = unique_notes(notes);
    if notes.is_empty() {
        return Err(DumpError::Notes(
            "name at least one note, for example 60 or 36-40".into(),
        ));
    }
    let ir = crate::instrument::read(instrument)?;
    std::fs::create_dir_all(out_dir)?;
    let mut store = Store::new(StoreConfig::DEFAULT)?;
    let loaded = crate::instrument::build(ir, options.sample_rate, &mut store);
    let plan = Arc::new(loaded.plan);
    let mut rendered = Vec::with_capacity(notes.len());
    for key in notes {
        let path = out_dir.join(format!("note-{key:03}.wav"));
        rendered.push(render_one(&plan, &store.client(), options, key, &path)?);
    }
    let report = NoteDump {
        instrument: instrument.to_path_buf(),
        out_dir: out_dir.to_path_buf(),
        notes: rendered,
    };
    write_json(&out_dir.join("notes.json"), &report)?;
    Ok(report)
}

fn midi_note(text: &str) -> Result<u8, DumpError> {
    text.trim()
        .parse()
        .map_err(|_| DumpError::Notes(format!("{text} is not a MIDI note 0..=127")))
}

fn unique_notes(notes: &[u8]) -> Vec<u8> {
    let mut seen = [false; 128];
    let mut out = Vec::new();
    for &key in notes {
        if let Some(slot) = seen.get_mut(usize::from(key)) {
            if *slot {
                continue;
            }
            *slot = true;
            out.push(key);
        }
    }
    out
}

fn check_options(options: &RenderOptions) -> Result<(), DumpError> {
    if !(1..=127).contains(&options.velocity) {
        return Err(DumpError::Velocity);
    }
    if !(8_000..=192_000).contains(&options.sample_rate) {
        return Err(DumpError::Rate);
    }
    let hold = options.hold.as_secs_f64();
    let release = options.release.as_secs_f64();
    let in_range = |seconds: f64| seconds.is_finite() && (0.0..=MAX_SECONDS).contains(&seconds);
    if !in_range(hold) || !in_range(release) || (hold == 0.0 && release == 0.0) {
        return Err(DumpError::Length);
    }
    Ok(())
}

fn wav_name(index: usize, name: &str) -> String {
    let mut stem = String::new();
    for c in name.chars() {
        if stem.len() >= 80 {
            break;
        }
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
            stem.push(c);
        } else if !stem.ends_with('_') {
            stem.push('_');
        }
    }
    let stem = stem.trim_matches(|c| c == '_' || c == '.');
    if stem.is_empty() {
        format!("{index:04}.wav")
    } else {
        format!("{index:04}-{stem}.wav")
    }
}

fn write_sample(
    files: &Files,
    index: usize,
    sample: &kontra_engine::ir::Sample,
    path: &Path,
) -> Result<DumpedSample, String> {
    let reader = SampleReader::open_shared(files, sample).map_err(|err| err.to_string())?;
    let fmt = reader.fmt();
    let channels = u16::from(fmt.channels);
    let width = u16::try_from(fmt.encoding.bytes()).unwrap_or(0);
    if reader.rate() == 0 || channels == 0 || width == 0 {
        return Err("sample has no rate or channels".into());
    }
    let block_align = channels
        .checked_mul(width)
        .ok_or("sample frame is too wide")?;
    let frames = reader.frames();
    let data_len = packed_len(frames, u64::from(block_align))?;
    let mut file = BufWriter::new(File::create(path).map_err(|err| err.to_string())?);
    write_header(
        &mut file,
        wav_format(fmt.encoding),
        channels,
        reader.rate(),
        width.saturating_mul(8),
        data_len,
    )
    .map_err(|err| err.to_string())?;
    copy_packed(&reader, frames, u64::from(block_align), &mut file)?;
    file.flush().map_err(|err| err.to_string())?;
    Ok(DumpedSample {
        index,
        name: sample.name.clone(),
        path: path.to_path_buf(),
        frames,
        rate: reader.rate(),
        channels: fmt.channels,
        encoding: encoding_name(fmt.encoding),
    })
}

fn packed_len(frames: u64, block_align: u64) -> Result<u32, String> {
    let bytes = frames
        .checked_mul(block_align)
        .ok_or("the WAV is longer than the format allows")?;
    u32::try_from(bytes).map_err(|_| "the WAV is longer than the format allows".into())
}

fn copy_packed(
    reader: &SampleReader,
    frames: u64,
    block_align: u64,
    file: &mut BufWriter<File>,
) -> Result<(), String> {
    let mut left = frames;
    let mut at = 0u64;
    while left > 0 {
        let count = left.min(CHUNK_FRAMES);
        let bytes = count
            .checked_mul(block_align)
            .ok_or("the WAV is longer than the format allows")?;
        let bytes =
            usize::try_from(bytes).map_err(|_| "the WAV is longer than the format allows")?;
        let mut packed = vec![0u8; bytes];
        reader
            .read_packed(at, &mut packed)
            .map_err(|err| err.to_string())?;
        file.write_all(&packed).map_err(|err| err.to_string())?;
        at += count;
        left -= count;
    }
    Ok(())
}

fn wav_format(encoding: Encoding) -> u16 {
    match encoding {
        Encoding::I16 | Encoding::I24 => 1,
        Encoding::F32 => 3,
    }
}

fn encoding_name(encoding: Encoding) -> &'static str {
    match encoding {
        Encoding::I16 => "i16",
        Encoding::I24 => "i24",
        Encoding::F32 => "f32",
    }
}

fn write_header(
    file: &mut BufWriter<File>,
    format: u16,
    channels: u16,
    rate: u32,
    bits: u16,
    data_len: u32,
) -> Result<(), DumpError> {
    let width = bits / 8;
    let block_align = channels.checked_mul(width).ok_or(DumpError::TooLong)?;
    let byte_rate = rate
        .checked_mul(u32::from(block_align))
        .ok_or(DumpError::TooLong)?;
    let riff = data_len.checked_add(36).ok_or(DumpError::TooLong)?;
    let mut header = Vec::with_capacity(44);
    header.extend_from_slice(b"RIFF");
    header.extend_from_slice(&riff.to_le_bytes());
    header.extend_from_slice(b"WAVE");
    header.extend_from_slice(b"fmt ");
    header.extend_from_slice(&16u32.to_le_bytes());
    header.extend_from_slice(&format.to_le_bytes());
    header.extend_from_slice(&channels.to_le_bytes());
    header.extend_from_slice(&rate.to_le_bytes());
    header.extend_from_slice(&byte_rate.to_le_bytes());
    header.extend_from_slice(&block_align.to_le_bytes());
    header.extend_from_slice(&bits.to_le_bytes());
    header.extend_from_slice(b"data");
    header.extend_from_slice(&data_len.to_le_bytes());
    file.write_all(&header)?;
    Ok(())
}

fn render_one(
    plan: &Arc<Plan>,
    client: &StreamClient,
    options: &RenderOptions,
    key: u8,
    path: &Path,
) -> Result<RenderedNote, DumpError> {
    let rate = options.sample_rate;
    let hold = seconds_to_frames(rate, options.hold)?;
    let release = seconds_to_frames(rate, options.release)?;
    let total = hold.checked_add(release).ok_or(DumpError::TooLong)?;
    if total == 0 {
        return Err(DumpError::Length);
    }
    let total_u32 = u32::try_from(total).map_err(|_| DumpError::TooLong)?;
    let data_len = total_u32.checked_mul(8).ok_or(DumpError::TooLong)?;
    let mut file = BufWriter::new(File::create(path)?);
    write_header(&mut file, 3, 2, rate, 32, data_len)?;

    let mut engine = Engine::new(Arc::clone(plan), client.clone(), rate);
    if let Some(tables) = kontra_prepare::tables(engine.plan(), client) {
        let mut tables = Arc::new(tables);
        engine.swap_plan(&mut tables, &[]);
    }
    warmup(&mut engine, client, rate);
    let (peak, settled) = render_note(
        &mut engine,
        client,
        rate,
        &mut NotePlay {
            key,
            velocity: f64::from(options.velocity) / 127.0,
            hold,
            total,
            file: &mut file,
        },
    )?;
    file.flush()?;
    Ok(RenderedNote {
        key,
        path: path.to_path_buf(),
        frames: total,
        peak,
        settled,
    })
}

fn seconds_to_frames(rate: u32, span: Duration) -> Result<u64, DumpError> {
    let frames = span.as_secs_f64() * f64::from(rate);
    if !frames.is_finite() || !(0.0..=f64::from(u32::MAX)).contains(&frames) {
        return Err(DumpError::TooLong);
    }
    Ok(frames.round() as u64)
}

fn warmup(engine: &mut Engine, client: &StreamClient, rate: u32) {
    let mut silent = [[0.0f32; 2]; BLOCK];
    let mut done = 0usize;
    let target = usize::try_from(rate / 4).unwrap_or(0);
    while done < target {
        let count = BLOCK.min(target - done);
        if let Some(chunk) = silent.get_mut(..count) {
            engine.process(chunk, &[]);
            apply_script_edits(engine, client, rate);
            let _ = client.settle(Duration::from_secs(5));
        }
        done += count;
    }
}

struct NotePlay<'a> {
    key: u8,
    velocity: f64,
    hold: u64,
    total: u64,
    file: &'a mut BufWriter<File>,
}

fn render_note(
    engine: &mut Engine,
    client: &StreamClient,
    rate: u32,
    play: &mut NotePlay<'_>,
) -> Result<(f32, bool), DumpError> {
    let host = HostNote {
        port: 0,
        channel: 0,
        key: play.key,
        id: -1,
        clap: true,
    };
    let off = HostPattern {
        port: 0,
        channel: 0,
        key: i32::from(play.key),
        id: -1,
        clap: true,
    };
    let mut buffer = [[0.0f32; 2]; BLOCK];
    let mut written = 0u64;
    let mut peak = 0.0f32;
    let mut settled = true;
    let mut note_off = false;
    while written < play.total {
        let count = BLOCK.min(usize::try_from(play.total - written).unwrap_or(BLOCK));
        let mut events = Vec::new();
        if written == 0 {
            events.push(Timed {
                at: SampleTime(0),
                body: Event::NoteOn {
                    note: host,
                    velocity: play.velocity,
                    tune: 0.0,
                },
            });
        }
        if !note_off && written < play.hold {
            let at = play.hold - written;
            if at < u64::try_from(count).unwrap_or(0) {
                events.push(Timed {
                    at: SampleTime(at),
                    body: Event::NoteOff(off),
                });
                note_off = true;
            }
        } else if !note_off {
            events.push(Timed {
                at: SampleTime(0),
                body: Event::NoteOff(off),
            });
            note_off = true;
        }
        let Some(chunk) = buffer.get_mut(..count) else {
            return Err(DumpError::Length);
        };
        for frame in chunk.iter_mut() {
            *frame = [0.0, 0.0];
        }
        engine.process(chunk, &events);
        apply_script_edits(engine, client, rate);
        settled &= client.settle(Duration::from_secs(5));
        for frame in chunk {
            let [left, right] = *frame;
            peak = peak.max(left.abs()).max(right.abs());
            play.file.write_all(&left.to_le_bytes())?;
            play.file.write_all(&right.to_le_bytes())?;
        }
        written += u64::try_from(count).unwrap_or(0);
    }
    Ok((peak, settled))
}

fn apply_script_edits(engine: &mut Engine, client: &StreamClient, rate: u32) {
    let mut asked = Vec::new();
    engine.drain_requests(|request| asked.push(request));
    for request in asked {
        let plan = Arc::clone(engine.plan());
        engine.install(Prepared::new(request, Some(plan.as_ref()), rate));
    }
    let mut edits = Vec::new();
    engine.drain_zone_edits(|edit| {
        edits.push(edit);
        true
    });
    if edits.is_empty() {
        return;
    }
    let mut plan = Arc::clone(engine.plan());
    let mut done = Vec::with_capacity(edits.len());
    for edit in edits {
        let took = edit.apply(Arc::make_mut(&mut plan));
        done.push((edit, took));
    }
    let plan = kontra_prepare::tables(&plan, client).unwrap_or_else(|| Plan::clone(&plan));
    let mut plan = Arc::new(plan);
    engine.swap_plan(&mut plan, &done);
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<(), DumpError> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err.to_string()))?;
    std::fs::write(path, bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic
    )]

    use std::path::PathBuf;
    use std::time::Duration;

    use super::{RenderOptions, dump_samples, parse_note_list, playable_keys, render_notes};

    #[test]
    fn note_lists_expand_ranges_and_drop_duplicates() {
        assert_eq!(parse_note_list("60").unwrap(), vec![60]);
        assert_eq!(
            parse_note_list("36-38, 60, 37").unwrap(),
            vec![36, 37, 38, 60]
        );
        assert!(parse_note_list("40-36").is_err());
        assert!(parse_note_list(" ").is_err());
    }

    #[test]
    fn an_sfz_sample_dumps_and_a_note_renders() {
        let dir = scratch("dump-wav");
        let pcm: Vec<i16> = (0..2_000)
            .map(|n| {
                let x = (n as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin();
                (x * 16_000.0) as i16
            })
            .collect();
        std::fs::write(dir.join("sine.wav"), wav_i16(&pcm)).unwrap();
        let sfz = dir.join("sine.sfz");
        std::fs::write(&sfz, "<region> sample=sine.wav key=60\n").unwrap();

        let ir = crate::instrument::read(&sfz).unwrap();
        assert_eq!(playable_keys(&ir), vec![60]);

        let out = dir.join("out");
        let dumped = dump_samples(&sfz, &out).unwrap();
        assert!(dumped.skipped.is_empty(), "{:?}", dumped.skipped);
        assert_eq!(dumped.written.len(), 1);
        let sample = &dumped.written[0];
        assert_eq!(sample.rate, 48_000);
        assert_eq!(sample.channels, 1);
        assert_eq!(sample.encoding, "i16");
        assert_eq!(sample.frames, 2_000);
        let bytes = std::fs::read(&sample.path).unwrap();
        assert_eq!(&bytes[44..], pcm_bytes(&pcm));

        let rendered = render_notes(
            &sfz,
            &out,
            &[60],
            &RenderOptions {
                sample_rate: 48_000,
                velocity: 100,
                hold: Duration::from_millis(200),
                release: Duration::from_millis(50),
            },
        )
        .unwrap();
        let note = &rendered.notes[0];
        assert!(note.peak > 0.05, "peak {}", note.peak);
        assert!(note.path.exists());
        assert!(out.join("samples.json").is_file());
        assert!(out.join("notes.json").is_file());
    }

    fn pcm_bytes(pcm: &[i16]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(pcm.len() * 2);
        for sample in pcm {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        bytes
    }

    fn wav_i16(pcm: &[i16]) -> Vec<u8> {
        let data = (pcm.len() * 2) as u32;
        let mut wav = Vec::with_capacity(44 + data as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&96_000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data.to_le_bytes());
        wav.extend(pcm_bytes(pcm));
        wav
    }

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(name: &str) -> Scratch {
        let path = std::env::temp_dir().join(format!(
            "kontra-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Scratch(path)
    }

    impl std::ops::Deref for Scratch {
        type Target = std::path::Path;

        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }
}
