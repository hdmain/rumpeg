//! Stateful VP8 codec backed by oxideav-vp8.

use crate::{Decoder, Encoder};
use oxideav_vp8::encoder::{
    encode_keyframe_with_reconstruction, encode_p_frame_multi_ref, I420Frame, KeyframeParams,
};
use oxideav_vp8::frame::KeyframePlanes;
use oxideav_vp8::state::Vp8DecoderState;
use rumpeg_util::{
    CodecId, CodecParams, Error, Frame, Packet, PacketFlags, PixelFormat, Result, VideoFrame,
};
use std::collections::VecDeque;

#[derive(Default)]
pub(crate) struct Vp8Decoder {
    inner: Vp8DecoderState,
    pending: VecDeque<Frame>,
    eof: bool,
}

impl Decoder for Vp8Decoder {
    fn codec_id(&self) -> CodecId {
        CodecId::Vp8
    }

    fn send_packet(&mut self, packet: Option<&Packet>) -> Result<()> {
        let Some(packet) = packet else {
            self.eof = true;
            return Ok(());
        };
        if self.eof {
            return Err(Error::Eof);
        }
        let data = packet.data.as_slice();
        if packet.flags.contains(PacketFlags::CORRUPT) {
            return Err(Error::invalid_data("VP8 packet is marked corrupt"));
        }
        let decoded = self
            .inner
            .decode_frame(data)
            .map_err(|error| Error::invalid_data(format!("VP8: {error}")))?;
        if self.inner.last_frame_shown() == Some(true) {
            self.pending.push_back(Frame::Video(VideoFrame {
                format: PixelFormat::Yuv420p,
                width: decoded.width,
                height: decoded.height,
                planes: vec![decoded.y.into(), decoded.u.into(), decoded.v.into()],
                strides: vec![
                    decoded.width as usize,
                    decoded.width.div_ceil(2) as usize,
                    decoded.width.div_ceil(2) as usize,
                ],
                pts: packet.pts,
                key_frame: data[0] & 1 == 0,
            }));
        }
        Ok(())
    }

    fn receive_frame(&mut self) -> Result<Frame> {
        self.pending.pop_front().ok_or(if self.eof {
            Error::Eof
        } else {
            Error::NeedMoreData
        })
    }
}

pub(crate) struct Vp8Encoder {
    size: (u32, u32),
    config: KeyframeParams,
    gop: u32,
    gop_position: u32,
    reference: Option<KeyframePlanes>,
    pending: VecDeque<Packet>,
    eof: bool,
}

impl Vp8Encoder {
    pub(crate) fn new(params: &CodecParams) -> Result<Self> {
        let video = params
            .video()
            .ok_or_else(|| Error::invalid_data("VP8 requires video parameters"))?;
        if video.pix_fmt != PixelFormat::Yuv420p
            || !(1..=0x3fff).contains(&video.width)
            || !(1..=0x3fff).contains(&video.height)
            || u64::from(video.width) * u64::from(video.height)
                > oxideav_vp8::decoder::DEFAULT_MAX_PIXELS_PER_FRAME
        {
            return Err(Error::unsupported(
                "VP8 requires 8-bit 4:2:0 and valid dimensions",
            ));
        }
        let mut config = KeyframeParams::default();
        if params.quality >= 0 {
            config.y_ac_qi = (params.quality.min(51) * 127 / 51) as u8;
        }
        Ok(Self {
            size: (video.width, video.height),
            config,
            gop: if params.gop_size == 0 {
                30
            } else {
                params.gop_size
            },
            gop_position: 0,
            reference: None,
            pending: VecDeque::new(),
            eof: false,
        })
    }
}

impl Encoder for Vp8Encoder {
    fn codec_id(&self) -> CodecId {
        CodecId::Vp8
    }

    fn send_frame(&mut self, frame: Option<&Frame>) -> Result<()> {
        let Some(frame) = frame else {
            self.eof = true;
            return Ok(());
        };
        if self.eof {
            return Err(Error::Eof);
        }
        let Frame::Video(video) = frame else {
            return Err(Error::invalid_data("VP8 requires a video frame"));
        };
        let (width, height) = self.size;
        if video.format != PixelFormat::Yuv420p || (video.width, video.height) != self.size {
            return Err(Error::invalid_data(
                "VP8 frame format or dimensions changed",
            ));
        }
        let ([y, u, v], [y_stride, u_stride, v_stride]) =
            (video.planes.as_slice(), video.strides.as_slice())
        else {
            return Err(Error::invalid_data("VP8 requires three planes"));
        };
        if u_stride != v_stride {
            return Err(Error::unsupported("VP8 requires equal U and V strides"));
        }
        let input = I420Frame {
            width,
            height,
            y: y.as_slice(),
            u: u.as_slice(),
            v: v.as_slice(),
            y_stride: *y_stride,
            uv_stride: *u_stride,
        };
        let reference = self
            .reference
            .as_ref()
            .filter(|_| self.gop_position < self.gop && !video.key_frame);
        let encoded = match reference {
            Some(last) => encode_p_frame_multi_ref(&input, last, None, None, &self.config),
            None => encode_keyframe_with_reconstruction(&input, &self.config),
        };
        let (data, reconstruction) =
            encoded.map_err(|error| Error::invalid_data(format!("VP8: {error}")))?;
        let mut packet = Packet::new(data);
        packet.pts = video.pts;
        packet.dts = video.pts;
        if reference.is_none() {
            packet.flags.insert(PacketFlags::KEY);
            self.gop_position = 0;
        }
        self.gop_position += 1;
        self.reference = Some(reconstruction);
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
    fn rejects_truncated_packets_and_input_after_eof() {
        let mut decoder = Vp8Decoder::default();
        for data in [vec![], vec![0x10], vec![0xf0, 0xff, 0xff, 0x9d, 1, 0x2a]] {
            assert!(matches!(
                decoder.send_packet(Some(&Packet::new(data))),
                Err(Error::InvalidData(_))
            ));
        }
        decoder.send_packet(None).unwrap();
        assert!(matches!(
            decoder.send_packet(Some(&Packet::new(vec![0]))),
            Err(Error::Eof)
        ));
        assert!(matches!(decoder.receive_frame(), Err(Error::Eof)));
    }
}
