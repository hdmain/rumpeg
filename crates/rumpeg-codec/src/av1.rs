use crate::{Decoder, Encoder};
use rav1e::prelude::{
    Config, Context, EncoderConfig, EncoderStatus, FrameParameters, FrameType, FrameTypeOverride,
    Opaque,
};
use rumpeg_util::{
    CodecId, CodecParams, Error, Frame, Packet, PacketFlags, PixelFormat, Result, Timestamp,
    VideoFrame,
};
use rusty_av1d::rust_api::{
    Decoder as Rav1d, Picture, PixelLayout, PlanarImageComponent, Settings,
};
use rusty_av1d::Rav1dError;
use std::collections::VecDeque;

const MAX_PIXELS: u32 = 8192 * 4320;

#[cfg(not(windows))]
pub(crate) type Av1Decoder = Av1DecoderState;

#[cfg(windows)]
pub(crate) use windows::Av1Decoder;

pub(crate) struct Av1DecoderState {
    inner: Rav1d,
    pending: VecDeque<Frame>,
    eof: bool,
    failed: bool,
}

impl Av1DecoderState {
    pub(crate) fn new(params: &CodecParams) -> Result<Self> {
        let mut settings = Settings::new();
        settings.set_n_threads(1);
        settings.set_max_frame_delay(1);
        settings.set_frame_size_limit(MAX_PIXELS);
        settings.set_all_layers(false);
        let mut decoder = Self {
            inner: Rav1d::with_settings(&settings).map_err(decode_error)?,
            pending: VecDeque::new(),
            eof: false,
            failed: false,
        };
        if !params.extradata.is_empty() {
            if params.extradata.len() < 4 || params.extradata[0] != 0x81 {
                return Err(Error::invalid_data(
                    "invalid AV1 codec configuration record",
                ));
            }
            let config_obus = &params.extradata[4..];
            if !config_obus.is_empty() {
                decoder.submit(config_obus, Timestamp::NONE, false)?;
            }
        }
        Ok(decoder)
    }

    fn drain(&mut self, key: bool) -> Result<bool> {
        let mut received = false;
        loop {
            match self.inner.get_picture() {
                Ok(picture) => {
                    self.pending
                        .push_back(Frame::Video(copy_picture(&picture, key && !received)?));
                    received = true;
                }
                Err(Rav1dError::TryAgain) => return Ok(received),
                Err(error) => return Err(decode_error(error)),
            }
        }
    }

    fn submit(&mut self, bytes: &[u8], pts: Timestamp, key: bool) -> Result<()> {
        let timestamp = (!pts.is_none()).then_some(pts.0);
        let mut result = self.inner.send_data(bytes.into(), None, timestamp, None);
        loop {
            match result {
                Ok(()) => {
                    self.drain(key)?;
                    return Ok(());
                }
                Err(Rav1dError::TryAgain) => {
                    let received = self.drain(key)?;
                    result = self.inner.send_pending_data();
                    if !received && matches!(result, Err(Rav1dError::TryAgain)) {
                        return Err(Error::invalid_data(
                            "AV1 decoder could not consume the packet",
                        ));
                    }
                }
                Err(error) => return Err(decode_error(error)),
            }
        }
    }
}

fn decode_error(error: Rav1dError) -> Error {
    Error::invalid_data(format!("AV1: {error:?}"))
}

fn copy_picture(picture: &Picture, key_frame: bool) -> Result<VideoFrame> {
    let format = match (
        picture.bits_per_component().map(|bits| bits.0),
        picture.pixel_layout(),
    ) {
        (Some(8), PixelLayout::I400) => PixelFormat::Gray8,
        (Some(8), PixelLayout::I420) => PixelFormat::Yuv420p,
        (Some(8), PixelLayout::I422) => PixelFormat::Yuv422p,
        (Some(8), PixelLayout::I444) => PixelFormat::Yuv444p,
        (Some(10), PixelLayout::I420) => PixelFormat::Yuv420p10le,
        _ => return Err(Error::unsupported("AV1 output pixel format")),
    };
    let mut frame = VideoFrame::alloc(format, picture.width(), picture.height());
    frame.pts = picture.timestamp().map_or(Timestamp::NONE, Timestamp::new);
    frame.key_frame = key_frame;
    for (plane, component) in [
        PlanarImageComponent::Y,
        PlanarImageComponent::U,
        PlanarImageComponent::V,
    ]
    .into_iter()
    .take(format.plane_count())
    .enumerate()
    {
        let width_bytes = frame.strides[plane];
        let stride = picture.stride(component) as usize;
        let data = picture.plane(component);
        for (row, output) in frame
            .plane_mut(plane)
            .unwrap()
            .chunks_exact_mut(width_bytes)
            .enumerate()
        {
            let input = data
                .get(row * stride..row * stride + width_bytes)
                .ok_or_else(|| Error::invalid_data("truncated AV1 picture plane"))?;
            output.copy_from_slice(input);
            if cfg!(target_endian = "big") && format == PixelFormat::Yuv420p10le {
                for sample in output.chunks_exact_mut(2) {
                    sample.swap(0, 1);
                }
            }
        }
    }
    Ok(frame)
}

