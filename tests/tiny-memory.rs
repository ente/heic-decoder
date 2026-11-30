#[path = "../src/bin/support/allocation.rs"]
mod allocation;
use allocation::*;
use heic_decoder::{
    BoundedDecodeError, BoundedDecodeOptions, BoundedInput, BoundedRgbImage, decode_bounded,
    decode_bounded_tiny,
};
use std::sync::atomic::Ordering;

fn decode_within(
    bytes: &[u8],
    max_side: u32,
    budget: usize,
) -> Result<BoundedRgbImage, BoundedDecodeError> {
    let baseline = LIVE.load(Ordering::SeqCst);
    PEAK.store(baseline, Ordering::SeqCst);
    DENIED.store(0, Ordering::SeqCst);
    MAX_LIVE.store(baseline + budget, Ordering::SeqCst);
    ACTIVE.store(true, Ordering::SeqCst);
    let result = decode_bounded_tiny(
        BoundedInput::Bytes(bytes),
        BoundedDecodeOptions {
            max_side,
            max_memory_bytes: budget,
        },
    );
    ACTIVE.store(false, Ordering::SeqCst);
    assert_eq!(DENIED.load(Ordering::SeqCst), 0);
    assert!(PEAK.load(Ordering::SeqCst) - baseline <= budget);
    result
}

fn main() {
    if cfg!(feature = "decoder-tracing") {
        return;
    }
    let mattes = include_bytes!("../src/bounded/testdata/apple-semantic-mattes.heic").as_slice();
    let mut depth = include_bytes!("../src/testdata/apple-alpha-grid-1030x520.heic").to_vec();
    let alpha = b"urn:mpeg:hevc:2015:auxid:1";
    let offset = depth.windows(alpha.len()).position(|w| w == alpha).unwrap();
    depth[offset + alpha.len() - 1] = b'2';
    for (name, bytes) in [("mattes", mattes), ("depth", depth.as_slice())] {
        for max_side in [1030, 400] {
            let expected = decode_bounded(
                BoundedInput::Bytes(bytes),
                BoundedDecodeOptions {
                    max_side,
                    ..Default::default()
                },
            )
            .unwrap();
            let (mut low, mut high) = (64 * 1024, 64 * 1024 * 1024);
            while high - low > 1024 {
                let middle = (low + high) / 2;
                match decode_within(bytes, max_side, middle) {
                    Ok(_) => high = middle,
                    Err(BoundedDecodeError::MemoryBudgetExceeded { .. }) => low = middle,
                    Err(error) => panic!("{name} {max_side}: {error}"),
                }
            }
            let image = decode_within(bytes, max_side, high).unwrap();
            assert_eq!(image.image.pixels, expected.image.pixels);
            let output = image.image.pixels.len();
            assert!(high - output < 2 * 1024 * 1024);
            assert!(matches!(
                decode_bounded(
                    BoundedInput::Bytes(bytes),
                    BoundedDecodeOptions {
                        max_side,
                        max_memory_bytes: high,
                    },
                ),
                Err(BoundedDecodeError::MemoryBudgetExceeded { .. })
            ));
            println!(
                "{name}: {}x{}, smallest budget {high}, output {output}",
                image.image.width, image.image.height
            );
        }
    }
}
