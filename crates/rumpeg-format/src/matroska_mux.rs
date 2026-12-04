use crate::{IoWriter, Muxer, Stream};
use rumpeg_util::{CodecId, CodecParams, Error, Packet, PixelFormat, Rational, Result};

const TIME_BASE: Rational = Rational::new(1, 1000);

pub(crate) struct MatroskaMuxer {
    doc_type: &'static str,
    streams: Vec<Stream>,
    header_written: bool,
    next_timestamp: Vec<u64>,
}

impl MatroskaMuxer {
    pub(crate) fn new(doc_type: &'static str) -> Self {
        Self {
            doc_type,
            streams: Vec::new(),
            header_written: false,
            next_timestamp: Vec::new(),
        }
    }
}

impl Muxer for MatroskaMuxer {
    fn format_name(&self) -> &'static str {
        self.doc_type
    }

    fn add_stream(&mut self, params: CodecParams) -> Result<usize> {
        if self.header_written {
            return Err(Error::invalid_data(
                "cannot add tracks after the Matroska header",
            ));
        }
        video_codec_name(params.codec_id)?;
        if params.codec_id == CodecId::Av1
            && (params.extradata.len() < 4 || params.extradata[0] != 0x81)
        {
            return Err(Error::invalid_data(
                "Matroska AV1 requires a codec configuration record",
            ));
        }
        let video = params
            .video()
            .ok_or_else(|| Error::invalid_data("missing video parameters"))?;
        if video.width == 0 || video.height == 0 {
            return Err(Error::invalid_data("invalid Matroska video dimensions"));
        }
        let index = self.streams.len();
        let mut stream = Stream::new(index, params);
        stream.time_base = TIME_BASE;
        self.streams.push(stream);
        self.next_timestamp.push(0);
        Ok(index)
    }

    fn streams(&self) -> &[Stream] {
        &self.streams
    }

    fn write_header(&mut self, writer: &mut dyn IoWriter) -> Result<()> {
        if self.header_written {
            return Ok(());
        }
        if self.streams.is_empty() {
            return Err(Error::invalid_data("Matroska requires at least one track"));
        }
        let mut ebml = Vec::new();
        uint(&mut ebml, 0x4286, 1)?;
        uint(&mut ebml, 0x42f7, 1)?;
        uint(&mut ebml, 0x42f2, 4)?;
        uint(&mut ebml, 0x42f3, 8)?;
        element(&mut ebml, 0x4282, self.doc_type.as_bytes())?;
        uint(&mut ebml, 0x4287, 4)?;
        uint(&mut ebml, 0x4285, 2)?;
        let mut header = Vec::new();
        element(&mut header, 0x1a45dfa3, &ebml)?;
        // An unknown-size Segment can be written without rewriting packet data.
        header.extend_from_slice(&0x18538067u32.to_be_bytes());
        header.extend_from_slice(&[0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]);

        let mut info = Vec::new();
        uint(&mut info, 0x2ad7b1, 1_000_000)?;
        element(&mut info, 0x4d80, b"Rumpeg")?;
        element(&mut info, 0x5741, b"Rumpeg")?;
        element(&mut header, 0x1549a966, &info)?;

        let mut tracks = Vec::new();
        for stream in &self.streams {
            let params = &stream.codec_params;
            let video = params
                .video()
                .ok_or_else(|| Error::invalid_data("missing video parameters"))?;
            let track = stream.index as u64 + 1;
            let mut entry = Vec::new();
            uint(&mut entry, 0xd7, track)?;
            uint(&mut entry, 0x73c5, track)?;
            uint(&mut entry, 0x83, 1)?;
            element(
                &mut entry,
                0x86,
                video_codec_name(params.codec_id)?.as_bytes(),
            )?;
            if !params.extradata.is_empty() {
                element(&mut entry, 0x63a2, &params.extradata)?;
            }
            if let Some(duration) = default_duration(video.frame_rate) {
                uint(&mut entry, 0x23e383, duration)?;
            }
            let mut dimensions = Vec::new();
            uint(&mut dimensions, 0xb0, u64::from(video.width))?;
            uint(&mut dimensions, 0xba, u64::from(video.height))?;
            if video.pix_fmt == PixelFormat::Yuv420p10le {
                let mut colour = Vec::new();
                uint(&mut colour, 0x55b2, 10)?;
                element(&mut dimensions, 0x55b0, &colour)?;
            }
            element(&mut entry, 0xe0, &dimensions)?;
            element(&mut tracks, 0xae, &entry)?;
        }
        element(&mut header, 0x1654ae6b, &tracks)?;
        writer.write_all(&header)?;
        self.header_written = true;
        Ok(())
    }

    fn write_packet(&mut self, writer: &mut dyn IoWriter, packet: &Packet) -> Result<()> {
        let stream = self
            .streams
            .get(packet.stream_index)
            .ok_or_else(|| Error::invalid_data("invalid Matroska track index"))?;
        if !self.header_written || packet.data.is_empty() {
            return Err(Error::invalid_data(
                "missing Matroska header or packet payload",
            ));
        }
        let next = &mut self.next_timestamp[packet.stream_index];
        let timestamp = if packet.pts.is_none() {
            *next
        } else {
            u64::try_from(packet.pts.0)
                .map_err(|_| Error::unsupported("negative Matroska packet timestamp"))?
        };
        let duration = u64::try_from(packet.duration)
            .ok()
            .filter(|duration| *duration > 0)
            .or_else(|| {
                let video = stream.codec_params.video()?;
                Some(default_duration(video.frame_rate)? / 1_000_000)
            })
            .unwrap_or(1)
            .max(1);

        // One block per cluster keeps the signed relative timestamp at zero.
        let mut cluster_header = Vec::new();
        let mut timecode = Vec::new();
        uint(&mut timecode, 0xe7, timestamp)?;
        let mut block = Vec::new();
        vint(&mut block, stream.index as u64 + 1)?;
        block.extend_from_slice(&[0, 0, if packet.is_key() { 0x80 } else { 0 }]);
        let mut block_header = vec![0xa3];
        vint(&mut block_header, block.len() as u64 + packet.size() as u64)?;
        cluster_header.extend_from_slice(&0x1f43b675u32.to_be_bytes());
        vint(
            &mut cluster_header,
            (timecode.len() + block_header.len() + block.len()) as u64 + packet.size() as u64,
        )?;
        cluster_header.extend_from_slice(&timecode);
        cluster_header.extend_from_slice(&block_header);
        cluster_header.extend_from_slice(&block);
        writer.write_all(&cluster_header)?;
        writer.write_all(packet.data.as_slice())?;
        *next = timestamp.saturating_add(duration);
        Ok(())
    }

    fn write_trailer(&mut self, writer: &mut dyn IoWriter) -> Result<()> {
        writer.flush()?;
        Ok(())
    }
}

