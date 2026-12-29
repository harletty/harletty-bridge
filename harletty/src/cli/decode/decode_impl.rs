// SPDX-License-Identifier: Apache-2.0
use super::auro_unfold::Budget;
use super::decoder_thread::{DecoderThreadConfig, spawn_decoder_thread};
use super::driver::DecodeRun;
use super::dts_handler::DtsDecodeHandler;
use super::dts_parallel::{DtsParallelConfig, spawn_dts_parallel_decoder_thread};
use super::dts_thread::{DtsDecoderThreadConfig, spawn_dts_decoder_thread};
use super::eac3_handler::Eac3DecodeHandler;
use super::eac3_parallel::spawn_eac3_parallel_decoder_thread;
use super::eac3_thread::{Eac3DecoderThreadConfig, spawn_eac3_decoder_thread};
use super::handler::{DecodeHandler, FrameHandlerContext, WriterState};
use super::master_set::MasterSetWriter;
use super::output_files::OutputFiles;
use super::parallel::{ParallelDecoderConfig, spawn_parallel_decoder_thread};
use super::payloads::{CarriedUnit, PayloadExport, exported_codec};
use super::pcm_auro::{CHUNK_FRAMES, Carrier, NO_AURO, PcmAuroStage};
use super::progress::estimate_total_frames;
use crate::bit_depth::Meter;
use crate::cli::command::{AudioFormat, Cli, DecodeArgs};
use crate::codec_probe::{Codec, probe_codec};
use crate::input::InputReader;
use crate::pcm::PcmReader;
use anyhow::Result;
use damf::SourceCodec;
use indicatif::MultiProgress;
use log::Level;
use std::sync::mpsc;
use truehd::process::decode::{DecodedAccessUnit, Decoder};
use truehd::process::{MAX_PRESENTATIONS, extract::Extractor, parse::Parser};

// How much decoded audio may wait for the writer, whatever the number of
// decoding threads: past it, decoding waits. Without a bound a writer slower
// than the decoder (a busy disk) leaves the rest of the stream in memory.
/// Access units of a TrueHD stream: about a second of 48 kHz audio.
const TRUEHD_QUEUE: usize = 1024;
/// Runs of access units of a TrueHD stream decoded on several threads: one the
/// writer can take as soon as it is done with the last, 1.7 s of audio each.
const TRUEHD_RUN_QUEUE: usize = 1;
/// Frames of a DTS stream: about 2.7 s of audio in frames of 512 samples.
const DTS_QUEUE: usize = 256;
/// Frames of an E-AC-3 stream: about 2 s of 48 kHz audio in frames of 1536
/// samples.
const EAC3_QUEUE: usize = 64;
/// Batches of temporal units of an IAMF stream decoded on several threads:
/// each about 50,000 samples, all channels, or one unit.
#[cfg(feature = "iamf")]
const IAMF_QUEUE: usize = 32;

pub fn cmd_decode(args: &DecodeArgs, cli: &Cli, multi: Option<&MultiProgress>) -> Result<()> {
    if let Some(path) = &args.output_path {
        log::info!("Output path specified: {}", path.display());
    }

    // Probe input to choose codec path.
    let (codec, input) = probe_codec(InputReader::new(&args.input)?, cli.codec)?;
    log::info!("Detected codec: {:?}", codec);

    if args.format == AudioFormat::F32le {
        anyhow::ensure!(
            codec == Codec::Truehd && args.presentation < 3,
            "--format f32le requires TrueHD with --presentation 0, 1 or 2"
        );
        anyhow::ensure!(
            args.output_path.is_some() && !args.no_audio && args.mono_prefix.is_none(),
            "--format f32le requires --output-path without --no-audio or --mono-prefix"
        );
    }

    anyhow::ensure!(
        !args.bit_depth || matches!(codec, Codec::Truehd | Codec::Auto),
        "--bit-depth requires a TrueHD stream"
    );

    // Refused before the option creates its file.
    let payload_codec = args
        .metadata_payloads
        .as_ref()
        .map(|_| exported_codec(codec))
        .transpose()?;

    match codec {
        Codec::Eac3 => cmd_decode_eac3(args, cli, multi, input, payload_codec),
        Codec::Dts => cmd_decode_dts(args, cli, multi, input),
        Codec::Wav => cmd_decode_wav(args, cli, multi, input),
        #[cfg(feature = "iamf")]
        Codec::Iamf => cmd_decode_iamf(args, cli, multi, input),
        #[cfg(not(feature = "iamf"))]
        Codec::Iamf => anyhow::bail!(crate::codec_probe::NO_IAMF),
        Codec::Truehd | Codec::Auto => cmd_decode_truehd(args, cli, multi, input, payload_codec),
    }
}

