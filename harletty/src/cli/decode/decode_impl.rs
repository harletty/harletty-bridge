// SPDX-License-Identifier: Apache-2.0
use super::collisions::refuse_collisions;
use super::decoder_thread::{DecoderThreadConfig, spawn_decoder_thread};
use super::dts_handler::DtsDecodeHandler;
use super::dts_parallel::{DtsParallelConfig, spawn_dts_parallel_decoder_thread};
use super::dts_thread::{DtsDecoderThreadConfig, spawn_dts_decoder_thread};
use super::eac3_handler::Eac3DecodeHandler;
use super::eac3_thread::{Eac3DecoderThreadConfig, spawn_eac3_decoder_thread};
use super::handler::{DecodeHandler, FrameHandlerContext, WriterState};
use super::parallel::{ParallelDecoderConfig, spawn_parallel_decoder_thread};
use super::payloads::{CarriedUnit, PayloadExport, exported_codec};
use super::pcm_auro::{CHUNK_FRAMES, Carrier, NO_AURO, PcmAuroStage};
use super::progress::{create_progress_bar, estimate_total_frames};
use crate::cli::command::{AudioFormat, Cli, DecodeArgs};
use crate::codec_probe::{Codec, probe_codec};
use crate::input::InputReader;
use crate::pcm::PcmReader;
use anyhow::Result;
use damf::SourceCodec;
use indicatif::{MultiProgress, ProgressStyle};
use log::Level;
use std::sync::mpsc;
use truehd::process::{MAX_PRESENTATIONS, decode::Decoder, extract::Extractor, parse::Parser};

// How much decoded audio may wait for the writer, whatever the number of
// decoding threads: past it, decoding waits. Without a bound a writer slower
// than the decoder (a busy disk) leaves the rest of the stream in memory.
/// Access units of a TrueHD stream: about a second of 48 kHz audio.
const TRUEHD_QUEUE: usize = 1024;
/// Frames of a DTS stream: about 2.7 s of audio in frames of 512 samples.
const DTS_QUEUE: usize = 256;
/// Frames of an E-AC-3 stream: about 2 s of 48 kHz audio in frames of 1536
/// samples.
const EAC3_QUEUE: usize = 64;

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

    // Refused before the option creates its file.
    let payload_codec = args
        .metadata_payloads
        .as_ref()
        .map(|_| exported_codec(codec))
        .transpose()?;

    match codec {
        Codec::Eac3 => cmd_decode_eac3(args, cli, multi, input, payload_codec),
        Codec::Dts => cmd_decode_dts(args, cli, multi, input),
        Codec::Wav => cmd_decode_wav(args, multi, input),
        #[cfg(feature = "iamf")]
        Codec::Iamf => cmd_decode_iamf(args, cli, multi, input),
        #[cfg(not(feature = "iamf"))]
        Codec::Iamf => anyhow::bail!(crate::codec_probe::NO_IAMF),
        Codec::Truehd | Codec::Auto => cmd_decode_truehd(args, cli, multi, input, payload_codec),
    }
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
    let payload_export = open_payload_export(args, cli, payload_codec, true)?;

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

    // Create progress bar
    let pb = if let Some(multi) = multi {
        Some(create_progress_bar(multi, total_frames)?)
    } else {
        None
    };

    // Setup decoder components
    // The way back for the access units written out, which the decoder thread
    // decodes the next ones into. Bounded too: the silence standing in for an
    // access unit that did not decode is built anew, so on a damaged stream
    // more of them come back than are taken.
    let (spare_tx, spare) = mpsc::sync_channel(TRUEHD_QUEUE);
    let pb_clone = pb.clone();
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

    // Spawn decoder thread
    let (tx, rx) = mpsc::sync_channel(TRUEHD_QUEUE);
    let decode_thread = if threads > 1 && !strict_mode {
        log::info!("Decoding on {threads} threads");
        spawn_parallel_decoder_thread(ParallelDecoderConfig {
            presentation,
            threads,
            export_payloads: payload_export.is_some(),
            fail_level,
            required_presentations,
            tx,
            spare,
            pb_clone,
            input,
        })
    } else {
        spawn_decoder_thread(DecoderThreadConfig {
            presentation,
            strict_mode,
            export_payloads: payload_export.is_some(),
            tx,
            spare,
            pb_clone,
            extractor,
            parser,
            decoder,
            input,
        })
    };

    // Handle decoded frames
    let mut handler = DecodeHandler::default();
    handler.source_codec = SourceCodec::TrueHD;
    handler.mono_prefix = args.mono_prefix.clone();
    handler.payload_export = payload_export;
    let start_time = std::time::Instant::now();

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

    while let Ok(result) = rx.recv() {
        match result {
            Ok(CarriedUnit { decoded, payloads }) => {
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
                    pb: &pb,
                    state: &state,
                    start_time,
                    bed_conform: args.bed_conform,
                    warp_mode: args.warp_mode,
                };
                handler.handle_decoded_frame(&decoded, &payloads, &ctx)?;
                // Dropped when enough of them wait already, or once the decoder
                // thread is done. Never waited for: the decoder may be waiting
                // on this thread.
                let _ = spare_tx.try_send(decoded);
            }
            Err(e) => {
                if let Some(pb) = pb {
                    pb.finish_with_message("decode failed");
                }
                return Err(e);
            }
        }
    }

    // Finalize output
    handler.finalize()?;

    // Wait for decode thread and finalize progress
    match decode_thread.join() {
        Ok(Ok(())) => {
            finalize_progress_bar(
                &pb,
                total_frames,
                handler.decoded_samples,
                handler.final_sample_rate,
                start_time,
            );
            PayloadExport::text_result(handler.payload_export.as_mut())?;
            log::info!("Decoding completed successfully");
        }
        Ok(Err(e)) => {
            if let Some(pb) = pb {
                pb.finish_with_message("decode failed");
            }
            return Err(e);
        }
        Err(_) => {
            if let Some(pb) = pb {
                pb.finish_with_message("decode thread panicked");
            }
            return Err(anyhow::anyhow!("Decode thread panicked"));
        }
    }

    Ok(())
}

