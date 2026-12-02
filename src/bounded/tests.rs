use super::*;

fn hex(value: &str) -> Vec<u8> {
    value
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

fn nal_sets() -> [Vec<u8>; 4] {
    [
        hex("40010c01ffff0408000003009fa800000300001eba0240"),
        hex("4201010408000003009fa800000300001ea0884596eaaf2bc05a020000030002000003003210"),
        hex("4401c173c089"),
        hex("2801af78f85df7e170"),
    ]
}

fn box_bytes(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut result = ((data.len() + 8) as u32).to_be_bytes().to_vec();
    result.extend_from_slice(kind);
    result.extend_from_slice(data);
    result
}

fn full_box(kind: &[u8; 4], version: u8, data: &[u8]) -> Vec<u8> {
    box_bytes(kind, &[&[version, 0, 0, 0], data].concat())
}

fn configuration(sps: &[u8]) -> Vec<u8> {
    configuration_with_pps(sps, &nal_sets()[2])
}

fn configuration_with_pps(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let nals = nal_sets();
    let mut result = vec![0; 23];
    result[0] = 1;
    result[21] = 3;
    result[22] = 3;
    for nal in [nals[0].as_slice(), sps, pps] {
        result.push((nal[0] >> 1) & 63);
        result.extend_from_slice(&1u16.to_be_bytes());
        result.extend_from_slice(&(nal.len() as u16).to_be_bytes());
        result.extend_from_slice(nal);
    }
    result
}

fn fixture(configs: &[Vec<u8>], payload: &[u8], extra_properties: &[Vec<u8>]) -> Vec<u8> {
    fixture_with_exif(configs, payload, extra_properties, None)
}

fn fixture_with_exif(
    configs: &[Vec<u8>],
    payload: &[u8],
    extra_properties: &[Vec<u8>],
    orientation: Option<u8>,
) -> Vec<u8> {
    fixture_with_exif_info(
        configs,
        payload,
        extra_properties,
        &(0..extra_properties.len()).collect::<Vec<_>>(),
        &[],
        orientation,
        b"Exif\0",
    )
}

fn fixture_with_exif_info(
    configs: &[Vec<u8>],
    payload: &[u8],
    extra_properties: &[Vec<u8>],
    primary_extras: &[usize],
    tile_extras: &[usize],
    orientation: Option<u8>,
    exif_info: &[u8],
) -> Vec<u8> {
    fixture_with_canvas(
        configs,
        payload,
        extra_properties,
        primary_extras,
        &vec![tile_extras; configs.len()],
        orientation,
        exif_info,
        (configs.len() as u32 * 16 - 1, 15),
    )
}

#[allow(clippy::too_many_arguments)]
fn fixture_with_canvas(
    configs: &[Vec<u8>],
    payload: &[u8],
    extra_properties: &[Vec<u8>],
    primary_extras: &[usize],
    tile_extras: &[&[usize]],
    orientation: Option<u8>,
    exif_info: &[u8],
    (width, height): (u32, u32),
) -> Vec<u8> {
    let count = configs.len() as u16;
    let primary = count + 1;
    let item_count = primary + u16::from(orientation.is_some());
    let descriptor = [
        vec![0, 0, 0, count as u8 - 1],
        (width as u16).to_be_bytes().to_vec(),
        (height as u16).to_be_bytes().to_vec(),
    ]
    .concat();
    let payload = [&(payload.len() as u32).to_be_bytes()[..], payload].concat();
    let mut info = item_count.to_be_bytes().to_vec();
    let mut locations = vec![0x44, 0];
    locations.extend_from_slice(&item_count.to_be_bytes());
    let mut associations = u32::from(primary).to_be_bytes().to_vec();
    for id in 1..=primary {
        info.extend(full_box(
            b"infe",
            2,
            &[
                &id.to_be_bytes()[..],
                &[0, 0],
                if id == primary { b"grid" } else { b"hvc1" },
                &[0],
            ]
            .concat(),
        ));
        locations.extend_from_slice(&id.to_be_bytes());
        locations.extend_from_slice(&[0, 1, 0, 0, 0, 1]);
        locations.extend_from_slice(
            &(if id == primary { 0 } else { descriptor.len() } as u32).to_be_bytes(),
        );
        locations.extend_from_slice(
            &(if id == primary {
                descriptor.len()
            } else {
                payload.len()
            } as u32)
                .to_be_bytes(),
        );
        associations.extend_from_slice(&id.to_be_bytes());
        if id == primary {
            associations.push(1 + primary_extras.len() as u8);
            associations.push(0x82);
            for i in primary_extras {
                associations.push(0x80 | (3 + configs.len() + i) as u8);
            }
        } else {
            let tile_extras = tile_extras.get(usize::from(id) - 1).copied().unwrap_or(&[]);
            associations.extend_from_slice(&[
                2 + tile_extras.len() as u8,
                0x81,
                0x80 | (id + 2) as u8,
            ]);
            for i in tile_extras {
                associations.push(0x80 | (3 + configs.len() + i) as u8);
            }
        }
    }
    let mut exif = Vec::new();
    if let Some(orientation) = orientation {
        exif = hex("0000000049492a0008000000010012010300010000000100000000000000");
        exif[22] = orientation;
        info.extend(full_box(
            b"infe",
            2,
            &[&item_count.to_be_bytes()[..], &[0, 0], exif_info].concat(),
        ));
        locations.extend_from_slice(&item_count.to_be_bytes());
        locations.extend_from_slice(&[0, 1, 0, 0, 0, 1]);
        locations.extend_from_slice(&((descriptor.len() + payload.len()) as u32).to_be_bytes());
        locations.extend_from_slice(&(exif.len() as u32).to_be_bytes());
    }
    let mut properties = full_box(
        b"ispe",
        0,
        &[16u32.to_be_bytes(), 16u32.to_be_bytes()].concat(),
    );
    properties.extend(full_box(
        b"ispe",
        0,
        &[width.to_be_bytes(), height.to_be_bytes()].concat(),
    ));
    for config in configs {
        properties.extend(box_bytes(b"hvcC", config));
    }
    for property in extra_properties {
        properties.extend(property);
    }
    let mut references = [primary.to_be_bytes(), count.to_be_bytes()].concat();
    for id in 1..=count {
        references.extend_from_slice(&id.to_be_bytes());
    }
    let mut references = box_bytes(b"dimg", &references);
    if orientation.is_some() {
        references.extend(box_bytes(
            b"cdsc",
            &[
                item_count.to_be_bytes(),
                1u16.to_be_bytes(),
                primary.to_be_bytes(),
            ]
            .concat(),
        ));
    }
    let meta = [
        full_box(b"pitm", 0, &primary.to_be_bytes()),
        full_box(b"iinf", 0, &info),
        full_box(b"iloc", 1, &locations),
        box_bytes(
            b"iprp",
            &[
                box_bytes(b"ipco", &properties),
                full_box(b"ipma", 0, &associations),
            ]
            .concat(),
        ),
        full_box(b"iref", 0, &references),
        box_bytes(b"idat", &[descriptor, payload, exif].concat()),
    ]
    .concat();
    [
        box_bytes(b"ftyp", b"heic\0\0\0\0mif1heic"),
        full_box(b"meta", 0, &meta),
    ]
    .concat()
}

#[derive(Clone, Copy)]
enum Primary {
    Single,
    Grid,
}

fn coded_fixture(
    primary: Primary,
    config: &[u8],
    dimensions: (u32, u32),
    nals: &[&[u8]],
    extra_properties: &[Vec<u8>],
    orientation: Option<u8>,
) -> Vec<u8> {
    let ftyp = box_bytes(b"ftyp", b"heic\0\0\0\0mif1heic");
    let payload: Vec<u8> = nals
        .iter()
        .flat_map(|nal| [&(nal.len() as u32).to_be_bytes()[..], nal].concat())
        .collect();
    let descriptor = [
        vec![0, 0, 0, 0],
        (dimensions.0 as u16).to_be_bytes().to_vec(),
        (dimensions.1 as u16).to_be_bytes().to_vec(),
    ]
    .concat();
    let exif = orientation.map(|orientation| {
        let mut exif = hex("0000000049492a0008000000010012010300010000000100000000000000");
        exif[22] = orientation;
        exif
    });
    let grid = matches!(primary, Primary::Grid);
    let mut items = vec![(b"hvc1\0".as_slice(), payload.as_slice())];
    if grid {
        items.push((b"grid\0", &descriptor));
    }
    let primary_id = items.len() as u16;
    if let Some(exif) = &exif {
        items.push((b"Exif\0", exif));
    }
    let item_count = items.len() as u16;
    let mut data = Vec::new();
    let mut info = item_count.to_be_bytes().to_vec();
    let mut locations = vec![0x44, 0];
    locations.extend_from_slice(&item_count.to_be_bytes());
    for (id, (kind, bytes)) in (1u16..).zip(&items) {
        info.extend(full_box(
            b"infe",
            2,
            &[&id.to_be_bytes()[..], &[0, 0], kind].concat(),
        ));
        locations.extend_from_slice(&id.to_be_bytes());
        locations.extend_from_slice(&[0, 0, 0, 0, 0, 1]);
        locations.extend_from_slice(&((ftyp.len() + 8 + data.len()) as u32).to_be_bytes());
        locations.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        data.extend_from_slice(bytes);
    }
    let mut properties = full_box(
        b"ispe",
        0,
        &[dimensions.0.to_be_bytes(), dimensions.1.to_be_bytes()].concat(),
    );
    properties.extend(box_bytes(b"hvcC", config));
    let mut extras = Vec::new();
    for (i, property) in extra_properties.iter().enumerate() {
        properties.extend(property);
        extras.push(0x80 | (3 + i) as u8);
    }
    let mut associations = u32::from(primary_id).to_be_bytes().to_vec();
    let coded = [&[0x81, 0x82][..], if grid { &[] } else { &extras }].concat();
    associations.extend_from_slice(&1u16.to_be_bytes());
    associations.push(coded.len() as u8);
    associations.extend(coded);
    if grid {
        associations.extend_from_slice(&primary_id.to_be_bytes());
        associations.push(1 + extras.len() as u8);
        associations.push(0x81);
        associations.extend(&extras);
    }
    let mut references = Vec::new();
    if grid {
        references.extend(box_bytes(
            b"dimg",
            &[primary_id, 1, 1].map(u16::to_be_bytes).concat(),
        ));
    }
    if exif.is_some() {
        references.extend(box_bytes(
            b"cdsc",
            &[item_count, 1, primary_id].map(u16::to_be_bytes).concat(),
        ));
    }
    let mut meta = [
        full_box(b"pitm", 0, &primary_id.to_be_bytes()),
        full_box(b"iinf", 0, &info),
        full_box(b"iloc", 1, &locations),
        box_bytes(
            b"iprp",
            &[
                box_bytes(b"ipco", &properties),
                full_box(b"ipma", 0, &associations),
            ]
            .concat(),
        ),
    ]
    .concat();
    if !references.is_empty() {
        meta.extend(full_box(b"iref", 0, &references));
    }
    [ftyp, box_bytes(b"mdat", &data), full_box(b"meta", 0, &meta)].concat()
}

fn read_ue(bits: &[bool], position: &mut usize) -> u32 {
    let mut zeros = 0;
    while !bits[*position] {
        zeros += 1;
        *position += 1;
    }
    *position += 1;
    let mut value = 1;
    for _ in 0..zeros {
        value = (value << 1) | u32::from(bits[*position]);
        *position += 1;
    }
    value - 1
}

fn write_ue(bits: &mut Vec<bool>, value: u32) {
    let value = value + 1;
    let width = 32 - value.leading_zeros();
    bits.extend(std::iter::repeat_n(false, (width - 1) as usize));
    for i in (0..width).rev() {
        bits.push(value & (1 << i) != 0);
    }
}

fn huge_cropped_sps() -> Vec<u8> {
    sps_with_size(16384, 16384, Some([0, 8184, 0, 8184]))
}

fn sps_with_size(width: u32, height: u32, crop: Option<[u32; 4]>) -> Vec<u8> {
    let nals = nal_sets();
    let sps = crate::heic_decoder::hevc::bitstream::parse_single_nal(&nals[1]).unwrap();
    let mut bits: Vec<bool> = sps
        .payload
        .iter()
        .flat_map(|byte| (0..8).rev().map(move |i| byte & (1 << i) != 0))
        .collect();
    let mut cursor = 104;
    read_ue(&bits, &mut cursor);
    assert_eq!(read_ue(&bits, &mut cursor), 1);
    let start = cursor;
    assert_eq!(read_ue(&bits, &mut cursor), 16);
    assert_eq!(read_ue(&bits, &mut cursor), 16);
    assert!(!bits[cursor]);
    cursor += 1;
    let mut replacement = Vec::new();
    write_ue(&mut replacement, width);
    write_ue(&mut replacement, height);
    replacement.push(crop.is_some());
    for offset in crop.into_iter().flatten() {
        write_ue(&mut replacement, offset);
    }
    bits.splice(start..cursor, replacement);
    nal_from_bits(&nals[1][..2], bits)
}

fn nal_from_bits(header: &[u8], mut bits: Vec<bool>) -> Vec<u8> {
    while !bits.len().is_multiple_of(8) {
        bits.push(false);
    }
    let raw: Vec<u8> = bits
        .chunks_exact(8)
        .map(|b| b.iter().fold(0, |v, &bit| (v << 1) | u8::from(bit)))
        .collect();
    let mut result = header.to_vec();
    let mut zeros = 0;
    for byte in raw {
        if zeros >= 2 && byte <= 3 {
            result.push(3);
            zeros = 0;
        }
        result.push(byte);
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    result
}

fn sps_with_ctb_sizes(minimum: u32, difference: u32) -> Vec<u8> {
    let nals = nal_sets();
    let sps = crate::heic_decoder::hevc::bitstream::parse_single_nal(&nals[1]).unwrap();
    let mut bits: Vec<bool> = sps
        .payload
        .iter()
        .flat_map(|byte| (0..8).rev().map(move |i| byte & (1 << i) != 0))
        .collect();
    let mut cursor = 104;
    for _ in 0..4 {
        read_ue(&bits, &mut cursor);
    }
    assert!(!bits[cursor]);
    cursor += 1;
    for _ in 0..3 {
        read_ue(&bits, &mut cursor);
    }
    cursor += 1;
    for _ in 0..3 {
        read_ue(&bits, &mut cursor);
    }
    let start = cursor;
    read_ue(&bits, &mut cursor);
    read_ue(&bits, &mut cursor);
    let mut replacement = Vec::new();
    write_ue(&mut replacement, minimum);
    write_ue(&mut replacement, difference);
    bits.splice(start..cursor, replacement);
    nal_from_bits(&nals[1][..2], bits)
}

fn sps_with_bit_depths(luma: u32, chroma: u32) -> Vec<u8> {
    let nals = nal_sets();
    let sps = crate::heic_decoder::hevc::bitstream::parse_single_nal(&nals[1]).unwrap();
    let mut bits: Vec<bool> = sps
        .payload
        .iter()
        .flat_map(|byte| (0..8).rev().map(move |i| byte & (1 << i) != 0))
        .collect();
    let mut cursor = 104;
    for _ in 0..4 {
        read_ue(&bits, &mut cursor);
    }
    assert!(!bits[cursor]);
    cursor += 1;
    let start = cursor;
    read_ue(&bits, &mut cursor);
    read_ue(&bits, &mut cursor);
    let mut replacement = Vec::new();
    write_ue(&mut replacement, luma);
    write_ue(&mut replacement, chroma);
    bits.splice(start..cursor, replacement);
    nal_from_bits(&nals[1][..2], bits)
}

#[test]
fn hevc_sps_rejects_unsupported_bit_depths() {
    for (luma, chroma) in [(9, 0), (0, 9), (300, 0), (u32::MAX - 1, 0)] {
        let sps = sps_with_bit_depths(luma, chroma);
        let nal = crate::heic_decoder::hevc::bitstream::parse_single_nal(&sps).unwrap();
        assert!(
            crate::heic_decoder::hevc::params::parse_sps(&nal.payload).is_err(),
            "bit depths ({luma}, {chroma}) must be rejected"
        );
    }
    let sps = sps_with_bit_depths(8, 8);
    let nal = crate::heic_decoder::hevc::bitstream::parse_single_nal(&sps).unwrap();
    let parsed = crate::heic_decoder::hevc::params::parse_sps(&nal.payload).unwrap();
    assert_eq!(parsed.bit_depth_y(), 16);
    assert_eq!(parsed.bit_depth_c(), 16);
}

#[test]
fn hevc_preflight_rejects_invalid_ctb_fields_without_panicking() {
    for (minimum, difference) in [(0, 0), (0, 4), (0, 30), (253, 0), (0, 255), (255, 255)] {
        let config = configuration(&sps_with_ctb_sizes(minimum, difference));
        let input = fixture(&[config], &nal_sets()[3], &[]);
        let crate::isobmff::HeicPrimaryItemDataWithGrid::Grid(grid) =
            crate::isobmff::extract_primary_heic_item_data_with_grid(&input).unwrap()
        else {
            panic!("expected grid");
        };
        let tile = &grid.tiles[0];
        let guardrails = crate::DecodeGuardrails::default();
        for error in [
            crate::geometry::preflight_grid(&grid, &guardrails).unwrap_err(),
            crate::geometry::preflight_hevc(&tile.hvcc, &tile.payload, Some((16, 16)), &guardrails)
                .unwrap_err(),
        ] {
            assert_eq!(error.category(), crate::DecodeErrorCategory::MalformedInput);
        }
    }
}

#[test]
fn hevc_preflight_accepts_legal_ctb_sizes() {
    for (minimum, difference) in [(0, 1), (0, 2), (0, 3), (3, 0)] {
        let config = configuration(&sps_with_ctb_sizes(minimum, difference));
        let input = fixture(&[config], &nal_sets()[3], &[]);
        let crate::isobmff::HeicPrimaryItemDataWithGrid::Grid(grid) =
            crate::isobmff::extract_primary_heic_item_data_with_grid(&input).unwrap()
        else {
            panic!("expected grid");
        };
        let tile = &grid.tiles[0];
        let guardrails = crate::DecodeGuardrails::default();
        crate::geometry::preflight_grid(&grid, &guardrails).unwrap();
        crate::geometry::preflight_hevc(&tile.hvcc, &tile.payload, Some((16, 16)), &guardrails)
            .unwrap();
    }
}

#[test]
fn oversized_grid_with_invalid_ctb_returns_a_public_error() {
    let sps =
        hex("4201010408000003009fa800000300001ea000271084596e83caf2bc05a0200000030020000003032100");
    let parsed = crate::hevc_sps_from_nal(&sps, 0).unwrap();
    assert_eq!(parsed.pic_width_in_luma_samples, 20_000);
    assert_eq!(parsed.log2_ctb_size(), 33);
    let input = fixture(&[configuration(&sps)], &nal_sets()[3], &[]);
    for error in [
        crate::decode_primary_heic_to_image(&input).unwrap_err(),
        crate::decode_primary_heic_to_metadata(&input).unwrap_err(),
    ] {
        assert_eq!(error.category(), crate::DecodeErrorCategory::MalformedInput);
    }
}

#[test]
fn grid_decoded_byte_limit_retains_public_resource_category() {
    let mut filler = vec![0xff; 24 * 1024 * 1024];
    filler[..2].copy_from_slice(&[0x4c, 0x01]);
    *filler.last_mut().unwrap() = 0x80;
    let input = fixture(&[configuration(&nal_sets()[1])], &filler, &[]);
    for error in [
        crate::decode_primary_heic_to_image(&input).unwrap_err(),
        crate::decode_primary_heic_to_metadata(&input).unwrap_err(),
    ] {
        assert!(matches!(
            error,
            crate::DecodeHeicError::Guardrail(
                crate::DecodeGuardrailError::DecodedByteCountExceeded {
                    stage: "HEVC tile",
                    ..
                }
            )
        ));
        assert_eq!(error.category(), crate::DecodeErrorCategory::ResourceLimit);
        assert!(matches!(
            crate::DecodeError::from(error),
            crate::DecodeError::Guardrail(
                crate::DecodeGuardrailError::DecodedByteCountExceeded { .. }
            )
        ));
    }
}

#[test]
fn legacy_hevc_allocation_failure_retains_bounded_error_variant() {
    let error = BoundedDecodeError::from(crate::heic_decoder::HevcError::DecodingError(
        "allocation failed",
    ));
    assert!(matches!(error, BoundedDecodeError::AllocationFailed));
}

#[cfg(not(feature = "decoder-tracing"))]
fn scaling_list_parameter_set(parameter: usize, dc: i32, delta: i32, reference: u32) -> Vec<u8> {
    let nals = nal_sets();
    let nal = crate::heic_decoder::hevc::bitstream::parse_single_nal(&nals[parameter]).unwrap();
    let mut bits: Vec<bool> = nal
        .payload
        .iter()
        .flat_map(|byte| (0..8).rev().map(move |i| byte & (1 << i) != 0))
        .collect();
    let mut cursor = if parameter == 1 { 104 } else { 0 };
    if parameter == 1 {
        for _ in 0..4 {
            read_ue(&bits, &mut cursor);
        }
        assert!(!bits[cursor]);
        cursor += 1;
        for _ in 0..3 {
            read_ue(&bits, &mut cursor);
        }
        cursor += 1;
        for _ in 0..9 {
            read_ue(&bits, &mut cursor);
        }
    } else {
        assert_eq!(parameter, 2);
        for _ in 0..2 {
            read_ue(&bits, &mut cursor);
        }
        cursor += 7;
        for _ in 0..3 {
            read_ue(&bits, &mut cursor);
        }
        cursor += 2;
        let cu_qp_delta_enabled = bits[cursor];
        cursor += 1;
        if cu_qp_delta_enabled {
            read_ue(&bits, &mut cursor);
        }
        for _ in 0..2 {
            read_ue(&bits, &mut cursor);
        }
        cursor += 4;
        assert!(!bits[cursor] && !bits[cursor + 1]);
        cursor += 3;
        let deblocking_filter_control_present = bits[cursor];
        cursor += 1;
        if deblocking_filter_control_present {
            cursor += 1;
            let deblocking_filter_disabled = bits[cursor];
            cursor += 1;
            if !deblocking_filter_disabled {
                for _ in 0..2 {
                    read_ue(&bits, &mut cursor);
                }
            }
        }
    }
    assert!(!bits[cursor]);
    let mut inserted = vec![true; if parameter == 1 { 2 } else { 1 }];
    let signed_code = |value: i32| {
        if value > 0 {
            value as u32 * 2 - 1
        } else {
            value.unsigned_abs() * 2
        }
    };
    for size in 0..4 {
        for matrix in (0..6).step_by(if size == 3 { 3 } else { 1 }) {
            inserted.push(size != 3);
            if size == 3 {
                write_ue(&mut inserted, if matrix == 0 { 0 } else { reference });
            } else {
                if size > 1 {
                    write_ue(&mut inserted, signed_code(dc));
                }
                for _ in 0..if size == 0 { 16 } else { 64 } {
                    write_ue(&mut inserted, signed_code(delta));
                }
            }
        }
    }
    bits.splice(cursor..cursor + 1, inserted);
    nal_from_bits(&nals[parameter][..2], bits)
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn public_decode_rejects_malformed_scaling_lists_in_sps_and_pps() {
    for parameter in [1, 2] {
        for (dc, delta, reference, message) in [
            (8, i32::MAX, 0, "scaling list coefficient delta"),
            (8, -i32::MAX, 0, "scaling list coefficient delta"),
            (8, 128, 0, "scaling list coefficient delta"),
            (8, -129, 0, "scaling list coefficient delta"),
            (i32::MAX, 0, 0, "scaling list DC coefficient"),
            (-i32::MAX, 0, 0, "scaling list DC coefficient"),
            (248, 0, 0, "scaling list DC coefficient"),
            (-8, 0, 0, "scaling list DC coefficient"),
            (8, 0, 2, "scaling list matrix reference"),
            (8, 0, u32::MAX - 1, "scaling list matrix reference"),
        ] {
            let mut nals = nal_sets();
            nals[parameter] = scaling_list_parameter_set(parameter, dc, delta, reference);
            let bytes = fixture(&[configuration_with_pps(&nals[1], &nals[2])], &nals[3], &[]);
            assert!(matches!(
                decode_bounded(BoundedInput::Bytes(&bytes), Default::default()),
                Err(BoundedDecodeError::Decode(error))
                    if error == format!("invalid bitstream: {message}")
            ));
        }
    }
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn public_decode_accepts_scaling_list_boundaries_like_normal_decode() {
    for parameter in [1, 2] {
        for (dc, delta, reference) in [(-7, -128, 0), (247, 127, 1), (8, 0, 1)] {
            let mut nals = nal_sets();
            nals[parameter] = scaling_list_parameter_set(parameter, dc, delta, reference);
            let bytes = fixture(&[configuration_with_pps(&nals[1], &nals[2])], &nals[3], &[]);
            let normal = crate::decode_bytes_to_rgb8(&bytes).unwrap();
            let bounded = decode_bounded(BoundedInput::Bytes(&bytes), Default::default()).unwrap();
            assert_eq!(
                (bounded.image.width, bounded.image.height),
                (normal.width, normal.height)
            );
            assert_eq!(bounded.image.pixels, normal.pixels);
        }
    }
}

#[test]
fn rejects_oversized_first_and_late_coded_frames_before_reconstruction() {
    let nals = nal_sets();
    let small = configuration(&nals[1]);
    let huge = configuration(&huge_cropped_sps());
    for configs in [[huge.clone(), small.clone()], [small.clone(), huge.clone()]] {
        let bytes = fixture(&configs, &nals[3], &[]);
        let budget = memory::Budget::new(128 * 1024 * 1024);
        let mut source = container::Source::new(BoundedInput::Bytes(&bytes)).unwrap();
        let metadata = source.metadata(&budget).unwrap();
        let index = container::Index::parse(&metadata, source.len(), &budget).unwrap();
        assert!(matches!(
            grid::Grid::preflight(&index, &mut source, &budget),
            Err(BoundedDecodeError::MemoryBudgetExceeded {
                stage: "tile reconstruction",
                ..
            })
        ));
    }
}

#[test]
fn rejects_payload_parameter_set_replacement() {
    let nals = nal_sets();
    let config = configuration(&nals[1]);
    let huge = huge_cropped_sps();
    let payload = [
        &(huge.len() as u32).to_be_bytes()[..],
        &huge,
        &(nals[3].len() as u32).to_be_bytes(),
        &nals[3],
    ]
    .concat();
    assert!(matches!(
        codec::prepare(&config, &payload),
        Err(BoundedDecodeError::Unsupported(
            "replacement parameter sets"
        ))
    ));
}

#[test]
fn budget_reservations_survive_until_their_buffers_are_dropped() {
    let budget = memory::Budget::new(1024);
    let buffer = budget.zeroed::<u8>(1024, "test").unwrap();
    assert!(matches!(
        budget.zeroed::<u8>(1, "test"),
        Err(BoundedDecodeError::MemoryBudgetExceeded { .. })
    ));
    drop(buffer);
    assert_eq!(budget.available(), 1024);
}

#[test]
fn rejects_untrusted_container_counts_without_growing_indexes() {
    let nals = nal_sets();
    let original = fixture(&[configuration(&nals[1])], &nals[3], &[]);
    for (kind, relative, value) in [
        (b"iinf", 4, vec![255; 2]),
        (b"iloc", 6, vec![255; 2]),
        (b"ipma", 4, vec![255; 4]),
    ] {
        let mut bytes = original.clone();
        let offset = bytes.windows(4).position(|b| b == kind).unwrap() + 4 + relative;
        bytes[offset..offset + value.len()].copy_from_slice(&value);
        let budget = memory::Budget::new(64 * 1024);
        let mut source = container::Source::new(BoundedInput::Bytes(&bytes)).unwrap();
        let metadata = source.metadata(&budget).unwrap();
        assert!(matches!(
            container::Index::parse(&metadata, source.len(), &budget),
            Err(BoundedDecodeError::Malformed(_) | BoundedDecodeError::LimitExceeded(_))
        ));
        assert!(budget.available() > 60 * 1024);
    }
}

#[test]
fn rejects_required_unknown_properties_and_auxiliary_primaries() {
    let nals = nal_sets();
    for property in [
        box_bytes(b"junk", &[]),
        full_box(b"auxC", 0, b"urn:mpeg:hevc:2015:auxid:1\0"),
    ] {
        let bytes = fixture(&[configuration(&nals[1])], &nals[3], &[property]);
        let budget = memory::Budget::new(128 * 1024 * 1024);
        let mut source = container::Source::new(BoundedInput::Bytes(&bytes)).unwrap();
        let metadata = source.metadata(&budget).unwrap();
        let index = container::Index::parse(&metadata, source.len(), &budget).unwrap();
        assert!(matches!(
            grid::Grid::preflight(&index, &mut source, &budget),
            Err(BoundedDecodeError::Unsupported(_))
        ));
    }
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn public_decode_ignores_known_semantic_mattes_and_rejects_unknown_auxiliaries() {
    let bytes = include_bytes!("testdata/apple-semantic-mattes.heic");
    let normal = crate::decode_bytes_to_rgb8(bytes).unwrap();
    let bounded = decode_bounded(BoundedInput::Bytes(bytes), Default::default()).unwrap();
    assert_eq!((normal.width, normal.height), (1024, 1024));
    assert_eq!((bounded.image.width, bounded.image.height), (1024, 1024));
    assert_eq!(bounded.image.pixels, normal.pixels);

    let hair = b"urn:com:apple:photo:2019:aux:semantichairmatte";
    let offset = bytes.windows(hair.len()).position(|b| b == hair).unwrap();
    for (replacement, expected) in [
        (
            b"urn:unknown:required".as_slice(),
            "required auxiliary type",
        ),
        (b"urn:mpeg:hevc:2015:auxid:1".as_slice(), "alpha auxiliary"),
    ] {
        let mut changed = bytes.to_vec();
        changed[offset..offset + hair.len()].fill(0);
        changed[offset..offset + replacement.len()].copy_from_slice(replacement);
        assert!(matches!(
            decode_bounded(BoundedInput::Bytes(&changed), Default::default()),
            Err(BoundedDecodeError::Unsupported(message)) if message == expected
        ));
    }
}

#[test]
fn display_mapping_matches_existing_transform_plan() {
    let nals = nal_sets();
    let config = configuration(&nals[1]);
    for rotation in 0..4 {
        for mirror in 0..2 {
            let crop = [13u32, 1, 11, 1, 0, 1, 0, 1]
                .into_iter()
                .flat_map(u32::to_be_bytes)
                .collect::<Vec<_>>();
            let extras = [
                box_bytes(b"irot", &[rotation]),
                box_bytes(b"imir", &[mirror]),
                box_bytes(b"clap", &crop),
            ];
            let bytes = fixture(std::slice::from_ref(&config), &nals[3], &extras);
            let budget = memory::Budget::new(128 * 1024 * 1024);
            let mut source = container::Source::new(BoundedInput::Bytes(&bytes)).unwrap();
            let metadata = source.metadata(&budget).unwrap();
            let index = container::Index::parse(&metadata, source.len(), &budget).unwrap();
            let grid = grid::Grid::preflight(&index, &mut source, &budget).unwrap();
            let layout = resample::Layout::new(&grid, 6000).unwrap();
            let transforms = crate::isobmff::parse_primary_item_transform_properties(&bytes)
                .unwrap()
                .transforms;
            let reference =
                crate::RgbaTransformPlan::from_primary_transforms(15, 15, &transforms).unwrap();
            for y in 0..layout.height {
                for x in 0..layout.width {
                    let expected = reference
                        .map_source_pixel((x + layout.left) as usize, (y + layout.top) as usize)
                        .unwrap()
                        .unwrap();
                    assert_eq!(
                        layout.pixel_index(x, y),
                        (expected.1 * layout.display_width as usize + expected.0) * 3
                    );
                }
            }
        }
    }
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn one_channel_pixi_is_accepted_without_relaxing_bit_depth_checks() {
    let nals = nal_sets();
    let config = configuration(&nals[1]);
    for (channels, expected) in [
        (vec![1, 8], true),
        (vec![3, 8, 8, 8], true),
        (vec![1, 10], false),
        (vec![3, 8, 10, 8], false),
        (vec![2, 8, 8], false),
        (vec![0], false),
        (vec![1, 8, 8], false),
    ] {
        let pixi = [full_box(b"pixi", 0, &channels)];
        let configs = std::slice::from_ref(&config);
        for (shape, bytes) in [
            (
                "single",
                coded_fixture(Primary::Single, &config, (16, 16), &[&nals[3]], &pixi, None),
            ),
            (
                "grid tile",
                fixture_with_exif_info(configs, &nals[3], &pixi, &[], &[0], None, b"Exif\0"),
            ),
            ("grid", fixture(configs, &nals[3], &pixi)),
        ] {
            let result = decode_bounded(BoundedInput::Bytes(&bytes), Default::default());
            assert_eq!(result.is_ok(), expected, "{shape} {channels:?}: {result:?}");
            let result =
                crate::decode_bounded_tiny(BoundedInput::Bytes(&bytes), Default::default());
            assert_eq!(
                result.is_ok(),
                expected,
                "tiny {shape} {channels:?}: {result:?}"
            );
            #[cfg(feature = "incremental-experiment")]
            {
                let result = incremental::decode(BoundedInput::Bytes(&bytes), Default::default());
                assert_eq!(
                    result.is_ok(),
                    expected,
                    "incremental {shape} {channels:?}: {result:?}"
                );
            }
        }
    }
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn incremental_converts_single_images_to_full_chroma_like_bounded() {
    let nals = nal_sets();
    let config = configuration(&nals[1]);
    let payload = asymmetric_payload();
    let crop = clean_aperture(13, 11, [0, 1], [0, 1]);
    let quarter_turn = box_bytes(b"irot", &[1]);
    for properties in [
        vec![quarter_turn.clone(), crop.clone()],
        vec![crop.clone(), quarter_turn.clone()],
        vec![
            clean_aperture(12, 12, [-1, 2], [1, 2]),
            box_bytes(b"imir", &[1]),
        ],
        vec![box_bytes(b"imir", &[0])],
        vec![
            clean_aperture(14, 14, [-1, 2], [-1, 2]),
            box_bytes(b"irot", &[2]),
        ],
    ] {
        let bytes = fixture(std::slice::from_ref(&config), &payload, &properties);
        assert_matches_normal_decode(&bytes);
        for max_side in [5, 6000] {
            let options = BoundedDecodeOptions {
                max_side,
                ..Default::default()
            };
            assert_tiny_matches_bounded(&bytes, options);
            #[cfg(feature = "incremental-experiment")]
            {
                let bounded = decode_bounded(BoundedInput::Bytes(&bytes), options).unwrap();
                let (incremental, _) =
                    incremental::decode(BoundedInput::Bytes(&bytes), options).unwrap();
                assert_eq!(incremental.original_dimensions, bounded.original_dimensions);
                assert_eq!(incremental.image.pixels, bounded.image.pixels);
            }
        }
    }
    let bytes = fixture(
        std::slice::from_ref(&config),
        &nals[3],
        &[crop.clone(), crop.clone()],
    );
    assert!(matches!(
        crate::decode_bounded_tiny(BoundedInput::Bytes(&bytes), Default::default()),
        Err(BoundedDecodeError::Malformed(
            "duplicate transform property"
        ))
    ));
    #[cfg(feature = "incremental-experiment")]
    assert!(matches!(
        incremental::decode(BoundedInput::Bytes(&bytes), Default::default()),
        Err(BoundedDecodeError::Malformed(
            "duplicate transform property"
        ))
    ));
    let bytes = fixture(&[config.clone(), config], &nals[3], &[crop]);
    assert!(matches!(
        crate::decode_bounded_tiny(BoundedInput::Bytes(&bytes), Default::default()),
        Err(BoundedDecodeError::Unsupported(
            "grid 4:4:4 chroma conversion"
        ))
    ));
    #[cfg(feature = "incremental-experiment")]
    assert!(matches!(
        incremental::decode(BoundedInput::Bytes(&bytes), Default::default()),
        Err(BoundedDecodeError::Unsupported(
            "grid 4:4:4 chroma conversion"
        ))
    ));
}

#[cfg(feature = "incremental-experiment")]
#[test]
fn shared_reference_validation_preserves_auxiliary_and_exif_rules() {
    let original = include_bytes!("testdata/apple-semantic-mattes.heic");
    let hair = b"urn:com:apple:photo:2019:aux:semantichairmatte";
    let offset = original
        .windows(hair.len())
        .position(|b| b == hair)
        .unwrap();
    for (replacement, expected) in [
        (hair.as_slice(), None),
        (
            b"urn:unknown:required".as_slice(),
            Some("required auxiliary type"),
        ),
        (
            b"urn:mpeg:hevc:2015:auxid:1".as_slice(),
            Some("alpha auxiliary"),
        ),
    ] {
        let mut bytes = original.to_vec();
        bytes[offset..offset + hair.len()].fill(0);
        bytes[offset..offset + replacement.len()].copy_from_slice(replacement);
        let budget = memory::Budget::new(128 * 1024 * 1024);
        let mut source = container::Source::new(BoundedInput::Bytes(&bytes)).unwrap();
        let metadata = source.metadata(&budget).unwrap();
        let index = container::Index::parse(&metadata, source.len(), &budget).unwrap();
        let result = grid::validate_references(&index, &mut source, &[], &budget);
        match expected {
            None => assert!(result.is_ok()),
            Some(expected) => assert!(
                matches!(result, Err(BoundedDecodeError::Unsupported(message)) if message == expected)
            ),
        }
    }
    let nals = nal_sets();
    for orientation in 1..=8 {
        let bytes = fixture_with_exif(&[configuration(&nals[1])], &nals[3], &[], Some(orientation));
        let budget = memory::Budget::new(128 * 1024 * 1024);
        let mut source = container::Source::new(BoundedInput::Bytes(&bytes)).unwrap();
        let metadata = source.metadata(&budget).unwrap();
        let index = container::Index::parse(&metadata, source.len(), &budget).unwrap();
        assert_eq!(
            grid::validate_references(&index, &mut source, &[], &budget).unwrap(),
            Some(orientation)
        );
    }
}

#[test]
fn exif_orientation_applies_only_without_container_orientation() {
    let nals = nal_sets();
    for orientation in 1..=8 {
        for rotation in [None, Some(0), Some(1)] {
            let extras = rotation
                .map(|r| vec![box_bytes(b"irot", &[r])])
                .unwrap_or_default();
            let config = configuration(&nals[1]);
            let bytes = fixture_with_exif(
                &[config.clone(), config],
                &nals[3],
                &extras,
                Some(orientation),
            );
            let budget = memory::Budget::new(128 * 1024 * 1024);
            let mut source = container::Source::new(BoundedInput::Bytes(&bytes)).unwrap();
            let metadata = source.metadata(&budget).unwrap();
            let index = container::Index::parse(&metadata, source.len(), &budget).unwrap();
            let grid = grid::Grid::preflight(&index, &mut source, &budget).unwrap();
            let layout = resample::Layout::new(&grid, 6000).unwrap();
            let mut transforms = crate::isobmff::parse_primary_item_transform_properties(&bytes)
                .unwrap()
                .transforms;
            if let Some(orientation) = crate::exif_orientation_hint(&bytes).orientation_to_apply() {
                transforms.extend(
                    crate::exif_orientation_to_primary_item_transforms(u16::from(orientation))
                        .unwrap_or_default(),
                );
            }
            let reference =
                crate::RgbaTransformPlan::from_primary_transforms(31, 15, &transforms).unwrap();
            assert_eq!(
                layout.original_dimensions,
                (reference.destination_width, reference.destination_height)
            );
            for y in 0..15 {
                for x in 0..31 {
                    let (dx, dy) = reference.map_source_pixel(x, y).unwrap().unwrap();
                    assert_eq!(
                        layout.pixel_index(x as u32, y as u32),
                        (dy * layout.display_width as usize + dx) * 3
                    );
                }
            }
        }
    }
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn decodes_borrowed_grid_with_clipped_edges_and_scaling() {
    let nals = nal_sets();
    let config = configuration(&nals[1]);
    let bytes = fixture(&[config.clone(), config], &nals[3], &[]);
    let normal = crate::decode_bytes_to_rgb8(&bytes).unwrap();
    for max_side in [1, 7, 6000] {
        let decoded = decode_bounded(
            BoundedInput::Bytes(&bytes),
            BoundedDecodeOptions {
                max_side,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(decoded.original_dimensions, (31, 15));
        assert!(decoded.image.width.max(decoded.image.height) <= max_side);
        assert!(decoded.image.icc_profile.is_none());
        assert!(
            decoded
                .image
                .pixels
                .chunks_exact(3)
                .all(|pixel| pixel == &normal.pixels[..3])
        );
    }
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn truncated_and_mutated_small_grids_do_not_panic() {
    let nals = nal_sets();
    let crop: Vec<_> = [13u32, 1, 11, 1, 0, 1, 0, 1]
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect();
    let bytes = fixture(
        &[configuration(&nals[1])],
        &nals[3],
        &[
            box_bytes(b"irot", &[1]),
            box_bytes(b"imir", &[0]),
            box_bytes(b"clap", &crop),
        ],
    );
    let options = BoundedDecodeOptions {
        max_side: 7,
        max_memory_bytes: 4 * 1024 * 1024,
    };
    for end in 0..bytes.len() {
        assert!(decode_bounded(BoundedInput::Bytes(&bytes[..end]), options).is_err());
    }
    for position in 0..bytes.len() {
        for mask in [0x80, 0xff] {
            let mut mutated = bytes.clone();
            mutated[position] ^= mask;
            assert!(
                std::panic::catch_unwind(|| decode_bounded(BoundedInput::Bytes(&mutated), options))
                    .is_ok(),
                "mutation at {position} with mask {mask}"
            );
        }
    }
}

#[cfg(not(feature = "decoder-tracing"))]
fn asymmetric_payload() -> Vec<u8> {
    hex(
        "2801af789d164be6c7c7d2a6f22d8319f0cf3e91b68f45f4fb739b6dc6ebf3645a7d962b1c0c064ddedfe6eac278cdb3cccd7d0156c51a326123fe7d0c5f129cb11eeaa86d984b1b8ce871e5681fe7396fde3baae7800bfdd51f79196d2f71e786c59b843792325b8f87dfb423affd1e30757e70ea414bb2abe61e72db48578e061d61d2ba91c5cc67eac035476f87aa9ee7edb58c0cb631a16608c56a4805e32f30291683a3de",
    )
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn mirrored_asymmetric_pixels_match_normal_decode() {
    let config = configuration(&nal_sets()[1]);
    for rotation in 0..4 {
        for mirror in 0..2 {
            let configs = [config.clone(), config.clone()];
            let transforms = [
                box_bytes(b"irot", &[rotation]),
                box_bytes(b"imir", &[mirror]),
            ];
            let odd = fixture(&configs, &asymmetric_payload(), &transforms);
            assert_matches_normal_decode(&odd);
            let bytes = fixture_with_canvas(
                &configs,
                &asymmetric_payload(),
                &transforms,
                &[0, 1],
                &[],
                None,
                b"Exif\0",
                (30, 14),
            );
            let normal = crate::decode_bytes_to_rgb8(&bytes).unwrap();
            assert!(
                normal
                    .pixels
                    .chunks_exact(3)
                    .any(|p| p != &normal.pixels[..3])
            );
            let bounded = decode_bounded(BoundedInput::Bytes(&bytes), Default::default()).unwrap();
            assert_tiny_matches_bounded(&bytes, Default::default());
            #[cfg(feature = "incremental-experiment")]
            {
                let (incremental, _) =
                    incremental::decode(BoundedInput::Bytes(&bytes), Default::default()).unwrap();
                assert_eq!(incremental.original_dimensions, bounded.original_dimensions);
                assert_eq!(incremental.image.pixels, bounded.image.pixels);
            }
            assert_eq!(
                (bounded.image.width, bounded.image.height),
                (normal.width, normal.height)
            );
            assert_eq!(bounded.image.pixels, normal.pixels);
        }
    }
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn public_decode_applies_associated_exif_after_identity_rotation() {
    let config = configuration(&nal_sets()[1]);
    for exif_info in [
        b"Exif\0".as_slice(),
        b"mimeeXiF\0application/octet-stream\0",
        b"mime\0APPLICATION/EXIF\0",
        b"mime\0IMAGE/TIFF\0",
    ] {
        for orientation in 2..=8 {
            let bytes = fixture_with_exif_info(
                &[config.clone(), config.clone()],
                &asymmetric_payload(),
                &[box_bytes(b"irot", &[0])],
                &[0],
                &[],
                Some(orientation),
                exif_info,
            );
            let hint = crate::exif_orientation_hint(&bytes);
            assert_eq!(hint.orientation_to_apply(), Some(orientation));
            let normal = crate::decode_bytes_to_rgb8(&bytes).unwrap();
            let transforms =
                crate::exif_orientation_to_primary_item_transforms(u16::from(orientation)).unwrap();
            let plan = crate::RgbaTransformPlan::from_primary_transforms(
                normal.width,
                normal.height,
                &transforms,
            )
            .unwrap();
            let bounded = decode_bounded(BoundedInput::Bytes(&bytes), Default::default()).unwrap();
            assert_tiny_matches_bounded(&bytes, Default::default());
            #[cfg(feature = "incremental-experiment")]
            {
                let (incremental, _) =
                    incremental::decode(BoundedInput::Bytes(&bytes), Default::default()).unwrap();
                assert_eq!(incremental.original_dimensions, bounded.original_dimensions);
                assert_eq!(incremental.image.pixels, bounded.image.pixels);
            }
            assert_eq!(
                bounded.original_dimensions,
                (plan.destination_width, plan.destination_height)
            );
            for y in 0..bounded.image.height as usize {
                for x in 0..bounded.image.width as usize {
                    let (sx, sy) = plan.map_destination_pixel(x, y).unwrap();
                    let src = (sy * normal.width as usize + sx) * 3;
                    let dst = (y * bounded.image.width as usize + x) * 3;
                    assert_eq!(
                        &bounded.image.pixels[dst..dst + 3],
                        &normal.pixels[src..src + 3]
                    );
                }
            }
        }
    }
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn path_and_borrowed_bytes_produce_identical_output() {
    use std::io::Write;

    let config = configuration(&nal_sets()[1]);
    let bytes = fixture(&[config.clone(), config], &asymmetric_payload(), &[]);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path =
        std::env::temp_dir().join(format!("heic-bounded-{}-{nonce}.heic", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    file.write_all(&bytes).unwrap();
    drop(file);
    let actual = decode_bounded(BoundedInput::Path(&path), Default::default());
    std::fs::remove_file(&path).unwrap();
    let actual = actual.unwrap();
    let expected = decode_bounded(BoundedInput::Bytes(&bytes), Default::default()).unwrap();
    assert_eq!(actual.original_dimensions, expected.original_dimensions);
    assert_eq!(actual.image.width, expected.image.width);
    assert_eq!(actual.image.height, expected.image.height);
    assert_eq!(actual.image.pixels, expected.image.pixels);
}

#[test]
fn render_rejects_workspace_and_geometry_changes_after_preflight() {
    let nals = nal_sets();
    let bytes = fixture(&[configuration(&nals[1])], &nals[3], &[]);
    let budget = memory::Budget::new(128 * 1024 * 1024);
    let mut source = container::Source::new(BoundedInput::Bytes(&bytes)).unwrap();
    let metadata = source.metadata(&budget).unwrap();
    let index = container::Index::parse(&metadata, source.len(), &budget).unwrap();
    let mut grid = grid::Grid::preflight(&index, &mut source, &budget).unwrap();
    let tile = &mut grid.tiles[0];
    let mut payload = vec![0; tile.payload_len];
    index
        .read_item(tile.item, &mut source, &mut payload)
        .unwrap();
    let color = tile.color.clone();
    let transform = color::ColorTransform::new(
        &color,
        tile.geometry.primaries,
        tile.geometry.transfer,
        tile.geometry.bit_depth,
        &budget,
    )
    .unwrap();
    let frame = decode_tile(tile, &payload).unwrap();
    assert_eq!(
        render_tile(tile, frame, &color, &transform).unwrap().len(),
        16 * 16 * 3
    );
    let geometry = tile.geometry;
    tile.geometry.width += 1;
    assert!(matches!(
        decode_tile(tile, &payload),
        Err(BoundedDecodeError::Malformed(
            "coded headers changed after preflight"
        ))
    ));
    tile.geometry = geometry;
    tile.workspace_bytes = 0;
    assert!(matches!(
        decode_tile(tile, &payload),
        Err(BoundedDecodeError::Malformed(
            "codec workspace changed after preflight"
        ))
    ));
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn rejects_repeated_transform_types_like_normal_decode() {
    let nals = nal_sets();
    let config = configuration(&nals[1]);
    let crop: Vec<_> = [13u32, 1, 11, 1, 0, 1, 0, 1]
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect();
    let mirror = box_bytes(b"imir", &[0]);
    let rotation = box_bytes(b"irot", &[1]);
    let identity = box_bytes(b"irot", &[0]);
    let clean_aperture = box_bytes(b"clap", &crop);
    for (properties, primary_extras, tile_extras) in [
        (vec![mirror.clone()], vec![0, 0], vec![]),
        (vec![mirror.clone(), mirror], vec![0, 1], vec![]),
        (vec![rotation.clone()], vec![0, 0], vec![]),
        (vec![identity.clone(), rotation], vec![0, 1], vec![]),
        (vec![clean_aperture.clone()], vec![0, 0], vec![]),
        (
            vec![clean_aperture.clone(), clean_aperture],
            vec![0, 1],
            vec![],
        ),
        (vec![identity.clone()], vec![], vec![0, 0]),
        (vec![identity.clone(), identity.clone()], vec![], vec![0, 1]),
    ] {
        let bytes = fixture_with_exif_info(
            std::slice::from_ref(&config),
            &nals[3],
            &properties,
            &primary_extras,
            &tile_extras,
            None,
            b"Exif\0",
        );
        assert!(matches!(
            decode_bounded(BoundedInput::Bytes(&bytes), Default::default()),
            Err(BoundedDecodeError::Malformed(
                "duplicate transform property"
            ))
        ));
        assert!(crate::decode_bytes_to_rgb8(&bytes).is_err());
    }
    let bytes = fixture_with_exif_info(
        std::slice::from_ref(&config),
        &nals[3],
        &[identity],
        &[],
        &[0],
        None,
        b"Exif\0",
    );
    let normal = crate::decode_bytes_to_rgb8(&bytes).unwrap();
    let bounded = decode_bounded(BoundedInput::Bytes(&bytes), Default::default()).unwrap();
    assert_eq!(bounded.image.pixels, normal.pixels);
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn rejects_zero_clean_aperture_denominators_without_panicking() {
    let nals = nal_sets();
    for index in [1, 3, 5, 7] {
        let mut crop = [13u32, 1, 11, 1, 0, 1, 0, 1];
        crop[index] = 0;
        let crop: Vec<_> = crop.into_iter().flat_map(u32::to_be_bytes).collect();
        let bytes = fixture(
            &[configuration(&nals[1])],
            &nals[3],
            &[box_bytes(b"clap", &crop)],
        );
        assert!(matches!(
            decode_bounded(BoundedInput::Bytes(&bytes), Default::default()),
            Err(BoundedDecodeError::Malformed("clean aperture denominator"))
        ));
    }
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn rejects_unprofiled_wide_gamut_grid_before_output() {
    let sps =
        hex("4201010408000003009fa800000300001ea0884596eaaf2bc05a848684820000030002000003003210");
    let payload = hex("2801af78f70403fe65f7f877430938");
    let bytes = fixture(&[configuration(&sps)], &payload, &[]);
    assert!(matches!(
        decode_bounded(BoundedInput::Bytes(&bytes), Default::default()),
        Err(BoundedDecodeError::Unsupported("unprofiled HEVC color"))
    ));
    let bytes = fixture(
        &[configuration(&sps)],
        &payload,
        &[box_bytes(b"colr", b"prof")],
    );
    let normal = crate::decode_bytes_to_rgb8(&bytes).unwrap();
    let bounded = decode_bounded(BoundedInput::Bytes(&bytes), Default::default()).unwrap();
    assert_eq!(normal.icc_profile, Some(Vec::new()));
    assert_eq!(bounded.image.pixels, normal.pixels);
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn decodes_unprofiled_bt601_color_like_normal_decode() {
    let payload = hex("2801af78f70403fe65f7f877430938");
    for sps in [
        "4201010408000003009fa800000300001ea0884596eaaf2bc05b828302820000030002000003003210",
        "4201010408000003009fa800000300001ea0884596eaaf2bc05a830303020000030002000003003210",
    ] {
        let bytes = fixture(&[configuration(&hex(sps))], &payload, &[]);
        let normal = crate::decode_bytes_to_rgb8(&bytes).unwrap();
        let bounded = decode_bounded(BoundedInput::Bytes(&bytes), Default::default()).unwrap();
        assert_eq!(normal.icc_profile, None);
        assert_eq!(bounded.image.pixels, normal.pixels);
    }
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn single_image_primaries_decode_like_one_tile_grids() {
    let config = configuration(&nal_sets()[1]);
    let payload = asymmetric_payload();
    let crop: Vec<_> = [12u32, 1, 12, 1, 0, 1, 0, 1]
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect();
    let mut property_sets = vec![
        vec![],
        vec![box_bytes(b"clap", &crop)],
        vec![box_bytes(b"clap", &crop), box_bytes(b"irot", &[1])],
    ];
    for rotation in 0..4 {
        for mirror in 0..2 {
            property_sets.push(vec![
                box_bytes(b"irot", &[rotation]),
                box_bytes(b"imir", &[mirror]),
            ]);
        }
    }
    for properties in &property_sets {
        for orientation in std::iter::once(None).chain((1..=8).map(Some)) {
            let fixture = |primary| {
                coded_fixture(
                    primary,
                    &config,
                    (16, 16),
                    &[&payload],
                    properties,
                    orientation,
                )
            };
            let single = fixture(Primary::Single);
            let grid = fixture(Primary::Grid);
            for max_side in [6000, 7] {
                let options = BoundedDecodeOptions {
                    max_side,
                    ..Default::default()
                };
                let actual = decode_bounded(BoundedInput::Bytes(&single), options).unwrap();
                let expected = decode_bounded(BoundedInput::Bytes(&grid), options).unwrap();
                assert_eq!(actual.original_dimensions, expected.original_dimensions);
                assert_eq!(
                    (actual.image.width, actual.image.height),
                    (expected.image.width, expected.image.height)
                );
                assert_eq!(actual.image.pixels, expected.image.pixels);
            }
            let bounded = decode_bounded(BoundedInput::Bytes(&single), Default::default()).unwrap();
            assert_tiny_matches_bounded(&single, Default::default());
            #[cfg(feature = "incremental-experiment")]
            {
                let (incremental, _) =
                    incremental::decode(BoundedInput::Bytes(&single), Default::default()).unwrap();
                assert_eq!(incremental.original_dimensions, bounded.original_dimensions);
                assert_eq!(incremental.image.pixels, bounded.image.pixels);
            }
            let normal = crate::decode_bytes_to_rgb8(&single).unwrap();
            let transforms = crate::exif_orientation_hint(&single)
                .orientation_to_apply()
                .and_then(|n| crate::exif_orientation_to_primary_item_transforms(u16::from(n)))
                .unwrap_or_default();
            let plan = crate::RgbaTransformPlan::from_primary_transforms(
                normal.width,
                normal.height,
                &transforms,
            )
            .unwrap();
            assert_eq!(
                bounded.original_dimensions,
                (plan.destination_width, plan.destination_height)
            );
            for y in 0..bounded.image.height as usize {
                for x in 0..bounded.image.width as usize {
                    let (sx, sy) = plan.map_destination_pixel(x, y).unwrap();
                    let src = (sy * normal.width as usize + sx) * 3;
                    let dst = (y * bounded.image.width as usize + x) * 3;
                    assert_eq!(
                        &bounded.image.pixels[dst..dst + 3],
                        &normal.pixels[src..src + 3]
                    );
                }
            }
        }
    }
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn single_image_primaries_handle_color_like_one_tile_grids() {
    let payload = hex("2801af78f70403fe65f7f877430938");
    let decode = |sps: &[u8], properties: &[Vec<u8>]| {
        let fixture = |primary| {
            coded_fixture(
                primary,
                &configuration(sps),
                (16, 16),
                &[&payload],
                properties,
                None,
            )
        };
        let single = fixture(Primary::Single);
        let actual = decode_bounded(BoundedInput::Bytes(&single), Default::default());
        let expected = decode_bounded(
            BoundedInput::Bytes(&fixture(Primary::Grid)),
            Default::default(),
        );
        match (actual, expected) {
            (Ok(actual), Ok(expected)) => {
                assert_eq!(actual.image.pixels, expected.image.pixels);
                assert_eq!(
                    actual.image.pixels,
                    crate::decode_bytes_to_rgb8(&single).unwrap().pixels
                );
                Ok(actual.image.pixels)
            }
            (
                Err(BoundedDecodeError::Unsupported(actual)),
                Err(BoundedDecodeError::Unsupported(expected)),
            ) if actual == expected => Err(actual),
            (actual, expected) => panic!("{actual:?} != {expected:?}"),
        }
    };
    let wide_gamut =
        hex("4201010408000003009fa800000300001ea0884596eaaf2bc05a848684820000030002000003003210");
    assert_eq!(decode(&wide_gamut, &[]), Err("unprofiled HEVC color"));
    decode(&wide_gamut, &[box_bytes(b"colr", b"prof")]).unwrap();
    for sps in [
        "4201010408000003009fa800000300001ea0884596eaaf2bc05b828302820000030002000003003210",
        "4201010408000003009fa800000300001ea0884596eaaf2bc05a830303020000030002000003003210",
    ] {
        decode(&hex(sps), &[]).unwrap();
    }
    let nclx = box_bytes(
        b"colr",
        &[b"nclx".as_slice(), &[0, 1, 0, 13, 0, 6, 0x80]].concat(),
    );
    let sps = &nal_sets()[1];
    assert_ne!(decode(sps, &[]).unwrap(), decode(sps, &[nclx]).unwrap());
}

#[test]
fn single_images_exceeding_the_budget_are_refused_during_preflight_like_grids() {
    let nals = nal_sets();
    for primary in [Primary::Single, Primary::Grid] {
        for (sps, dimensions) in [
            (sps_with_size(8192, 8192, None), (8192, 8192)),
            (huge_cropped_sps(), (16, 16)),
        ] {
            let bytes = coded_fixture(
                primary,
                &configuration(&sps),
                dimensions,
                &[&nals[3]],
                &[],
                None,
            );
            let budget = memory::Budget::new(128 * 1024 * 1024);
            let mut source = container::Source::new(BoundedInput::Bytes(&bytes)).unwrap();
            let metadata = source.metadata(&budget).unwrap();
            let index = container::Index::parse(&metadata, source.len(), &budget).unwrap();
            assert!(matches!(
                grid::Grid::preflight(&index, &mut source, &budget),
                Err(BoundedDecodeError::MemoryBudgetExceeded {
                    stage: "tile reconstruction",
                    ..
                })
            ));
            #[cfg(not(feature = "decoder-tracing"))]
            assert!(matches!(
                decode_bounded(BoundedInput::Bytes(&bytes), Default::default()),
                Err(BoundedDecodeError::MemoryBudgetExceeded {
                    stage: "tile reconstruction",
                    ..
                })
            ));
        }
    }
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn single_image_payloads_are_bounded_by_the_budget_instead_of_the_tile_cap() {
    let nals = nal_sets();
    let config = configuration(&nals[1]);
    let mut filler = vec![0xff; container::MAX_ITEM_BYTES];
    filler[..2].copy_from_slice(&[0x4c, 0x01]);
    *filler.last_mut().unwrap() = 0x80;
    let fixture =
        |primary, nals: &[&[u8]]| coded_fixture(primary, &config, (16, 16), nals, &[], None);
    let options = |megabytes: usize| BoundedDecodeOptions {
        max_memory_bytes: megabytes * 1024 * 1024,
        ..Default::default()
    };
    assert!(matches!(
        decode_bounded(
            BoundedInput::Bytes(&fixture(Primary::Grid, &[&filler, &nals[3]])),
            options(256)
        ),
        Err(BoundedDecodeError::LimitExceeded(
            "coded item payload bytes"
        ))
    ));
    let single = fixture(Primary::Single, &[&filler, &nals[3]]);
    let expected = decode_bounded(
        BoundedInput::Bytes(&fixture(Primary::Single, &[&nals[3]])),
        Default::default(),
    )
    .unwrap();
    let actual = decode_bounded(BoundedInput::Bytes(&single), options(256)).unwrap();
    assert_eq!(actual.image.pixels, expected.image.pixels);
    assert!(matches!(
        decode_bounded(BoundedInput::Bytes(&single), options(64)),
        Err(BoundedDecodeError::MemoryBudgetExceeded {
            stage: "HEVC header parsing",
            ..
        })
    ));
}

#[cfg(not(feature = "decoder-tracing"))]
fn area_average(image: &crate::DecodedRgbImage, width: u32, height: u32) -> Vec<u8> {
    let mut output = Vec::with_capacity(width as usize * height as usize * 3);
    for oy in 0..height {
        let y0 = f64::from(oy) * f64::from(image.height) / f64::from(height);
        let y1 = f64::from(oy + 1) * f64::from(image.height) / f64::from(height);
        for ox in 0..width {
            let x0 = f64::from(ox) * f64::from(image.width) / f64::from(width);
            let x1 = f64::from(ox + 1) * f64::from(image.width) / f64::from(width);
            let mut sums = [0.0; 3];
            for sy in y0.floor() as u32..y1.ceil() as u32 {
                for sx in x0.floor() as u32..x1.ceil() as u32 {
                    let weight = (x1.min(f64::from(sx + 1)) - x0.max(f64::from(sx)))
                        * (y1.min(f64::from(sy + 1)) - y0.max(f64::from(sy)));
                    let index = ((sy * image.width + sx) * 3) as usize;
                    for (sum, &value) in sums.iter_mut().zip(&image.pixels[index..index + 3]) {
                        *sum += f64::from(value) * weight;
                    }
                }
            }
            output.extend(sums.map(|sum| (sum / ((x1 - x0) * (y1 - y0))).round() as u8));
        }
    }
    output
}

#[cfg(not(feature = "decoder-tracing"))]
fn assert_matches_normal_decode(bytes: &[u8]) {
    let normal = crate::decode_bytes_to_rgb8(bytes).unwrap();
    let bounded = decode_bounded(BoundedInput::Bytes(bytes), Default::default()).unwrap();
    assert_eq!(
        (bounded.image.width, bounded.image.height),
        (normal.width, normal.height)
    );
    assert_eq!(bounded.image.pixels, normal.pixels);
    for max_side in [5, 11] {
        let scaled = decode_bounded(
            BoundedInput::Bytes(bytes),
            BoundedDecodeOptions {
                max_side,
                ..Default::default()
            },
        )
        .unwrap();
        let expected = area_average(&normal, scaled.image.width, scaled.image.height);
        assert!(
            scaled
                .image
                .pixels
                .iter()
                .zip(&expected)
                .all(|(&actual, &expected)| actual.abs_diff(expected) <= 1),
            "max side {max_side}"
        );
    }
}

#[cfg(not(feature = "decoder-tracing"))]
fn tiled_fixture(
    config: &[u8],
    payload: &[u8],
    (columns, rows): (u8, u8),
    transforms: &[Vec<u8>],
    canvas: (u32, u32),
) -> Vec<u8> {
    let configs = vec![config.to_vec(); usize::from(columns) * usize::from(rows)];
    let mut bytes = fixture_with_canvas(
        &configs,
        payload,
        transforms,
        &(0..transforms.len()).collect::<Vec<_>>(),
        &[],
        None,
        b"Exif\0",
        canvas,
    );
    let idat = bytes.windows(4).position(|kind| kind == b"idat").unwrap() + 4;
    bytes[idat + 2] = rows - 1;
    bytes[idat + 3] = columns - 1;
    bytes
}

#[cfg(not(feature = "decoder-tracing"))]
fn clean_aperture(
    width: i32,
    height: i32,
    horizontal_offset: [i32; 2],
    vertical_offset: [i32; 2],
) -> Vec<u8> {
    let crop: Vec<_> = [
        width,
        1,
        height,
        1,
        horizontal_offset[0],
        horizontal_offset[1],
        vertical_offset[0],
        vertical_offset[1],
    ]
    .into_iter()
    .flat_map(i32::to_be_bytes)
    .collect();
    box_bytes(b"clap", &crop)
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn transforms_that_need_full_chroma_match_normal_decode() {
    let config = configuration(&nal_sets()[1]);
    let payload = asymmetric_payload();
    let clap = clean_aperture;
    let centred = [0, 1];
    let back_half = [-1, 2];
    let mirror = |axis| box_bytes(b"imir", &[axis]);
    let quarter_turn = box_bytes(b"irot", &[1]);
    let half_turn = box_bytes(b"irot", &[2]);
    let three_quarter_turn = box_bytes(b"irot", &[3]);
    let odd_width = clap(11, 12, back_half, centred);
    let odd_height = clap(12, 11, centred, back_half);
    for properties in [
        vec![clap(12, 12, centred, centred)],
        vec![clap(12, 12, centred, centred), quarter_turn.clone()],
        vec![half_turn.clone(), clap(12, 12, centred, centred)],
        vec![odd_width.clone()],
        vec![odd_width.clone(), three_quarter_turn.clone()],
        vec![odd_height.clone()],
        vec![odd_height.clone(), quarter_turn.clone()],
        vec![clap(12, 10, centred, centred)],
        vec![clap(10, 12, centred, centred)],
        vec![quarter_turn.clone(), clap(12, 10, centred, centred)],
        vec![half_turn.clone(), clap(11, 12, [1, 2], centred)],
        vec![half_turn.clone(), odd_width.clone()],
        vec![odd_width.clone(), quarter_turn.clone()],
        vec![odd_width.clone(), half_turn.clone()],
        vec![odd_width.clone(), mirror(0)],
        vec![odd_width.clone(), mirror(1)],
        vec![odd_height.clone(), half_turn.clone()],
        vec![odd_height.clone(), three_quarter_turn.clone()],
        vec![odd_height.clone(), mirror(0)],
        vec![odd_height.clone(), mirror(1)],
        vec![clap(9, 7, [1, 1], [-1, 1]), quarter_turn.clone(), mirror(1)],
    ] {
        for primary in [Primary::Single, Primary::Grid] {
            let bytes = coded_fixture(primary, &config, (16, 16), &[&payload], &properties, None);
            assert_matches_normal_decode(&bytes);
        }
    }
    let rotated_then_cropped = fixture_with_canvas(
        &[config.clone(), config],
        &payload,
        &[quarter_turn, clap(10, 12, centred, centred)],
        &[0, 1],
        &[],
        None,
        b"Exif\0",
        (28, 14),
    );
    let bounded = decode_bounded(
        BoundedInput::Bytes(&rotated_then_cropped),
        Default::default(),
    )
    .unwrap();
    assert_eq!((bounded.image.width, bounded.image.height), (10, 12));
    assert_matches_normal_decode(&rotated_then_cropped);
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn grids_convert_to_full_chroma_across_tile_edges_like_normal_decode() {
    let config = configuration(&nal_sets()[1]);
    let payload = asymmetric_payload();
    let mirror = |axis| box_bytes(b"imir", &[axis]);
    let turn = |quarters| box_bytes(b"irot", &[quarters]);
    for (layout, canvas, properties) in [
        ((2, 2), (31, 29), vec![turn(1)]),
        ((2, 2), (31, 32), vec![turn(2)]),
        ((2, 2), (32, 31), vec![turn(3), mirror(1)]),
        ((2, 2), (32, 31), vec![turn(1), mirror(0)]),
        ((3, 2), (47, 30), vec![mirror(1)]),
        ((2, 3), (30, 47), vec![mirror(0)]),
        (
            (2, 2),
            (32, 32),
            vec![clean_aperture(29, 30, [0, 1], [0, 1])],
        ),
        (
            (3, 3),
            (48, 48),
            vec![clean_aperture(45, 45, [-1, 1], [0, 1])],
        ),
        (
            (3, 3),
            (48, 48),
            vec![clean_aperture(3, 3, [-1, 1], [-1, 1])],
        ),
        (
            (3, 3),
            (48, 48),
            vec![clean_aperture(4, 5, [-17, 2], [17, 2])],
        ),
        (
            (3, 3),
            (47, 46),
            vec![clean_aperture(44, 43, [0, 1], [0, 1]), turn(2)],
        ),
        (
            (3, 3),
            (48, 48),
            vec![turn(1), clean_aperture(45, 44, [1, 1], [-1, 1]), mirror(1)],
        ),
        (
            (3, 1),
            (47, 16),
            vec![turn(1), clean_aperture(5, 45, [0, 1], [0, 1])],
        ),
        (
            (1, 3),
            (16, 47),
            vec![mirror(0), clean_aperture(14, 3, [0, 1], [-19, 1])],
        ),
    ] {
        let bytes = tiled_fixture(&config, &payload, layout, &properties, canvas);
        assert_matches_normal_decode(&bytes);
    }
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn grid_dimensions_are_limited_to_500_megapixels() {
    let nals = nal_sets();
    let config = configuration(&nals[1]);
    let decode = |dimensions| {
        decode_bounded(
            BoundedInput::Bytes(&coded_fixture(
                Primary::Grid,
                &config,
                dimensions,
                &[&nals[3]],
                &[],
                None,
            )),
            Default::default(),
        )
    };
    assert!(matches!(
        decode((22_361, 22_361)),
        Err(BoundedDecodeError::LimitExceeded("grid dimensions"))
    ));
    assert!(matches!(
        decode((22_360, 22_360)),
        Err(BoundedDecodeError::Malformed("ispe differs from SPS"))
    ));
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn ten_bit_sdr_matches_normal_decode_and_icc_conversion() {
    let bytes = include_bytes!("testdata/apple-p3-10bit-64x48.heic");
    let normal = crate::decode_bytes_to_rgb8(bytes).unwrap();
    assert_eq!(normal.source_bit_depth, 10);
    let mut expected = vec![0; normal.pixels.len()];
    moxcms::ColorProfile::new_from_slice(normal.icc_profile.as_ref().unwrap())
        .unwrap()
        .create_transform_8bit(
            moxcms::Layout::Rgb,
            &moxcms::ColorProfile::new_srgb(),
            moxcms::Layout::Rgb,
            Default::default(),
        )
        .unwrap()
        .transform(&normal.pixels, &mut expected)
        .unwrap();
    let bounded = decode_bounded(BoundedInput::Bytes(bytes), Default::default())
        .unwrap()
        .image;
    assert_eq!((bounded.width, bounded.height), (64, 48));
    assert_eq!(bounded.source_bit_depth, 10);
    assert_eq!(bounded.pixels, expected);
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn ten_bit_slices_may_use_negative_qp() {
    let bytes = include_bytes!("testdata/x265-10bit-negative-qp-32x32.heic");
    let normal = crate::decode_bytes_to_rgb8(bytes).unwrap();
    let bounded = decode_bounded(BoundedInput::Bytes(bytes), Default::default())
        .unwrap()
        .image;
    assert_eq!((bounded.width, bounded.height), (32, 32));
    assert_eq!(bounded.source_bit_depth, 10);
    assert_eq!(bounded.pixels, normal.pixels);
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn ten_bit_odd_crops_convert_chroma_at_the_coded_depth() {
    let bytes = include_bytes!("testdata/x265-10bit-odd-crop-61x60.heic");
    let budget = memory::Budget::new(128 * 1024 * 1024);
    let mut source = container::Source::new(BoundedInput::Bytes(bytes)).unwrap();
    let metadata = source.metadata(&budget).unwrap();
    let index = container::Index::parse(&metadata, source.len(), &budget).unwrap();
    let grid = grid::Grid::preflight(&index, &mut source, &budget).unwrap();
    let color = grid.tiles[0].color.overridden_by(&grid.properties.color);
    assert!(chroma::Yuv444::new(&grid, &color).unwrap().is_some());
    let normal = crate::decode_bytes_to_rgb8(bytes).unwrap();
    let bounded = decode_bounded(BoundedInput::Bytes(bytes), Default::default())
        .unwrap()
        .image;
    assert_eq!((bounded.width, bounded.height), (61, 60));
    assert_eq!(bounded.source_bit_depth, 10);
    assert_eq!(bounded.pixels, normal.pixels);
}

#[test]
fn rolling_decoder_refuses_high_bit_depth() {
    let bytes = include_bytes!("testdata/x265-10bit-negative-qp-32x32.heic");
    let budget = memory::Budget::new(128 * 1024 * 1024);
    let mut source = container::Source::new(BoundedInput::Bytes(bytes)).unwrap();
    let metadata = source.metadata(&budget).unwrap();
    let index = container::Index::parse(&metadata, source.len(), &budget).unwrap();
    let grid = grid::Grid::preflight(&index, &mut source, &budget).unwrap();
    let tile = &grid.tiles[0];
    let mut payload = vec![0; tile.payload_len];
    index
        .read_item(tile.item, &mut source, &mut payload)
        .unwrap();
    assert!(matches!(
        codec::prepare(tile.config, &payload)
            .unwrap()
            .decode_incremental(|_, _| Ok(())),
        Err(crate::heic_decoder::HevcError::Unsupported(
            "incremental bit depth"
        ))
    ));
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn hdr_output_is_area_averaged_after_tone_mapping() {
    let bytes = include_bytes!("testdata/apple-pq-64x48.heic");
    let full = decode_bounded(BoundedInput::Bytes(bytes), Default::default())
        .unwrap()
        .image;
    let reduced = decode_bounded(
        BoundedInput::Bytes(bytes),
        BoundedDecodeOptions {
            max_side: 16,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(reduced.original_dimensions, (64, 48));
    assert_eq!((reduced.image.width, reduced.image.height), (16, 12));
    for y in 0..12 {
        for x in 0..16 {
            for channel in 0..3 {
                let sum: u32 = (0..16)
                    .map(|i| {
                        let index = ((y * 4 + i / 4) * 64 + x * 4 + i % 4) * 3 + channel;
                        u32::from(full.pixels[index])
                    })
                    .sum();
                let actual = reduced.image.pixels[(y * 16 + x) * 3 + channel];
                assert!(u32::from(actual).abs_diff((sum + 8) / 16) <= 1);
            }
        }
    }
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn repeated_pixi_must_agree() {
    let nals = nal_sets();
    let config = configuration(&nals[1]);
    let pixi = |depth: u8| full_box(b"pixi", 0, &[3, depth, depth, depth]);
    let decode = |properties: &[Vec<u8>]| {
        let bytes = fixture(std::slice::from_ref(&config), &nals[3], properties);
        decode_bounded(BoundedInput::Bytes(&bytes), Default::default()).map(|d| d.image.pixels)
    };
    assert_eq!(decode(&[pixi(8), pixi(8)]).unwrap(), decode(&[]).unwrap());
    assert!(matches!(
        decode(&[pixi(8), pixi(10)]),
        Err(BoundedDecodeError::Malformed("conflicting pixi"))
    ));
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn pixi_must_match_the_coded_bit_depth() {
    let original = include_bytes!("testdata/apple-pq-64x48.heic");
    let pixi = original.windows(4).position(|b| b == b"pixi").unwrap();
    assert_eq!(original[pixi + 8..pixi + 12], [3, 10, 10, 10]);
    for (depths, expected) in [
        ([8, 8, 8], "pixi differs from SPS bit depth"),
        ([12, 12, 12], "pixi differs from SPS bit depth"),
        ([10, 8, 10], "pixi channels"),
    ] {
        let mut bytes = original.to_vec();
        bytes[pixi + 9..pixi + 12].copy_from_slice(&depths);
        assert!(matches!(
            decode_bounded(BoundedInput::Bytes(&bytes), Default::default()),
            Err(BoundedDecodeError::Unsupported(message)) if message == expected
        ));
    }
    for bytes in [
        include_bytes!("testdata/apple-pq-64x48.heic").as_slice(),
        include_bytes!("testdata/apple-p3-10bit-64x48.heic"),
    ] {
        assert!(matches!(
            crate::decode_bounded_tiny(BoundedInput::Bytes(bytes), Default::default()),
            Err(BoundedDecodeError::Unsupported(
                "row decoding requires 8-bit HEVC"
            ))
        ));
        #[cfg(feature = "incremental-experiment")]
        assert!(matches!(
            incremental::decode(BoundedInput::Bytes(bytes), Default::default()),
            Err(BoundedDecodeError::Unsupported(
                "row decoding requires 8-bit HEVC"
            ))
        ));
    }
}

#[test]
fn light_level_properties_are_read_from_primary_and_tiles() {
    let nals = nal_sets();
    let config = configuration(&nals[1]);
    let clli = box_bytes(b"clli", &[3, 112, 0, 200]);
    let mdcv = box_bytes(
        b"mdcv",
        &[
            [0; 16].as_slice(),
            &10_000_000u32.to_be_bytes(),
            &[0, 0, 0, 50],
        ]
        .concat(),
    );
    let preflight = |properties: &[Vec<u8>], primary: &[usize], tiles: &[usize]| {
        let bytes = fixture_with_exif_info(
            std::slice::from_ref(&config),
            &nals[3],
            properties,
            primary,
            tiles,
            None,
            b"Exif\0",
        );
        let budget = memory::Budget::new(128 * 1024 * 1024);
        let mut source = container::Source::new(BoundedInput::Bytes(&bytes)).unwrap();
        let metadata = source.metadata(&budget).unwrap();
        let index = container::Index::parse(&metadata, source.len(), &budget).unwrap();
        grid::Grid::preflight(&index, &mut source, &budget).map(|grid| {
            let color = grid.tiles[0].color.overridden_by(&grid.properties.color);
            (
                color.content_light_level,
                color.mastering_luminance,
                color.peak_luminance(),
            )
        })
    };
    let properties = [clli.clone(), mdcv.clone()];
    assert_eq!(
        preflight(&properties, &[0], &[1]).unwrap(),
        (Some(880), Some(10_000_000), Some(880.0))
    );
    assert_eq!(
        preflight(&properties, &[], &[1]).unwrap(),
        (None, Some(10_000_000), Some(1000.0))
    );
    let short_clli = box_bytes(b"clli", &[3, 112, 0]);
    let long_clli = box_bytes(b"clli", &[3, 112, 0, 200, 0]);
    let short_mdcv = box_bytes(b"mdcv", &[0; 23]);
    for (properties, expected) in [
        (
            vec![clli.clone(), box_bytes(b"clli", &[1, 244, 0, 100])],
            (Some(880), None, Some(880.0)),
        ),
        (
            vec![mdcv.clone(), box_bytes(b"mdcv", &[0; 24])],
            (None, Some(10_000_000), Some(1000.0)),
        ),
        (
            vec![short_clli.clone(), clli.clone()],
            (Some(880), None, Some(880.0)),
        ),
        (vec![long_clli, short_mdcv.clone()], (None, None, None)),
    ] {
        assert_eq!(preflight(&properties, &[0, 1], &[]).unwrap(), expected);
    }
    #[cfg(not(feature = "decoder-tracing"))]
    {
        let decode = |properties: &[Vec<u8>]| {
            let bytes = fixture(std::slice::from_ref(&config), &nals[3], properties);
            decode_bounded(BoundedInput::Bytes(&bytes), Default::default())
                .unwrap()
                .image
                .pixels
        };
        let plain = decode(&[]);
        assert_eq!(decode(&properties), plain);
        assert_eq!(decode(&[short_clli, short_mdcv]), plain);
    }
}

#[test]
fn tiles_with_different_light_levels_form_one_grid() {
    let nals = nal_sets();
    let config = configuration(&nals[1]);
    let tiles = [config.clone(), config];
    let mastering = |units: u32| {
        box_bytes(
            b"mdcv",
            &[[0; 16].as_slice(), &units.to_be_bytes(), &[0; 4]].concat(),
        )
    };
    let properties = [
        box_bytes(b"clli", &[3, 112, 0, 200]),
        box_bytes(b"clli", &[1, 244, 0, 100]),
        box_bytes(b"clli", &[3, 112, 0]),
        box_bytes(b"clli", &[0; 4]),
        mastering(0),
        mastering(40_000_000),
    ];
    let grid = |primary: &[usize], first: &[usize], second: &[usize]| {
        fixture_with_canvas(
            &tiles,
            &nals[3],
            &properties,
            primary,
            &[first, second],
            None,
            b"Exif\0",
            (31, 15),
        )
    };
    let peak = |bytes: &[u8]| {
        let budget = memory::Budget::new(128 * 1024 * 1024);
        let mut source = container::Source::new(BoundedInput::Bytes(bytes)).unwrap();
        let metadata = source.metadata(&budget).unwrap();
        let index = container::Index::parse(&metadata, source.len(), &budget).unwrap();
        let grid = grid::Grid::preflight(&index, &mut source, &budget).unwrap();
        grid.tiles[0]
            .color
            .overridden_by(&grid.properties.color)
            .peak_luminance()
    };
    #[cfg(not(feature = "decoder-tracing"))]
    let plain = decode_bounded(
        BoundedInput::Bytes(&grid(&[], &[], &[])),
        Default::default(),
    )
    .unwrap()
    .image
    .pixels;
    for (primary, first, second, expected) in [
        (&[][..], &[0][..], &[1][..], Some(880.0)),
        (&[], &[0], &[2], Some(880.0)),
        (&[], &[2], &[0], None),
        (&[], &[], &[0], None),
        (&[3], &[0], &[], Some(880.0)),
        (&[4], &[5], &[5], Some(4000.0)),
        (&[3, 4], &[0, 5], &[], Some(880.0)),
    ] {
        let bytes = grid(primary, first, second);
        assert_eq!(peak(&bytes), expected);
        #[cfg(not(feature = "decoder-tracing"))]
        assert_eq!(
            decode_bounded(BoundedInput::Bytes(&bytes), Default::default())
                .unwrap()
                .image
                .pixels,
            plain
        );
        #[cfg(all(feature = "incremental-experiment", not(feature = "decoder-tracing")))]
        assert_eq!(
            incremental::decode(BoundedInput::Bytes(&bytes), Default::default())
                .unwrap()
                .0
                .image
                .pixels,
            plain
        );
    }
}

#[cfg(feature = "parallel-grid")]
#[test]
fn ordered_tile_decoding_refills_a_freed_slot_before_finishing_the_next_tile() {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    let events = std::cell::RefCell::new(Vec::new());
    decode_in_order(
        &pool,
        5,
        |tile| {
            events.borrow_mut().push(("start", tile));
            Ok(tile)
        },
        |tile| {
            if tile == 0 {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Ok(tile)
        },
        |tile| events.borrow_mut().push(("finish", tile)),
    )
    .unwrap();
    assert_eq!(
        events.into_inner(),
        [
            ("start", 0),
            ("start", 1),
            ("finish", 0),
            ("start", 2),
            ("finish", 1),
            ("start", 3),
            ("finish", 2),
            ("start", 4),
            ("finish", 3),
            ("finish", 4),
        ]
    );
}

#[cfg(feature = "parallel-grid")]
#[test]
fn ordered_tile_decoding_propagates_tile_panics_alongside_tile_errors() {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    for panicking in [0, 1] {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            decode_in_order(
                &pool,
                2,
                Ok,
                |tile| {
                    if tile == panicking {
                        panic!("tile {tile}");
                    }
                    Err::<(), _>(BoundedDecodeError::Malformed("tile"))
                },
                |()| {},
            )
        }));
        assert!(outcome.is_err(), "tile {panicking}");
    }
}

#[cfg(not(feature = "decoder-tracing"))]
fn primary_coded_items(bytes: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
    let budget = memory::Budget::new(128 * 1024 * 1024);
    let mut source = container::Source::new(BoundedInput::Bytes(bytes)).unwrap();
    let metadata = source.metadata(&budget).unwrap();
    let index = container::Index::parse(&metadata, source.len(), &budget).unwrap();
    let primary = &index.items[index.primary];
    let items: Vec<usize> = if &primary.kind == b"grid" {
        index
            .references
            .iter()
            .find(|reference| &reference.kind == b"dimg" && reference.from == primary.id)
            .unwrap()
            .targets()
            .map(|id| index.item(id).unwrap())
            .collect()
    } else {
        vec![index.primary]
    };
    items
        .into_iter()
        .map(|item| {
            let (_, config) = index
                .properties(item)
                .find(|(_, property)| &property.kind == b"hvcC")
                .unwrap();
            let mut payload = vec![0; index.items[item].location.unwrap().length];
            index.read_item(item, &mut source, &mut payload).unwrap();
            (config.data.to_vec(), payload)
        })
        .collect()
}

#[cfg(not(feature = "decoder-tracing"))]
fn uses_wavefront(config: &[u8]) -> bool {
    let (nals, _) = codec::configuration(config).unwrap();
    let pps =
        crate::heic_decoder::hevc::bitstream::parse_single_nal_bounded(nals.parameters[2].unwrap())
            .unwrap();
    crate::heic_decoder::hevc::params::parse_pps_bounded(&pps.payload)
        .unwrap()
        .entropy_coding_sync_enabled_flag
}

#[cfg(not(feature = "decoder-tracing"))]
fn assert_rows_match_whole_decode(config: &[u8], payload: &[u8]) -> u32 {
    let whole = codec::prepare(config, payload).unwrap().decode().unwrap();
    let info = rows::info(config, payload).unwrap();
    assert_eq!(
        (info.coded_width, info.coded_height),
        (whole.width, whole.height)
    );
    assert_eq!(
        (info.width, info.height),
        (whole.cropped_width(), whole.cropped_height())
    );
    let mut bands = 0;
    let mut next = 0;
    rows::decode_rows(config, payload, |band| {
        assert_eq!(band.top, next);
        assert_eq!(band.width, whole.width);
        for (component, samples, stride) in [
            (0, band.luma, band.luma_stride),
            (1, band.cb, band.chroma_stride),
            (2, band.cr, band.chroma_stride),
        ] {
            let (expected, expected_stride) = whole.plane(component);
            let first = if component == 0 {
                band.top
            } else {
                band.top / 2
            };
            let rows = if component == 0 {
                band.rows
            } else {
                band.rows.div_ceil(2)
            };
            assert_eq!(stride, expected_stride);
            assert_eq!(samples.len(), rows as usize * stride);
            assert!(
                samples == &expected[first as usize * stride..][..samples.len()],
                "component {component} differs in rows from {}",
                band.top
            );
        }
        bands += 1;
        next += band.rows;
    })
    .unwrap();
    assert_eq!(next, whole.height);
    bands
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn wavefront_row_bands_match_whole_tile_decodes() {
    let fixtures: [(&[u8], usize); 4] = [
        (include_bytes!("testdata/apple-semantic-mattes.heic"), 4),
        (
            include_bytes!("../testdata/apple-alpha-grid-1030x520.heic"),
            6,
        ),
        (include_bytes!("../testdata/apple-alpha-192x64.heic"), 1),
        (include_bytes!("../testdata/apple-alpha-40x30.heic"), 1),
    ];
    for (bytes, tiles) in fixtures {
        let items = primary_coded_items(bytes);
        assert_eq!(items.len(), tiles);
        for (config, payload) in items {
            assert!(uses_wavefront(&config));
            let info = rows::info(&config, &payload).unwrap();
            assert_eq!(
                assert_rows_match_whole_decode(&config, &payload),
                info.coded_height.div_ceil(32)
            );
        }
    }
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn row_api_decodes_single_substream_slices_and_reports_errors() {
    let nals = nal_sets();
    let config = configuration(&nals[1]);
    let payload = [
        &(asymmetric_payload().len() as u32).to_be_bytes()[..],
        &asymmetric_payload(),
    ]
    .concat();
    assert!(!uses_wavefront(&config));
    assert!(assert_rows_match_whole_decode(&config, &payload) > 0);
    assert!(matches!(
        rows::info(&config[..22], &payload),
        Err(BoundedDecodeError::Malformed(_))
    ));
    assert!(rows::decode_rows(&config, &payload[..payload.len() - 8], |_| {}).is_err());
}

#[cfg(not(feature = "decoder-tracing"))]
fn assert_tiny_matches_bounded(bytes: &[u8], options: BoundedDecodeOptions) {
    let bounded = decode_bounded(BoundedInput::Bytes(bytes), options).unwrap();
    let tiny = crate::decode_bounded_tiny(BoundedInput::Bytes(bytes), options).unwrap();
    assert_eq!(tiny.original_dimensions, bounded.original_dimensions);
    assert_eq!(
        (tiny.image.width, tiny.image.height),
        (bounded.image.width, bounded.image.height)
    );
    assert_eq!(tiny.image.pixels, bounded.image.pixels);
}

#[cfg(not(feature = "decoder-tracing"))]
fn wavefront_grids() -> Vec<Vec<u8>> {
    let mattes = include_bytes!("testdata/apple-semantic-mattes.heic").to_vec();
    let mut depth = include_bytes!("../testdata/apple-alpha-grid-1030x520.heic").to_vec();
    let alpha = b"urn:mpeg:hevc:2015:auxid:1";
    let offset = depth.windows(alpha.len()).position(|w| w == alpha).unwrap();
    depth[offset + alpha.len() - 1] = b'2';
    let mut grids = Vec::new();
    for original in [mattes, depth] {
        let rotation = original.windows(4).position(|w| w == b"irot").unwrap() + 4;
        for turn in 0..4 {
            let mut bytes = original.clone();
            bytes[rotation] = turn;
            grids.push(bytes);
        }
    }
    grids
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn tiny_decode_matches_bounded_decode_on_wavefront_grids() {
    for bytes in wavefront_grids() {
        assert!(
            primary_coded_items(&bytes)
                .iter()
                .all(|(config, _)| uses_wavefront(config))
        );
        for max_side in [6000, 333, 64, 7] {
            assert_tiny_matches_bounded(
                &bytes,
                BoundedDecodeOptions {
                    max_side,
                    ..Default::default()
                },
            );
        }
    }
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn tiny_decode_reads_paths_like_bytes() {
    use std::io::Write;

    let bytes = &wavefront_grids()[1];
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!("heic-tiny-{}-{nonce}.heic", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    file.write_all(bytes).unwrap();
    drop(file);
    let options = BoundedDecodeOptions {
        max_side: 300,
        ..Default::default()
    };
    let actual = crate::decode_bounded_tiny(BoundedInput::Path(&path), options);
    std::fs::remove_file(&path).unwrap();
    let expected = decode_bounded(BoundedInput::Bytes(bytes), options).unwrap();
    assert_eq!(actual.unwrap().image.pixels, expected.image.pixels);
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn tiny_decode_admits_budgets_too_small_for_bounded_decode() {
    let bytes = &wavefront_grids()[0];
    let output = 1024 * 1024 * 3;
    let options = BoundedDecodeOptions {
        max_side: 1024,
        max_memory_bytes: output + 2 * 1024 * 1024,
    };
    assert!(matches!(
        decode_bounded(BoundedInput::Bytes(bytes), options),
        Err(BoundedDecodeError::MemoryBudgetExceeded { .. })
    ));
    let tiny = crate::decode_bounded_tiny(BoundedInput::Bytes(bytes), options).unwrap();
    assert_eq!(tiny.image.pixels.len(), output);
    assert!(matches!(
        crate::decode_bounded_tiny(
            BoundedInput::Bytes(bytes),
            BoundedDecodeOptions {
                max_memory_bytes: output,
                ..options
            }
        ),
        Err(BoundedDecodeError::MemoryBudgetExceeded { .. })
    ));
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn tiny_decode_refuses_coded_grid_configuration_like_bounded() {
    let config = configuration(&nal_sets()[1]);
    let bytes = fixture_with_exif_info(
        &[config.clone(), config.clone()],
        &nal_sets()[3],
        &[box_bytes(b"hvcC", &config)],
        &[0],
        &[],
        None,
        b"Exif\0",
    );
    for result in [
        decode_bounded(BoundedInput::Bytes(&bytes), Default::default()),
        crate::decode_bounded_tiny(BoundedInput::Bytes(&bytes), Default::default()),
    ] {
        assert!(matches!(
            result,
            Err(BoundedDecodeError::Unsupported("coded grid configuration"))
        ));
    }
}

#[cfg(not(feature = "decoder-tracing"))]
#[test]
fn row_api_refuses_high_bit_depth_items() {
    let items = primary_coded_items(include_bytes!("testdata/apple-p3-10bit-64x48.heic"));
    assert!(!items.is_empty());
    for (config, payload) in items {
        assert!(rows::info(&config, &payload).is_ok());
        assert!(matches!(
            rows::decode_rows(&config, &payload, |_| {}),
            Err(BoundedDecodeError::Unsupported("incremental bit depth"))
        ));
    }
}