/// The access units a TrueHD decoder thread sends, and the way back for them.
enum TruehdUnits {
    /// One at a time, from the single-threaded path.
    Single(
        mpsc::Receiver<Result<CarriedUnit>>,
        mpsc::SyncSender<Box<DecodedAccessUnit>>,
    ),
    /// A run at a time, from the parallel one.
    Runs(
        mpsc::Receiver<Result<Vec<CarriedUnit>>>,
        mpsc::SyncSender<Vec<CarriedUnit>>,
    ),
}

fn cmd_decode_truehd(
    args: &DecodeArgs,
    cli: &Cli,
    multi: Option<&MultiProgress>,
    input: InputReader,
    payload_codec: Option<&'static str>,
) -> Result<()> {
    let base_path = args.output_path.clone();

    if args.presentation > 3 {
        return Err(anyhow::anyhow!(
            "Presentation index must be 0-3, got {}",
            args.presentation
        ));
    }

    if args.mono_prefix.is_some() && args.bed_conform {
        // TrueHD bed conformance re-lays the interleaved file out after the fact.
        anyhow::bail!("--bed-conform is not available with --mono-prefix on a TrueHD stream");
    }
    let outputs = OutputFiles::of_decode(&args.input);
    let payload_export = open_payload_export(&outputs, args, cli, payload_codec)?;

    log::info!(
        "Decoding TrueHD stream: {} (strict mode: {}, presentation: {})",
        args.input.display(),
        cli.strict,
        args.presentation
    );

    // Counting the frames ahead reads the input twice: only a regular file
    // can be.
    let mut input = input;
    let is_pipe = !input.can_rewind();

    // Estimate total frames if needed
    let should_estimate = !args.no_estimate_progress && !is_pipe && multi.is_some();
    let total_frames = if should_estimate {
        Some(estimate_total_frames(&mut input)?)
    } else {
        if is_pipe {
            log::debug!("Skipping progress estimation for pipe input");
        } else if args.no_estimate_progress {
            log::debug!("Progress estimation disabled by --no-estimate-progress flag");
        }
        None
    };

    let run = DecodeRun::new(multi, total_frames)?;

    // Setup decoder components
    let strict_mode = cli.strict;
    let presentation = args.presentation;

    let extractor = Extractor::default();
    let mut parser = Parser::default();
    let mut decoder = Decoder::default();

    // Configure fail level based on strict mode
    let fail_level = if strict_mode {
        Level::Warn
    } else {
        Level::Error
    };
    parser.set_fail_level(fail_level);
    parser.set_tolerant_residuals(fail_level == log::Level::Error);
    decoder.set_fail_level(fail_level);
    decoder.set_tolerant_residuals(fail_level == log::Level::Error);

    let state = WriterState { fail_level };

    // Only the substreams the presentation is made of are parsed: a 7.1
    // presentation often stands on its own substreams, next to those of a
    // stereo one it has no use for. Strict mode parses those of every
    // presentation below it as well, which is what checks them.
    let mut required_presentations = [false; MAX_PRESENTATIONS];
    if strict_mode {
        required_presentations[..=presentation as usize].fill(true);
    } else {
        required_presentations[presentation as usize] = true;
    }
    parser.set_required_presentations(&required_presentations);

    let threads = decode_threads(args);

    // Spawn decoder thread. `spare` is the way back for the access units
    // written out, which it decodes the next ones into. Bounded too: the
    // silence standing in for an access unit that did not decode is built
    // anew, so on a damaged stream more of them come back than are taken.
    let (decode_thread, decoded) = if threads > 1 && !strict_mode {
        log::info!("Decoding on {threads} threads");
        let (tx, rx) = mpsc::sync_channel(TRUEHD_RUN_QUEUE);
        let (spare_tx, spare) = mpsc::sync_channel(TRUEHD_RUN_QUEUE + 1);
        let thread = spawn_parallel_decoder_thread(ParallelDecoderConfig {
            presentation,
            threads,
            export_payloads: payload_export.is_some(),
            fail_level,
            required_presentations,
            tx,
            spare,
            pb_clone: run.progress(),
            input,
        });
        (thread, TruehdUnits::Runs(rx, spare_tx))
    } else {
        let (tx, rx) = mpsc::sync_channel(TRUEHD_QUEUE);
        let (spare_tx, spare) = mpsc::sync_channel(TRUEHD_QUEUE);
        let thread = spawn_decoder_thread(DecoderThreadConfig {
            presentation,
            strict_mode,
            export_payloads: payload_export.is_some(),
            tx,
            spare,
            pb_clone: run.progress(),
            extractor,
            parser,
            decoder,
            input,
        });
        (thread, TruehdUnits::Single(rx, spare_tx))
    };

    // Handle decoded frames
    let mut handler = DecodeHandler::default();
    handler.outputs = outputs;
    handler.source_codec = SourceCodec::TrueHD;
    handler.mono_prefix = args.mono_prefix.clone();
    handler.payload_export = payload_export;
    let run = run.start();

    let effective_format = if args.presentation == 3 {
        if args.format != AudioFormat::Caf {
            log::info!(
                "Forcing CAF format for presentation 3, ignoring --format {:?}",
                args.format
            );
        }
        AudioFormat::Caf
    } else {
        args.format
    };

    let mut bit_depth = args.bit_depth.then(Meter::default);

    let mut write = |carried: &CarriedUnit| -> Result<()> {
        let CarriedUnit {
            decoded,
            payloads,
            gap,
        } = carried;
        if let Some(meter) = bit_depth.as_mut().filter(|_| !*gap) {
            meter.unit(decoded);
        }

        // Check if substream info changed and handle it before processing the frame
        if decoded.substream_info_changed {
            // Store the current sample position as the start of the new segment
            handler.segment_start_samples = handler.decoded_samples;

            // Handle stream restart with actual sample rate and channel count from decoded frame
            handler.handle_stream_restart(
                &base_path,
                effective_format,
                args.no_audio,
                decoded.sampling_frequency,
                decoded.channel_count,
                args.bed_conform,
                &decoded.channel_labels,
            )?;
            handler.is_segmented = true; // Mark that we're now in segmented mode
        }

        let ctx = FrameHandlerContext {
            base_path: &base_path,
            format: effective_format,
            no_audio: args.no_audio,
            pb: run.bar(),
            state: &state,
            start_time: run.start_time(),
            bed_conform: args.bed_conform,
            warp_mode: args.warp_mode,
        };
        handler.handle_decoded_frame(decoded, payloads, &ctx)
    };
    // What goes back is dropped when enough of it waits already, or once the
    // decoder thread is done. Never waited for: the decoder may be waiting on
    // this thread.
    match &decoded {
        TruehdUnits::Single(rx, spare) => run.receive(rx, |unit| {
            write(&unit)?;
            let _ = spare.try_send(unit.decoded);
            Ok(())
        })?,
        TruehdUnits::Runs(rx, spare) => run.receive(rx, |units| {
            units.iter().try_for_each(&mut write)?;
            let _ = spare.try_send(units);
            Ok(())
        })?,
    }
    handler.finalize()?;
    run.join(decode_thread, "Decode thread panicked")?;

    run.finish(handler.decoded_samples, handler.final_sample_rate);
    PayloadExport::text_result(handler.payload_export.as_mut())?;
    if let Some(meter) = bit_depth {
        println!("{}", serde_json::to_string(&meter.finish())?);
    }
    log::info!("Decoding completed successfully");
    Ok(())
}

