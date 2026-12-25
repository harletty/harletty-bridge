// SPDX-License-Identifier: Apache-2.0
use anyhow::Result;
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use log::Level;

use super::command::{Cli, InfoArgs};
use super::info_report::{Eac3Facts, InfoReport, Signature, Spatial, TrueHdFacts};
use crate::bit_depth::{BitDepth, Meter};
use crate::codec_probe::{Codec, probe_codec};
use crate::input::InputReader;
use crate::settings::Settings;
use crate::signature::{Outcome, State, Tally, Verifier};
use crate::timestamp::time_str;
use truehd::process::{
    MAX_PRESENTATIONS, PresentationMap, PresentationType,
    decode::Decoder,
    extract::{Extractor, Frame},
    parse::Parser,
};
use truehd::structs::access_unit::AccessUnit;
use truehd::structs::channel::{ChannelGroup, ChannelLabel};
use truehd::utils::errors::ExtractError;

pub fn cmd_info(args: &InfoArgs, cli: &Cli, multi: Option<&MultiProgress>) -> Result<()> {
    // Every report reads the input from its first byte. The probe took up
    // to 24,580 bytes of it, possibly all of it (a catalogue probe pipes in a few
    // hundred bytes of TrueHD), and hands it back from there on the handle
    // it opened: a pipe or a named pipe cannot be opened again.
    let (codec, reader) = probe_codec(InputReader::new(&args.input)?, cli.codec)?;

    if codec == Codec::Dts {
        return super::dts_info::cmd_info_dts(reader, args);
    }

    if codec == Codec::Iamf {
        return super::iamf_info::cmd_info_iamf(reader, args);
    }

    if codec == Codec::Wav {
        return super::pcm_info::cmd_info_pcm(reader, args);
    }

    if args.matrices || args.params || args.filters || args.stats {
        return super::inspect::run(reader, args, cli);
    }

    if codec == Codec::Eac3 {
        return cmd_info_eac3(args, reader);
    }

    log::info!("Analyzing TrueHD stream: {}", args.input.display());

    // No key on this machine: the stream is read as it always was, and the
    // report says the signature was not checked rather than claiming
    // anything about it.
    let verifier = if args.no_signature {
        None
    } else {
        let settings = Settings::load(cli.config.as_deref())?;
        settings
            .evolution_key
            .map(|key| Verifier::new(key, settings.from.as_deref()))
    };

    let analysis_result = analyze_stream(reader, cli, multi, args, verifier)?;

    if args.json {
        return truehd_report(analysis_result.as_ref()).print();
    }

    match analysis_result {
        Some((stream_info, _timestamp, frame_count, total_bytes, signature, _)) => {
            // Final update with total frames and duration
            update_final_stats(&stream_info, frame_count, total_bytes, &signature);
        }
        None => {
            println!("No TrueHD major sync found in the file.");
            println!("This doesn't appear to be a valid TrueHD stream.");
        }
    }

    Ok(())
}

/// The speakers one E-AC-3 or AC-3 frame carries, in the order it codes them.
#[derive(Debug, Clone, PartialEq)]
struct Layout {
    fullband: Vec<eac3::BedChannel>,
    lfe: bool,
}

impl Layout {
    /// A dependent frame names its speakers with `chanmap` when it has one,
    /// and with its own `acmod` otherwise (TS 102 366 clause E.2.8.2).
    fn of(info: &eac3::AccessUnitInfo) -> Option<Self> {
        let fullband = match info.dependent_channel_map {
            Some(chanmap) => eac3::dependent_chanmap_positions(chanmap),
            None => eac3::fullband_channel_order(info.channel_mode)
                .ok()?
                .to_vec(),
        };
        Some(Self {
            fullband,
            lfe: info.lfe_on,
        })
    }
}

/// The channels a decode of the programme writes: the independent frame's,
/// with each speaker of its dependent frame either replacing the one it
/// shares or adding a new one, as the decoder merges them. A Blu-ray 7.1 —
/// a 5.1 AC-3 frame and a dependent carrying Ls, Rs, Lrs and Rrs — is 8.
///
/// With JOC, the dependent feeds the objects, and the count stays the
/// independent frame's. `None` when the independent frame could not be read.
fn programme_channels(core: Option<&Layout>, dependent: Option<&Layout>, joc: bool) -> Option<u32> {
    let core = core?;
    let mut fullband = core.fullband.clone();
    let mut lfe = core.lfe;
    if let (Some(dependent), false) = (dependent, joc) {
        for speaker in &dependent.fullband {
            if !fullband.contains(speaker) {
                fullband.push(*speaker);
            }
        }
        lfe |= dependent.lfe;
    }
    u32::try_from(fullband.len())
        .ok()
        .map(|n| n + u32::from(lfe))
}

