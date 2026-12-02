use std::io::{BufReader, Read};

use crate::heic_decoder::HevcError;
use crate::heic_decoder::hevc::DecodedFrame;
use crate::heic_decoder::hevc::bounded::{Geometry, Prepared};
use crate::heic_decoder::hevc::incremental::Statistics;

use super::chroma::{Samples, Yuv444};
use super::container::{Index, Reader, Source};
use super::grid::{Grid, Properties, Tile};
use super::memory::Budget;
use super::resample::{Accumulator, Layout, Rectangle, Region, zeroed};
use super::{
    BoundedDecodeError as Error, BoundedDecodeOptions, BoundedInput, BoundedRgbImage, Result,
    codec, color,
};

const SLICE_PREFIX_BYTES: usize = 65536;
const PARSED_HEADER_BYTES: usize = 64 * 1024;

struct Slice {
    offset: usize,
    length: usize,
    prefix: Vec<u8>,
}

fn slice(index: &Index<'_>, source: &mut Source<'_>, item: usize, config: &[u8]) -> Result<Slice> {
    let (_, length_size) = codec::configuration(config)?;
    let length = index.items[item]
        .location
        .ok_or(Error::Malformed("coded item location"))?
        .length;
    let mut position = 0;
    let mut found = None;
    let mut count = 0;
    while position < length {
        count += 1;
        if count > 1024 {
            return Err(Error::LimitExceeded("NAL count"));
        }
        let mut bytes = [0; 4];
        index.read_range(item, source, position, &mut bytes[..length_size])?;
        let size = bytes[..length_size]
            .iter()
            .fold(0usize, |n, &b| (n << 8) | usize::from(b));
        position += length_size;
        if size < 2 || size > length - position {
            return Err(Error::Malformed("NAL length"));
        }
        index.read_range(item, source, position, &mut bytes[..2])?;
        if bytes[0] & 0x81 != 0 || bytes[1] != 1 {
            return Err(Error::Unsupported("NAL layer or temporal id"));
        }
        match bytes[0] >> 1 & 63 {
            19 | 20 => {
                if found.is_some() {
                    return Err(Error::Unsupported("multiple slices"));
                }
                let mut prefix = zeroed(size.min(SLICE_PREFIX_BYTES))?;
                index.read_range(item, source, position, &mut prefix)?;
                found = Some(Slice {
                    offset: position + 2,
                    length: size - 2,
                    prefix,
                });
            }
            35 | 38..=40 => {}
            _ => {
                return Err(Error::Unsupported(
                    "row decoding requires configuration parameter sets and one IDR",
                ));
            }
        }
        position += size;
    }
    found.ok_or(Error::Malformed("missing IDR"))
}

fn prepared<'a>(config: &'a [u8], slice: &'a Slice) -> Result<Prepared<'a>> {
    let (nals, _) = codec::configuration(config)?;
    let parameter = |i: usize| nals.parameters[i].ok_or(Error::Malformed("missing parameter set"));
    Ok(Prepared::new(
        parameter(0)?,
        parameter(1)?,
        parameter(2)?,
        &slice.prefix,
    )?)
}

struct ItemRange<'a, 'b, 'c> {
    index: &'a Index<'b>,
    source: &'a mut Source<'c>,
    item: usize,
    position: usize,
    remaining: usize,
}

impl Read for ItemRange<'_, '_, '_> {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        let count = output.len().min(self.remaining);
        self.index
            .read_range(self.item, self.source, self.position, &mut output[..count])
            .map_err(std::io::Error::other)?;
        self.position += count;
        self.remaining -= count;
        Ok(count)
    }
}

struct Rbsp<R> {
    input: R,
    zeroes: u8,
}