/// The file `--metadata-payloads` names, when it is given.
fn open_payload_export(
    outputs: &OutputFiles,
    args: &DecodeArgs,
    cli: &Cli,
    codec: Option<&'static str>,
) -> Result<Option<PayloadExport>> {
    args.metadata_payloads
        .as_ref()
        .zip(codec)
        .map(|(path, codec)| PayloadExport::create(outputs.clone(), path, codec, cli.strict))
        .transpose()
}

fn cmd_decode_eac3(
    args: &DecodeArgs,
    cli: &Cli,
    multi: Option<&MultiProgress>,
    input: InputReader,
    payload_codec: Option<&'static str>,
) -> Result<()> {
    log::info!(
        "Decoding EAC3 stream: {} (strict mode: {})",
        args.input.display(),
        cli.strict
    );

    let base_path = args.output_path.clone();

    // Progress bar (no frame estimation for EAC3 — fast enough).
    let run = DecodeRun::new(multi, None)?;

    let outputs = OutputFiles::of_decode(&args.input);
    let payload_export = open_payload_export(&outputs, args, cli, payload_codec)?;
    let (tx, rx) = mpsc::sync_channel(EAC3_QUEUE);
    let config = Eac3DecoderThreadConfig {
        strict_mode: cli.strict,
        input,
        tx,
        pb_clone: run.progress(),
    };
    let threads = decode_threads(args);
    let decode_thread = if threads > 1 && !cli.strict {
        log::info!("Decoding on {threads} threads");
        spawn_eac3_parallel_decoder_thread(config, threads)
    } else {
        spawn_eac3_decoder_thread(config)
    };

    let mut handler = Eac3DecodeHandler::default();
    handler.files = MasterSetWriter::new(outputs);
    handler.payload_export = payload_export;
    handler.warp_mode = args.warp_mode;
    handler.mono_prefix = args.mono_prefix.clone();
    let run = run.start();

    run.receive(&rx, |msg| {
        handler.handle_message(msg, &base_path, args.format, args.no_audio)
    })?;
    handler.finalize(&base_path, args.format, args.no_audio)?;
    run.join(decode_thread, "EAC3 decode thread panicked")?;

    run.finish(handler.decoded_samples, handler.final_sample_rate);
    PayloadExport::text_result(handler.payload_export.as_mut())?;
    log::info!("EAC3 decoding completed successfully");
    Ok(())
}

