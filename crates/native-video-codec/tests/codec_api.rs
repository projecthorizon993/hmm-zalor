use ctdozlite_native_video_codec::{VideoDecoder, VideoEncoder};

fn red_rgb(width: usize, height: usize) -> Vec<u8> {
    [240, 20, 20].repeat(width * height)
}

fn annexb_nals(bytes: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= bytes.len() {
        let prefix = if bytes[i..].starts_with(&[0, 0, 0, 1]) {
            4
        } else if bytes[i..].starts_with(&[0, 0, 1]) {
            3
        } else {
            i += 1;
            continue;
        };
        starts.push((i, i + prefix));
        i += prefix;
    }
    starts
        .iter()
        .enumerate()
        .map(|(index, (_, begin))| {
            let mut end = starts.get(index + 1).map_or(bytes.len(), |next| next.0);
            while end > *begin && bytes[end - 1] == 0 {
                end -= 1;
            }
            &bytes[*begin..end]
        })
        .collect()
}

/// Round-trip a red and black fixture through OpenH264 and check decoded
/// dimensions, pixel layout, and representative colors.
#[test]
fn native_roundtrip_preserves_dimensions_color_and_black_content() {
    let mut rgb = red_rgb(320, 240);
    for y in 0..240 {
        for x in 0..80 {
            rgb[(y * 320 + x) * 3..(y * 320 + x) * 3 + 3].fill(0);
        }
    }
    let encoded = VideoEncoder::new()
        .unwrap()
        .encode_rgb(&rgb, 320, 240, true)
        .unwrap();
    let frame = VideoDecoder::new()
        .unwrap()
        .decode(&encoded)
        .unwrap()
        .expect("actual native frame");
    assert_eq!(
        (frame.width, frame.height, frame.rgba.len()),
        (320, 240, 320 * 240 * 4)
    );
    let red = &frame.rgba[(120 * 320 + 160) * 4..][..4];
    assert!(
        red[0] > 190 && red[1] < 55 && red[2] < 55 && red[3] == 255,
        "{red:?}"
    );
    assert!(frame.rgba[(120 * 320 + 20) * 4] < 20);
}

#[test]
fn scales_non_four_three_input_with_black_padding() {
    let encoded = VideoEncoder::new()
        .unwrap()
        .encode_rgb(&red_rgb(640, 360), 640, 360, true)
        .unwrap();
    let frame = VideoDecoder::new()
        .unwrap()
        .decode(&encoded)
        .unwrap()
        .unwrap();
    assert!(frame.rgba[(10 * 320 + 160) * 4] < 20);
    assert!(frame.rgba[(120 * 320 + 160) * 4] > 190);
    assert!(frame.rgba[(230 * 320 + 160) * 4] < 20);
}

#[test]
fn forced_idr_contains_fresh_parameter_sets_and_decodes_independently() {
    let mut encoder = VideoEncoder::new().unwrap();
    encoder
        .encode_rgb(&red_rgb(320, 240), 320, 240, false)
        .unwrap();
    encoder
        .encode_rgb(&red_rgb(320, 240), 320, 240, false)
        .unwrap();
    let forced = encoder
        .encode_rgb(&[20, 220, 20].repeat(320 * 240), 320, 240, true)
        .unwrap();
    let frame = VideoDecoder::new()
        .unwrap()
        .decode(&forced)
        .unwrap()
        .unwrap();
    assert!(frame.rgba[(120 * 320 + 160) * 4 + 1] > 170);
}

#[test]
fn rejects_invalid_rgb_and_compressed_input() {
    let mut encoder = VideoEncoder::new().unwrap();
    assert!(encoder.encode_rgb(&[], 0, 240, false).is_err());
    assert!(encoder.encode_rgb(&[0; 3], 320, 240, false).is_err());
    let mut decoder = VideoDecoder::new().unwrap();
    assert!(decoder.decode(&vec![0; 1024 * 1024 + 1]).is_err());
    assert!(decoder.decode(&[0, 0, 1, 0x67, 0xff]).is_err());
    assert!(decoder.decode(&[0, 0, 1, 0x65, 0xff]).unwrap().is_none());
}

/// Check that separately received parameter sets enable IDR decoding
/// until a reset clears them.
#[test]
fn accepts_parameter_sets_delivered_separately_before_idr() {
    let encoded = VideoEncoder::new()
        .unwrap()
        .encode_rgb(&red_rgb(320, 240), 320, 240, true)
        .unwrap();
    let mut decoder = VideoDecoder::new().unwrap();
    let mut slices = Vec::new();
    for nal in annexb_nals(&encoded) {
        let mut unit = vec![0, 0, 0, 1];
        unit.extend_from_slice(nal);
        if matches!(nal[0] & 0x1f, 7 | 8) {
            assert!(decoder.decode(&unit).unwrap().is_none());
        } else {
            slices.extend(unit);
        }
    }
    assert!(decoder.decode(&slices).unwrap().is_some());
    decoder.reset().unwrap();
    assert!(decoder.decode(&slices).unwrap().is_none());
}
