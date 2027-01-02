<!-- SPDX-License-Identifier: Apache-2.0 -->

# The `harletty` CLI

Offline decoder for TrueHD, E-AC-3 JOC, DTS and IAMF bitstreams (IAMF in
builds with the `iamf` feature, see [IAMF](#iamf)), and for the Auro-3D
a lossless track carries as PCM (see [Auro-3D in PCM](#auro-3d-in-pcm)). It writes
Dolby Atmos master files — a `.atmos` presentation, its
`.atmos.metadata` object automation, and the `.atmos.audio` bed/object
interleave — or plain PCM when you ask for a downmix presentation.

## Where this comes from

**`harletty` is a fork of [`truehdd`](https://github.com/truehdd/truehdd)
by [Rainbaby](https://github.com/truehdd).** Not a tool that borrows its
decoder — a fork of the whole program. If you have used `truehdd`, you
are looking at it: same commands, same options, same output files.

Measured against upstream `23c9950`, the files with a shared lineage run
**5470 lines, of which 4655 — 85% — are byte-identical to upstream**:

| Part | Identical to upstream |
|---|---|
| `caf.rs`, `wav.rs`, `byteorder.rs`, `input.rs`, `truehdd-macros/` | 100% |
| `cli/command.rs` | 94% |
| `cli/decode/handler.rs` | 92% |
| `cli/info.rs` | 90% |
| `damf.rs` (the DAMF writer) | 79% |

So: the command structure, the DAMF master-set writer, the CAF and Wave64
writers, the `info` report and the proc macros behind it are Rainbaby's
work, carried here essentially unchanged. Everything this page documents
about `decode` and `info` describes their design.

What was added on this side is the routing for the two formats upstream
does not cover — E-AC-3 JOC and DTS/DTS:X, about 2250 lines
(`eac3_to_oamd.rs`, `dts_to_oamd.rs`, `codec_probe.rs` and their handler
and thread pairs) — plus decoder robustness work and the damaged-stream
handling described [below](#damaged-streams). IAMF input came later
(`iamf.rs`, `iamf_to_oamd.rs` and the IAMF handler), decoded through
iamf-rs as the bridge does.

The rename is not a claim of authorship. It exists because the binary
now accepts a superset of inputs and writes labels upstream does not, so
two binaries called `truehdd` on one `PATH` would be a miserable thing to
debug. Upstream is Apache-2.0; this fork is GPL-3.0-or-later, and the
code it took from upstream stays Apache-2.0 (see the README's License
section). See
[truehdd-fork-retirement.md](truehdd-fork-retirement.md) for the full
audit of what was ported, superseded or imported.

**If this tool is useful to you, go star
[`truehdd`](https://github.com/truehdd/truehdd).** That is where the hard
part was done.

## Relationship to the bridge

It is a **separate artifact**. The bridge is the runtime plugin that
plays audio; this is the batch tool that converts it. They share the
decoder crates, `conceal` (filling a gap a remux left in a stream and
smoothing a join where it repeated time) and `decode-session` (code both
need, holding neither side's machinery and no dependency), and nothing
else — the bridge does not link the CLI, cannot reach it, and does not
pay for its dependencies.
`scripts/check-crate-isolation.sh` asserts that in CI.

## Install

Download `harletty-cli-<version>-<system>.zip` from the
[releases page](https://github.com/harletty/harletty-bridge/releases)
and unzip it anywhere. It is a single self-contained binary (on macOS a
universal one, for Apple silicon and Intel).

Or build it:

```sh
cargo build --release -p harletty
./target/release/harletty --version
```

IAMF input is an opt-in feature, off by default like the bridge's: its Opus
decoding links the system libopus (found through `pkg-config`, or
`OPUS_LIB_DIR`), which the Windows and macOS release builds do not provide
yet. A build without it detects an IAMF stream and says so instead of
decoding it.

```sh
cargo build --release -p harletty --features iamf
```

## Commands

```
harletty [GLOBAL OPTIONS] <COMMAND>

  decode   Decode a stream into audio + Atmos master files
  info     Print stream information and exit
  taxonomy Print the label taxonomy version as JSON
  help     Print help for a command
```

### Global options

Accepted before or after the subcommand.

| Option | Values | Default | What it does |
|---|---|---|---|
| `--codec` | `auto`, `truehd`, `eac3`, `dts`, `iamf`, `wav` | `auto` | Input format. `auto` takes the earliest stream start that validates, with the same checks the bridge plugins' probes make: a TrueHD access unit whose major sync checksum holds, an E-AC-3 / AC-3 frame whose CRC holds, a DTS core frame followed by the next frame's sync word or an extension substream header whose CRC holds, an IA sequence header with a known primary profile; or the header of a RIFF/WAVE, RF64, BW64 or Sony Wave64 file (`wav`: integer PCM, see [Auro-3D in PCM](#auro-3d-in-pcm)). A sync word alone identifies nothing. The probe reads 8 KiB, and reads on, up to 24,580 bytes (24 KiB, plus the 4-byte sync word that must follow the largest DTS core frame), while nothing in what it holds has validated: a pipe that stays open must deliver that much, or end, before detection answers. At one offset, should two checks both hold, IAMF wins, then TrueHD, DTS and E-AC-3. Override it when no start validates there: a stream cut shorter than one frame, no whole frame the decoder takes in that window, or an IAMF primary profile the decoder does not know. |
| `--loglevel` | `off`, `error`, `warn`, `info`, `debug`, `trace` | `info` | `warn` is the useful floor: it still surfaces the timeline warning described under [Damaged streams](#damaged-streams). |
| `--log-format` | `plain`, `json` | `plain` | `json` emits one structured record per line, for scripted callers. |
| `--strict` | flag | off | Treat warnings as fatal and stop at the first one. Use it to *audit* a stream, not to convert it — a normal Blu-ray rip trips warnings that do not affect the output. |
| `--progress` | flag | off | Progress bars on stderr. |

### `decode`

```sh
harletty decode [OPTIONS] <INPUT>
```

`<INPUT>` is a file, or `-` to read stdin. A `wav` input must carry
Auro-3D; any other is refused (see [Auro-3D in PCM](#auro-3d-in-pcm)).

| Option | Values | Default | What it does |
|---|---|---|---|
| `--output-path <PATH>` | path prefix | *(none)* | Base name for the outputs — extensions are appended, so `--output-path out` writes `out.atmos`, `out.atmos.audio`, … With no `--output-path`, the stream is decoded and validated but nothing is written. |
| `--format` | `caf`, `pcm`, `w64`, `f32le` | `caf` | Audio output. `pcm` is raw 24-bit little-endian, `w64` is Wave64 with a `.wav` extension. [Float PCM](#float-pcm) is available for TrueHD presentations 0–2 only. |
| `--no-audio` | flag | off | Skip the audio file; still write `.atmos` and `.atmos.metadata`. Much faster when you only want the object automation. |
| `--presentation <0-3>` | index | `3` | Which TrueHD presentation to decode. `3` is the 16-channel Atmos presentation; `0`–`2` are the stereo/5.1/7.1 downmixes carried in the same stream. **TrueHD only** — silently ignored for E-AC-3, DTS and IAMF, which have no equivalent. |
| `--bed-conform` | flag | off | Keep the bed to what an Atmos bed can hold. TrueHD: declare a 7.1.2 bed. DTS:X, Auro-3D and IAMF: the corner heights (and wides) leave the bed for static objects at their speaker positions, so the master set can feed an Atmos encoder. |
| `--mono-prefix PREFIX` | path | — | Write the audio as one mono 24-bit RIFF WAV per channel, `PREFIX_<n>.wav` with n from 0 in the order of the interleaved CAF file (a master set's bed, then its objects), instead of one interleaved file; `.atmos` and `.atmos.metadata` are written as usual, and the header still names the interleaved file, which is not written. For a front end that would otherwise de-interleave the CAF itself. Not combinable with `--bed-conform` on TrueHD. |
| `--metadata-payloads <FILE>` | path | *(none)* | Write every object-metadata payload of the stream as it was sent, repeated ones included, with its position in the decoded audio. See [Metadata payloads](#metadata-payloads). **TrueHD and E-AC-3 only**; refused for DTS, IAMF and PCM, which have no such payload. Works without `--output-path`. |
| `--dynamic-range` | flag | off | Write the gains of the dynamic range control into the `--metadata-payloads` file as well. See [Metadata payloads](#metadata-payloads). |
| `--bit-depth` | flag | off | Print the word length the samples use as one line of JSON on stdout, at the end. See [Bit depth](#bit-depth). **TrueHD only**; refused for the others. |
| `--no-fold-render` | flag | off | DTS:X only. An object record without reference rows says the encoder rendered the object into the bed from its position; that fold is normally recomputed and subtracted, so the object plays at its position and leaves the bed. With this flag the object falls to the fold estimate (or stays in the bed, muted, with `--no-fold-estimate`). |
| `--no-fold-estimate` | flag | off | DTS:X only. A waveform whose bed fold is still unknown (not stated, and not recomputed from its position) is normally given a fold estimated from the bed's audio, so it plays at its position and leaves the bed. With this flag it stays in the bed and its own channel is muted. |
| `--warp-mode` | `normal`, `warping`, `prologiciix`, `loro` | *(from stream)* | Downmix warp mode to declare when the metadata does not carry one. |
| `--no-estimate-progress` | flag | off | Skip the pre-pass that counts frames for the progress bar. Automatic for stdin, which cannot be pre-scanned. |
| `--threads <N>` | count | `1` | Decode on this many threads, 256 at most, `0` for one per core, whatever the codec. A TrueHD, DTS or E-AC-3 stream is cut into runs decoded side by side, as an Auro-3D carrier is to be unfolded; of an IAMF stream, the packets are decoded side by side (FLAC and PCM ones, and for Opus as many as the mix has substreams; AAC ones are not) and rendered on one thread. The output is the same as on one thread, and so is the log, but for TrueHD's warnings and errors: they may come in another order, count access units from the start of a run, or repeat fewer times. `--strict` always decodes on one thread. Memory grows with the count: usually up to about 300 MB at 16 threads. |

### `info`

```sh
harletty info <INPUT>
```

Prints the stream configuration and exits without decoding audio. The
report is shaped per codec — TrueHD lists its presentations, E-AC-3
reports the frame's own configuration.

TrueHD:

```
TrueHD Stream Information
=========================

Stream Information
  Format Sync               F8726FBA
  Sampling rate             48000 Hz
  Peak data rate            8412 kbps
  Number of substreams      4
  Dolby Atmos               true

Presentation Information
  Presentation 0
    Number of channels      2
    Presentation type       Downmix of presentation 1
  …
```

E-AC-3:

```
Codec        : EAC3 (Dolby Digital Plus)
Bitstream ID : 16
Frame type   : independent
Sample rate  : 48000 Hz
Channel mode : 5 ch + LFE
OAMD         : yes
JOC          : yes
Frames seen  : 47
```

DTS (a file or a pipe: `ffmpeg … -c copy -f dts - | harletty info -`),
read for at most twenty seconds, usually far less:

```
Codec        : DTS-HD MA
Channels     : 8
Sample rate  : 48000 Hz
Spatial      : DTS:X-7.1.4+5 (ObjectsD4: 5 objects, 4 fixed heights)
Frames seen  : 33 (0.4 s)
```

`Spatial` names the presentation the way `decode` labels the master set
(`DTS:X-7.1.4`, `DTS:X-7.1.4+2`, `Auro-3D-13.1 (7.1_5H_1T carried in
7.1)`, …), or `none` for a track that carries neither.

PCM (a WAV, see [Auro-3D in PCM](#auro-3d-in-pcm)), read until the carrier
verdict is in:

```
Codec        : PCM
Channels     : 8
Sample rate  : 48000 Hz
Bit depth    : 24
Spatial      : Auro-3D-13.1 (7.1_5H_1T carried in 7.1)
Frames seen  : 4096 (0.1 s)
```

(`Frames seen` counts sample frames here, not codec frames.)

IAMF, from the sequence header, the descriptors and the first temporal
unit that decodes:

```
Codec        : IAMF (FLAC)
Profile      : advanced-2 (additional: advanced-2)
Mix          : 2
Elements     : 21
Objects      : 20
Bed          : LFE
Sample rate  : 48000 Hz
Units seen   : 1
```

#### Machine-readable info

```sh
harletty info --json [--max-seconds SECONDS] <INPUT>
harletty taxonomy
```

`--json` prints one JSON object on one line of stdout instead of the
report; logs stay on stderr (`--loglevel off` silences them). It is the
form a catalogue asks for, so that the decoders and the label set live
here alone. `--max-seconds` stops the read after about that much audio,
whatever the codec: the DTS report stops on its own within twenty seconds
(give it at least two, the time a plain track takes to be called plain,
which holds for PCM as well: it stops once Auro-3D is found, or after about
two seconds without it); IAMF stops at its first decoded temporal unit; TrueHD and E-AC-3
otherwise read the whole input. `taxonomy` prints the
version fields alone, so a caller knows which label set a binary speaks
before probing anything.

| Field | Meaning |
|---|---|
| `schema` | Shape of the object. Bumped only when a field is removed or changes meaning; a field added keeps it. |
| `harletty`, `build` | Crate version, and the build line `harletty --version` prints after the name: the crate version, then `git describe` (a bare commit hash in a build without tags), library version and timestamp. |
| `taxonomy` | The set of strings `spatial.label` can carry. Bumped whenever a label is added or renamed. |
| `codec` | `TrueHD`, `EAC3`, `DTS` (core only), `DTS-HD HRA` (core + XXCH, with its DTS:X extension when it carries one), `DTS-HD MA`, `IAMF` or `PCM`; `null` when no frame was found, with `error` saying why. An IAMF stream read by a build without the `iamf` feature reports `IAMF`, the profiles of its sequence header, and an `error` saying the build cannot decode it. The header is the one `--codec auto` identified the stream by: the first, in the probe's window, that the shared check validates (a well-formed header whose primary profile the decoder knows). With `--codec iamf`, it is the first such header in that window, and there is no `iamf` object when there is none. A WAV that is not integer PCM reports `null` and an `error` saying so. |
| `channels`, `sample_rate` | The compatible bed. TrueHD: the highest channel-based presentation. IAMF: the bed of the master set `decode` writes (1 for an LFE-only element, 12 for 7.1.4, 0 for objects alone). |
| `spatial` | `null` for a plain track. Otherwise `label` (the `sourceCodec` `decode` writes), `kind` (`atmos`, `joc`, `dtsx`, `auro`, `iamf`), `objects` and `fixed` (waveform counts when the presentation states them), `experimental`, and for DTS:X the decoder's `presentation` name. An IAMF track is spatial when it carries objects or a bed with heights. |
| `truehd` | `max_presentation`, `atmos`, `substreams`; with `--bit-depth`, `bit_depth`: see [Bit depth](#bit-depth). |
| `eac3` | `oamd`, `joc`, `spx` (Spectral Extension seen in use within the bound; measured only here, it takes a decode), `bitstream_id`. |
| `auro` | `carrier` and `original` layouts (DTS-HD MA and PCM input). |
| `iamf` | `profile` and `additional_profile` (`simple`, `base`, `base-enhanced`, `base-advanced`, `advanced-1`, `advanced-2`), `codec` (`FLAC`, `Opus`, `AAC`, `PCM`), `mix` (the mix presentation decoded), `elements` and `objects` in it; all but the profiles `null` in a build without the `iamf` feature. |
| `signature` | TrueHD only, and only when this machine has a key: see "Checking a stream's signature". `state` is `verified`, `mismatch`, `unsigned`, `absent` or `unchecked`; `units`, `frames`, `checked`, `verified`, `mismatched`, `sync_checked` and `sync_verified` are the counts behind it. |
| `frames_seen`, `seconds_seen` | How much was read before the report settled or the bound was reached. |

```json
{"schema":1,"harletty":"0.7.4","build":"…","taxonomy":1,"codec":"DTS-HD MA",
 "channels":8,"sample_rate":48000,
 "spatial":{"label":"DTS:X-7.1.4+3","kind":"dtsx","objects":3,"fixed":4,
            "experimental":true,"presentation":"ObjectsD0"},
 "frames_seen":1,"seconds_seen":0.0106}
```

#### Bit depth

```sh
harletty info --json --bit-depth [--max-seconds SECONDS] <INPUT>
harletty decode --bit-depth [OPTIONS] <INPUT>
```

A TrueHD stream does not state its word length. Its major sync has no field
for it (the 24 bits other tools report is the width of the container), and the
quantiser steps its blocks declare only bound it from above. The samples say
it: a track whose low four bits are always zero is a 20-bit one. It can change
within a stream.

`--bit-depth` measures it on the decoded samples, all channels together, in
windows of one second. `info` measures the highest presentation and puts the
object in the report's `truehd` block; `decode` measures the presentation it
decodes and prints the object alone, on one line of stdout.

```json
{"min":16,"max":20,"main":20,"windows":{"16":3,"20":57},"silent":2}
```

| Field | Meaning |
|---|---|
| `min`, `max` | The shortest and longest word length of a window; `null` when all was silent, or when nothing could be decoded (`silent` is 0 then). |
| `main` | The most common one, the longer of two equally common. |
| `windows` | How many windows had each word length. |
| `silent` | Windows with fewer than 64 non-zero samples, which say nothing. The silence `decode` writes for audio it could not decode is not counted. |

An unfinished last window only counts when nothing but silence came before it. The measure takes a decode of all that is read: without
`--max-seconds`, `info` decodes the whole stream. For the other codecs, `info`
ignores the option and `decode` refuses it.

#### Checking a stream's signature

```sh
harletty [--config PATH] info [--no-signature] <INPUT>
```

A TrueHD stream's object metadata travels in Evolution frames, and each
frame closes with a protection word: the leading byte of a keyed digest
over the access unit that carries it. Given the key, `info` recomputes
every one of them and says whether they check out — in the report's
`Signature` line and in `--json`'s `signature` object:

| `state` | What it means |
|---|---|
| `verified` | No word failed in a unit without a major sync, and at least one word is the digest the key produces: the stream came out of an encoder holding that key and has not been re-encoded since. |
| `mismatch` | A word in a unit without a major sync is not the key's digest: something was rewritten after signing, or another key signed it. |
| `unsigned` | Evolution frames were read and none carried a word. Whatever wrote the stream did not sign it; a remux does not strip one. |
| `absent` | No Evolution frame was read: a stream without object metadata, or a read too short to reach the first one — they come about one access unit in forty. Nothing could have been signed. |
| `unchecked` | No key on this machine, or `--no-signature`. Not a verdict on the stream. |

The key is not part of this repository, which neither distributes one nor
helps anyone obtain one. It is read from a local settings file — the
path given by `--config`, else `$HARLETTY_CONFIG`, else
`$XDG_CONFIG_HOME/harletty/config.yaml` or `~/.config/harletty/config.yaml`,
and failing all of those the same two paths under `harlettizer/`, since the
encoder there reads the same key from the same field:

```yaml
# ~/.config/harletty/config.yaml — local to this machine, mode 600.
evolution_key: "0001…"   # hexadecimal
```

Words carried in an access unit that also carries a major sync are counted
apart (`sync_checked`, `sync_verified`) and a failure among them does not
decide the verdict. Measured across a library of commercial discs: every
word in a unit without a major sync verified, in every title, while the
words in major-sync units verified in some titles and failed in others — all
of them in one, a few in another. Whether a tool rewrote those headers after
encoding or the digest covers them differently is not established; either
way, such a failure next to thousands of units that verify is no evidence of
a re-encode. A match in a major-sync unit still counts, since no digest can
be produced without the key.

Two bounds on what a verdict is worth. Each digest covers only the access
unit carrying the frame, and about one access unit in forty carries one, so
`verified` speaks for the metadata and the encoder that wrote it, not for
every sample. And the counts are over what was read: with `--max-seconds`
the verdict is about the head of the stream. Checking also means parsing
every access unit rather than the first few — about seven times what a
whole-file report costs otherwise — which `--no-signature` turns off.

## Output files

What lands on disk depends on whether the result is object audio.

**Atmos** (presentation 3 with objects present, or E-AC-3 JOC, or DTS:X,
or IAMF whatever it carries) — a DAMF master set, which is what Resolve, Pro Tools and the Dolby
Reference Player consume:

| File | Contents |
|---|---|
| `<base>.atmos` | The presentation: channel/object declarations, trims, frame rate, and the names of the other two files. |
| `<base>.atmos.metadata` | Per-event object automation, timestamped in samples. |
| `<base>.atmos.audio` | Interleaved bed + object audio, CAF. |

An E-AC-3 JOC stream carries a 5.1 or 7.1 core and what turns it into
objects. The audio file holds the elements the object metadata describes, in
its order: usually the LFE, then the objects. The other channels of the core
are left out. They are the downmix of the objects, no element of the
programme, and played beside them they would double it.

Releases up to v0.10.0 wrote those channels too, ahead of the others. A build
from `main` made after that release may already leave them out and still
report 0.10.0, so do not go by the version. `.atmos` declares the same bed
channels and objects either way: audio with more channels, or a set with more
mono files, than it declares holds the core channels or files of an old set.
With `--mono-prefix`, decoding such a stream again under the prefix of an
older decode replaces only the files that still have a channel. The last ones
of the old set stay beside the new set: with 16 elements where there were 21
channels, `PREFIX_16.wav` to `PREFIX_20.wav` are old audio that
`.atmos.metadata` does not describe. Choose a new prefix, or delete the old
set first. A script that skipped the core channels must stop doing so.

**Non-Atmos** (presentation 0–2, or a stream with no objects) — a single
audio file named from `--format`, either `<base>.caf`, `<base>.pcm`,
`<base>.wav` or `<base>.f32le`.

Atmos masters require CAF. Presentation 3 forces CAF for integer formats
and rejects `f32le`.

No output is written over the input or over another output of the same decode,
whatever name or link leads there: the decode ends with an error when it comes
to create that file, and what it held is left as it was. Files left by an
earlier decode are replaced.

### Channel layout of a CAF file

A plain CAF file names the speaker of each channel, in the order the samples
are in. That order is the decoder's and depends on the codec: a 5.1 file is
normally L R C LFE Ls Rs from TrueHD and DTS, L C R Ls Rs LFE from AC-3 and
E-AC-3. Read the layout rather than assume one from the number of channels.

- A **2.1** file is L R LFE, a 3.1 one L R C LFE (DTS) or L C R LFE (AC-3).
- `.atmos.audio` states a layout only when its channels are all speakers, and,
  for DTS, E-AC-3 and IAMF, when there are 1 to 6 or 8 of them. Where objects
  follow the bed it states none: `.atmos` says what each channel is.
- No layout is stated either for a TrueHD presentation with top side speakers,
  which CoreAudio has no name for, or for an AC-3 or E-AC-3 dual mono programme
  with an LFE.
- Three kinds of file have the usual layout for their number of channels,
  which is a guess: an AC-3 or E-AC-3 dual mono programme without LFE (left and
  right for programmes 1 and 2), an AC-3 or E-AC-3 stream of which nothing
  decoded, a TrueHD or MLP presentation that is not Atmos and reports no
  speakers.
- Where no standard tag has the order of the channels, they are described one by
  one, a side and a rear pair under the names CoreAudio gives those of a WAV
  file: `LeftSurroundDirect` and `RightSurroundDirect` for the sides,
  `LeftSurround` and `RightSurround` for the rear. A rear pair without a side
  one is the surround pair of a 5.1.

Up to 0.10.0 an AC-3, E-AC-3, DTS or IAMF file had the usual layout for its
number of channels, whatever they were: a 2.1 read as L R C, and every channel
of an AC-3 5.1 but the left had the name of another. Where one of these names
changed, the order of the samples did not.

**Changed names for TrueHD.** Up to 0.10.0 a TrueHD file with a rear pair in an
order no standard tag has (a bed-only 7.1.4 programme, for example) named that
pair `RearSurroundLeft` and `RearSurroundRight`, and the sides `LeftSurround`
and `RightSurround`. ffmpeg (n9.1) does not know the first two: it opened such a
file and refused to convert it. A reader that relies on those labels finds
other names now: the rear pair has the ones the sides had. An ordinary 7.1 has a
tag and is the same file as before.

A Wave64 file has a channel mask only where it is [a DTS track with a rear
centre](#the-rear-centre-of-a-dts-track). One of an AC-3 or E-AC-3 track keeps
the decoder's order, which is not that of a WAV file (L R C LFE Ls Rs for 5.1),
and nothing in it says so.

### Metadata payloads

`.atmos.metadata` states what changes from one payload to the next. A
payload that repeats the one before it leaves no event, although it restarts
the ramp, and the exact codes, further update blocks and elements the text
has no field for are not in it. A tool that must reproduce the source's
metadata reads the payloads themselves:

```sh
harletty decode --no-audio --metadata-payloads payloads.jsonl movie.thd
```

The file is JSON Lines: one JSON object per line, a header first, then one
line per payload in stream order.

```json
{"format":"harletty-object-metadata-payloads","version":1,"codec":"TrueHD","sample_rate":48000,"dialogue_level":-27}
{"sample":0,"payload":"1784…"}
{"sample":1536,"payload":"1784…"}
```

| Field | Meaning |
|---|---|
| `format`, `version` | Always these. `version` changes when a field is removed or changes meaning; a field added keeps it. |
| `codec` | `TrueHD` or `EAC3`, as `info --json` names them. |
| `sample_rate` | Of the decoded audio, in Hz. |
| `dialogue_level` | The level in dB, from -31 to -1, that the stream states for its dialogue (dialogue normalization) where the first payload of the file is. A later change is not told. For TrueHD, that of the presentation with the objects, whatever `--presentation` says. Not there when the stream states none there, whatever it stated before; for E-AC-3, 0 counts as -31, as its standard says. Added after 0.10.0. |
| `sample` | The sample of the decoded audio the payload's own sample offset counts from. That internal offset is not included, nor is the offset of an update block, 32 samples times its `block_offset_factor`: an update applies at `sample` plus both. `samplePos` in the text is that sum, taken with the first update block. The offset the container gives the payload is included, and for E-AC-3 the 1473 samples by which the decoded audio runs late. Not always increasing: a payload can carry an offset past the start of the next one, and at a join that repeats time the new stream's payload is dated where the repeated time starts. |
| `payload` | The bytes of the payload (id 11 of the Evolution frame or EMDF container), in lowercase hexadecimal. |

With `--dynamic-range`, other lines stand between them, one per gain that the
stream states. The first of these is from a TrueHD stream, the other two are
from an E-AC-3 stream:

```json
{"sample":5120,"gain":"line","octaves":[-18,64],"ramp":5120}
{"sample":1217,"gain":"line","factor":[400,512],"ramp":256}
{"sample":1217,"gain":"rf","factor":[2176,4096],"ramp":256}
```

| Field | Meaning |
|---|---|
| `sample` | The sample of the decoded audio from which it applies. |
| `gain` | `line`, or `rf` for the stronger control of the RF mode. |
| `octaves` | TrueHD: the code as sent, and how many make a factor of two: the gain is 2^(-18/64). |
| `factor` | E-AC-3: the gain itself, 400/512. The word sent is a small floating-point number, and this is its exact value. |
| `ramp` | The samples that the gain takes to get there. |

The decoded audio is the same: nothing is applied.

- TrueHD: they are those of the highest substream that states any, up to
  `--presentation`. A gain in force is not repeated at the start of a new segment.
  Those of an access unit that is dropped at a seamless branch apply from the next one.
- E-AC-3: one line per block whose gain is not that of the block before. The
  ramp is the overlap of two blocks, in which a decoder that applies the gains
  goes from one to the other. `sample` includes the 1217 samples by which the
  audio of objects runs late. An access unit without a gain for the RF mode has
  that of the line mode there, once one before it has stated one. Of a pair with a dependent
  substream, the gains are those of the dependent; of dual mono, those of the
  first programme. An access unit without objects gives its gains as well.

What is written:

- Every payload of every access unit that decodes, including one the parser
  cannot read, and whatever `--presentation` says for TrueHD. For E-AC-3,
  those of the access units decoded as objects, which are the ones the text
  is made from.
- Not those of an access unit replaced with silence (see
  [Damaged streams](#damaged-streams)): it is damaged, and the text has
  nothing for it either.
- Payloads the text cannot express (several update blocks, several object
  elements, no bed or several, ISF objects). With this option the decode goes
  on to the end, the text stops at that payload, and the command still ends
  with an error if `--output-path` asked for the text. With `--strict` the decode ends there, with or without
  `--output-path` and whatever the presentation: the refused payload is the
  last one written. Without this option such a payload ends the decode with an
  error (for TrueHD in presentation 3, `--output-path` given or not; for
  E-AC-3 when text is written), except in an E-AC-3 stream when it has
  exactly one bed and no ISF object: the text then keeps the first update
  block of the first object element, without saying so. Of several object
  elements in a TrueHD payload it likewise keeps the last.
- No `.atmos` header is written from an E-AC-3 payload with ISF objects: it
  cannot name them, and would describe fewer elements than the audio has
  channels.

If the stream itself fails to decode, that error is the one reported, and the
file holds only what came before it.

`FILE` cannot be the input or another output of the same decode, under any
name: see [Output files](#output-files).

A TrueHD stream whose substream configuration changes is written in segments,
each with its own set of files named after the access unit it starts at. The
payloads follow: `payloads.jsonl`, then `payloads_<n>.jsonl` with the same
`<n>` as `<base>_<n>.atmos.metadata`, each with its header and `sample`
counted from the start of its segment, as the text is. A segment without
payloads has a file with only the header.

### Float PCM

A TrueHD downmix can exceed the signed 24-bit range. The integer outputs
keep the low 24 bits, which can reverse the sign of a peak. Use
`--format f32le` to preserve those peaks at their original level.

```sh
harletty decode input.thd --presentation 1 --format f32le --output-path mix
```

`mix.f32le` contains headerless interleaved IEEE 754 little-endian floats
in decoder channel order. Each sample is divided by 8,388,608. Values can
exceed ±1. Leave headroom before playback or conversion to integer PCM.
At a splice the usual overlap smoothing or gap interpolation still applies.
These repairs retain headroom up to ±2 in the float file.
Specify the actual sample rate and channel order when importing the file.
For a 48 kHz mix in L, R, C, LFE, Ls, Rs order, this wraps it as float WAV.

```sh
ffmpeg -f f32le -ar 48000 -ch_layout '5.1(side)' -i mix.f32le -c:a pcm_f32le -rf64 auto mix.wav
```

Select TrueHD presentation 0, 1 or 2 and supply `--output-path`.
The CLI rejects `--mono-prefix` and `--no-audio` with this format.

## Recipes

**Straight conversion.**

```sh
harletty --progress decode --output-path "movie" movie.thd
```

**Out of a container, without a temporary file.** `harletty` reads
stdin, so pipe ffmpeg into it:

```sh
ffmpeg -i movie.mkv -map 0:a:0 -c copy -f truehd - \
  | harletty --progress decode - --output-path "movie"
```

**Object automation only**, skipping the (much larger, much slower)
audio member:

```sh
harletty --loglevel error decode --no-audio --output-path "movie" movie.thd
```

**A stereo downmix as a plain wav**, from the same stream:

```sh
harletty decode --presentation 0 --format w64 --output-path "movie-stereo" movie.thd
```

**Machine-readable logs** for a batch runner:

```sh
harletty --log-format json --loglevel warn decode - --output-path "$base" < stream.thd
```

## Damaged streams

Real rips are not always clean — seamless-branching titles in particular
stitch segments together in ways that leave malformed access units at the
joins.

For single-substream mono and stereo TrueHD, normal playback and
`harletty decode` can accept a prediction error one bit wider than the
reconstructed sample, or a zero-precision FIR filter with one null tap.
The decoder warns when it uses this tolerance. It keeps the full prediction
error and checks the reconstructed sample before mixing. No gain adjustment
or clipping is applied. Use `--strict` to reject these encodings.

By default `harletty` recovers instead of aborting: on a parse failure it
resets and resumes at the next major sync, and the access units it could
not decode are **replaced with silence of the same duration** rather than
dropped. Dropping them would shorten the output and slide everything
after the damage earlier against the picture — permanently, and
cumulatively at every damaged join.

A run that had to do this says so at `warn`:

```
WARN 17 access units could not be decoded and were replaced with silence
     (680 samples, 14 ms). Output length is preserved; audio stays aligned
     with the source timeline.
```

Read that as: the output is no longer bit-exact to the source across
those 14 ms, but it is still in sync. If you would rather the run failed
loudly than substituted anything, use `--strict`.

An E-AC-3 output keeps **one channel layout** through the damage, the one
of the first frame that decoded. In a JOC stream an access unit that
fails to decode is silence in every channel of the `.atmos.audio`, and
one that decodes without its objects is silent but for the LFE, if it has
one: the file has no channel for the rest of its bed. A warning says so,
and another at the end gives the number of samples concerned. The number of
channels is that of the elements the first object metadata describes,
whatever number of objects its access unit decodes to: a missing one is
silent, one too many is dropped, with a warning. In a plain bed file, a
channel the file has no place for (the back pair of a 7.1 frame in a 5.1
file) is dropped, with a warning. The one case where the file changes is a
stream that starts as a plain bed and carries objects later: the
`.atmos.audio` then starts with the LFE of that bed, if it has one, and
silent objects, so the master set covers the stream from its first sample.
The bed file
(`<base>.caf`, `.pcm` or `.wav`) stays beside it with the whole bed; with
`--mono-prefix` the master set takes the names of its files, and the
full-band channels of that bed are dropped, with a warning.

A DTS output keeps one layout the same way. A frame whose extension
substream is missing or fails to decode comes out of the core as 5.1, and
is written into the 7.1.4 (+ objects) master set with each channel under
the speaker it is named for, the heights and objects silent for it; a
frame with another presentation has its objects placed by rank, and no
event is written for an object the master set does not name. A plain
bed head followed by DTS:X is rewritten as the head of the
`.atmos.audio`, every channel in its place. (A frame the core decoder rejects as well
is dropped, with a warning, rather than replaced with silence: the DTS
path does not substitute.)

An IAMF temporal unit that fails to decode is dropped with the units the
decoder held, and decoding resumes at the next one: the output is that
much shorter, and a run that had to do this says how many errors it met
at `warn`. Use `--strict` to fail instead.

Errors at the *extractor* level — where framing itself is lost and the
decoder resynchronises — are not compensated this way, because the number
of access units that went by is unknowable. They remain a possible source
of drift.

## Auro-3D in PCM

Auro-3D's height layer lives in the low bits of 24-bit PCM, so any lossless
source an ffmpeg can decode bit-exactly (FLAC, LPCM, TrueHD without Atmos)
can carry it, not only DTS-HD MA. `--codec wav` (or `auto`, which
recognises the header) reads such PCM from a WAV and runs it through the
same Auro-3D detection and unfold as a DTS-HD MA track:

```sh
ffmpeg -i film.flac -c:a pcm_s24le -f wav - \
  | harletty --codec wav decode --bed-conform - --output-path film
```

- **Input** is a file or `-`, in RIFF/WAVE, RF64, BW64 or Sony Wave64, as
  integer PCM (`WAVE_FORMAT_PCM`, or `WAVE_FORMAT_EXTENSIBLE` with the PCM
  sub-format). Only 24-bit PCM can be Auro-3D; other depths are read but
  never are. ffmpeg writing to a pipe leaves the sizes of the header and of
  `data` as placeholders (0 or `0xFFFFFFFF`): the data then runs to the end
  of the input. Data that ends before the length its header declares, or
  inside a sample frame, is a cut-short input and an error, not a shorter
  master set.
- **Detection** looks at the first 16 kibisamples or so (the hold limit of
  the DTS stage, rounded up to a 4096-sample read): a carrier that has not
  declared itself by then is none, for `info` and `decode` alike, so `info`
  never reports a carrier that `decode` would refuse.
- **Channel order** comes from the extensible channel mask. A file without
  one (or whose mask names another number of channels) takes the WAV default
  order of its channel count: 6 is 5.1 (FL FR FC LFE BL BR) and 8 is 7.1
  (FL FR FC LFE BL BR SL SR); other counts have no known order and are never
  Auro-3D. On a 7.1 carrier the side pair is the Auro bed's surround pair
  and the back pair its rear pair, as the DTS path reads a 7.1 track; on a
  5.1 one the single pair is the surround pair, back or side.
- **`decode`** writes exactly the master set the DTS path writes for the same
  audio: the same labels (`Auro-3D-13.1`, …), bed, static objects and
  `--bed-conform` handling. With `--threads` the unfolding runs on several
  threads, as it does for DTS. A PCM input without Auro-3D is an input error
  (exit code 1: `no Auro-3D found in the PCM input`), and nothing is
  written.
- **`info`** reports `codec` `PCM`, its channels and sample rate, and for a
  carrier the `Auro-3D-*` label with the `auro` object, `spatial` being
  `null` for a plain track.

**Bit-exactness.** The side channel does not survive a resampler, a dither,
a gain, a downmix or anything else that touches the samples. The front end
must decode to the carrier's own sample rate and channel layout, as 24-bit
integers, and leave dynamic range control off: for TrueHD that is
`-drc_scale 0`. A decoder that cannot be made exact shows as `no Auro-3D
found`, not as damaged audio.

The same audio decoded by ffmpeg and by this binary's own DTS decoder
differs only in the first 512 samples (the first DTS-HD frame, which the two
decoders treat differently at the start of a stream); the rest of the master
set is identical.

## IAMF

An IAMF input is a standalone OBU stream: an IA sequence header, its
descriptors, then temporal units, with or without temporal delimiters (a
stream read back from Matroska carries none). `auto` recognises it by the
sequence header it opens with; stdin works as for the other codecs. It is
decoded with the same iamf-rs build, the same settings and the same
coordinate conventions as the bridge, into a master set labelled
`sourceCodec: IAMF`:

- **Objects** (IAMF v2.0) are the master set's objects, IDs from 10 in mix
  order, with their PCM as the decoder hands it out. Their gain is unity: an
  encoder such as harlettizer bakes each object's gain into its PCM, and the
  decoder applies the mix gains.
- **The other elements** — an LFE-only element (expanded layout 0), a v1.1
  channel bed, ambisonics — are rendered to BS.2051 System J (7.1.4) and
  become the bed, as far as they reach into it: an LFE element is a bed of
  one LFE, a 7.1.4 element a 7.1.4 bed (its heights as `Lfh`/`Rfh`/`Lrh`/`Rrh`,
  or static objects with `--bed-conform`), a 5.1 element L, R, C, LFE and the
  rear surrounds, where its ±110° surrounds render. A stream without
  objects is a bed-only master set.
- **Positions** are evaluated by the decoder every 256 samples and written
  as moves: a run at constant speed is one event ramping to where it ends
  (at most 2048 samples long), a turn or a stop ends it, and a static object
  is stated once. Read back, the events give the positions the decoder
  evaluated. Cartesian positions are taken as they are; polar ones are
  converted on the sphere (azimuth positive to the left), as the bridge does.
- **Length** is what the decoder hands out, with the stream's trims applied;
  the sample rate is the codec config's.

ffmpeg does not demux `A_IAMF` from Matroska today, so `-f iamf` out of an
`.mka` does not work; read the track's CodecPrivate and blocks back into a
standalone stream instead (Omniphony's `scripts/iamf2mka.py --extract`).

## The rear centre of a DTS track

A DTS track can have a single channel behind the listener: a 6.1 track, a
4.0 one (L, R, C and it), a 2/1 or 3/1 core, an Auro-3D 6.0 or 6.1 original.
It is written like every other channel.

- **A plain file** (no spatial extension) has it as a channel of its own,
  named as the rear centre. A CAF file, raw PCM and `--mono-prefix` have it
  after the other channels (L R C LFE Ls Rs Cs for 6.1); the CAF channel
  layout says so. A Wave64 file has a channel mask, whose order puts it
  before the side surrounds (L R C LFE Cs Ls Rs, mask `0x70F`): the order
  ffmpeg decodes such a track in. Files without a rear centre have no mask.
- **A master set** has it as a static object behind the listener at ear
  level (`[0, -1, 0]`), after the other objects, since the bed metadata has
  no name for it. `--bed-conform` changes nothing to that.

The channels of a DTS-HD track beyond the 7.1 set (wides, heights coded as
plain channels) and the second top of an Auro-3D `_2T` layout still have no
place in any output. They are dropped, with a warning that says how many.

Two cases have no channel for it. The extra rear channel of a DTS-ES core
that has no lossless extension is not decoded: its sound stays in the
surround pair, which carries it for 5.1 decoders. And a file keeps the
channels of the frame it was opened for: a 6.1 track whose first frame has
only its 5.1 core gives a 5.1 file, with a warning, unless a spatial
extension makes it a master set.

Up to 0.10.0 the rear centre was dropped from every one of these outputs: a
6.1 track gave a 5.1 file, a 4.0 one a file of L, R and C.

## Known limitations

- **DTS:X objects are positioned from the stream's own metadata**, frame
  by frame, so an object that moves in the mix moves in the master set;
  the fixed heights become bed channels. The private metadata is read
  from corpus evidence rather than a specification, so the alternate
  profiles (D0, D1, D3, D4, 5.1+1, 7.1.4+3) are reported as experimental. A
  object whose bed fold the stream does not state was rendered into the
  bed by the encoder from its position; that render is recomputed and
  removed (see `--no-fold-render`). Whatever is still unknown has its fold
  estimated from the bed's audio (see `--no-fold-estimate`), so it plays on
  its own track and leaves the bed.
- **Auro-3D is unfolded, not decoded bit-exactly.** A DTS-HD MA track (or
  PCM, see [Auro-3D in PCM](#auro-3d-in-pcm)) that carries an Auro-Codec side channel in its low bits is recognised
  and unfolded into the layout it was encoded from: a `7.1_5H_1T` carrier
  becomes a 13.1 master set (bed plus four corner heights, with the centre
  height and the top as static objects, since OAMD has no names for
  them; a rear centre is one too, see
  [above](#the-rear-centre-of-a-dts-track)). The unfold follows the codec's own arithmetic, whose outputs
  are "virtually lossless" by design: expect the restored channels to sit
  about 50 dB below the signal in error, not to match a master bit for
  bit. The label is `Auro-3D-<count>` (`Auro-3D-13.1`, `-11.1`, `-10.1`,
  `-9.1`, or `Auro-3D` for other layouts).
- **`--presentation` is TrueHD-only** and is accepted-then-ignored for
  the other codecs rather than rejected.
- **IAMF needs a build with the `iamf` feature**, which the release
  archives do not have yet (libopus). Binaural and expanded loudspeaker
  layouts other than the LFE are refused by the decoder, and an IAMF
  object's position is only known every 256 samples (5.3 ms at 48 kHz): a
  jump between two evaluations is written as a 256-sample ramp.