/// The threads `--threads` asks for, 0 being one per core.
fn decode_threads(args: &DecodeArgs) -> usize {
    match args.threads {
        0 => std::thread::available_parallelism().map_or(1, |n| n.get()),
        n => n,
    }
}

fn cmd_decode_dts(
    args: &DecodeArgs,
    cli: &Cli,
    multi: Option<&MultiProgress>,
    input: InputReader,
) -> Result<()> {
    log::info!(
        "Decoding DTS stream: {} (strict mode: {})",
        args.input.display(),
        cli.strict
    );

    let base_path = args.output_path.clone();

    // No frame estimation: DTS frame sizes vary with the EXSS extension, so a
    // byte-count estimate would be misleading. Spinner only, as for E-AC-3.
    let run = DecodeRun::new(multi, None)?;

    let threads = decode_threads(args);
    let (tx, rx) = mpsc::sync_channel(DTS_QUEUE);
    let mut handler = DtsDecodeHandler::default();
    handler.files = MasterSetWriter::new(OutputFiles::of_decode(&args.input));
    let spare = handler.spare.clone();
    let decode_thread = if threads > 1 && !cli.strict {
        log::info!("Decoding on {threads} threads");
        spawn_dts_parallel_decoder_thread(DtsParallelConfig {
            threads,
            input,
            tx,
            spare,
            pb_clone: run.progress(),
        })
    } else {
        spawn_dts_decoder_thread(DtsDecoderThreadConfig {
            strict_mode: cli.strict,
            input,
            tx,
            spare,
            pb_clone: run.progress(),
        })
    };

    handler.warp_mode = args.warp_mode;
    handler.estimate_folds = !args.no_fold_estimate;
    handler.render_folds = !args.no_fold_render;
    handler.bed_conform = args.bed_conform;
    handler.mono_prefix = args.mono_prefix.clone();
    let run = run.start();

    run.receive(&rx, |msg| {
        handler.handle_message(msg, &base_path, args.format, args.no_audio)
    })?;
    handler.finalize()?;
    run.join(decode_thread, "DTS decode thread panicked")?;

    run.finish(handler.decoded_samples, handler.final_sample_rate);
    log::info!("DTS decoding completed successfully");
    Ok(())
}

