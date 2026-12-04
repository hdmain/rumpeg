//! VP9 encoding and decoding via pure-Rust `rusty_vp9`.

use crate::{Decoder, Encoder};
use rumpeg_util::{
    CodecId, CodecParams, Error, Frame, Packet, PacketFlags, PixelFormat, Result, Timestamp,
    VideoFrame,
};
use rusty_vp9::{BitReader, Error as Vp9Error, Vp9Decoder, Vp9Encoder, Vp9EncoderConfig};
use std::collections::VecDeque;

/// VP9 decoder supporting 8-bit and 10-bit 4:2:0.
pub struct Vp9DecoderCodec {
    inner: Vp9Decoder,
    pending: VecDeque<Frame>,
    eof: bool,
}

impl Vp9DecoderCodec {
    /// Open a VP9 decoder.
    pub fn new(_params: &CodecParams) -> Result<Self> {
        Ok(Self {
            inner: Vp9Decoder::new(),
            pending: VecDeque::new(),
            eof: false,
        })
    }
}

fn vp9_error(error: Vp9Error) -> Error {
    match error {
        Vp9Error::Again => Error::NeedMoreData,
        Vp9Error::Eof => Error::Eof,
        Vp9Error::Unimplemented(_) | Vp9Error::Unsupported(_) => {
            Error::unsupported(format!("VP9: {error}"))
        }
        other => Error::invalid_data(format!("VP9: {other}")),
    }
}

fn vp9_to_video(frame: rusty_vp9::DecodedFrame, key_frame: bool) -> Result<VideoFrame> {
    let format = match (frame.bit_depth, frame.subsampling_x, frame.subsampling_y) {
        (8, 1, 1) => PixelFormat::Yuv420p,
        (8, 1, 0) => PixelFormat::Yuv422p,
        (8, 0, 0) => PixelFormat::Yuv444p,
        (10, 1, 1) => PixelFormat::Yuv420p10le,
        _ => return Err(Error::unsupported("VP9 output pixel format")),
    };
    Ok(VideoFrame {
        format,
        width: frame.width,
        height: frame.height,
        planes: frame.planes.into_iter().map(Into::into).collect(),
        strides: frame.strides,
        pts: frame.pts.map_or(Timestamp::NONE, Timestamp::new),
        key_frame,
    })
}

fn coded_frames(data: &[u8]) -> Result<Vec<&[u8]>> {
    let Some(&marker) = data.last() else {
        return Err(Error::invalid_data("empty VP9 packet"));
    };
    let count = usize::from(marker & 7) + 1;
    let magnitude = usize::from((marker >> 3) & 3) + 1;
    let index_size = 2 + count * magnitude;
    if marker & 0xe0 != 0xc0 || data.len() < index_size || data[data.len() - index_size] != marker {
        return Ok(vec![data]);
    }
    let (mut payload, index) = data.split_at(data.len() - index_size);
    let mut frames = Vec::with_capacity(count);
    for size_bytes in index[1..index_size - 1].chunks_exact(magnitude) {
        let mut size = [0; 4];
        size[..magnitude].copy_from_slice(size_bytes);
        let size = u32::from_le_bytes(size) as usize;
        if size == 0 || size > payload.len() {
            return Err(Error::invalid_data("invalid VP9 superframe size"));
        }
        let (frame, remaining) = payload.split_at(size);
        frames.push(frame);
        payload = remaining;
    }
    if !payload.is_empty() {
        return Err(Error::invalid_data("invalid VP9 superframe index"));
    }
    Ok(frames)
}

impl Decoder for Vp9DecoderCodec {
    fn codec_id(&self) -> CodecId {
        CodecId::Vp9
    }