/// The file `--metadata-payloads` names, when it is given and is no other file
/// of the decode. `segments`: whether the outputs can be split into segments.
fn open_payload_export(
    args: &DecodeArgs,
    cli: &Cli,
    codec: Option<&'static str>,
    segments: bool,
) -> Result<Option<PayloadExport>> {
    args.metadata_payloads
        .as_ref()
        .zip(codec)
        .map(|(path, codec)| {
            refuse_collisions(path, args, segments)?;
            PayloadExport::create(path, codec, cli.strict)
        })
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
    let pb = if let Some(multi) = multi {
        Some(create_progress_bar(multi, None)?)
    } else {
        None
    };

    let payload_export = open_payload_export(args, cli, payload_codec, false)?;
    let (tx, rx) = mpsc::sync_channel(EAC3_QUEUE);
    let pb_clone = pb.clone();
    let strict_mode = cli.strict;

    let decode_thread = spawn_eac3_decoder_thread(Eac3DecoderThreadConfig {
        strict_mode,
        input,
        tx,
        pb_clone,
    });

    let mut handler = Eac3DecodeHandler::default();
    handler.payload_export = payload_export;
    handler.warp_mode = args.warp_mode;
    handler.mono_prefix = args.mono_prefix.clone();
    let start_time = std::time::Instant::now();

    while let Ok(result) = rx.recv() {
        match result {
            Ok(msg) => {
                handler.handle_message(msg, &base_path, args.format, args.no_audio)?;
            }
            Err(e) => {
                if let Some(pb) = pb {
                    pb.finish_with_message("decode failed");
                }
                return Err(e);
            }
        }
    }

    handler.finalize(&base_path, args.format, args.no_audio)?;

    match decode_thread.join() {
        Ok(Ok(())) => {
            finalize_progress_bar(
                &pb,
                None,
                handler.decoded_samples,
                handler.final_sample_rate,
                start_time,
            );
            PayloadExport::text_result(handler.payload_export.as_mut())?;
            log::info!("EAC3 decoding completed successfully");
        }
        Ok(Err(e)) => {
            if let Some(pb) = pb {
                pb.finish_with_message("decode failed");
            }
            return Err(e);
        }
        Err(_) => {
            if let Some(pb) = pb {
                pb.finish_with_message("decode thread panicked");
            }
            return Err(anyhow::anyhow!("EAC3 decode thread panicked"));
        }
    }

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
    let pb = if let Some(multi) = multi {
        Some(create_progress_bar(multi, None)?)
    } else {
        None
    };

    let threads = decode_threads(args);
    let (tx, rx) = mpsc::sync_channel(DTS_QUEUE);
    let decode_thread = if threads > 1 && !cli.strict {
        log::info!("Decoding on {threads} threads");
        spawn_dts_parallel_decoder_thread(DtsParallelConfig {
            threads,
            input,
            tx,
            pb_clone: pb.clone(),
        })
    } else {
        spawn_dts_decoder_thread(DtsDecoderThreadConfig {
            strict_mode: cli.strict,
            input,
            tx,
            pb_clone: pb.clone(),
        })
    };

    let mut handler = DtsDecodeHandler::default();
    handler.warp_mode = args.warp_mode;
    handler.estimate_folds = !args.no_fold_estimate;
    handler.render_folds = !args.no_fold_render;
    handler.bed_conform = args.bed_conform;
    handler.mono_prefix = args.mono_prefix.clone();
    let start_time = std::time::Instant::now();

    while let Ok(result) = rx.recv() {
        match result {
            Ok(msg) => {
                handler.handle_message(msg, &base_path, args.format, args.no_audio)?;
            }
            Err(e) => {
                if let Some(pb) = pb {
                    pb.finish_with_message("decode failed");
                }
                return Err(e);
            }
        }
    }

    handler.finalize()?;

    match decode_thread.join() {
        Ok(Ok(())) => {
            finalize_progress_bar(
                &pb,
                None,
                handler.decoded_samples,
                handler.final_sample_rate,
                start_time,
            );
            log::info!("DTS decoding completed successfully");
        }
        Ok(Err(e)) => {
            if let Some(pb) = pb {
                pb.finish_with_message("decode failed");
            }
            return Err(e);
        }
        Err(_) => {
            if let Some(pb) = pb {
                pb.finish_with_message("decode thread panicked");
            }
            return Err(anyhow::anyhow!("DTS decode thread panicked"));
        }
    }

    Ok(())
}