/// Decode a standalone IAMF OBU stream into a master set: the objects of
/// the selected mix as objects, its other elements as the bed.
///
/// On one thread the decoder hands out each temporal unit's buffers in place;
/// on several, see [`super::iamf_parallel`].
#[cfg(feature = "iamf")]
fn cmd_decode_iamf(
    args: &DecodeArgs,
    cli: &Cli,
    multi: Option<&MultiProgress>,
    input: InputReader,
) -> Result<()> {
    use super::iamf_handler::IamfDecodeHandler;
    use super::iamf_parallel::{
        AudioPath, IamfMessage, IamfParallelConfig, READ_BYTES, spawn_iamf_parallel_decoder_thread,
    };
    use crate::iamf::IamfReader;

    log::info!(
        "Decoding IAMF stream: {} (strict mode: {})",
        args.input.display(),
        cli.strict
    );

    // Spinner only: temporal units are not counted ahead.
    let run = DecodeRun::new(multi, None)?;

    let mut handler = IamfDecodeHandler::new(args.output_path.clone());
    handler.files = MasterSetWriter::new(OutputFiles::of_decode(&args.input));
    handler.mono_prefix = args.mono_prefix.clone();
    handler.no_audio = args.no_audio;
    handler.warp_mode = args.warp_mode;
    handler.bed_conform = args.bed_conform;
    handler.pb = run.progress();
    let run = run.start();

    let threads = decode_threads(args);
    let (units, skipped) = if threads > 1 && !cli.strict {
        log::info!("Decoding on {threads} threads");
        let (tx, rx) = mpsc::sync_channel(IAMF_QUEUE);
        let decode_thread = spawn_iamf_parallel_decoder_thread(IamfParallelConfig {
            threads,
            input,
            tx,
            audio: if args.output_path.is_none() || args.no_audio {
                AudioPath::Dropped
            } else if args.mono_prefix.is_some() {
                AudioPath::Raw
            } else {
                AudioPath::Packed {
                    bed_conform: args.bed_conform,
                }
            },
        });
        let mut done = None;
        run.receive(&rx, |message| {
            if let IamfMessage::Done { units, skipped } = message {
                done = Some((units, skipped));
            }
            message.deliver(&mut handler)
        })?;
        run.join(decode_thread, "IAMF decode thread panicked")?;
        let done = done.ok_or_else(|| anyhow::anyhow!("the IAMF decode stopped early"))?;
        handler.finalize()?;
        done
    } else {
        let mut reader = IamfReader::new(cli.strict);
        run.inline(|| {
            let mut input = input;
            input.process_chunks(READ_BYTES, |chunk| {
                reader.push(chunk, &mut handler)?;
                Ok(true)
            })?;
            reader.finish(&mut handler)?;
            handler.finalize()
        })?;
        (reader.units(), reader.skipped())
    };
    if skipped > 0 {
        log::warn!("{skipped} bytes before the first IA sequence header were skipped");
    }

    run.finish(handler.decoded_samples, handler.final_sample_rate);
    log::info!(
        "IAMF decoding completed successfully: {units} temporal units, {} samples",
        handler.decoded_samples
    );
    Ok(())
}

