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

fn smallest_budget(name: &str, bytes: &[u8], max_side: u32) -> (usize, BoundedRgbImage) {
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
    println!(
        "{name}: {}x{}, smallest budget {high}, output {}",
        image.image.width,
        image.image.height,
        image.image.pixels.len()
    );
    (high, image)
}

fn hex(value: &str) -> Vec<u8> {
    value
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

fn boxed(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    [&((data.len() + 8) as u32).to_be_bytes()[..], kind, data].concat()
}

fn full_box(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    boxed(kind, &[&[0, 0, 0, 0][..], data].concat())
}

fn escaped(nal: &str, len: usize) -> Vec<u8> {
    let mut nal = hex(nal);
    while nal.len() + 3 <= len {
        nal.extend_from_slice(&[0, 0, 3]);
    }
    nal
}

fn padded_headers_image() -> Vec<u8> {
    let parameters = [
        escaped("40010c01ffff0408000003009fa800000300001eba0240", 65535),
        escaped(
            "4201010408000003009fa800000300001ea0884596eaaf2bc05a020000030002000003003210",
            65535,
        ),
        escaped("4401c173c089", 65535),
    ];
    let slice = escaped("2801af78f85df7e170", 70000);
    let mut config = vec![0; 23];
    config[0] = 1;
    config[21] = 3;
    config[22] = 3;
    for nal in &parameters {
        config.push((nal[0] >> 1) & 63);
        config.extend_from_slice(&1u16.to_be_bytes());
        config.extend_from_slice(&(nal.len() as u16).to_be_bytes());
        config.extend_from_slice(nal);
    }
    let payload = [&(slice.len() as u32).to_be_bytes()[..], &slice].concat();
    let ftyp = boxed(b"ftyp", b"heic\0\0\0\0mif1heic");
    let mut locations = vec![1, 0, 0, 0, 0x44, 0, 0, 1, 0, 1, 0, 0, 0, 0, 0, 1];
    locations.extend_from_slice(&((ftyp.len() + 8) as u32).to_be_bytes());
    locations.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    let item = boxed(
        b"infe",
        &[&[2, 0, 0, 0, 0, 1, 0, 0][..], b"hvc1\0"].concat(),
    );
    let properties = [
        full_box(
            b"ispe",
            &[16u32.to_be_bytes(), 16u32.to_be_bytes()].concat(),
        ),
        boxed(b"hvcC", &config),
    ]
    .concat();
    let associations = [&1u32.to_be_bytes()[..], &[0, 1, 2, 0x81, 0x82]].concat();
    let meta = [
        full_box(b"pitm", &1u16.to_be_bytes()),
        full_box(b"iinf", &[&1u16.to_be_bytes()[..], &item].concat()),
        boxed(b"iloc", &locations),
        boxed(
            b"iprp",
            &[
                boxed(b"ipco", &properties),
                full_box(b"ipma", &associations),
            ]
            .concat(),
        ),
    ]
    .concat();
    [ftyp, boxed(b"mdat", &payload), full_box(b"meta", &meta)].concat()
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
            let (budget, image) = smallest_budget(name, bytes, max_side);
            assert!(budget - image.image.pixels.len() < 2 * 1024 * 1024);
            assert!(matches!(
                decode_bounded(
                    BoundedInput::Bytes(bytes),
                    BoundedDecodeOptions {
                        max_side,
                        max_memory_bytes: budget,
                    },
                ),
                Err(BoundedDecodeError::MemoryBudgetExceeded { .. })
            ));
        }
    }
    smallest_budget("padded headers", &padded_headers_image(), 16);
}