/// Decode a standalone IAMF OBU stream into a master set: the objects of
/// the selected mix as objects, its other elements as the bed.
///
/// One thread: the decoder hands out each temporal unit's buffers in place,
/// and writing them is a small share of the cost of decoding them.
#[cfg(feature = "iamf")]
fn cmd_decode_iamf(
    args: &DecodeArgs,
    cli: &Cli,
    multi: Option<&MultiProgress>,
    input: InputReader,
) -> Result<()> {
    use super::iamf_handler::IamfDecodeHandler;
    use crate::iamf::IamfReader;

    log::info!(
        "Decoding IAMF stream: {} (strict mode: {})",
        args.input.display(),
        cli.strict
    );

    // Spinner only: temporal units are not counted ahead.
    let pb = if let Some(multi) = multi {
        Some(create_progress_bar(multi, None)?)
    } else {
        None
    };

    let mut handler = IamfDecodeHandler::new(args.output_path.clone());
    handler.mono_prefix = args.mono_prefix.clone();
    handler.no_audio = args.no_audio;
    handler.warp_mode = args.warp_mode;
    handler.bed_conform = args.bed_conform;
    handler.pb = pb.clone();
    let start_time = std::time::Instant::now();

    let mut reader = IamfReader::new(cli.strict);
    let decode = || -> Result<()> {
        let mut input = input;
        input.process_chunks(1 << 20, |chunk| {
            reader.push(chunk, &mut handler)?;
            Ok(true)
        })?;
        reader.finish(&mut handler)?;
        handler.finalize()
    };
    if let Err(e) = decode() {
        if let Some(pb) = &pb {
            pb.finish_with_message("decode failed");
        }
        return Err(e);
    }
    if reader.skipped > 0 {
        log::warn!(
            "{} bytes before the first IA sequence header were skipped",
            reader.skipped
        );
    }

    finalize_progress_bar(
        &pb,
        None,
        handler.decoded_samples,
        handler.final_sample_rate,
        start_time,
    );
    log::info!(
        "IAMF decoding completed successfully: {} temporal units, {} samples",
        reader.units,
        handler.decoded_samples
    );
    Ok(())
}