fn cmd_info_eac3(args: &InfoArgs, mut reader: InputReader) -> Result<()> {
    log::info!("Analyzing EAC3 stream: {}", args.input.display());

    let mut extractor = eac3::Extractor::default();
    // Spectral Extension shows only in a decoded frame; the text report
    // never paid for that decode and still does not.
    let mut decoder = args.json.then(eac3::PcmDecoder::new);
    let mut joc_seen = false;
    let mut oamd_seen = false;
    let mut spx_seen = false;
    let mut first_info: Option<eac3::AccessUnitInfo> = None;
    // The header of the first independent frame, for the report: a dependent
    // frame describes only the channels it adds to the programme.
    let mut first_header: Option<eac3::FrameInfo> = None;
    // The channels of the first independent frame and of the first dependent
    // one, as the decoder lays them out (see `programme_channels`).
    let mut core_layout: Option<Layout> = None;
    let mut dependent_layout: Option<Layout> = None;
    let mut frames = 0u64;
    // Samples of the independent frames, for the bound; a dependent frame
    // extends the same audio and is not counted twice.
    let mut samples = 0u64;

    reader.process_chunks(64 * 1024, |chunk| {
        extractor.push_bytes(chunk);
        while let Some(frame) = match extractor.next_frame() {
            Ok(f) => f,
            Err(_) => None,
        } {
            frames += 1;
            let header = frame.info();
            let dependent = header.stream_type == eac3::StreamType::Dependent;
            if !dependent {
                samples += u64::from(header.samples);
                if first_header.is_none() {
                    first_header = Some(header);
                }
                // A Blu-ray 7.1 carries its 5.1 as a legacy AC-3 frame, which
                // the E-AC-3 header reader does not describe.
                if core_layout.is_none() && header.bitstream_id <= 10 {
                    core_layout = eac3::inspect_legacy_ac3_access_unit(frame.as_bytes())
                        .ok()
                        .and_then(|info| Layout::of(&info));
                }
            }
            if let Ok(info) = eac3::inspect_access_unit(frame.as_bytes()) {
                if dependent {
                    if dependent_layout.is_none() {
                        dependent_layout = Layout::of(&info);
                    }
                } else if core_layout.is_none() {
                    core_layout = Layout::of(&info);
                }
                for payload in info.payloads() {
                    match payload.parsed {
                        eac3::ParsedEmdfPayloadData::Joc(_) => joc_seen = true,
                        eac3::ParsedEmdfPayloadData::Oamd(_) => oamd_seen = true,
                        _ => {}
                    }
                }
                if first_info.is_none() {
                    first_info = Some(info);
                }
            }
            if let Some(decoder) = decoder.as_mut() {
                if decoder.push_access_unit(frame.as_bytes()).is_ok() && decoder.last_spx_in_use() {
                    spx_seen = true;
                }
            }
            if let (Some(max), Some(header)) = (args.max_seconds, first_header.as_ref()) {
                if header.sample_rate > 0 && samples as f64 / f64::from(header.sample_rate) >= max {
                    return Ok(false);
                }
            }
            if frames > 200 && joc_seen && oamd_seen {
                return Ok(false);
            }
        }
        Ok(true)
    })?;

    if args.json {
        let Some(header) = first_header else {
            return InfoReport::not_found("no independent EAC3 frame found in the input").print();
        };
        let mut report = InfoReport::new();
        report.codec = Some("EAC3");
        report.channels = Some(
            programme_channels(core_layout.as_ref(), dependent_layout.as_ref(), joc_seen)
                .unwrap_or_else(|| u32::from(header.channels())),
        );
        report.sample_rate = Some(header.sample_rate);
        report.spatial = joc_seen.then(|| Spatial {
            label: damf::SourceCodec::Eac3Joc.label().to_string(),
            kind: "joc",
            objects: None,
            fixed: None,
            experimental: false,
            presentation: None,
        });
        report.eac3 = Some(Eac3Facts {
            oamd: oamd_seen,
            joc: joc_seen,
            spx: spx_seen,
            bitstream_id: header.bitstream_id,
        });
        report.frames_seen = frames;
        report.seconds_seen = samples as f64 / f64::from(header.sample_rate.max(1));
        return report.print();
    }

    if let Some(info) = first_info {
        println!("Codec        : EAC3 (Dolby Digital Plus)");
        println!("Bitstream ID : {}", info.bitstream_id);
        println!("Frame type   : {}", info.frame_type);
        println!("Sample rate  : {} Hz", info.sample_rate);
        println!(
            "Channel mode : {} ch + {}",
            info.fullband_channels,
            if info.lfe_on { "LFE" } else { "no LFE" }
        );
        println!("OAMD         : {}", if oamd_seen { "yes" } else { "no" });
        println!("JOC          : {}", if joc_seen { "yes" } else { "no" });
        println!("Frames seen  : {frames}");
    } else {
        println!("No EAC3 syncframe found in the file.");
    }
    Ok(())
}

type AnalysisResultTuple = (
    AnalysisResult,
    Option<truehd::structs::timestamp::Timestamp>,
    usize,
    usize,
    Outcome,
    Option<BitDepth>,
);

