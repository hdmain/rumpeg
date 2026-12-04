use rumpeg::format::{FormatContext, MediaIo};
use rumpeg::prelude::*;

fn test_frame(index: i64) -> VideoFrame {
    let mut frame = VideoFrame::alloc(PixelFormat::Yuv420p, 32, 32);
    for (offset, sample) in frame.plane_mut(0).unwrap().iter_mut().enumerate() {
        *sample = 32 + (offset % 32 + offset / 32 + index as usize) as u8 * 3;
    }
    frame.plane_mut(1).unwrap().fill(97);
    frame.plane_mut(2).unwrap().fill(152);
    frame.pts = Timestamp::new(index * 40);
    frame
}

fn assert_quality(source: &VideoFrame, output: &VideoFrame) {
    assert_eq!((source.width, source.height), (output.width, output.height));
    for plane in 0..3 {
        let source = source.plane(plane).unwrap();
        let output = output.plane(plane).unwrap();
        assert_eq!(source.len(), output.len());
        let n = source.len() as f64;
        let mut squared_error = 0.0;
        let (mut sum_a, mut sum_b, mut aa, mut bb, mut ab) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for (&a, &b) in source.iter().zip(output) {
            let (a, b) = (f64::from(a), f64::from(b));
            squared_error += (a - b).powi(2);
            sum_a += a;
            sum_b += b;
            aa += a * a;
            bb += b * b;
            ab += a * b;
        }
        let psnr = 10.0 * (255.0_f64.powi(2) / (squared_error / n)).log10();
        let (a, b) = (sum_a / n, sum_b / n);
        let (c1, c2) = (2.55_f64.powi(2), 7.65_f64.powi(2));
        let ssim = (2.0 * a * b + c1) * (2.0 * (ab / n - a * b) + c2)
            / ((a * a + b * b + c1) * (aa / n - a * a + bb / n - b * b + c2));
        assert!(
            psnr >= 32.0 && ssim >= 0.95,
            "plane {plane}: PSNR={psnr}, SSIM={ssim}"
        );
    }
}

fn mux_roundtrip(codec_id: CodecId) {
    let mut params = CodecParams::video_codec(
        codec_id,
        VideoParams {
            pix_fmt: PixelFormat::Yuv420p,
            width: 32,
            height: 32,
            frame_rate: Rational::new(25, 1),
            sample_aspect_ratio: Rational::one(),
        },
    );
    params.quality = 8;
    params.gop_size = 3;
    for ext in ["webm", "mkv"] {
        let path =
            std::env::temp_dir().join(format!("rumpeg-{codec_id}-{}.{}", std::process::id(), ext));
        let mut encoder = codec::open_encoder(&params).unwrap();
        let mut mux = format::open_output(&path, None).unwrap();
        mux.add_stream(encoder.params().clone()).unwrap();
        let mut packets = Vec::new();
        for index in 0..4 {
            packets.extend(encoder.encode(&Frame::Video(test_frame(index))).unwrap());
        }
        encoder.send_eof().unwrap();
        loop {
            match encoder.receive_packet() {
                Ok(packet) => packets.push(packet),
                Err(Error::Eof) => break,
                Err(error) => panic!("{error}"),
            }
        }
        assert!(packets[0].is_key());
        if matches!(codec_id, CodecId::Vp8 | CodecId::Vp9) {
            assert!(!packets[1].is_key());
            assert!(packets[3].is_key());
        }
        for packet in &packets {
            mux.write_packet(packet).unwrap();
        }
        mux.write_trailer().unwrap();
        drop(mux);
        let mut demux = format::open_input(&path).unwrap();
        let stream = &demux.streams()[0];
        assert_eq!(stream.codec_params.codec_id, codec_id);
        assert_eq!(stream.time_base, Rational::new(1, 1000));
        let mut decoder = codec::open_decoder(&stream.codec_params).unwrap();
        let mut decoded = Vec::new();
        for original in packets {
            let packet = demux.read_packet().unwrap();
            assert_eq!(packet.pts, original.pts);
            assert_eq!(packet.is_key(), original.is_key());
            decoded.extend(decoder.decode(&packet).unwrap());
        }
        assert!(matches!(demux.read_packet(), Err(Error::Eof)));
        decoder.send_eof().unwrap();
        loop {
            match decoder.receive_frame() {
                Ok(frame) => decoded.push(frame),
                Err(Error::Eof) => break,
                Err(error) => panic!("{error}"),
            }
        }
        assert_eq!(decoded.len(), 4);
        for (index, frame) in decoded.into_iter().enumerate() {
            let Frame::Video(frame) = frame else {
                panic!("expected video")
            };
            let source = test_frame(index as i64);
            assert_eq!(frame.pts, source.pts);
            assert_quality(&source, &frame);
        }
        drop(demux);
        std::fs::remove_file(path).unwrap();
    }
}