impl<R: Read> Read for Rbsp<R> {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        let mut count = 0;
        while count < output.len() {
            let mut byte = [0];
            if self.input.read(&mut byte)? == 0 {
                break;
            }
            let byte = byte[0];
            if self.zeroes == 2 && byte == 3 {
                self.zeroes = 0;
                continue;
            }
            self.zeroes = if byte == 0 {
                (self.zeroes + 1).min(2)
            } else {
                0
            };
            output[count] = byte;
            count += 1;
        }
        Ok(count)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Strategy {
    Experiment,
    Tiny,
}

impl Strategy {
    fn header_bytes(self, config: &[u8], item_len: usize) -> Result<usize> {
        match self {
            Self::Experiment => Ok(2 * 1024 * 1024),
            Self::Tiny => {
                let (nals, _) = codec::configuration(config)?;
                let prefix = item_len.min(SLICE_PREFIX_BYTES);
                let parameters: usize = nals
                    .parameters
                    .iter()
                    .flatten()
                    .map(|nal| unescaped_bytes(nal.len()))
                    .sum();
                Ok(parameters + prefix + unescaped_bytes(prefix) + PARSED_HEADER_BYTES)
            }
        }
    }

    fn workspace(
        self,
        prepared: &Prepared<'_>,
        item_len: usize,
        header_bytes: usize,
    ) -> Result<usize> {
        Ok(match self {
            Self::Experiment => prepared.incremental_workspace()?,
            Self::Tiny => {
                let payload = if prepared.uses_wavefront() {
                    item_len.saturating_mul(4)
                } else {
                    0
                };
                prepared
                    .row_workspace()?
                    .saturating_add(header_bytes)
                    .saturating_add(payload)
            }
        })
    }

    fn reads_whole_item(self, prepared: &Prepared<'_>) -> bool {
        self == Self::Tiny && prepared.uses_wavefront()
    }

    fn pipelines(self, geometry: Geometry) -> bool {
        self == Self::Experiment
            && u64::from(geometry.width) * u64::from(geometry.height) >= 1024 * 1024
    }
}

fn plan<'a>(
    index: &Index<'a>,
    source: &mut Source<'_>,
    budget: &Budget,
    strategy: Strategy,
) -> Result<Grid<'a>> {
    let primary = index.primary;
    let properties = Properties::read(index, primary, false)?;
    let (width, height) = properties
        .dimensions
        .ok_or(Error::Malformed("primary dimensions"))?;
    let is_grid = index.items[primary].kind == *b"grid";
    if is_grid && properties.config.is_some() {
        return Err(Error::Unsupported("coded grid configuration"));
    }
    let (rows, columns) = if is_grid {
        let len = index.items[primary]
            .location
            .ok_or(Error::Malformed("grid location"))?
            .length;
        if !matches!(len, 8 | 12) {
            return Err(Error::Malformed("grid length"));
        }
        let mut bytes = [0; 12];
        index.read_item(primary, source, &mut bytes[..len])?;
        let mut r = Reader::new(&bytes[..len]);
        if r.uint(1)? != 0 {
            return Err(Error::Unsupported("grid version"));
        }
        let flags = r.uint(1)?;
        if flags > 1 {
            return Err(Error::Unsupported("grid flags"));
        }
        let rows = r.uint(1)? as u32 + 1;
        let columns = r.uint(1)? as u32 + 1;
        let size = if flags == 0 { 2 } else { 4 };
        if r.uint(size)? != u64::from(width) || r.uint(size)? != u64::from(height) {
            return Err(Error::Malformed("grid dimensions"));
        }
        r.finish()?;
        (rows, columns)
    } else {
        (1, 1)
    };
    if width == 0
        || height == 0
        || u64::from(width) * u64::from(height) > 256_000_000
        || rows * columns > 4096
    {
        return Err(Error::LimitExceeded("row decoding image dimensions"));
    }
    let tile_count = (rows * columns) as usize;
    let reference = if is_grid {
        let mut references = index
            .references
            .iter()
            .filter(|r| r.from == index.items[primary].id && r.kind == *b"dimg");
        let reference = references
            .next()
            .ok_or(Error::Malformed("grid references"))?;
        if references.next().is_some() {
            return Err(Error::Malformed("duplicate grid references"));
        }
        if reference.targets().count() != tile_count {
            return Err(Error::Malformed("tile count"));
        }
        Some(reference)
    } else {
        None
    };
    let tile_ids = reference
        .into_iter()
        .flat_map(|reference| reference.targets())
        .chain((!is_grid).then_some(index.items[primary].id));
    let mut tiles = budget.buffer::<Tile<'a>>(tile_count, "tile index")?;
    for id in tile_ids {
        let item = index.item(id)?;
        if !matches!(&index.items[item].kind, b"hvc1" | b"hev1") {
            return Err(Error::Unsupported("direct HEVC item required"));
        }
        let props = Properties::read(index, item, is_grid)?;
        let config = props.config.ok_or(Error::Malformed("missing hvcC"))?;
        let item_len = index.items[item]
            .location
            .ok_or(Error::Malformed("coded item location"))?
            .length;
        let header_bytes = strategy.header_bytes(config, item_len)?;
        let _headers = budget.reserve(header_bytes, "header parsing")?;
        let slice = slice(index, source, item, config)?;
        let prepared = prepared(config, &slice)?;
        let geometry = prepared.geometry;
        if [
            Some(geometry.bit_depth),
            props.bit_depth,
            properties.bit_depth,
        ]
        .into_iter()
        .flatten()
        .any(|depth| depth != 8)
        {
            return Err(Error::Unsupported("row decoding requires 8-bit HEVC"));
        }
        let workspace_bytes = strategy.workspace(&prepared, item_len, header_bytes)?;
        if props.dimensions != Some((geometry.width, geometry.height)) {
            return Err(Error::Malformed("ispe differs from SPS"));
        }
        if tiles.first().is_some_and(|first| {
            first.geometry != geometry || !first.color.same_profile(&props.color)
        }) {
            return Err(Error::Unsupported("nonuniform grid"));
        }
        tiles.push(Tile {
            item,
            config,
            geometry,
            color: props.color,
            payload_len: slice.length,
            workspace_bytes,
        })?;
    }
    let g = tiles[0].geometry;
    if g.width * columns < width
        || g.height * rows < height
        || g.width * (columns - 1) >= width
        || g.height * (rows - 1) >= height
    {
        return Err(Error::Malformed("tile coverage"));
    }
    let exif = super::grid::validate_references(index, source, &tiles, budget)?;
    Ok(Grid {
        width,
        height,
        columns,
        tiles,
        properties,
        exif,
    })
}