/// The TrueHD facts of `analysis`, for `--json`: the bed's channel count is
/// that of the channel-based presentation that ends at the highest substream,
/// the spatial block is present when the major sync flags Atmos.
fn truehd_report(analysis: Option<&AnalysisResultTuple>) -> InfoReport {
    let Some((analysis, _, frame_count, _, signature, bit_depth)) = analysis else {
        return InfoReport::not_found("no TrueHD major sync found in the input");
    };
    let major_sync = analysis
        .access_unit
        .major_sync_info
        .as_ref()
        .expect("an analysis result carries its major sync");
    let map = PresentationMap::for_format_sync(
        major_sync.format_sync,
        major_sync.substream_info,
        major_sync.extended_substream_info,
    );
    let presentations =
        PresentationBuilder::new(major_sync, &analysis.access_unit).build_all_presentations();
    let channel_presentation = (0..3)
        .max_by_key(|&index| map.top_substream(index))
        .unwrap_or(0);
    let seconds = major_sync
        .format_info
        .samples_per_au()
        .map(|samples_per_au| {
            (*frame_count * samples_per_au) as f64
                / f64::from(analysis.stream_info.sampling_frequency.max(1))
        })
        .unwrap_or(0.0);

    let mut report = InfoReport::new();
    report.codec = Some("TrueHD");
    report.channels = presentations
        .get(channel_presentation)
        .and_then(|presentation| presentation.channels)
        .map(u32::from);
    report.sample_rate = Some(analysis.stream_info.sampling_frequency);
    report.spatial = analysis.stream_info.is_atmos.then(|| Spatial {
        label: damf::SourceCodec::TrueHD.label().to_string(),
        kind: "atmos",
        objects: None,
        fixed: None,
        experimental: false,
        presentation: None,
    });
    report.truehd = Some(TrueHdFacts {
        max_presentation: map
            .max_independent_presentation()
            // It names the substream that presentation ends at.
            .and_then(|substream| map.presentation_topped_by(substream))
            .and_then(|presentation| u8::try_from(presentation).ok()),
        atmos: analysis.stream_info.is_atmos,
        substreams: major_sync.substreams as u32,
        bit_depth: bit_depth.clone(),
    });
    report.signature = Some(Signature {
        state: signature.state().as_str(),
        units: signature.tally.units,
        frames: signature.tally.frames,
        checked: signature.tally.checked,
        verified: signature.tally.verified,
        mismatched: signature.tally.mismatched,
        sync_checked: signature.tally.sync_checked,
        sync_verified: signature.tally.sync_verified,
    });
    report.frames_seen = *frame_count as u64;
    report.seconds_seen = seconds;
    report
}

/// Read the stream: every frame without `max_seconds`, otherwise
/// about that much audio past the major sync. With `json` the running report
/// stays off stdout, for a caller that wants the JSON alone.
fn analyze_stream(
    mut input_reader: InputReader,
    cli: &Cli,
    multi: Option<&MultiProgress>,
    args: &InfoArgs,
    verifier: Option<Verifier>,
) -> Result<Option<AnalysisResultTuple>> {
    let mut extractor = Extractor::default();
    let mut parser = Parser::default();

    // Configure fail level based on strict mode
    let fail_level = if cli.strict {
        Level::Warn
    } else {
        Level::Error
    };
    parser.set_fail_level(fail_level);

    let mut context = AnalysisContext {
        quiet: args.json,
        max_seconds: args.max_seconds,
        verifier,
        depth: args.bit_depth.then(|| DepthProbe::new(cli.strict)),
        ..AnalysisContext::default()
    };

    // Create progress bar for frame counting if enabled
    if let Some(multi) = multi {
        let pb = multi.add(ProgressBar::new_spinner());
        pb.set_style(ProgressStyle::with_template("{spinner:.green} {msg}")?);
        pb.enable_steady_tick(std::time::Duration::from_millis(100));
        pb.set_message("Analyzing frames...");
        context.pb = Some(pb);
    }

    input_reader.process_chunks(64 * 1024, |chunk| {
        context.total_bytes += chunk.len();
        extractor.push_bytes(chunk);

        for frame_result in extractor.by_ref() {
            let frame = match frame_result {
                Ok(frame) => frame,
                Err(ExtractError::InsufficientData) => continue,
                Err(e) => {
                    log::error!("Extract error: {e}");
                    if let Some(depth) = context.depth.as_mut() {
                        depth.lost();
                    }
                    continue;
                }
            };

            context.process_frame(&frame, &mut parser, cli)?;
            if context.stop {
                return Ok(false);
            }
        }

        Ok(true)
    })?;

    Ok(context.into_result())
}

#[derive(Default)]
struct AnalysisContext {
    timestamp: Option<truehd::structs::timestamp::Timestamp>,
    analysis_result: Option<AnalysisResult>,
    hires_timing_displayed: bool,
    frame_count: usize,
    info_displayed: bool,
    pb: Option<ProgressBar>,
    total_bytes: usize,
    /// Nothing on stdout while reading.
    quiet: bool,
    /// Stop once this much audio has gone by, counted from the first frame.
    max_seconds: Option<f64>,
    /// Set once the bound is reached.
    stop: bool,
    /// The signature check, when this machine has a key. Its presence is
    /// what makes every access unit parsed rather than only the first few:
    /// the digest is over one unit each, so there is nothing to check in a
    /// unit that was not parsed.
    verifier: Option<Verifier>,
    /// The word length, when it was asked for.
    depth: Option<DepthProbe>,
}

/// Decodes the highest presentation of a stream to measure its word length,
/// the way `decode` does by default. Its parser is its own: it only reads the
/// substreams of that presentation, where the report and the signature check
/// want all of them.
struct DepthProbe {
    parser: Parser,
    decoder: Decoder,
    meter: Meter,
    strict: bool,
    /// Until the first major sync, and after a unit was lost: what follows it
    /// is predicted from samples that are missing, up to the next one.
    waiting_for_sync: bool,
}