fn video_codec_name(codec: CodecId) -> Result<&'static str> {
    match codec {
        CodecId::Vp8 => Ok("V_VP8"),
        CodecId::Vp9 => Ok("V_VP9"),
        CodecId::Av1 => Ok("V_AV1"),
        _ => Err(Error::unsupported(format!("Matroska muxing for {codec}"))),
    }
}

fn default_duration(rate: Rational) -> Option<u64> {
    (rate.num > 0 && rate.den > 0)
        .then(|| (1_000_000_000 * rate.den as u64 / rate.num as u64).max(1))
}

fn element(out: &mut Vec<u8>, id: u32, data: &[u8]) -> Result<()> {
    out.extend_from_slice(&id.to_be_bytes()[(id.leading_zeros() / 8) as usize..]);
    vint(out, data.len() as u64)?;
    out.extend_from_slice(data);
    Ok(())
}

fn uint(out: &mut Vec<u8>, id: u32, value: u64) -> Result<()> {
    element(
        out,
        id,
        &value.to_be_bytes()[(value.leading_zeros() / 8).min(7) as usize..],
    )
}

fn vint(out: &mut Vec<u8>, value: u64) -> Result<()> {
    let width = (1..=8)
        .find(|width| value < (1u64 << (7 * width)) - 1)
        .ok_or_else(|| Error::invalid_data("Matroska element is too large"))?;
    let coded = value | (1u64 << (7 * width));
    out.extend_from_slice(&coded.to_be_bytes()[8 - width..]);
    Ok(())
}