    fn send_packet(&mut self, packet: Option<&Packet>) -> Result<()> {
        let Some(packet) = packet else {
            self.eof = true;
            self.inner.flush();
            return Ok(());
        };
        if self.eof {
            return Err(Error::Eof);
        }
        if packet.flags.contains(PacketFlags::CORRUPT) {
            return Err(Error::invalid_data("VP9 packet is marked corrupt"));
        }
        let data = packet.data.as_slice();
        let coded = coded_frames(data)?;
        for frame in &coded {
            // Intra frames carry explicit dimensions. Reject oversized surfaces
            // before the backend attempts to allocate reconstruction buffers.
            let mut reader = BitReader::new(frame);
            if let Ok(header) = rusty_vp9::parse_uncompressed_header(&mut reader, &[(0, 0); 8]) {
                if u64::from(header.width) * u64::from(header.height) > MAX_PIXELS {
                    return Err(Error::unsupported("VP9 frame exceeds the pixel limit"));
                }
            }
        }
        let pts = (!packet.pts.is_none()).then_some(packet.pts.0);
        self.inner.push(data, pts).map_err(vp9_error)?;
        let mut first_error = None;
        for frame in coded {
            // Again can also mean the current coded frame is non-displayed.
            match self.inner.next_frame() {
                Ok(decoded) => {
                    let profile_3 = frame[0] & 0x30 == 0x30;
                    let frame_type_mask = if profile_3 { 0x06 } else { 0x0c };
                    match vp9_to_video(decoded, frame[0] & frame_type_mask == 0) {
                        Ok(video) => self.pending.push_back(Frame::Video(video)),
                        Err(error) => {
                            first_error.get_or_insert(error);
                        }
                    }
                }
                Err(Vp9Error::Again) => {}
                Err(error) => {
                    first_error.get_or_insert_with(|| vp9_error(error));
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn receive_frame(&mut self) -> Result<Frame> {
        self.pending.pop_front().ok_or(if self.eof {
            Error::Eof
        } else {
            Error::NeedMoreData
        })
    }
}

const MAX_PIXELS: u64 = 8192 * 4320;

pub(crate) struct Vp9EncoderCodec {
    inner: Vp9Encoder,
    config: Vp9EncoderConfig,
    size: (u32, u32),
    gop: u32,
    gop_position: u32,
    pending: VecDeque<Packet>,
    eof: bool,
}

impl Vp9EncoderCodec {
    pub(crate) fn new(params: &CodecParams) -> Result<Self> {
        let video = params
            .video()
            .ok_or_else(|| Error::invalid_data("VP9 requires video parameters"))?;
        if video.pix_fmt != PixelFormat::Yuv420p
            || video.width == 0
            || video.height == 0
            || video.width > 65536
            || video.height > 65536
            || u64::from(video.width) * u64::from(video.height) > MAX_PIXELS
        {
            return Err(Error::unsupported(
                "VP9 encoding requires 8-bit 4:2:0 and valid dimensions",
            ));
        }
        let config = Vp9EncoderConfig {
            crf: (params.quality >= 0).then_some(params.quality.clamp(0, 63) as u32),
            bitrate_bps: (params.bit_rate != 0).then_some(params.bit_rate as f64),
            fps: Some(video.frame_rate.as_f64()),
            ..Vp9EncoderConfig::default()
        };
        let mut inner = Vp9Encoder::default();
        inner.configure(&config).map_err(vp9_error)?;
        Ok(Self {
            inner,
            config,
            size: (video.width, video.height),
            gop: params.gop_size,
            gop_position: 0,
            pending: VecDeque::new(),
            eof: false,
        })
    }
}

impl Encoder for Vp9EncoderCodec {
    fn codec_id(&self) -> CodecId {
        CodecId::Vp9
    }

    fn send_frame(&mut self, frame: Option<&Frame>) -> Result<()> {
        let Some(frame) = frame else {
            self.eof = true;
            self.inner.flush();
            return Ok(());
        };
        if self.eof {
            return Err(Error::Eof);
        }
        let Frame::Video(video) = frame else {
            return Err(Error::invalid_data("VP9 requires a video frame"));
        };
        if video.format != PixelFormat::Yuv420p || (video.width, video.height) != self.size {
            return Err(Error::invalid_data(
                "VP9 frame format or dimensions changed",
            ));
        }
        let ([y, u, v], &[ys, us, vs]) = (video.planes.as_slice(), video.strides.as_slice()) else {
            return Err(Error::invalid_data("VP9 requires three planes"));
        };
        let planes = [y.as_slice(), u.as_slice(), v.as_slice()];
        let strides = [ys, us, vs];
        let (width, height) = self.size;
        for (index, (&plane, stride)) in planes.iter().zip(strides).enumerate() {
            let (w, h) = if index == 0 {
                (width, height)
            } else {
                (width.div_ceil(2), height.div_ceil(2))
            };
            let (w, h) = (w as usize, h as usize);
            if stride < w
                || (h - 1)
                    .checked_mul(stride)
                    .and_then(|offset| offset.checked_add(w))
                    .is_none_or(|len| len > plane.len())
            {
                return Err(Error::invalid_data("invalid VP9 plane stride or size"));
            }
        }
        if self.gop_position != 0 && (self.gop_position == self.gop || video.key_frame) {
            self.inner = Vp9Encoder::default();
            self.inner.configure(&self.config).map_err(vp9_error)?;
            self.gop_position = 0;
        }
        self.inner
            .push_frame(planes, strides, width, height)
            .map_err(vp9_error)?;
        self.gop_position = self.gop_position.saturating_add(1);
        // Lookahead is disabled, so the backend emits exactly one packet per frame.
        let coded = self.inner.next_packet().map_err(vp9_error)?;
        let mut packet = Packet::new(coded.data);
        packet.pts = video.pts;
        packet.dts = video.pts;
        if coded.keyframe {
            packet.flags.insert(PacketFlags::KEY);
        }
        self.pending.push_back(packet);
        Ok(())
    }

    fn receive_packet(&mut self) -> Result<Packet> {
        self.pending.pop_front().ok_or(if self.eof {
            Error::Eof
        } else {
            Error::NeedMoreData
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_corrupt_packets_and_allows_repeated_reads() {
        let mut dec = Vp9DecoderCodec::new(&CodecParams::default()).unwrap();
        for bytes in [vec![], vec![0x82], vec![0xc0, 0xff, 0xc0]] {
            assert!(matches!(
                dec.send_packet(Some(&Packet::new(bytes))),
                Err(Error::InvalidData(_))
            ));
        }
        assert!(matches!(dec.receive_frame(), Err(Error::NeedMoreData)));
        dec.send_packet(None).unwrap();
        assert!(matches!(dec.receive_frame(), Err(Error::Eof)));
    }
}