impl DepthProbe {
    /// What `decode` takes when it is not told: the highest one there is.
    const PRESENTATION: usize = 3;

    fn new(strict: bool) -> Self {
        let fail_level = if strict { Level::Warn } else { Level::Error };
        let mut parser = Parser::default();
        parser.set_fail_level(fail_level);
        parser.set_tolerant_residuals(!strict);
        // Strict mode parses the presentations below it as well, which is
        // what checks them.
        let mut required = [strict; MAX_PRESENTATIONS];
        required[Self::PRESENTATION] = true;
        parser.set_required_presentations(&required);
        let mut decoder = Decoder::default();
        decoder.set_fail_level(fail_level);
        decoder.set_tolerant_residuals(!strict);
        Self {
            parser,
            decoder,
            meter: Meter::default(),
            strict,
            waiting_for_sync: true,
        }
    }

    fn frame(&mut self, frame: &Frame) -> Result<()> {
        if self.waiting_for_sync && !frame.is_major_sync() {
            return Ok(());
        }
        self.waiting_for_sync = false;
        let decoded = self
            .parser
            .parse(frame)
            .and_then(|unit| self.decoder.decode_presentation(&unit, Self::PRESENTATION));
        match decoded {
            Ok(decoded) => self.meter.unit(&decoded),
            Err(e) if self.strict => return Err(e.into()),
            Err(e) => {
                log::warn!("Access unit left out of the bit depth: {e}");
                self.lost();
            }
        }
        Ok(())
    }

    fn lost(&mut self) {
        self.parser.reset_for_next_major_sync();
        self.decoder.reset_for_next_major_sync();
        self.waiting_for_sync = true;
    }
}

struct AnalysisResult {
    stream_info: StreamInfo,
    access_unit: AccessUnit,
    hires_timing: Option<u32>,
}

impl AnalysisContext {
    fn process_frame(&mut self, frame: &Frame, parser: &mut Parser, cli: &Cli) -> Result<()> {
        if let Some(depth) = self.depth.as_mut() {
            depth.frame(frame)?;
        }
        if self.analysis_result.is_none() || !self.hires_timing_displayed || self.verifier.is_some()
        {
            match parser.parse(frame) {
                Ok(access_unit) => {
                    if let Some(verifier) = self.verifier.as_mut() {
                        verifier.check(&access_unit, frame.as_ref(), frame.index);
                    }

                    if let Some(ts) = &frame.timestamp {
                        if self.timestamp.is_none() {
                            self.timestamp = Some(ts.clone());
                        }
                    }

                    if let Some(major_sync) = &access_unit.major_sync_info {
                        if self.analysis_result.is_none() {
                            let stream_info = StreamInfo::from_major_sync(major_sync)?;
                            self.analysis_result = Some(AnalysisResult {
                                stream_info,
                                access_unit,
                                hires_timing: None,
                            });

                            // Display immediate info now that we have the major sync
                            if !self.info_displayed {
                                if !self.quiet {
                                    self.display_immediate_info();
                                }
                                self.info_displayed = true;
                            }
                        }

                        if !self.hires_timing_displayed {
                            if let Some(timing) = parser.hires_output_timing() {
                                if let Some(result) = &mut self.analysis_result {
                                    result.hires_timing = Some(timing as u32);
                                }

                                // Print trim detection immediately when available
                                // Temporarily pause progress bar for clean output
                                if self.quiet {
                                } else if let Some(ref pb) = self.pb {
                                    pb.suspend(|| {
                                        print!("Trim detection              ");
                                        if timing != 0 {
                                            println!("{timing} samples are trimmed from the beginning of the stream");
                                        } else {
                                            println!("No trimmed samples detected");
                                        }
                                        println!();
                                    });
                                } else {
                                    print!("Trim detection              ");
                                    if timing != 0 {
                                        println!(
                                            "{timing} samples are trimmed from the beginning of the stream"
                                        );
                                    } else {
                                        println!("No trimmed samples detected");
                                    }
                                    println!();
                                }

                                self.hires_timing_displayed = true;
                            }
                        }
                    }
                }
                Err(e) => {
                    if cli.strict {
                        return Err(e);
                    }
                    log::warn!("Parse error at frame {}: {e}", self.frame_count);
                }
            }
        }

        self.frame_count += 1;

        if let (Some(max), Some(result)) = (self.max_seconds, &self.analysis_result) {
            let major_sync = result
                .access_unit
                .major_sync_info
                .as_ref()
                .expect("an analysis result carries its major sync");
            if let Ok(samples_per_au) = major_sync.format_info.samples_per_au() {
                let seconds = (self.frame_count * samples_per_au) as f64
                    / f64::from(result.stream_info.sampling_frequency.max(1));
                if seconds >= max {
                    self.stop = true;
                }
            }
        }

        if self.frame_count.is_multiple_of(100) {
            if let Some(ref pb) = self.pb {
                pb.set_message(format!("Analyzing frames...       {}", self.frame_count));
                pb.tick();
            }
        }

        Ok(())
    }