#[cfg(feature = "incremental-experiment")]
pub fn decode(
    input: BoundedInput<'_>,
    options: BoundedDecodeOptions,
) -> Result<(BoundedRgbImage, [u64; 3])> {
    decode_rows(input, options, Strategy::Experiment)
}

pub fn decode_tiny(
    input: BoundedInput<'_>,
    options: BoundedDecodeOptions,
) -> Result<BoundedRgbImage> {
    Ok(decode_rows(input, options, Strategy::Tiny)?.0)
}

fn decode_rows(
    input: BoundedInput<'_>,
    options: BoundedDecodeOptions,
    strategy: Strategy,
) -> Result<(BoundedRgbImage, [u64; 3])> {
    if options.max_side == 0 || options.max_side > 6000 || options.max_memory_bytes < 65536 {
        return Err(Error::InvalidOptions("row decoding dimensions or budget"));
    }
    if cfg!(feature = "decoder-tracing") {
        return Err(Error::Unsupported("decoder tracing"));
    }
    let budget = Budget::new(options.max_memory_bytes);
    let _runtime = budget.reserve(65536, "runtime")?;
    let mut source = Source::new(input)?;
    let metadata = source.metadata(&budget)?;
    let index = Index::parse(&metadata, source.len(), &budget)?;
    let grid = plan(&index, &mut source, &budget, strategy)?;
    let layout = Layout::new(&grid, options.max_side)?;
    let color = grid.tiles[0].color.overridden_by(&grid.properties.color);
    let yuv444 = Yuv444::new(&grid, &color)?;
    if yuv444.is_some() && grid.tiles.len() != 1 {
        return Err(Error::Unsupported("grid 4:4:4 chroma conversion"));
    }
    let _chroma_workspace = if yuv444.is_some() {
        Some(budget.reserve(
            grid.tiles[0].geometry.coded_width as usize * 4 * 65
                + Yuv444::workspace_bytes(layout.width),
            "chroma interpolation band",
        )?)
    } else {
        None
    };
    let transform = color::ColorTransform::new(
        &color,
        grid.tiles[0].geometry.primaries,
        grid.tiles[0].geometry.transfer,
        grid.tiles[0].geometry.bit_depth,
        &budget,
    )?;
    if transform.tone_map().is_some() {
        return Err(Error::Unsupported("row decoding requires SDR color"));
    }
    let mut accumulator = Accumulator::new(layout, &budget)?;
    let output_len = layout.display_width as usize * layout.display_height as usize * 3;
    let workspace = grid.tiles.iter().map(|t| t.workspace_bytes).max().unwrap();
    let _workspace = budget.reserve(workspace, "rolling reconstruction and conversion")?;
    let mut output = budget.zeroed(output_len, "RGB output")?;
    let mut statistics = [0; 3];
    for (i, tile) in grid.tiles.iter().enumerate() {
        let tx = i as u32 % grid.columns * tile.geometry.width;
        let ty = i as u32 / grid.columns * tile.geometry.height;
        let region = layout.region(tx, ty, tile.geometry.width, tile.geometry.height);
        let mut rows = Rows::new(layout, region)?;
        let slice = slice(&index, &mut source, tile.item, tile.config)?;
        let prepared = prepared(tile.config, &slice)?;
        if prepared.geometry != tile.geometry {
            return Err(Error::Malformed("changed coded header"));
        }
        let mut conversion = Conversion::default();
        let mut bands = ChromaBands::new(if yuv444.is_some() {
            Some(prepared.output_band()?)
        } else {
            None
        })?;
        let mut conversion_geometry = tile.geometry;
        if grid.tiles.len() == 1 {
            conversion_geometry.width = conversion_geometry.width.min(grid.width);
            conversion_geometry.height = conversion_geometry.height.min(grid.height);
        }
        let mut process =
            |start: u32, frame: &DecodedFrame, halo: Option<ChromaHalo<'_>>| -> Result<()> {
                let g = conversion_geometry;
                let first = start.max(g.crop[2]);
                let last = (start + frame.height).min(g.crop[2] + g.height);
                if first >= last {
                    return Ok(());
                }
                let band = Rectangle {
                    left: tx,
                    top: ty + first - g.crop[2],
                    width: g.width,
                    height: last - first,
                };
                let (area, pixels) = match (&yuv444, halo) {
                    (Some(yuv444), Some(halo)) => {
                        let area = band.intersection(layout.source());
                        if area.is_empty() {
                            return Ok(());
                        }
                        let samples = BandSamples {
                            frame,
                            start,
                            crop: [g.crop[0], g.crop[2]],
                            halo,
                        };
                        let pixels =
                            conversion.convert_yuv444(yuv444, &samples, area, &transform)?;
                        (area, pixels)
                    }
                    _ => {
                        let pixels = conversion.convert(
                            frame,
                            g,
                            ConversionRegion {
                                y: first - start,
                                height: last - first,
                            },
                            &color,
                            &transform,
                        )?;
                        (band, pixels)
                    }
                };
                for (y, row) in (area.top..).zip(pixels.chunks_exact(area.width as usize * 3)) {
                    if y < layout.top + region.top || y >= layout.top + region.bottom {
                        continue;
                    }
                    rows.add(
                        y - layout.top,
                        area.left,
                        row,
                        &mut accumulator,
                        &mut output,
                    );
                }
                Ok(())
            };
        let stats = if strategy.reads_whole_item(&prepared) {
            drop(prepared);
            drop(slice);
            let mut payload = zeroed(
                index.items[tile.item]
                    .location
                    .ok_or(Error::Malformed("coded item location"))?
                    .length,
            )?;
            index.read_item(tile.item, &mut source, &mut payload)?;
            let whole = codec::prepare(tile.config, &payload)?;
            if whole.geometry != tile.geometry {
                return Err(Error::Malformed("changed coded header"));
            }
            decode_in_sequence(&mut bands, &mut process, |emit| {
                whole.decode_incremental(emit)
            })?
        } else if strategy.pipelines(tile.geometry) {
            let mut rbsp = rbsp(&index, &mut source, tile.item, &slice);
            let spare = prepared.output_band()?;
            std::thread::scope(|scope| -> Result<_> {
                let (work_tx, work_rx) = std::sync::mpsc::sync_channel::<(u32, DecodedFrame)>(0);
                let (free_tx, free_rx) = std::sync::mpsc::sync_channel(1);
                free_tx
                    .send(spare)
                    .map_err(|_| Error::Unsupported("band queue initialization"))?;
                let worker = std::thread::Builder::new()
                    .stack_size(512 * 1024)
                    .spawn_scoped(scope, move || -> Result<()> {
                        while let Ok((start, mut frame)) = work_rx.recv() {
                            bands.push(start, &mut frame, &mut process)?;
                            free_tx
                                .send(frame)
                                .map_err(|_| Error::Unsupported("band return queue"))?;
                        }
                        bands.finish(&mut process)
                    })
                    .map_err(|_| Error::AllocationFailed)?;
                let decoded = prepared.decode_stream(&mut rbsp, |start, frame| {
                    let mut spare = free_rx
                        .recv()
                        .map_err(|_| HevcError::DecodingError("band worker stopped"))?;
                    std::mem::swap(frame, &mut spare);
                    work_tx
                        .send((start, spare))
                        .map_err(|_| HevcError::DecodingError("band worker stopped"))
                });
                drop(work_tx);
                worker
                    .join()
                    .map_err(|_| Error::Unsupported("band worker panicked"))??;
                Ok(decoded?)
            })?
        } else {
            let mut rbsp = rbsp(&index, &mut source, tile.item, &slice);
            decode_in_sequence(&mut bands, &mut process, |emit| {
                prepared.decode_stream(&mut rbsp, emit)
            })?
        };
        statistics[0] += u64::from(stats.rows);
        statistics[1] += stats.sao_edge_components as u64;
        statistics[2] += stats.sao_band_components as u64;
        rows.finish(&mut accumulator, &mut output);
        if (i as u32 + 1).is_multiple_of(grid.columns) {
            accumulator.finish_tile_row();
        }
    }
    Ok((
        BoundedRgbImage {
            image: crate::DecodedRgbImage {
                width: layout.display_width,
                height: layout.display_height,
                pixels: output.into_vec(),
                source_bit_depth: 8,
                icc_profile: None,
            },
            original_dimensions: layout.original_dimensions,
        },
        statistics,
    ))
}

