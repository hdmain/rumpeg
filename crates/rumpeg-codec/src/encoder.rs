//! Encoder trait and context.

use crate::aac::AacEncoderCodec;
use crate::av1::Av1Encoder;
use crate::flac::FlacEncoder;
use crate::h264::H264Encoder;
use crate::hevc::HevcEncoder;
use crate::jpeg::JpegEncoderCodec;
use crate::mp3::Mp3EncoderCodec;
use crate::opus::OpusEncoderCodec;
use crate::pcm::PcmEncoder;
use crate::png::PngEncoderCodec;
use crate::rawvideo::RawVideoEncoder;
use crate::vp8::Vp8Encoder;
use crate::vp9::Vp9EncoderCodec;
use rumpeg_util::{CodecId, CodecParams, Error, Frame, Packet, Result};

/// Trait implemented by all encoders.
pub trait Encoder: Send {
    /// Codec this encoder implements.
    fn codec_id(&self) -> CodecId;

    /// Feed a raw frame. `None` flushes the encoder.
    fn send_frame(&mut self, frame: Option<&Frame>) -> Result<()>;

    /// Pull an encoded packet.
    fn receive_packet(&mut self) -> Result<Packet>;

    /// Flush.
    fn flush(&mut self) {
        let _ = self.send_frame(None);
    }
}

/// Owned encoder instance.
pub struct EncoderContext {
    inner: Box<dyn Encoder>,
    params: CodecParams,
}

impl EncoderContext {
    /// Open an encoder matching `params.codec_id`.
    pub fn open(params: &CodecParams) -> Result<Self> {
        let mut params = params.clone();
        let inner: Box<dyn Encoder> = match params.codec_id {
            CodecId::PcmS16Le
            | CodecId::PcmS24Le
            | CodecId::PcmS32Le
            | CodecId::PcmF32Le
            | CodecId::PcmU8 => Box::new(PcmEncoder::new(&params)?),
            CodecId::RawVideo => Box::new(RawVideoEncoder::new(&params)?),
            CodecId::Vp8 => Box::new(Vp8Encoder::new(&params)?),
            CodecId::Vp9 => Box::new(Vp9EncoderCodec::new(&params)?),
            CodecId::Av1 => {
                let encoder = Av1Encoder::new(&params)?;
                params.extradata = encoder.extradata();
                Box::new(encoder)
            }
            CodecId::H264 => {
                let enc = H264Encoder::new(&params)?;
                if let Ok(extra) = enc.extradata() {
                    if !extra.is_empty() {
                        params.extradata = extra;
                    }
                }
                Box::new(enc)
            }
            CodecId::Hevc => {
                let enc = HevcEncoder::new(&params)?;
                params.extradata = enc.extradata().to_vec();
                Box::new(enc)
            }
            CodecId::Mjpeg => Box::new(JpegEncoderCodec::new(&params)?),
            CodecId::Png => Box::new(PngEncoderCodec::new(&params)?),
            CodecId::Flac => Box::new(FlacEncoder::new(&params)?),
            CodecId::Mp3 => Box::new(Mp3EncoderCodec::new(&params)?),
            CodecId::Aac => Box::new(AacEncoderCodec::new(&params)?),
            CodecId::Opus => Box::new(OpusEncoderCodec::new(&params)?),
            other => return Err(Error::not_found(format!("encoder for {other}"))),
        };
        Ok(Self { inner, params })
    }

    /// Parameters used to open this encoder.
    pub fn params(&self) -> &CodecParams {
        &self.params
    }

    /// Send a frame for encoding.
    pub fn send_frame(&mut self, frame: &Frame) -> Result<()> {
        self.inner.send_frame(Some(frame))
    }

    /// Flush the encoder.
    pub fn send_eof(&mut self) -> Result<()> {
        self.inner.send_frame(None)
    }

    /// Receive an encoded packet.
    pub fn receive_packet(&mut self) -> Result<Packet> {
        self.inner.receive_packet()
    }

    /// Encode a single frame into zero or more packets.
    pub fn encode(&mut self, frame: &Frame) -> Result<Vec<Packet>> {
        self.send_frame(frame)?;
        let mut packets = Vec::new();
        loop {
            match self.receive_packet() {
                Ok(pkt) => packets.push(pkt),
                Err(Error::NeedMoreData) | Err(Error::TryAgain) => break,
                Err(Error::Eof) => break,
                Err(e) => return Err(e),
            }
        }
        Ok(packets)
    }
}