impl Decoder for Av1DecoderState {
    fn codec_id(&self) -> CodecId {
        CodecId::Av1
    }

    fn send_packet(&mut self, packet: Option<&Packet>) -> Result<()> {
        let Some(packet) = packet else {
            if !self.eof && !self.failed {
                self.drain(false)?;
            }
            self.eof = true;
            return Ok(());
        };
        if self.eof {
            return Err(Error::Eof);
        }
        if self.failed || packet.data.is_empty() || packet.flags.contains(PacketFlags::CORRUPT) {
            return Err(Error::invalid_data(
                "AV1 decoder failed or received a corrupt packet",
            ));
        }
        let result = self.submit(packet.data.as_slice(), packet.pts, packet.is_key());
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn receive_frame(&mut self) -> Result<Frame> {
        self.pending.pop_front().ok_or(if self.eof {
            Error::Eof
        } else {
            Error::NeedMoreData
        })
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::thread::{self, JoinHandle};

    type Response = (Result<()>, VecDeque<Frame>);

    // The Windows executable's default stack is 1 MiB. The AV1 backend can
    // exceed it in debug builds, even while decoding a small picture.
    pub(crate) struct Av1Decoder {
        requests: Option<Sender<Option<Packet>>>,
        responses: Receiver<Response>,
        worker: Option<JoinHandle<()>>,
        pending: VecDeque<Frame>,
        eof: bool,
    }

    impl Av1Decoder {
        pub(crate) fn new(params: &CodecParams) -> Result<Self> {
            let (requests, commands) = mpsc::channel::<Option<Packet>>();
            let (replies, responses) = mpsc::channel();
            let params = params.clone();
            let worker = thread::Builder::new()
                .name("rumpeg-av1".into())
                .stack_size(4 * 1024 * 1024)
                .spawn(move || {
                    let mut decoder = match Av1DecoderState::new(&params) {
                        Ok(decoder) => decoder,
                        Err(error) => {
                            let _ = replies.send((Err(error), VecDeque::new()));
                            return;
                        }
                    };
                    if replies.send((Ok(()), VecDeque::new())).is_err() {
                        return;
                    }
                    for packet in commands {
                        let result = decoder.send_packet(packet.as_ref());
                        if replies
                            .send((result, std::mem::take(&mut decoder.pending)))
                            .is_err()
                        {
                            return;
                        }
                    }
                })?;
            let decoder = Self {
                requests: Some(requests),
                responses,
                worker: Some(worker),
                pending: VecDeque::new(),
                eof: false,
            };
            decoder.responses.recv().map_err(|_| worker_closed())?.0?;
            Ok(decoder)
        }
    }

    fn worker_closed() -> Error {
        Error::Other("AV1 decoder worker stopped".into())
    }

    impl Decoder for Av1Decoder {
        fn codec_id(&self) -> CodecId {
            CodecId::Av1
        }

        fn send_packet(&mut self, packet: Option<&Packet>) -> Result<()> {
            self.requests
                .as_ref()
                .ok_or_else(worker_closed)?
                .send(packet.cloned())
                .map_err(|_| worker_closed())?;
            let (status, mut frames) = self.responses.recv().map_err(|_| worker_closed())?;
            self.pending.append(&mut frames);
            status?;
            self.eof |= packet.is_none();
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

    impl Drop for Av1Decoder {
        fn drop(&mut self) {
            self.requests.take();
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }
}

pub(crate) struct Av1Encoder {
    inner: Context<u8>,
    size: (u32, u32),
    eof: bool,
}

impl Av1Encoder {
    pub(crate) fn new(params: &CodecParams) -> Result<Self> {
        let video = params
            .video()
            .ok_or_else(|| Error::invalid_data("AV1 requires video parameters"))?;
        if video.pix_fmt != PixelFormat::Yuv420p
            || video.width.saturating_mul(video.height) > MAX_PIXELS
        {
            return Err(Error::unsupported(
                "AV1 encoding requires 8-bit 4:2:0 and valid dimensions",
            ));
        }
        let speed = match params.encode_preset.as_str() {
            "slow" => 5,
            "medium" => 7,
            _ => 9,
        };
        let mut config = EncoderConfig::with_speed_preset(speed);
        config.width = video.width as usize;
        config.height = video.height as usize;
        if video.frame_rate.num > 0 && video.frame_rate.den > 0 {
            config.time_base = rav1e::prelude::Rational::new(
                video.frame_rate.den as u64,
                video.frame_rate.num as u64,
            );
        }
        config.low_latency = true;
        if params.gop_size != 0 {
            config.min_key_frame_interval = u64::from(params.gop_size);
            config.max_key_frame_interval = u64::from(params.gop_size);
        }
        if params.quality >= 0 {
            config.quantizer = params.quality.min(51) as usize * 5;
        }
        config.bitrate = i32::try_from(params.bit_rate)
            .map_err(|_| Error::unsupported("AV1 bitrate exceeds the encoder limit"))?;
        let inner = Config::new()
            .with_encoder_config(config)
            .with_threads(1)
            .new_context()
            .map_err(|error| Error::invalid_data(format!("AV1 encoder: {error}")))?;
        Ok(Self {
            inner,
            size: (video.width, video.height),
            eof: false,
        })
    }

    pub(crate) fn extradata(&self) -> Vec<u8> {
        self.inner.container_sequence_header()
    }
}

impl Encoder for Av1Encoder {
    fn codec_id(&self) -> CodecId {
        CodecId::Av1
    }

    fn send_frame(&mut self, frame: Option<&Frame>) -> Result<()> {
        let Some(frame) = frame else {
            if !self.eof {
                self.inner.flush();
                self.eof = true;
            }
            return Ok(());
        };
        if self.eof {
            return Err(Error::Eof);
        }
        let Frame::Video(video) = frame else {
            return Err(Error::invalid_data("AV1 requires a video frame"));
        };
        if video.format != PixelFormat::Yuv420p || (video.width, video.height) != self.size {
            return Err(Error::invalid_data(
                "AV1 frame format or dimensions changed",
            ));
        }
        let mut input = self.inner.new_frame();
        for (index, dst) in input.planes.iter_mut().enumerate() {
            let (width, height) = if index == 0 {
                self.size
            } else {
                (self.size.0.div_ceil(2), self.size.1.div_ceil(2))
            };
            let (width, height) = (width as usize, height as usize);
            let stride = video
                .strides
                .get(index)
                .copied()
                .filter(|&stride| stride >= width)
                .ok_or_else(|| Error::invalid_data("invalid AV1 plane stride"))?;
            let src = video
                .plane(index)
                .ok_or_else(|| Error::invalid_data("missing AV1 plane"))?;
            // Limit each copy to the visible row. Chroma and luma may have different padding.
            let dst_stride = dst.cfg.stride;
            for (row, output) in dst
                .data_origin_mut()
                .chunks_mut(dst_stride)
                .take(height)
                .enumerate()
            {
                let input = row
                    .checked_mul(stride)
                    .and_then(|start| src.get(start..)?.get(..width))
                    .ok_or_else(|| Error::invalid_data("truncated AV1 input plane"))?;
                output[..width].copy_from_slice(input);
            }
        }
        let parameters = FrameParameters {
            opaque: Some(Opaque::new(video.pts)),
            frame_type_override: if video.key_frame {
                FrameTypeOverride::Key
            } else {
                FrameTypeOverride::No
            },
            ..FrameParameters::default()
        };
        self.inner
            .send_frame((input, parameters))
            .map_err(|error| Error::invalid_data(format!("AV1 encoder: {error}")))
    }

    fn receive_packet(&mut self) -> Result<Packet> {
        loop {
            match self.inner.receive_packet() {
                Ok(coded) => {
                    let mut packet = Packet::new(coded.data);
                    packet.pts = coded
                        .opaque
                        .and_then(|data| data.downcast::<Timestamp>().ok())
                        .map_or(Timestamp::NONE, |pts| *pts);
                    packet.dts = packet.pts;
                    if coded.frame_type == FrameType::KEY {
                        packet.flags.insert(PacketFlags::KEY);
                    }
                    return Ok(packet);
                }
                Err(EncoderStatus::Encoded) => continue,
                Err(EncoderStatus::NeedMoreData) if !self.eof => return Err(Error::NeedMoreData),
                Err(EncoderStatus::LimitReached) => return Err(Error::Eof),
                Err(error) => return Err(Error::invalid_data(format!("AV1 encoder: {error}"))),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_corrupt_temporal_units_and_invalid_configuration() {
        let mut params = CodecParams::default();
        for bytes in [vec![], vec![0x0a, 0x05, 0x00], vec![0xff, 0xff, 0xff]] {
            let mut decoder = Av1Decoder::new(&params).unwrap();
            assert!(matches!(
                decoder.send_packet(Some(&Packet::new(bytes))),
                Err(Error::InvalidData(_))
            ));
            decoder.send_packet(None).unwrap();
            assert!(matches!(decoder.receive_frame(), Err(Error::Eof)));
        }
        params.extradata = vec![0x81, 0];
        assert!(matches!(
            Av1Decoder::new(&params),
            Err(Error::InvalidData(_))
        ));
    }
}