fn unescaped_bytes(len: usize) -> usize {
    len + len.div_ceil(3) * size_of::<u32>()
}

fn rbsp<'a, 'b, 'c>(
    index: &'a Index<'b>,
    source: &'a mut Source<'c>,
    item: usize,
    slice: &Slice,
) -> Rbsp<BufReader<ItemRange<'a, 'b, 'c>>> {
    Rbsp {
        input: BufReader::with_capacity(
            16384,
            ItemRange {
                index,
                source,
                item,
                position: slice.offset,
                remaining: slice.length,
            },
        ),
        zeroes: 0,
    }
}

fn decode_in_sequence(
    bands: &mut ChromaBands,
    process: &mut impl FnMut(u32, &DecodedFrame, Option<ChromaHalo<'_>>) -> Result<()>,
    decode: impl FnOnce(
        &mut dyn FnMut(u32, &mut DecodedFrame) -> std::result::Result<(), HevcError>,
    ) -> std::result::Result<Statistics, HevcError>,
) -> Result<Statistics> {
    let mut failure = None;
    let decoded = decode(&mut |start, frame| {
        bands.push(start, frame, process).map_err(|error| {
            failure = Some(error);
            HevcError::DecodingError("row sink failed")
        })
    });
    if let Some(error) = failure {
        return Err(error);
    }
    let statistics = decoded?;
    bands.finish(process)?;
    Ok(statistics)
}

struct Rows {
    layout: Layout,
    region: Region,
    y: u32,
    sums: Vec<[u64; 3]>,
    horizontal: Vec<[u32; 3]>,
    spans: Vec<Span>,
}

#[derive(Default, Clone)]
struct Span {
    start: u32,
    end: u32,
    first: u32,
    last: u32,
}

impl Rows {
    fn new(layout: Layout, region: Region) -> Result<Self> {
        let width = if layout.is_unscaled() || region.len() == 0 {
            0
        } else {
            (region.output_right - region.output_left) as usize
        };
        let mut spans: Vec<Span> = zeroed(width)?;
        for (i, span) in spans.iter_mut().enumerate() {
            let x = u64::from(region.output_left) + i as u64;
            let x0 = x * u64::from(layout.width);
            let x1 = (x + 1) * u64::from(layout.width);
            let start = (x0 / u64::from(layout.output_width)).max(u64::from(region.left));
            let end = x1
                .div_ceil(u64::from(layout.output_width))
                .min(u64::from(region.right));
            let weight = |sx: u64| {
                (x1.min((sx + 1) * u64::from(layout.output_width))
                    - x0.max(sx * u64::from(layout.output_width))) as u32
            };
            *span = Span {
                start: start as u32,
                end: end as u32,
                first: weight(start),
                last: weight(end - 1),
            };
        }
        Ok(Self {
            layout,
            region,
            y: region.output_top,
            sums: zeroed(width)?,
            horizontal: zeroed(width)?,
            spans,
        })
    }

    fn add(
        &mut self,
        sy: u32,
        tx: u32,
        pixels: &[u8],
        accumulator: &mut Accumulator,
        output: &mut [u8],
    ) {
        let l = self.layout;
        if self.region.len() == 0 {
            return;
        }
        if l.is_unscaled() {
            let start = (self.region.left + l.left - tx) as usize * 3;
            let end = (self.region.right + l.left - tx) as usize * 3;
            l.write_row(self.region.left, sy, &pixels[start..end], output);
            return;
        }
        for (sum, span) in self.horizontal.iter_mut().zip(&self.spans) {
            let start = (span.start + l.left - tx) as usize * 3;
            let end = (span.end + l.left - tx) as usize * 3;
            let input = &pixels[start..end];
            for c in 0..3 {
                sum[c] = u32::from(input[c]) * span.first;
            }
            if input.len() > 3 {
                for pixel in input[3..input.len() - 3].chunks_exact(3) {
                    for c in 0..3 {
                        sum[c] += u32::from(pixel[c]) * l.output_width;
                    }
                }
                for c in 0..3 {
                    sum[c] += u32::from(input[input.len() - 3 + c]) * span.last;
                }
            }
        }
        let oy_start = u64::from(sy) * u64::from(l.output_height) / u64::from(l.height);
        let oy_end = (u64::from(sy + 1) * u64::from(l.output_height)).div_ceil(u64::from(l.height));
        for oy in oy_start as u32..oy_end as u32 {
            if oy != self.y {
                accumulator.merge_row(self.region, self.y, &self.sums, output);
                self.sums.fill([0; 3]);
                self.y = oy;
            }
            let wy = (u64::from(sy + 1) * u64::from(l.output_height))
                .min(u64::from(oy + 1) * u64::from(l.height))
                - (u64::from(sy) * u64::from(l.output_height))
                    .max(u64::from(oy) * u64::from(l.height));
            for (sum, horizontal) in self.sums.iter_mut().zip(&self.horizontal) {
                for c in 0..3 {
                    sum[c] += u64::from(horizontal[c]) * wy;
                }
            }
        }
    }

    fn finish(self, accumulator: &mut Accumulator, output: &mut [u8]) {
        if self.region.len() != 0 && !self.layout.is_unscaled() {
            accumulator.merge_row(self.region, self.y, &self.sums, output);
        }
    }
}

#[derive(Default)]
struct Conversion {
    rgb: Vec<u8>,
    converted: Vec<u8>,
}

#[derive(Clone, Copy)]
struct ChromaHalo<'a> {
    before: [&'a [u16]; 2],
    after: [&'a [u16]; 2],
}

struct ConversionRegion {
    y: u32,
    height: u32,
}

struct BandSamples<'a> {
    frame: &'a DecodedFrame,
    start: u32,
    crop: [u32; 2],
    halo: ChromaHalo<'a>,
}

impl Samples for BandSamples<'_> {
    fn luma(&self, x: u32, y: u32, out: &mut [u16]) {
        let start = (y + self.crop[1] - self.start) as usize * self.frame.y_stride()
            + (x + self.crop[0]) as usize;
        out.copy_from_slice(&self.frame.y_plane[start..start + out.len()]);
    }

    fn chroma(&self, plane: usize, x: u32, y: u32, out: &mut [u16]) {
        let y = y + self.crop[1] / 2;
        let first = self.start / 2;
        let stride = self.frame.c_stride();
        let row = if y < first {
            self.halo.before[plane]
        } else if y >= (self.start + self.frame.height) / 2 {
            self.halo.after[plane]
        } else {
            let samples = if plane == 0 {
                &self.frame.cb_plane
            } else {
                &self.frame.cr_plane
            };
            &samples[(y - first) as usize * stride..][..stride]
        };
        let x = (x + self.crop[0] / 2) as usize;
        out.copy_from_slice(&row[x..x + out.len()]);
    }
}

