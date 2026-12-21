//! What the encoder does with a picture that is encoded again unchanged.
//!
//! `vv-engine` sharpens a still screen by re-encoding it and stops when a
//! pass comes back nearly empty (`vv_engine::refine`). That rests on two
//! things this encoder does, which these tests pin down: a keyframe comes
//! out coarser than what a few more passes reach, and once there is nothing
//! to add a pass is a handful of bytes.

use vv_codec::{EncoderSettings, H264Decoder, H264Encoder};

const W: u32 = 1280;
const H: u32 = 720;
/// `vv_engine::refine` takes a pass this small to mean "nothing added".
const EMPTY_PASS_BYTES: usize = 64;

/// Screen-like content: rows of "text" (hard dark/light edges) over flat
/// panels, scrolled by `scroll` pixels.
fn screen(scroll: u32) -> Vec<u8> {
    let mut seed = 0x9E37_79B9u32;
    let glyphs: Vec<bool> = (0..(W / 2) as usize * 2000)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed.is_multiple_of(3)
        })
        .collect();
    let mut out = Vec::with_capacity((W * H * 4) as usize);
    for y in 0..H {
        let line = (y + scroll) / 18;
        let in_text_row = (y + scroll) % 18 < 11;
        for x in 0..W {
            let ink = in_text_row && glyphs[(line as usize * 131 + (x / 2) as usize) % glyphs.len()];
            let panel: u8 = if (x / 320 + line / 8).is_multiple_of(2) { 245 } else { 228 };
            let v = if ink { 20 } else { panel };
            out.extend_from_slice(&[v, v, v.saturating_sub(6), 255]);
        }
    }
    out
}

/// Peak signal-to-noise ratio of what the viewer sees against the original.
fn psnr(original: &[u8], decoded: &[u32]) -> f64 {
    let mut squared_error = 0f64;
    for (px, d) in original.as_chunks::<4>().0.iter().zip(decoded) {
        for (channel, shift) in [(px[0], 16), (px[1], 8), (px[2], 0)] {
            let diff = f64::from(channel) - f64::from((d >> shift) & 0xff);
            squared_error += diff * diff;
        }
    }
    let mean = squared_error / (original.len() as f64 / 4.0 * 3.0);
    10.0 * (255.0f64 * 255.0 / mean.max(1e-9)).log10()
}

struct Stream {
    encoder: H264Encoder,
    decoder: H264Decoder,
    /// Quality of the last picture the viewer was shown.
    shown: f64,
}

impl Stream {
    fn new() -> Self {
        let encoder = H264Encoder::new(W, H, EncoderSettings::default()).unwrap();
        Self { encoder, decoder: H264Decoder::new().unwrap(), shown: 0.0 }
    }

    /// Encodes `image`; returns the size of what came out (`None` if the
    /// rate control skipped it).
    fn encode(&mut self, image: &[u8]) -> Option<usize> {
        let frame = self.encoder.encode_rgba(image, W, H).unwrap()?;
        if let Some(decoded) = self.decoder.decode(&frame.data).unwrap() {
            self.shown = psnr(image, &decoded.xrgb);
        }
        Some(frame.data.len())
    }

    /// Encodes `image` again until two passes in a row add nothing. Returns
    /// the sizes of the passes that did add something.
    fn refine(&mut self, image: &[u8]) -> Vec<usize> {
        let (mut useful, mut empty) = (Vec::new(), 0);
        for _ in 0..45 {
            match self.encode(image) {
                Some(bytes) if bytes <= EMPTY_PASS_BYTES => {
                    empty += 1;
                    if empty == 2 {
                        return useful;
                    }
                }
                Some(bytes) => {
                    empty = 0;
                    useful.push(bytes);
                }
                None => {}
            }
        }
        panic!("the encoder never reported it was done: {useful:?}");
    }
}

#[test]
fn the_first_frame_of_a_session_sharpens_when_encoded_again() {
    let image = screen(0);
    let mut stream = Stream::new();
    let keyframe = stream.encode(&image).expect("the first frame is never skipped");
    let coarse = stream.shown;

    let passes = stream.refine(&image);
    let gained = stream.shown - coarse;
    println!(
        "keyframe {keyframe} bytes at {coarse:.1} dB; {} passes, {} bytes -> {:.1} dB",
        passes.len(),
        passes.iter().sum::<usize>(),
        stream.shown
    );
    assert!(gained >= 2.0, "refining gained only {gained:.1} dB");
    assert!(
        passes.iter().sum::<usize>() < keyframe / 2,
        "and for a fraction of what the keyframe cost: {passes:?} vs {keyframe}"
    );
}

#[test]
fn after_motion_there_is_nothing_left_to_refine() {
    let mut stream = Stream::new();
    let mut last = Vec::new();
    for step in 0..30 {
        last = screen(step * 7);
        stream.encode(&last);
    }
    let after_motion = stream.shown;

    let passes = stream.refine(&last);
    assert!(passes.is_empty(), "the encoder was already at its steady quality: {passes:?}");
    assert!((stream.shown - after_motion).abs() < 0.2);
}

#[test]
fn a_keyframe_in_the_middle_of_a_session_is_coarser_and_recovers() {
    // What a viewer asks for after losing packets, or on reconnecting.
    let image = screen(0);
    let mut stream = Stream::new();
    stream.encode(&image);
    stream.refine(&image);
    let steady = stream.shown;

    stream.encoder.request_keyframe();
    stream.encode(&image).expect("a requested keyframe is not skipped");
    let after_keyframe = stream.shown;
    assert!(after_keyframe < steady - 2.0, "{after_keyframe:.1} dB vs {steady:.1} dB before it");

    stream.refine(&image);
    assert!(stream.shown > after_keyframe + 2.0, "{:.1} dB after refining", stream.shown);
}