    fn display_immediate_info(&self) {
        if let Some(ref analysis) = self.analysis_result {
            if let Some(ref pb) = self.pb {
                pb.suspend(|| {
                    println!();
                    println!("TrueHD Stream Information");
                    println!("=========================");
                    println!();

                    if let Some(ts) = &self.timestamp {
                        println!("SMPTE Timestamp             {ts}");
                        println!();
                    }

                    display_stream_info(&analysis.stream_info);
                    display_presentations(&analysis.access_unit);
                });
            } else {
                println!();
                println!("TrueHD Stream Information");
                println!("=========================");
                println!();

                if let Some(ts) = &self.timestamp {
                    println!("SMPTE Timestamp             {ts}");
                    println!();
                }

                display_stream_info(&analysis.stream_info);
                display_presentations(&analysis.access_unit);
            }
        }
    }

    fn into_result(self) -> Option<AnalysisResultTuple> {
        // Finish progress bar
        if let Some(ref pb) = self.pb {
            pb.finish_and_clear();
        }

        let signature = self.verifier.map(Verifier::finish).unwrap_or_default();
        let bit_depth = self.depth.map(|depth| depth.meter.finish());

        self.analysis_result.map(|result| {
            (
                result,
                self.timestamp,
                self.frame_count,
                self.total_bytes,
                signature,
                bit_depth,
            )
        })
    }
}

fn update_final_stats(
    analysis: &AnalysisResult,
    frame_count: usize,
    total_bytes: usize,
    signature: &Outcome,
) {
    println!("Analysis Summary");
    println!("  Frames processed          {frame_count}");

    // Format file size
    let size_mb = total_bytes as f64 / 1_000_000.0;
    println!("  Size                      {size_mb:.2} MB ({total_bytes} bytes)");

    // Calculate and display duration
    if let Ok(samples_per_au) = analysis
        .access_unit
        .major_sync_info
        .as_ref()
        .unwrap()
        .format_info
        .samples_per_au()
    {
        let total_samples = frame_count * samples_per_au;
        let duration_secs = total_samples as f64 / analysis.stream_info.sampling_frequency as f64;
        let duration_str = time_str(duration_secs);
        println!("  Duration                  {duration_str}");

        // Calculate average data rate
        if duration_secs > 0.0 {
            let avg_data_rate_kbps = (total_bytes as f64 * 8.0) / (duration_secs * 1000.0);
            println!("  Average data rate         {avg_data_rate_kbps:.1} kbps");
        }
    }

    print!("  Signature                 ");
    println!("{}", describe(signature));

    println!();
}

/// What the words in major-sync units said, when there were any: counted
/// apart, since on some discs they fail beside units that all verify.
fn sync_note(tally: &Tally) -> String {
    match tally.sync_checked {
        0 => String::new(),
        n if tally.sync_verified == n => format!(", and {n} in major-sync units"),
        n => format!(
            "; {} of {n} in major-sync units are not, which does not decide the verdict",
            n - tally.sync_verified
        ),
    }
}

/// The signature line of the summary: what was asked, and of how much.
fn describe(signature: &Outcome) -> String {
    let tally = &signature.tally;
    let from = signature
        .from
        .as_ref()
        .map(|path| format!(" (key from {})", path.display()))
        .unwrap_or_default();
    match signature.state() {
        State::Unchecked => "not checked: no key configured, see `--config`".to_string(),
        State::Absent => format!(
            "absent: no Evolution frame in {} access unit(s), so there is nothing to sign",
            tally.units
        ),
        State::Unsigned => format!(
            "none: {} Evolution frame(s) carry no protection word{from}",
            tally.frames
        ),
        State::Verified => format!(
            "verified: {} of {} protection word(s) are the key's digest{}{from}",
            tally.verified,
            tally.checked,
            sync_note(tally)
        ),
        State::Mismatch => format!(
            "MISMATCH: {} of {} protection word(s) are not the key's digest{from}",
            tally.mismatched, tally.checked
        ),
    }
}

struct StreamInfo {
    format_sync: String,
    sampling_frequency: u32,
    variable_rate: bool,
    peak_data_rate: u32,
    substreams: usize,
    is_atmos: bool,
}

impl StreamInfo {
    fn from_major_sync(major_sync: &truehd::structs::sync::MajorSyncInfo) -> Result<Self> {
        Ok(Self {
            format_sync: format!("{:08X}", major_sync.format_sync),
            sampling_frequency: major_sync.format_info.sampling_frequency_1()?,
            variable_rate: major_sync.variable_rate,
            peak_data_rate: (major_sync.peak_data_rate as u32
                * major_sync.format_info.sampling_frequency_1()?)
                / 16000,
            substreams: major_sync.substreams,
            is_atmos: major_sync.substream_info >> 7 != 0,
        })
    }
}

fn display_stream_info(info: &StreamInfo) {
    println!("Stream Information");
    println!("  Format Sync               {}", info.format_sync);
    println!("  Sampling rate             {} Hz", info.sampling_frequency);
    println!("  Variable rate             {}", info.variable_rate);
    println!("  Peak data rate            {} kbps", info.peak_data_rate);
    println!("  Number of substreams      {}", info.substreams);
    println!("  Dolby Atmos               {}", info.is_atmos);
    println!();
}