struct ChromaBands {
    pending: Option<DecodedFrame>,
    start: Option<u32>,
    before: [Vec<u16>; 2],
}

impl ChromaBands {
    fn new(pending: Option<DecodedFrame>) -> Result<Self> {
        let width = pending.as_ref().map_or(0, DecodedFrame::c_stride);
        Ok(Self {
            pending,
            start: None,
            before: [zeroed(width)?, zeroed(width)?],
        })
    }

    fn push(
        &mut self,
        start: u32,
        frame: &mut DecodedFrame,
        emit: &mut impl FnMut(u32, &DecodedFrame, Option<ChromaHalo<'_>>) -> Result<()>,
    ) -> Result<()> {
        let Some(pending) = &mut self.pending else {
            return emit(start, frame, None);
        };
        let width = frame.c_stride();
        if let Some(previous_start) = self.start {
            emit(
                previous_start,
                pending,
                Some(ChromaHalo {
                    before: [&self.before[0], &self.before[1]],
                    after: [&frame.cb_plane[..width], &frame.cr_plane[..width]],
                }),
            )?;
            let last = (pending.height as usize / 2 - 1) * width;
            self.before[0].copy_from_slice(&pending.cb_plane[last..last + width]);
            self.before[1].copy_from_slice(&pending.cr_plane[last..last + width]);
        } else {
            self.before[0].copy_from_slice(&frame.cb_plane[..width]);
            self.before[1].copy_from_slice(&frame.cr_plane[..width]);
        }
        std::mem::swap(pending, frame);
        self.start = Some(start);
        Ok(())
    }

    fn finish(
        &self,
        emit: &mut impl FnMut(u32, &DecodedFrame, Option<ChromaHalo<'_>>) -> Result<()>,
    ) -> Result<()> {
        if let (Some(pending), Some(start)) = (&self.pending, self.start) {
            let width = pending.c_stride();
            let last = (pending.height as usize / 2 - 1) * width;
            emit(
                start,
                pending,
                Some(ChromaHalo {
                    before: [&self.before[0], &self.before[1]],
                    after: [
                        &pending.cb_plane[last..last + width],
                        &pending.cr_plane[last..last + width],
                    ],
                }),
            )?;
        }
        Ok(())
    }
}

impl Conversion {
    fn convert_yuv444(
        &mut self,
        yuv444: &Yuv444,
        samples: &BandSamples<'_>,
        area: Rectangle,
        transform: &color::ColorTransform,
    ) -> Result<&[u8]> {
        let len = area.width as usize * area.height as usize * 3;
        self.rgb
            .try_reserve_exact(len.saturating_sub(self.rgb.len()))
            .map_err(|_| Error::AllocationFailed)?;
        self.rgb.resize(len, 0);
        yuv444.convert(samples, area, None, &mut self.rgb)?;
        self.finish(transform)
    }

    fn convert(
        &mut self,
        frame: &DecodedFrame,
        geometry: Geometry,
        region: ConversionRegion,
        color: &super::grid::Color<'_>,
        transform: &color::ColorTransform,
    ) -> Result<&[u8]> {
        let ConversionRegion { y, height } = region;
        let colr = crate::isobmff::PrimaryItemColorProperties {
            nclx: color.nclx.clone(),
            icc: None,
        };
        let range =
            crate::ycbcr_range_override_from_primary_colr(&colr).unwrap_or(if frame.full_range {
                crate::YCbCrRange::Full
            } else {
                crate::YCbCrRange::Limited
            });
        let matrix = crate::ycbcr_matrix_override_from_primary_colr(&colr).unwrap_or(
            crate::YCbCrMatrixCoefficients {
                matrix_coefficients: u16::from(frame.matrix_coeffs),
                colour_primaries: u16::from(frame.colour_primaries),
            },
        );
        let matrix = crate::ycbcr_transform_from_matrix(matrix)
            .map_err(|_| Error::Unsupported("row YCbCr matrix"))?;
        let converter = crate::PreparedYcbcrToRgb::new(8, range, matrix, true);
        let width = geometry.width as usize;
        let height = height as usize;
        let x = geometry.crop[0] as usize;
        let y = y as usize;
        let len = width * height * 3;
        self.rgb
            .try_reserve_exact(len.saturating_sub(self.rgb.len()))
            .map_err(|_| Error::AllocationFailed)?;
        self.rgb.resize(len, 0);
        if let crate::PreparedYcbcrTransform::MatrixFull { coeffs, .. } = converter.transform {
            crate::heic_decoder::hevc::color_convert::convert_420_8bit_region_to_interleaved(
                &frame.y_plane,
                &frame.cb_plane,
                &frame.cr_plane,
                frame.y_stride(),
                frame.c_stride(),
                x,
                y,
                width,
                height,
                coeffs.r_cr_fp8,
                coeffs.g_cb_fp8,
                coeffs.g_cr_fp8,
                coeffs.b_cb_fp8,
                3,
                &mut self.rgb,
            );
        } else if let Some(params) = crate::prepared_float_matrix_params(converter.transform) {
            crate::heic_decoder::hevc::color_convert::convert_float_matrix_8bit_region_to_interleaved(
                &frame.y_plane, &frame.cb_plane, &frame.cr_plane,
                frame.y_stride(), frame.c_stride(), 2, 2, x, y, width, height,
                params, 3, &mut self.rgb,
            );
        } else {
            for row in 0..height {
                for column in 0..width {
                    let yi = (y + row) * frame.y_stride() + x + column;
                    let ci = (y + row) / 2 * frame.c_stride() + (x + column) / 2;
                    let (r, g, b) = converter.convert(
                        i32::from(frame.y_plane[yi]),
                        i32::from(frame.cb_plane[ci]),
                        i32::from(frame.cr_plane[ci]),
                    );
                    let out = (row * width + column) * 3;
                    self.rgb[out..out + 3].copy_from_slice(&[r as u8, g as u8, b as u8]);
                }
            }
        }
        self.finish(transform)
    }

    fn finish(&mut self, transform: &color::ColorTransform) -> Result<&[u8]> {
        if transform.is_identity() {
            return Ok(&self.rgb);
        }
        let len = self.rgb.len();
        self.converted
            .try_reserve_exact(len.saturating_sub(self.converted.len()))
            .map_err(|_| Error::AllocationFailed)?;
        self.converted.resize(len, 0);
        transform.apply(&self.rgb, &mut self.converted)?;
        Ok(&self.converted)
    }
}
