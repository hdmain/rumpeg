# Rumpeg

High-performance multimedia framework in **Rust**, inspired by [FFmpeg](https://github.com/FFmpeg/FFmpeg).

Rumpeg is designed first as a **library crate**: use it directly from Rust projects for demuxing, decoding, filtering, encoding, and muxing. A thin CLI (`rumpeg`) exercises the same APIs.

## Why Rumpeg?

| Goal | Approach |
|------|----------|
| Library-first | Idiomatic Rust APIs, not a C FFI wrapper |
| Performance | `Arc`-backed zero-copy buffers, buffer pools, release LTO, autovectorizable kernels |
| Clear layering | Same separation as FFmpeg: util → codec / scale / resample → format → filter |
| Safe by default | Memory-safe Rust; codecs below are **pure Rust** (no C/FFI) unless noted |

## Crate map

| Crate | FFmpeg analogue | Role |
|-------|-----------------|------|
| `rumpeg-util` | libavutil | Buffers, packets, frames, formats, time bases |
| `rumpeg-h264` | (OpenH264 analogue) | H.264: CABAC/CAVLC decode + native Intra/P helpers |
| `rumpeg-codec` | libavcodec | Registry + PCM / H.264 / HEVC / VP8 / VP9 / AV1 / FLAC / Opus / AAC / MP3 / JPEG / PNG |
| `rumpeg-format` | libavformat | Probe, demux, mux (WAV, MP4, MKV/WebM, MPEG-TS, Annex-B, image2) |
| `rumpeg-scale` | libswscale | Pixel format conversion & scaling |
| `rumpeg-resample` | libswresample | Sample format / rate / channel conversion |
| `rumpeg-filter` | libavfilter | Filter graph (scale, crop, pad, flip, fps, eq, volume, …) |
| `rumpeg` | — | Umbrella facade + prelude |
| `rumpeg-cli` | ffmpeg/ffprobe | Command-line front-end |

Requires Rust **1.85+**.

## Thumbnail (first frame → JPEG)

```bash
rumpeg convert -i input.mp4 -o thumb.jpg --frames 1 --vf scale=16:16
rumpeg convert -i clip.h264 -o thumb.png --frames 1 --vf scale=16:16,hflip
```

## Re-encode: FPS + bitrate / quality (+ audio)

```bash
# Fast path (recommended): downscale + bitrate, keeps AAC audio in MP4
rumpeg convert -i input.mp4 -o out.mp4 --fast
rumpeg convert -i input.mp4 -o out.mp4 --vf scale=640:-2 -b:v 800k -b:a 128k

# Change frame rate / quality
rumpeg convert -i input.mp4 -o out.mp4 --fps 24 --crf 28 --preset medium

# Hardware NVENC (feature encode-nvenc) or system libx264 (feature encode-x264)
rumpeg convert -i input.mp4 -o out.mp4 -c:v h264_nvenc -b:v 4M
rumpeg convert -i input.mp4 -o out.mp4 -c:v libx264 --preset fast -b:v 1500k
```

| Flag | Meaning |
|------|---------|
| `--fast` | Inject `scale=640:-2` + `-b:v 800k` + `--preset fast` when unset |
| `--fps` / `-r` | Target frame rate (injects `fps=N` into `--vf`) |
| `--vf fps=N` / `scale=W:H` | Filters; `scale=640:-2` keeps aspect (even height) |
| `-b:v` / `--bitrate` | Video ABR target (bits/s; `800k`, `4M`, …) |
| `-b:a` | AAC audio bitrate (default `128k` when muxing audio) |
| `--crf` / `--qp` / `--gop` | H.264 quality / GOP |
| `--preset` | Speed/quality (`fast`, `medium`, `slow`, …) |
| `-c:v` | `h264` (default rusty), `hevc` / `h265`, `libx264`, `h264_nvenc`, `native` |

**MP4 output** re-encodes **H.264 (default) or HEVC (`-c:v hevc`) video + AAC audio** when the source has an audio track. Large sources without scale/bitrate auto-apply `scale=640:-2 -b:v 800k --preset fast`.

**Default encoder:** [`rusty_h264-encoder`](https://crates.io/crates/rusty_h264-encoder) — pure-Rust **motion estimation**, **CABAC**, **ABR**, portable SIMD (no OpenH264 FFI). Optional: system **libx264** / **NVIDIA NVENC**.

## HEVC / H.265

HEVC decoding accepts MP4 `hvc1` / `hev1` with `hvcC`, Matroska, MPEG-TS,
and raw Annex-B streams. Raw streams use a default 25 fps timeline.
The software encoder is pure Rust (`oxideav-h265`), with I/P frames,
periodic IDR (`--gop`), fixed QP (`--qp`, or `--crf` mapped to QP), and average
bitrate (`-b:v`). It accepts 8-bit YUV420 with positive even dimensions;
internal padding to multiples of 16 is cropped back in the bitstream.
HEVC currently does not expose speed presets or B-frame encoding; 10-bit
output is rejected explicitly by the decoder.

```bash
rumpeg convert -i input.mp4 -o output.mp4 -c:v hevc -b:v 1500k --gop 50
rumpeg convert -i input.mp4 -o output.hevc -c:v h265 --qp 28
rumpeg convert -i input.hevc -o thumbnail.jpg --frames 1
```

The library uses `CodecId::Hevc` with `codec::open_encoder`; the returned
encoder parameters include `hvcC` extradata for MP4 muxing. Encoder packets
are Annex-B; MP4 demuxer packets are length-prefixed as described by `hvcC`.

## H.264 notes

**Decode** uses [`rusty_h264-decoder`](https://crates.io/crates/rusty_h264-decoder) (pure Rust). Rumpeg disables the optional `asm` feature (OpenH264 SIMD kernels) so there is **no Cisco OpenH264 C/C++ FFI**.

**Decode supports (practical Progressive 8-bit 4:2:0)**
- **CABAC and CAVLC**
- Intra (`I_16x16` / `I_4x4` / `I_8x8` / `I_PCM` on CAVLC paths), **P** and **B** slices
- Baseline / Main / much of High profile
- MP4 `avc1` + `avcC` and Annex-B `.h264`

**Encode backends**

| `-c:v` | Backend | Notes |
|--------|---------|-------|
| `h264` (default) | `rusty_h264-encoder` | ME + CABAC + ABR + SIMD; always available |
| `native` | Rumpeg Baseline | Intra + SKIP/Intra-refresh P (debug / tiny) |
| `libx264` | system libx264 | needs `--features encode-x264` + pkg-config |
| `h264_nvenc` | NVIDIA NVENC | needs `--features encode-nvenc` (Windows + driver) |

```bash
cargo build -p rumpeg-cli --release --features encode-x264,encode-nvenc
# Windows libx264: PKG_CONFIG_PATH=C:\msys64\mingw64\lib\pkgconfig
#                   LIBCLANG_PATH=…\LLVM\bin  (bindgen needs libclang.dll)
```

**Not supported / limited**
- MBAFF / field coding, 10-bit, 4:2:2 / 4:4:4
- Some exotic High-profile edge cases (upstream gaps)
- CABAC `I_PCM` (upstream note)

## CLI

```bash
cargo run -p rumpeg-cli -- probe input.mkv
cargo run -p rumpeg-cli -- convert -i input.mp4 -o thumb.jpg --frames 1 --vf scale=16:16
cargo run -p rumpeg-cli -- convert -i input.mp4 -o out.mp4 --fps 24 --crf 28
cargo run -p rumpeg-cli -- convert -i input.wav -o out.wav --ar 16000 --sample-fmt s16
cargo run -p rumpeg-cli -- convert -i in.mp4 -o out.mp4 -c copy
cargo run -p rumpeg-cli -- convert -i in.mp4 -o out.webm --c:v av1
cargo run -p rumpeg-cli -- convert -i in.mp4 -o out.wav --map 0:a:0 -c:a pcm_s16le
cargo run -p rumpeg-cli -- codecs
cargo run -p rumpeg-cli -- formats
```

Useful convert knobs: `--map`, `-c` / `--c:v` / `--c:a` (including `copy`), `--fps`/`-r`, `-b:v`/`--crf`/`--qp`/`--gop`, `--vf` / `-f`.

## Current status (v0.1+)

**Containers (demux)**
- WAV (PCM)
- MP4 / ISOBMFF: `avc1`/`avc3` H.264 or `hvc1`/`hev1` HEVC + optional `mp4a` AAC (multi-track); frame rate from sample timing
- Matroska / WebM (via `matroska-demuxer`)
- MPEG-TS (minimal PAT/PMT/PES; H.264 / HEVC + AAC)
- Annex-B `.h264`, `.hevc` / `.h265` / `.265`
- image2 demux: `.jpg` / `.png` as a single video packet

**Containers (mux)**
- WAV, MP4 (`avc1` H.264 or `hev1` HEVC + optional AAC), raw Annex-B HEVC, image2 (JPEG/PNG)
- Matroska / WebM (VP8, VP9, and AV1 video)
- MPEG-TS mux: **not implemented**

**Video codecs**
| Codec | Decode | Encode |
|-------|--------|--------|
| H.264 | yes (CABAC+CAVLC) | rusty_h264 ME/CABAC/ABR (default); optional libx264 / NVENC; `native` Intra+P |
| HEVC | yes (`rusty_h265`, progressive 8-bit 4:2:0) | pure-Rust I/P + QP/ABR (`oxideav-h265`) |
| VP9 | yes (8-bit and 10-bit 4:2:0 via `rusty_vp9`) | yes (8-bit 4:2:0, I/P) |
| VP8 | yes (8-bit 4:2:0, including interframes) | yes (I/P, fixed quantizer) |
| AV1 | yes (`rusty_av1d`, including 10-bit 4:2:0) | yes (`rav1e`, 8-bit 4:2:0) |
| JPEG / PNG | yes | yes |

**Audio codecs**
| Codec | Decode | Encode |
|-------|--------|--------|
| PCM | yes | yes |
| FLAC | yes (`claxon`) | yes (`flacenc`) |
| MP3 | yes | yes (`rusty_mp3`) |
| AAC | yes | LC encode (`rusty_aac`) |
| Opus | yes | yes (`rusty-opus`) |

**Filters** (`filter=a,b,c` / `--vf`): `volume`, `aformat`, `aresample`, `format`, `scale`, `hflip`, `vflip`, `crop`, `pad`, `transpose`, `fps` (real source rate + PTS rewrite), `framestep`, `eq`, `hue`, `null` / `anull`. Timed image, text, and rectangle overlays are composited by the library graph API and CLI `--overlay` option.

MP4 video transcodes include the first audio stream by default and encode it as AAC. For example:

```sh
rumpeg convert -i input.mp4 -o rendered.mp4 --vf scale=1280:-2 \
  --overlay 'kind=text;text=RUMPEG;x=24;y=24;from=1.5;to=5;color=#ffffff;scale=2' \
  --overlay 'kind=rect;x=20;y=20;width=160;height=32;color=#00000099;from=1.5;to=5'
```

Overlay times are seconds on the input video timeline; positions are pixels from the top-left. `kind=image` uses `path=...`, with optional `opacity=0..255`; `kind=text` supports a built-in 5×7 uppercase/digit font; `kind=rect` uses `width`, `height`, and `color` (`#RRGGBB` or `#RRGGBBAA`). The library exposes `rumpeg::filter::OverlayElement` and `Graph::add_overlay` for the same operations.

**Honest gaps**
- AV1 encoding is 8-bit. AV1 12-bit and 10-bit formats other than 4:2:0 are unsupported for decoding. Both AV1 backends build with their optional assembly disabled.
- VP9 encoding is 8-bit. VP9 12-bit and 10-bit 4:2:2 / 4:4:4 decoding are unsupported.
- No 2-pass / full VBV model on the default encoder
- Matroska / WebM muxing is video-only and writes files without a seek index or segment duration. CLI transcodes to these containers emit video only.
- MPEG-TS: single-packet PSI only (no multi-section reassembly yet)
- Exotic chroma / MBAFF out of scope
- Audio bitrate knobs are accepted but not deeply applied beyond PCM paths
- `libx264` / `h264_nvenc` require optional Cargo features + system deps/driver
- Overlay composition currently converts frames through RGB on the CPU; audio is retained for MP4 output and re-encoded as AAC

## License

MIT OR Apache-2.0. See [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE).