#[derive(Default, Clone)]
struct PresentationInfo {
    index: usize,
    channels: Option<u8>,
    presentation_type: Option<PresentationType>,
    twoch_format: Option<ChannelGroup>,
    sixch_ex: Option<String>,
    assignments: Vec<ChannelLabel>,
    control: Option<bool>,
    dialogue_level: i8,
    mix_level: u8,
    // 16ch
    chan_distribution: Option<bool>,
}

fn display_presentation_info(info: &PresentationInfo) {
    println!("  Presentation {}", info.index);

    if info.presentation_type == Some(PresentationType::Invalid) {
        println!("    Presentation type       {}", PresentationType::Invalid);
        return;
    }

    display_basic_info(info);
    display_format_info(info);
    display_channel_info(info);
    display_audio_control_info(info);
}

fn display_basic_info(info: &PresentationInfo) {
    let entity_type = if info.index == 3 {
        "elements"
    } else {
        "channels"
    };
    let channels = info
        .channels
        .map_or_else(|| "unknown".to_string(), |channels| channels.to_string());
    println!("    Number of {entity_type:10}    {channels}");

    if let Some(presentation_type) = &info.presentation_type {
        println!("    Presentation type       {presentation_type}");
    }
}

fn display_format_info(info: &PresentationInfo) {
    if let Some(format) = &info.twoch_format {
        println!("    Channel format          {format}");
    }

    if let Some(ex) = &info.sixch_ex {
        println!("    Dolby Surround EX       {ex}");
    }
}

