//! Writes the sounds of an instrument you own to WAV files.
//!
//! ```text
//! cargo run -p kontra-host --example dump -- samples <instrument> <out-dir>
//! cargo run -p kontra-host --example dump -- notes <instrument> <out-dir> \
//!     [--notes 60|all|36,48,60-72] [--velocity 100] [--hold 1.5] [--release 1.0] [--rate 48000]
//! ```
//!
//! `samples` decodes every sample the instrument references (NCW, FLAC, a
//! monolith, an encrypted container KONTRA can already open) and writes one
//! WAV per sample, plus `samples.json`. `notes` plays the instrument and
//! writes one float stereo WAV per MIDI note, plus `notes.json`.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use kontra_host::dump::{
    DumpError, RenderOptions, dump_samples, parse_note_list, playable_keys, render_notes,
};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{err}");
            ExitCode::from(1)
        }
    }
}

fn run() -> Result<(), DumpError> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("samples") => samples(args),
        Some("notes") => notes(args),
        _ => Err(DumpError::Usage),
    }
}

fn samples(mut args: impl Iterator<Item = String>) -> Result<(), DumpError> {
    let instrument = args.next().ok_or(DumpError::Usage)?;
    let out = args.next().ok_or(DumpError::Usage)?;
    if args.next().is_some() {
        return Err(DumpError::Usage);
    }
    let report = dump_samples(
        PathBuf::from(&instrument).as_path(),
        PathBuf::from(&out).as_path(),
    )?;
    println!(
        "wrote {} samples to {} ({})",
        report.written.len(),
        out,
        PathBuf::from(&out).join("samples.json").display()
    );
    for skip in &report.skipped {
        eprintln!("skip {}: {}", skip.name, skip.error);
    }
    if !report.skipped.is_empty() {
        return Err(DumpError::Incomplete {
            skipped: report.skipped.len(),
            total: report.written.len() + report.skipped.len(),
            dir: PathBuf::from(out),
        });
    }
    Ok(())
}

fn notes(args: impl Iterator<Item = String>) -> Result<(), DumpError> {
    let mut args = args.peekable();
    let instrument = args.next().ok_or(DumpError::Usage)?;
    let out = args.next().ok_or(DumpError::Usage)?;
    let mut spec = "60".to_owned();
    let mut velocity = 100u8;
    let mut hold = 1.5f32;
    let mut release = 1.0f32;
    let mut rate = 48_000u32;
    while let Some(flag) = args.next() {
        let value = args.next().ok_or(DumpError::Usage)?;
        match flag.as_str() {
            "--notes" => spec = value,
            "--velocity" => {
                velocity = value.parse().map_err(|_| DumpError::Velocity)?;
            }
            "--hold" => hold = seconds(&value)?,
            "--release" => release = seconds(&value)?,
            "--rate" => {
                rate = value.parse().map_err(|_| DumpError::Rate)?;
            }
            _ => return Err(DumpError::Usage),
        }
    }
    let instrument = PathBuf::from(instrument);
    let notes = if spec == "all" {
        let ir = kontra_host::instrument::read(&instrument)?;
        let keys = playable_keys(&ir);
        if keys.is_empty() {
            return Err(DumpError::Notes(
                "this instrument has no playable keys".into(),
            ));
        }
        keys
    } else {
        parse_note_list(&spec)?
    };
    let report = render_notes(
        &instrument,
        PathBuf::from(&out).as_path(),
        &notes,
        &RenderOptions {
            sample_rate: rate,
            velocity,
            hold: Duration::from_secs_f32(hold),
            release: Duration::from_secs_f32(release),
        },
    )?;
    println!("wrote {} notes to {out}", report.notes.len());
    for note in &report.notes {
        println!(
            "  note {key}: peak {peak:.3} settled {settled} {}",
            key = note.key,
            peak = note.peak,
            settled = note.settled,
            note.path.display()
        );
    }
    Ok(())
}

fn seconds(text: &str) -> Result<f32, DumpError> {
    let seconds: f32 = text.parse().map_err(|_| DumpError::Length)?;
    if !seconds.is_finite() || !(0.0..=600.0).contains(&seconds) {
        return Err(DumpError::Length);
    }
    Ok(seconds)
}