fn decode_fixture(codec_id: CodecId, bytes: &[u8]) {
    let mut demux = FormatContext::open_io(MediaIo::from_bytes(bytes.to_vec())).unwrap();
    let params = &demux.streams()[0].codec_params;
    assert_eq!(params.codec_id, codec_id);
    let mut decoder = codec::open_decoder(params).unwrap();
    let mut count = 0;
    loop {
        match demux.read_packet() {
            Ok(packet) => count += decoder.decode(&packet).unwrap().len(),
            Err(Error::Eof) => break,
            Err(error) => panic!("{error}"),
        }
    }
    decoder.send_eof().unwrap();
    loop {
        match decoder.receive_frame() {
            Ok(_) => count += 1,
            Err(Error::Eof) => break,
            Err(error) => panic!("{error}"),
        }
    }
    assert_eq!(count, 3);
}

#[test]
fn vp8_roundtrip() {
    mux_roundtrip(CodecId::Vp8);
}

#[test]
fn vp8_decodes_libvpx_webm() {
    // libvpx, testsrc2=size=32x32:rate=25, three frames with a key interval of twelve.
    decode_fixture(CodecId::Vp8, include_bytes!("fixtures/vp8.webm"));
}

#[test]
fn vp9_roundtrip() {
    mux_roundtrip(CodecId::Vp9);
}

#[test]
fn vp9_decodes_10_bit_libvpx_matroska() {
    // libvpx-vp9, lossless profile 2, luma = 257 + x + y, U = 511, V = 513.
    let data = include_bytes!("fixtures/vp9-10bit.mkv");
    decode_fixture(CodecId::Vp9, data);
    let mut demux = FormatContext::open_io(MediaIo::from_bytes(data.to_vec())).unwrap();
    let mut decoder = codec::open_decoder(&demux.streams()[0].codec_params).unwrap();
    let frames = decoder.decode(&demux.read_packet().unwrap()).unwrap();
    let Frame::Video(frame) = &frames[0] else {
        panic!("expected video")
    };
    assert_eq!(frame.format, PixelFormat::Yuv420p10le);
    assert_eq!(frame.strides, [64, 32, 32]);
    for (plane, expected) in [(0, 257u16), (1, 511), (2, 513)] {
        assert_eq!(&frame.plane(plane).unwrap()[..2], &expected.to_le_bytes());
    }
}

#[test]
fn av1_roundtrip() {
    mux_roundtrip(CodecId::Av1);
}

#[test]
fn av1_decodes_libaom_webm() {
    // libaom-av1, testsrc2=size=32x32:rate=25, three frames with a key interval of twelve.
    decode_fixture(CodecId::Av1, include_bytes!("fixtures/av1.webm"));
}

#[test]
fn av1_decodes_10_bit_libaom_matroska() {
    // libaom-av1, lossless, luma = 257 + x + y, U = 511, V = 513.
    let data = include_bytes!("fixtures/av1-10bit.mkv");
    decode_fixture(CodecId::Av1, data);
    let mut demux = FormatContext::open_io(MediaIo::from_bytes(data.to_vec())).unwrap();
    let params = &demux.streams()[0].codec_params;
    assert_eq!(params.extradata.first(), Some(&0x81));
    let mut decoder = codec::open_decoder(params).unwrap();
    let frames = decoder.decode(&demux.read_packet().unwrap()).unwrap();
    let Frame::Video(frame) = &frames[0] else {
        panic!("expected video")
    };
    assert_eq!(frame.format, PixelFormat::Yuv420p10le);
    assert_eq!(frame.strides, [64, 32, 32]);
    for (plane, expected) in [(0, 257u16), (1, 511), (2, 513)] {
        assert_eq!(&frame.plane(plane).unwrap()[..2], &expected.to_le_bytes());
    }
}