/// Decode the Auro-3D a WAV input carries into a master set: the same one
/// the DTS path writes for the same audio, through the same handler.
///
/// The reading and the writing are on one thread, the unfolding on as many
/// as asked for.
fn cmd_decode_wav(
    args: &DecodeArgs,
    cli: &Cli,
    multi: Option<&MultiProgress>,
    input: InputReader,
) -> Result<()> {
    log::info!("Decoding PCM stream: {}", args.input.display());

    // Spinner only: the length of a piped WAV is not known ahead.
    let run = DecodeRun::new(multi, None)?;

    let base_path = args.output_path.clone();
    let mut handler = DtsDecodeHandler::default();
    handler.files = MasterSetWriter::new(OutputFiles::of_decode(&args.input));
    handler.warp_mode = args.warp_mode;
    handler.bed_conform = args.bed_conform;
    handler.mono_prefix = args.mono_prefix.clone();
    let run = run.start();

    run.inline(|| {
        let mut pcm = PcmReader::new(input)?;
        let format = pcm.format();
        let carrier =
            Carrier::new(format).map_err(|reason| anyhow::anyhow!("{NO_AURO} ({reason})"))?;
        let threads = if cli.strict { 1 } else { decode_threads(args) };
        let budget = (threads > 1).then(|| Budget::new(threads));
        let mut stage = PcmAuroStage::new(carrier, budget);
        let mut sink = |msg| handler.handle_message(msg, &base_path, args.format, args.no_audio);
        let mut bytes = Vec::new();
        loop {
            let frames = match pcm.read_frames(CHUNK_FRAMES, &mut bytes) {
                Ok(frames) => frames,
                Err(err) => {
                    // What came before the error is written all the same.
                    stage.flush(&mut sink)?;
                    return Err(err);
                }
            };
            if frames == 0 {
                break;
            }
            stage.push(&bytes, &mut sink)?;
            if let Some(pb) = run.bar() {
                pb.inc(1);
            }
        }
        stage.finish(&mut sink)?;
        handler.finalize()
    })?;

    run.finish(handler.decoded_samples, handler.final_sample_rate);
    log::info!("PCM decoding completed successfully");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::payloads::tests::{Refused, eac3_stream, out_dir, read_export};
    use super::*;
    use crate::cli::command::Commands;
    use clap::Parser as _;
    use std::io::{Cursor, Read};

    struct FailingRead;

    impl Read for FailingRead {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("the disk is gone"))
        }
    }

    /// A decode that failed is reported as such, not as a complete export
    /// beside an incomplete text.
    #[test]
    fn a_decode_error_comes_before_a_refusal_of_the_text() {
        let (stream, _) = eac3_stream(&[None, Some(Refused::TwoBlocks), None]);
        let dir = out_dir("precedence");
        let export = dir.join("payloads.jsonl");
        let cli = Cli::try_parse_from([
            "harletty",
            "decode",
            "--output-path",
            dir.join("out").to_str().unwrap(),
            "--metadata-payloads",
            export.to_str().unwrap(),
            "-",
        ])
        .unwrap();
        let Commands::Decode(args) = &cli.command else {
            unreachable!()
        };
        let decode = |rest: Box<dyn Read + Send>| {
            let reader = Box::new(Cursor::new(stream.clone()).chain(rest));
            let input = InputReader::from_reader(reader, true);
            let result = cmd_decode_eac3(args, &cli, None, input, Some("EAC3"));
            format!("{:#}", result.unwrap_err())
        };

        let error = decode(Box::new(std::io::empty()));
        assert!(error.contains("payloads are complete"), "{error}");
        assert!(error.contains(Refused::TwoBlocks.message()), "{error}");

        let error = decode(Box::new(FailingRead));
        assert!(error.contains("the disk is gone"), "{error}");
        assert!(!error.contains("complete"), "{error}");
        assert!(read_export(&export).1.len() >= 2, "past the refusal");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