/// Decode the Auro-3D a WAV input carries into a master set: the same one
/// the DTS path writes for the same audio, through the same handler.
///
/// One thread: the unfolding is cheap beside the decoding the front end
/// already did, and the samples are in order.
fn cmd_decode_wav(
    args: &DecodeArgs,
    multi: Option<&MultiProgress>,
    input: InputReader,
) -> Result<()> {
    log::info!("Decoding PCM stream: {}", args.input.display());

    // Spinner only: the length of a piped WAV is not known ahead.
    let pb = if let Some(multi) = multi {
        Some(create_progress_bar(multi, None)?)
    } else {
        None
    };

    let base_path = args.output_path.clone();
    let mut handler = DtsDecodeHandler::default();
    handler.warp_mode = args.warp_mode;
    handler.bed_conform = args.bed_conform;
    handler.mono_prefix = args.mono_prefix.clone();
    let start_time = std::time::Instant::now();

    let decode = || -> Result<()> {
        let mut pcm = PcmReader::new(input)?;
        let format = pcm.format();
        let carrier =
            Carrier::new(format).map_err(|reason| anyhow::anyhow!("{NO_AURO} ({reason})"))?;
        let mut stage = PcmAuroStage::new(carrier);
        let mut sink = |msg| handler.handle_message(msg, &base_path, args.format, args.no_audio);
        let mut bytes = Vec::new();
        loop {
            let frames = pcm.read_frames(CHUNK_FRAMES, &mut bytes)?;
            if frames == 0 {
                break;
            }
            stage.push(&bytes, &mut sink)?;
            if let Some(pb) = &pb {
                pb.inc(1);
            }
        }
        stage.finish(&mut sink)?;
        handler.finalize()
    };
    if let Err(e) = decode() {
        if let Some(pb) = &pb {
            pb.finish_with_message("decode failed");
        }
        return Err(e);
    }

    finalize_progress_bar(
        &pb,
        None,
        handler.decoded_samples,
        handler.final_sample_rate,
        start_time,
    );
    log::info!("PCM decoding completed successfully");
    Ok(())
}

fn finalize_progress_bar(
    pb: &Option<indicatif::ProgressBar>,
    total_frames: Option<u64>,
    decoded_samples: u64,
    final_sample_rate: u32,
    start_time: std::time::Instant,
) {
    if let Some(pb) = pb {
        let elapsed = start_time.elapsed();
        let audio_duration_secs = decoded_samples as f64 / final_sample_rate as f64;
        let realtime_multiplier = audio_duration_secs / elapsed.as_secs_f64();
        let final_time_str = crate::timestamp::time_str(audio_duration_secs);

        if total_frames.is_some() {
            pb.set_style(
                ProgressStyle::with_template(
                    "{bar:40.cyan/blue} {pos}/{len} frames ({percent}%)\n{msg} | elapsed: {elapsed_precise}",
                )
                .unwrap_or_else(|_| ProgressStyle::default_bar()),
            );
        } else {
            pb.set_style(
                ProgressStyle::with_template(
                    "{spinner:.green} {pos} frames\n{msg} | elapsed: {elapsed_precise}",
                )
                .unwrap_or_else(|_| ProgressStyle::default_spinner()),
            );
        }

        pb.finish_with_message(format!(
            "speed: {realtime_multiplier:.1}x | timestamp: {final_time_str}"
        ));
    }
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