fn display_channel_info(info: &PresentationInfo) {
    if !info.assignments.is_empty() {
        let label = if info.index == 3 {
            "Bed configuration "
        } else {
            "Channel assignment"
        };
        let assignments = info
            .assignments
            .iter()
            .map(|c| format!("{c:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        println!("    {label:20}    {assignments}");
    }
}

fn display_audio_control_info(info: &PresentationInfo) {
    if let Some(control) = info.control {
        println!("    DRC on by default       {control}");
    }

    println!(
        "    Dialogue Level          {:>3} dBFS",
        info.dialogue_level
    );
    println!("    Mix Level               {:>3} dB", info.mix_level);

    if let Some(chan_distribution) = &info.chan_distribution {
        println!("    Channel distribution    {chan_distribution}");
    }
}

fn display_presentations(access_unit: &AccessUnit) {
    println!("Presentation Information");
    let major_sync = access_unit.major_sync_info.as_ref().unwrap();

    let presentation_builder = PresentationBuilder::new(major_sync, access_unit);
    let presentations = presentation_builder.build_all_presentations();

    for presentation in presentations {
        display_presentation_info(&presentation);
    }
    println!();
}

struct PresentationBuilder<'a> {
    major_sync: &'a truehd::structs::sync::MajorSyncInfo,
    access_unit: &'a AccessUnit,
    presentation_map: PresentationMap,
}

impl<'a> PresentationBuilder<'a> {
    fn new(
        major_sync: &'a truehd::structs::sync::MajorSyncInfo,
        access_unit: &'a AccessUnit,
    ) -> Self {
        // `with_substream_info` is the derivation of one syntax alone, and applying it
        // to the other invents presentations the stream does not declare.
        let presentation_map = PresentationMap::for_format_sync(
            major_sync.format_sync,
            major_sync.substream_info,
            major_sync.extended_substream_info,
        );

        Self {
            major_sync,
            access_unit,
            presentation_map,
        }
    }

    fn build_all_presentations(&self) -> Vec<PresentationInfo> {
        let mut presentations: Vec<PresentationInfo> = Vec::new();

        for index in 0..self.major_sync.substreams.clamp(3, MAX_PRESENTATIONS) {
            let presentation = match self.presentation_map.presentation_type_by_index(index) {
                PresentationType::Invalid => PresentationInfo::default(),
                PresentationType::CopyOf(original) if index >= self.major_sync.substreams => {
                    presentations[original].clone()
                }
                _ => self.build_presentation(index),
            };

            presentations.push(self.finalize_presentation(presentation, index));
        }

        presentations
    }

    fn build_presentation(&self, index: usize) -> PresentationInfo {
        let mut presentation = PresentationInfo {
            channels: self.channels(index),
            ..Default::default()
        };

        match index {
            0 => self.configure_twoch_presentation(&mut presentation),
            1 => self.configure_sixch_presentation(&mut presentation),
            2 => self.configure_eightch_presentation(&mut presentation),
            3 => self.configure_sixteench_presentation(&mut presentation),
            _ => {}
        }

        presentation
    }

    /// The channels of a presentation, from the restart header of the highest
    /// substream it takes. That is not the substream of the same number: with
    /// `substream_info` 0x34 the eight-channel presentation, number 2, ends at
    /// substream 1. `None` when the unit carries no such header.
    fn channels(&self, index: usize) -> Option<u8> {
        let substream = self.presentation_map.top_substream(index)?;
        let segment = self.access_unit.substream_segment.get(substream)?;
        let header = segment.block.first()?.restart_header.as_ref()?;
        Some(header.max_matrix_chan + 1)
    }

    fn configure_twoch_presentation(&self, presentation: &mut PresentationInfo) {
        let format_info = &self.major_sync.format_info;

        presentation.twoch_format =
            Some(ChannelGroup::from_modifier(format_info.twoch_decoder_channel_modifier).unwrap());

        let Some(channel_meaning) = self.major_sync.channel_meaning.fba() else {
            return;
        };

        presentation.control = Some(channel_meaning.twoch_control_enabled);
        presentation.dialogue_level = -(channel_meaning.twoch_dialogue_norm as i8);
        presentation.mix_level = channel_meaning.twoch_mix_level + 70;
    }

    fn configure_sixch_presentation(&self, presentation: &mut PresentationInfo) {
        let format_info = &self.major_sync.format_info;

        let assignment = format_info.sixch_decoder_channel_assignment;
        if assignment == 1 {
            presentation.twoch_format = Some(
                ChannelGroup::from_modifier(format_info.twoch_decoder_channel_modifier).unwrap(),
            );
        }

        if assignment & 8 != 0 {
            presentation.sixch_ex = Some(
                match format_info.twoch_decoder_channel_modifier {
                    0 => "Not indicated",
                    1 => "Not encoded",
                    2 => "Encoded",
                    _ => "Reserved",
                }
                .to_string(),
            );
        }

        presentation.assignments =
            ChannelLabel::from_sixch_channel(format_info.sixch_decoder_channel_assignment).unwrap();

        let Some(channel_meaning) = self.major_sync.channel_meaning.fba() else {
            return;
        };

        presentation.control = Some(channel_meaning.sixch_control_enabled);
        presentation.dialogue_level = -(channel_meaning.sixch_dialogue_norm as i8);
        presentation.mix_level = channel_meaning.sixch_mix_level + 70;
    }

    fn configure_eightch_presentation(&self, presentation: &mut PresentationInfo) {
        let format_info = &self.major_sync.format_info;

        presentation.assignments = ChannelLabel::from_eightch_channel(
            format_info.eightch_decoder_channel_assignment,
            self.major_sync.flags,
        )
        .unwrap();

        let Some(channel_meaning) = self.major_sync.channel_meaning.fba() else {
            return;
        };

        presentation.control = Some(channel_meaning.eightch_control_enabled);
        presentation.dialogue_level = -(channel_meaning.eightch_dialogue_norm as i8);
        presentation.mix_level = channel_meaning.eightch_mix_level + 70;
    }

    fn configure_sixteench_presentation(&self, presentation: &mut PresentationInfo) {
        let Some(extra) = self.major_sync.channel_meaning.extra_channel_meaning() else {
            return;
        };

        presentation.dialogue_level = -(extra.sixteench_dialogue_norm as i8);
        presentation.mix_level = extra.sixteench_mix_level + 70;

        if extra.dyn_object_only && extra.lfe_present {
            presentation.assignments = vec![ChannelLabel::LFE];
        } else {
            let desc = extra.sixteench_content_description;

            if desc & 1 != 0 {
                presentation.chan_distribution = Some(extra.chan_distribute);
                if !extra.lfe_only {
                    presentation.assignments =
                        ChannelLabel::from_sixteenth_channel(extra.sixteench_channel_assignment)
                            .unwrap();
                }
            }
        }
    }

    fn finalize_presentation(
        &self,
        mut presentation: PresentationInfo,
        index: usize,
    ) -> PresentationInfo {
        presentation.index = index;
        presentation.presentation_type =
            Some(self.presentation_map.presentation_type_by_index(index));
        presentation
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eac3::BedChannel::*;
    use truehd::process::EXAMPLE_DATA;
    use truehd::structs::block::Block;
    use truehd::structs::restart_header::RestartHeader;
    use truehd::structs::sync::{MAJOR_SYNC_FBA, MAJOR_SYNC_FBB};

    /// The first access unit of a stream with `substreams` substreams, of 2, 6,
    /// 8 and 16 channels, those no presentation takes left unread.
    fn analysis(substreams: usize, substream_info: u8, extended: u8) -> AnalysisResultTuple {
        analysis_of(MAJOR_SYNC_FBA, substreams, substream_info, extended)
    }

    fn analysis_of(
        format_sync: u32,
        substreams: usize,
        substream_info: u8,
        extended: u8,
    ) -> AnalysisResultTuple {
        let mut extractor = Extractor::default();
        extractor.push_bytes(EXAMPLE_DATA);
        // The unit is given once the next one is seen to begin.
        extractor.push_bytes(EXAMPLE_DATA);
        let frame = extractor.next().unwrap().unwrap();
        let mut unit = Parser::default().parse(&frame).unwrap();
        let sync = unit.major_sync_info.as_mut().unwrap();
        sync.format_sync = format_sync;
        sync.substreams = substreams;
        sync.substream_info = substream_info;
        sync.extended_substream_info = extended;
        let stream_info = StreamInfo::from_major_sync(sync).unwrap();
        let read = PresentationMap::for_format_sync(format_sync, substream_info, extended)
            .substream_mask_by_required_presentations(&[true; MAX_PRESENTATIONS]);
        for (index, channels) in [2, 6, 8, 16].into_iter().enumerate() {
            let segment = &mut unit.substream_segment[index];
            segment.block.clear();
            if index < substreams && read >> index & 1 != 0 {
                segment.block.push(Block {
                    restart_header: Some(RestartHeader {
                        max_matrix_chan: channels - 1,
                        ..RestartHeader::default()
                    }),
                    ..Block::default()
                });
            }
        }
        let result = AnalysisResult {
            stream_info,
            access_unit: unit,
            hires_timing: None,
        };
        (result, None, 1, 0, Outcome::default(), None)
    }

    fn channels((result, ..): &AnalysisResultTuple) -> Vec<Option<u8>> {
        let unit = &result.access_unit;
        PresentationBuilder::new(unit.major_sync_info.as_ref().unwrap(), unit)
            .build_all_presentations()
            .iter()
            .map(|presentation| presentation.channels)
            .collect()
    }

    #[test]
    fn a_presentation_is_described_from_the_substream_it_ends_at() {
        // Substreams, substream_info; the channels of each presentation, those
        // of the report and its highest presentation.
        let cases: [(usize, u8, &[u8], u32, u8); 7] = [
            // Ordinary streams: stereo, 5.1, 7.1, and one with objects.
            (1, 0x14, &[2, 2, 2], 2, 0),
            (2, 0x3C, &[2, 6, 6], 6, 1),
            (3, 0x7C, &[2, 6, 8], 8, 2),
            (4, 0xFC, &[2, 6, 8, 16], 8, 3),
            // Six channels are the two-channel copy, eight end at substream 1.
            (2, 0x34, &[2, 2, 6], 6, 2),
            // The same with a third substream no presentation takes.
            (3, 0x34, &[2, 2, 6], 6, 2),
            // Eight channels are the two-channel copy.
            (2, 0x1C, &[2, 6, 2], 6, 1),
        ];
        for (substreams, info, expected, bed, highest) in cases {
            let analysis = analysis(substreams, info, 0);
            let name = format!("{substreams} substreams, {info:#04x}");
            let expected: Vec<_> = expected.iter().copied().map(Some).collect();
            assert_eq!(channels(&analysis), expected, "{name}");
            let report = truehd_report(Some(&analysis));
            assert_eq!(report.channels, Some(bed), "{name}");
            let truehd = report.truehd.unwrap();
            assert_eq!(truehd.max_presentation, Some(highest), "{name}");
        }
    }

    #[test]
    fn no_declaration_of_substreams_stops_the_report() {
        for format_sync in [MAJOR_SYNC_FBA, MAJOR_SYNC_FBB] {
            for substreams in 1..=MAX_PRESENTATIONS {
                for info in 0..=u8::MAX {
                    for extended in 0..4 {
                        let analysis = analysis_of(format_sync, substreams, info, extended);
                        assert!(channels(&analysis).len() >= 3);
                        assert!(truehd_report(Some(&analysis)).truehd.is_some());
                    }
                }
            }
        }
    }

    #[test]
    fn a_presentation_the_stream_does_not_carry_borrows_nothing() {
        // Four substreams, and no presentation that takes the last.
        let expected = [Some(2), Some(6), Some(8), None];
        assert_eq!(channels(&analysis(4, 0x7C, 0)), expected);
    }

    #[test]
    fn a_missing_restart_header_leaves_the_channel_count_unknown() {
        let mut analysis = analysis(2, 0x3C, 0);
        analysis.0.access_unit.substream_segment[1].block[0].restart_header = None;
        assert_eq!(channels(&analysis), [Some(2), None, None]);
        let report = truehd_report(Some(&analysis));
        assert_eq!(report.channels, None);
        assert_eq!(report.truehd.unwrap().max_presentation, Some(1));
    }

    fn layout(fullband: &[eac3::BedChannel], lfe: bool) -> Layout {
        Layout {
            fullband: fullband.to_vec(),
            lfe,
        }
    }

    #[test]
    fn a_core_and_its_dependent_count_as_the_decoder_merges_them() {
        // A Blu-ray 7.1: the 5.1 as an AC-3 frame, then a dependent whose
        // chanmap 0x1A00 carries Ls, Rs (replacing the core's) and Lrs/Rrs.
        let core = layout(
            &[FrontLeft, Center, FrontRight, SurroundLeft, SurroundRight],
            true,
        );
        let dependent = layout(&eac3::dependent_chanmap_positions(0x1A00), false);
        assert_eq!(dependent.fullband.len(), 4);
        assert_eq!(
            programme_channels(Some(&core), Some(&dependent), false),
            Some(8)
        );
        // Alone, the core is its own 5.1.
        assert_eq!(programme_channels(Some(&core), None, false), Some(6));
        // With JOC, the dependent feeds the objects: the bed stays the core's.
        assert_eq!(
            programme_channels(Some(&core), Some(&dependent), true),
            Some(6)
        );
        // Nothing read: the caller falls back to the header.
        assert_eq!(programme_channels(None, Some(&dependent), false), None);
    }

    #[test]
    fn a_dependent_that_only_replaces_adds_nothing_and_dual_mono_is_two() {
        let stereo = layout(&[FrontLeft, FrontRight], false);
        let replacing = layout(&[FrontLeft, FrontRight], true);
        // Its LFE is the programme's too.
        assert_eq!(
            programme_channels(Some(&stereo), Some(&replacing), false),
            Some(3)
        );
        let dual_mono = layout(eac3::fullband_channel_order(0).unwrap(), false);
        assert_eq!(programme_channels(Some(&dual_mono), None, false), Some(2));
    }
}
