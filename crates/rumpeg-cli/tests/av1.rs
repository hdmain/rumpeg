use rumpeg::prelude::*;
use std::process::Command;

#[test]
fn cli_transcodes_av1_matroska_to_webm() {
    let dir = std::env::temp_dir().join(format!("rumpeg-av1-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let input = dir.join("input.mkv");
    let output = dir.join("output.webm");
    std::fs::write(
        &input,
        include_bytes!("../../rumpeg/tests/fixtures/av1-10bit.mkv"),
    )
    .unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_rumpeg"))
        .args(["convert", "-i"])
        .arg(&input)
        .arg("-o")
        .arg(&output)
        .args(["--c:v", "av1"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let mut demux = format::open_input(&output).unwrap();
    assert_eq!(demux.streams()[0].codec_params.codec_id, CodecId::Av1);
    for pts in [0, 40, 80] {
        assert_eq!(demux.read_packet().unwrap().pts, Timestamp::new(pts));
    }
    assert!(matches!(demux.read_packet(), Err(Error::Eof)));
    drop(demux);
    std::fs::remove_file(input).unwrap();
    std::fs::remove_file(output).unwrap();
    std::fs::remove_dir(dir).unwrap();
}
