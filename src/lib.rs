extern crate alloc;

use brotli::Decompressor as BrotliDecompressor;
use flate2::read::{DeflateDecoder, ZlibDecoder};
use heic_decoder::DecodedFrame as HeicFrame;
use moxcms::{
    CicpColorPrimaries, CicpProfile, ColorProfile, LocalizableString, MatrixCoefficients,
    ProfileText, TransferCharacteristics, Xyzd,
};
#[cfg(all(feature = "avif", feature = "image-integration"))]
use rav1d::dav1d_parse_sequence_header;
#[cfg(feature = "avif")]
use rav1d::include::dav1d::data::Dav1dData;
#[cfg(feature = "avif")]
use rav1d::include::dav1d::dav1d::{Dav1dContext, Dav1dSettings};
#[cfg(all(feature = "avif", feature = "image-integration"))]
use rav1d::include::dav1d::headers::Dav1dSequenceHeader;
#[cfg(feature = "avif")]
use rav1d::include::dav1d::headers::{
    DAV1D_PIXEL_LAYOUT_I400, DAV1D_PIXEL_LAYOUT_I420, DAV1D_PIXEL_LAYOUT_I422,
    DAV1D_PIXEL_LAYOUT_I444,
};
#[cfg(feature = "avif")]
use rav1d::include::dav1d::picture::Dav1dPicture;
#[cfg(feature = "avif")]
use rav1d::{
    Dav1dResult, Rav1dError, dav1d_close, dav1d_data_create, dav1d_data_unref,
    dav1d_default_settings, dav1d_get_picture, dav1d_open, dav1d_picture_unref, dav1d_send_data,
};
use scuffle_h265::NALUnitType;
use source::{
    FileSource, RandomAccessSource, SourceReadError, TempFileSpoolOptions, TempFileSpoolSource,
};
use std::borrow::Cow;
use std::error::Error;
#[cfg(feature = "avif")]
use std::ffi::c_void;
use std::fmt::{Display, Formatter};
use std::fs::File;
use std::io::{BufRead, BufWriter, Read};
#[cfg(feature = "avif")]
use std::mem::MaybeUninit;
#[cfg(feature = "parallel-grid")]
use std::mem::size_of;
use std::path::{Path, PathBuf};
#[cfg(feature = "avif")]
use std::ptr::{self, NonNull};

#[cfg(feature = "avif")]
mod av1_geometry;
mod bounded;
mod chroma_upsampling;
mod geometry;
#[cfg(test)]
mod geometry_tests;
#[cfg(test)]
mod uncompressed_layout_tests;
mod yuv_transforms;
#[cfg(feature = "incremental-experiment")]
pub use bounded::incremental::decode as decode_incremental_experiment;
pub use bounded::incremental::decode_tiny as decode_bounded_tiny;
#[path = "heic-decoder/mod.rs"]
mod heic_decoder;
pub use bounded::{
    BoundedDecodeError, BoundedDecodeOptions, BoundedInput, BoundedRgbImage, decode_bounded, rows,
};
#[cfg(feature = "image-integration")]
pub mod image_integration;
pub mod isobmff;
pub mod source;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecodeErrorCategory {
    Io,
    Parse,
    MalformedInput,
    UnsupportedFeature,
    ResourceLimit,
    DecoderBackend,
    OutputEncoding,
}

impl DecodeErrorCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            DecodeErrorCategory::Io => "io",
            DecodeErrorCategory::Parse => "parse",
            DecodeErrorCategory::MalformedInput => "malformed-input",
            DecodeErrorCategory::UnsupportedFeature => "unsupported-feature",
            DecodeErrorCategory::ResourceLimit => "resource-limit",
            DecodeErrorCategory::DecoderBackend => "decoder-backend",
            DecodeErrorCategory::OutputEncoding => "output-encoding",
        }
    }
}

impl Display for DecodeErrorCategory {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DecodeGuardrailError {
    InputTooLarge {
        actual_bytes: u64,
        max_input_bytes: u64,
    },
    PixelCountExceeded {
        width: u32,
        height: u32,
        actual_pixels: u64,
        max_pixels: u64,
    },
    DecodedByteCountExceeded {
        stage: &'static str,
        actual_bytes: u64,
        max_decoded_bytes: u64,
    },
    TempSpoolLimitExceeded {
        attempted_bytes: u64,
        max_temp_spool_bytes: u64,
    },
    TempSpoolDirectoryCreateFailed {
        directory: PathBuf,
        io_error_kind: std::io::ErrorKind,
    },
    TempSpoolDirectoryOpenFailed {
        directory: PathBuf,
        io_error_kind: std::io::ErrorKind,
    },
}

impl DecodeGuardrailError {
    fn category(&self) -> DecodeErrorCategory {
        DecodeErrorCategory::ResourceLimit
    }
}

impl Display for DecodeGuardrailError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeGuardrailError::InputTooLarge {
                actual_bytes,
                max_input_bytes,
            } => write!(
                f,
                "input exceeds configured max_input_bytes: got {actual_bytes} bytes, max is {max_input_bytes}"
            ),
            DecodeGuardrailError::PixelCountExceeded {
                width,
                height,
                actual_pixels,
                max_pixels,
            } => write!(
                f,
                "decoded image exceeds configured max_pixels: got {actual_pixels} pixels ({width}x{height}), max is {max_pixels}"
            ),
            DecodeGuardrailError::DecodedByteCountExceeded {
                stage,
                actual_bytes,
                max_decoded_bytes,
            } => write!(
                f,
                "{stage} estimated decoded storage exceeds limit: got {actual_bytes} bytes, max is {max_decoded_bytes}"
            ),
            DecodeGuardrailError::TempSpoolLimitExceeded {
                attempted_bytes,
                max_temp_spool_bytes,
            } => write!(
                f,
                "non-seek input exceeds configured max_temp_spool_bytes while spooling: attempted {attempted_bytes} bytes, max is {max_temp_spool_bytes}"
            ),
            DecodeGuardrailError::TempSpoolDirectoryCreateFailed {
                directory,
                io_error_kind,
            } => write!(
                f,
                "failed to create configured temp_spool_directory {} while spooling non-seek input: {io_error_kind}",
                directory.display()
            ),
            DecodeGuardrailError::TempSpoolDirectoryOpenFailed {
                directory,
                io_error_kind,
            } => write!(
                f,
                "failed to open temp spool file in configured temp_spool_directory {} while spooling non-seek input: {io_error_kind}",
                directory.display()
            ),
        }
    }
}

#[derive(Debug)]
pub enum DecodeError {
    Io(std::io::Error),
    Guardrail(DecodeGuardrailError),
    AvifDecode(DecodeAvifError),
    HeicDecode(DecodeHeicError),
    UncompressedDecode(DecodeUncompressedError),
    PngEncoding(png::EncodingError),
    TransformGuard(TransformGuardError),
    OutputBufferOverflow {
        buffer_name: &'static str,
        element_count: usize,
        element_size_bytes: usize,
    },
    Unsupported(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TransformGuardError {
    RgbaSampleCountMismatch {
        stage: &'static str,
        actual: usize,
        expected: usize,
        width: u32,
        height: u32,
    },
    PixelCountOverflow {
        width: u32,
        height: u32,
    },
    SampleCountOverflow {
        width: u32,
        height: u32,
    },
    SampleCountExceedsAddressSpace {
        width: u32,
        height: u32,
    },
    UnsupportedRotation {
        rotation_ccw_degrees: u16,
    },
    DimensionTooLargeForPlatform {
        stage: &'static str,
        dimension: &'static str,
        value: u64,
    },
    PixelIndexOverflow {
        stage: &'static str,
        x: usize,
        y: usize,
        width: u32,
        height: u32,
    },
    EmptyImageGeometry {
        width: u32,
        height: u32,
    },
    InvalidCleanApertureBounds {
        width: u32,
        height: u32,
        left: i128,
        right: i128,
        top: i128,
        bottom: i128,
    },
    CleanApertureCropDimensionOutOfRange {
        dimension: &'static str,
        value: i128,
    },
    CleanApertureBoundOutOfRange {
        bound: &'static str,
        value: i128,
    },
    CleanApertureRowOffsetOverflow {
        stage: &'static str,
        y: usize,
        width: u32,
        height: u32,
    },
    AllocationFailed {
        stage: &'static str,
        samples: usize,
    },
}

impl TransformGuardError {
    fn category(&self) -> DecodeErrorCategory {
        match self {
            TransformGuardError::UnsupportedRotation { .. } => {
                DecodeErrorCategory::UnsupportedFeature
            }
            TransformGuardError::AllocationFailed { .. } => DecodeErrorCategory::ResourceLimit,
            _ => DecodeErrorCategory::MalformedInput,
        }
    }
}

impl Display for TransformGuardError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            TransformGuardError::AllocationFailed { stage, samples } => {
                write!(f, "{stage} allocation of {samples} samples failed")
            }
            TransformGuardError::RgbaSampleCountMismatch {
                stage,
                actual,
                expected,
                width,
                height,
            } => write!(
                f,
                "RGBA sample count mismatch for {stage}: got {actual}, expected {expected} for {width}x{height}"
            ),
            TransformGuardError::PixelCountOverflow { width, height } => write!(
                f,
                "RGBA pixel count overflow for dimensions {width}x{height}"
            ),
            TransformGuardError::SampleCountOverflow { width, height } => write!(
                f,
                "RGBA sample count overflow for dimensions {width}x{height}"
            ),
            TransformGuardError::SampleCountExceedsAddressSpace { width, height } => write!(
                f,
                "RGBA sample count does not fit in memory on this platform for dimensions {width}x{height}"
            ),
            TransformGuardError::UnsupportedRotation {
                rotation_ccw_degrees,
            } => write!(
                f,
                "unsupported irot rotation angle {rotation_ccw_degrees} degrees"
            ),
            TransformGuardError::DimensionTooLargeForPlatform {
                stage,
                dimension,
                value,
            } => write!(
                f,
                "{stage} {dimension} does not fit in usize ({value}) while applying transform"
            ),
            TransformGuardError::PixelIndexOverflow {
                stage,
                x,
                y,
                width,
                height,
            } => write!(
                f,
                "{stage} pixel index overflow at ({x}, {y}) for {width}x{height} image"
            ),
            TransformGuardError::EmptyImageGeometry { width, height } => write!(
                f,
                "cannot apply clean aperture to empty image geometry {width}x{height}"
            ),
            TransformGuardError::InvalidCleanApertureBounds {
                width,
                height,
                left,
                right,
                top,
                bottom,
            } => write!(
                f,
                "invalid clean aperture crop bounds after clamping for {width}x{height} image: left={left}, right={right}, top={top}, bottom={bottom}"
            ),
            TransformGuardError::CleanApertureCropDimensionOutOfRange { dimension, value } => {
                write!(
                    f,
                    "clean aperture crop {dimension} does not fit in u32 ({value})"
                )
            }
            TransformGuardError::CleanApertureBoundOutOfRange { bound, value } => write!(
                f,
                "clean aperture {bound} bound does not fit in usize ({value})"
            ),
            TransformGuardError::CleanApertureRowOffsetOverflow {
                stage,
                y,
                width,
                height,
            } => write!(
                f,
                "clean aperture {stage} overflow at y={y} for {width}x{height} image"
            ),
        }
    }
}

impl DecodeError {
    pub fn category(&self) -> DecodeErrorCategory {
        match self {
            DecodeError::Io(_) => DecodeErrorCategory::Io,
            DecodeError::Guardrail(err) => err.category(),
            DecodeError::AvifDecode(err) => err.category(),
            DecodeError::HeicDecode(err) => err.category(),
            DecodeError::UncompressedDecode(err) => err.category(),
            DecodeError::PngEncoding(_) => DecodeErrorCategory::OutputEncoding,
            DecodeError::TransformGuard(err) => err.category(),
            DecodeError::OutputBufferOverflow { .. } => DecodeErrorCategory::OutputEncoding,
            DecodeError::Unsupported(_) => DecodeErrorCategory::UnsupportedFeature,
        }
    }
}

impl Display for DecodeError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::Io(err) => write!(f, "I/O error: {err}"),
            DecodeError::Guardrail(err) => write!(f, "{err}"),
            DecodeError::AvifDecode(err) => write!(f, "{err}"),
            DecodeError::HeicDecode(err) => write!(f, "{err}"),
            DecodeError::UncompressedDecode(err) => write!(f, "{err}"),
            DecodeError::PngEncoding(err) => write!(f, "PNG encode error: {err}"),
            DecodeError::TransformGuard(err) => write!(f, "{err}"),
            DecodeError::OutputBufferOverflow {
                buffer_name,
                element_count,
                element_size_bytes,
            } => write!(
                f,
                "output buffer size overflow for {buffer_name}: {element_count} elements x {element_size_bytes} bytes"
            ),
            DecodeError::Unsupported(msg) => write!(f, "{msg}"),
        }
    }
}

impl Error for DecodeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            DecodeError::Io(err) => Some(err),
            DecodeError::Guardrail(_) => None,
            DecodeError::AvifDecode(err) => Some(err),
            DecodeError::HeicDecode(err) => Some(err),
            DecodeError::UncompressedDecode(err) => Some(err),
            DecodeError::PngEncoding(err) => Some(err),
            DecodeError::TransformGuard(_) => None,
            DecodeError::OutputBufferOverflow { .. } => None,
            DecodeError::Unsupported(_) => None,
        }
    }
}

impl From<std::io::Error> for DecodeError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<DecodeGuardrailError> for DecodeError {
    fn from(value: DecodeGuardrailError) -> Self {
        Self::Guardrail(value)
    }
}

impl From<DecodeAvifError> for DecodeError {
    fn from(value: DecodeAvifError) -> Self {
        match value {
            DecodeAvifError::Guardrail(error) => Self::Guardrail(error),
            error => Self::AvifDecode(error),
        }
    }
}

impl From<DecodeHeicError> for DecodeError {
    fn from(value: DecodeHeicError) -> Self {
        match value {
            DecodeHeicError::Guardrail(error) => Self::Guardrail(error),
            error => Self::HeicDecode(error),
        }
    }
}

impl From<DecodeUncompressedError> for DecodeError {
    fn from(value: DecodeUncompressedError) -> Self {
        Self::UncompressedDecode(value)
    }
}

impl From<png::EncodingError> for DecodeError {
    fn from(value: png::EncodingError) -> Self {
        Self::PngEncoding(value)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AvifPixelLayout {
    Yuv400,
    Yuv420,
    Yuv422,
    Yuv444,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum YCbCrRange {
    Full,
    Limited,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct YCbCrMatrixCoefficients {
    pub matrix_coefficients: u16,
    pub colour_primaries: u16,
}

impl Default for YCbCrMatrixCoefficients {
    fn default() -> Self {
        Self {
            matrix_coefficients: 2,
            colour_primaries: 2,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AvifPlaneSamples {
    U8(Vec<u8>),
    U16(Vec<u16>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AvifPlane {
    pub width: u32,
    pub height: u32,
    pub samples: AvifPlaneSamples,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AvifAuxiliaryAlphaPlane {
    pub width: u32,
    pub height: u32,
    pub bit_depth: u8,
    pub samples: AvifPlaneSamples,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecodedAvifImage {
    pub width: u32,
    pub height: u32,
    pub bit_depth: u8,
    pub layout: AvifPixelLayout,
    pub ycbcr_range: YCbCrRange,
    pub ycbcr_matrix: YCbCrMatrixCoefficients,
    pub y_plane: AvifPlane,
    pub u_plane: Option<AvifPlane>,
    pub v_plane: Option<AvifPlane>,
    pub alpha_plane: Option<AvifAuxiliaryAlphaPlane>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HeicPixelLayout {
    Yuv400,
    Yuv420,
    Yuv422,
    Yuv444,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HeicPlane {
    pub width: u32,
    pub height: u32,
    pub samples: Vec<u16>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecodedHeicImage {
    pub width: u32,
    pub height: u32,
    pub bit_depth_luma: u8,
    pub bit_depth_chroma: u8,
    pub layout: HeicPixelLayout,
    pub ycbcr_range: YCbCrRange,
    pub ycbcr_matrix: YCbCrMatrixCoefficients,
    pub y_plane: HeicPlane,
    pub u_plane: Option<HeicPlane>,
    pub v_plane: Option<HeicPlane>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecodedUncompressedImage {
    pub width: u32,
    pub height: u32,
    pub bit_depth: u8,
    pub rgba: Vec<u16>,
    pub icc_profile: Option<Vec<u8>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DecodedRgbaPixels {
    U8(Vec<u8>),
    U16(Vec<u16>),
}

impl DecodedRgbaPixels {
    pub fn storage_bit_depth(&self) -> u8 {
        match self {
            DecodedRgbaPixels::U8(_) => 8,
            DecodedRgbaPixels::U16(_) => 16,
        }
    }

    pub fn as_rgba8(&self) -> Option<&[u8]> {
        match self {
            DecodedRgbaPixels::U8(pixels) => Some(pixels.as_slice()),
            DecodedRgbaPixels::U16(_) => None,
        }
    }

    pub fn as_rgba16(&self) -> Option<&[u16]> {
        match self {
            DecodedRgbaPixels::U8(_) => None,
            DecodedRgbaPixels::U16(pixels) => Some(pixels.as_slice()),
        }
    }

    pub fn into_rgba8(self) -> Option<Vec<u8>> {
        match self {
            DecodedRgbaPixels::U8(pixels) => Some(pixels),
            DecodedRgbaPixels::U16(_) => None,
        }
    }

    pub fn into_rgba16(self) -> Option<Vec<u16>> {
        match self {
            DecodedRgbaPixels::U8(_) => None,
            DecodedRgbaPixels::U16(pixels) => Some(pixels),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecodedRgbaImage {
    pub width: u32,
    pub height: u32,
    pub source_bit_depth: u8,
    pub pixels: DecodedRgbaPixels,
    pub icc_profile: Option<Vec<u8>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecodedRgbImage {
    pub width: u32,
    pub height: u32,
    pub source_bit_depth: u8,
    pub pixels: Vec<u8>,
    pub icc_profile: Option<Vec<u8>>,
}

#[cfg(feature = "image-integration")]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DecodedRgbaLayout {
    pub width: u32,
    pub height: u32,
    pub source_bit_depth: u8,
    pub storage_bit_depth: u8,
    pub icc_profile: Option<Vec<u8>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExifOrientationHint {
    pub exif_orientation: Option<u8>,
    pub primary_item_has_orientation_transform: bool,
}

impl ExifOrientationHint {
    pub fn should_apply_exif_orientation(self) -> bool {
        matches!(self.exif_orientation, Some(2..=8)) && !self.primary_item_has_orientation_transform
    }

    pub fn orientation_to_apply(self) -> Option<u8> {
        if self.should_apply_exif_orientation() {
            return self.exif_orientation;
        }
        None
    }
}

impl DecodedRgbaImage {
    pub fn storage_bit_depth(&self) -> u8 {
        self.pixels.storage_bit_depth()
    }

    pub fn as_rgba8(&self) -> Option<&[u8]> {
        self.pixels.as_rgba8()
    }

    pub fn as_rgba16(&self) -> Option<&[u16]> {
        self.pixels.as_rgba16()
    }

    pub fn into_rgba8(self) -> Option<Vec<u8>> {
        self.pixels.into_rgba8()
    }

    pub fn into_rgba16(self) -> Option<Vec<u16>> {
        self.pixels.into_rgba16()
    }

    pub fn apply_exif_orientation(self, exif_orientation: u8) -> Result<Self, DecodeError> {
        let Some(transforms) =
            exif_orientation_to_primary_item_transforms(u16::from(exif_orientation))
        else {
            return Ok(self);
        };

        if transforms.is_empty() {
            return Ok(self);
        }

        let DecodedRgbaImage {
            width,
            height,
            source_bit_depth,
            pixels,
            icc_profile,
        } = self;

        match pixels {
            DecodedRgbaPixels::U8(samples) => {
                let (next_width, next_height, next_pixels) =
                    apply_primary_item_transforms_rgba(width, height, samples, &transforms)?;
                Ok(Self {
                    width: next_width,
                    height: next_height,
                    source_bit_depth,
                    pixels: DecodedRgbaPixels::U8(next_pixels),
                    icc_profile,
                })
            }
            DecodedRgbaPixels::U16(samples) => {
                let (next_width, next_height, next_pixels) =
                    apply_primary_item_transforms_rgba(width, height, samples, &transforms)?;
                Ok(Self {
                    width: next_width,
                    height: next_height,
                    source_bit_depth,
                    pixels: DecodedRgbaPixels::U16(next_pixels),
                    icc_profile,
                })
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecodedHeicImageMetadata {
    pub width: u32,
    pub height: u32,
    pub bit_depth_luma: u8,
    pub bit_depth_chroma: u8,
    pub layout: HeicPixelLayout,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HevcNalClass {
    Vcl,
    ParameterSet,
    AccessUnitDelimiter,
    SupplementalEnhancementInfo,
    Other,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct LengthPrefixedHevcNalUnit<'a> {
    offset: usize,
    bytes: &'a [u8],
}

impl<'a> LengthPrefixedHevcNalUnit<'a> {
    fn nal_unit_type_value(self) -> Option<u8> {
        if self.bytes.len() < 2 {
            return None;
        }

        Some((self.bytes[0] >> 1) & 0x3f)
    }

    fn nal_unit_type(self) -> Option<NALUnitType> {
        self.nal_unit_type_value().map(NALUnitType::from)
    }

    fn class(self) -> HevcNalClass {
        match self.nal_unit_type_value() {
            Some(0..=31) => HevcNalClass::Vcl,
            Some(32..=34) => HevcNalClass::ParameterSet,
            Some(35) => HevcNalClass::AccessUnitDelimiter,
            Some(39 | 40) => HevcNalClass::SupplementalEnhancementInfo,
            Some(_) => HevcNalClass::Other,
            None => HevcNalClass::Unknown,
        }
    }
}

#[derive(Debug)]
pub enum DecodeAvifError {
    Guardrail(DecodeGuardrailError),
    ParsePrimaryProperties(isobmff::ParsePrimaryAvifPropertiesError),
    ParsePrimaryTransforms(isobmff::ParsePrimaryItemTransformPropertiesError),
    ExtractPrimaryPayload(isobmff::ExtractAvifItemDataError),
    DecoderAllocationFailed {
        length: usize,
    },
    DecoderApi {
        stage: &'static str,
        code: i32,
    },
    DecoderNoFrameOutput,
    InvalidImageGeometry {
        width: i32,
        height: i32,
    },
    UnsupportedBitDepth {
        bit_depth: i32,
    },
    UnsupportedPixelLayout {
        layout: u32,
    },
    MissingPlane {
        plane: &'static str,
        layout: AvifPixelLayout,
    },
    PlaneStrideOverflow {
        plane: &'static str,
        stride: isize,
    },
    PlaneStrideTooSmall {
        plane: &'static str,
        stride: isize,
        required: usize,
    },
    PlaneSizeOverflow {
        plane: &'static str,
        width: u32,
        height: u32,
    },
    DecodedGeometryMismatch {
        expected_width: u32,
        expected_height: u32,
        actual_width: u32,
        actual_height: u32,
    },
    PlaneSampleTypeMismatch {
        plane: &'static str,
        expected: &'static str,
        actual: &'static str,
    },
    PlaneDimensionsMismatch {
        plane: &'static str,
        expected_width: u32,
        expected_height: u32,
        actual_width: u32,
        actual_height: u32,
    },
    PlaneSampleCountMismatch {
        plane: &'static str,
        expected: usize,
        actual: usize,
    },
    UnsupportedMatrixCoefficients {
        matrix_coefficients: u16,
    },
    MissingSequenceHeader,
    DecoderUnavailable,
}

impl DecodeAvifError {
    pub fn category(&self) -> DecodeErrorCategory {
        match self {
            DecodeAvifError::Guardrail(error) => error.category(),
            DecodeAvifError::ParsePrimaryProperties(_)
            | DecodeAvifError::ParsePrimaryTransforms(_)
            | DecodeAvifError::ExtractPrimaryPayload(_) => DecodeErrorCategory::Parse,
            DecodeAvifError::DecoderAllocationFailed { .. }
            | DecodeAvifError::DecoderApi { .. }
            | DecodeAvifError::DecoderNoFrameOutput => DecodeErrorCategory::DecoderBackend,
            DecodeAvifError::UnsupportedBitDepth { .. }
            | DecodeAvifError::UnsupportedPixelLayout { .. }
            | DecodeAvifError::UnsupportedMatrixCoefficients { .. }
            | DecodeAvifError::DecoderUnavailable => DecodeErrorCategory::UnsupportedFeature,
            DecodeAvifError::InvalidImageGeometry { .. }
            | DecodeAvifError::MissingPlane { .. }
            | DecodeAvifError::PlaneStrideOverflow { .. }
            | DecodeAvifError::PlaneStrideTooSmall { .. }
            | DecodeAvifError::PlaneSizeOverflow { .. }
            | DecodeAvifError::DecodedGeometryMismatch { .. }
            | DecodeAvifError::PlaneSampleTypeMismatch { .. }
            | DecodeAvifError::PlaneDimensionsMismatch { .. }
            | DecodeAvifError::PlaneSampleCountMismatch { .. }
            | DecodeAvifError::MissingSequenceHeader => DecodeErrorCategory::MalformedInput,
        }
    }
}

impl Display for DecodeAvifError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeAvifError::Guardrail(error) => write!(f, "{error}"),
            DecodeAvifError::ParsePrimaryProperties(err) => write!(f, "{err}"),
            DecodeAvifError::ParsePrimaryTransforms(err) => write!(f, "{err}"),
            DecodeAvifError::ExtractPrimaryPayload(err) => write!(f, "{err}"),
            DecodeAvifError::DecoderAllocationFailed { length } => write!(
                f,
                "rav1d failed to allocate input buffer for {length} bytes"
            ),
            DecodeAvifError::DecoderApi { stage, code } => {
                write!(f, "rav1d API call {stage} failed with code {code}")
            }
            DecodeAvifError::DecoderNoFrameOutput => {
                write!(f, "rav1d did not produce a decoded frame")
            }
            DecodeAvifError::InvalidImageGeometry { width, height } => write!(
                f,
                "decoded AV1 frame has invalid geometry ({width}x{height})"
            ),
            DecodeAvifError::UnsupportedBitDepth { bit_depth } => {
                write!(f, "decoded AV1 frame has unsupported bit depth {bit_depth}")
            }
            DecodeAvifError::MissingSequenceHeader => {
                write!(
                    f,
                    "AV1 sequence header not found in av1C configOBUs or primary item payload"
                )
            }
            DecodeAvifError::UnsupportedPixelLayout { layout } => {
                write!(
                    f,
                    "decoded AV1 frame has unsupported pixel layout value {layout}"
                )
            }
            DecodeAvifError::MissingPlane { plane, layout } => write!(
                f,
                "decoded AV1 frame is missing {plane} plane for {layout:?} layout"
            ),
            DecodeAvifError::PlaneStrideOverflow { plane, stride } => write!(
                f,
                "decoded AV1 {plane} plane stride {stride} overflows row addressing"
            ),
            DecodeAvifError::PlaneStrideTooSmall {
                plane,
                stride,
                required,
            } => write!(
                f,
                "decoded AV1 {plane} plane stride {stride} is smaller than required row bytes {required}"
            ),
            DecodeAvifError::PlaneSizeOverflow {
                plane,
                width,
                height,
            } => write!(
                f,
                "decoded AV1 {plane} plane dimensions ({width}x{height}) are too large"
            ),
            DecodeAvifError::DecodedGeometryMismatch {
                expected_width,
                expected_height,
                actual_width,
                actual_height,
            } => write!(
                f,
                "decoded AV1 frame geometry mismatch: expected {expected_width}x{expected_height}, got {actual_width}x{actual_height}"
            ),
            DecodeAvifError::PlaneSampleTypeMismatch {
                plane,
                expected,
                actual,
            } => write!(
                f,
                "decoded AV1 {plane} plane has sample type {actual}, expected {expected}"
            ),
            DecodeAvifError::PlaneDimensionsMismatch {
                plane,
                expected_width,
                expected_height,
                actual_width,
                actual_height,
            } => write!(
                f,
                "decoded AV1 {plane} plane has dimensions {actual_width}x{actual_height}, expected {expected_width}x{expected_height}"
            ),
            DecodeAvifError::PlaneSampleCountMismatch {
                plane,
                expected,
                actual,
            } => write!(
                f,
                "decoded AV1 {plane} plane has {actual} samples, expected {expected}"
            ),
            DecodeAvifError::UnsupportedMatrixCoefficients {
                matrix_coefficients,
            } => write!(
                f,
                "AVIF nclx matrix_coefficients {matrix_coefficients} is not supported for YCbCr->RGB conversion"
            ),
            DecodeAvifError::DecoderUnavailable => {
                write!(f, "AVIF decoding requires the avif feature")
            }
        }
    }
}

impl Error for DecodeAvifError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            DecodeAvifError::ParsePrimaryProperties(err) => Some(err),
            DecodeAvifError::ParsePrimaryTransforms(err) => Some(err),
            DecodeAvifError::ExtractPrimaryPayload(err) => Some(err),
            _ => None,
        }
    }
}

impl From<isobmff::ParsePrimaryAvifPropertiesError> for DecodeAvifError {
    fn from(value: isobmff::ParsePrimaryAvifPropertiesError) -> Self {
        Self::ParsePrimaryProperties(value)
    }
}

impl From<isobmff::ExtractAvifItemDataError> for DecodeAvifError {
    fn from(value: isobmff::ExtractAvifItemDataError) -> Self {
        Self::ExtractPrimaryPayload(value)
    }
}

#[derive(Debug)]
pub enum DecodeHeicError {
    Guardrail(DecodeGuardrailError),
    AllocationFailed {
        stage: &'static str,
    },
    ParsePrimaryProperties(isobmff::ParsePrimaryHeicPropertiesError),
    ParsePrimaryTransforms(isobmff::ParsePrimaryItemTransformPropertiesError),
    ExtractPrimaryPayload(isobmff::ExtractHeicItemDataError),
    BackendDecodeFailed {
        detail: String,
    },
    InvalidDecodedFrame {
        detail: String,
    },
    InvalidNalLengthSize {
        nal_length_size: u8,
    },
    TruncatedNalLengthField {
        offset: usize,
        nal_length_size: u8,
        available: usize,
    },
    TruncatedNalUnit {
        offset: usize,
        declared: usize,
        available: usize,
    },
    NalUnitTooLarge {
        nal_size: usize,
    },
    TruncatedLengthPrefixedStreamLength {
        offset: usize,
        available: usize,
    },
    TruncatedLengthPrefixedStreamNalUnit {
        offset: usize,
        declared: usize,
        available: usize,
    },
    MissingSpsNalUnit,
    SpsParseFailed {
        offset: usize,
        detail: String,
    },
    InvalidSpsGeometry {
        width: u64,
        height: u64,
    },
    UnsupportedSpsChromaArrayType {
        chroma_array_type: u8,
    },
    MissingVclNalUnit,
    DecodedGeometryMismatch {
        expected_width: u32,
        expected_height: u32,
        actual_width: u32,
        actual_height: u32,
    },
    DecodedBitDepthMismatch {
        expected_luma: u8,
        expected_chroma: u8,
        actual_luma: u8,
        actual_chroma: u8,
    },
    DecodedLayoutMismatch {
        expected: HeicPixelLayout,
        actual: HeicPixelLayout,
    },
    UnsupportedMatrixCoefficients {
        matrix_coefficients: u16,
    },
}

impl DecodeHeicError {
    pub fn category(&self) -> DecodeErrorCategory {
        match self {
            DecodeHeicError::Guardrail(error) => error.category(),
            DecodeHeicError::ParsePrimaryProperties(_)
            | DecodeHeicError::ParsePrimaryTransforms(_)
            | DecodeHeicError::ExtractPrimaryPayload(_) => DecodeErrorCategory::Parse,
            DecodeHeicError::BackendDecodeFailed { .. } => DecodeErrorCategory::DecoderBackend,
            DecodeHeicError::AllocationFailed { .. } => DecodeErrorCategory::ResourceLimit,
            DecodeHeicError::UnsupportedMatrixCoefficients { .. } => {
                DecodeErrorCategory::UnsupportedFeature
            }
            DecodeHeicError::InvalidDecodedFrame { .. }
            | DecodeHeicError::InvalidNalLengthSize { .. }
            | DecodeHeicError::TruncatedNalLengthField { .. }
            | DecodeHeicError::TruncatedNalUnit { .. }
            | DecodeHeicError::NalUnitTooLarge { .. }
            | DecodeHeicError::TruncatedLengthPrefixedStreamLength { .. }
            | DecodeHeicError::TruncatedLengthPrefixedStreamNalUnit { .. }
            | DecodeHeicError::MissingSpsNalUnit
            | DecodeHeicError::SpsParseFailed { .. }
            | DecodeHeicError::InvalidSpsGeometry { .. }
            | DecodeHeicError::UnsupportedSpsChromaArrayType { .. }
            | DecodeHeicError::MissingVclNalUnit
            | DecodeHeicError::DecodedGeometryMismatch { .. }
            | DecodeHeicError::DecodedBitDepthMismatch { .. }
            | DecodeHeicError::DecodedLayoutMismatch { .. } => DecodeErrorCategory::MalformedInput,
        }
    }
}

impl Display for DecodeHeicError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeHeicError::Guardrail(error) => Display::fmt(error, f),
            DecodeHeicError::AllocationFailed { stage } => write!(f, "{stage} allocation failed"),
            DecodeHeicError::ParsePrimaryProperties(err) => write!(f, "{err}"),
            DecodeHeicError::ParsePrimaryTransforms(err) => write!(f, "{err}"),
            DecodeHeicError::ExtractPrimaryPayload(err) => write!(f, "{err}"),
            DecodeHeicError::BackendDecodeFailed { detail } => {
                write!(f, "pure-Rust HEVC backend failed to decode frame: {detail}")
            }
            DecodeHeicError::InvalidDecodedFrame { detail } => {
                write!(f, "decoded HEVC frame is invalid: {detail}")
            }
            DecodeHeicError::InvalidNalLengthSize { nal_length_size } => write!(
                f,
                "HEVC nal_length_size must be in 1..=4, got {nal_length_size}"
            ),
            DecodeHeicError::TruncatedNalLengthField {
                offset,
                nal_length_size,
                available,
            } => write!(
                f,
                "truncated HEVC NAL length field at payload offset {offset}: need {nal_length_size} bytes, have {available}"
            ),
            DecodeHeicError::TruncatedNalUnit {
                offset,
                declared,
                available,
            } => write!(
                f,
                "truncated HEVC NAL unit at payload offset {offset}: declared {declared} bytes, have {available}"
            ),
            DecodeHeicError::NalUnitTooLarge { nal_size } => {
                write!(
                    f,
                    "HEVC NAL unit size {nal_size} exceeds 32-bit length limit"
                )
            }
            DecodeHeicError::TruncatedLengthPrefixedStreamLength { offset, available } => write!(
                f,
                "truncated length-prefixed HEVC stream at offset {offset}: need 4-byte NAL length field, have {available}"
            ),
            DecodeHeicError::TruncatedLengthPrefixedStreamNalUnit {
                offset,
                declared,
                available,
            } => write!(
                f,
                "truncated length-prefixed HEVC NAL unit at offset {offset}: declared {declared} bytes, have {available}"
            ),
            DecodeHeicError::MissingSpsNalUnit => write!(
                f,
                "length-prefixed HEVC stream does not contain an SPS NAL unit"
            ),
            DecodeHeicError::SpsParseFailed { offset, detail } => {
                write!(
                    f,
                    "failed to parse SPS NAL unit at stream offset {offset}: {detail}"
                )
            }
            DecodeHeicError::InvalidSpsGeometry { width, height } => write!(
                f,
                "decoded HEVC SPS reports invalid geometry ({width}x{height})"
            ),
            DecodeHeicError::UnsupportedSpsChromaArrayType { chroma_array_type } => write!(
                f,
                "decoded HEVC SPS reports unsupported chroma_array_type {chroma_array_type}"
            ),
            DecodeHeicError::MissingVclNalUnit => write!(
                f,
                "length-prefixed HEVC stream does not contain a VCL NAL unit"
            ),
            DecodeHeicError::DecodedGeometryMismatch {
                expected_width,
                expected_height,
                actual_width,
                actual_height,
            } => write!(
                f,
                "decoded HEVC SPS geometry mismatch: expected {expected_width}x{expected_height}, got {actual_width}x{actual_height}"
            ),
            DecodeHeicError::DecodedBitDepthMismatch {
                expected_luma,
                expected_chroma,
                actual_luma,
                actual_chroma,
            } => write!(
                f,
                "decoded HEVC bit depth mismatch: expected luma/chroma {expected_luma}/{expected_chroma}, got {actual_luma}/{actual_chroma}"
            ),
            DecodeHeicError::DecodedLayoutMismatch { expected, actual } => write!(
                f,
                "decoded HEVC chroma layout mismatch: expected {expected:?}, got {actual:?}"
            ),
            DecodeHeicError::UnsupportedMatrixCoefficients {
                matrix_coefficients,
            } => write!(
                f,
                "HEIC nclx matrix_coefficients {matrix_coefficients} is not supported for YCbCr->RGB conversion"
            ),
        }
    }
}

impl Error for DecodeHeicError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            DecodeHeicError::ParsePrimaryProperties(err) => Some(err),
            DecodeHeicError::ParsePrimaryTransforms(err) => Some(err),
            DecodeHeicError::ExtractPrimaryPayload(err) => Some(err),
            _ => None,
        }
    }
}

impl From<isobmff::ParsePrimaryHeicPropertiesError> for DecodeHeicError {
    fn from(value: isobmff::ParsePrimaryHeicPropertiesError) -> Self {
        Self::ParsePrimaryProperties(value)
    }
}

impl From<isobmff::ExtractHeicItemDataError> for DecodeHeicError {
    fn from(value: isobmff::ExtractHeicItemDataError) -> Self {
        Self::ExtractPrimaryPayload(value)
    }
}

#[derive(Debug)]
pub enum DecodeUncompressedError {
    ParsePrimaryProperties(isobmff::ParsePrimaryUncompressedPropertiesError),
    ParsePrimaryTransforms(isobmff::ParsePrimaryItemTransformPropertiesError),
    ExtractPrimaryPayload(isobmff::ExtractUncompressedItemDataError),
    UnsupportedFeature { detail: String },
    InvalidInput { detail: String },
    ResourceLimit { detail: String },
}

impl DecodeUncompressedError {
    pub fn category(&self) -> DecodeErrorCategory {
        match self {
            DecodeUncompressedError::ExtractPrimaryPayload(
                isobmff::ExtractUncompressedItemDataError::PayloadAllocationFailed { .. },
            ) => DecodeErrorCategory::ResourceLimit,
            DecodeUncompressedError::ParsePrimaryProperties(_)
            | DecodeUncompressedError::ParsePrimaryTransforms(_)
            | DecodeUncompressedError::ExtractPrimaryPayload(_) => DecodeErrorCategory::Parse,
            DecodeUncompressedError::UnsupportedFeature { .. } => {
                DecodeErrorCategory::UnsupportedFeature
            }
            DecodeUncompressedError::InvalidInput { .. } => DecodeErrorCategory::MalformedInput,
            DecodeUncompressedError::ResourceLimit { .. } => DecodeErrorCategory::ResourceLimit,
        }
    }
}

impl Display for DecodeUncompressedError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeUncompressedError::ParsePrimaryProperties(err) => write!(f, "{err}"),
            DecodeUncompressedError::ParsePrimaryTransforms(err) => write!(f, "{err}"),
            DecodeUncompressedError::ExtractPrimaryPayload(err) => write!(f, "{err}"),
            DecodeUncompressedError::UnsupportedFeature { detail } => write!(f, "{detail}"),
            DecodeUncompressedError::InvalidInput { detail } => write!(f, "{detail}"),
            DecodeUncompressedError::ResourceLimit { detail } => write!(f, "{detail}"),
        }
    }
}

impl Error for DecodeUncompressedError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            DecodeUncompressedError::ParsePrimaryProperties(err) => Some(err),
            DecodeUncompressedError::ParsePrimaryTransforms(err) => Some(err),
            DecodeUncompressedError::ExtractPrimaryPayload(err) => Some(err),
            DecodeUncompressedError::UnsupportedFeature { .. }
            | DecodeUncompressedError::InvalidInput { .. }
            | DecodeUncompressedError::ResourceLimit { .. } => None,
        }
    }
}

impl From<isobmff::ParsePrimaryUncompressedPropertiesError> for DecodeUncompressedError {
    fn from(value: isobmff::ParsePrimaryUncompressedPropertiesError) -> Self {
        Self::ParsePrimaryProperties(value)
    }
}

impl From<isobmff::ExtractUncompressedItemDataError> for DecodeUncompressedError {
    fn from(value: isobmff::ExtractUncompressedItemDataError) -> Self {
        Self::ExtractPrimaryPayload(value)
    }
}

pub fn decode_primary_avif_to_image(input: &[u8]) -> Result<DecodedAvifImage, DecodeAvifError> {
    let mut source: Option<&mut dyn RandomAccessSource> = None;
    decode_primary_avif_to_image_internal(input, &mut source)
}

fn decode_primary_avif_to_image_internal(
    input: &[u8],
    source: &mut Option<&mut dyn RandomAccessSource>,
) -> Result<DecodedAvifImage, DecodeAvifError> {
    let (meta, resolved) = isobmff::resolve_primary_avif_item_graph(input)?;
    let (mut decoded, colr) =
        decode_primary_avif_to_image_from_resolved_graph(input, source, &meta, &resolved, None)?;
    colr.apply_to_avif(&mut decoded);
    Ok(decoded)
}

fn decode_primary_avif_to_image_from_resolved_graph(
    input: &[u8],
    source: &mut Option<&mut dyn RandomAccessSource>,
    meta: &isobmff::MetaBox<'_>,
    resolved: &isobmff::ResolvedPrimaryItemGraph<'_>,
    max_pixels: Option<u64>,
) -> Result<(DecodedAvifImage, HeicColrOverride), DecodeAvifError> {
    let item_id = resolved.primary_item.item_id;
    let item_type = resolved
        .primary_item
        .item_info
        .item_type
        .ok_or(isobmff::ExtractAvifItemDataError::MissingPrimaryItemType { item_id })?;
    if item_type.as_bytes() != AV01_ITEM_TYPE {
        return Err(DecodeAvifError::ExtractPrimaryPayload(
            isobmff::ExtractAvifItemDataError::UnexpectedPrimaryItemType {
                item_id,
                actual: item_type,
            },
        ));
    }
    if !cfg!(feature = "avif") {
        return Err(DecodeAvifError::DecoderUnavailable);
    }
    let (_, payload) = isobmff::extract_avif_item_payload_from_location(
        input,
        source,
        meta,
        &resolved.primary_item.location,
        item_id,
    )?;
    let properties =
        isobmff::parse_primary_avif_item_preflight_properties_from_resolved_graph(resolved)
            .map_err(DecodeAvifError::ParsePrimaryProperties)?;
    let colr = HeicColrOverride::from_colr(&properties.colr);
    let mut elementary_stream = properties.av1c.config_obus;
    elementary_stream.extend_from_slice(&payload);

    let mut decoded = decode_av1_bitstream_to_image(
        &elementary_stream,
        Some((properties.ispe.width, properties.ispe.height)),
        max_pixels,
    )?;
    if decoded.width != properties.ispe.width || decoded.height != properties.ispe.height {
        return Err(DecodeAvifError::DecodedGeometryMismatch {
            expected_width: properties.ispe.width,
            expected_height: properties.ispe.height,
            actual_width: decoded.width,
            actual_height: decoded.height,
        });
    }

    decoded.alpha_plane = decode_primary_avif_auxiliary_alpha_plane(
        input,
        source,
        meta,
        resolved,
        decoded.width,
        decoded.height,
        max_pixels,
    );

    Ok((decoded, colr))
}

pub fn assemble_primary_heic_hevc_stream(input: &[u8]) -> Result<Vec<u8>, DecodeHeicError> {
    let properties = isobmff::parse_primary_heic_item_preflight_properties(input)?;
    let item_data = isobmff::extract_primary_heic_item_data(input)?;
    assemble_heic_hevc_stream_from_components(&properties.hvcc, &item_data.payload)
}

pub fn decode_primary_heic_to_image(input: &[u8]) -> Result<DecodedHeicImage, DecodeHeicError> {
    let mut source: Option<&mut dyn RandomAccessSource> = None;
    decode_primary_heic_to_image_internal(input, &mut source)
}

fn decode_primary_heic_to_image_internal(
    input: &[u8],
    source: &mut Option<&mut dyn RandomAccessSource>,
) -> Result<DecodedHeicImage, DecodeHeicError> {
    let primary_with_grid = if let Some(source) = source.as_mut() {
        isobmff::extract_primary_heic_item_data_with_grid_from_source(source, input)?
    } else {
        isobmff::extract_primary_heic_item_data_with_grid(input)?
    };
    match primary_with_grid {
        isobmff::HeicPrimaryItemDataWithGrid::Grid(grid_data) => {
            let mut decoded = decode_primary_heic_grid_to_image(&grid_data)?;
            if let Some(ycbcr_range) = ycbcr_range_override_from_primary_colr(&grid_data.colr) {
                decoded.ycbcr_range = ycbcr_range;
            }
            if let Some(ycbcr_matrix) = ycbcr_matrix_override_from_primary_colr(&grid_data.colr) {
                decoded.ycbcr_matrix = ycbcr_matrix;
            }
            Ok(decoded)
        }
        isobmff::HeicPrimaryItemDataWithGrid::Coded(item_data) => {
            decode_primary_heic_coded_item_to_image(input, &item_data)
        }
    }
}

pub fn decode_primary_heic_to_metadata(
    input: &[u8],
) -> Result<DecodedHeicImageMetadata, DecodeHeicError> {
    match isobmff::extract_primary_heic_item_data_with_grid(input)? {
        isobmff::HeicPrimaryItemDataWithGrid::Grid(grid_data) => {
            let decoded = decode_primary_heic_grid_to_image(&grid_data)?;
            Ok(decoded_heic_image_to_metadata(&decoded))
        }
        isobmff::HeicPrimaryItemDataWithGrid::Coded(item_data) => {
            let (_, metadata, _, _) =
                decode_primary_heic_stream_and_metadata_from_coded_item_data(input, &item_data)?;
            Ok(metadata)
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum UncompressedChannelRole {
    Monochrome,
    Luma,
    ChromaBlue,
    ChromaRed,
    Red,
    Green,
    Blue,
    Alpha,
    Padded,
}

impl UncompressedChannelRole {
    fn channel_index(self) -> Option<usize> {
        match self {
            UncompressedChannelRole::Monochrome => Some(UNCOMPRESSED_CHANNEL_MONO),
            UncompressedChannelRole::Luma => Some(UNCOMPRESSED_CHANNEL_LUMA),
            UncompressedChannelRole::ChromaBlue => Some(UNCOMPRESSED_CHANNEL_CB),
            UncompressedChannelRole::ChromaRed => Some(UNCOMPRESSED_CHANNEL_CR),
            UncompressedChannelRole::Red => Some(UNCOMPRESSED_CHANNEL_RED),
            UncompressedChannelRole::Green => Some(UNCOMPRESSED_CHANNEL_GREEN),
            UncompressedChannelRole::Blue => Some(UNCOMPRESSED_CHANNEL_BLUE),
            UncompressedChannelRole::Alpha => Some(UNCOMPRESSED_CHANNEL_ALPHA),
            UncompressedChannelRole::Padded => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct UncompressedComponentDecodeSpec {
    role: UncompressedChannelRole,
    bit_depth: u8,
    component_align_size: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct UncompressedDecodeTileRegion {
    image_width: usize,
    width: usize,
    height: usize,
    origin_x: usize,
    origin_y: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct UncompressedTileDecodeLayout {
    tile_rows: usize,
    tile_cols: usize,
    tile_width: usize,
    tile_height: usize,
    image_width: usize,
    row_align_size: u32,
    tile_align_size: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct UncompressedComponentDecodeParams {
    row_align_size: u32,
    tile_align_size: u32,
    sampling_type: u8,
    per_component_tile_alignment: bool,
}

struct UncompressedBitReader<'a> {
    data: &'a [u8],
    bit_offset: usize,
    pixel_start_bit: usize,
    row_start_byte: usize,
    tile_start_byte: usize,
}

impl<'a> UncompressedBitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            bit_offset: 0,
            pixel_start_bit: 0,
            row_start_byte: 0,
            tile_start_byte: 0,
        }
    }

    fn mark_pixel_start(&mut self) {
        self.pixel_start_bit = self.bit_offset;
    }

    fn mark_row_start(&mut self) {
        self.row_start_byte = self.current_byte_index();
    }

    fn mark_tile_start(&mut self) {
        self.tile_start_byte = self.current_byte_index();
    }

    fn current_byte_index(&self) -> usize {
        self.bit_offset / 8
    }

    fn skip_to_byte_boundary(&mut self) {
        let residual = self.bit_offset % 8;
        if residual != 0 {
            self.bit_offset += 8 - residual;
        }
    }

    fn skip_bits(&mut self, bits: usize) -> Result<(), DecodeUncompressedError> {
        let total_bits = self.data.len().checked_mul(8).ok_or_else(|| {
            DecodeUncompressedError::InvalidInput {
                detail: "uncompressed payload bit-length overflow".to_string(),
            }
        })?;
        let next_offset = self.bit_offset.checked_add(bits).ok_or_else(|| {
            DecodeUncompressedError::InvalidInput {
                detail: "uncompressed payload bit cursor overflow".to_string(),
            }
        })?;
        if next_offset > total_bits {
            return Err(DecodeUncompressedError::InvalidInput {
                detail: format!(
                    "uncompressed payload is truncated while skipping {bits} bits (only {} bits remain)",
                    total_bits.saturating_sub(self.bit_offset)
                ),
            });
        }
        self.bit_offset = next_offset;
        Ok(())
    }

    fn skip_bytes(&mut self, bytes: usize) -> Result<(), DecodeUncompressedError> {
        let bits = bytes
            .checked_mul(8)
            .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                detail: "uncompressed payload byte-skip overflow".to_string(),
            })?;
        self.skip_bits(bits)
    }

    fn read_bits(&mut self, bit_count: usize) -> Result<u16, DecodeUncompressedError> {
        if bit_count == 0 || bit_count > 16 {
            return Err(DecodeUncompressedError::InvalidInput {
                detail: format!(
                    "unsupported uncompressed component bit depth {bit_count}, expected 1..=16"
                ),
            });
        }

        let total_bits = self.data.len().checked_mul(8).ok_or_else(|| {
            DecodeUncompressedError::InvalidInput {
                detail: "uncompressed payload bit-length overflow".to_string(),
            }
        })?;
        let end_offset = self.bit_offset.checked_add(bit_count).ok_or_else(|| {
            DecodeUncompressedError::InvalidInput {
                detail: "uncompressed payload bit cursor overflow".to_string(),
            }
        })?;
        if end_offset > total_bits {
            return Err(DecodeUncompressedError::InvalidInput {
                detail: format!(
                    "uncompressed payload is truncated while reading {bit_count}-bit sample (only {} bits remain)",
                    total_bits.saturating_sub(self.bit_offset)
                ),
            });
        }

        let mut value = 0_u16;
        for _ in 0..bit_count {
            let byte_index = self.bit_offset / 8;
            let bit_in_byte = 7 - (self.bit_offset % 8);
            let bit = (self.data[byte_index] >> bit_in_byte) & 1;
            value = (value << 1) | u16::from(bit);
            self.bit_offset += 1;
        }
        Ok(value)
    }

    fn handle_pixel_alignment(&mut self, pixel_size: u32) -> Result<(), DecodeUncompressedError> {
        if pixel_size == 0 {
            return Ok(());
        }

        let pixel_bits = usize::try_from(pixel_size)
            .ok()
            .and_then(|pixel_bytes| pixel_bytes.checked_mul(8))
            .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                detail: format!("uncC pixel_size {pixel_size} cannot be represented"),
            })?;
        let bits_in_pixel = self.bit_offset.checked_sub(self.pixel_start_bit).ok_or(
            DecodeUncompressedError::InvalidInput {
                detail: "uncompressed pixel alignment cursor underflow".to_string(),
            },
        )?;

        if bits_in_pixel > pixel_bits {
            return Err(DecodeUncompressedError::InvalidInput {
                detail: format!(
                    "uncC pixel_size {pixel_size} is smaller than decoded pixel payload ({bits_in_pixel} bits)"
                ),
            });
        }

        self.skip_bits(pixel_bits - bits_in_pixel)
    }

    fn handle_row_alignment(&mut self, alignment: u32) -> Result<(), DecodeUncompressedError> {
        self.skip_to_byte_boundary();
        if alignment == 0 {
            return Ok(());
        }

        let alignment =
            usize::try_from(alignment).map_err(|_| DecodeUncompressedError::InvalidInput {
                detail: format!("uncC row_align_size {alignment} cannot be represented"),
            })?;
        let bytes_in_row = self
            .current_byte_index()
            .checked_sub(self.row_start_byte)
            .ok_or(DecodeUncompressedError::InvalidInput {
                detail: "uncompressed row alignment cursor underflow".to_string(),
            })?;
        let residual = bytes_in_row % alignment;
        if residual != 0 {
            self.skip_bytes(alignment - residual)?;
        }

        Ok(())
    }

    fn handle_tile_alignment(&mut self, alignment: u32) -> Result<(), DecodeUncompressedError> {
        if alignment == 0 {
            return Ok(());
        }

        let alignment =
            usize::try_from(alignment).map_err(|_| DecodeUncompressedError::InvalidInput {
                detail: format!("uncC tile_align_size {alignment} cannot be represented"),
            })?;
        let bytes_in_tile = self
            .current_byte_index()
            .checked_sub(self.tile_start_byte)
            .ok_or(DecodeUncompressedError::InvalidInput {
                detail: "uncompressed tile alignment cursor underflow".to_string(),
            })?;
        let residual = bytes_in_tile % alignment;
        if residual != 0 {
            self.skip_bytes(alignment - residual)?;
        }

        Ok(())
    }
}

pub fn decode_primary_uncompressed_to_image(
    input: &[u8],
) -> Result<DecodedUncompressedImage, DecodeUncompressedError> {
    let mut source: Option<&mut dyn RandomAccessSource> = None;
    decode_primary_uncompressed_to_image_internal(input, &mut source)
}

fn decode_primary_uncompressed_to_image_internal(
    input: &[u8],
    source: &mut Option<&mut dyn RandomAccessSource>,
) -> Result<DecodedUncompressedImage, DecodeUncompressedError> {
    let decoded = decode_primary_uncompressed_to_channels_internal(input, source)?;
    let rgba_sample_count = decoded.rgba_sample_count()?;
    let mut rgba = Vec::new();
    rgba.try_reserve_exact(rgba_sample_count).map_err(|_| {
        DecodeUncompressedError::ResourceLimit {
            detail: format!(
                "uncompressed RGBA allocation of {rgba_sample_count} u16 samples failed"
            ),
        }
    })?;
    for pixel_index in 0..decoded.pixel_count()? {
        rgba.extend_from_slice(&decoded.rgba_at(pixel_index)?);
    }

    Ok(DecodedUncompressedImage {
        width: decoded.width,
        height: decoded.height,
        bit_depth: decoded.output_bit_depth,
        rgba,
        icc_profile: decoded.icc_profile,
    })
}

struct DecodedUncompressedChannels {
    width: u32,
    height: u32,
    output_bit_depth: u8,
    has_channel: [bool; UNCOMPRESSED_CHANNEL_COUNT],
    channel_bit_depths: [u8; UNCOMPRESSED_CHANNEL_COUNT],
    channel_samples: [Option<Vec<u16>>; UNCOMPRESSED_CHANNEL_COUNT],
    has_monochrome: bool,
    has_full_ycbcr: bool,
    ycbcr_converter: Option<PreparedYcbcrToRgb>,
    alpha_default: u16,
    icc_profile: Option<Vec<u8>>,
}

impl DecodedUncompressedChannels {
    fn pixel_count(&self) -> Result<usize, DecodeUncompressedError> {
        let width =
            usize::try_from(self.width).map_err(|_| DecodeUncompressedError::InvalidInput {
                detail: format!(
                    "uncompressed image width {} cannot be represented",
                    self.width
                ),
            })?;
        let height =
            usize::try_from(self.height).map_err(|_| DecodeUncompressedError::InvalidInput {
                detail: format!(
                    "uncompressed image height {} cannot be represented",
                    self.height
                ),
            })?;
        width
            .checked_mul(height)
            .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                detail: format!(
                    "uncompressed image sample-count overflow for dimensions {}x{}",
                    self.width, self.height
                ),
            })
    }

    fn rgba_sample_count(&self) -> Result<usize, DecodeUncompressedError> {
        self.pixel_count()?
            .checked_mul(4)
            .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                detail: "uncompressed RGBA output length overflow".to_string(),
            })
    }

    fn channel(
        &self,
        channel_index: usize,
        name: &'static str,
    ) -> Result<&[u16], DecodeUncompressedError> {
        self.channel_samples[channel_index]
            .as_deref()
            .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                detail: format!("missing decoded {name} channel samples"),
            })
    }

    fn rgba_at(&self, pixel_index: usize) -> Result<[u16; 4], DecodeUncompressedError> {
        let (red, green, blue) = if self.has_monochrome {
            let mono = self.channel(UNCOMPRESSED_CHANNEL_MONO, "monochrome")?;
            let scaled = scale_uncompressed_sample_bit_depth(
                mono[pixel_index],
                self.channel_bit_depths[UNCOMPRESSED_CHANNEL_MONO],
                self.output_bit_depth,
                "monochrome",
            )?;
            (scaled, scaled, scaled)
        } else if self.has_full_ycbcr {
            let y = self.channel(UNCOMPRESSED_CHANNEL_LUMA, "luma")?;
            let cb = self.channel(UNCOMPRESSED_CHANNEL_CB, "Cb")?;
            let cr = self.channel(UNCOMPRESSED_CHANNEL_CR, "Cr")?;
            let y_sample = scale_uncompressed_sample_bit_depth(
                y[pixel_index],
                self.channel_bit_depths[UNCOMPRESSED_CHANNEL_LUMA],
                self.output_bit_depth,
                "luma",
            )?;
            let cb_sample = scale_uncompressed_sample_bit_depth(
                cb[pixel_index],
                self.channel_bit_depths[UNCOMPRESSED_CHANNEL_CB],
                self.output_bit_depth,
                "Cb",
            )?;
            let cr_sample = scale_uncompressed_sample_bit_depth(
                cr[pixel_index],
                self.channel_bit_depths[UNCOMPRESSED_CHANNEL_CR],
                self.output_bit_depth,
                "Cr",
            )?;
            self.ycbcr_converter
                .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                    detail: "missing YCbCr transform for decoded YCbCr channel set".to_string(),
                })?
                .convert(
                    i32::from(y_sample),
                    i32::from(cb_sample),
                    i32::from(cr_sample),
                )
        } else {
            let red = self.channel(UNCOMPRESSED_CHANNEL_RED, "red")?;
            let green = self.channel(UNCOMPRESSED_CHANNEL_GREEN, "green")?;
            let blue = self.channel(UNCOMPRESSED_CHANNEL_BLUE, "blue")?;
            (
                scale_uncompressed_sample_bit_depth(
                    red[pixel_index],
                    self.channel_bit_depths[UNCOMPRESSED_CHANNEL_RED],
                    self.output_bit_depth,
                    "red",
                )?,
                scale_uncompressed_sample_bit_depth(
                    green[pixel_index],
                    self.channel_bit_depths[UNCOMPRESSED_CHANNEL_GREEN],
                    self.output_bit_depth,
                    "green",
                )?,
                scale_uncompressed_sample_bit_depth(
                    blue[pixel_index],
                    self.channel_bit_depths[UNCOMPRESSED_CHANNEL_BLUE],
                    self.output_bit_depth,
                    "blue",
                )?,
            )
        };

        let alpha = if self.has_channel[UNCOMPRESSED_CHANNEL_ALPHA] {
            let alpha = self.channel(UNCOMPRESSED_CHANNEL_ALPHA, "alpha")?;
            scale_uncompressed_sample_bit_depth(
                alpha[pixel_index],
                self.channel_bit_depths[UNCOMPRESSED_CHANNEL_ALPHA],
                self.output_bit_depth,
                "alpha",
            )?
        } else {
            self.alpha_default
        };

        Ok([red, green, blue, alpha])
    }
}

fn uncompressed_component_layout_from_properties(
    properties: &isobmff::UncompressedPrimaryItemProperties,
) -> Result<(Vec<UncompressedComponentDecodeSpec>, u8, u8), DecodeUncompressedError> {
    let mut interleave_type = properties.unc_c.interleave_type;
    let mut sampling_type = properties.unc_c.sampling_type;
    let mut component_specs = Vec::new();
    if properties.unc_c.full_box.version == 1 {
        let profile = properties.unc_c.profile;
        match profile.as_bytes() {
            bytes if bytes == *b"rgb3" => {
                component_specs.extend_from_slice(&[
                    UncompressedComponentDecodeSpec {
                        role: UncompressedChannelRole::Red,
                        bit_depth: 8,
                        component_align_size: 0,
                    },
                    UncompressedComponentDecodeSpec {
                        role: UncompressedChannelRole::Green,
                        bit_depth: 8,
                        component_align_size: 0,
                    },
                    UncompressedComponentDecodeSpec {
                        role: UncompressedChannelRole::Blue,
                        bit_depth: 8,
                        component_align_size: 0,
                    },
                ]);
                sampling_type = UNCOMPRESSED_SAMPLING_NO_SUBSAMPLING;
                interleave_type = UNCOMPRESSED_INTERLEAVE_PIXEL;
            }
            bytes if bytes == *b"rgba" => {
                component_specs.extend_from_slice(&[
                    UncompressedComponentDecodeSpec {
                        role: UncompressedChannelRole::Red,
                        bit_depth: 8,
                        component_align_size: 0,
                    },
                    UncompressedComponentDecodeSpec {
                        role: UncompressedChannelRole::Green,
                        bit_depth: 8,
                        component_align_size: 0,
                    },
                    UncompressedComponentDecodeSpec {
                        role: UncompressedChannelRole::Blue,
                        bit_depth: 8,
                        component_align_size: 0,
                    },
                    UncompressedComponentDecodeSpec {
                        role: UncompressedChannelRole::Alpha,
                        bit_depth: 8,
                        component_align_size: 0,
                    },
                ]);
                sampling_type = UNCOMPRESSED_SAMPLING_NO_SUBSAMPLING;
                interleave_type = UNCOMPRESSED_INTERLEAVE_PIXEL;
            }
            bytes if bytes == *b"abgr" => {
                component_specs.extend_from_slice(&[
                    UncompressedComponentDecodeSpec {
                        role: UncompressedChannelRole::Alpha,
                        bit_depth: 8,
                        component_align_size: 0,
                    },
                    UncompressedComponentDecodeSpec {
                        role: UncompressedChannelRole::Blue,
                        bit_depth: 8,
                        component_align_size: 0,
                    },
                    UncompressedComponentDecodeSpec {
                        role: UncompressedChannelRole::Green,
                        bit_depth: 8,
                        component_align_size: 0,
                    },
                    UncompressedComponentDecodeSpec {
                        role: UncompressedChannelRole::Red,
                        bit_depth: 8,
                        component_align_size: 0,
                    },
                ]);
                sampling_type = UNCOMPRESSED_SAMPLING_NO_SUBSAMPLING;
                interleave_type = UNCOMPRESSED_INTERLEAVE_PIXEL;
            }
            _ => {
                return Err(DecodeUncompressedError::UnsupportedFeature {
                    detail: format!(
                        "unsupported uncC v1 profile {} for baseline uncompressed decode",
                        profile
                    ),
                });
            }
        }
    } else {
        let cmpd =
            properties
                .cmpd
                .as_ref()
                .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                    detail: format!(
                        "primary item_ID {} is missing required cmpd mapping for uncC version {}",
                        properties.item_id, properties.unc_c.full_box.version
                    ),
                })?;

        for component in &properties.unc_c.components {
            let component_index = usize::from(component.component_index);
            let component_def = cmpd.components.get(component_index).ok_or_else(|| {
                DecodeUncompressedError::InvalidInput {
                    detail: format!(
                        "uncC component index {} exceeds cmpd component count {}",
                        component.component_index,
                        cmpd.components.len()
                    ),
                }
            })?;
            if component.component_format != UNCOMPRESSED_COMPONENT_FORMAT_UNSIGNED {
                return Err(DecodeUncompressedError::UnsupportedFeature {
                    detail: format!(
                        "unsupported uncompressed component_format {} (only unsigned integer is supported in this baseline)",
                        component.component_format
                    ),
                });
            }
            if component.component_bit_depth == 0 || component.component_bit_depth > 16 {
                return Err(DecodeUncompressedError::UnsupportedFeature {
                    detail: format!(
                        "unsupported uncompressed component bit depth {} (expected 1..=16)",
                        component.component_bit_depth
                    ),
                });
            }
            let role = uncompressed_role_from_component_type(component_def.component_type)?;
            component_specs.push(UncompressedComponentDecodeSpec {
                role,
                bit_depth: component.component_bit_depth as u8,
                component_align_size: component.component_align_size,
            });
        }
    }

    Ok((component_specs, sampling_type, interleave_type))
}

struct UncompressedChannelMap {
    has_channel: [bool; UNCOMPRESSED_CHANNEL_COUNT],
    channel_bit_depths: [u8; UNCOMPRESSED_CHANNEL_COUNT],
    channel_component_counts: [u8; UNCOMPRESSED_CHANNEL_COUNT],
}

fn resolve_uncompressed_channel_map(
    component_specs: &[UncompressedComponentDecodeSpec],
    interleave_type: u8,
) -> Result<UncompressedChannelMap, DecodeUncompressedError> {
    let mut has_channel = [false; UNCOMPRESSED_CHANNEL_COUNT];
    let mut channel_bit_depths = [0_u8; UNCOMPRESSED_CHANNEL_COUNT];
    let mut channel_component_counts = [0_u8; UNCOMPRESSED_CHANNEL_COUNT];
    for spec in component_specs {
        let Some(channel_index) = spec.role.channel_index() else {
            continue;
        };
        if has_channel[channel_index] {
            let allow_duplicate = interleave_type == UNCOMPRESSED_INTERLEAVE_MULTI_Y
                && channel_index == UNCOMPRESSED_CHANNEL_LUMA;
            if allow_duplicate {
                if channel_bit_depths[channel_index] != spec.bit_depth {
                    return Err(DecodeUncompressedError::UnsupportedFeature {
                        detail: format!(
                            "uncC multi-y interleave requires duplicate luma components to use one bit depth (saw {} and {})",
                            channel_bit_depths[channel_index], spec.bit_depth
                        ),
                    });
                }
                channel_component_counts[channel_index] = channel_component_counts[channel_index]
                    .checked_add(1)
                    .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                        detail: "uncompressed multi-y luma component-count overflow".to_string(),
                    })?;
                continue;
            }
            return Err(DecodeUncompressedError::InvalidInput {
                detail: format!(
                    "duplicate component mapping for {} is not supported in this baseline decoder",
                    uncompressed_channel_name(channel_index)
                ),
            });
        }
        has_channel[channel_index] = true;
        channel_bit_depths[channel_index] = spec.bit_depth;
        channel_component_counts[channel_index] = 1;
    }

    Ok(UncompressedChannelMap {
        has_channel,
        channel_bit_depths,
        channel_component_counts,
    })
}

fn decode_primary_uncompressed_to_channels_internal(
    input: &[u8],
    source: &mut Option<&mut dyn RandomAccessSource>,
) -> Result<DecodedUncompressedChannels, DecodeUncompressedError> {
    let properties = isobmff::parse_primary_uncompressed_item_properties(input)?;

    let (component_specs, sampling_type, interleave_type) =
        uncompressed_component_layout_from_properties(&properties)?;

    let (ycbcr_subsample_x, ycbcr_subsample_y) = match sampling_type {
        UNCOMPRESSED_SAMPLING_NO_SUBSAMPLING => (1_usize, 1_usize),
        UNCOMPRESSED_SAMPLING_422 => (2_usize, 1_usize),
        UNCOMPRESSED_SAMPLING_420 => (2_usize, 2_usize),
        _ => {
            return Err(DecodeUncompressedError::UnsupportedFeature {
                detail: format!(
                    "unsupported uncC sampling_type {sampling_type}; baseline currently supports no-subsampling, 4:2:2, and 4:2:0"
                ),
            });
        }
    };
    if !matches!(
        interleave_type,
        UNCOMPRESSED_INTERLEAVE_COMPONENT
            | UNCOMPRESSED_INTERLEAVE_PIXEL
            | UNCOMPRESSED_INTERLEAVE_MIXED
            | UNCOMPRESSED_INTERLEAVE_ROW
            | UNCOMPRESSED_INTERLEAVE_TILE_COMPONENT
            | UNCOMPRESSED_INTERLEAVE_MULTI_Y
    ) {
        return Err(DecodeUncompressedError::UnsupportedFeature {
            detail: format!(
                "unsupported uncC interleave_type {interleave_type}; baseline supports component/pixel/mixed/row/tile-component/multi-y interleave"
            ),
        });
    }
    if properties.unc_c.block_size != 0
        || properties.unc_c.components_little_endian
        || properties.unc_c.block_pad_lsb
        || properties.unc_c.block_little_endian
        || properties.unc_c.block_reversed
        || properties.unc_c.pad_unknown
    {
        return Err(DecodeUncompressedError::UnsupportedFeature {
            detail:
                "uncC block/endian flags are not supported in this baseline uncompressed decoder"
                    .to_string(),
        });
    }
    if !matches!(
        interleave_type,
        UNCOMPRESSED_INTERLEAVE_PIXEL | UNCOMPRESSED_INTERLEAVE_MULTI_Y
    ) && properties.unc_c.pixel_size != 0
    {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: format!("uncC pixel_size must be zero for interleave_type {interleave_type}"),
        });
    }
    if component_specs.is_empty() {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: "uncompressed primary item has no component descriptors".to_string(),
        });
    }

    let width = properties.ispe.width;
    let height = properties.ispe.height;
    let width_usize =
        usize::try_from(width).map_err(|_| DecodeUncompressedError::InvalidInput {
            detail: format!("uncompressed image width {width} cannot be represented"),
        })?;
    let height_usize =
        usize::try_from(height).map_err(|_| DecodeUncompressedError::InvalidInput {
            detail: format!("uncompressed image height {height} cannot be represented"),
        })?;
    let tile_cols = properties.unc_c.num_tile_cols;
    let tile_rows = properties.unc_c.num_tile_rows;
    if tile_cols > width || tile_rows > height {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: format!(
                "uncC tile grid {tile_cols}x{tile_rows} exceeds image extent {width}x{height}"
            ),
        });
    }
    if width % tile_cols != 0 || height % tile_rows != 0 {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: format!(
                "uncC tile grid {tile_cols}x{tile_rows} does not evenly divide image extent {width}x{height}"
            ),
        });
    }
    let tile_width = width / tile_cols;
    let tile_height = height / tile_rows;
    if tile_width == 0 || tile_height == 0 {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: format!(
                "uncC tile dimensions must be non-zero, got {tile_width}x{tile_height}"
            ),
        });
    }
    let tile_width_usize =
        usize::try_from(tile_width).map_err(|_| DecodeUncompressedError::InvalidInput {
            detail: format!("uncompressed tile width {tile_width} cannot be represented"),
        })?;
    let tile_height_usize =
        usize::try_from(tile_height).map_err(|_| DecodeUncompressedError::InvalidInput {
            detail: format!("uncompressed tile height {tile_height} cannot be represented"),
        })?;
    let tile_cols_usize =
        usize::try_from(tile_cols).map_err(|_| DecodeUncompressedError::InvalidInput {
            detail: format!("uncC tile column count {tile_cols} cannot be represented"),
        })?;
    let tile_rows_usize =
        usize::try_from(tile_rows).map_err(|_| DecodeUncompressedError::InvalidInput {
            detail: format!("uncC tile row count {tile_rows} cannot be represented"),
        })?;
    let pixel_count = width_usize.checked_mul(height_usize).ok_or_else(|| {
        DecodeUncompressedError::InvalidInput {
            detail: format!(
                "uncompressed image sample-count overflow for dimensions {width}x{height}"
            ),
        }
    })?;

    let UncompressedChannelMap {
        has_channel,
        channel_bit_depths,
        channel_component_counts,
    } = resolve_uncompressed_channel_map(&component_specs, interleave_type)?;

    let has_monochrome = has_channel[UNCOMPRESSED_CHANNEL_MONO];
    let has_ycbcr = has_channel[UNCOMPRESSED_CHANNEL_LUMA]
        || has_channel[UNCOMPRESSED_CHANNEL_CB]
        || has_channel[UNCOMPRESSED_CHANNEL_CR];
    let has_full_ycbcr = has_channel[UNCOMPRESSED_CHANNEL_LUMA]
        && has_channel[UNCOMPRESSED_CHANNEL_CB]
        && has_channel[UNCOMPRESSED_CHANNEL_CR];
    let has_rgb = has_channel[UNCOMPRESSED_CHANNEL_RED]
        || has_channel[UNCOMPRESSED_CHANNEL_GREEN]
        || has_channel[UNCOMPRESSED_CHANNEL_BLUE];
    let has_full_rgb = has_channel[UNCOMPRESSED_CHANNEL_RED]
        && has_channel[UNCOMPRESSED_CHANNEL_GREEN]
        && has_channel[UNCOMPRESSED_CHANNEL_BLUE];
    if has_monochrome && (has_rgb || has_ycbcr) {
        return Err(DecodeUncompressedError::UnsupportedFeature {
            detail:
                "simultaneous monochrome and RGB/YCbCr component sets are not supported in this baseline decoder"
                    .to_string(),
        });
    }
    if has_rgb && has_ycbcr {
        return Err(DecodeUncompressedError::UnsupportedFeature {
            detail:
                "simultaneous RGB and YCbCr component sets are not supported in this baseline decoder"
                    .to_string(),
        });
    }
    if has_rgb && !has_full_rgb {
        return Err(DecodeUncompressedError::UnsupportedFeature {
            detail: "baseline uncompressed decoder requires full RGB channel sets (R/G/B)"
                .to_string(),
        });
    }
    if has_ycbcr && !has_full_ycbcr {
        return Err(DecodeUncompressedError::UnsupportedFeature {
            detail: "baseline uncompressed decoder requires full YCbCr channel sets (Y/Cb/Cr)"
                .to_string(),
        });
    }
    if !has_monochrome && !has_full_rgb && !has_full_ycbcr {
        return Err(DecodeUncompressedError::UnsupportedFeature {
            detail:
                "baseline uncompressed decoder requires either monochrome, full RGB, or full YCbCr components"
                    .to_string(),
        });
    }
    if interleave_type == UNCOMPRESSED_INTERLEAVE_MULTI_Y {
        if sampling_type != UNCOMPRESSED_SAMPLING_422 {
            return Err(DecodeUncompressedError::UnsupportedFeature {
                detail: format!(
                    "uncC multi-y interleave currently supports only sampling_type {} (4:2:2)",
                    UNCOMPRESSED_SAMPLING_422
                ),
            });
        }
        let unsupported_component = component_specs.iter().find(|spec| {
            !matches!(
                spec.role,
                UncompressedChannelRole::Luma
                    | UncompressedChannelRole::ChromaBlue
                    | UncompressedChannelRole::ChromaRed
                    | UncompressedChannelRole::Padded
            )
        });
        if let Some(spec) = unsupported_component {
            return Err(DecodeUncompressedError::UnsupportedFeature {
                detail: format!(
                    "uncC multi-y interleave currently supports only Y/Cb/Cr/padded components, found {:?}",
                    spec.role
                ),
            });
        }
    }
    if sampling_type != UNCOMPRESSED_SAMPLING_NO_SUBSAMPLING {
        if !has_full_ycbcr {
            return Err(DecodeUncompressedError::UnsupportedFeature {
                detail: format!(
                    "uncC sampling_type {sampling_type} requires full YCbCr channels (Y/Cb/Cr) in this decoder path"
                ),
            });
        }
        if !matches!(
            interleave_type,
            UNCOMPRESSED_INTERLEAVE_COMPONENT
                | UNCOMPRESSED_INTERLEAVE_MIXED
                | UNCOMPRESSED_INTERLEAVE_TILE_COMPONENT
                | UNCOMPRESSED_INTERLEAVE_MULTI_Y
        ) {
            return Err(DecodeUncompressedError::UnsupportedFeature {
                detail: format!(
                    "uncC sampling_type {sampling_type} currently supports only component/mixed/tile-component/multi-y interleave"
                ),
            });
        }
        if interleave_type == UNCOMPRESSED_INTERLEAVE_MIXED
            && (channel_component_counts[UNCOMPRESSED_CHANNEL_LUMA] != 1
                || channel_component_counts[UNCOMPRESSED_CHANNEL_CB] != 1
                || channel_component_counts[UNCOMPRESSED_CHANNEL_CR] != 1)
        {
            return Err(DecodeUncompressedError::UnsupportedFeature {
                detail: "uncC mixed interleave currently requires one Y, one Cb, and one Cr component in decode order"
                    .to_string(),
            });
        }
        if interleave_type == UNCOMPRESSED_INTERLEAVE_MULTI_Y {
            let expected_luma_components = ycbcr_subsample_x
                .checked_mul(ycbcr_subsample_y)
                .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                    detail: "uncC multi-y luma component-count overflow".to_string(),
                })?;
            if usize::from(channel_component_counts[UNCOMPRESSED_CHANNEL_LUMA])
                != expected_luma_components
                || channel_component_counts[UNCOMPRESSED_CHANNEL_CB] != 1
                || channel_component_counts[UNCOMPRESSED_CHANNEL_CR] != 1
            {
                return Err(DecodeUncompressedError::UnsupportedFeature {
                    detail: format!(
                        "uncC multi-y interleave currently requires {expected_luma_components} Y components plus one Cb and one Cr component"
                    ),
                });
            }
        }
        if width_usize % ycbcr_subsample_x != 0 || height_usize % ycbcr_subsample_y != 0 {
            return Err(DecodeUncompressedError::InvalidInput {
                detail: format!(
                    "uncC sampling_type {sampling_type} requires image extent {width}x{height} to be divisible by {}x{}",
                    ycbcr_subsample_x, ycbcr_subsample_y
                ),
            });
        }
        if tile_width_usize % ycbcr_subsample_x != 0 || tile_height_usize % ycbcr_subsample_y != 0 {
            return Err(DecodeUncompressedError::InvalidInput {
                detail: format!(
                    "uncC sampling_type {sampling_type} requires tile extent {tile_width}x{tile_height} to be divisible by {}x{}",
                    ycbcr_subsample_x, ycbcr_subsample_y
                ),
            });
        }
        if properties.unc_c.row_align_size != 0 && properties.unc_c.row_align_size % 2 != 0 {
            return Err(DecodeUncompressedError::UnsupportedFeature {
                detail: format!(
                    "uncC sampling_type {sampling_type} requires even row_align_size when non-zero"
                ),
            });
        }
        if sampling_type == UNCOMPRESSED_SAMPLING_422
            && properties.unc_c.tile_align_size != 0
            && properties.unc_c.tile_align_size % 2 != 0
        {
            return Err(DecodeUncompressedError::UnsupportedFeature {
                detail: "uncC sampling_type 1 requires tile_align_size to be a multiple of 2 when non-zero"
                    .to_string(),
            });
        }
        if sampling_type == UNCOMPRESSED_SAMPLING_420
            && properties.unc_c.tile_align_size != 0
            && properties.unc_c.tile_align_size % 4 != 0
        {
            return Err(DecodeUncompressedError::UnsupportedFeature {
                detail: "uncC sampling_type 2 requires tile_align_size to be a multiple of 4 when non-zero"
                    .to_string(),
            });
        }
    }

    let tile_layout = UncompressedTileDecodeLayout {
        tile_rows: tile_rows_usize,
        tile_cols: tile_cols_usize,
        tile_width: tile_width_usize,
        tile_height: tile_height_usize,
        image_width: width_usize,
        row_align_size: properties.unc_c.row_align_size,
        tile_align_size: properties.unc_c.tile_align_size,
    };
    let minimum_payload_bits = uncompressed_minimum_payload_bits(
        &component_specs,
        sampling_type,
        interleave_type,
        width_usize,
        height_usize,
    )?;
    let item_data = if let Some(source) = source.as_mut() {
        isobmff::extract_primary_uncompressed_item_data_from_source(source, input)?
    } else {
        isobmff::extract_primary_uncompressed_item_data(input)?
    };
    let payload = maybe_decode_primary_uncompressed_generic_compression_payload(
        item_data.item_id,
        &item_data.generic_compression_properties,
        &item_data.payload,
        || {
            let sample_specs: Vec<_> = component_specs
                .iter()
                .copied()
                .filter(|spec| spec.role != UncompressedChannelRole::Padded)
                .collect();
            generic_compression_limits_for_layout(
                uncompressed_payload_size_bytes(
                    &component_specs,
                    sampling_type,
                    interleave_type,
                    &tile_layout,
                    properties.unc_c.pixel_size,
                )?,
                uncompressed_minimum_payload_bits(
                    &sample_specs,
                    sampling_type,
                    interleave_type,
                    width_usize,
                    height_usize,
                )?,
            )
        },
    )?;
    if (payload.len() as u64).saturating_mul(8) < minimum_payload_bits {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: format!(
                "uncompressed payload of {} bytes cannot supply the {} bits required by the declared image geometry",
                payload.len(),
                minimum_payload_bits
            ),
        });
    }
    let mut channel_samples: [Option<Vec<u16>>; UNCOMPRESSED_CHANNEL_COUNT] =
        std::array::from_fn(|_| None);
    for channel_index in 0..UNCOMPRESSED_CHANNEL_COUNT {
        if has_channel[channel_index] {
            let mut samples = Vec::new();
            samples.try_reserve_exact(pixel_count).map_err(|_| {
                DecodeUncompressedError::ResourceLimit {
                    detail: format!(
                        "uncompressed channel allocation of {pixel_count} u16 samples failed"
                    ),
                }
            })?;
            samples.resize(pixel_count, 0);
            channel_samples[channel_index] = Some(samples);
        }
    }
    if interleave_type == UNCOMPRESSED_INTERLEAVE_TILE_COMPONENT {
        decode_uncompressed_tile_component_interleave(
            &payload,
            &component_specs,
            tile_layout,
            sampling_type,
            &mut channel_samples,
        )?;
    } else {
        let mut reader = UncompressedBitReader::new(&payload);
        for tile_row in 0..tile_rows_usize {
            let tile_origin_y = tile_row.checked_mul(tile_height_usize).ok_or_else(|| {
                DecodeUncompressedError::InvalidInput {
                    detail: format!("uncompressed tile y-origin overflow for tile row {tile_row}"),
                }
            })?;
            for tile_column in 0..tile_cols_usize {
                let tile_origin_x = tile_column.checked_mul(tile_width_usize).ok_or_else(|| {
                    DecodeUncompressedError::InvalidInput {
                        detail: format!(
                            "uncompressed tile x-origin overflow for tile column {tile_column}"
                        ),
                    }
                })?;
                let tile_region = UncompressedDecodeTileRegion {
                    image_width: width_usize,
                    width: tile_width_usize,
                    height: tile_height_usize,
                    origin_x: tile_origin_x,
                    origin_y: tile_origin_y,
                };
                reader.mark_tile_start();
                match interleave_type {
                    UNCOMPRESSED_INTERLEAVE_COMPONENT => decode_uncompressed_component_interleave(
                        &mut reader,
                        &component_specs,
                        tile_region,
                        UncompressedComponentDecodeParams {
                            row_align_size: properties.unc_c.row_align_size,
                            tile_align_size: properties.unc_c.tile_align_size,
                            sampling_type,
                            per_component_tile_alignment: false,
                        },
                        &mut channel_samples,
                    )?,
                    UNCOMPRESSED_INTERLEAVE_PIXEL => decode_uncompressed_pixel_interleave(
                        &mut reader,
                        &component_specs,
                        tile_region,
                        properties.unc_c.pixel_size,
                        properties.unc_c.row_align_size,
                        &mut channel_samples,
                    )?,
                    UNCOMPRESSED_INTERLEAVE_MIXED => decode_uncompressed_mixed_interleave(
                        &mut reader,
                        &component_specs,
                        tile_region,
                        sampling_type,
                        &mut channel_samples,
                    )?,
                    UNCOMPRESSED_INTERLEAVE_ROW => decode_uncompressed_row_interleave(
                        &mut reader,
                        &component_specs,
                        tile_region,
                        properties.unc_c.row_align_size,
                        &mut channel_samples,
                    )?,
                    UNCOMPRESSED_INTERLEAVE_MULTI_Y => decode_uncompressed_multi_y_interleave(
                        &mut reader,
                        &component_specs,
                        tile_region,
                        properties.unc_c.pixel_size,
                        properties.unc_c.row_align_size,
                        sampling_type,
                        &mut channel_samples,
                    )?,
                    _ => unreachable!(),
                }
                reader.handle_tile_alignment(properties.unc_c.tile_align_size)?;
            }
        }
    }

    let output_bit_depth = select_uncompressed_output_bit_depth(&has_channel, &channel_bit_depths)?;
    let alpha_default = max_sample_for_bit_depth(output_bit_depth)?;
    let ycbcr_range = ycbcr_range_from_primary_colr(&properties.colr);
    let ycbcr_transform = if has_full_ycbcr {
        let matrix = ycbcr_matrix_from_primary_colr(&properties.colr);
        Some(
            ycbcr_transform_from_matrix(matrix).map_err(|matrix_coefficients| {
                DecodeUncompressedError::UnsupportedFeature {
                    detail: format!(
                        "uncompressed nclx matrix_coefficients {matrix_coefficients} is not supported for YCbCr->RGB conversion"
                    ),
                }
            })?,
        )
    } else {
        None
    };
    let ycbcr_converter = ycbcr_transform.map(|transform| {
        PreparedYcbcrToRgb::new(
            output_bit_depth,
            ycbcr_range,
            transform,
            sampling_type == UNCOMPRESSED_SAMPLING_420,
        )
    });

    Ok(DecodedUncompressedChannels {
        width,
        height,
        output_bit_depth,
        has_channel,
        channel_bit_depths,
        channel_samples,
        has_monochrome,
        has_full_ycbcr,
        ycbcr_converter,
        alpha_default,
        icc_profile: icc_profile_from_color_properties(&properties.colr),
    })
}

fn uncompressed_minimum_payload_bits(
    specs: &[UncompressedComponentDecodeSpec],
    sampling_type: u8,
    interleave_type: u8,
    width: usize,
    height: usize,
) -> Result<u64, DecodeUncompressedError> {
    let mut minimum_payload_bits = 0_u64;
    for spec in specs {
        if spec.bit_depth == 0 || spec.bit_depth > 16 {
            return Err(DecodeUncompressedError::InvalidInput {
                detail: format!(
                    "uncC component bit depth {} is outside the supported 1..=16 range",
                    spec.bit_depth
                ),
            });
        }
        let (subsample_x, subsample_y) = if interleave_type == UNCOMPRESSED_INTERLEAVE_MULTI_Y {
            uncompressed_chroma_subsampling(sampling_type)?
        } else {
            uncompressed_component_subsampling(spec.role, sampling_type)?
        };
        minimum_payload_bits = minimum_payload_bits.saturating_add(
            (width.div_ceil(subsample_x) as u64)
                .saturating_mul(height.div_ceil(subsample_y) as u64)
                .saturating_mul(u64::from(spec.bit_depth)),
        );
    }
    Ok(minimum_payload_bits)
}

fn uncompressed_chroma_subsampling(
    sampling_type: u8,
) -> Result<(usize, usize), DecodeUncompressedError> {
    match sampling_type {
        UNCOMPRESSED_SAMPLING_NO_SUBSAMPLING => Ok((1, 1)),
        UNCOMPRESSED_SAMPLING_422 => Ok((2, 1)),
        UNCOMPRESSED_SAMPLING_420 => Ok((2, 2)),
        _ => Err(DecodeUncompressedError::UnsupportedFeature {
            detail: format!(
                "unsupported uncC sampling_type {sampling_type} for Cb/Cr component decoding"
            ),
        }),
    }
}

fn uncompressed_component_subsampling(
    role: UncompressedChannelRole,
    sampling_type: u8,
) -> Result<(usize, usize), DecodeUncompressedError> {
    match role {
        UncompressedChannelRole::ChromaBlue | UncompressedChannelRole::ChromaRed => {
            uncompressed_chroma_subsampling(sampling_type)
        }
        _ => Ok((1, 1)),
    }
}

fn write_uncompressed_component_sample_block(
    channel_samples: &mut [Option<Vec<u16>>; UNCOMPRESSED_CHANNEL_COUNT],
    spec: UncompressedComponentDecodeSpec,
    tile_region: UncompressedDecodeTileRegion,
    sample_origin: (usize, usize),
    repeat: (usize, usize),
    sample: u16,
) -> Result<(), DecodeUncompressedError> {
    let component_name = spec
        .role
        .channel_index()
        .map(uncompressed_channel_name)
        .unwrap_or("padded");
    let (sample_origin_x, sample_origin_y) = sample_origin;
    let (repeat_x, repeat_y) = repeat;

    for repeat_row in 0..repeat_y {
        let output_y = sample_origin_y
            .checked_add(repeat_row)
            .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                detail: format!(
                    "uncompressed {component_name} sample y overflow for origin ({sample_origin_x},{sample_origin_y})"
                ),
            })?;
        let row_offset =
            output_y
                .checked_mul(tile_region.image_width)
                .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                    detail: format!(
                        "uncompressed {component_name} row offset overflow for y={output_y} and image width {}",
                        tile_region.image_width
                    ),
                })?;
        for repeat_column in 0..repeat_x {
            let output_x = sample_origin_x
                .checked_add(repeat_column)
                .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                    detail: format!(
                        "uncompressed {component_name} sample x overflow for origin ({sample_origin_x},{sample_origin_y})"
                    ),
                })?;
            let pixel_index =
                row_offset
                    .checked_add(output_x)
                    .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                        detail: format!(
                            "uncompressed {component_name} pixel index overflow for ({output_x},{output_y})"
                        ),
                    })?;
            write_uncompressed_component_sample(channel_samples, spec, pixel_index, sample)?;
        }
    }

    Ok(())
}

fn decode_uncompressed_component_interleave(
    reader: &mut UncompressedBitReader<'_>,
    specs: &[UncompressedComponentDecodeSpec],
    tile_region: UncompressedDecodeTileRegion,
    params: UncompressedComponentDecodeParams,
    channel_samples: &mut [Option<Vec<u16>>; UNCOMPRESSED_CHANNEL_COUNT],
) -> Result<(), DecodeUncompressedError> {
    for spec in specs {
        let (subsample_x, subsample_y) =
            uncompressed_component_subsampling(spec.role, params.sampling_type)?;
        let component_name = spec
            .role
            .channel_index()
            .map(uncompressed_channel_name)
            .unwrap_or("padded");
        if !tile_region.width.is_multiple_of(subsample_x)
            || !tile_region.height.is_multiple_of(subsample_y)
        {
            return Err(DecodeUncompressedError::InvalidInput {
                detail: format!(
                    "{component_name} tile extent {}x{} is not divisible by subsampling {}x{}",
                    tile_region.width, tile_region.height, subsample_x, subsample_y
                ),
            });
        }
        let component_width = tile_region.width / subsample_x;
        let component_height = tile_region.height / subsample_y;
        for row in 0..component_height {
            reader.mark_row_start();
            for column in 0..component_width {
                let sample = read_uncompressed_component_sample(reader, *spec)?;
                let sample_origin_x = tile_region
                    .origin_x
                    .checked_add(column.checked_mul(subsample_x).ok_or_else(|| {
                        DecodeUncompressedError::InvalidInput {
                            detail: format!(
                                "uncompressed {component_name} sample x-origin overflow at tile origin ({},{}), row={row}, column={column}",
                                tile_region.origin_x, tile_region.origin_y
                            ),
                        }
                    })?)
                    .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                        detail: format!(
                            "uncompressed {component_name} sample x-origin overflow at tile origin ({},{}), row={row}, column={column}",
                            tile_region.origin_x, tile_region.origin_y
                        ),
                    })?;
                let sample_origin_y = tile_region
                    .origin_y
                    .checked_add(row.checked_mul(subsample_y).ok_or_else(|| {
                        DecodeUncompressedError::InvalidInput {
                            detail: format!(
                                "uncompressed {component_name} sample y-origin overflow at tile origin ({},{}), row={row}, column={column}",
                                tile_region.origin_x, tile_region.origin_y
                            ),
                        }
                    })?)
                    .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                        detail: format!(
                            "uncompressed {component_name} sample y-origin overflow at tile origin ({},{}), row={row}, column={column}",
                            tile_region.origin_x, tile_region.origin_y
                        ),
                    })?;
                write_uncompressed_component_sample_block(
                    channel_samples,
                    *spec,
                    tile_region,
                    (sample_origin_x, sample_origin_y),
                    (subsample_x, subsample_y),
                    sample,
                )?;
            }
            reader.handle_row_alignment(params.row_align_size)?;
        }
        if params.per_component_tile_alignment {
            reader.handle_tile_alignment(params.tile_align_size)?;
        }
    }

    Ok(())
}

fn uncompressed_complementary_chroma_spec(
    specs: &[UncompressedComponentDecodeSpec],
    role: UncompressedChannelRole,
) -> Result<UncompressedComponentDecodeSpec, DecodeUncompressedError> {
    let other_role = match role {
        UncompressedChannelRole::ChromaBlue => UncompressedChannelRole::ChromaRed,
        UncompressedChannelRole::ChromaRed => UncompressedChannelRole::ChromaBlue,
        _ => unreachable!(),
    };
    specs
        .iter()
        .copied()
        .find(|candidate| candidate.role == other_role)
        .ok_or_else(|| DecodeUncompressedError::InvalidInput {
            detail: "uncC mixed interleave is missing a complementary Cb/Cr channel".to_string(),
        })
}

fn decode_uncompressed_mixed_interleave(
    reader: &mut UncompressedBitReader<'_>,
    specs: &[UncompressedComponentDecodeSpec],
    tile_region: UncompressedDecodeTileRegion,
    sampling_type: u8,
    channel_samples: &mut [Option<Vec<u16>>; UNCOMPRESSED_CHANNEL_COUNT],
) -> Result<(), DecodeUncompressedError> {
    let mut decoded_chroma_pair = false;

    for spec in specs {
        match spec.role {
            UncompressedChannelRole::ChromaBlue | UncompressedChannelRole::ChromaRed => {
                if decoded_chroma_pair {
                    continue;
                }
                let other_spec = uncompressed_complementary_chroma_spec(specs, spec.role)?;

                let (subsample_x, subsample_y) =
                    uncompressed_component_subsampling(spec.role, sampling_type)?;
                let component_name = spec
                    .role
                    .channel_index()
                    .map(uncompressed_channel_name)
                    .unwrap_or("padded");
                if !tile_region.width.is_multiple_of(subsample_x)
                    || !tile_region.height.is_multiple_of(subsample_y)
                {
                    return Err(DecodeUncompressedError::InvalidInput {
                        detail: format!(
                            "{component_name} tile extent {}x{} is not divisible by subsampling {}x{}",
                            tile_region.width, tile_region.height, subsample_x, subsample_y
                        ),
                    });
                }
                let component_width = tile_region.width / subsample_x;
                let component_height = tile_region.height / subsample_y;

                for row in 0..component_height {
                    for column in 0..component_width {
                        let sample = read_uncompressed_component_sample(reader, *spec)?;
                        let other_sample = read_uncompressed_component_sample(reader, other_spec)?;
                        let sample_origin_x = tile_region
                            .origin_x
                            .checked_add(column.checked_mul(subsample_x).ok_or_else(|| {
                                DecodeUncompressedError::InvalidInput {
                                    detail: format!(
                                        "uncompressed {component_name} sample x-origin overflow at tile origin ({},{}), row={row}, column={column}",
                                        tile_region.origin_x, tile_region.origin_y
                                    ),
                                }
                            })?)
                            .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                                detail: format!(
                                    "uncompressed {component_name} sample x-origin overflow at tile origin ({},{}), row={row}, column={column}",
                                    tile_region.origin_x, tile_region.origin_y
                                ),
                            })?;
                        let sample_origin_y = tile_region
                            .origin_y
                            .checked_add(row.checked_mul(subsample_y).ok_or_else(|| {
                                DecodeUncompressedError::InvalidInput {
                                    detail: format!(
                                        "uncompressed {component_name} sample y-origin overflow at tile origin ({},{}), row={row}, column={column}",
                                        tile_region.origin_x, tile_region.origin_y
                                    ),
                                }
                            })?)
                            .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                                detail: format!(
                                    "uncompressed {component_name} sample y-origin overflow at tile origin ({},{}), row={row}, column={column}",
                                    tile_region.origin_x, tile_region.origin_y
                                ),
                            })?;

                        write_uncompressed_component_sample_block(
                            channel_samples,
                            *spec,
                            tile_region,
                            (sample_origin_x, sample_origin_y),
                            (subsample_x, subsample_y),
                            sample,
                        )?;
                        write_uncompressed_component_sample_block(
                            channel_samples,
                            other_spec,
                            tile_region,
                            (sample_origin_x, sample_origin_y),
                            (subsample_x, subsample_y),
                            other_sample,
                        )?;
                    }
                    reader.skip_to_byte_boundary();
                }

                decoded_chroma_pair = true;
            }
            _ => {
                let (subsample_x, subsample_y) =
                    uncompressed_component_subsampling(spec.role, sampling_type)?;
                let component_name = spec
                    .role
                    .channel_index()
                    .map(uncompressed_channel_name)
                    .unwrap_or("padded");
                if !tile_region.width.is_multiple_of(subsample_x)
                    || !tile_region.height.is_multiple_of(subsample_y)
                {
                    return Err(DecodeUncompressedError::InvalidInput {
                        detail: format!(
                            "{component_name} tile extent {}x{} is not divisible by subsampling {}x{}",
                            tile_region.width, tile_region.height, subsample_x, subsample_y
                        ),
                    });
                }
                let component_width = tile_region.width / subsample_x;
                let component_height = tile_region.height / subsample_y;
                for row in 0..component_height {
                    for column in 0..component_width {
                        let sample = read_uncompressed_component_sample(reader, *spec)?;
                        let sample_origin_x = tile_region
                            .origin_x
                            .checked_add(column.checked_mul(subsample_x).ok_or_else(|| {
                                DecodeUncompressedError::InvalidInput {
                                    detail: format!(
                                        "uncompressed {component_name} sample x-origin overflow at tile origin ({},{}), row={row}, column={column}",
                                        tile_region.origin_x, tile_region.origin_y
                                    ),
                                }
                            })?)
                            .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                                detail: format!(
                                    "uncompressed {component_name} sample x-origin overflow at tile origin ({},{}), row={row}, column={column}",
                                    tile_region.origin_x, tile_region.origin_y
                                ),
                            })?;
                        let sample_origin_y = tile_region
                            .origin_y
                            .checked_add(row.checked_mul(subsample_y).ok_or_else(|| {
                                DecodeUncompressedError::InvalidInput {
                                    detail: format!(
                                        "uncompressed {component_name} sample y-origin overflow at tile origin ({},{}), row={row}, column={column}",
                                        tile_region.origin_x, tile_region.origin_y
                                    ),
                                }
                            })?)
                            .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                                detail: format!(
                                    "uncompressed {component_name} sample y-origin overflow at tile origin ({},{}), row={row}, column={column}",
                                    tile_region.origin_x, tile_region.origin_y
                                ),
                            })?;
                        write_uncompressed_component_sample_block(
                            channel_samples,
                            *spec,
                            tile_region,
                            (sample_origin_x, sample_origin_y),
                            (subsample_x, subsample_y),
                            sample,
                        )?;
                    }
                    reader.skip_to_byte_boundary();
                }
            }
        }
    }

    if !decoded_chroma_pair {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: "uncC mixed interleave did not decode any Cb/Cr sample pairs".to_string(),
        });
    }

    Ok(())
}

fn decode_uncompressed_multi_y_interleave(
    reader: &mut UncompressedBitReader<'_>,
    specs: &[UncompressedComponentDecodeSpec],
    tile_region: UncompressedDecodeTileRegion,
    pixel_size: u32,
    row_align_size: u32,
    sampling_type: u8,
    channel_samples: &mut [Option<Vec<u16>>; UNCOMPRESSED_CHANNEL_COUNT],
) -> Result<(), DecodeUncompressedError> {
    let (subsample_x, subsample_y) = uncompressed_chroma_subsampling(sampling_type)?;
    if !tile_region.width.is_multiple_of(subsample_x)
        || !tile_region.height.is_multiple_of(subsample_y)
    {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: format!(
                "uncC multi-y interleave requires tile extent {}x{} to be divisible by {}x{}",
                tile_region.width, tile_region.height, subsample_x, subsample_y
            ),
        });
    }

    let groups_per_row = tile_region.width / subsample_x;
    let group_rows = tile_region.height / subsample_y;
    let expected_luma_per_group = subsample_x.checked_mul(subsample_y).ok_or_else(|| {
        DecodeUncompressedError::InvalidInput {
            detail: "uncC multi-y luma sample-count overflow".to_string(),
        }
    })?;

    for group_row in 0..group_rows {
        reader.mark_row_start();
        for group_column in 0..groups_per_row {
            reader.mark_pixel_start();

            let group_origin_x = tile_region
                .origin_x
                .checked_add(group_column.checked_mul(subsample_x).ok_or_else(|| {
                    DecodeUncompressedError::InvalidInput {
                        detail: format!(
                            "uncC multi-y group x-origin overflow at row={group_row}, column={group_column}"
                        ),
                    }
                })?)
                .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                    detail: format!(
                        "uncC multi-y group x-origin overflow at row={group_row}, column={group_column}"
                    ),
                })?;
            let group_origin_y = tile_region
                .origin_y
                .checked_add(group_row.checked_mul(subsample_y).ok_or_else(|| {
                    DecodeUncompressedError::InvalidInput {
                        detail: format!(
                            "uncC multi-y group y-origin overflow at row={group_row}, column={group_column}"
                        ),
                    }
                })?)
                .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                    detail: format!(
                        "uncC multi-y group y-origin overflow at row={group_row}, column={group_column}"
                    ),
                })?;

            let mut luma_sample_index = 0_usize;
            let mut saw_cb = false;
            let mut saw_cr = false;
            for spec in specs {
                let sample = read_uncompressed_component_sample(reader, *spec)?;
                match spec.role {
                    UncompressedChannelRole::Luma => {
                        if luma_sample_index >= expected_luma_per_group {
                            return Err(DecodeUncompressedError::InvalidInput {
                                detail: format!(
                                    "uncC multi-y group ({group_column},{group_row}) has more than {expected_luma_per_group} luma samples"
                                ),
                            });
                        }
                        let luma_x_offset = luma_sample_index % subsample_x;
                        let luma_y_offset = luma_sample_index / subsample_x;
                        let luma_origin_x = group_origin_x.checked_add(luma_x_offset).ok_or_else(
                            || DecodeUncompressedError::InvalidInput {
                                detail: format!(
                                    "uncC multi-y luma x-origin overflow at row={group_row}, column={group_column}"
                                ),
                            },
                        )?;
                        let luma_origin_y = group_origin_y.checked_add(luma_y_offset).ok_or_else(
                            || DecodeUncompressedError::InvalidInput {
                                detail: format!(
                                    "uncC multi-y luma y-origin overflow at row={group_row}, column={group_column}"
                                ),
                            },
                        )?;
                        write_uncompressed_component_sample_block(
                            channel_samples,
                            *spec,
                            tile_region,
                            (luma_origin_x, luma_origin_y),
                            (1, 1),
                            sample,
                        )?;
                        luma_sample_index += 1;
                    }
                    UncompressedChannelRole::ChromaBlue | UncompressedChannelRole::ChromaRed => {
                        write_uncompressed_component_sample_block(
                            channel_samples,
                            *spec,
                            tile_region,
                            (group_origin_x, group_origin_y),
                            (subsample_x, subsample_y),
                            sample,
                        )?;
                        if spec.role == UncompressedChannelRole::ChromaBlue {
                            saw_cb = true;
                        } else {
                            saw_cr = true;
                        }
                    }
                    UncompressedChannelRole::Padded => {}
                    _ => unreachable!(),
                }
            }

            if luma_sample_index != expected_luma_per_group || !saw_cb || !saw_cr {
                return Err(DecodeUncompressedError::InvalidInput {
                    detail: format!(
                        "uncC multi-y group ({group_column},{group_row}) does not provide the expected Y/Cb/Cr sample layout"
                    ),
                });
            }

            reader.handle_pixel_alignment(pixel_size)?;
        }
        reader.handle_row_alignment(row_align_size)?;
    }

    Ok(())
}

fn decode_uncompressed_tile_component_interleave(
    payload: &[u8],
    specs: &[UncompressedComponentDecodeSpec],
    tile_layout: UncompressedTileDecodeLayout,
    sampling_type: u8,
    channel_samples: &mut [Option<Vec<u16>>; UNCOMPRESSED_CHANNEL_COUNT],
) -> Result<(), DecodeUncompressedError> {
    let tile_count = uncompressed_tile_count(&tile_layout)?;
    let (component_tile_sizes, per_tile_size) = uncompressed_component_tile_sizes(
        specs,
        &tile_layout,
        tile_layout.tile_align_size,
        sampling_type,
    )?;

    let mut component_base_offsets = Vec::with_capacity(specs.len());
    let mut full_layout_size = 0_usize;
    for (component_index, component_tile_size) in component_tile_sizes.iter().copied().enumerate() {
        component_base_offsets.push(full_layout_size);
        let component_region_size = component_tile_size.checked_mul(tile_count).ok_or_else(|| {
            DecodeUncompressedError::InvalidInput {
                detail: format!(
                    "tile-component payload-size overflow for component {component_index} across {tile_count} tiles"
                ),
            }
        })?;
        full_layout_size = full_layout_size
            .checked_add(component_region_size)
            .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                detail: format!(
                    "tile-component payload-size overflow while accumulating component {component_index} region"
                ),
            })?;
    }

    if full_layout_size > payload.len() {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: format!(
                "tile-component payload is truncated: need {full_layout_size} bytes, have {} bytes",
                payload.len()
            ),
        });
    }

    let mut tile_payload_scratch = Vec::new();
    tile_payload_scratch
        .try_reserve_exact(per_tile_size)
        .map_err(|_| DecodeUncompressedError::ResourceLimit {
            detail: format!("tile-component scratch allocation of {per_tile_size} bytes failed"),
        })?;
    for tile_row in 0..tile_layout.tile_rows {
        let tile_origin_y = tile_row
            .checked_mul(tile_layout.tile_height)
            .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                detail: format!("uncompressed tile y-origin overflow for tile row {tile_row}"),
            })?;
        for tile_column in 0..tile_layout.tile_cols {
            let tile_origin_x =
                tile_column
                    .checked_mul(tile_layout.tile_width)
                    .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                        detail: format!(
                            "uncompressed tile x-origin overflow for tile column {tile_column}"
                        ),
                    })?;
            let tile_index = tile_row
                .checked_mul(tile_layout.tile_cols)
                .and_then(|index| index.checked_add(tile_column))
                .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                    detail: format!(
                        "uncompressed tile index overflow at row={tile_row}, column={tile_column}"
                    ),
                })?;

            tile_payload_scratch.clear();
            for (component_index, component_tile_size) in
                component_tile_sizes.iter().copied().enumerate()
            {
                let component_tile_offset = component_base_offsets[component_index]
                    .checked_add(component_tile_size.checked_mul(tile_index).ok_or_else(|| {
                        DecodeUncompressedError::InvalidInput {
                            detail: format!(
                                "tile-component offset overflow for component {component_index} tile index {tile_index}"
                            ),
                        }
                    })?)
                    .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                        detail: format!(
                            "tile-component base offset overflow for component {component_index} tile index {tile_index}"
                        ),
                    })?;
                let component_tile_end = component_tile_offset
                    .checked_add(component_tile_size)
                    .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                        detail: format!(
                            "tile-component range overflow for component {component_index} tile index {tile_index}"
                        ),
                    })?;
                if component_tile_end > payload.len() {
                    return Err(DecodeUncompressedError::InvalidInput {
                        detail: format!(
                            "tile-component payload is truncated for component {component_index} tile index {tile_index}: end offset {component_tile_end} exceeds payload size {}",
                            payload.len()
                        ),
                    });
                }
                tile_payload_scratch
                    .extend_from_slice(&payload[component_tile_offset..component_tile_end]);
            }

            let tile_region = UncompressedDecodeTileRegion {
                image_width: tile_layout.image_width,
                width: tile_layout.tile_width,
                height: tile_layout.tile_height,
                origin_x: tile_origin_x,
                origin_y: tile_origin_y,
            };
            let mut tile_reader = UncompressedBitReader::new(&tile_payload_scratch);
            decode_uncompressed_component_interleave(
                &mut tile_reader,
                specs,
                tile_region,
                UncompressedComponentDecodeParams {
                    row_align_size: tile_layout.row_align_size,
                    tile_align_size: tile_layout.tile_align_size,
                    sampling_type,
                    per_component_tile_alignment: true,
                },
                channel_samples,
            )?;
        }
    }

    Ok(())
}

fn uncompressed_component_sample_bits(
    spec: UncompressedComponentDecodeSpec,
) -> Result<usize, DecodeUncompressedError> {
    let mut bits_per_component = usize::from(spec.bit_depth);
    if spec.component_align_size != 0 {
        let component_bytes = bits_per_component.div_ceil(8);
        let aligned_component_bytes = align_up_uncompressed_bytes(
            component_bytes,
            u32::from(spec.component_align_size),
            "component",
        )?;
        bits_per_component = aligned_component_bytes.checked_mul(8).ok_or_else(|| {
            DecodeUncompressedError::InvalidInput {
                detail: "component bit-size overflow after alignment expansion".to_string(),
            }
        })?;
    }
    Ok(bits_per_component)
}

fn uncompressed_component_tile_size_bytes(
    spec: UncompressedComponentDecodeSpec,
    tile_width: usize,
    tile_height: usize,
    row_align_size: u32,
    tile_align_size: u32,
    sampling_type: u8,
) -> Result<usize, DecodeUncompressedError> {
    let (subsample_x, subsample_y) = uncompressed_component_subsampling(spec.role, sampling_type)?;
    let component_name = spec
        .role
        .channel_index()
        .map(uncompressed_channel_name)
        .unwrap_or("padded");
    if !tile_width.is_multiple_of(subsample_x) || !tile_height.is_multiple_of(subsample_y) {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: format!(
                "{component_name} tile extent {tile_width}x{tile_height} is not divisible by subsampling {subsample_x}x{subsample_y}"
            ),
        });
    }
    let component_tile_width = tile_width / subsample_x;
    let component_tile_height = tile_height / subsample_y;

    let bits_per_component = uncompressed_component_sample_bits(spec)?;

    let bits_per_row = bits_per_component
        .checked_mul(component_tile_width)
        .ok_or_else(|| DecodeUncompressedError::InvalidInput {
            detail: format!(
                "component row bit-size overflow for tile width {component_tile_width} and component bit-size {bits_per_component}"
            ),
        })?;
    let bytes_per_row =
        align_up_uncompressed_bytes(bits_per_row.div_ceil(8), row_align_size, "row")?;
    let bytes_per_tile =
        bytes_per_row
            .checked_mul(component_tile_height)
            .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                detail: format!(
                    "component tile byte-size overflow for {bytes_per_row} bytes/row and tile height {component_tile_height}"
                ),
            })?;
    align_up_uncompressed_bytes(bytes_per_tile, tile_align_size, "tile")
}

fn uncompressed_component_tile_sizes(
    specs: &[UncompressedComponentDecodeSpec],
    tile_layout: &UncompressedTileDecodeLayout,
    tile_align_size: u32,
    sampling_type: u8,
) -> Result<(Vec<usize>, usize), DecodeUncompressedError> {
    let mut component_tile_sizes = Vec::with_capacity(specs.len());
    let mut per_tile_size = 0_usize;
    for (component_index, spec) in specs.iter().copied().enumerate() {
        let component_tile_size = uncompressed_component_tile_size_bytes(
            spec,
            tile_layout.tile_width,
            tile_layout.tile_height,
            tile_layout.row_align_size,
            tile_align_size,
            sampling_type,
        )?;
        component_tile_sizes.push(component_tile_size);
        per_tile_size = per_tile_size
            .checked_add(component_tile_size)
            .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                detail: format!(
                    "tile-component payload-size overflow while accumulating component {component_index}"
                ),
            })?;
    }
    Ok((component_tile_sizes, per_tile_size))
}

fn uncompressed_tile_count(
    tile_layout: &UncompressedTileDecodeLayout,
) -> Result<usize, DecodeUncompressedError> {
    tile_layout
        .tile_rows
        .checked_mul(tile_layout.tile_cols)
        .ok_or_else(|| DecodeUncompressedError::InvalidInput {
            detail: format!(
                "uncompressed tile-count overflow for tile grid {}x{}",
                tile_layout.tile_cols, tile_layout.tile_rows
            ),
        })
}

fn align_up_uncompressed_bytes(
    value: usize,
    alignment: u32,
    target: &'static str,
) -> Result<usize, DecodeUncompressedError> {
    if alignment == 0 {
        return Ok(value);
    }
    let alignment =
        usize::try_from(alignment).map_err(|_| DecodeUncompressedError::InvalidInput {
            detail: format!("uncC {target} alignment {alignment} cannot be represented"),
        })?;
    let residual = value % alignment;
    if residual == 0 {
        return Ok(value);
    }
    value
        .checked_add(alignment - residual)
        .ok_or_else(|| DecodeUncompressedError::InvalidInput {
            detail: format!(
                "{target} alignment overflow while aligning {value} bytes to {alignment} bytes"
            ),
        })
}

fn uncompressed_size_overflow(subject: &str) -> DecodeUncompressedError {
    DecodeUncompressedError::InvalidInput {
        detail: format!("uncompressed {subject} size overflow"),
    }
}

fn uncompressed_payload_size_bytes(
    specs: &[UncompressedComponentDecodeSpec],
    sampling_type: u8,
    interleave_type: u8,
    tile_layout: &UncompressedTileDecodeLayout,
    pixel_size: u32,
) -> Result<usize, DecodeUncompressedError> {
    let tile_bytes = match interleave_type {
        UNCOMPRESSED_INTERLEAVE_PIXEL | UNCOMPRESSED_INTERLEAVE_MULTI_Y => {
            uncompressed_pixel_group_tile_size_bytes(specs, sampling_type, tile_layout, pixel_size)?
        }
        UNCOMPRESSED_INTERLEAVE_MIXED => {
            uncompressed_mixed_tile_size_bytes(specs, sampling_type, tile_layout)?
        }
        UNCOMPRESSED_INTERLEAVE_TILE_COMPONENT => {
            let (_, per_tile_bytes) = uncompressed_component_tile_sizes(
                specs,
                tile_layout,
                tile_layout.tile_align_size,
                sampling_type,
            )?;
            per_tile_bytes
        }
        _ => {
            let (_, per_tile_bytes) =
                uncompressed_component_tile_sizes(specs, tile_layout, 0, sampling_type)?;
            align_up_uncompressed_bytes(per_tile_bytes, tile_layout.tile_align_size, "tile")?
        }
    };
    tile_bytes
        .checked_mul(uncompressed_tile_count(tile_layout)?)
        .ok_or_else(|| uncompressed_size_overflow("payload"))
}

fn uncompressed_pixel_group_tile_size_bytes(
    specs: &[UncompressedComponentDecodeSpec],
    sampling_type: u8,
    tile_layout: &UncompressedTileDecodeLayout,
    pixel_size: u32,
) -> Result<usize, DecodeUncompressedError> {
    let (subsample_x, _) = uncompressed_chroma_subsampling(sampling_type)?;
    let groups_per_row = tile_layout.tile_width / subsample_x;
    let row_bits = uncompressed_group_run_bits(specs, groups_per_row)?;
    let row_bytes = if pixel_size == 0 {
        row_bits.div_ceil(8)
    } else {
        usize::try_from(pixel_size)
            .ok()
            .and_then(|pixel_bytes| pixel_bytes.checked_mul(groups_per_row))
            .ok_or_else(|| uncompressed_size_overflow("pixel-group row"))?
    };
    let aligned_row_bytes =
        align_up_uncompressed_bytes(row_bytes, tile_layout.row_align_size, "row")?;
    let tile_bytes = aligned_row_bytes
        .checked_mul(tile_layout.tile_height)
        .ok_or_else(|| uncompressed_size_overflow("pixel-group tile"))?;
    align_up_uncompressed_bytes(tile_bytes, tile_layout.tile_align_size, "tile")
}

fn uncompressed_mixed_tile_size_bytes(
    specs: &[UncompressedComponentDecodeSpec],
    sampling_type: u8,
    tile_layout: &UncompressedTileDecodeLayout,
) -> Result<usize, DecodeUncompressedError> {
    let mut tile_bytes = 0_usize;
    let mut chroma_pair_counted = false;
    for spec in specs {
        let is_chroma = matches!(
            spec.role,
            UncompressedChannelRole::ChromaBlue | UncompressedChannelRole::ChromaRed
        );
        if is_chroma && chroma_pair_counted {
            continue;
        }
        let chroma_pair;
        let group = if is_chroma {
            chroma_pair_counted = true;
            chroma_pair = [
                *spec,
                uncompressed_complementary_chroma_spec(specs, spec.role)?,
            ];
            &chroma_pair[..]
        } else {
            std::slice::from_ref(spec)
        };
        let (subsample_x, subsample_y) =
            uncompressed_component_subsampling(spec.role, sampling_type)?;
        let row_bits = uncompressed_group_run_bits(group, tile_layout.tile_width / subsample_x)?;
        tile_bytes = row_bits
            .div_ceil(8)
            .checked_mul(tile_layout.tile_height / subsample_y)
            .and_then(|bytes| tile_bytes.checked_add(bytes))
            .ok_or_else(|| uncompressed_size_overflow("mixed tile"))?;
    }
    align_up_uncompressed_bytes(tile_bytes, tile_layout.tile_align_size, "tile")
}

fn uncompressed_group_run_bits(
    group: &[UncompressedComponentDecodeSpec],
    group_count: usize,
) -> Result<usize, DecodeUncompressedError> {
    let Some(following_groups) = group_count.checked_sub(1) else {
        return Ok(0);
    };
    let first_group_bits = uncompressed_group_end_bit(group, 0)?;
    let start_bit = first_group_bits % 8;
    let following_group_bits = uncompressed_group_end_bit(group, start_bit)? - start_bit;
    following_group_bits
        .checked_mul(following_groups)
        .and_then(|bits| bits.checked_add(first_group_bits))
        .ok_or_else(|| uncompressed_size_overflow("group run"))
}

fn uncompressed_group_end_bit(
    group: &[UncompressedComponentDecodeSpec],
    start_bit: usize,
) -> Result<usize, DecodeUncompressedError> {
    let mut bit = start_bit;
    for spec in group {
        if spec.component_align_size != 0 {
            bit = bit.next_multiple_of(8);
        }
        bit = bit
            .checked_add(uncompressed_component_sample_bits(*spec)?)
            .ok_or_else(|| uncompressed_size_overflow("group"))?;
    }
    Ok(bit)
}

fn decode_uncompressed_pixel_interleave(
    reader: &mut UncompressedBitReader<'_>,
    specs: &[UncompressedComponentDecodeSpec],
    tile_region: UncompressedDecodeTileRegion,
    pixel_size: u32,
    row_align_size: u32,
    channel_samples: &mut [Option<Vec<u16>>; UNCOMPRESSED_CHANNEL_COUNT],
) -> Result<(), DecodeUncompressedError> {
    for row in 0..tile_region.height {
        reader.mark_row_start();
        for column in 0..tile_region.width {
            reader.mark_pixel_start();
            for spec in specs {
                let sample = read_uncompressed_component_sample(reader, *spec)?;
                let pixel_index = tile_region
                    .origin_y
                    .checked_add(row)
                    .and_then(|y| y.checked_mul(tile_region.image_width))
                    .and_then(|offset| {
                        tile_region
                            .origin_x
                            .checked_add(column)
                            .and_then(|x| offset.checked_add(x))
                    })
                    .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                        detail: format!(
                            "uncompressed pixel-interleave pixel index overflow at tile origin ({},{}), row={row}, column={column}",
                            tile_region.origin_x, tile_region.origin_y,
                        ),
                    })?;
                write_uncompressed_component_sample(channel_samples, *spec, pixel_index, sample)?;
            }
            reader.handle_pixel_alignment(pixel_size)?;
        }
        reader.handle_row_alignment(row_align_size)?;
    }

    Ok(())
}

fn decode_uncompressed_row_interleave(
    reader: &mut UncompressedBitReader<'_>,
    specs: &[UncompressedComponentDecodeSpec],
    tile_region: UncompressedDecodeTileRegion,
    row_align_size: u32,
    channel_samples: &mut [Option<Vec<u16>>; UNCOMPRESSED_CHANNEL_COUNT],
) -> Result<(), DecodeUncompressedError> {
    for row in 0..tile_region.height {
        for spec in specs {
            reader.mark_row_start();
            for column in 0..tile_region.width {
                let sample = read_uncompressed_component_sample(reader, *spec)?;
                let pixel_index = tile_region
                    .origin_y
                    .checked_add(row)
                    .and_then(|y| y.checked_mul(tile_region.image_width))
                    .and_then(|offset| {
                        tile_region
                            .origin_x
                            .checked_add(column)
                            .and_then(|x| offset.checked_add(x))
                    })
                    .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                        detail: format!(
                            "uncompressed row-interleave pixel index overflow at tile origin ({},{}), row={row}, column={column}",
                            tile_region.origin_x, tile_region.origin_y,
                        ),
                    })?;
                write_uncompressed_component_sample(channel_samples, *spec, pixel_index, sample)?;
            }
            reader.handle_row_alignment(row_align_size)?;
        }
    }

    Ok(())
}

fn read_uncompressed_component_sample(
    reader: &mut UncompressedBitReader<'_>,
    spec: UncompressedComponentDecodeSpec,
) -> Result<u16, DecodeUncompressedError> {
    if spec.component_align_size != 0 {
        let alignment_bits = usize::from(spec.component_align_size)
            .checked_mul(8)
            .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                detail: format!(
                    "component_align_size {} overflows bit calculations",
                    spec.component_align_size
                ),
            })?;
        if alignment_bits < usize::from(spec.bit_depth) {
            return Err(DecodeUncompressedError::InvalidInput {
                detail: format!(
                    "component_align_size {} bytes is too small for {}-bit sample",
                    spec.component_align_size, spec.bit_depth
                ),
            });
        }
        reader.skip_to_byte_boundary();
        reader.skip_bits(alignment_bits - usize::from(spec.bit_depth))?;
    }
    reader.read_bits(usize::from(spec.bit_depth))
}

fn write_uncompressed_component_sample(
    channel_samples: &mut [Option<Vec<u16>>; UNCOMPRESSED_CHANNEL_COUNT],
    spec: UncompressedComponentDecodeSpec,
    pixel_index: usize,
    sample: u16,
) -> Result<(), DecodeUncompressedError> {
    let Some(channel_index) = spec.role.channel_index() else {
        return Ok(());
    };
    let samples = channel_samples[channel_index].as_mut().ok_or_else(|| {
        DecodeUncompressedError::InvalidInput {
            detail: format!(
                "decoded channel buffer for {} was not initialized",
                uncompressed_channel_name(channel_index)
            ),
        }
    })?;
    if pixel_index >= samples.len() {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: format!(
                "decoded sample index {pixel_index} exceeds {} channel length {}",
                uncompressed_channel_name(channel_index),
                samples.len()
            ),
        });
    }
    samples[pixel_index] = sample;
    Ok(())
}

fn uncompressed_role_from_component_type(
    component_type: u16,
) -> Result<UncompressedChannelRole, DecodeUncompressedError> {
    match component_type {
        UNCOMPRESSED_COMPONENT_TYPE_MONOCHROME => Ok(UncompressedChannelRole::Monochrome),
        UNCOMPRESSED_COMPONENT_TYPE_LUMA => Ok(UncompressedChannelRole::Luma),
        UNCOMPRESSED_COMPONENT_TYPE_CB => Ok(UncompressedChannelRole::ChromaBlue),
        UNCOMPRESSED_COMPONENT_TYPE_CR => Ok(UncompressedChannelRole::ChromaRed),
        UNCOMPRESSED_COMPONENT_TYPE_RED => Ok(UncompressedChannelRole::Red),
        UNCOMPRESSED_COMPONENT_TYPE_GREEN => Ok(UncompressedChannelRole::Green),
        UNCOMPRESSED_COMPONENT_TYPE_BLUE => Ok(UncompressedChannelRole::Blue),
        UNCOMPRESSED_COMPONENT_TYPE_ALPHA => Ok(UncompressedChannelRole::Alpha),
        UNCOMPRESSED_COMPONENT_TYPE_PADDED => Ok(UncompressedChannelRole::Padded),
        _ => Err(DecodeUncompressedError::UnsupportedFeature {
            detail: format!(
                "unsupported uncompressed component_type {component_type}; baseline currently supports monochrome/Y/Cb/Cr/R/G/B/alpha/padded"
            ),
        }),
    }
}

fn select_uncompressed_output_bit_depth(
    has_channel: &[bool; UNCOMPRESSED_CHANNEL_COUNT],
    channel_bit_depths: &[u8; UNCOMPRESSED_CHANNEL_COUNT],
) -> Result<u8, DecodeUncompressedError> {
    let mut min_bit_depth = u8::MAX;
    let mut max_bit_depth = 0_u8;
    let mut has_any_channel = false;

    for (is_present, bit_depth) in has_channel.iter().zip(channel_bit_depths.iter().copied()) {
        if !*is_present {
            continue;
        }
        if bit_depth == 0 || bit_depth > 16 {
            return Err(DecodeUncompressedError::InvalidInput {
                detail: format!("invalid uncompressed channel bit depth {bit_depth}"),
            });
        }
        has_any_channel = true;
        min_bit_depth = min_bit_depth.min(bit_depth);
        max_bit_depth = max_bit_depth.max(bit_depth);
    }

    if !has_any_channel {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: "uncompressed primary item has zero output bit depth".to_string(),
        });
    }

    if min_bit_depth == max_bit_depth {
        return Ok(max_bit_depth);
    }

    if max_bit_depth <= 8 { Ok(8) } else { Ok(16) }
}

#[cfg(feature = "image-integration")]
fn uncompressed_output_bit_depth_from_properties(
    properties: &isobmff::UncompressedPrimaryItemProperties,
) -> Result<u8, DecodeUncompressedError> {
    let (component_specs, _sampling_type, interleave_type) =
        uncompressed_component_layout_from_properties(properties)?;
    let channel_map = resolve_uncompressed_channel_map(&component_specs, interleave_type)?;
    select_uncompressed_output_bit_depth(&channel_map.has_channel, &channel_map.channel_bit_depths)
}

fn max_sample_for_bit_depth(bit_depth: u8) -> Result<u16, DecodeUncompressedError> {
    if bit_depth == 0 || bit_depth > 16 {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: format!("invalid uncompressed output bit depth {bit_depth}"),
        });
    }

    let max = (1_u32 << bit_depth) - 1;
    u16::try_from(max).map_err(|_| DecodeUncompressedError::InvalidInput {
        detail: format!(
            "uncompressed output bit depth {bit_depth} exceeds 16-bit PNG conversion range"
        ),
    })
}

fn scale_uncompressed_sample_bit_depth(
    sample: u16,
    source_bit_depth: u8,
    target_bit_depth: u8,
    channel_name: &'static str,
) -> Result<u16, DecodeUncompressedError> {
    if source_bit_depth == target_bit_depth {
        return Ok(sample);
    }
    if source_bit_depth == 0
        || source_bit_depth > 16
        || target_bit_depth == 0
        || target_bit_depth > 16
    {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: format!(
                "cannot scale {channel_name} sample between invalid bit depths {source_bit_depth}->{target_bit_depth}"
            ),
        });
    }

    let source_max = (1_u32 << source_bit_depth) - 1;
    let sample_u32 = u32::from(sample);
    if sample_u32 > source_max {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: format!(
                "{channel_name} sample {sample} exceeds source bit depth {source_bit_depth}"
            ),
        });
    }
    if source_bit_depth < target_bit_depth {
        let source_bits = u32::from(source_bit_depth);
        let target_bits = u32::from(target_bit_depth);
        let mut expanded = sample_u32;
        let mut produced_bits = source_bits;
        while produced_bits < target_bits {
            expanded = (expanded << source_bits) | sample_u32;
            produced_bits += source_bits;
        }
        if produced_bits > target_bits {
            expanded >>= produced_bits - target_bits;
        }
        return u16::try_from(expanded).map_err(|_| DecodeUncompressedError::InvalidInput {
            detail: format!(
                "scaled {channel_name} sample overflow while expanding {source_bit_depth}-bit to {target_bit_depth}-bit"
            ),
        });
    }

    let target_max = (1_u32 << target_bit_depth) - 1;
    let scaled = (u32::from(sample)
        .saturating_mul(target_max)
        .saturating_add(source_max / 2))
        / source_max;
    u16::try_from(scaled).map_err(|_| DecodeUncompressedError::InvalidInput {
        detail: format!(
            "scaled {channel_name} sample overflow while converting {source_bit_depth}-bit to {target_bit_depth}-bit"
        ),
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct GenericCompressedUnit {
    offset: u64,
    size: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PrimaryUncompressedGenericCompressionConfig {
    compression_type: [u8; 4],
    compressed_unit_type: u8,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PrimaryUncompressedGenericCompression {
    config: PrimaryUncompressedGenericCompressionConfig,
    units: Vec<GenericCompressedUnit>,
}

fn maybe_decode_primary_uncompressed_generic_compression_payload<'a>(
    item_id: u32,
    generic_compression_properties: &isobmff::UncompressedGenericCompressionProperties,
    payload: &'a [u8],
    limits: impl FnOnce() -> Result<GenericCompressionLimits, DecodeUncompressedError>,
) -> Result<Cow<'a, [u8]>, DecodeUncompressedError> {
    let Some(generic_compression) =
        parse_primary_uncompressed_generic_compression(item_id, generic_compression_properties)?
    else {
        return Ok(Cow::Borrowed(payload));
    };

    let compressed_unit_type = generic_compression.config.compressed_unit_type;
    if compressed_unit_type == GENERIC_COMPRESSED_UNIT_IMAGE_PIXEL {
        return Err(DecodeUncompressedError::UnsupportedFeature {
            detail: "unsupported cmpC compressed_unit_type 4 (image-pixel) for generic-compressed uncompressed (`unci`) payload"
                .to_string(),
        });
    }
    if !matches!(
        compressed_unit_type,
        GENERIC_COMPRESSED_UNIT_FULL_ITEM
            | GENERIC_COMPRESSED_UNIT_IMAGE
            | GENERIC_COMPRESSED_UNIT_IMAGE_TILE
            | GENERIC_COMPRESSED_UNIT_IMAGE_ROW
    ) {
        return Err(DecodeUncompressedError::UnsupportedFeature {
            detail: format!(
                "unsupported cmpC compressed_unit_type {compressed_unit_type} for generic-compressed uncompressed (`unci`) payload"
            ),
        });
    }
    if matches!(
        compressed_unit_type,
        GENERIC_COMPRESSED_UNIT_IMAGE_TILE | GENERIC_COMPRESSED_UNIT_IMAGE_ROW
    ) && generic_compression.units.is_empty()
    {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: format!(
                "cmpC compressed_unit_type {compressed_unit_type} requires associated icef unit entries"
            ),
        });
    }

    let codec = match generic_compression.config.compression_type {
        GENERIC_COMPRESSION_TYPE_BROTLI => GenericCompressionCodec::Brotli,
        GENERIC_COMPRESSION_TYPE_ZLIB => GenericCompressionCodec::Zlib,
        GENERIC_COMPRESSION_TYPE_DEFLATE => GenericCompressionCodec::Deflate,
        unsupported => {
            return Err(DecodeUncompressedError::UnsupportedFeature {
                detail: format!(
                    "unsupported cmpC compression_type {} for generic-compressed uncompressed (`unci`) payload",
                    String::from_utf8_lossy(&unsupported)
                ),
            });
        }
    };
    let limits = limits()?;

    let fallback_size =
        u64::try_from(payload.len()).map_err(|_| DecodeUncompressedError::InvalidInput {
            detail: format!(
                "generic-compressed payload length {} cannot be represented as u64",
                payload.len()
            ),
        })?;
    let units: Cow<'_, [GenericCompressedUnit]> = if generic_compression.units.is_empty() {
        Cow::Owned(vec![GenericCompressedUnit {
            offset: 0,
            size: fallback_size,
        }])
    } else {
        Cow::Borrowed(&generic_compression.units)
    };

    if units.len() > limits.max_units {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: format!(
                "generic-compressed payload declares {} units, exceeding the {}-unit limit",
                units.len(),
                limits.max_units
            ),
        });
    }

    let mut decompressed = Vec::new();
    let initial_capacity = limits
        .max_total_bytes
        .min((payload.len().saturating_mul(4)).max(1024 * 1024));
    decompressed
        .try_reserve_exact(initial_capacity)
        .map_err(|_| DecodeUncompressedError::ResourceLimit {
            detail: format!(
                "generic-compressed payload allocation of the {initial_capacity}-byte initial reserve failed"
            ),
        })?;
    for (unit_index, unit) in units.iter().enumerate() {
        let start = usize::try_from(unit.offset).map_err(|_| {
            DecodeUncompressedError::InvalidInput {
                detail: format!(
                    "generic-compressed unit {unit_index} offset {} cannot be represented on this platform",
                    unit.offset
                ),
            }
        })?;
        let size = usize::try_from(unit.size).map_err(|_| {
            DecodeUncompressedError::InvalidInput {
                detail: format!(
                    "generic-compressed unit {unit_index} size {} cannot be represented on this platform",
                    unit.size
                ),
            }
        })?;
        let end = start
            .checked_add(size)
            .ok_or_else(|| DecodeUncompressedError::InvalidInput {
                detail: format!(
                    "generic-compressed unit {unit_index} range overflow for offset {} and size {}",
                    unit.offset, unit.size
                ),
            })?;
        if end > payload.len() {
            let unit_end = unit.offset.saturating_add(unit.size);
            return Err(DecodeUncompressedError::InvalidInput {
                detail: format!(
                    "generic-compressed unit {unit_index} range {}..{} exceeds payload size {}",
                    unit.offset,
                    unit_end,
                    payload.len()
                ),
            });
        }

        let unit_payload = &payload[start..end];
        decompress_generic_compressed_unit_into(
            codec,
            unit_payload,
            unit_index,
            &mut decompressed,
            limits.max_total_bytes,
        )?;
    }

    Ok(Cow::Owned(decompressed))
}

fn parse_primary_uncompressed_generic_compression(
    item_id: u32,
    generic_compression_properties: &isobmff::UncompressedGenericCompressionProperties,
) -> Result<Option<PrimaryUncompressedGenericCompression>, DecodeUncompressedError> {
    if generic_compression_properties.cmpc.len() > 1 {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: format!("primary item_ID {item_id} has duplicate cmpC properties"),
        });
    }
    if generic_compression_properties.icef.len() > 1 {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: format!("primary item_ID {item_id} has duplicate icef properties"),
        });
    }

    let Some(cmpc_property) = generic_compression_properties.cmpc.first() else {
        return Ok(None);
    };
    let config =
        parse_primary_uncompressed_cmpc_property(cmpc_property.offset, &cmpc_property.payload)?;
    let icef = generic_compression_properties
        .icef
        .first()
        .map(|property| {
            parse_primary_uncompressed_icef_property(property.offset, &property.payload)
        })
        .transpose()?;

    Ok(Some(PrimaryUncompressedGenericCompression {
        config,
        units: icef.unwrap_or_default(),
    }))
}

fn parse_primary_uncompressed_cmpc_property(
    property_offset: u64,
    payload: &[u8],
) -> Result<PrimaryUncompressedGenericCompressionConfig, DecodeUncompressedError> {
    if payload.len() < 9 {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: format!(
                "cmpC payload too small at offset {} (available: {}, required: 9)",
                property_offset,
                payload.len()
            ),
        });
    }
    let version = payload[0];
    if version != 0 {
        return Err(DecodeUncompressedError::UnsupportedFeature {
            detail: format!(
                "unsupported cmpC full box version {version} at offset {}",
                property_offset
            ),
        });
    }

    let compression_type = [payload[4], payload[5], payload[6], payload[7]];
    let compressed_unit_type = payload[8];
    if compressed_unit_type > GENERIC_COMPRESSED_UNIT_IMAGE_PIXEL {
        return Err(DecodeUncompressedError::UnsupportedFeature {
            detail: format!(
                "unsupported cmpC compressed_unit_type {compressed_unit_type} at offset {}",
                property_offset
            ),
        });
    }

    Ok(PrimaryUncompressedGenericCompressionConfig {
        compression_type,
        compressed_unit_type,
    })
}

fn parse_primary_uncompressed_icef_property(
    property_offset: u64,
    payload: &[u8],
) -> Result<Vec<GenericCompressedUnit>, DecodeUncompressedError> {
    if payload.len() < 9 {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: format!(
                "icef payload too small at offset {} (available: {}, required: 9)",
                property_offset,
                payload.len()
            ),
        });
    }

    let version = payload[0];
    if version != 0 {
        return Err(DecodeUncompressedError::UnsupportedFeature {
            detail: format!(
                "unsupported icef full box version {version} at offset {}",
                property_offset
            ),
        });
    }

    let codes = payload[4];
    let unit_offset_code = usize::from((codes & 0b1110_0000) >> 5);
    let unit_size_code = usize::from((codes & 0b0001_1100) >> 2);
    if unit_offset_code >= ICEF_OFFSET_BITS_TABLE.len() {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: format!(
                "unsupported icef unit_offset_code {unit_offset_code} at offset {}",
                property_offset
            ),
        });
    }
    if unit_size_code >= ICEF_SIZE_BITS_TABLE.len() {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: format!(
                "unsupported icef unit_size_code {unit_size_code} at offset {}",
                property_offset
            ),
        });
    }

    let unit_count = u32::from_be_bytes([payload[5], payload[6], payload[7], payload[8]]);
    let unit_count =
        usize::try_from(unit_count).map_err(|_| DecodeUncompressedError::InvalidInput {
            detail: format!(
                "icef unit_count {} at offset {} cannot be represented on this platform",
                unit_count, property_offset
            ),
        })?;
    let offset_bytes = usize::from(ICEF_OFFSET_BITS_TABLE[unit_offset_code] / 8);
    let size_bytes = usize::from(ICEF_SIZE_BITS_TABLE[unit_size_code] / 8);
    let entry_bytes = offset_bytes
        .checked_add(size_bytes)
        .ok_or_else(|| DecodeUncompressedError::InvalidInput {
            detail: format!(
                "icef entry byte-size overflow at offset {} for offset_code {unit_offset_code} and size_code {unit_size_code}",
                property_offset
            ),
        })?;
    let required = entry_bytes.checked_mul(unit_count).ok_or_else(|| {
        DecodeUncompressedError::InvalidInput {
            detail: format!(
                "icef table-size overflow at offset {} for unit_count {unit_count}",
                property_offset
            ),
        }
    })?;
    if payload.len().saturating_sub(9) < required {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: format!(
                "icef payload too small for {unit_count} unit entries at offset {} (available: {}, required: {})",
                property_offset,
                payload.len().saturating_sub(9),
                required
            ),
        });
    }

    let mut cursor = 9usize;
    let mut implied_offset = 0_u64;
    let mut units = Vec::with_capacity(unit_count);
    for unit_index in 0..unit_count {
        let offset = if offset_bytes == 0 {
            implied_offset
        } else {
            read_icef_uint(
                payload,
                &mut cursor,
                offset_bytes,
                property_offset,
                unit_index,
                "offset",
            )?
        };
        let size = read_icef_uint(
            payload,
            &mut cursor,
            size_bytes,
            property_offset,
            unit_index,
            "size",
        )?;
        implied_offset = implied_offset.checked_add(size).ok_or_else(|| {
            DecodeUncompressedError::InvalidInput {
                detail: format!(
                    "icef implied offset overflow while parsing unit {unit_index} at offset {}",
                    property_offset
                ),
            }
        })?;
        units.push(GenericCompressedUnit { offset, size });
    }

    Ok(units)
}

fn read_icef_uint(
    payload: &[u8],
    cursor: &mut usize,
    byte_count: usize,
    box_offset: u64,
    unit_index: usize,
    field_name: &'static str,
) -> Result<u64, DecodeUncompressedError> {
    let end = cursor
        .checked_add(byte_count)
        .ok_or_else(|| DecodeUncompressedError::InvalidInput {
            detail: format!(
                "icef {field_name} cursor overflow while parsing unit {unit_index} at offset {box_offset}"
            ),
        })?;
    if end > payload.len() {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: format!(
                "icef payload truncated while reading {field_name} for unit {unit_index} at offset {box_offset}"
            ),
        });
    }

    let mut value = 0_u64;
    for byte in &payload[*cursor..end] {
        value = (value << 8) | u64::from(*byte);
    }
    *cursor = end;
    Ok(value)
}

#[derive(Clone, Copy)]
struct GenericCompressionLimits {
    max_total_bytes: usize,
    max_units: usize,
}

const GENERIC_COMPRESSION_LIMITS: GenericCompressionLimits = GenericCompressionLimits {
    max_total_bytes: 1024 * 1024 * 1024,
    max_units: 65536,
};
const GENERIC_COMPRESSION_UNCONDITIONAL_LAYOUT_BYTES: usize = 16 * 1024 * 1024;
const GENERIC_COMPRESSION_MAX_LAYOUT_TO_SAMPLE_RATIO: usize = 8;
const GENERIC_COMPRESSION_READ_CHUNK_BYTES: usize = 64 * 1024;
const BROTLI_WINDOW_HEADER_MASK: u8 = 0x7F;
const BROTLI_LARGE_WINDOW_HEADER: u8 = 0x11;

fn generic_compression_limits_for_layout(
    layout_bytes: usize,
    sample_bits: u64,
) -> Result<GenericCompressionLimits, DecodeUncompressedError> {
    let sample_bytes = usize::try_from(sample_bits.div_ceil(8)).unwrap_or(usize::MAX);
    let limit = sample_bytes
        .saturating_mul(GENERIC_COMPRESSION_MAX_LAYOUT_TO_SAMPLE_RATIO)
        .clamp(
            GENERIC_COMPRESSION_UNCONDITIONAL_LAYOUT_BYTES,
            GENERIC_COMPRESSION_LIMITS.max_total_bytes,
        );
    if layout_bytes > limit {
        return Err(DecodeUncompressedError::ResourceLimit {
            detail: format!(
                "generic-compressed layout declares {layout_bytes} bytes for {sample_bytes} bytes of samples, exceeding the {limit}-byte limit"
            ),
        });
    }
    Ok(GenericCompressionLimits {
        max_total_bytes: layout_bytes,
        max_units: GENERIC_COMPRESSION_LIMITS.max_units,
    })
}

#[derive(Clone, Copy)]
enum GenericCompressionCodec {
    Brotli,
    Zlib,
    Deflate,
}

fn decompress_generic_compressed_unit_into(
    codec: GenericCompressionCodec,
    compressed_data: &[u8],
    unit_index: usize,
    output: &mut Vec<u8>,
    max_total_bytes: usize,
) -> Result<(), DecodeUncompressedError> {
    match codec {
        GenericCompressionCodec::Brotli => {
            if compressed_data
                .first()
                .is_some_and(|byte| byte & BROTLI_WINDOW_HEADER_MASK == BROTLI_LARGE_WINDOW_HEADER)
            {
                return Err(DecodeUncompressedError::UnsupportedFeature {
                    detail: format!(
                        "brotli generic-compressed unit {unit_index} uses the unsupported large-window extension"
                    ),
                });
            }
            read_unit_into_budget(
                BrotliDecompressor::new(compressed_data, 4096),
                unit_index,
                "brotli",
                output,
                max_total_bytes,
            )
        }
        GenericCompressionCodec::Zlib => read_unit_into_budget(
            ZlibDecoder::new(compressed_data),
            unit_index,
            "zlib",
            output,
            max_total_bytes,
        ),
        GenericCompressionCodec::Deflate => read_unit_into_budget(
            DeflateDecoder::new(compressed_data),
            unit_index,
            "deflate",
            output,
            max_total_bytes,
        ),
    }
}

fn read_unit_into_budget<R: Read>(
    mut decoder: R,
    unit_index: usize,
    codec: &str,
    output: &mut Vec<u8>,
    max_total_bytes: usize,
) -> Result<(), DecodeUncompressedError> {
    let decompress_error = |err: std::io::Error| DecodeUncompressedError::InvalidInput {
        detail: format!("failed to decompress {codec} generic-compressed unit {unit_index}: {err}"),
    };
    loop {
        let filled = output.len();
        let remaining = max_total_bytes.saturating_sub(filled);
        if remaining == 0 {
            let mut overflow_probe = [0_u8; 1];
            return match decoder
                .read(&mut overflow_probe)
                .map_err(decompress_error)?
            {
                0 => Ok(()),
                _ => Err(DecodeUncompressedError::InvalidInput {
                    detail: format!(
                        "{codec} generic-compressed unit {unit_index} decompresses to more than the {max_total_bytes}-byte output budget, exceeding the limit across units"
                    ),
                }),
            };
        }

        let chunk = remaining.min(GENERIC_COMPRESSION_READ_CHUNK_BYTES);
        if output.capacity() - filled < chunk {
            let capacity = output
                .capacity()
                .saturating_mul(2)
                .clamp(filled + chunk, max_total_bytes);
            output.try_reserve_exact(capacity - filled).map_err(|_| {
                DecodeUncompressedError::ResourceLimit {
                    detail: format!(
                        "{codec} generic-compressed unit {unit_index} output allocation of {capacity} bytes failed"
                    ),
                }
            })?;
        }
        output.resize(filled + chunk, 0);
        let read = decoder
            .read(&mut output[filled..])
            .map_err(decompress_error)?;
        output.truncate(filled + read);
        if read == 0 {
            return Ok(());
        }
    }
}

fn uncompressed_channel_name(channel_index: usize) -> &'static str {
    match channel_index {
        UNCOMPRESSED_CHANNEL_MONO => "monochrome",
        UNCOMPRESSED_CHANNEL_LUMA => "luma",
        UNCOMPRESSED_CHANNEL_CB => "Cb",
        UNCOMPRESSED_CHANNEL_CR => "Cr",
        UNCOMPRESSED_CHANNEL_RED => "red",
        UNCOMPRESSED_CHANNEL_GREEN => "green",
        UNCOMPRESSED_CHANNEL_BLUE => "blue",
        UNCOMPRESSED_CHANNEL_ALPHA => "alpha",
        _ => "unknown",
    }
}

type PrimaryHeicStreamDecodeContext = (
    Vec<u8>,
    DecodedHeicImageMetadata,
    Option<YCbCrRange>,
    Option<YCbCrMatrixCoefficients>,
);

fn parse_and_validate_heic_coded_item_preflight(
    input: &[u8],
    item_data: &isobmff::HeicPrimaryItemData,
) -> Result<isobmff::HeicPrimaryItemPreflightProperties, DecodeHeicError> {
    let properties = isobmff::parse_primary_heic_item_preflight_properties(input)?;
    if properties.item_id != item_data.item_id {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "primary item_ID mismatch between HEIC property parse ({}) and extracted payload ({})",
                properties.item_id, item_data.item_id
            ),
        });
    }
    Ok(properties)
}

fn decode_primary_heic_stream_and_metadata_from_coded_item_data(
    input: &[u8],
    item_data: &isobmff::HeicPrimaryItemData,
) -> Result<PrimaryHeicStreamDecodeContext, DecodeHeicError> {
    let properties = parse_and_validate_heic_coded_item_preflight(input, item_data)?;
    let ycbcr_range_override = ycbcr_range_override_from_primary_colr(&properties.colr);
    let ycbcr_matrix_override = ycbcr_matrix_override_from_primary_colr(&properties.colr);
    let stream = assemble_heic_hevc_stream_from_components(&properties.hvcc, &item_data.payload)?;
    let decoded = decode_hevc_stream_metadata_from_sps(&stream)?;
    validate_decoded_heic_geometry_against_ispe(
        &decoded,
        properties.ispe.width,
        properties.ispe.height,
    )?;
    Ok((stream, decoded, ycbcr_range_override, ycbcr_matrix_override))
}

fn decode_primary_heic_coded_item_to_image(
    input: &[u8],
    item_data: &isobmff::HeicPrimaryItemData,
) -> Result<DecodedHeicImage, DecodeHeicError> {
    let (mut decoded, colr) = decode_primary_heic_coded_item_before_colr(input, item_data)?;
    colr.apply(&mut decoded);
    Ok(decoded)
}

fn decode_primary_heic_coded_item_before_colr(
    input: &[u8],
    item_data: &isobmff::HeicPrimaryItemData,
) -> Result<(DecodedHeicImage, HeicColrOverride), DecodeHeicError> {
    let (stream, metadata, ycbcr_range, ycbcr_matrix) =
        decode_primary_heic_stream_and_metadata_from_coded_item_data(input, item_data)?;
    let decoded = decode_hevc_stream_to_image(&stream)?;
    validate_decoded_heic_image_against_metadata(&decoded, &metadata)?;
    Ok((
        decoded,
        HeicColrOverride {
            ycbcr_range,
            ycbcr_matrix,
        },
    ))
}

type HeicCodedItemWithAlpha = (
    DecodedHeicImage,
    HeicColrOverride,
    Option<HeicAuxiliaryAlphaPlane>,
);

fn decode_primary_heic_coded_item_with_alpha(
    input: &[u8],
    source: &mut Option<&mut dyn RandomAccessSource>,
    item_data: &isobmff::HeicPrimaryItemData,
    guardrails: &DecodeGuardrails,
) -> Result<HeicCodedItemWithAlpha, DecodeError> {
    let properties = parse_and_validate_heic_coded_item_preflight(input, item_data)?;
    geometry::preflight_hevc(&properties.hvcc, &item_data.payload, None, guardrails)?;
    let (decoded, colr) = decode_primary_heic_coded_item_before_colr(input, item_data)?;
    guardrails.enforce_pixel_count(decoded.width, decoded.height)?;
    let auxiliary_alpha = decode_primary_heic_auxiliary_alpha_plane_internal(
        input,
        source,
        decoded.width,
        decoded.height,
        guardrails,
    )?;
    Ok((decoded, colr, auxiliary_alpha))
}

fn decode_primary_heic_grid_auxiliary_alpha(
    input: &[u8],
    source: &mut Option<&mut dyn RandomAccessSource>,
    grid_data: &isobmff::HeicGridPrimaryItemData,
    guardrails: &DecodeGuardrails,
) -> Result<Option<HeicAuxiliaryAlphaPlane>, DecodeError> {
    geometry::preflight_grid(grid_data, guardrails)?;
    decode_primary_heic_auxiliary_alpha_plane_internal(
        input,
        source,
        grid_data.descriptor.output_width,
        grid_data.descriptor.output_height,
        guardrails,
    )
    .map_err(DecodeError::from)
}

fn decoded_heic_image_to_metadata(decoded: &DecodedHeicImage) -> DecodedHeicImageMetadata {
    DecodedHeicImageMetadata {
        width: decoded.width,
        height: decoded.height,
        bit_depth_luma: decoded.bit_depth_luma,
        bit_depth_chroma: decoded.bit_depth_chroma,
        layout: decoded.layout,
    }
}

fn decode_primary_heic_grid_to_image(
    grid_data: &isobmff::HeicGridPrimaryItemData,
) -> Result<DecodedHeicImage, DecodeHeicError> {
    if grid_data.descriptor.output_width == 0 || grid_data.descriptor.output_height == 0 {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "grid descriptor output dimensions must be non-zero, got {}x{}",
                grid_data.descriptor.output_width, grid_data.descriptor.output_height
            ),
        });
    }

    if grid_data.tiles.is_empty() {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "grid descriptor {}x{} has no decoded tiles",
                grid_data.descriptor.columns, grid_data.descriptor.rows
            ),
        });
    }

    let descriptor = &grid_data.descriptor;
    let rows = usize::from(descriptor.rows);
    let columns = usize::from(descriptor.columns);
    let expected_tiles =
        rows.checked_mul(columns)
            .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
                detail: format!(
                    "grid tile count overflow for {}x{} descriptor",
                    descriptor.columns, descriptor.rows
                ),
            })?;
    if grid_data.tiles.len() != expected_tiles {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "grid descriptor {}x{} expects {expected_tiles} tiles, got {}",
                descriptor.columns,
                descriptor.rows,
                grid_data.tiles.len()
            ),
        });
    }

    geometry::preflight_grid(grid_data, &DecodeGuardrails::default())
        .map_err(geometry::heic_error)?;
    let first_tile = decode_heic_grid_tile_to_image(&grid_data.tiles[0])?;
    assemble_decoded_heic_grid(grid_data, first_tile)
}

fn assemble_decoded_heic_grid(
    grid_data: &isobmff::HeicGridPrimaryItemData,
    first_tile: DecodedHeicImage,
) -> Result<DecodedHeicImage, DecodeHeicError> {
    let columns = usize::from(grid_data.descriptor.columns);
    let tile_width = first_tile.width;
    let tile_height = first_tile.height;
    let mut output = create_decoded_heic_grid_output(&grid_data.descriptor, &first_tile)?;

    for_each_decoded_heic_grid_tile(grid_data, first_tile, |tile_index, tile| {
        let row = tile_index / columns;
        let column = tile_index % columns;
        paste_decoded_heic_grid_tile(
            &tile,
            &mut output,
            tile_width,
            tile_height,
            row,
            column,
            tile_index,
        )
    })?;

    Ok(output)
}

#[cfg(feature = "parallel-grid")]
const MAX_GRID_TILE_DECODE_THREADS: usize = 8;
const GRID_TILE_DECODE_MEMORY_BUDGET: u64 = 64 * 1024 * 1024;

#[derive(Default)]
struct HeicGridTileStreamMemoryEstimate {
    normalized_stream_bytes: u64,
    rbsp_bytes: u64,
    emulation_prevention_position_bytes: u64,
    nal_count: u64,
}

impl HeicGridTileStreamMemoryEstimate {
    fn add_nal(&mut self, nal_unit: &[u8]) -> Result<(), DecodeHeicError> {
        let nal_size =
            u32::try_from(nal_unit.len()).map_err(|_| DecodeHeicError::NalUnitTooLarge {
                nal_size: nal_unit.len(),
            })?;
        self.normalized_stream_bytes = self
            .normalized_stream_bytes
            .saturating_add(u64::from(nal_size))
            .saturating_add(4);
        self.nal_count = self.nal_count.saturating_add(1);

        let Some(rbsp) = nal_unit.get(2..) else {
            return Ok(());
        };
        self.rbsp_bytes = self.rbsp_bytes.saturating_add(rbsp.len() as u64);

        let removed_bytes = count_hevc_emulation_prevention_bytes(rbsp);
        if removed_bytes > 0 {
            // `skipped_byte_positions` grows from an empty Vec<u32>. Twice
            // the populated size plus four elements covers its amortized
            // growth, including the initial small allocation.
            let position_capacity = removed_bytes.saturating_mul(2).saturating_add(4);
            self.emulation_prevention_position_bytes = self
                .emulation_prevention_position_bytes
                .saturating_add(position_capacity.saturating_mul(size_of::<u32>() as u64));
        }
        Ok(())
    }

    fn estimated_decoder_bytes(&self) -> u64 {
        // Stream assembly appends to a growing Vec, so allow up to twice its
        // populated length. Each parsed NAL then owns an RBSP Vec whose
        // requested capacity equals the transmitted payload length.
        let stream_and_rbsp_bytes = self
            .normalized_stream_bytes
            .saturating_mul(2)
            .saturating_add(self.rbsp_bytes);
        let backend_nal_metadata_bytes = conservative_vec_storage_bytes(
            self.nal_count,
            size_of::<heic_decoder::hevc::bitstream::NalUnit<'static>>(),
        );
        let length_prefixed_nal_metadata_bytes = conservative_vec_storage_bytes(
            self.nal_count,
            size_of::<LengthPrefixedHevcNalUnit<'static>>(),
        );

        stream_and_rbsp_bytes
            .saturating_add(self.emulation_prevention_position_bytes)
            .saturating_add(backend_nal_metadata_bytes)
            .saturating_add(length_prefixed_nal_metadata_bytes)
    }
}

fn conservative_vec_storage_bytes(element_count: u64, element_size: usize) -> u64 {
    if element_count == 0 {
        return 0;
    }
    element_count
        .saturating_mul(2)
        .saturating_add(4)
        .saturating_mul(element_size as u64)
}

fn count_hevc_emulation_prevention_bytes(bytes: &[u8]) -> u64 {
    let mut count = 0_u64;
    let mut cursor = 0_usize;
    while cursor < bytes.len() {
        if cursor + 2 < bytes.len()
            && bytes[cursor] == 0
            && bytes[cursor + 1] == 0
            && bytes[cursor + 2] == 3
        {
            count = count.saturating_add(1);
            cursor += 3;
        } else {
            cursor += 1;
        }
    }
    count
}

fn estimate_heic_grid_sps_decode_bytes(
    sps: &heic_decoder::hevc::params::Sps,
) -> Result<u64, DecodeHeicError> {
    let _ = hevc_metadata_from_sps(sps)?;
    let allocation_layout = heic_layout_from_sps_chroma_array_type(sps.chroma_format_idc)?;
    let working_bytes_per_pixel = match allocation_layout {
        HeicPixelLayout::Yuv400 => 4_u64,
        HeicPixelLayout::Yuv420 => 6,
        HeicPixelLayout::Yuv422 => 8,
        HeicPixelLayout::Yuv444 => 12,
    };
    Ok(u64::from(sps.pic_width_in_luma_samples)
        .saturating_mul(u64::from(sps.pic_height_in_luma_samples))
        .saturating_mul(working_bytes_per_pixel))
}

/// Raw SPS geometry is deliberately used here: a tile-level clean aperture
/// may make the final tile small, but the decoder must still materialize the
/// uncropped frame first.
#[cfg(feature = "parallel-grid")]
fn estimate_heic_grid_tile_decode_bytes(
    tile: &isobmff::HeicGridTileItemData,
) -> Result<u64, DecodeHeicError> {
    // The backend currently retains the last SPS it parses. Use the largest
    // allocation advertised by any SPS instead: this remains safe for files
    // carrying unused or in-stream replacement parameter sets and avoids
    // coupling the memory bound to the backend's SPS-selection details.
    let mut decoded_bytes = None::<u64>;
    let mut stream_memory = HeicGridTileStreamMemoryEstimate::default();
    walk_hevc_nals_from_hvcc_or_payload(&tile.hvcc, &tile.payload, |offset, nal_unit| {
        stream_memory.add_nal(nal_unit)?;
        let unit = LengthPrefixedHevcNalUnit {
            offset,
            bytes: nal_unit,
        };
        if unit.nal_unit_type() == Some(NALUnitType::SpsNut) {
            let sps = hevc_sps_from_nal(nal_unit, offset)?;
            let candidate_bytes = estimate_heic_grid_sps_decode_bytes(&sps)?;
            decoded_bytes = Some(decoded_bytes.unwrap_or_default().max(candidate_bytes));
        }
        Ok(false)
    })?;

    let decoded_bytes = decoded_bytes.ok_or(DecodeHeicError::MissingSpsNalUnit)?;
    Ok(decoded_bytes
        .saturating_add(stream_memory.estimated_decoder_bytes())
        .max(1))
}

#[cfg(feature = "parallel-grid")]
fn heic_grid_tile_decode_window(remaining_tiles: &[isobmff::HeicGridTileItemData]) -> usize {
    if remaining_tiles.len() <= 1 || cfg!(feature = "decoder-tracing") {
        return 1;
    }

    rayon::current_num_threads()
        .min(MAX_GRID_TILE_DECODE_THREADS)
        .min(remaining_tiles.len())
}

#[cfg(feature = "parallel-grid")]
enum HeicGridTileDecodeCompletion<T, E> {
    Decoded {
        tile_index: usize,
        result: Result<T, E>,
    },
    Panicked {
        tile_index: usize,
        payload: Box<dyn core::any::Any + Send>,
    },
}

/// Decode independent inputs concurrently while exposing their results only
/// in input order. A completed result retains its estimated memory permit
/// until `consume` returns, so active jobs plus out-of-order completions stay
/// within both bounds. An input that cannot be estimated drains earlier work
/// and is decoded on the caller thread, preserving malformed-input order.
#[cfg(feature = "parallel-grid")]
#[allow(clippy::too_many_arguments)]
fn for_each_ordered_bounded_parallel<I, T, D, E>(
    inputs: &[I],
    first_index: usize,
    max_in_flight: usize,
    memory_budget: u64,
    mut estimate: impl FnMut(&I) -> Option<u64>,
    decode: impl Fn(&I) -> Result<T, D> + Sync,
    consume: &mut impl FnMut(usize, T) -> Result<(), E>,
) -> Result<(), E>
where
    I: Sync,
    T: Send,
    D: Send,
    E: From<D>,
{
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::mpsc;

    if inputs.is_empty() {
        return Ok(());
    }

    let max_in_flight = max_in_flight.max(1).min(inputs.len());
    let memory_budget = memory_budget.max(1);
    let (sender, receiver) = mpsc::channel::<HeicGridTileDecodeCompletion<T, D>>();

    rayon::in_place_scope_fifo(|scope| {
        let mut next_to_schedule = 0_usize;
        let mut next_to_consume = 0_usize;
        let mut retained_estimates = VecDeque::<u64>::with_capacity(max_in_flight);
        let mut retained_estimated_bytes = 0_u64;
        let mut ready = BTreeMap::<usize, HeicGridTileDecodeCompletion<T, D>>::new();
        let mut next_estimate = None::<Option<u64>>;

        while next_to_consume < inputs.len() {
            while let Ok(completion) = receiver.try_recv() {
                let tile_index = match &completion {
                    HeicGridTileDecodeCompletion::Decoded { tile_index, .. }
                    | HeicGridTileDecodeCompletion::Panicked { tile_index, .. } => *tile_index,
                };
                ready.insert(tile_index, completion);
            }
            if let Some(completion) = ready.remove(&(first_index + next_to_consume)) {
                match completion {
                    HeicGridTileDecodeCompletion::Decoded { result, .. } => {
                        consume(first_index + next_to_consume, result.map_err(E::from)?)?;
                    }
                    HeicGridTileDecodeCompletion::Panicked { payload, .. } => {
                        std::panic::resume_unwind(payload);
                    }
                }
                let released_estimate = retained_estimates
                    .pop_front()
                    .expect("a completed grid tile must retain one memory estimate");
                retained_estimated_bytes =
                    retained_estimated_bytes.saturating_sub(released_estimate);
                next_to_consume += 1;
                continue;
            }

            // Fill only permits made available by ordered consumption. This
            // avoids a completed later tile allowing another allocation while
            // an earlier decoded tile is still retained.
            while next_to_schedule < inputs.len() && retained_estimates.len() < max_in_flight {
                let estimated_bytes =
                    next_estimate.get_or_insert_with(|| estimate(&inputs[next_to_schedule]));
                let Some(estimated_bytes) = *estimated_bytes else {
                    break;
                };
                let estimated_bytes = estimated_bytes.max(1);
                let next_estimated_bytes = retained_estimated_bytes.saturating_add(estimated_bytes);
                if !retained_estimates.is_empty() && next_estimated_bytes > memory_budget {
                    break;
                }

                let relative_index = next_to_schedule;
                let tile_index = first_index + relative_index;
                let input = &inputs[relative_index];
                let sender = sender.clone();
                let decode = &decode;
                scope.spawn_fifo(move |_| {
                    let completion =
                        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            decode(input)
                        })) {
                            Ok(result) => {
                                HeicGridTileDecodeCompletion::Decoded { tile_index, result }
                            }
                            Err(payload) => HeicGridTileDecodeCompletion::Panicked {
                                tile_index,
                                payload,
                            },
                        };
                    // A callback panic can drop the receiver while sibling
                    // workers finish. That is normal scope unwinding, not a
                    // second panic from the worker.
                    let _ = sender.send(completion);
                });

                retained_estimates.push_back(estimated_bytes);
                retained_estimated_bytes = next_estimated_bytes;
                next_to_schedule += 1;
                next_estimate = None;
            }

            if next_to_schedule == next_to_consume && retained_estimates.is_empty() {
                let tile_index = first_index + next_to_consume;
                let tile = decode(&inputs[next_to_consume]).map_err(E::from)?;
                consume(tile_index, tile)?;
                next_to_consume += 1;
                next_to_schedule += 1;
                next_estimate = None;
                continue;
            }

            let completion = receiver
                .recv()
                .expect("a scoped grid worker must report completion before exiting");
            let tile_index = match &completion {
                HeicGridTileDecodeCompletion::Decoded { tile_index, .. }
                | HeicGridTileDecodeCompletion::Panicked { tile_index, .. } => *tile_index,
            };
            ready.insert(tile_index, completion);
        }

        Ok(())
    })
}

fn for_each_decoded_heic_grid_tile<E>(
    grid_data: &isobmff::HeicGridPrimaryItemData,
    first_tile: DecodedHeicImage,
    mut consume: impl FnMut(usize, DecodedHeicImage) -> Result<(), E>,
) -> Result<(), E>
where
    E: From<DecodeHeicError>,
{
    let remaining_tiles = &grid_data.tiles[1..];

    consume(0, first_tile)?;

    if remaining_tiles.is_empty() {
        return Ok(());
    }

    #[cfg(feature = "parallel-grid")]
    {
        let window = heic_grid_tile_decode_window(remaining_tiles);
        if window > 1 {
            return for_each_ordered_bounded_parallel(
                remaining_tiles,
                1,
                window,
                GRID_TILE_DECODE_MEMORY_BUDGET,
                |tile| estimate_heic_grid_tile_decode_bytes(tile).ok(),
                decode_heic_grid_tile_to_image,
                &mut consume,
            );
        }

        for (offset, tile) in remaining_tiles.iter().enumerate() {
            consume(
                offset + 1,
                decode_heic_grid_tile_to_image(tile).map_err(E::from)?,
            )?;
        }
        Ok(())
    }

    #[cfg(not(feature = "parallel-grid"))]
    {
        for (offset, tile) in remaining_tiles.iter().enumerate() {
            consume(
                offset + 1,
                decode_heic_grid_tile_to_image(tile).map_err(E::from)?,
            )?;
        }
        Ok(())
    }
}

fn decode_heic_grid_tile_to_image(
    tile: &isobmff::HeicGridTileItemData,
) -> Result<DecodedHeicImage, DecodeHeicError> {
    let stream = assemble_heic_hevc_stream_from_components(&tile.hvcc, &tile.payload)?;
    let metadata = decode_hevc_stream_metadata_from_sps(&stream)?;
    let decoded = decode_hevc_stream_to_image(&stream)?;
    validate_decoded_heic_image_against_metadata(&decoded, &metadata)?;
    let mut decoded = apply_heic_grid_tile_transforms(decoded, &tile.transforms)?;
    HeicColrOverride::from_colr(&tile.colr).apply(&mut decoded);
    Ok(decoded)
}

fn create_decoded_heic_grid_output(
    descriptor: &isobmff::HeicGridDescriptor,
    first_tile: &DecodedHeicImage,
) -> Result<DecodedHeicImage, DecodeHeicError> {
    validate_decoded_heic_grid_first_tile(descriptor, first_tile)?;

    let mut output = DecodedHeicImage {
        width: descriptor.output_width,
        height: descriptor.output_height,
        bit_depth_luma: first_tile.bit_depth_luma,
        bit_depth_chroma: first_tile.bit_depth_chroma,
        layout: first_tile.layout,
        ycbcr_range: first_tile.ycbcr_range,
        ycbcr_matrix: first_tile.ycbcr_matrix,
        y_plane: HeicPlane {
            width: descriptor.output_width,
            height: descriptor.output_height,
            samples: vec![
                0_u16;
                heic_sample_count(
                    descriptor.output_width,
                    descriptor.output_height,
                    "grid output Y",
                )?
            ],
        },
        u_plane: None,
        v_plane: None,
    };

    if output.layout != HeicPixelLayout::Yuv400 {
        let (output_chroma_width, output_chroma_height) =
            heic_chroma_dimensions(output.width, output.height, output.layout);
        let chroma_sample_count =
            heic_sample_count(output_chroma_width, output_chroma_height, "grid output U/V")?;
        output.u_plane = Some(HeicPlane {
            width: output_chroma_width,
            height: output_chroma_height,
            samples: vec![0_u16; chroma_sample_count],
        });
        output.v_plane = Some(HeicPlane {
            width: output_chroma_width,
            height: output_chroma_height,
            samples: vec![0_u16; chroma_sample_count],
        });
    }

    Ok(output)
}

fn decode_primary_heic_grid_to_rgba_image(
    grid_data: &isobmff::HeicGridPrimaryItemData,
    transforms: &[isobmff::PrimaryItemTransformProperty],
    auxiliary_alpha: Option<&HeicAuxiliaryAlphaPlane>,
    icc_profile: Option<Vec<u8>>,
) -> Result<DecodedRgbaImage, DecodeError> {
    let descriptor = &grid_data.descriptor;
    validate_heic_grid_descriptor_and_tile_count(grid_data)?;

    let (first_tile, source_bit_depth) = decode_and_validate_heic_grid_first_tile(grid_data)?;
    if heic_grid_needs_canvas_for_transforms(grid_data, &first_tile, transforms) {
        return decoded_heic_to_rgba_image(
            assemble_decoded_heic_grid(grid_data, first_tile)?,
            HeicColrOverride::for_grid(grid_data),
            transforms,
            auxiliary_alpha,
            icc_profile,
        );
    }
    let reference = HeicGridTileReference::from_first_tile(&first_tile, &grid_data.colr);
    let (direct_orientation_transform, output_width, output_height) = if auxiliary_alpha.is_none() {
        heic_grid_rgba_orientation_and_output_dims(descriptor, transforms)?
    } else {
        (None, descriptor.output_width, descriptor.output_height)
    };

    if source_bit_depth <= 8 {
        finish_heic_grid_rgba_decode(
            grid_data,
            transforms,
            auxiliary_alpha,
            icc_profile,
            first_tile,
            &reference,
            source_bit_depth,
            direct_orientation_transform,
            output_width,
            output_height,
            convert_heic_to_rgba8_into,
            apply_auxiliary_alpha_to_rgba8,
            DecodedRgbaPixels::U8,
        )
    } else {
        finish_heic_grid_rgba_decode(
            grid_data,
            transforms,
            auxiliary_alpha,
            icc_profile,
            first_tile,
            &reference,
            source_bit_depth,
            direct_orientation_transform,
            output_width,
            output_height,
            convert_heic_to_rgba16_into,
            apply_auxiliary_alpha_to_rgba16,
            DecodedRgbaPixels::U16,
        )
    }
}

fn decode_primary_heic_grid_to_rgb8_image(
    grid_data: &isobmff::HeicGridPrimaryItemData,
    transforms: &[isobmff::PrimaryItemTransformProperty],
    icc_profile: Option<Vec<u8>>,
) -> Result<DecodedRgbImage, DecodeError> {
    validate_heic_grid_descriptor_and_tile_count(grid_data)?;
    let (first_tile, source_bit_depth) = decode_and_validate_heic_grid_first_tile(grid_data)?;
    if heic_grid_needs_canvas_for_transforms(grid_data, &first_tile, transforms) {
        return decoded_heic_to_rgb8_image(
            assemble_decoded_heic_grid(grid_data, first_tile)?,
            HeicColrOverride::for_grid(grid_data),
            transforms,
            icc_profile,
        );
    }
    let reference = HeicGridTileReference::from_first_tile(&first_tile, &grid_data.colr);
    let transform_plan = RgbaTransformPlan::from_primary_transforms(
        grid_data.descriptor.output_width,
        grid_data.descriptor.output_height,
        transforms,
    )?;
    let destination_width = usize::try_from(transform_plan.destination_width).map_err(|_| {
        DecodeHeicError::InvalidDecodedFrame {
            detail: "transformed RGB grid width cannot be represented".to_string(),
        }
    })?;
    let source_width = usize::try_from(grid_data.descriptor.output_width).map_err(|_| {
        DecodeHeicError::InvalidDecodedFrame {
            detail: "RGB grid source width cannot be represented".to_string(),
        }
    })?;
    let source_height = usize::try_from(grid_data.descriptor.output_height).map_err(|_| {
        DecodeHeicError::InvalidDecodedFrame {
            detail: "RGB grid source height cannot be represented".to_string(),
        }
    })?;
    let mut output = vec![
        0_u8;
        checked_interleaved_sample_count(
            transform_plan.destination_width,
            transform_plan.destination_height,
            3,
        )?
    ];

    if !heic_grid_tiles_cover_descriptor(&grid_data.descriptor, &reference) {
        let gap_pixel = heic_grid_gap_rgb8_pixel(&reference)?;
        for pixel in output.chunks_exact_mut(3) {
            pixel.copy_from_slice(&gap_pixel);
        }
    }

    let columns = usize::from(grid_data.descriptor.columns);
    let mut tile_pixels = Vec::new();
    for_each_decoded_heic_grid_tile(
        grid_data,
        first_tile,
        |tile_index, mut tile| -> Result<(), DecodeError> {
            validate_decoded_heic_grid_tile_reference(&tile, &reference, tile_index)?;
            tile.ycbcr_range = reference.conversion_ycbcr_range;
            tile.ycbcr_matrix = reference.conversion_ycbcr_matrix;
            convert_heic_to_rgb8_into(&tile, &mut tile_pixels)?;

            let tile_width =
                usize::try_from(tile.width).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
                    detail: format!("RGB grid tile width {} cannot be represented", tile.width),
                })?;
            let tile_height =
                usize::try_from(tile.height).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
                    detail: format!("RGB grid tile height {} cannot be represented", tile.height),
                })?;
            let expected_tile_samples = tile_width
                .checked_mul(tile_height)
                .and_then(|pixels| pixels.checked_mul(3))
                .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
                    detail: "RGB grid tile sample count overflow".to_string(),
                })?;
            if tile_pixels.len() != expected_tile_samples {
                return Err(DecodeHeicError::InvalidDecodedFrame {
                    detail: format!(
                        "RGB grid tile has {} samples, expected {expected_tile_samples}",
                        tile_pixels.len()
                    ),
                }
                .into());
            }

            let row = tile_index / columns;
            let column = tile_index % columns;
            let (x_origin, y_origin) =
                heic_grid_tile_origin(reference.tile_width, reference.tile_height, row, column)?;
            validate_heic_grid_tile_origin_alignment(reference.layout, x_origin, y_origin)?;
            let x_origin =
                usize::try_from(x_origin).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
                    detail: "RGB grid tile x-origin cannot be represented".to_string(),
                })?;
            let y_origin =
                usize::try_from(y_origin).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
                    detail: "RGB grid tile y-origin cannot be represented".to_string(),
                })?;

            for tile_y in 0..tile_height {
                let source_y = y_origin.checked_add(tile_y).ok_or_else(|| {
                    DecodeHeicError::InvalidDecodedFrame {
                        detail: "RGB grid tile y-coordinate overflow".to_string(),
                    }
                })?;
                if source_y >= source_height {
                    break;
                }
                for tile_x in 0..tile_width {
                    let source_x = x_origin.checked_add(tile_x).ok_or_else(|| {
                        DecodeHeicError::InvalidDecodedFrame {
                            detail: "RGB grid tile x-coordinate overflow".to_string(),
                        }
                    })?;
                    if source_x >= source_width {
                        break;
                    }
                    let Some((destination_x, destination_y)) =
                        transform_plan.map_source_pixel(source_x, source_y)?
                    else {
                        continue;
                    };
                    let source_sample = (tile_y * tile_width + tile_x) * 3;
                    let destination_sample =
                        (destination_y * destination_width + destination_x) * 3;
                    output[destination_sample..destination_sample + 3]
                        .copy_from_slice(&tile_pixels[source_sample..source_sample + 3]);
                }
            }

            Ok(())
        },
    )?;

    Ok(DecodedRgbImage {
        width: transform_plan.destination_width,
        height: transform_plan.destination_height,
        source_bit_depth,
        pixels: output,
        icc_profile,
    })
}

fn validate_heic_grid_descriptor_and_tile_count(
    grid_data: &isobmff::HeicGridPrimaryItemData,
) -> Result<(), DecodeHeicError> {
    let descriptor = &grid_data.descriptor;
    if descriptor.output_width == 0 || descriptor.output_height == 0 {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "grid descriptor output dimensions must be non-zero, got {}x{}",
                descriptor.output_width, descriptor.output_height
            ),
        });
    }

    let rows = usize::from(descriptor.rows);
    let columns = usize::from(descriptor.columns);
    let expected_tiles =
        rows.checked_mul(columns)
            .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
                detail: format!(
                    "grid tile count overflow for {}x{} descriptor",
                    descriptor.columns, descriptor.rows
                ),
            })?;
    if grid_data.tiles.len() != expected_tiles {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "grid descriptor {}x{} expects {expected_tiles} tiles, got {}",
                descriptor.columns,
                descriptor.rows,
                grid_data.tiles.len()
            ),
        });
    }

    Ok(())
}

fn heic_grid_needs_canvas_for_transforms(
    grid_data: &isobmff::HeicGridPrimaryItemData,
    first_tile: &DecodedHeicImage,
    transforms: &[isobmff::PrimaryItemTransformProperty],
) -> bool {
    yuv_transforms::libheif_yuv_transform_count(
        first_tile.layout,
        grid_data.descriptor.output_width,
        grid_data.descriptor.output_height,
        transforms,
    ) > 0
}

fn decode_and_validate_heic_grid_first_tile(
    grid_data: &isobmff::HeicGridPrimaryItemData,
) -> Result<(DecodedHeicImage, u8), DecodeHeicError> {
    let first_tile_data =
        grid_data
            .tiles
            .first()
            .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
                detail: "grid tile list cannot be empty".to_string(),
            })?;
    geometry::preflight_grid(grid_data, &DecodeGuardrails::default())
        .map_err(geometry::heic_error)?;
    let first_tile = decode_heic_grid_tile_to_image(first_tile_data)?;
    validate_decoded_heic_grid_first_tile(&grid_data.descriptor, &first_tile)?;
    let source_bit_depth = heic_bit_depth_for_png_conversion(&first_tile)?;
    Ok((first_tile, source_bit_depth))
}

fn heic_grid_rgba_orientation_and_output_dims(
    descriptor: &isobmff::HeicGridDescriptor,
    transforms: &[isobmff::PrimaryItemTransformProperty],
) -> Result<(Option<RgbaOrientationTransform>, u32, u32), DecodeError> {
    let orientation_transform = rgba_orientation_transform_from_primary_transforms(
        descriptor.output_width,
        descriptor.output_height,
        transforms,
    )?;
    let output_width = orientation_transform
        .as_ref()
        .map_or(descriptor.output_width, |transform| {
            transform.destination_width
        });
    let output_height = orientation_transform
        .as_ref()
        .map_or(descriptor.output_height, |transform| {
            transform.destination_height
        });
    Ok((orientation_transform, output_width, output_height))
}

#[allow(clippy::too_many_arguments)]
fn finish_heic_grid_rgba_decode<T: Copy + Default>(
    grid_data: &isobmff::HeicGridPrimaryItemData,
    transforms: &[isobmff::PrimaryItemTransformProperty],
    auxiliary_alpha: Option<&HeicAuxiliaryAlphaPlane>,
    icc_profile: Option<Vec<u8>>,
    first_tile: DecodedHeicImage,
    reference: &HeicGridTileReference,
    source_bit_depth: u8,
    direct_orientation_transform: Option<RgbaOrientationTransform>,
    output_width: u32,
    output_height: u32,
    convert_tile: fn(&DecodedHeicImage, &mut Vec<T>) -> Result<(), DecodeHeicError>,
    apply_alpha: fn(&mut [T], u32, u32, &HeicAuxiliaryAlphaPlane) -> Result<(), DecodeHeicError>,
    wrap_pixels: fn(Vec<T>) -> DecodedRgbaPixels,
) -> Result<DecodedRgbaImage, DecodeError> {
    let descriptor = &grid_data.descriptor;
    let mut output = vec![T::default(); checked_rgba_sample_count(output_width, output_height)?];
    if !heic_grid_tiles_cover_descriptor(descriptor, reference) {
        // The gap color is uniform, so filling the (possibly oriented) canvas
        // before pasting is exact.
        let gap_pixel = heic_grid_gap_rgba_pixel(reference, convert_tile)?;
        for pixel in output.chunks_exact_mut(4) {
            pixel.copy_from_slice(&gap_pixel);
        }
    }
    paste_heic_grid_tiles_to_rgba(
        grid_data,
        first_tile,
        &mut output,
        reference,
        direct_orientation_transform.as_ref(),
        convert_tile,
    )?;
    if direct_orientation_transform.is_some() {
        return Ok(DecodedRgbaImage {
            width: output_width,
            height: output_height,
            source_bit_depth,
            pixels: wrap_pixels(output),
            icc_profile,
        });
    }
    if let Some(alpha) = auxiliary_alpha {
        apply_alpha(
            &mut output,
            descriptor.output_width,
            descriptor.output_height,
            alpha,
        )?;
    }
    let (width, height, transformed) = apply_primary_item_transforms_rgba(
        descriptor.output_width,
        descriptor.output_height,
        output,
        transforms,
    )?;
    Ok(DecodedRgbaImage {
        width,
        height,
        source_bit_depth,
        pixels: wrap_pixels(transformed),
        icc_profile,
    })
}

fn validate_decoded_heic_grid_first_tile(
    descriptor: &isobmff::HeicGridDescriptor,
    first_tile: &DecodedHeicImage,
) -> Result<(), DecodeHeicError> {
    let tile_width = first_tile.width;
    let tile_height = first_tile.height;
    if tile_width == 0 || tile_height == 0 {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!("grid tile geometry must be non-zero, got {tile_width}x{tile_height}"),
        });
    }

    // Mirrors libheif's floor-division coverage guard: the floor is
    // deliberate, so this only rejects grossly undersized tiles, not every
    // under-covering grid. Tiles at least floor(output / grid) wide/tall can
    // still fall short of the canvas by up to `columns - 1` / `rows - 1`
    // pixels at the right/bottom edges; libheif accepts such files and
    // renders the uncovered strip as the converted zero-YUV gap color, which
    // `heic_grid_tiles_cover_descriptor` detects and the gap-fill seeding
    // reproduces.
    if tile_width < descriptor.output_width / u32::from(descriptor.columns)
        || tile_height < descriptor.output_height / u32::from(descriptor.rows)
    {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "grid tile {tile_width}x{tile_height} is too small for a {}x{} grid with output {}x{}",
                descriptor.columns,
                descriptor.rows,
                descriptor.output_width,
                descriptor.output_height
            ),
        });
    }

    Ok(())
}

#[derive(Clone, Copy, Debug)]
struct HeicGridTileReference {
    tile_width: u32,
    tile_height: u32,
    layout: HeicPixelLayout,
    bit_depth_luma: u8,
    bit_depth_chroma: u8,
    ycbcr_range: YCbCrRange,
    ycbcr_matrix: YCbCrMatrixCoefficients,
    conversion_ycbcr_range: YCbCrRange,
    conversion_ycbcr_matrix: YCbCrMatrixCoefficients,
}

impl HeicGridTileReference {
    fn from_first_tile(
        first_tile: &DecodedHeicImage,
        grid_colr: &isobmff::PrimaryItemColorProperties,
    ) -> Self {
        Self {
            tile_width: first_tile.width,
            tile_height: first_tile.height,
            layout: first_tile.layout,
            bit_depth_luma: first_tile.bit_depth_luma,
            bit_depth_chroma: first_tile.bit_depth_chroma,
            ycbcr_range: first_tile.ycbcr_range,
            ycbcr_matrix: first_tile.ycbcr_matrix,
            conversion_ycbcr_range: ycbcr_range_override_from_primary_colr(grid_colr)
                .unwrap_or(first_tile.ycbcr_range),
            conversion_ycbcr_matrix: ycbcr_matrix_override_from_primary_colr(grid_colr)
                .unwrap_or(first_tile.ycbcr_matrix),
        }
    }

    fn from_output_canvas(output: &DecodedHeicImage, tile_width: u32, tile_height: u32) -> Self {
        Self {
            tile_width,
            tile_height,
            layout: output.layout,
            bit_depth_luma: output.bit_depth_luma,
            bit_depth_chroma: output.bit_depth_chroma,
            ycbcr_range: output.ycbcr_range,
            ycbcr_matrix: output.ycbcr_matrix,
            conversion_ycbcr_range: output.ycbcr_range,
            conversion_ycbcr_matrix: output.ycbcr_matrix,
        }
    }
}

fn heic_grid_tiles_cover_descriptor(
    descriptor: &isobmff::HeicGridDescriptor,
    reference: &HeicGridTileReference,
) -> bool {
    u64::from(descriptor.columns) * u64::from(reference.tile_width)
        >= u64::from(descriptor.output_width)
        && u64::from(descriptor.rows) * u64::from(reference.tile_height)
            >= u64::from(descriptor.output_height)
}

/// RGBA pixel for descriptor pixels no tile covers. libheif composes grids on
/// a zero-filled YUV canvas and converts the whole canvas afterwards, so gap
/// pixels come out as the converted all-zero YUV sample (opaque, green-tinted
/// for limited-range color) rather than transparent black. Convert a single
/// zero sample through the same tile conversion to match that exactly.
fn heic_grid_gap_rgba_pixel<T: Copy>(
    reference: &HeicGridTileReference,
    convert_tile: fn(&DecodedHeicImage, &mut Vec<T>) -> Result<(), DecodeHeicError>,
) -> Result<[T; 4], DecodeHeicError> {
    heic_grid_gap_pixel(reference, convert_tile)
}

fn heic_grid_gap_rgb8_pixel(reference: &HeicGridTileReference) -> Result<[u8; 3], DecodeHeicError> {
    heic_grid_gap_pixel(reference, convert_heic_to_rgb8_into)
}

fn heic_grid_gap_pixel<T: Copy, const CHANNELS: usize>(
    reference: &HeicGridTileReference,
    convert_tile: fn(&DecodedHeicImage, &mut Vec<T>) -> Result<(), DecodeHeicError>,
) -> Result<[T; CHANNELS], DecodeHeicError> {
    let zero_plane = HeicPlane {
        width: 1,
        height: 1,
        samples: vec![0],
    };
    let chroma_plane = if reference.layout == HeicPixelLayout::Yuv400 {
        None
    } else {
        Some(zero_plane.clone())
    };
    let zero_image = DecodedHeicImage {
        width: 1,
        height: 1,
        bit_depth_luma: reference.bit_depth_luma,
        bit_depth_chroma: reference.bit_depth_chroma,
        layout: reference.layout,
        ycbcr_range: reference.conversion_ycbcr_range,
        ycbcr_matrix: reference.conversion_ycbcr_matrix,
        y_plane: zero_plane.clone(),
        u_plane: chroma_plane.clone(),
        v_plane: chroma_plane,
    };
    let mut pixel = Vec::new();
    convert_tile(&zero_image, &mut pixel)?;
    <[T; CHANNELS]>::try_from(pixel.as_slice()).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
        detail: format!(
            "grid gap pixel conversion produced {} samples, expected {CHANNELS}",
            pixel.len(),
        ),
    })
}

fn validate_decoded_heic_grid_tile_reference(
    tile: &DecodedHeicImage,
    reference: &HeicGridTileReference,
    tile_index: usize,
) -> Result<(), DecodeHeicError> {
    if tile.width != reference.tile_width || tile.height != reference.tile_height {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "grid tiles have mixed dimensions: expected {}x{}, got {}x{} at index {tile_index}",
                reference.tile_width, reference.tile_height, tile.width, tile.height
            ),
        });
    }
    if tile.layout != reference.layout {
        return Err(DecodeHeicError::DecodedLayoutMismatch {
            expected: reference.layout,
            actual: tile.layout,
        });
    }
    if tile.bit_depth_luma != reference.bit_depth_luma
        || tile.bit_depth_chroma != reference.bit_depth_chroma
    {
        return Err(DecodeHeicError::DecodedBitDepthMismatch {
            expected_luma: reference.bit_depth_luma,
            expected_chroma: reference.bit_depth_chroma,
            actual_luma: tile.bit_depth_luma,
            actual_chroma: tile.bit_depth_chroma,
        });
    }
    if tile.ycbcr_range != reference.ycbcr_range || tile.ycbcr_matrix != reference.ycbcr_matrix {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!("grid tiles have inconsistent YCbCr metadata at index {tile_index}"),
        });
    }

    Ok(())
}

fn for_each_heic_grid_tile_rgba<T: Copy>(
    grid_data: &isobmff::HeicGridPrimaryItemData,
    first_tile: DecodedHeicImage,
    reference: &HeicGridTileReference,
    convert_tile: fn(&DecodedHeicImage, &mut Vec<T>) -> Result<(), DecodeHeicError>,
    mut paste: impl FnMut(&DecodedHeicImage, &[T], u32, u32) -> Result<(), DecodeError>,
) -> Result<(), DecodeError> {
    let columns = usize::from(grid_data.descriptor.columns);
    let mut tile_pixels = Vec::new();
    for_each_decoded_heic_grid_tile(grid_data, first_tile, |tile_index, mut tile| {
        validate_decoded_heic_grid_tile_reference(&tile, reference, tile_index)?;
        tile.ycbcr_range = reference.conversion_ycbcr_range;
        tile.ycbcr_matrix = reference.conversion_ycbcr_matrix;
        convert_tile(&tile, &mut tile_pixels)?;
        let row = tile_index / columns;
        let column = tile_index % columns;
        let (x_origin, y_origin) =
            heic_grid_tile_origin(reference.tile_width, reference.tile_height, row, column)?;
        validate_heic_grid_tile_origin_alignment(reference.layout, x_origin, y_origin)?;
        paste(&tile, &tile_pixels, x_origin, y_origin)?;
        Ok(())
    })
}

fn paste_heic_grid_tiles_to_rgba<T: Copy>(
    grid_data: &isobmff::HeicGridPrimaryItemData,
    first_tile: DecodedHeicImage,
    output: &mut [T],
    reference: &HeicGridTileReference,
    orientation_transform: Option<&RgbaOrientationTransform>,
    convert_tile: fn(&DecodedHeicImage, &mut Vec<T>) -> Result<(), DecodeHeicError>,
) -> Result<(), DecodeError> {
    let descriptor = &grid_data.descriptor;
    for_each_heic_grid_tile_rgba(
        grid_data,
        first_tile,
        reference,
        convert_tile,
        |tile, tile_pixels, x_origin, y_origin| {
            if let Some(orientation_transform) = orientation_transform {
                paste_transformed_rgba_tile_with_clip(
                    tile_pixels,
                    tile.width,
                    tile.height,
                    output,
                    orientation_transform,
                    x_origin,
                    y_origin,
                    "grid tile RGBA",
                )
            } else {
                paste_rgba_tile_with_clip(
                    tile_pixels,
                    tile.width,
                    tile.height,
                    output,
                    descriptor.output_width,
                    descriptor.output_height,
                    x_origin,
                    y_origin,
                    "grid tile RGBA",
                )
                .map_err(DecodeError::from)
            }
        },
    )
}

fn heic_grid_tile_origin(
    tile_width: u32,
    tile_height: u32,
    row: usize,
    column: usize,
) -> Result<(u32, u32), DecodeHeicError> {
    let column_u64 = u64::try_from(column).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
        detail: format!("grid tile column index {column} cannot be represented"),
    })?;
    let row_u64 = u64::try_from(row).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
        detail: format!("grid tile row index {row} cannot be represented"),
    })?;
    let x_origin = u32::try_from(column_u64.checked_mul(u64::from(tile_width)).ok_or_else(
        || DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "grid tile x-origin overflow for column {column} with tile width {tile_width}"
            ),
        },
    )?)
    .map_err(|_| DecodeHeicError::InvalidDecodedFrame {
        detail: format!(
            "grid tile x-origin overflow for column {column} with tile width {tile_width}"
        ),
    })?;
    let y_origin = u32::try_from(row_u64.checked_mul(u64::from(tile_height)).ok_or_else(|| {
        DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "grid tile y-origin overflow for row {row} with tile height {tile_height}"
            ),
        }
    })?)
    .map_err(|_| DecodeHeicError::InvalidDecodedFrame {
        detail: format!("grid tile y-origin overflow for row {row} with tile height {tile_height}"),
    })?;

    Ok((x_origin, y_origin))
}

/// Reject grid tile origins that are not aligned to the layout's chroma
/// subsampling. Pasting such tiles would sample chroma with a different
/// phase than libheif at tile seams, so fail loudly instead — matching the
/// plane-canvas grid path.
fn validate_heic_grid_tile_origin_alignment(
    layout: HeicPixelLayout,
    x_origin: u32,
    y_origin: u32,
) -> Result<(), DecodeHeicError> {
    let (subsample_x, subsample_y) = heic_chroma_subsampling(layout);
    if !x_origin.is_multiple_of(subsample_x) || !y_origin.is_multiple_of(subsample_y) {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "grid tile origin ({x_origin},{y_origin}) is not aligned for {layout:?} chroma subsampling"
            ),
        });
    }

    Ok(())
}

#[derive(Clone, Debug)]
struct RgbaOrientationTransform {
    source_width: u32,
    source_height: u32,
    source_width_usize: usize,
    source_height_usize: usize,
    destination_width: u32,
    destination_height: u32,
    destination_width_usize: usize,
    destination_height_usize: usize,
    destination_x_from_source_x: i64,
    destination_x_from_source_y: i64,
    destination_x_offset: i64,
    destination_y_from_source_x: i64,
    destination_y_from_source_y: i64,
    destination_y_offset: i64,
}

#[derive(Clone, Debug)]
struct RgbaTransformPlan {
    source_width: u32,
    source_height: u32,
    destination_width: u32,
    destination_height: u32,
    steps: Vec<ResolvedRgbaTransformStep>,
}

#[derive(Clone, Copy, Debug)]
enum ResolvedRgbaTransformStep {
    CleanAperture {
        left: u32,
        top: u32,
        right: u32,
        bottom: u32,
    },
    Rotation {
        rotation_ccw_degrees: u16,
        input_width: u32,
        input_height: u32,
    },
    Mirror {
        direction: isobmff::ImageMirrorDirection,
        width: u32,
        height: u32,
    },
}

impl RgbaTransformPlan {
    fn from_primary_transforms(
        width: u32,
        height: u32,
        transforms: &[isobmff::PrimaryItemTransformProperty],
    ) -> Result<Self, DecodeError> {
        if width == 0 || height == 0 {
            return Err(DecodeError::TransformGuard(
                TransformGuardError::EmptyImageGeometry { width, height },
            ));
        }

        let mut current_width = width;
        let mut current_height = height;
        let mut steps = Vec::with_capacity(transforms.len());
        for transform in transforms {
            match *transform {
                isobmff::PrimaryItemTransformProperty::CleanAperture(clean_aperture) => {
                    let crop =
                        clean_aperture_crop_bounds(current_width, current_height, clean_aperture)?;
                    steps.push(ResolvedRgbaTransformStep::CleanAperture {
                        left: u32::try_from(crop.left).map_err(|_| {
                            DecodeError::TransformGuard(
                                TransformGuardError::CleanApertureBoundOutOfRange {
                                    bound: "left",
                                    value: crop.left,
                                },
                            )
                        })?,
                        top: u32::try_from(crop.top).map_err(|_| {
                            DecodeError::TransformGuard(
                                TransformGuardError::CleanApertureBoundOutOfRange {
                                    bound: "top",
                                    value: crop.top,
                                },
                            )
                        })?,
                        right: u32::try_from(crop.right).map_err(|_| {
                            DecodeError::TransformGuard(
                                TransformGuardError::CleanApertureBoundOutOfRange {
                                    bound: "right",
                                    value: crop.right,
                                },
                            )
                        })?,
                        bottom: u32::try_from(crop.bottom).map_err(|_| {
                            DecodeError::TransformGuard(
                                TransformGuardError::CleanApertureBoundOutOfRange {
                                    bound: "bottom",
                                    value: crop.bottom,
                                },
                            )
                        })?,
                    });
                    current_width = crop.width;
                    current_height = crop.height;
                }
                isobmff::PrimaryItemTransformProperty::Rotation(rotation) => {
                    if is_identity_rotation(rotation.rotation_ccw_degrees) {
                        continue;
                    }
                    let rotation_ccw_degrees = rotation.rotation_ccw_degrees % 360;
                    match rotation_ccw_degrees {
                        90 | 180 | 270 => {}
                        _ => {
                            return Err(DecodeError::TransformGuard(
                                TransformGuardError::UnsupportedRotation {
                                    rotation_ccw_degrees: rotation.rotation_ccw_degrees,
                                },
                            ));
                        }
                    }
                    steps.push(ResolvedRgbaTransformStep::Rotation {
                        rotation_ccw_degrees,
                        input_width: current_width,
                        input_height: current_height,
                    });
                    if matches!(rotation_ccw_degrees, 90 | 270) {
                        std::mem::swap(&mut current_width, &mut current_height);
                    }
                }
                isobmff::PrimaryItemTransformProperty::Mirror(mirror) => {
                    steps.push(ResolvedRgbaTransformStep::Mirror {
                        direction: mirror.direction,
                        width: current_width,
                        height: current_height,
                    });
                }
            }
        }

        Ok(Self {
            source_width: width,
            source_height: height,
            destination_width: current_width,
            destination_height: current_height,
            steps,
        })
    }

    fn is_identity(&self) -> bool {
        self.steps.is_empty()
    }

    fn map_destination_pixel(
        &self,
        destination_x: usize,
        destination_y: usize,
    ) -> Result<(usize, usize), DecodeError> {
        // Identity fast path: no irot/imir/clap is the common case, and the
        // hook decode paths call this once per pixel. Callers iterate within
        // the plan's dimensions, so the coordinate conversions and range
        // checks below only matter when a step actually remaps coordinates.
        if self.is_identity() {
            return Ok((destination_x, destination_y));
        }

        let mut x = u32::try_from(destination_x).map_err(|_| {
            DecodeError::TransformGuard(TransformGuardError::PixelIndexOverflow {
                stage: "direct transform destination",
                x: destination_x,
                y: destination_y,
                width: self.destination_width,
                height: self.destination_height,
            })
        })?;
        let mut y = u32::try_from(destination_y).map_err(|_| {
            DecodeError::TransformGuard(TransformGuardError::PixelIndexOverflow {
                stage: "direct transform destination",
                x: destination_x,
                y: destination_y,
                width: self.destination_width,
                height: self.destination_height,
            })
        })?;
        if x >= self.destination_width || y >= self.destination_height {
            return Err(DecodeError::TransformGuard(
                TransformGuardError::PixelIndexOverflow {
                    stage: "direct transform destination",
                    x: destination_x,
                    y: destination_y,
                    width: self.destination_width,
                    height: self.destination_height,
                },
            ));
        }

        for step in self.steps.iter().rev() {
            match *step {
                ResolvedRgbaTransformStep::CleanAperture { left, top, .. } => {
                    x = x.checked_add(left).ok_or({
                        DecodeError::TransformGuard(TransformGuardError::PixelIndexOverflow {
                            stage: "direct clean-aperture inverse",
                            x: destination_x,
                            y: destination_y,
                            width: self.source_width,
                            height: self.source_height,
                        })
                    })?;
                    y = y.checked_add(top).ok_or({
                        DecodeError::TransformGuard(TransformGuardError::PixelIndexOverflow {
                            stage: "direct clean-aperture inverse",
                            x: destination_x,
                            y: destination_y,
                            width: self.source_width,
                            height: self.source_height,
                        })
                    })?;
                }
                ResolvedRgbaTransformStep::Rotation {
                    rotation_ccw_degrees,
                    input_width,
                    input_height,
                } => {
                    (x, y) = match rotation_ccw_degrees {
                        90 => (input_width - 1 - y, x),
                        180 => (input_width - 1 - x, input_height - 1 - y),
                        270 => (y, input_height - 1 - x),
                        _ => unreachable!("rotation angle was validated while building the plan"),
                    };
                }
                ResolvedRgbaTransformStep::Mirror {
                    direction,
                    width,
                    height,
                } => match direction {
                    isobmff::ImageMirrorDirection::Horizontal => x = width - 1 - x,
                    isobmff::ImageMirrorDirection::Vertical => y = height - 1 - y,
                },
            }
        }

        Ok((x as usize, y as usize))
    }

    fn map_source_pixel(
        &self,
        source_x: usize,
        source_y: usize,
    ) -> Result<Option<(usize, usize)>, DecodeError> {
        if self.is_identity() {
            return Ok(Some((source_x, source_y)));
        }

        let mut x = u32::try_from(source_x).map_err(|_| {
            DecodeError::TransformGuard(TransformGuardError::PixelIndexOverflow {
                stage: "direct transform source",
                x: source_x,
                y: source_y,
                width: self.source_width,
                height: self.source_height,
            })
        })?;
        let mut y = u32::try_from(source_y).map_err(|_| {
            DecodeError::TransformGuard(TransformGuardError::PixelIndexOverflow {
                stage: "direct transform source",
                x: source_x,
                y: source_y,
                width: self.source_width,
                height: self.source_height,
            })
        })?;
        if x >= self.source_width || y >= self.source_height {
            return Err(DecodeError::TransformGuard(
                TransformGuardError::PixelIndexOverflow {
                    stage: "direct transform source",
                    x: source_x,
                    y: source_y,
                    width: self.source_width,
                    height: self.source_height,
                },
            ));
        }

        for step in &self.steps {
            match *step {
                ResolvedRgbaTransformStep::CleanAperture {
                    left,
                    top,
                    right,
                    bottom,
                } => {
                    if x < left || x > right || y < top || y > bottom {
                        return Ok(None);
                    }
                    x -= left;
                    y -= top;
                }
                ResolvedRgbaTransformStep::Rotation {
                    rotation_ccw_degrees,
                    input_width,
                    input_height,
                } => {
                    (x, y) = match rotation_ccw_degrees {
                        90 => (y, input_width - 1 - x),
                        180 => (input_width - 1 - x, input_height - 1 - y),
                        270 => (input_height - 1 - y, x),
                        _ => unreachable!("rotation angle was validated while building the plan"),
                    };
                }
                ResolvedRgbaTransformStep::Mirror {
                    direction,
                    width,
                    height,
                } => match direction {
                    isobmff::ImageMirrorDirection::Horizontal => x = width - 1 - x,
                    isobmff::ImageMirrorDirection::Vertical => y = height - 1 - y,
                },
            }
        }

        Ok(Some((x as usize, y as usize)))
    }
}

impl RgbaOrientationTransform {
    fn map_source_pixel(&self, x: usize, y: usize) -> Result<(usize, usize), DecodeError> {
        let x_i64 = i64::try_from(x).map_err(|_| {
            DecodeError::TransformGuard(TransformGuardError::PixelIndexOverflow {
                stage: "direct grid source",
                x,
                y,
                width: self.source_width,
                height: self.source_height,
            })
        })?;
        let y_i64 = i64::try_from(y).map_err(|_| {
            DecodeError::TransformGuard(TransformGuardError::PixelIndexOverflow {
                stage: "direct grid source",
                x,
                y,
                width: self.source_width,
                height: self.source_height,
            })
        })?;
        let destination_x = self.destination_x_from_source_x * x_i64
            + self.destination_x_from_source_y * y_i64
            + self.destination_x_offset;
        let destination_y = self.destination_y_from_source_x * x_i64
            + self.destination_y_from_source_y * y_i64
            + self.destination_y_offset;

        Ok((
            mapped_orientation_coordinate_to_usize(
                destination_x,
                self.destination_width_usize,
                "direct grid destination x",
                x,
                y,
                self.destination_width,
                self.destination_height,
            )?,
            mapped_orientation_coordinate_to_usize(
                destination_y,
                self.destination_height_usize,
                "direct grid destination y",
                x,
                y,
                self.destination_width,
                self.destination_height,
            )?,
        ))
    }
}

fn mapped_orientation_coordinate_to_usize(
    value: i64,
    limit: usize,
    stage: &'static str,
    x: usize,
    y: usize,
    width: u32,
    height: u32,
) -> Result<usize, DecodeError> {
    if value < 0 {
        return Err(DecodeError::TransformGuard(
            TransformGuardError::PixelIndexOverflow {
                stage,
                x,
                y,
                width,
                height,
            },
        ));
    }
    let coordinate = usize::try_from(value).map_err(|_| {
        DecodeError::TransformGuard(TransformGuardError::PixelIndexOverflow {
            stage,
            x,
            y,
            width,
            height,
        })
    })?;
    if coordinate >= limit {
        return Err(DecodeError::TransformGuard(
            TransformGuardError::PixelIndexOverflow {
                stage,
                x,
                y,
                width,
                height,
            },
        ));
    }
    Ok(coordinate)
}

#[derive(Clone, Copy, Debug)]
struct RgbaOrientationAxis {
    from_source_x: i64,
    from_source_y: i64,
    offset: i64,
}

fn flipped_orientation_axis(axis: RgbaOrientationAxis, dimension: u32) -> RgbaOrientationAxis {
    RgbaOrientationAxis {
        from_source_x: -axis.from_source_x,
        from_source_y: -axis.from_source_y,
        offset: i64::from(dimension) - 1 - axis.offset,
    }
}

fn rotate_orientation_axes_90_ccw(
    x_axis: RgbaOrientationAxis,
    y_axis: RgbaOrientationAxis,
    width: u32,
) -> (RgbaOrientationAxis, RgbaOrientationAxis) {
    (y_axis, flipped_orientation_axis(x_axis, width))
}

fn rotate_orientation_axes_270_ccw(
    x_axis: RgbaOrientationAxis,
    y_axis: RgbaOrientationAxis,
    height: u32,
) -> (RgbaOrientationAxis, RgbaOrientationAxis) {
    (flipped_orientation_axis(y_axis, height), x_axis)
}

fn rotate_orientation_axes_180(
    x_axis: RgbaOrientationAxis,
    y_axis: RgbaOrientationAxis,
    width: u32,
    height: u32,
) -> (RgbaOrientationAxis, RgbaOrientationAxis) {
    (
        flipped_orientation_axis(x_axis, width),
        flipped_orientation_axis(y_axis, height),
    )
}

fn transform_dimension_to_usize(
    stage: &'static str,
    dimension: &'static str,
    value: u32,
) -> Result<usize, DecodeError> {
    usize::try_from(value).map_err(|_| {
        DecodeError::TransformGuard(TransformGuardError::DimensionTooLargeForPlatform {
            stage,
            dimension,
            value: u64::from(value),
        })
    })
}

fn rgba_orientation_transform_from_primary_transforms(
    width: u32,
    height: u32,
    transforms: &[isobmff::PrimaryItemTransformProperty],
) -> Result<Option<RgbaOrientationTransform>, DecodeError> {
    if width == 0 || height == 0 {
        return Err(DecodeError::TransformGuard(
            TransformGuardError::EmptyImageGeometry { width, height },
        ));
    }

    let source_width_usize =
        transform_dimension_to_usize("direct grid orientation", "source width", width)?;
    let source_height_usize =
        transform_dimension_to_usize("direct grid orientation", "source height", height)?;
    let mut current_width = width;
    let mut current_height = height;
    let mut effective = false;
    let mut x_axis = RgbaOrientationAxis {
        from_source_x: 1,
        from_source_y: 0,
        offset: 0,
    };
    let mut y_axis = RgbaOrientationAxis {
        from_source_x: 0,
        from_source_y: 1,
        offset: 0,
    };

    for transform in transforms {
        match *transform {
            isobmff::PrimaryItemTransformProperty::CleanAperture(_) => return Ok(None),
            isobmff::PrimaryItemTransformProperty::Rotation(rotation) => {
                if is_identity_rotation(rotation.rotation_ccw_degrees) {
                    continue;
                }
                let rotation_ccw_degrees = rotation.rotation_ccw_degrees % 360;
                match rotation_ccw_degrees {
                    90 | 180 | 270 => {}
                    _ => {
                        return Err(DecodeError::TransformGuard(
                            TransformGuardError::UnsupportedRotation {
                                rotation_ccw_degrees: rotation.rotation_ccw_degrees,
                            },
                        ));
                    }
                }
                effective = true;
                (x_axis, y_axis) = match rotation_ccw_degrees {
                    90 => {
                        let axes = rotate_orientation_axes_90_ccw(x_axis, y_axis, current_width);
                        std::mem::swap(&mut current_width, &mut current_height);
                        axes
                    }
                    180 => {
                        rotate_orientation_axes_180(x_axis, y_axis, current_width, current_height)
                    }
                    270 => {
                        let axes = rotate_orientation_axes_270_ccw(x_axis, y_axis, current_height);
                        std::mem::swap(&mut current_width, &mut current_height);
                        axes
                    }
                    _ => unreachable!("rotation angle was validated above"),
                };
            }
            isobmff::PrimaryItemTransformProperty::Mirror(mirror) => {
                effective = true;
                match mirror.direction {
                    isobmff::ImageMirrorDirection::Horizontal => {
                        x_axis = flipped_orientation_axis(x_axis, current_width);
                    }
                    isobmff::ImageMirrorDirection::Vertical => {
                        y_axis = flipped_orientation_axis(y_axis, current_height);
                    }
                }
            }
        }
    }

    if !effective {
        return Ok(None);
    }

    Ok(Some(RgbaOrientationTransform {
        source_width: width,
        source_height: height,
        source_width_usize,
        source_height_usize,
        destination_width: current_width,
        destination_height: current_height,
        destination_width_usize: transform_dimension_to_usize(
            "direct grid orientation",
            "destination width",
            current_width,
        )?,
        destination_height_usize: transform_dimension_to_usize(
            "direct grid orientation",
            "destination height",
            current_height,
        )?,
        destination_x_from_source_x: x_axis.from_source_x,
        destination_x_from_source_y: x_axis.from_source_y,
        destination_x_offset: x_axis.offset,
        destination_y_from_source_x: y_axis.from_source_x,
        destination_y_from_source_y: y_axis.from_source_y,
        destination_y_offset: y_axis.offset,
    }))
}

#[allow(clippy::too_many_arguments)]
fn validate_rgba_paste_buffer_len(
    actual_len: usize,
    width_usize: usize,
    height_usize: usize,
    width: u32,
    height: u32,
    plane: &'static str,
    role: &'static str,
) -> Result<(), DecodeHeicError> {
    let expected_samples = width_usize
        .checked_mul(height_usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
            detail: format!("{plane} {role} sample count overflow for {width}x{height}"),
        })?;
    if actual_len != expected_samples {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!("{plane} {role} has {actual_len} samples, expected {expected_samples}"),
        });
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn paste_rgba_tile_with_clip<T: Copy>(
    source: &[T],
    source_width: u32,
    source_height: u32,
    destination: &mut [T],
    destination_width: u32,
    destination_height: u32,
    x_origin: u32,
    y_origin: u32,
    plane: &'static str,
) -> Result<(), DecodeHeicError> {
    if x_origin >= destination_width || y_origin >= destination_height {
        return Ok(());
    }

    let source_width_usize =
        usize::try_from(source_width).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!("{plane} width {source_width} cannot be represented"),
        })?;
    let source_height_usize =
        usize::try_from(source_height).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!("{plane} height {source_height} cannot be represented"),
        })?;
    let destination_width_usize =
        usize::try_from(destination_width).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!("{plane} destination width {destination_width} cannot be represented"),
        })?;
    let destination_height_usize =
        usize::try_from(destination_height).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "{plane} destination height {destination_height} cannot be represented"
            ),
        })?;
    let x_origin_usize =
        usize::try_from(x_origin).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!("{plane} x-origin {x_origin} cannot be represented"),
        })?;
    let y_origin_usize =
        usize::try_from(y_origin).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!("{plane} y-origin {y_origin} cannot be represented"),
        })?;

    validate_rgba_paste_buffer_len(
        source.len(),
        source_width_usize,
        source_height_usize,
        source_width,
        source_height,
        plane,
        "source",
    )?;
    validate_rgba_paste_buffer_len(
        destination.len(),
        destination_width_usize,
        destination_height_usize,
        destination_width,
        destination_height,
        plane,
        "destination",
    )?;

    let remaining_width = destination_width_usize - x_origin_usize;
    let copy_width = source_width_usize.min(remaining_width);
    if copy_width == 0 {
        return Ok(());
    }
    let max_rows = source_height_usize.min(destination_height_usize - y_origin_usize);
    let copy_samples =
        copy_width
            .checked_mul(4)
            .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
                detail: format!("{plane} row sample count overflow for copy width {copy_width}"),
            })?;
    for row in 0..max_rows {
        let source_start = row
            .checked_mul(source_width_usize)
            .and_then(|offset| offset.checked_mul(4))
            .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
                detail: format!("{plane} source row index overflow at row {row}"),
            })?;
        let source_end = source_start.checked_add(copy_samples).ok_or_else(|| {
            DecodeHeicError::InvalidDecodedFrame {
                detail: format!("{plane} source row end overflow at row {row}"),
            }
        })?;
        let destination_row = y_origin_usize.checked_add(row).ok_or_else(|| {
            DecodeHeicError::InvalidDecodedFrame {
                detail: format!("{plane} destination row overflow at row {row}"),
            }
        })?;
        let destination_start = destination_row
            .checked_mul(destination_width_usize)
            .and_then(|offset| offset.checked_add(x_origin_usize))
            .and_then(|offset| offset.checked_mul(4))
            .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
                detail: format!("{plane} destination row start overflow at row {row}"),
            })?;
        let destination_end = destination_start.checked_add(copy_samples).ok_or_else(|| {
            DecodeHeicError::InvalidDecodedFrame {
                detail: format!("{plane} destination row end overflow at row {row}"),
            }
        })?;

        destination[destination_start..destination_end]
            .copy_from_slice(&source[source_start..source_end]);
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn paste_transformed_rgba_tile_with_clip<T: Copy>(
    source: &[T],
    source_width: u32,
    source_height: u32,
    destination: &mut [T],
    orientation_transform: &RgbaOrientationTransform,
    x_origin: u32,
    y_origin: u32,
    plane: &'static str,
) -> Result<(), DecodeError> {
    if x_origin >= orientation_transform.source_width
        || y_origin >= orientation_transform.source_height
    {
        return Ok(());
    }

    let source_width_usize =
        usize::try_from(source_width).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!("{plane} width {source_width} cannot be represented"),
        })?;
    let source_height_usize =
        usize::try_from(source_height).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!("{plane} height {source_height} cannot be represented"),
        })?;
    let x_origin_usize =
        usize::try_from(x_origin).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!("{plane} x-origin {x_origin} cannot be represented"),
        })?;
    let y_origin_usize =
        usize::try_from(y_origin).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!("{plane} y-origin {y_origin} cannot be represented"),
        })?;

    validate_rgba_paste_buffer_len(
        source.len(),
        source_width_usize,
        source_height_usize,
        source_width,
        source_height,
        plane,
        "source",
    )?;
    validate_rgba_paste_buffer_len(
        destination.len(),
        orientation_transform.destination_width_usize,
        orientation_transform.destination_height_usize,
        orientation_transform.destination_width,
        orientation_transform.destination_height,
        plane,
        "destination",
    )?;

    let remaining_width = orientation_transform.source_width_usize - x_origin_usize;
    let copy_width = source_width_usize.min(remaining_width);
    if copy_width == 0 {
        return Ok(());
    }
    let max_rows =
        source_height_usize.min(orientation_transform.source_height_usize - y_origin_usize);

    for row in 0..max_rows {
        let source_row_start = row
            .checked_mul(source_width_usize)
            .and_then(|offset| offset.checked_mul(4))
            .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
                detail: format!("{plane} source row index overflow at row {row}"),
            })?;
        let source_y = y_origin_usize.checked_add(row).ok_or_else(|| {
            DecodeHeicError::InvalidDecodedFrame {
                detail: format!("{plane} source y-coordinate overflow at row {row}"),
            }
        })?;
        for column in 0..copy_width {
            let source_x = x_origin_usize.checked_add(column).ok_or_else(|| {
                DecodeHeicError::InvalidDecodedFrame {
                    detail: format!("{plane} source x-coordinate overflow at column {column}"),
                }
            })?;
            let source_start = source_row_start
                .checked_add(column.checked_mul(4).ok_or_else(|| {
                    DecodeHeicError::InvalidDecodedFrame {
                        detail: format!("{plane} source column sample overflow at {column}"),
                    }
                })?)
                .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
                    detail: format!("{plane} source sample index overflow at column {column}"),
                })?;
            let source_end = source_start.checked_add(4).ok_or_else(|| {
                DecodeHeicError::InvalidDecodedFrame {
                    detail: format!("{plane} source sample end overflow at column {column}"),
                }
            })?;
            let (destination_x, destination_y) =
                orientation_transform.map_source_pixel(source_x, source_y)?;
            let destination_start = destination_y
                .checked_mul(orientation_transform.destination_width_usize)
                .and_then(|offset| offset.checked_add(destination_x))
                .and_then(|offset| offset.checked_mul(4))
                .ok_or({
                    DecodeError::TransformGuard(TransformGuardError::PixelIndexOverflow {
                        stage: "direct grid destination",
                        x: destination_x,
                        y: destination_y,
                        width: orientation_transform.destination_width,
                        height: orientation_transform.destination_height,
                    })
                })?;
            let destination_end = destination_start.checked_add(4).ok_or({
                DecodeError::TransformGuard(TransformGuardError::PixelIndexOverflow {
                    stage: "direct grid destination",
                    x: destination_x,
                    y: destination_y,
                    width: orientation_transform.destination_width,
                    height: orientation_transform.destination_height,
                })
            })?;

            destination[destination_start..destination_end]
                .copy_from_slice(&source[source_start..source_end]);
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn paste_decoded_heic_grid_tile(
    tile: &DecodedHeicImage,
    output: &mut DecodedHeicImage,
    tile_width: u32,
    tile_height: u32,
    row: usize,
    column: usize,
    tile_index: usize,
) -> Result<(), DecodeHeicError> {
    let reference = HeicGridTileReference::from_output_canvas(output, tile_width, tile_height);
    validate_decoded_heic_grid_tile_reference(tile, &reference, tile_index)?;

    validate_heic_plane_dimensions(&tile.y_plane, tile.width, tile.height, "grid tile Y")?;
    let (x_origin, y_origin) = heic_grid_tile_origin(tile_width, tile_height, row, column)?;

    paste_heic_plane_with_clip(
        &tile.y_plane,
        &mut output.y_plane,
        x_origin,
        y_origin,
        "grid tile Y",
    )?;

    if output.layout == HeicPixelLayout::Yuv400 {
        return Ok(());
    }

    let (subsample_x, subsample_y) = heic_chroma_subsampling(output.layout);
    validate_heic_grid_tile_origin_alignment(output.layout, x_origin, y_origin)?;

    let (tile_u_plane, tile_v_plane, expected_chroma_width, expected_chroma_height) =
        require_heic_chroma_planes(tile)?;
    validate_heic_plane_dimensions(
        tile_u_plane,
        expected_chroma_width,
        expected_chroma_height,
        "grid tile U",
    )?;
    validate_heic_plane_dimensions(
        tile_v_plane,
        expected_chroma_width,
        expected_chroma_height,
        "grid tile V",
    )?;

    let chroma_x_origin = x_origin / subsample_x;
    let chroma_y_origin = y_origin / subsample_y;
    paste_heic_plane_with_clip(
        tile_u_plane,
        output
            .u_plane
            .as_mut()
            .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
                detail: "missing output U plane for non-monochrome grid".to_string(),
            })?,
        chroma_x_origin,
        chroma_y_origin,
        "grid tile U",
    )?;
    paste_heic_plane_with_clip(
        tile_v_plane,
        output
            .v_plane
            .as_mut()
            .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
                detail: "missing output V plane for non-monochrome grid".to_string(),
            })?,
        chroma_x_origin,
        chroma_y_origin,
        "grid tile V",
    )?;

    Ok(())
}

fn apply_heic_grid_tile_transforms(
    mut decoded: DecodedHeicImage,
    transforms: &[isobmff::PrimaryItemTransformProperty],
) -> Result<DecodedHeicImage, DecodeHeicError> {
    for transform in transforms {
        match transform {
            isobmff::PrimaryItemTransformProperty::CleanAperture(clean_aperture) => {
                if !heic_clean_aperture_crop_preserves_chroma_phase(
                    decoded.layout,
                    decoded.width,
                    decoded.height,
                    *clean_aperture,
                ) {
                    decoded = chroma_upsampling::upsample_heic_to_yuv444(&decoded)?;
                }
                decoded = crop_heic_by_clean_aperture(decoded, *clean_aperture)?;
            }
            // A 0-degree rotation is a no-op; some muxers write the property
            // redundantly.
            isobmff::PrimaryItemTransformProperty::Rotation(rotation)
                if is_identity_rotation(rotation.rotation_ccw_degrees) => {}
            // Per-tile rotation/mirror would require plane-level transforms
            // before pasting (libheif applies them); silently skipping them
            // scrambles tile content, so reject loudly until implemented.
            isobmff::PrimaryItemTransformProperty::Rotation(_)
            | isobmff::PrimaryItemTransformProperty::Mirror(_) => {
                return Err(DecodeHeicError::InvalidDecodedFrame {
                    detail: "grid tile irot/imir transforms are not supported".to_string(),
                });
            }
        }
    }
    Ok(decoded)
}

fn heic_clean_aperture_crop_preserves_chroma_phase(
    layout: HeicPixelLayout,
    width: u32,
    height: u32,
    clean_aperture: isobmff::ImageCleanApertureProperty,
) -> bool {
    let (subsample_x, subsample_y) = heic_chroma_subsampling(layout);
    if subsample_x == 1 && subsample_y == 1 {
        return true;
    }
    let Ok(crop) = clean_aperture_crop_bounds(width, height, clean_aperture) else {
        return false;
    };
    crop.left % i128::from(subsample_x) == 0 && crop.top % i128::from(subsample_y) == 0
}

#[derive(Clone, Copy, Debug, Default)]
struct HeicColrOverride {
    ycbcr_range: Option<YCbCrRange>,
    ycbcr_matrix: Option<YCbCrMatrixCoefficients>,
}

impl HeicColrOverride {
    fn from_colr(colr: &isobmff::PrimaryItemColorProperties) -> Self {
        Self {
            ycbcr_range: ycbcr_range_override_from_primary_colr(colr),
            ycbcr_matrix: ycbcr_matrix_override_from_primary_colr(colr),
        }
    }

    fn for_grid(grid_data: &isobmff::HeicGridPrimaryItemData) -> Self {
        let own = Self::from_colr(&grid_data.colr);
        if own.ycbcr_range.is_some() || own.ycbcr_matrix.is_some() {
            return own;
        }
        grid_data
            .tiles
            .first()
            .map_or(own, |tile| Self::from_colr(&tile.colr))
    }

    fn apply(self, decoded: &mut DecodedHeicImage) {
        if let Some(ycbcr_range) = self.ycbcr_range {
            decoded.ycbcr_range = ycbcr_range;
        }
        if let Some(ycbcr_matrix) = self.ycbcr_matrix {
            decoded.ycbcr_matrix = ycbcr_matrix;
        }
    }

    fn apply_to_avif(self, decoded: &mut DecodedAvifImage) {
        if let Some(ycbcr_range) = self.ycbcr_range {
            decoded.ycbcr_range = ycbcr_range;
        }
        if let Some(ycbcr_matrix) = self.ycbcr_matrix {
            decoded.ycbcr_matrix = ycbcr_matrix;
        }
    }
}

const HEIC_YUV444_BAND_PIXELS: u32 = 1 << 18;

struct HeicYuv444Region {
    source: DecodedHeicImage,
    region: chroma_upsampling::HeicRegion,
    colr: HeicColrOverride,
}

impl HeicYuv444Region {
    fn for_each_band<E: From<DecodeHeicError>>(
        &self,
        mut visit: impl FnMut(usize, &DecodedHeicImage) -> Result<(), E>,
    ) -> Result<(), E> {
        let band_height = (HEIC_YUV444_BAND_PIXELS / self.region.width.max(1)).max(1);
        for top in (0..self.region.height).step_by(band_height as usize) {
            let mut band = chroma_upsampling::upsample_heic_region_to_yuv444(
                &self.source,
                chroma_upsampling::HeicRegion {
                    top: self.region.top + top,
                    height: band_height.min(self.region.height - top),
                    ..self.region
                },
            )?;
            self.colr.apply(&mut band);
            visit(top as usize, &band)?;
        }
        Ok(())
    }
}

enum HeicColorSource {
    Planes(DecodedHeicImage),
    Yuv444Region(HeicYuv444Region),
}

impl HeicColorSource {
    fn dimensions(&self) -> (u32, u32) {
        match self {
            Self::Planes(decoded) => (decoded.width, decoded.height),
            Self::Yuv444Region(yuv444) => (yuv444.region.width, yuv444.region.height),
        }
    }

    fn bit_depth(&self) -> Result<u8, DecodeHeicError> {
        heic_bit_depth_for_png_conversion(match self {
            Self::Planes(decoded) => decoded,
            Self::Yuv444Region(yuv444) => &yuv444.source,
        })
    }

    fn crop_by_leading_chroma_aligned_clean_apertures(
        self,
        transforms: &[isobmff::PrimaryItemTransformProperty],
    ) -> Result<(Self, &[isobmff::PrimaryItemTransformProperty]), DecodeError> {
        match self {
            Self::Planes(decoded) => {
                let (decoded, transforms) =
                    crop_heic_by_leading_chroma_aligned_clean_apertures(decoded, transforms)?;
                Ok((Self::Planes(decoded), transforms))
            }
            source => Ok((source, transforms)),
        }
    }

    fn convert<T: Copy>(
        self,
        channels: usize,
        convert: fn(&DecodedHeicImage) -> Result<Vec<T>, DecodeHeicError>,
    ) -> Result<Vec<T>, DecodeHeicError> {
        let yuv444 = match self {
            Self::Planes(decoded) => return convert(&decoded),
            Self::Yuv444Region(yuv444) => yuv444,
        };
        let sample_count =
            heic_sample_count(yuv444.region.width, yuv444.region.height, "4:4:4 region")?
                .checked_mul(channels)
                .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
                    detail: format!(
                        "{}x{} 4:4:4 region output sample count overflows",
                        yuv444.region.width, yuv444.region.height
                    ),
                })?;
        let mut pixels = Vec::new();
        pixels
            .try_reserve_exact(sample_count)
            .map_err(|_| DecodeHeicError::AllocationFailed {
                stage: "4:4:4 region conversion",
            })?;
        yuv444.for_each_band(|_, band| {
            pixels.extend_from_slice(&convert(band)?);
            Ok::<_, DecodeHeicError>(())
        })?;
        Ok(pixels)
    }
}

type HeicPrimaryTransformInput<'t, 'a> = (
    HeicColorSource,
    &'t [isobmff::PrimaryItemTransformProperty],
    Option<Cow<'a, HeicAuxiliaryAlphaPlane>>,
);

fn prepare_heic_color_source<'t, 'a>(
    mut decoded: DecodedHeicImage,
    colr: HeicColrOverride,
    transforms: &'t [isobmff::PrimaryItemTransformProperty],
    auxiliary_alpha: Option<&'a HeicAuxiliaryAlphaPlane>,
) -> Result<HeicPrimaryTransformInput<'t, 'a>, DecodeError> {
    let count = yuv_transforms::libheif_yuv_transform_count(
        decoded.layout,
        decoded.width,
        decoded.height,
        transforms,
    );
    let mut auxiliary_alpha = auxiliary_alpha.map(Cow::Borrowed);
    for (index, transform) in transforms[..count].iter().enumerate() {
        if yuv_transforms::libheif_converts_to_yuv444_before(
            decoded.layout,
            decoded.width,
            decoded.height,
            transform,
        ) {
            let (region, remaining_transforms) = match transform {
                isobmff::PrimaryItemTransformProperty::CleanAperture(clean_aperture) => {
                    auxiliary_alpha = crop_heic_auxiliary_alpha_plane(
                        auxiliary_alpha,
                        decoded.width,
                        decoded.height,
                        *clean_aperture,
                    )?;
                    (
                        heic_region_from_clean_aperture(
                            decoded.width,
                            decoded.height,
                            *clean_aperture,
                        )?,
                        &transforms[index + 1..],
                    )
                }
                _ => (
                    chroma_upsampling::HeicRegion {
                        left: 0,
                        top: 0,
                        width: decoded.width,
                        height: decoded.height,
                    },
                    &transforms[index..],
                ),
            };
            return Ok((
                HeicColorSource::Yuv444Region(HeicYuv444Region {
                    source: decoded,
                    region,
                    colr,
                }),
                remaining_transforms,
                auxiliary_alpha,
            ));
        }
        auxiliary_alpha = transform_heic_auxiliary_alpha_plane(
            auxiliary_alpha,
            decoded.width,
            decoded.height,
            transform,
        )?;
        decoded = yuv_transforms::transform_heic_planes(decoded, transform)?;
    }
    colr.apply(&mut decoded);
    Ok((
        HeicColorSource::Planes(decoded),
        &transforms[count..],
        auxiliary_alpha,
    ))
}

fn transform_heic_auxiliary_alpha_plane<'a>(
    alpha: Option<Cow<'a, HeicAuxiliaryAlphaPlane>>,
    width: u32,
    height: u32,
    transform: &isobmff::PrimaryItemTransformProperty,
) -> Result<Option<Cow<'a, HeicAuxiliaryAlphaPlane>>, DecodeError> {
    if let isobmff::PrimaryItemTransformProperty::CleanAperture(clean_aperture) = transform {
        return crop_heic_auxiliary_alpha_plane(alpha, width, height, *clean_aperture);
    }
    let Some(alpha) = alpha else {
        return Ok(None);
    };
    validate_auxiliary_alpha_plane(&alpha, width, height)?;
    let plane = yuv_transforms::reorient_samples(
        &alpha.samples,
        alpha.width,
        alpha.height,
        transform,
        "auxiliary alpha",
    )?;
    Ok(Some(Cow::Owned(HeicAuxiliaryAlphaPlane {
        width: plane.width,
        height: plane.height,
        bit_depth: alpha.bit_depth,
        samples: plane.samples,
    })))
}

fn heic_region_from_clean_aperture(
    width: u32,
    height: u32,
    clean_aperture: isobmff::ImageCleanApertureProperty,
) -> Result<chroma_upsampling::HeicRegion, DecodeError> {
    let crop = clean_aperture_crop_bounds(width, height, clean_aperture)?;
    let left = u32::try_from(crop.left).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
        detail: format!("clean-aperture left bound is out of range: {}", crop.left),
    })?;
    let top = u32::try_from(crop.top).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
        detail: format!("clean-aperture top bound is out of range: {}", crop.top),
    })?;
    Ok(chroma_upsampling::HeicRegion {
        left,
        top,
        width: crop.width,
        height: crop.height,
    })
}

fn crop_heic_auxiliary_alpha_plane<'a>(
    alpha: Option<Cow<'a, HeicAuxiliaryAlphaPlane>>,
    width: u32,
    height: u32,
    clean_aperture: isobmff::ImageCleanApertureProperty,
) -> Result<Option<Cow<'a, HeicAuxiliaryAlphaPlane>>, DecodeError> {
    let Some(alpha) = alpha else {
        return Ok(None);
    };
    validate_auxiliary_alpha_plane(&alpha, width, height)?;
    let region = heic_region_from_clean_aperture(width, height, clean_aperture)?;
    let plane = extract_cropped_heic_plane(
        &alpha.samples,
        alpha.width as usize,
        region.left,
        region.top,
        region.width,
        region.height,
        "auxiliary alpha",
    )?;
    Ok(Some(Cow::Owned(HeicAuxiliaryAlphaPlane {
        width: plane.width,
        height: plane.height,
        bit_depth: alpha.bit_depth,
        samples: plane.samples,
    })))
}

fn crop_heic_by_leading_chroma_aligned_clean_apertures(
    mut decoded: DecodedHeicImage,
    mut transforms: &[isobmff::PrimaryItemTransformProperty],
) -> Result<(DecodedHeicImage, &[isobmff::PrimaryItemTransformProperty]), DecodeError> {
    while let Some(isobmff::PrimaryItemTransformProperty::CleanAperture(clean_aperture)) =
        transforms.first()
    {
        if !heic_clean_aperture_crop_preserves_chroma_phase(
            decoded.layout,
            decoded.width,
            decoded.height,
            *clean_aperture,
        ) {
            break;
        }
        decoded = crop_heic_by_clean_aperture(decoded, *clean_aperture)?;
        transforms = &transforms[1..];
    }
    Ok((decoded, transforms))
}

fn crop_heic_by_clean_aperture(
    decoded: DecodedHeicImage,
    clean_aperture: isobmff::ImageCleanApertureProperty,
) -> Result<DecodedHeicImage, DecodeHeicError> {
    let crop = clean_aperture_crop_bounds(decoded.width, decoded.height, clean_aperture).map_err(
        |source| DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "grid tile clean-aperture crop is invalid for {}x{}: {source}",
                decoded.width, decoded.height
            ),
        },
    )?;
    let crop_width = crop.width;
    let crop_height = crop.height;
    let crop_left = u32::try_from(crop.left).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
        detail: format!(
            "grid tile clean-aperture left bound is out of range: {}",
            crop.left
        ),
    })?;
    let crop_top = u32::try_from(crop.top).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
        detail: format!(
            "grid tile clean-aperture top bound is out of range: {}",
            crop.top
        ),
    })?;

    if crop_left == 0
        && crop_top == 0
        && crop_width == decoded.width
        && crop_height == decoded.height
    {
        return Ok(decoded);
    }

    validate_heic_plane_dimensions(
        &decoded.y_plane,
        decoded.width,
        decoded.height,
        "grid tile Y",
    )?;
    let y_stride = usize::try_from(decoded.y_plane.width).map_err(|_| {
        DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "grid tile Y width {} cannot be represented for clap crop",
                decoded.y_plane.width
            ),
        }
    })?;
    let y_plane = extract_cropped_heic_plane(
        &decoded.y_plane.samples,
        y_stride,
        crop_left,
        crop_top,
        crop_width,
        crop_height,
        "grid tile Y",
    )?;

    if decoded.layout == HeicPixelLayout::Yuv400 {
        return Ok(DecodedHeicImage {
            width: crop_width,
            height: crop_height,
            y_plane,
            ..decoded
        });
    }

    let (u_plane, v_plane, expected_chroma_width, expected_chroma_height) =
        require_heic_chroma_planes(&decoded)?;
    validate_heic_plane_dimensions(
        u_plane,
        expected_chroma_width,
        expected_chroma_height,
        "grid tile U",
    )?;
    validate_heic_plane_dimensions(
        v_plane,
        expected_chroma_width,
        expected_chroma_height,
        "grid tile V",
    )?;

    let (subsample_x, subsample_y) = heic_chroma_subsampling(decoded.layout);
    let chroma_crop_left = crop_left / subsample_x;
    let chroma_crop_top = crop_top / subsample_y;
    let chroma_crop_width = crop_width.div_ceil(subsample_x);
    let chroma_crop_height = crop_height.div_ceil(subsample_y);
    let u_stride =
        usize::try_from(u_plane.width).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "grid tile U width {} cannot be represented for clap crop",
                u_plane.width
            ),
        })?;
    let v_stride =
        usize::try_from(v_plane.width).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "grid tile V width {} cannot be represented for clap crop",
                v_plane.width
            ),
        })?;
    let cropped_u = extract_cropped_heic_plane(
        &u_plane.samples,
        u_stride,
        chroma_crop_left,
        chroma_crop_top,
        chroma_crop_width,
        chroma_crop_height,
        "grid tile U",
    )?;
    let cropped_v = extract_cropped_heic_plane(
        &v_plane.samples,
        v_stride,
        chroma_crop_left,
        chroma_crop_top,
        chroma_crop_width,
        chroma_crop_height,
        "grid tile V",
    )?;

    Ok(DecodedHeicImage {
        width: crop_width,
        height: crop_height,
        y_plane,
        u_plane: Some(cropped_u),
        v_plane: Some(cropped_v),
        ..decoded
    })
}

fn paste_heic_plane_with_clip(
    source: &HeicPlane,
    destination: &mut HeicPlane,
    x_origin: u32,
    y_origin: u32,
    plane: &'static str,
) -> Result<(), DecodeHeicError> {
    if x_origin >= destination.width || y_origin >= destination.height {
        return Ok(());
    }

    let source_width =
        usize::try_from(source.width).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!("{plane} plane width {} cannot be represented", source.width),
        })?;
    let source_height =
        usize::try_from(source.height).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "{plane} plane height {} cannot be represented",
                source.height
            ),
        })?;
    let destination_width =
        usize::try_from(destination.width).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "{plane} destination width {} cannot be represented",
                destination.width
            ),
        })?;
    let destination_height =
        usize::try_from(destination.height).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "{plane} destination height {} cannot be represented",
                destination.height
            ),
        })?;
    let x_origin_usize =
        usize::try_from(x_origin).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!("{plane} x-origin {x_origin} cannot be represented"),
        })?;
    let y_origin_usize =
        usize::try_from(y_origin).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!("{plane} y-origin {y_origin} cannot be represented"),
        })?;

    let source_sample_count = source_width.checked_mul(source_height).ok_or_else(|| {
        DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "{plane} source sample count overflow for {}x{}",
                source.width, source.height
            ),
        }
    })?;
    if source.samples.len() != source_sample_count {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "{plane} source plane has {} samples, expected {source_sample_count}",
                source.samples.len()
            ),
        });
    }

    let destination_sample_count = destination_width
        .checked_mul(destination_height)
        .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "{plane} destination sample count overflow for {}x{}",
                destination.width, destination.height
            ),
        })?;
    if destination.samples.len() != destination_sample_count {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "{plane} destination plane has {} samples, expected {destination_sample_count}",
                destination.samples.len()
            ),
        });
    }

    let remaining_width = destination_width - x_origin_usize;
    let copy_width = source_width.min(remaining_width);
    if copy_width == 0 {
        return Ok(());
    }
    let max_rows = source_height.min(destination_height - y_origin_usize);
    for row in 0..max_rows {
        let source_start =
            row.checked_mul(source_width)
                .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
                    detail: format!("{plane} source row index overflow at row {row}"),
                })?;
        let source_end = source_start.checked_add(copy_width).ok_or_else(|| {
            DecodeHeicError::InvalidDecodedFrame {
                detail: format!("{plane} source row end overflow at row {row}"),
            }
        })?;

        let destination_row = y_origin_usize.checked_add(row).ok_or_else(|| {
            DecodeHeicError::InvalidDecodedFrame {
                detail: format!("{plane} destination row overflow at row {row}"),
            }
        })?;
        let destination_start = destination_row
            .checked_mul(destination_width)
            .and_then(|offset| offset.checked_add(x_origin_usize))
            .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
                detail: format!("{plane} destination row start overflow at row {row}"),
            })?;
        let destination_end = destination_start.checked_add(copy_width).ok_or_else(|| {
            DecodeHeicError::InvalidDecodedFrame {
                detail: format!("{plane} destination row end overflow at row {row}"),
            }
        })?;

        destination.samples[destination_start..destination_end]
            .copy_from_slice(&source.samples[source_start..source_end]);
    }

    Ok(())
}

fn validate_decoded_heic_geometry_against_ispe(
    metadata: &DecodedHeicImageMetadata,
    expected_width: u32,
    expected_height: u32,
) -> Result<(), DecodeHeicError> {
    if metadata.width != expected_width || metadata.height != expected_height {
        return Err(DecodeHeicError::DecodedGeometryMismatch {
            expected_width,
            expected_height,
            actual_width: metadata.width,
            actual_height: metadata.height,
        });
    }

    Ok(())
}

fn validate_decoded_heic_image_against_metadata(
    decoded: &DecodedHeicImage,
    metadata: &DecodedHeicImageMetadata,
) -> Result<(), DecodeHeicError> {
    if decoded.width != metadata.width || decoded.height != metadata.height {
        return Err(DecodeHeicError::DecodedGeometryMismatch {
            expected_width: metadata.width,
            expected_height: metadata.height,
            actual_width: decoded.width,
            actual_height: decoded.height,
        });
    }

    if decoded.layout != metadata.layout {
        return Err(DecodeHeicError::DecodedLayoutMismatch {
            expected: metadata.layout,
            actual: decoded.layout,
        });
    }

    if decoded.bit_depth_luma != metadata.bit_depth_luma
        || decoded.bit_depth_chroma != metadata.bit_depth_chroma
    {
        return Err(DecodeHeicError::DecodedBitDepthMismatch {
            expected_luma: metadata.bit_depth_luma,
            expected_chroma: metadata.bit_depth_chroma,
            actual_luma: decoded.bit_depth_luma,
            actual_chroma: decoded.bit_depth_chroma,
        });
    }

    Ok(())
}

fn decode_hevc_stream_to_image(stream: &[u8]) -> Result<DecodedHeicImage, DecodeHeicError> {
    let parsed_nals = parse_length_prefixed_hevc_nal_units(stream)?;
    if !parsed_nals
        .iter()
        .any(|nal| nal.class() == HevcNalClass::Vcl)
    {
        return Err(DecodeHeicError::MissingVclNalUnit);
    }

    let decoded = heic_decoder::hevc::decode(stream).map_err(|err| match err {
        heic_decoder::HevcError::AllocationFailed => DecodeHeicError::AllocationFailed {
            stage: "HEVC frame",
        },
        err => DecodeHeicError::BackendDecodeFailed {
            detail: err.to_string(),
        },
    })?;
    heic_frame_to_internal_image(decoded)
}

fn heic_frame_to_internal_image(frame: HeicFrame) -> Result<DecodedHeicImage, DecodeHeicError> {
    let width = frame.cropped_width();
    let height = frame.cropped_height();
    if width == 0 || height == 0 {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!("cropped geometry must be non-zero, got {width}x{height}"),
        });
    }

    let layout = heic_layout_from_sps_chroma_array_type(frame.chroma_format)?;
    let bit_depth = frame.bit_depth;
    let ycbcr_range = if frame.full_range {
        YCbCrRange::Full
    } else {
        YCbCrRange::Limited
    };
    let ycbcr_matrix = YCbCrMatrixCoefficients {
        matrix_coefficients: u16::from(frame.matrix_coeffs),
        colour_primaries: u16::from(frame.colour_primaries),
    };
    let full_width = frame.width;
    let full_height = frame.height;
    let crop_left = frame.crop_left;
    let crop_right = frame.crop_right;
    let crop_top = frame.crop_top;
    let crop_bottom = frame.crop_bottom;
    let y_stride = frame.y_stride();
    let c_stride = frame.c_stride();

    let y_plane = materialize_heic_plane(
        frame.y_plane,
        y_stride,
        full_width,
        full_height,
        crop_left,
        crop_top,
        width,
        height,
        "Y",
    )?;

    let (u_plane, v_plane) = match layout {
        HeicPixelLayout::Yuv400 => (None, None),
        HeicPixelLayout::Yuv420 | HeicPixelLayout::Yuv422 | HeicPixelLayout::Yuv444 => {
            let (subsample_x, subsample_y) = heic_chroma_subsampling(layout);
            if !crop_left.is_multiple_of(subsample_x)
                || !crop_right.is_multiple_of(subsample_x)
                || !crop_top.is_multiple_of(subsample_y)
                || !crop_bottom.is_multiple_of(subsample_y)
            {
                return Err(DecodeHeicError::InvalidDecodedFrame {
                    detail: format!(
                        "chroma crop alignment mismatch for layout {layout:?}: crop=({}, {}, {}, {})",
                        crop_left, crop_right, crop_top, crop_bottom
                    ),
                });
            }

            let chroma_width = width.div_ceil(subsample_x);
            let chroma_height = height.div_ceil(subsample_y);
            let chroma_full_width = full_width.div_ceil(subsample_x);
            let chroma_full_height = full_height.div_ceil(subsample_y);
            let chroma_crop_left = crop_left / subsample_x;
            let chroma_crop_top = crop_top / subsample_y;

            let cb_plane = materialize_heic_plane(
                frame.cb_plane,
                c_stride,
                chroma_full_width,
                chroma_full_height,
                chroma_crop_left,
                chroma_crop_top,
                chroma_width,
                chroma_height,
                "U",
            )?;
            let cr_plane = materialize_heic_plane(
                frame.cr_plane,
                c_stride,
                chroma_full_width,
                chroma_full_height,
                chroma_crop_left,
                chroma_crop_top,
                chroma_width,
                chroma_height,
                "V",
            )?;
            (Some(cb_plane), Some(cr_plane))
        }
    };

    Ok(DecodedHeicImage {
        width,
        height,
        bit_depth_luma: bit_depth,
        bit_depth_chroma: bit_depth,
        layout,
        ycbcr_range,
        ycbcr_matrix,
        y_plane,
        u_plane,
        v_plane,
    })
}

fn heic_chroma_subsampling(layout: HeicPixelLayout) -> (u32, u32) {
    match layout {
        HeicPixelLayout::Yuv400 | HeicPixelLayout::Yuv444 => (1, 1),
        HeicPixelLayout::Yuv420 => (2, 2),
        HeicPixelLayout::Yuv422 => (2, 1),
    }
}

#[allow(clippy::too_many_arguments)]
fn materialize_heic_plane(
    samples: Vec<u16>,
    stride: usize,
    source_width: u32,
    source_height: u32,
    crop_left: u32,
    crop_top: u32,
    width: u32,
    height: u32,
    plane: &'static str,
) -> Result<HeicPlane, DecodeHeicError> {
    let width_usize = usize::try_from(width).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
        detail: format!("{plane} plane width does not fit in usize ({width})"),
    })?;
    let expected_samples = heic_sample_count(width, height, plane)?;
    if crop_left == 0
        && crop_top == 0
        && width == source_width
        && height == source_height
        && stride == width_usize
        && samples.len() == expected_samples
    {
        return Ok(HeicPlane {
            width,
            height,
            samples,
        });
    }

    extract_cropped_heic_plane(&samples, stride, crop_left, crop_top, width, height, plane)
}

fn extract_cropped_heic_plane(
    source: &[u16],
    stride: usize,
    crop_left: u32,
    crop_top: u32,
    width: u32,
    height: u32,
    plane: &'static str,
) -> Result<HeicPlane, DecodeHeicError> {
    let width_usize = usize::try_from(width).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
        detail: format!("{plane} plane width does not fit in usize ({width})"),
    })?;
    let height_usize =
        usize::try_from(height).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!("{plane} plane height does not fit in usize ({height})"),
        })?;
    let crop_left_usize =
        usize::try_from(crop_left).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!("{plane} plane crop_left does not fit in usize ({crop_left})"),
        })?;
    let crop_top_usize =
        usize::try_from(crop_top).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!("{plane} plane crop_top does not fit in usize ({crop_top})"),
        })?;

    let row_end = crop_left_usize
        .checked_add(width_usize)
        .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "{plane} plane row bound overflows: crop_left={crop_left_usize}, width={width_usize}"
            ),
        })?;
    if row_end > stride {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "{plane} plane stride {stride} smaller than crop+width bound {row_end}"
            ),
        });
    }

    let expected_samples = width_usize.checked_mul(height_usize).ok_or_else(|| {
        DecodeHeicError::InvalidDecodedFrame {
            detail: format!("{plane} plane sample count overflow for {width_usize}x{height_usize}"),
        }
    })?;
    let mut samples = Vec::new();
    samples
        .try_reserve_exact(expected_samples)
        .map_err(|_| DecodeHeicError::AllocationFailed { stage: plane })?;

    for row in 0..height_usize {
        let src_row = crop_top_usize.checked_add(row).ok_or_else(|| {
            DecodeHeicError::InvalidDecodedFrame {
                detail: format!(
                    "{plane} plane row index overflow: crop_top={crop_top_usize}, row={row}"
                ),
            }
        })?;
        let src_start = src_row
            .checked_mul(stride)
            .and_then(|offset| offset.checked_add(crop_left_usize))
            .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
                detail: format!(
                    "{plane} plane source index overflow at row {row} (stride={stride}, crop_left={crop_left_usize})"
                ),
            })?;
        let src_end = src_start
            .checked_add(width_usize)
            .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
                detail: format!(
                    "{plane} plane source row end overflow at row {row} (start={src_start}, width={width_usize})"
                ),
            })?;
        if src_end > source.len() {
            return Err(DecodeHeicError::InvalidDecodedFrame {
                detail: format!(
                    "{plane} plane row {row} exceeds decoded buffer: end={src_end}, available={}",
                    source.len()
                ),
            });
        }
        samples.extend_from_slice(&source[src_start..src_end]);
    }

    Ok(HeicPlane {
        width,
        height,
        samples,
    })
}

fn assemble_heic_hevc_stream_from_components(
    hvcc: &isobmff::HevcDecoderConfigurationBox,
    payload: &[u8],
) -> Result<Vec<u8>, DecodeHeicError> {
    let nal_length_size = hvcc.nal_length_size;
    if !(1..=4).contains(&nal_length_size) {
        return Err(DecodeHeicError::InvalidNalLengthSize { nal_length_size });
    }

    let mut stream = Vec::new();
    append_hvcc_header_nals(&hvcc.nal_arrays, &mut stream)?;
    append_normalized_hevc_payload_nals(payload, usize::from(nal_length_size), &mut stream)?;
    Ok(stream)
}

fn parse_length_prefixed_hevc_nal_units(
    stream: &[u8],
) -> Result<Vec<LengthPrefixedHevcNalUnit<'_>>, DecodeHeicError> {
    let mut units = Vec::new();
    let mut cursor = 0usize;
    while cursor < stream.len() {
        let length_offset = cursor;
        let remaining = stream.len() - cursor;
        if remaining < 4 {
            return Err(DecodeHeicError::TruncatedLengthPrefixedStreamLength {
                offset: length_offset,
                available: remaining,
            });
        }

        let nal_size = u32::from_be_bytes([
            stream[cursor],
            stream[cursor + 1],
            stream[cursor + 2],
            stream[cursor + 3],
        ]) as usize;
        cursor += 4;

        let available = stream.len() - cursor;
        if available < nal_size {
            return Err(DecodeHeicError::TruncatedLengthPrefixedStreamNalUnit {
                offset: cursor,
                declared: nal_size,
                available,
            });
        }

        let nal_offset = cursor;
        let nal_end = cursor + nal_size;
        units.push(LengthPrefixedHevcNalUnit {
            offset: nal_offset,
            bytes: &stream[nal_offset..nal_end],
        });
        cursor = nal_end;
    }

    Ok(units)
}

fn decode_hevc_stream_metadata_from_sps(
    stream: &[u8],
) -> Result<DecodedHeicImageMetadata, DecodeHeicError> {
    for nal_unit in parse_length_prefixed_hevc_nal_units(stream)? {
        if nal_unit.class() != HevcNalClass::ParameterSet {
            continue;
        }
        if nal_unit.nal_unit_type() != Some(NALUnitType::SpsNut) {
            continue;
        }
        return hevc_metadata_from_sps_nal(nal_unit.bytes, nal_unit.offset);
    }

    Err(DecodeHeicError::MissingSpsNalUnit)
}

fn hevc_metadata_from_sps_nal(
    nal_bytes: &[u8],
    nal_offset: usize,
) -> Result<DecodedHeicImageMetadata, DecodeHeicError> {
    let sps = hevc_sps_from_nal(nal_bytes, nal_offset)?;
    hevc_metadata_from_sps(&sps)
}

fn hevc_sps_from_nal(
    nal_bytes: &[u8],
    nal_offset: usize,
) -> Result<heic_decoder::hevc::params::Sps, DecodeHeicError> {
    heic_decoder::hevc::bitstream::parse_single_nal(nal_bytes)
        .and_then(|nal| heic_decoder::hevc::params::parse_sps(&nal.payload))
        .map_err(|err| DecodeHeicError::SpsParseFailed {
            offset: nal_offset,
            detail: err.to_string(),
        })
}

fn hevc_metadata_from_sps(
    sps: &heic_decoder::hevc::params::Sps,
) -> Result<DecodedHeicImageMetadata, DecodeHeicError> {
    let (sub_width_c, sub_height_c) = match sps.chroma_format_idc {
        1 => (2u32, 2u32),
        2 => (2, 1),
        _ => (1, 1),
    };
    let crop_x = sps
        .conf_win_offset
        .0
        .saturating_add(sps.conf_win_offset.1)
        .saturating_mul(sub_width_c);
    let crop_y = sps
        .conf_win_offset
        .2
        .saturating_add(sps.conf_win_offset.3)
        .saturating_mul(sub_height_c);
    let width = sps.pic_width_in_luma_samples.saturating_sub(crop_x);
    let height = sps.pic_height_in_luma_samples.saturating_sub(crop_y);
    if width == 0 || height == 0 {
        return Err(DecodeHeicError::InvalidSpsGeometry {
            width: u64::from(width),
            height: u64::from(height),
        });
    }

    let chroma_array_type = if sps.separate_colour_plane_flag {
        0
    } else {
        sps.chroma_format_idc
    };
    let layout = heic_layout_from_sps_chroma_array_type(chroma_array_type)?;

    Ok(DecodedHeicImageMetadata {
        width,
        height,
        bit_depth_luma: sps.bit_depth_y(),
        bit_depth_chroma: sps.bit_depth_c(),
        layout,
    })
}

#[cfg(feature = "image-integration")]
fn hevc_sps_from_hvcc_nal_arrays(
    hvcc: &isobmff::HevcDecoderConfigurationBox,
) -> Result<Option<heic_decoder::hevc::params::Sps>, DecodeHeicError> {
    for nal_array in &hvcc.nal_arrays {
        for nal_unit in &nal_array.nal_units {
            let unit = LengthPrefixedHevcNalUnit {
                offset: 0,
                bytes: nal_unit,
            };
            if unit.nal_unit_type() != Some(NALUnitType::SpsNut) {
                continue;
            }
            return hevc_sps_from_nal(nal_unit, 0).map(Some);
        }
    }
    Ok(None)
}

fn walk_hevc_nals_from_hvcc_or_payload(
    hvcc: &isobmff::HevcDecoderConfigurationBox,
    payload: &[u8],
    mut visit: impl FnMut(usize, &[u8]) -> Result<bool, DecodeHeicError>,
) -> Result<(), DecodeHeicError> {
    let nal_length_size = hvcc.nal_length_size;
    if !(1..=4).contains(&nal_length_size) {
        return Err(DecodeHeicError::InvalidNalLengthSize { nal_length_size });
    }
    for nal_array in &hvcc.nal_arrays {
        for nal_unit in &nal_array.nal_units {
            if visit(0, nal_unit)? {
                return Ok(());
            }
        }
    }
    walk_length_prefixed_payload_nals(payload, usize::from(nal_length_size), visit)
}

#[cfg(feature = "image-integration")]
fn hevc_metadata_from_hvcc_nal_arrays(
    hvcc: &isobmff::HevcDecoderConfigurationBox,
) -> Result<Option<DecodedHeicImageMetadata>, DecodeHeicError> {
    hevc_sps_from_hvcc_nal_arrays(hvcc)?
        .map(|sps| hevc_metadata_from_sps(&sps))
        .transpose()
}

#[cfg(feature = "image-integration")]
fn decode_hevc_sps_from_hvcc_or_payload(
    hvcc: &isobmff::HevcDecoderConfigurationBox,
    payload: &[u8],
) -> Result<heic_decoder::hevc::params::Sps, DecodeHeicError> {
    let nal_length_size = hvcc.nal_length_size;
    if !(1..=4).contains(&nal_length_size) {
        return Err(DecodeHeicError::InvalidNalLengthSize { nal_length_size });
    }
    if let Some(sps) = hevc_sps_from_hvcc_nal_arrays(hvcc)? {
        return Ok(sps);
    }

    let mut sps = None;
    walk_length_prefixed_payload_nals(payload, usize::from(nal_length_size), |offset, nal| {
        let unit = LengthPrefixedHevcNalUnit { offset, bytes: nal };
        if unit.nal_unit_type() != Some(NALUnitType::SpsNut) {
            return Ok(false);
        }
        sps = Some(hevc_sps_from_nal(nal, offset)?);
        Ok(true)
    })?;
    sps.ok_or(DecodeHeicError::MissingSpsNalUnit)
}

#[cfg(feature = "image-integration")]
fn decode_hevc_metadata_from_hvcc_or_payload(
    hvcc: &isobmff::HevcDecoderConfigurationBox,
    payload: &[u8],
) -> Result<DecodedHeicImageMetadata, DecodeHeicError> {
    let sps = decode_hevc_sps_from_hvcc_or_payload(hvcc, payload)?;
    hevc_metadata_from_sps(&sps)
}

fn heic_layout_from_sps_chroma_array_type(
    chroma_array_type: u8,
) -> Result<HeicPixelLayout, DecodeHeicError> {
    match chroma_array_type {
        0 => Ok(HeicPixelLayout::Yuv400),
        1 => Ok(HeicPixelLayout::Yuv420),
        2 => Ok(HeicPixelLayout::Yuv422),
        3 => Ok(HeicPixelLayout::Yuv444),
        _ => Err(DecodeHeicError::UnsupportedSpsChromaArrayType { chroma_array_type }),
    }
}

const FTYP_BOX_TYPE: [u8; 4] = *b"ftyp";
const META_BOX_TYPE: [u8; 4] = *b"meta";
const IDAT_BOX_TYPE: [u8; 4] = *b"idat";
const UUID_BOX_TYPE: [u8; 4] = *b"uuid";
const BASIC_BOX_HEADER_SIZE: usize = 8;
const LARGE_BOX_SIZE_FIELD_SIZE: usize = 8;
const UUID_EXTENDED_TYPE_SIZE: usize = 16;
const TOP_LEVEL_BOX_HEADER_PROBE_SIZE: usize =
    BASIC_BOX_HEADER_SIZE + LARGE_BOX_SIZE_FIELD_SIZE + UUID_EXTENDED_TYPE_SIZE;
const GENERIC_COMPRESSION_TYPE_BROTLI: [u8; 4] = *b"brot";
const GENERIC_COMPRESSION_TYPE_ZLIB: [u8; 4] = *b"zlib";
const GENERIC_COMPRESSION_TYPE_DEFLATE: [u8; 4] = *b"defl";
const GENERIC_COMPRESSED_UNIT_FULL_ITEM: u8 = 0;
const GENERIC_COMPRESSED_UNIT_IMAGE: u8 = 1;
const GENERIC_COMPRESSED_UNIT_IMAGE_TILE: u8 = 2;
const GENERIC_COMPRESSED_UNIT_IMAGE_ROW: u8 = 3;
const GENERIC_COMPRESSED_UNIT_IMAGE_PIXEL: u8 = 4;
const ICEF_OFFSET_BITS_TABLE: [u8; 5] = [0, 16, 24, 32, 64];
const ICEF_SIZE_BITS_TABLE: [u8; 5] = [8, 16, 24, 32, 64];
const AV01_ITEM_TYPE: [u8; 4] = *b"av01";
const HVC1_ITEM_TYPE: [u8; 4] = *b"hvc1";
const HEV1_ITEM_TYPE: [u8; 4] = *b"hev1";
const GRID_ITEM_TYPE: [u8; 4] = *b"grid";
const AUXL_REFERENCE_TYPE: [u8; 4] = *b"auxl";
const CDSC_REFERENCE_TYPE: [u8; 4] = *b"cdsc";
const EXIF_ITEM_TYPE: [u8; 4] = *b"Exif";
const MIME_ITEM_TYPE: [u8; 4] = *b"mime";
const EXIF_ORIENTATION_TAG: u16 = 0x0112;
const EXIF_HEADER: &[u8] = b"Exif\0\0";
const TIFF_TAG_TYPE_SHORT: u16 = 3;
const TIFF_MAGIC_NUMBER: u16 = 42;
const EXIF_CONTENT_TYPE_APPLICATION_EXIF: &[u8] = b"application/exif";
const EXIF_CONTENT_TYPE_IMAGE_TIFF: &[u8] = b"image/tiff";
const AUXC_PROPERTY_TYPE: [u8; 4] = *b"auxC";
const AV1C_PROPERTY_TYPE: [u8; 4] = *b"av1C";
const HVCC_PROPERTY_TYPE: [u8; 4] = *b"hvcC";
const UNCOMPRESSED_SAMPLING_NO_SUBSAMPLING: u8 = 0;
const UNCOMPRESSED_SAMPLING_422: u8 = 1;
const UNCOMPRESSED_SAMPLING_420: u8 = 2;
const UNCOMPRESSED_INTERLEAVE_COMPONENT: u8 = 0;
const UNCOMPRESSED_INTERLEAVE_PIXEL: u8 = 1;
const UNCOMPRESSED_INTERLEAVE_MIXED: u8 = 2;
const UNCOMPRESSED_INTERLEAVE_ROW: u8 = 3;
const UNCOMPRESSED_INTERLEAVE_TILE_COMPONENT: u8 = 4;
const UNCOMPRESSED_INTERLEAVE_MULTI_Y: u8 = 5;
const UNCOMPRESSED_COMPONENT_FORMAT_UNSIGNED: u8 = 0;
const UNCOMPRESSED_COMPONENT_TYPE_MONOCHROME: u16 = 0;
const UNCOMPRESSED_COMPONENT_TYPE_LUMA: u16 = 1;
const UNCOMPRESSED_COMPONENT_TYPE_CB: u16 = 2;
const UNCOMPRESSED_COMPONENT_TYPE_CR: u16 = 3;
const UNCOMPRESSED_COMPONENT_TYPE_RED: u16 = 4;
const UNCOMPRESSED_COMPONENT_TYPE_GREEN: u16 = 5;
const UNCOMPRESSED_COMPONENT_TYPE_BLUE: u16 = 6;
const UNCOMPRESSED_COMPONENT_TYPE_ALPHA: u16 = 7;
const UNCOMPRESSED_COMPONENT_TYPE_PADDED: u16 = 12;
const UNCOMPRESSED_CHANNEL_COUNT: usize = 8;
const UNCOMPRESSED_CHANNEL_MONO: usize = 0;
const UNCOMPRESSED_CHANNEL_LUMA: usize = 1;
const UNCOMPRESSED_CHANNEL_CB: usize = 2;
const UNCOMPRESSED_CHANNEL_CR: usize = 3;
const UNCOMPRESSED_CHANNEL_RED: usize = 4;
const UNCOMPRESSED_CHANNEL_GREEN: usize = 5;
const UNCOMPRESSED_CHANNEL_BLUE: usize = 6;
const UNCOMPRESSED_CHANNEL_ALPHA: usize = 7;
const ALPHA_AUX_TYPES: [&[u8]; 3] = [
    b"urn:mpeg:avc:2015:auxid:1",
    b"urn:mpeg:hevc:2015:auxid:1",
    b"urn:mpeg:mpegB:cicp:systems:auxiliary:alpha",
];

pub fn primary_item_has_orientation_transform(input: &[u8]) -> bool {
    let Ok(transforms) = isobmff::parse_primary_item_transform_properties(input) else {
        return false;
    };
    transforms_include_orientation(&transforms.transforms)
}

pub fn primary_exif_orientation(input: &[u8]) -> Option<u8> {
    let mut source: Option<&mut dyn RandomAccessSource> = None;
    primary_exif_orientation_from_heif(input, &mut source)
        .and_then(|orientation| u8::try_from(orientation).ok())
        .filter(|orientation| (1..=8).contains(orientation))
}

pub fn exif_orientation_hint(input: &[u8]) -> ExifOrientationHint {
    ExifOrientationHint {
        exif_orientation: primary_exif_orientation(input),
        primary_item_has_orientation_transform: primary_item_has_orientation_transform(input),
    }
}

pub fn primary_exif_orientation_from_path(input_path: &Path) -> Result<Option<u8>, DecodeError> {
    Ok(exif_orientation_hint_from_path(input_path)?.exif_orientation)
}

pub fn exif_orientation_hint_from_path(
    input_path: &Path,
) -> Result<ExifOrientationHint, DecodeError> {
    if !input_path.exists() {
        return Err(DecodeError::Unsupported(format!(
            "Input file does not exist: {}",
            input_path.display()
        )));
    }

    if !path_extension_is_heif(input_path) {
        return Ok(ExifOrientationHint {
            exif_orientation: None,
            primary_item_has_orientation_transform: false,
        });
    }

    let mut source = FileSource::open(input_path).map_err(decode_error_from_source_read_error)?;
    let selected =
        read_selected_top_level_boxes_from_source(&mut source, &[FTYP_BOX_TYPE, META_BOX_TYPE])?;
    let source_family_hint = detect_input_family_from_source_selected_boxes(&selected)?;
    if source_family_hint != Some(HeifInputFamily::Heif) {
        return Ok(ExifOrientationHint {
            exif_orientation: None,
            primary_item_has_orientation_transform: false,
        });
    }

    let input = encode_source_selected_top_level_boxes(&selected);
    let primary_item_has_orientation_transform =
        isobmff::parse_primary_item_transform_properties(&input)
            .map(|transforms| transforms_include_orientation(&transforms.transforms))
            .unwrap_or(false);

    let mut source_handle: Option<&mut dyn RandomAccessSource> = Some(&mut source);
    let exif_orientation = primary_exif_orientation_from_heif(&input, &mut source_handle)
        .and_then(|orientation| u8::try_from(orientation).ok())
        .filter(|orientation| (1..=8).contains(orientation));

    Ok(ExifOrientationHint {
        exif_orientation,
        primary_item_has_orientation_transform,
    })
}

fn is_identity_rotation(rotation_ccw_degrees: u16) -> bool {
    rotation_ccw_degrees.is_multiple_of(360)
}

fn transforms_include_orientation(transforms: &[isobmff::PrimaryItemTransformProperty]) -> bool {
    transforms.iter().any(|transform| {
        matches!(
            transform,
            isobmff::PrimaryItemTransformProperty::Rotation(rotation)
                if !is_identity_rotation(rotation.rotation_ccw_degrees)
        ) || matches!(transform, isobmff::PrimaryItemTransformProperty::Mirror(_))
    })
}

fn primary_exif_orientation_from_heif(
    input: &[u8],
    source: &mut Option<&mut dyn RandomAccessSource>,
) -> Option<u16> {
    for payload in primary_exif_item_payloads(input, source) {
        let Some(orientation) = parse_exif_orientation_from_item_payload(&payload) else {
            continue;
        };
        if (1..=8).contains(&orientation) {
            return Some(orientation);
        }
    }

    None
}

fn primary_exif_item_payloads(
    input: &[u8],
    source: &mut Option<&mut dyn RandomAccessSource>,
) -> Vec<Vec<u8>> {
    let mut payloads = Vec::new();
    let Ok(top_level) = isobmff::parse_boxes(input) else {
        return payloads;
    };
    let Some(meta_box) = find_first_box_by_type(&top_level, META_BOX_TYPE) else {
        return payloads;
    };
    let Ok(meta) = meta_box.parse_meta() else {
        return payloads;
    };
    let Ok(resolved) = meta.resolve_primary_item() else {
        return payloads;
    };
    let Some(iref) = resolved.iref.as_ref() else {
        return payloads;
    };
    let primary_item_id = resolved.primary_item.item_id;

    for reference in &iref.references {
        if reference.reference_type.as_bytes() != CDSC_REFERENCE_TYPE {
            continue;
        }
        if !reference.to_item_ids.contains(&primary_item_id) {
            continue;
        }

        let item_id = reference.from_item_id;
        let Some(item_info) = resolved
            .iinf
            .entries
            .iter()
            .find(|entry| entry.item_id == item_id)
        else {
            continue;
        };
        if !item_info_is_exif_candidate(item_info) {
            continue;
        }

        let Some(location) = resolved
            .iloc
            .items
            .iter()
            .find(|item| item.item_id == item_id)
        else {
            continue;
        };
        if location.data_reference_index != 0 {
            continue;
        }

        if let Some(payload) = extract_heic_item_payload_with_source(input, source, &meta, location)
        {
            payloads.push(payload);
        }
    }

    payloads
}

#[cfg(feature = "image-integration")]
pub(crate) fn primary_exif_tiff_payload(input: &[u8]) -> Option<Vec<u8>> {
    let mut source: Option<&mut dyn RandomAccessSource> = None;
    for payload in primary_exif_item_payloads(input, &mut source) {
        if let Some(tiff_start) = exif_item_payload_tiff_start(&payload) {
            return Some(payload[tiff_start..].to_vec());
        }
    }
    None
}

fn item_info_is_exif_candidate(item_info: &isobmff::ItemInfoEntryBox) -> bool {
    let Some(item_type) = item_info.item_type else {
        return false;
    };
    if item_type.as_bytes() == EXIF_ITEM_TYPE {
        return true;
    }
    if item_type.as_bytes() != MIME_ITEM_TYPE {
        return false;
    }

    if bytes_eq_ignore_ascii_case(&item_info.item_name, b"Exif") {
        return true;
    }
    let Some(content_type) = item_info.content_type.as_deref() else {
        return false;
    };
    bytes_eq_ignore_ascii_case(content_type, EXIF_CONTENT_TYPE_APPLICATION_EXIF)
        || bytes_eq_ignore_ascii_case(content_type, EXIF_CONTENT_TYPE_IMAGE_TIFF)
}

fn bytes_eq_ignore_ascii_case(lhs: &[u8], rhs: &[u8]) -> bool {
    lhs.len() == rhs.len()
        && lhs
            .iter()
            .zip(rhs)
            .all(|(left, right)| left.eq_ignore_ascii_case(right))
}

fn exif_orientation_to_primary_item_transforms(
    orientation: u16,
) -> Option<Vec<isobmff::PrimaryItemTransformProperty>> {
    use isobmff::{
        ImageMirrorDirection, ImageMirrorProperty, ImageRotationProperty,
        PrimaryItemTransformProperty,
    };

    let mirror_horizontal = || {
        PrimaryItemTransformProperty::Mirror(ImageMirrorProperty {
            direction: ImageMirrorDirection::Horizontal,
        })
    };
    let mirror_vertical = || {
        PrimaryItemTransformProperty::Mirror(ImageMirrorProperty {
            direction: ImageMirrorDirection::Vertical,
        })
    };
    let rotate_ccw = |rotation_ccw_degrees| {
        PrimaryItemTransformProperty::Rotation(ImageRotationProperty {
            rotation_ccw_degrees,
        })
    };

    match orientation {
        1 => Some(Vec::new()),
        2 => Some(vec![mirror_horizontal()]),
        3 => Some(vec![rotate_ccw(180)]),
        4 => Some(vec![mirror_vertical()]),
        5 => Some(vec![mirror_horizontal(), rotate_ccw(90)]),
        6 => Some(vec![rotate_ccw(270)]),
        7 => Some(vec![mirror_horizontal(), rotate_ccw(270)]),
        8 => Some(vec![rotate_ccw(90)]),
        _ => None,
    }
}

fn parse_exif_orientation_from_item_payload(payload: &[u8]) -> Option<u16> {
    for tiff_start in exif_item_payload_tiff_start_candidates(payload) {
        let Some(orientation) = parse_exif_orientation_from_tiff(payload, tiff_start) else {
            continue;
        };
        if (1..=8).contains(&orientation) {
            return Some(orientation);
        }
    }
    None
}

fn exif_item_payload_tiff_start_candidates(payload: &[u8]) -> Vec<usize> {
    let mut candidates = Vec::new();
    if payload.len() >= 4
        && let Ok(prefix) = <[u8; 4]>::try_from(&payload[0..4])
    {
        let tiff_offset = usize::try_from(u32::from_be_bytes(prefix)).ok();
        if let Some(tiff_start) = tiff_offset.and_then(|offset| 4_usize.checked_add(offset)) {
            candidates.push(tiff_start);
        }
    }
    if let Some(tiff_start) = find_subslice(payload, EXIF_HEADER)
        .and_then(|header_start| header_start.checked_add(EXIF_HEADER.len()))
        && !candidates.contains(&tiff_start)
    {
        candidates.push(tiff_start);
    }
    if !candidates.contains(&0) {
        candidates.push(0);
    }
    candidates
}

#[cfg(feature = "image-integration")]
fn exif_item_payload_tiff_start(payload: &[u8]) -> Option<usize> {
    exif_item_payload_tiff_start_candidates(payload)
        .into_iter()
        .find(|&tiff_start| tiff_byte_order_at(payload, tiff_start).is_some())
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TiffByteOrder {
    LittleEndian,
    BigEndian,
}

fn tiff_byte_order_at(payload: &[u8], tiff_start: usize) -> Option<TiffByteOrder> {
    let byte_order = payload.get(tiff_start..tiff_start.checked_add(2)?)?;
    let byte_order = match byte_order {
        b"II" => TiffByteOrder::LittleEndian,
        b"MM" => TiffByteOrder::BigEndian,
        _ => return None,
    };

    let magic = read_tiff_u16(payload, tiff_start.checked_add(2)?, byte_order)?;
    if magic != TIFF_MAGIC_NUMBER {
        return None;
    }
    Some(byte_order)
}

fn parse_exif_orientation_from_tiff(payload: &[u8], tiff_start: usize) -> Option<u16> {
    let byte_order = tiff_byte_order_at(payload, tiff_start)?;
    let first_ifd_offset = read_tiff_u32(payload, tiff_start.checked_add(4)?, byte_order)?;
    let first_ifd_offset = usize::try_from(first_ifd_offset).ok()?;
    let first_ifd = tiff_start.checked_add(first_ifd_offset)?;
    parse_exif_orientation_from_ifd(payload, tiff_start, first_ifd, byte_order)
}

fn parse_exif_orientation_from_ifd(
    payload: &[u8],
    tiff_start: usize,
    ifd_offset: usize,
    byte_order: TiffByteOrder,
) -> Option<u16> {
    let entry_count = usize::from(read_tiff_u16(payload, ifd_offset, byte_order)?);
    let entries_start = ifd_offset.checked_add(2)?;

    for entry_index in 0..entry_count {
        let entry_offset = entries_start.checked_add(entry_index.checked_mul(12)?)?;
        let tag = read_tiff_u16(payload, entry_offset, byte_order)?;
        if tag != EXIF_ORIENTATION_TAG {
            continue;
        }

        let field_type = read_tiff_u16(payload, entry_offset.checked_add(2)?, byte_order)?;
        let value_count = read_tiff_u32(payload, entry_offset.checked_add(4)?, byte_order)?;
        if field_type != TIFF_TAG_TYPE_SHORT || value_count == 0 {
            continue;
        }

        let orientation = if value_count == 1 {
            read_tiff_u16(payload, entry_offset.checked_add(8)?, byte_order)?
        } else {
            let value_offset = read_tiff_u32(payload, entry_offset.checked_add(8)?, byte_order)?;
            let value_offset = usize::try_from(value_offset).ok()?;
            let value_position = tiff_start.checked_add(value_offset)?;
            read_tiff_u16(payload, value_position, byte_order)?
        };

        if (1..=8).contains(&orientation) {
            return Some(orientation);
        }
    }

    None
}

fn read_tiff_u16(payload: &[u8], offset: usize, byte_order: TiffByteOrder) -> Option<u16> {
    let bytes = payload.get(offset..offset.checked_add(2)?)?;
    let bytes: [u8; 2] = bytes.try_into().ok()?;
    Some(match byte_order {
        TiffByteOrder::LittleEndian => u16::from_le_bytes(bytes),
        TiffByteOrder::BigEndian => u16::from_be_bytes(bytes),
    })
}

fn read_tiff_u32(payload: &[u8], offset: usize, byte_order: TiffByteOrder) -> Option<u32> {
    let bytes = payload.get(offset..offset.checked_add(4)?)?;
    let bytes: [u8; 4] = bytes.try_into().ok()?;
    Some(match byte_order {
        TiffByteOrder::LittleEndian => u32::from_le_bytes(bytes),
        TiffByteOrder::BigEndian => u32::from_be_bytes(bytes),
    })
}

fn decode_primary_avif_auxiliary_alpha_plane(
    input: &[u8],
    source: &mut Option<&mut dyn RandomAccessSource>,
    meta: &isobmff::MetaBox<'_>,
    resolved: &isobmff::ResolvedPrimaryItemGraph<'_>,
    expected_width: u32,
    expected_height: u32,
    max_pixels: Option<u64>,
) -> Option<AvifAuxiliaryAlphaPlane> {
    let iref = resolved.iref.as_ref()?;
    let primary_item_id = resolved.primary_item.item_id;

    for reference in &iref.references {
        if reference.reference_type.as_bytes() != AUXL_REFERENCE_TYPE {
            continue;
        }
        if !reference.to_item_ids.contains(&primary_item_id) {
            continue;
        }

        let Some(alpha_plane) = decode_auxiliary_alpha_avif_item_candidate(
            input,
            source,
            meta,
            resolved,
            reference.from_item_id,
            (expected_width, expected_height),
            max_pixels,
        ) else {
            continue;
        };
        if alpha_plane.width != expected_width || alpha_plane.height != expected_height {
            continue;
        }
        return Some(alpha_plane);
    }

    None
}

fn decode_auxiliary_alpha_avif_item_candidate<'a>(
    input: &[u8],
    source: &mut Option<&mut dyn RandomAccessSource>,
    meta: &isobmff::MetaBox<'a>,
    resolved: &isobmff::ResolvedPrimaryItemGraph<'a>,
    item_id: u32,
    expected: (u32, u32),
    max_pixels: Option<u64>,
) -> Option<AvifAuxiliaryAlphaPlane> {
    let (expected_width, expected_height) = expected;
    let item_info = resolved
        .iinf
        .entries
        .iter()
        .find(|entry| entry.item_id == item_id)?;
    let item_type = item_info.item_type?;
    if item_type.as_bytes() != AV01_ITEM_TYPE {
        return None;
    }

    let location = resolved
        .iloc
        .items
        .iter()
        .find(|item| item.item_id == item_id)?;
    if location.data_reference_index != 0 {
        return None;
    }

    let properties = resolved_item_properties_for_item(resolved, item_id)?;
    if let Some(property) = properties
        .iter()
        .find(|property| property.header.box_type.as_bytes() == *b"ispe")
    {
        let ispe = property.parse_ispe().ok()?;
        if (ispe.width, ispe.height) != (expected_width, expected_height) {
            return None;
        }
    }
    if !properties
        .iter()
        .any(property_is_alpha_auxiliary_type_property)
    {
        return None;
    }

    let av1c = properties
        .iter()
        .find(|property| property.header.box_type.as_bytes() == AV1C_PROPERTY_TYPE)?
        .parse_av1c()
        .ok()?;
    let payload = extract_heic_item_payload_with_source(input, source, meta, location)?;
    let mut elementary_stream = av1c.config_obus;
    elementary_stream.extend_from_slice(&payload);

    let decoded = decode_av1_bitstream_to_image(
        &elementary_stream,
        Some((expected_width, expected_height)),
        max_pixels,
    )
    .ok()?;
    let expected_alpha_samples = sample_count(decoded.width, decoded.height, "alpha").ok()?;
    let alpha_samples = decoded.y_plane.samples;
    let actual_alpha_samples = match &alpha_samples {
        AvifPlaneSamples::U8(samples) => samples.len(),
        AvifPlaneSamples::U16(samples) => samples.len(),
    };
    if actual_alpha_samples != expected_alpha_samples {
        return None;
    }

    Some(AvifAuxiliaryAlphaPlane {
        width: decoded.width,
        height: decoded.height,
        bit_depth: decoded.bit_depth,
        samples: alpha_samples,
    })
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct HeicAuxiliaryAlphaPlane {
    width: u32,
    height: u32,
    bit_depth: u8,
    samples: Vec<u16>,
}

fn decode_primary_heic_auxiliary_alpha_plane_internal(
    input: &[u8],
    source: &mut Option<&mut dyn RandomAccessSource>,
    expected_width: u32,
    expected_height: u32,
    guardrails: &DecodeGuardrails,
) -> Result<Option<HeicAuxiliaryAlphaPlane>, DecodeHeicError> {
    let Ok(top_level) = isobmff::parse_boxes(input) else {
        return Ok(None);
    };
    let Some(meta_box) = find_first_box_by_type(&top_level, META_BOX_TYPE) else {
        return Ok(None);
    };
    let Ok(meta) = meta_box.parse_meta() else {
        return Ok(None);
    };
    let Ok(resolved) = meta.resolve_primary_item() else {
        return Ok(None);
    };
    let Some(iref) = resolved.iref.as_ref() else {
        return Ok(None);
    };
    let primary_item_id = resolved.primary_item.item_id;
    let expected = (expected_width, expected_height);
    let mut grid_alpha_tried = false;

    for reference in &iref.references {
        if reference.reference_type.as_bytes() != AUXL_REFERENCE_TYPE {
            continue;
        }
        if !reference.to_item_ids.contains(&primary_item_id) {
            continue;
        }

        let item_id = reference.from_item_id;
        let candidate = if item_is_grid(&resolved, item_id) {
            if grid_alpha_tried {
                continue;
            }
            let Some(location) = auxiliary_alpha_grid_location(&resolved, item_id) else {
                continue;
            };
            grid_alpha_tried = true;
            decode_auxiliary_alpha_grid(
                input, source, &meta, &resolved, location, expected, guardrails,
            )?
        } else {
            decode_auxiliary_alpha_item_candidate(
                input, source, &meta, &resolved, item_id, expected, guardrails,
            )?
        };
        let Some(alpha_plane) = candidate else {
            continue;
        };

        if alpha_plane.width != expected_width || alpha_plane.height != expected_height {
            continue;
        }
        return Ok(Some(alpha_plane));
    }

    Ok(None)
}

fn decode_auxiliary_alpha_item_candidate<'a>(
    input: &[u8],
    source: &mut Option<&mut dyn RandomAccessSource>,
    meta: &isobmff::MetaBox<'a>,
    resolved: &isobmff::ResolvedPrimaryItemGraph<'a>,
    item_id: u32,
    expected: (u32, u32),
    guardrails: &DecodeGuardrails,
) -> Result<Option<HeicAuxiliaryAlphaPlane>, DecodeHeicError> {
    let Some(stream) = prepare_auxiliary_alpha_hevc_stream(
        input, source, meta, resolved, item_id, expected, guardrails,
    ) else {
        return Ok(None);
    };
    let decoded = match decode_hevc_stream_to_image(&stream) {
        Ok(decoded) => decoded,
        Err(error @ DecodeHeicError::AllocationFailed { .. }) => return Err(error),
        Err(_) => return Ok(None),
    };
    let Some(expected_samples) = heic_sample_count(decoded.width, decoded.height, "alpha").ok()
    else {
        return Ok(None);
    };
    if decoded.y_plane.samples.len() != expected_samples {
        return Ok(None);
    }
    Ok(Some(HeicAuxiliaryAlphaPlane {
        width: decoded.width,
        height: decoded.height,
        bit_depth: decoded.bit_depth_luma,
        samples: decoded.y_plane.samples,
    }))
}

fn item_is_grid(resolved: &isobmff::ResolvedPrimaryItemGraph<'_>, item_id: u32) -> bool {
    resolved
        .iinf
        .entries
        .iter()
        .find(|entry| entry.item_id == item_id)
        .and_then(|entry| entry.item_type)
        .is_some_and(|item_type| item_type.as_bytes() == GRID_ITEM_TYPE)
}

fn auxiliary_alpha_grid_location<'r>(
    resolved: &'r isobmff::ResolvedPrimaryItemGraph<'_>,
    item_id: u32,
) -> Option<&'r isobmff::ItemLocationItem> {
    let location = resolved
        .iloc
        .items
        .iter()
        .find(|item| item.item_id == item_id)?;
    let properties = resolved_item_properties_for_item(resolved, item_id)?;
    properties
        .iter()
        .any(property_is_alpha_auxiliary_type_property)
        .then_some(location)
}

fn decode_auxiliary_alpha_grid<'a>(
    input: &[u8],
    source: &mut Option<&mut dyn RandomAccessSource>,
    meta: &isobmff::MetaBox<'a>,
    resolved: &isobmff::ResolvedPrimaryItemGraph<'a>,
    location: &isobmff::ItemLocationItem,
    expected: (u32, u32),
    guardrails: &DecodeGuardrails,
) -> Result<Option<HeicAuxiliaryAlphaPlane>, DecodeHeicError> {
    let Ok((construction_method, descriptor)) =
        isobmff::extract_heic_grid_descriptor(input, source, meta, location)
    else {
        return Ok(None);
    };
    if (descriptor.output_width, descriptor.output_height) != expected {
        return Ok(None);
    }
    let Ok(grid) = isobmff::extract_heic_grid_item_data(
        input,
        source,
        meta,
        resolved,
        location.item_id,
        construction_method,
        descriptor,
    ) else {
        return Ok(None);
    };
    if geometry::preflight_grid(&grid, guardrails).is_err() {
        return Ok(None);
    }
    let decoded = match decode_primary_heic_grid_to_image(&grid) {
        Ok(decoded) => decoded,
        Err(error @ DecodeHeicError::AllocationFailed { .. }) => return Err(error),
        Err(_) => return Ok(None),
    };
    Ok(Some(HeicAuxiliaryAlphaPlane {
        width: decoded.width,
        height: decoded.height,
        bit_depth: decoded.bit_depth_luma,
        samples: decoded.y_plane.samples,
    }))
}

fn prepare_auxiliary_alpha_hevc_stream<'a>(
    input: &[u8],
    source: &mut Option<&mut dyn RandomAccessSource>,
    meta: &isobmff::MetaBox<'a>,
    resolved: &isobmff::ResolvedPrimaryItemGraph<'a>,
    item_id: u32,
    expected: (u32, u32),
    guardrails: &DecodeGuardrails,
) -> Option<Vec<u8>> {
    let (expected_width, expected_height) = expected;
    let item_info = resolved
        .iinf
        .entries
        .iter()
        .find(|entry| entry.item_id == item_id)?;
    let item_type = item_info.item_type?;
    if item_type.as_bytes() != HVC1_ITEM_TYPE && item_type.as_bytes() != HEV1_ITEM_TYPE {
        return None;
    }

    let location = resolved
        .iloc
        .items
        .iter()
        .find(|item| item.item_id == item_id)?;
    if location.data_reference_index != 0 {
        return None;
    }

    let properties = resolved_item_properties_for_item(resolved, item_id)?;
    if !properties
        .iter()
        .any(property_is_alpha_auxiliary_type_property)
    {
        return None;
    }

    let hvcc = properties
        .iter()
        .find(|property| property.header.box_type.as_bytes() == HVCC_PROPERTY_TYPE)?
        .parse_hvcc()
        .ok()?;

    if let Some(property) = properties
        .iter()
        .find(|property| property.header.box_type.as_bytes() == *b"ispe")
    {
        let ispe = property.parse_ispe().ok()?;
        if (ispe.width, ispe.height) != (expected_width, expected_height) {
            return None;
        }
    }
    let payload = extract_heic_item_payload_with_source(input, source, meta, location)?;
    geometry::preflight_hevc(
        &hvcc,
        &payload,
        Some((expected_width, expected_height)),
        guardrails,
    )
    .ok()?;
    let stream = assemble_heic_hevc_stream_from_components(&hvcc, &payload).ok()?;
    Some(stream)
}

fn resolved_item_properties_for_item<'a>(
    resolved: &isobmff::ResolvedPrimaryItemGraph<'a>,
    item_id: u32,
) -> Option<Vec<isobmff::ParsedBox<'a>>> {
    let mut flattened_properties = Vec::new();
    for container in &resolved.iprp.property_containers {
        flattened_properties.extend(container.properties.iter().cloned());
    }

    let mut properties = Vec::new();
    for association_box in &resolved.iprp.associations {
        for entry in &association_box.entries {
            if entry.item_id != item_id {
                continue;
            }

            for association in &entry.associations {
                if association.property_index == 0 {
                    continue;
                }
                let property_index = usize::from(association.property_index - 1);
                let property = flattened_properties.get(property_index)?.clone();
                properties.push(property);
            }
        }
    }

    Some(properties)
}

fn property_is_alpha_auxiliary_type_property(property: &isobmff::ParsedBox<'_>) -> bool {
    if property.header.box_type.as_bytes() != AUXC_PROPERTY_TYPE {
        return false;
    }
    if property.payload.len() < 4 {
        return false;
    }
    if property.payload[0] != 0 {
        return false;
    }

    let aux_payload = &property.payload[4..];
    let aux_type_end = aux_payload
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(aux_payload.len());
    let aux_type = &aux_payload[..aux_type_end];
    ALPHA_AUX_TYPES.contains(&aux_type)
}

fn extract_heic_item_payload_with_source(
    input: &[u8],
    source: &mut Option<&mut dyn RandomAccessSource>,
    meta: &isobmff::MetaBox<'_>,
    location: &isobmff::ItemLocationItem,
) -> Option<Vec<u8>> {
    let idat_payload: &[u8] = match location.construction_method {
        0 => &[],
        1 => {
            let children = meta.parse_children().ok()?;
            let idat_box = find_first_box_by_type(&children, IDAT_BOX_TYPE)?;
            idat_box.payload
        }
        _ => return None,
    };
    let available = if location.construction_method == 1 {
        idat_payload.len() as u64
    } else if let Some(source) = source.as_ref() {
        source.len()
    } else {
        input.len() as u64
    };
    let mut total_length = 0_u64;
    for extent in &location.extents {
        let start = location.base_offset.checked_add(extent.offset)?;
        let end = start.checked_add(extent.length)?;
        if end > available {
            return None;
        }
        total_length = total_length.checked_add(extent.length)?;
    }
    if total_length > available {
        return None;
    }
    let payload_capacity = usize::try_from(total_length).ok()?;
    let mut payload = Vec::with_capacity(payload_capacity);

    match location.construction_method {
        0 => {
            if let Some(source) = source.as_mut() {
                append_heic_item_location_extents_from_source(*source, location, &mut payload)?;
            } else {
                append_heic_item_location_extents(input, location, &mut payload)?;
            }
        }
        1 => {
            append_heic_item_location_extents(idat_payload, location, &mut payload)?;
        }
        _ => return None,
    }

    Some(payload)
}

fn append_heic_item_location_extents(
    source: &[u8],
    location: &isobmff::ItemLocationItem,
    output: &mut Vec<u8>,
) -> Option<()> {
    let available = source.len() as u64;
    for extent in &location.extents {
        let start = location.base_offset.checked_add(extent.offset)?;
        let end = start.checked_add(extent.length)?;
        if end > available {
            return None;
        }

        let start = usize::try_from(start).ok()?;
        let end = usize::try_from(end).ok()?;
        output.extend_from_slice(&source[start..end]);
    }
    Some(())
}

fn append_heic_item_location_extents_from_source(
    source: &mut dyn RandomAccessSource,
    location: &isobmff::ItemLocationItem,
    output: &mut Vec<u8>,
) -> Option<()> {
    let available = source.len();
    for extent in &location.extents {
        let start = location.base_offset.checked_add(extent.offset)?;
        let end = start.checked_add(extent.length)?;
        if end > available {
            return None;
        }
        let extent_len = usize::try_from(extent.length).ok()?;
        let output_start = output.len();
        let output_end = output_start.checked_add(extent_len)?;
        output.resize(output_end, 0);
        if source
            .read_exact_at(start, &mut output[output_start..output_end])
            .is_err()
        {
            output.truncate(output_start);
            return None;
        }
    }
    Some(())
}

fn find_first_box_by_type<'a, 'b>(
    boxes: &'b [isobmff::ParsedBox<'a>],
    box_type: [u8; 4],
) -> Option<&'b isobmff::ParsedBox<'a>> {
    boxes
        .iter()
        .find(|child| child.header.box_type.as_bytes() == box_type)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HeifInputFamily {
    Avif,
    Heif,
}

const AVIF_FILE_BRANDS: [[u8; 4]; 2] = [*b"avif", *b"avis"];
const HEIF_FILE_BRANDS: [[u8; 4]; 9] = [
    *b"mif1", *b"msf1", *b"miaf", *b"heic", *b"heix", *b"hevc", *b"hevx", *b"heim", *b"heis",
];

fn decode_avif_bytes_to_rgba(
    input: &[u8],
    guardrails: DecodeGuardrails,
) -> Result<DecodedRgbaImage, DecodeError> {
    let (meta, resolved) = isobmff::resolve_primary_avif_item_graph(input)
        .map_err(DecodeAvifError::ExtractPrimaryPayload)?;
    let mut source: Option<&mut dyn RandomAccessSource> = None;
    decode_avif_to_rgba_from_resolved_graph(input, &mut source, &meta, &resolved, guardrails)
}

fn decode_avif_to_rgba_from_resolved_graph(
    input: &[u8],
    source: &mut Option<&mut dyn RandomAccessSource>,
    meta: &isobmff::MetaBox<'_>,
    resolved: &isobmff::ResolvedPrimaryItemGraph<'_>,
    guardrails: DecodeGuardrails,
) -> Result<DecodedRgbaImage, DecodeError> {
    let transforms = isobmff::parse_primary_item_transform_properties_from_resolved_graph(resolved)
        .map_err(DecodeAvifError::ParsePrimaryTransforms)?;
    let icc_profile = primary_icc_profile_from_resolved_avif_graph(resolved);
    let (decoded, colr) = decode_primary_avif_to_image_from_resolved_graph(
        input,
        source,
        meta,
        resolved,
        guardrails.max_pixels,
    )?;
    guardrails.enforce_pixel_count(decoded.width, decoded.height)?;
    decoded_avif_to_rgba_image(decoded, colr, &transforms.transforms, icc_profile)
}

fn decode_avif_source_to_rgba<S: RandomAccessSource>(
    source: &mut S,
    input: &[u8],
    guardrails: DecodeGuardrails,
) -> Result<DecodedRgbaImage, DecodeError> {
    let (meta, resolved) = isobmff::resolve_primary_avif_item_graph(input)
        .map_err(DecodeAvifError::ExtractPrimaryPayload)?;
    let mut source: Option<&mut dyn RandomAccessSource> = Some(source);
    decode_avif_to_rgba_from_resolved_graph(input, &mut source, &meta, &resolved, guardrails)
}

fn decode_heif_bytes_to_rgba(
    input: &[u8],
    guardrails: DecodeGuardrails,
) -> Result<DecodedRgbaImage, DecodeError> {
    match decode_primary_uncompressed_to_image(input) {
        Ok(decoded) => {
            guardrails.enforce_pixel_count(decoded.width, decoded.height)?;
            let transforms = isobmff::parse_primary_item_transform_properties(input)
                .map_err(DecodeUncompressedError::ParsePrimaryTransforms)?
                .transforms;
            return decoded_uncompressed_to_rgba_image(decoded, &transforms);
        }
        Err(DecodeUncompressedError::ParsePrimaryProperties(
            isobmff::ParsePrimaryUncompressedPropertiesError::UnexpectedPrimaryItemType { .. },
        )) => {}
        Err(err) => return Err(err.into()),
    }

    let transforms = isobmff::parse_primary_item_transform_properties(input)
        .map_err(DecodeHeicError::ParsePrimaryTransforms)?
        .transforms;
    let icc_profile = primary_icc_profile_from_heic(input);
    let mut source: Option<&mut dyn RandomAccessSource> = None;
    decode_primary_heic_to_rgba_from_resolved_input(
        input,
        &mut source,
        guardrails,
        &transforms,
        icc_profile,
    )
}

fn decode_heif_source_to_rgba<S: RandomAccessSource>(
    source: &mut S,
    input: &[u8],
    guardrails: DecodeGuardrails,
) -> Result<DecodedRgbaImage, DecodeError> {
    let mut source: Option<&mut dyn RandomAccessSource> = Some(source);
    match decode_primary_uncompressed_to_image_internal(input, &mut source) {
        Ok(decoded) => {
            guardrails.enforce_pixel_count(decoded.width, decoded.height)?;
            let transforms = isobmff::parse_primary_item_transform_properties(input)
                .map_err(DecodeUncompressedError::ParsePrimaryTransforms)?
                .transforms;
            return decoded_uncompressed_to_rgba_image(decoded, &transforms);
        }
        Err(DecodeUncompressedError::ParsePrimaryProperties(
            isobmff::ParsePrimaryUncompressedPropertiesError::UnexpectedPrimaryItemType { .. },
        )) => {}
        Err(err) => return Err(err.into()),
    }

    let transforms = isobmff::parse_primary_item_transform_properties(input)
        .map_err(DecodeHeicError::ParsePrimaryTransforms)?
        .transforms;
    let icc_profile = primary_icc_profile_from_heic(input);
    decode_primary_heic_to_rgba_from_resolved_input(
        input,
        &mut source,
        guardrails,
        &transforms,
        icc_profile,
    )
}

fn decode_heif_bytes_to_rgb8(
    input: &[u8],
    guardrails: DecodeGuardrails,
) -> Result<DecodedRgbImage, DecodeError> {
    let transforms = isobmff::parse_primary_item_transform_properties(input)
        .map_err(DecodeHeicError::ParsePrimaryTransforms)?
        .transforms;
    let icc_profile = primary_icc_profile_from_heic(input);
    let mut source: Option<&mut dyn RandomAccessSource> = None;
    decode_primary_heic_to_rgb8_from_resolved_input(
        input,
        &mut source,
        guardrails,
        &transforms,
        icc_profile,
    )
}

fn decode_heif_source_to_rgb8<S: RandomAccessSource>(
    source: &mut S,
    input: &[u8],
    guardrails: DecodeGuardrails,
) -> Result<DecodedRgbImage, DecodeError> {
    let transforms = isobmff::parse_primary_item_transform_properties(input)
        .map_err(DecodeHeicError::ParsePrimaryTransforms)?
        .transforms;
    let icc_profile = primary_icc_profile_from_heic(input);
    let mut source: Option<&mut dyn RandomAccessSource> = Some(source);
    decode_primary_heic_to_rgb8_from_resolved_input(
        input,
        &mut source,
        guardrails,
        &transforms,
        icc_profile,
    )
}

fn decode_primary_heic_to_rgb8_from_resolved_input(
    input: &[u8],
    source: &mut Option<&mut dyn RandomAccessSource>,
    guardrails: DecodeGuardrails,
    transforms: &[isobmff::PrimaryItemTransformProperty],
    icc_profile: Option<Vec<u8>>,
) -> Result<DecodedRgbImage, DecodeError> {
    let primary_with_grid = if let Some(source) = source.as_mut() {
        isobmff::extract_primary_heic_item_data_with_grid_from_source(source, input)
            .map_err(DecodeHeicError::from)?
    } else {
        isobmff::extract_primary_heic_item_data_with_grid(input).map_err(DecodeHeicError::from)?
    };

    match primary_with_grid {
        isobmff::HeicPrimaryItemDataWithGrid::Grid(grid_data) => {
            guardrails.enforce_pixel_count(
                grid_data.descriptor.output_width,
                grid_data.descriptor.output_height,
            )?;
            geometry::preflight_grid(&grid_data, &guardrails)?;
            decode_primary_heic_grid_to_rgb8_image(&grid_data, transforms, icc_profile)
        }
        isobmff::HeicPrimaryItemDataWithGrid::Coded(item_data) => {
            let properties = parse_and_validate_heic_coded_item_preflight(input, &item_data)?;
            geometry::preflight_hevc(&properties.hvcc, &item_data.payload, None, &guardrails)?;
            let (decoded, colr) = decode_primary_heic_coded_item_before_colr(input, &item_data)?;
            guardrails.enforce_pixel_count(decoded.width, decoded.height)?;
            decoded_heic_to_rgb8_image(decoded, colr, transforms, icc_profile)
        }
    }
}

fn decode_primary_heic_to_rgba_from_resolved_input(
    input: &[u8],
    source: &mut Option<&mut dyn RandomAccessSource>,
    guardrails: DecodeGuardrails,
    transforms: &[isobmff::PrimaryItemTransformProperty],
    icc_profile: Option<Vec<u8>>,
) -> Result<DecodedRgbaImage, DecodeError> {
    let primary_with_grid = if let Some(source) = source.as_mut() {
        isobmff::extract_primary_heic_item_data_with_grid_from_source(source, input)
            .map_err(DecodeHeicError::from)?
    } else {
        isobmff::extract_primary_heic_item_data_with_grid(input).map_err(DecodeHeicError::from)?
    };

    match primary_with_grid {
        isobmff::HeicPrimaryItemDataWithGrid::Grid(grid_data) => {
            let auxiliary_alpha =
                decode_primary_heic_grid_auxiliary_alpha(input, source, &grid_data, &guardrails)?;
            decode_primary_heic_grid_to_rgba_image(
                &grid_data,
                transforms,
                auxiliary_alpha.as_ref(),
                icc_profile,
            )
        }
        isobmff::HeicPrimaryItemDataWithGrid::Coded(item_data) => {
            let (decoded, colr, auxiliary_alpha) =
                decode_primary_heic_coded_item_with_alpha(input, source, &item_data, &guardrails)?;
            decoded_heic_to_rgba_image(
                decoded,
                colr,
                transforms,
                auxiliary_alpha.as_ref(),
                icc_profile,
            )
        }
    }
}

#[cfg(feature = "image-integration")]
fn heic_bit_depth_for_png_conversion_metadata(
    metadata: &DecodedHeicImageMetadata,
) -> Result<u8, DecodeHeicError> {
    if metadata.bit_depth_luma != metadata.bit_depth_chroma {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "HEIC luma/chroma bit-depth mismatch during PNG conversion: {}/{}",
                metadata.bit_depth_luma, metadata.bit_depth_chroma
            ),
        });
    }

    if metadata.bit_depth_luma == 0 || metadata.bit_depth_luma > 16 {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "HEIC bit depth {} is outside supported PNG conversion range 1..=16",
                metadata.bit_depth_luma
            ),
        });
    }

    Ok(metadata.bit_depth_luma)
}

#[cfg(feature = "image-integration")]
fn heic_grid_source_bit_depth_for_png_conversion(
    grid_data: &isobmff::HeicGridPrimaryItemData,
) -> Result<u8, DecodeHeicError> {
    let first_tile =
        grid_data
            .tiles
            .first()
            .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
                detail: "grid tile list cannot be empty".to_string(),
            })?;
    let metadata =
        decode_hevc_metadata_from_hvcc_or_payload(&first_tile.hvcc, &first_tile.payload)?;
    heic_bit_depth_for_png_conversion_metadata(&metadata)
}

#[cfg(feature = "image-integration")]
fn heic_storage_bit_depth(source_bit_depth: u8) -> u8 {
    if source_bit_depth <= 8 { 8 } else { 16 }
}

#[cfg(feature = "image-integration")]
fn decoded_rgba_layout_from_heic_geometry(
    width: u32,
    height: u32,
    source_bit_depth: u8,
    transforms: &[isobmff::PrimaryItemTransformProperty],
    icc_profile: Option<Vec<u8>>,
) -> Result<DecodedRgbaLayout, DecodeError> {
    let (width, height) = transformed_rgba_dimensions(width, height, transforms)?;
    Ok(DecodedRgbaLayout {
        width,
        height,
        source_bit_depth,
        storage_bit_depth: heic_storage_bit_depth(source_bit_depth),
        icc_profile,
    })
}

#[cfg(feature = "image-integration")]
pub(crate) struct RgbaLayoutProbe {
    pub(crate) layout: DecodedRgbaLayout,
    pub(crate) preextracted_heic: Option<isobmff::HeicPrimaryItemDataWithGrid>,
}

#[cfg(feature = "image-integration")]
impl RgbaLayoutProbe {
    fn without_extraction(layout: DecodedRgbaLayout) -> Self {
        Self {
            layout,
            preextracted_heic: None,
        }
    }
}

#[cfg(feature = "image-integration")]
fn decode_heif_bytes_to_rgba_layout(
    input: &[u8],
    guardrails: DecodeGuardrails,
) -> Result<RgbaLayoutProbe, DecodeError> {
    match isobmff::parse_primary_uncompressed_item_properties(input) {
        Ok(properties) => {
            guardrails.enforce_pixel_count(properties.ispe.width, properties.ispe.height)?;
            let transforms = isobmff::parse_primary_item_transform_properties(input)
                .map_err(DecodeUncompressedError::ParsePrimaryTransforms)?
                .transforms;
            let source_bit_depth = uncompressed_output_bit_depth_from_properties(&properties)?;
            return decoded_rgba_layout_from_heic_geometry(
                properties.ispe.width,
                properties.ispe.height,
                source_bit_depth,
                &transforms,
                icc_profile_from_color_properties(&properties.colr),
            )
            .map(RgbaLayoutProbe::without_extraction);
        }
        Err(isobmff::ParsePrimaryUncompressedPropertiesError::UnexpectedPrimaryItemType {
            ..
        }) => {}
        Err(err) => return Err(DecodeUncompressedError::ParsePrimaryProperties(err).into()),
    }

    let transforms = isobmff::parse_primary_item_transform_properties(input)
        .map_err(DecodeHeicError::ParsePrimaryTransforms)?
        .transforms;
    let icc_profile = primary_icc_profile_from_heic(input);

    // Coded (hvc1/hev1) primary items normally carry the SPS in their hvcC
    // property, so the probe can read geometry and bit depth without
    // extracting a single payload byte. On any miss — grid primary, hev1
    // with in-stream parameter sets, or a preflight/SPS/geometry problem —
    // fall through to the extraction path below so errors stay identical to
    // the decode path's.
    if let Ok(preflight) = isobmff::parse_primary_heic_item_preflight_properties(input)
        && let Ok(Some(metadata)) = hevc_metadata_from_hvcc_nal_arrays(&preflight.hvcc)
        && validate_decoded_heic_geometry_against_ispe(
            &metadata,
            preflight.ispe.width,
            preflight.ispe.height,
        )
        .is_ok()
    {
        guardrails.enforce_pixel_count(metadata.width, metadata.height)?;
        let source_bit_depth = heic_bit_depth_for_png_conversion_metadata(&metadata)?;
        return decoded_rgba_layout_from_heic_geometry(
            metadata.width,
            metadata.height,
            source_bit_depth,
            &transforms,
            icc_profile,
        )
        .map(RgbaLayoutProbe::without_extraction);
    }

    let primary_with_grid =
        isobmff::extract_primary_heic_item_data_with_grid(input).map_err(DecodeHeicError::from)?;

    let layout = match &primary_with_grid {
        isobmff::HeicPrimaryItemDataWithGrid::Grid(grid_data) => {
            guardrails.enforce_pixel_count(
                grid_data.descriptor.output_width,
                grid_data.descriptor.output_height,
            )?;
            let source_bit_depth = heic_grid_source_bit_depth_for_png_conversion(grid_data)?;
            decoded_rgba_layout_from_heic_geometry(
                grid_data.descriptor.output_width,
                grid_data.descriptor.output_height,
                source_bit_depth,
                &transforms,
                icc_profile,
            )?
        }
        isobmff::HeicPrimaryItemDataWithGrid::Coded(item_data) => {
            let properties = parse_and_validate_heic_coded_item_preflight(input, item_data)?;
            let metadata =
                decode_hevc_metadata_from_hvcc_or_payload(&properties.hvcc, &item_data.payload)?;
            validate_decoded_heic_geometry_against_ispe(
                &metadata,
                properties.ispe.width,
                properties.ispe.height,
            )?;
            guardrails.enforce_pixel_count(metadata.width, metadata.height)?;
            let source_bit_depth = heic_bit_depth_for_png_conversion_metadata(&metadata)?;
            decoded_rgba_layout_from_heic_geometry(
                metadata.width,
                metadata.height,
                source_bit_depth,
                &transforms,
                icc_profile,
            )?
        }
    };
    Ok(RgbaLayoutProbe {
        layout,
        preextracted_heic: Some(primary_with_grid),
    })
}

#[cfg(feature = "image-integration")]
fn decode_avif_bytes_to_rgba_layout(
    input: &[u8],
    guardrails: DecodeGuardrails,
) -> Result<DecodedRgbaLayout, DecodeError> {
    let (meta, resolved) = isobmff::resolve_primary_avif_item_graph(input)
        .map_err(DecodeAvifError::ExtractPrimaryPayload)?;
    let properties =
        isobmff::parse_primary_avif_item_preflight_properties_from_resolved_graph(&resolved)
            .map_err(DecodeAvifError::ParsePrimaryProperties)?;
    let transforms =
        isobmff::parse_primary_item_transform_properties_from_resolved_graph(&resolved)
            .map_err(DecodeAvifError::ParsePrimaryTransforms)?;
    guardrails.enforce_pixel_count(properties.ispe.width, properties.ispe.height)?;

    let source_bit_depth =
        avif_probe_source_bit_depth(input, &meta, &resolved, &properties.av1c.config_obus)?;
    let (width, height) = transformed_rgba_dimensions(
        properties.ispe.width,
        properties.ispe.height,
        &transforms.transforms,
    )?;
    Ok(DecodedRgbaLayout {
        width,
        height,
        source_bit_depth,
        storage_bit_depth: heic_storage_bit_depth(source_bit_depth),
        icc_profile: primary_icc_profile_from_resolved_avif_graph(&resolved),
    })
}

#[cfg(feature = "image-integration")]
trait RgbaSampleOutput<T: Copy> {
    fn sample_len(&self) -> usize;
    fn write_sample(&mut self, index: usize, sample: T);

    fn write_samples(&mut self, index: usize, samples: &[T]) {
        for (offset, &sample) in samples.iter().enumerate() {
            self.write_sample(index + offset, sample);
        }
    }
}

#[cfg(feature = "image-integration")]
struct SliceRgbaOutput<'a, T>(&'a mut [T]);

#[cfg(feature = "image-integration")]
impl<T: Copy> RgbaSampleOutput<T> for SliceRgbaOutput<'_, T> {
    fn sample_len(&self) -> usize {
        self.0.len()
    }

    fn write_sample(&mut self, index: usize, sample: T) {
        self.0[index] = sample;
    }

    fn write_samples(&mut self, index: usize, samples: &[T]) {
        self.0[index..index + samples.len()].copy_from_slice(samples);
    }
}

#[cfg(feature = "image-integration")]
struct NativeEndianRgba16Output<'a>(&'a mut [u8]);

#[cfg(feature = "image-integration")]
impl RgbaSampleOutput<u16> for NativeEndianRgba16Output<'_> {
    fn sample_len(&self) -> usize {
        self.0.len() / std::mem::size_of::<u16>()
    }

    fn write_sample(&mut self, index: usize, sample: u16) {
        let byte_index = index * std::mem::size_of::<u16>();
        self.0[byte_index..byte_index + 2].copy_from_slice(&sample.to_ne_bytes());
    }
}

#[cfg(feature = "image-integration")]
fn decode_primary_heic_grid_to_rgba8_slice(
    grid_data: &isobmff::HeicGridPrimaryItemData,
    transforms: &[isobmff::PrimaryItemTransformProperty],
    auxiliary_alpha: Option<&HeicAuxiliaryAlphaPlane>,
    out: &mut [u8],
) -> Result<(), DecodeError> {
    let mut output = SliceRgbaOutput(out);
    decode_primary_heic_grid_to_rgba_output(
        grid_data,
        transforms,
        auxiliary_alpha,
        &mut output,
        8,
        "HEIC grid RGBA8 image adapter output",
        convert_heic_to_rgba8_into,
        scale_sample_to_u8,
    )
}

#[cfg(feature = "image-integration")]
#[allow(clippy::too_many_arguments)]
fn decode_primary_heic_grid_to_rgba16_native_endian_bytes(
    grid_data: &isobmff::HeicGridPrimaryItemData,
    transforms: &[isobmff::PrimaryItemTransformProperty],
    auxiliary_alpha: Option<&HeicAuxiliaryAlphaPlane>,
    out: &mut [u8],
) -> Result<(), DecodeError> {
    let mut output = NativeEndianRgba16Output(out);
    decode_primary_heic_grid_to_rgba_output(
        grid_data,
        transforms,
        auxiliary_alpha,
        &mut output,
        16,
        "HEIC grid RGBA16 image adapter byte output",
        convert_heic_to_rgba16_into,
        scale_sample_to_u16,
    )
}

#[cfg(feature = "image-integration")]
#[allow(clippy::too_many_arguments)]
fn decode_primary_heic_grid_to_rgba_output<T: Copy + Default, O: RgbaSampleOutput<T>>(
    grid_data: &isobmff::HeicGridPrimaryItemData,
    transforms: &[isobmff::PrimaryItemTransformProperty],
    auxiliary_alpha: Option<&HeicAuxiliaryAlphaPlane>,
    out: &mut O,
    storage_bit_depth: u8,
    sample_count_stage: &'static str,
    convert_tile: fn(&DecodedHeicImage, &mut Vec<T>) -> Result<(), DecodeHeicError>,
    scale_alpha: fn(u16, u8) -> T,
) -> Result<(), DecodeError> {
    validate_heic_grid_descriptor_and_tile_count(grid_data)?;
    let (first_tile, source_bit_depth) = decode_and_validate_heic_grid_first_tile(grid_data)?;
    let source_storage_bit_depth = heic_storage_bit_depth(source_bit_depth);
    if source_storage_bit_depth != storage_bit_depth {
        return Err(DecodeError::Unsupported(format!(
            "HEIC grid storage is RGBA{source_storage_bit_depth}, not RGBA{storage_bit_depth}"
        )));
    }
    if heic_grid_needs_canvas_for_transforms(grid_data, &first_tile, transforms) {
        let (canvas, transforms, auxiliary_alpha) = prepare_heic_color_source(
            assemble_decoded_heic_grid(grid_data, first_tile)?,
            HeicColrOverride::for_grid(grid_data),
            transforms,
            auxiliary_alpha,
        )?;
        let auxiliary_alpha = auxiliary_alpha.as_deref();
        return match canvas {
            HeicColorSource::Planes(canvas) => decoded_heic_to_rgba_output(
                canvas,
                transforms,
                auxiliary_alpha,
                out,
                storage_bit_depth,
                scale_alpha,
                scale_alpha(u16::MAX, 16),
            ),
            HeicColorSource::Yuv444Region(yuv444) => heic_yuv444_region_to_rgba_output(
                &yuv444,
                transforms,
                auxiliary_alpha,
                out,
                storage_bit_depth,
                convert_tile,
                scale_alpha,
            ),
        };
    }

    let transform_plan = RgbaTransformPlan::from_primary_transforms(
        grid_data.descriptor.output_width,
        grid_data.descriptor.output_height,
        transforms,
    )?;
    let direct_orientation = if auxiliary_alpha.is_none()
        && transforms.iter().all(|transform| {
            !matches!(
                transform,
                isobmff::PrimaryItemTransformProperty::CleanAperture(_)
            )
        }) {
        Some(rgba_orientation_transform_from_primary_transforms(
            grid_data.descriptor.output_width,
            grid_data.descriptor.output_height,
            transforms,
        )?)
    } else {
        None
    };
    let expected = checked_rgba_sample_count(
        transform_plan.destination_width,
        transform_plan.destination_height,
    )?;
    if out.sample_len() != expected {
        return Err(DecodeError::TransformGuard(
            TransformGuardError::RgbaSampleCountMismatch {
                stage: sample_count_stage,
                actual: out.sample_len(),
                expected,
                width: transform_plan.destination_width,
                height: transform_plan.destination_height,
            },
        ));
    }

    let reference = HeicGridTileReference::from_first_tile(&first_tile, &grid_data.colr);
    if let Some(alpha) = auxiliary_alpha {
        validate_auxiliary_alpha_plane(
            alpha,
            grid_data.descriptor.output_width,
            grid_data.descriptor.output_height,
        )?;
    }
    // When the tiles cover the whole descriptor, the paste below rewrites
    // every destination sample (alpha included), so the caller's buffer —
    // while not guaranteed to be pre-cleared — needs no seeding. Otherwise
    // match the owned grid path (and libheif's zero-filled YUV canvas) for
    // descriptor pixels clipped tiles do not cover: the opaque
    // converted-zero-YUV color (not transparent black), with the auxiliary
    // alpha plane applied across the whole canvas.
    if !heic_grid_tiles_cover_descriptor(&grid_data.descriptor, &reference) {
        let gap_pixel = heic_grid_gap_rgba_pixel(&reference, convert_tile)?;
        let mut sample_index = 0;
        while sample_index < expected {
            out.write_sample(sample_index, gap_pixel[0]);
            out.write_sample(sample_index + 1, gap_pixel[1]);
            out.write_sample(sample_index + 2, gap_pixel[2]);
            out.write_sample(sample_index + 3, gap_pixel[3]);
            sample_index += 4;
        }
        if let Some(alpha) = auxiliary_alpha {
            let source_width =
                usize::try_from(grid_data.descriptor.output_width).map_err(|_| {
                    DecodeHeicError::InvalidDecodedFrame {
                        detail: "grid alpha width cannot be represented".to_string(),
                    }
                })?;
            let source_height =
                usize::try_from(grid_data.descriptor.output_height).map_err(|_| {
                    DecodeHeicError::InvalidDecodedFrame {
                        detail: "grid alpha height cannot be represented".to_string(),
                    }
                })?;
            let destination_width =
                usize::try_from(transform_plan.destination_width).map_err(|_| {
                    DecodeHeicError::InvalidDecodedFrame {
                        detail: "transformed grid alpha width cannot be represented".to_string(),
                    }
                })?;
            // The owned path applies the auxiliary plane to the whole
            // gap-filled grid canvas, including any descriptor pixels not
            // covered by tiles. Seed alpha for every transformed source pixel
            // before tile RGB is pasted so the direct path preserves those
            // gap pixels exactly.
            for source_y in 0..source_height {
                for source_x in 0..source_width {
                    let Some((destination_x, destination_y)) =
                        transform_plan.map_source_pixel(source_x, source_y)?
                    else {
                        continue;
                    };
                    let source_index = source_y * source_width + source_x;
                    let destination_alpha_index =
                        (destination_y * destination_width + destination_x) * 4 + 3;
                    out.write_sample(
                        destination_alpha_index,
                        scale_alpha(alpha.samples[source_index], alpha.bit_depth),
                    );
                }
            }
        }
    }
    paste_heic_grid_tiles_to_transformed_rgba_slice(
        grid_data,
        first_tile,
        out,
        &reference,
        &transform_plan,
        direct_orientation.as_ref(),
        auxiliary_alpha,
        convert_tile,
        scale_alpha,
    )
}

#[cfg(feature = "image-integration")]
#[allow(clippy::too_many_arguments)]
fn paste_heic_grid_tiles_to_transformed_rgba_slice<T: Copy, O: RgbaSampleOutput<T>>(
    grid_data: &isobmff::HeicGridPrimaryItemData,
    first_tile: DecodedHeicImage,
    output: &mut O,
    reference: &HeicGridTileReference,
    transform_plan: &RgbaTransformPlan,
    direct_orientation: Option<&Option<RgbaOrientationTransform>>,
    auxiliary_alpha: Option<&HeicAuxiliaryAlphaPlane>,
    convert_tile: fn(&DecodedHeicImage, &mut Vec<T>) -> Result<(), DecodeHeicError>,
    scale_alpha: fn(u16, u8) -> T,
) -> Result<(), DecodeError> {
    let descriptor = &grid_data.descriptor;
    let destination_width = usize::try_from(transform_plan.destination_width).map_err(|_| {
        DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "transformed grid width does not fit in usize ({})",
                transform_plan.destination_width
            ),
        }
    })?;
    let source_width = usize::try_from(descriptor.output_width).map_err(|_| {
        DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "grid output width does not fit in usize ({})",
                descriptor.output_width
            ),
        }
    })?;
    let source_height = usize::try_from(descriptor.output_height).map_err(|_| {
        DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "grid output height does not fit in usize ({})",
                descriptor.output_height
            ),
        }
    })?;
    for_each_heic_grid_tile_rgba(
        grid_data,
        first_tile,
        reference,
        convert_tile,
        |tile, tile_pixels, x_origin, y_origin| {
            let tile_width =
                usize::try_from(tile.width).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
                    detail: format!("grid tile width {} cannot be represented", tile.width),
                })?;
            let tile_height =
                usize::try_from(tile.height).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
                    detail: format!("grid tile height {} cannot be represented", tile.height),
                })?;
            validate_rgba_paste_buffer_len(
                tile_pixels.len(),
                tile_width,
                tile_height,
                tile.width,
                tile.height,
                "grid tile RGBA",
                "source",
            )?;

            let x_origin =
                usize::try_from(x_origin).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
                    detail: "grid tile x-origin cannot be represented".to_string(),
                })?;
            let y_origin =
                usize::try_from(y_origin).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
                    detail: "grid tile y-origin cannot be represented".to_string(),
                })?;

            if let Some(orientation) = direct_orientation {
                return paste_direct_grid_rgba_tile_to_output(
                    tile_pixels,
                    tile_width,
                    tile_height,
                    output,
                    source_width,
                    source_height,
                    destination_width,
                    x_origin,
                    y_origin,
                    orientation.as_ref(),
                );
            }

            for tile_y in 0..tile_height {
                let source_y = y_origin.checked_add(tile_y).ok_or_else(|| {
                    DecodeHeicError::InvalidDecodedFrame {
                        detail: "grid tile source y-coordinate overflow".to_string(),
                    }
                })?;
                if source_y >= source_height {
                    break;
                }
                for tile_x in 0..tile_width {
                    let source_x = x_origin.checked_add(tile_x).ok_or_else(|| {
                        DecodeHeicError::InvalidDecodedFrame {
                            detail: "grid tile source x-coordinate overflow".to_string(),
                        }
                    })?;
                    if source_x >= source_width {
                        break;
                    }
                    let Some((destination_x, destination_y)) =
                        transform_plan.map_source_pixel(source_x, source_y)?
                    else {
                        continue;
                    };
                    // In-bounds by construction
                    // (`validate_rgba_paste_buffer_len` proved the tile sample
                    // count fits usize, the plan maps into the validated
                    // destination canvas), so plain indexing cannot overflow —
                    // same as the coded HEIC/AVIF per-pixel loops.
                    let source_sample = (tile_y * tile_width + tile_x) * 4;
                    let destination_sample =
                        (destination_y * destination_width + destination_x) * 4;
                    output.write_sample(destination_sample, tile_pixels[source_sample]);
                    output.write_sample(destination_sample + 1, tile_pixels[source_sample + 1]);
                    output.write_sample(destination_sample + 2, tile_pixels[source_sample + 2]);
                    output.write_sample(
                        destination_sample + 3,
                        auxiliary_alpha.map_or(tile_pixels[source_sample + 3], |alpha| {
                            let alpha_index = source_y * source_width + source_x;
                            scale_alpha(alpha.samples[alpha_index], alpha.bit_depth)
                        }),
                    );
                }
            }

            Ok(())
        },
    )
}

/// Orientation-only transforms are affine permutations of the source canvas,
/// so the destination sample stride is constant across a source row. All
/// geometry and buffer lengths have been validated by the caller before
/// entering this hot loop.
#[cfg(feature = "image-integration")]
#[allow(clippy::too_many_arguments)]
fn paste_direct_grid_rgba_tile_to_output<T: Copy, O: RgbaSampleOutput<T>>(
    tile_pixels: &[T],
    tile_width: usize,
    tile_height: usize,
    output: &mut O,
    source_width: usize,
    source_height: usize,
    destination_width: usize,
    x_origin: usize,
    y_origin: usize,
    orientation: Option<&RgbaOrientationTransform>,
) -> Result<(), DecodeError> {
    if x_origin >= source_width || y_origin >= source_height {
        return Ok(());
    }

    let copy_width = tile_width.min(source_width - x_origin);
    let copy_height = tile_height.min(source_height - y_origin);
    let copy_samples = copy_width * 4;

    if orientation.is_none() {
        debug_assert_eq!(source_width, destination_width);
        for tile_y in 0..copy_height {
            let source_sample = tile_y * tile_width * 4;
            let destination_sample = ((y_origin + tile_y) * destination_width + x_origin) * 4;
            output.write_samples(
                destination_sample,
                &tile_pixels[source_sample..source_sample + copy_samples],
            );
        }
        return Ok(());
    }

    let orientation = orientation.expect("orientation was checked above");
    debug_assert_eq!(destination_width, orientation.destination_width_usize);
    let destination_step = (orientation.destination_y_from_source_x * destination_width as i64
        + orientation.destination_x_from_source_x)
        * 4;

    for tile_y in 0..copy_height {
        let source_y = y_origin + tile_y;
        let source_sample = tile_y * tile_width * 4;
        let (destination_x, destination_y) = orientation.map_source_pixel(x_origin, source_y)?;
        let mut destination_sample =
            ((destination_y * destination_width + destination_x) * 4) as i64;

        if destination_step == 4 {
            output.write_samples(
                destination_sample as usize,
                &tile_pixels[source_sample..source_sample + copy_samples],
            );
            continue;
        }

        for tile_x in 0..copy_width {
            let source_sample = source_sample + tile_x * 4;
            debug_assert!(destination_sample >= 0);
            let destination_sample_usize = destination_sample as usize;
            debug_assert!(destination_sample_usize + 4 <= output.sample_len());
            output.write_samples(
                destination_sample_usize,
                &tile_pixels[source_sample..source_sample + 4],
            );
            destination_sample += destination_step;
        }
    }

    Ok(())
}

#[cfg(feature = "image-integration")]
fn heic_yuv444_region_to_rgba_output<T: Copy, O: RgbaSampleOutput<T>>(
    yuv444: &HeicYuv444Region,
    transforms: &[isobmff::PrimaryItemTransformProperty],
    auxiliary_alpha: Option<&HeicAuxiliaryAlphaPlane>,
    out: &mut O,
    storage_bit_depth: u8,
    convert_band: fn(&DecodedHeicImage, &mut Vec<T>) -> Result<(), DecodeHeicError>,
    scale_alpha: fn(u16, u8) -> T,
) -> Result<(), DecodeError> {
    let source_storage_bit_depth =
        heic_storage_bit_depth(heic_bit_depth_for_png_conversion(&yuv444.source)?);
    if source_storage_bit_depth != storage_bit_depth {
        return Err(DecodeError::Unsupported(format!(
            "HEIC storage is RGBA{source_storage_bit_depth}, not RGBA{storage_bit_depth}"
        )));
    }
    let (width, height) = (yuv444.region.width, yuv444.region.height);
    let transform_plan = RgbaTransformPlan::from_primary_transforms(width, height, transforms)?;
    let expected = checked_rgba_sample_count(
        transform_plan.destination_width,
        transform_plan.destination_height,
    )?;
    if out.sample_len() != expected {
        return Err(DecodeError::TransformGuard(
            TransformGuardError::RgbaSampleCountMismatch {
                stage: "HEIC direct transformed image adapter output",
                actual: out.sample_len(),
                expected,
                width: transform_plan.destination_width,
                height: transform_plan.destination_height,
            },
        ));
    }
    if let Some(alpha) = auxiliary_alpha {
        validate_auxiliary_alpha_plane(alpha, width, height)?;
    }
    let source_width = transform_dimension_to_usize("HEIC 4:4:4 region", "source width", width)?;
    let destination_width = transform_dimension_to_usize(
        "HEIC 4:4:4 region",
        "destination width",
        transform_plan.destination_width,
    )?;
    let mut band_pixels = Vec::new();
    yuv444.for_each_band(|top, band| {
        convert_band(band, &mut band_pixels)?;
        for (row, row_pixels) in band_pixels.chunks_exact(source_width * 4).enumerate() {
            let source_y = top + row;
            for (source_x, pixel) in row_pixels.chunks_exact(4).enumerate() {
                let Some((destination_x, destination_y)) =
                    transform_plan.map_source_pixel(source_x, source_y)?
                else {
                    continue;
                };
                let destination_sample = (destination_y * destination_width + destination_x) * 4;
                out.write_samples(destination_sample, &pixel[..3]);
                out.write_sample(
                    destination_sample + 3,
                    auxiliary_alpha.map_or(pixel[3], |alpha| {
                        scale_alpha(
                            alpha.samples[source_y * source_width + source_x],
                            alpha.bit_depth,
                        )
                    }),
                );
            }
        }
        Ok::<_, DecodeError>(())
    })
}

#[cfg(feature = "image-integration")]
fn decoded_heic_to_rgba8_slice(
    decoded: DecodedHeicImage,
    colr: HeicColrOverride,
    transforms: &[isobmff::PrimaryItemTransformProperty],
    auxiliary_alpha: Option<&HeicAuxiliaryAlphaPlane>,
    out: &mut [u8],
) -> Result<(), DecodeError> {
    let (source, transforms, auxiliary_alpha) =
        prepare_heic_color_source(decoded, colr, transforms, auxiliary_alpha)?;
    let auxiliary_alpha = auxiliary_alpha.as_deref();
    let decoded = match source {
        HeicColorSource::Planes(decoded) => decoded,
        HeicColorSource::Yuv444Region(yuv444) => {
            return heic_yuv444_region_to_rgba_output(
                &yuv444,
                transforms,
                auxiliary_alpha,
                &mut SliceRgbaOutput(out),
                8,
                convert_heic_to_rgba8_into,
                scale_sample_to_u8,
            );
        }
    };
    if auxiliary_alpha.is_none() || transforms.is_empty() {
        let source_bit_depth = heic_bit_depth_for_png_conversion(&decoded)?;
        if heic_storage_bit_depth(source_bit_depth) != 8 {
            return Err(DecodeError::Unsupported(format!(
                "HEIC storage is RGBA{}, not RGBA8",
                heic_storage_bit_depth(source_bit_depth)
            )));
        }
        let transform_plan =
            RgbaTransformPlan::from_primary_transforms(decoded.width, decoded.height, transforms)?;
        let expected = checked_rgba_sample_count(
            transform_plan.destination_width,
            transform_plan.destination_height,
        )?;
        if out.len() != expected {
            return Err(DecodeError::TransformGuard(
                TransformGuardError::RgbaSampleCountMismatch {
                    stage: "HEIC direct transformed image adapter output",
                    actual: out.len(),
                    expected,
                    width: transform_plan.destination_width,
                    height: transform_plan.destination_height,
                },
            ));
        }
        if transform_plan
            .steps
            .iter()
            .all(|step| matches!(step, ResolvedRgbaTransformStep::CleanAperture { .. }))
        {
            if let Some(alpha) = auxiliary_alpha {
                validate_auxiliary_alpha_plane(alpha, decoded.width, decoded.height)?;
            }
            let (source_x, source_y) = transform_plan.map_destination_pixel(0, 0)?;
            let destination_width = transform_dimension_to_usize(
                "HEIC clean-aperture adapter",
                "destination width",
                transform_plan.destination_width,
            )?;
            let destination_height = transform_dimension_to_usize(
                "HEIC clean-aperture adapter",
                "destination height",
                transform_plan.destination_height,
            )?;
            convert_heic_to_interleaved_rgb8_region_slice::<4>(
                &decoded,
                source_x,
                source_y,
                destination_width,
                destination_height,
                out,
                scale_sample_to_u8,
                "RGBA8",
            )
            .map_err(DecodeError::from)?;
            if let Some(alpha) = auxiliary_alpha {
                apply_auxiliary_alpha_to_rgba8(out, decoded.width, decoded.height, alpha)?;
            }
            return Ok(());
        }
    }

    let mut output = SliceRgbaOutput(out);
    decoded_heic_to_rgba_output(
        decoded,
        transforms,
        auxiliary_alpha,
        &mut output,
        8,
        scale_sample_to_u8,
        u8::MAX,
    )
}

#[cfg(feature = "image-integration")]
fn decoded_heic_to_rgba16_native_endian_bytes(
    decoded: DecodedHeicImage,
    colr: HeicColrOverride,
    transforms: &[isobmff::PrimaryItemTransformProperty],
    auxiliary_alpha: Option<&HeicAuxiliaryAlphaPlane>,
    out: &mut [u8],
) -> Result<(), DecodeError> {
    let (source, transforms, auxiliary_alpha) =
        prepare_heic_color_source(decoded, colr, transforms, auxiliary_alpha)?;
    let auxiliary_alpha = auxiliary_alpha.as_deref();
    let decoded = match source {
        HeicColorSource::Planes(decoded) => decoded,
        HeicColorSource::Yuv444Region(yuv444) => {
            return heic_yuv444_region_to_rgba_output(
                &yuv444,
                transforms,
                auxiliary_alpha,
                &mut NativeEndianRgba16Output(out),
                16,
                convert_heic_to_rgba16_into,
                scale_sample_to_u16,
            );
        }
    };
    // `image` allocates the identity decode buffer through the global
    // allocator, which is naturally aligned on the mobile targets. Reuse the
    // contiguous RGBA16 converter in that common case so its high-bit-depth
    // AArch64 float kernel writes directly into the hook's caller buffer.
    // A deliberately unaligned public slice or any primary transform keeps
    // the byte-wise generic path below. For identity alpha images, color is
    // converted first and the validated auxiliary plane replaces A in-place.
    if transforms.is_empty() {
        let source_bit_depth = heic_bit_depth_for_png_conversion(&decoded)?;
        if heic_storage_bit_depth(source_bit_depth) != 16 {
            return Err(DecodeError::Unsupported(format!(
                "HEIC storage is RGBA{}, not RGBA16",
                heic_storage_bit_depth(source_bit_depth)
            )));
        }
        // SAFETY: `align_to_mut` only exposes the maximally aligned middle;
        // conversion is used solely when it spans the entire caller slice.
        let (prefix, samples, suffix) = unsafe { out.align_to_mut::<u16>() };
        if prefix.is_empty() && suffix.is_empty() {
            if let Some(alpha) = auxiliary_alpha {
                validate_auxiliary_alpha_plane(alpha, decoded.width, decoded.height)?;
            }
            convert_heic_to_rgba16_slice(&decoded, samples).map_err(DecodeError::from)?;
            if let Some(alpha) = auxiliary_alpha {
                apply_auxiliary_alpha_to_rgba16(samples, decoded.width, decoded.height, alpha)?;
            }
            return Ok(());
        }
    }

    let mut output = NativeEndianRgba16Output(out);
    decoded_heic_to_rgba_output(
        decoded,
        transforms,
        auxiliary_alpha,
        &mut output,
        16,
        scale_sample_to_u16,
        u16::MAX,
    )
}

#[cfg(feature = "image-integration")]
fn decoded_heic_to_rgba_output<T: Copy, O: RgbaSampleOutput<T>>(
    decoded: DecodedHeicImage,
    transforms: &[isobmff::PrimaryItemTransformProperty],
    auxiliary_alpha: Option<&HeicAuxiliaryAlphaPlane>,
    out: &mut O,
    storage_bit_depth: u8,
    scale_sample: fn(u16, u8) -> T,
    opaque_alpha: T,
) -> Result<(), DecodeError> {
    let source_bit_depth = heic_bit_depth_for_png_conversion(&decoded)?;
    let source_storage_bit_depth = heic_storage_bit_depth(source_bit_depth);
    if source_storage_bit_depth != storage_bit_depth {
        return Err(DecodeError::Unsupported(format!(
            "HEIC storage is RGBA{source_storage_bit_depth}, not RGBA{storage_bit_depth}"
        )));
    }

    let transform_plan =
        RgbaTransformPlan::from_primary_transforms(decoded.width, decoded.height, transforms)?;
    let expected = checked_rgba_sample_count(
        transform_plan.destination_width,
        transform_plan.destination_height,
    )?;
    if out.sample_len() != expected {
        return Err(DecodeError::TransformGuard(
            TransformGuardError::RgbaSampleCountMismatch {
                stage: "HEIC direct transformed image adapter output",
                actual: out.sample_len(),
                expected,
                width: transform_plan.destination_width,
                height: transform_plan.destination_height,
            },
        ));
    }

    let ycbcr_transform =
        ycbcr_transform_from_matrix(decoded.ycbcr_matrix).map_err(|matrix_coefficients| {
            DecodeHeicError::UnsupportedMatrixCoefficients {
                matrix_coefficients,
            }
        })?;
    validate_heic_plane_dimensions(&decoded.y_plane, decoded.width, decoded.height, "Y")?;
    let expected_y_samples = heic_sample_count(decoded.width, decoded.height, "Y")?;
    if decoded.y_plane.samples.len() != expected_y_samples {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "Y plane has {} samples, expected {expected_y_samples}",
                decoded.y_plane.samples.len()
            ),
        }
        .into());
    }

    let source_width =
        usize::try_from(decoded.width).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!("HEIC width does not fit in usize ({})", decoded.width),
        })?;
    let destination_width = usize::try_from(transform_plan.destination_width).map_err(|_| {
        DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "HEIC transformed width does not fit in usize ({})",
                transform_plan.destination_width
            ),
        }
    })?;
    let destination_height = usize::try_from(transform_plan.destination_height).map_err(|_| {
        DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "HEIC transformed height does not fit in usize ({})",
                transform_plan.destination_height
            ),
        }
    })?;
    let chroma = prepare_heic_chroma(&decoded)?;
    let chroma_midpoint = chroma_midpoint(source_bit_depth);
    let converter = PreparedYcbcrToRgb::new(
        source_bit_depth,
        decoded.ycbcr_range,
        ycbcr_transform,
        decoded.layout == HeicPixelLayout::Yuv420,
    );
    let mono_verbatim = matches!(chroma, HeicChromaPlanes::Monochrome) && source_bit_depth == 8;
    if let Some(alpha) = auxiliary_alpha {
        validate_auxiliary_alpha_plane(alpha, decoded.width, decoded.height)?;
    }

    for destination_y in 0..destination_height {
        for destination_x in 0..destination_width {
            let (source_x, source_y) =
                transform_plan.map_destination_pixel(destination_x, destination_y)?;
            // In-bounds by construction (the plan maps into the validated
            // source dimensions) and the validated sample counts fit usize,
            // so plain indexing cannot overflow — same as the AVIF and
            // uncompressed twins of this loop.
            let source_index = source_y * source_width + source_x;
            let y_sample = i32::from(decoded.y_plane.samples[source_index]);
            let (cb_sample, cr_sample) = match &chroma {
                HeicChromaPlanes::Monochrome => (chroma_midpoint, chroma_midpoint),
                HeicChromaPlanes::Color {
                    u_samples,
                    v_samples,
                    chroma_width,
                    layout,
                } => {
                    let chroma_index =
                        heic_chroma_sample_index(source_x, source_y, *chroma_width, *layout);
                    (
                        i32::from(u_samples[chroma_index]),
                        i32::from(v_samples[chroma_index]),
                    )
                }
            };
            let (red, green, blue) = if mono_verbatim {
                let value = y_sample.clamp(0, 255) as u16;
                (value, value, value)
            } else {
                converter.convert(y_sample, cb_sample, cr_sample)
            };
            let alpha = auxiliary_alpha.map_or(opaque_alpha, |alpha| {
                scale_sample(alpha.samples[source_index], alpha.bit_depth)
            });
            let destination_index = (destination_y * destination_width + destination_x) * 4;
            out.write_sample(destination_index, scale_sample(red, source_bit_depth));
            out.write_sample(destination_index + 1, scale_sample(green, source_bit_depth));
            out.write_sample(destination_index + 2, scale_sample(blue, source_bit_depth));
            out.write_sample(destination_index + 3, alpha);
        }
    }

    Ok(())
}

#[cfg(feature = "image-integration")]
fn decode_avif_bytes_to_rgba8_slice(
    input: &[u8],
    guardrails: DecodeGuardrails,
    out: &mut [u8],
) -> Result<(), DecodeError> {
    let (meta, resolved) = isobmff::resolve_primary_avif_item_graph(input)
        .map_err(DecodeAvifError::ExtractPrimaryPayload)?;
    let transforms =
        isobmff::parse_primary_item_transform_properties_from_resolved_graph(&resolved)
            .map_err(DecodeAvifError::ParsePrimaryTransforms)?;
    let mut source: Option<&mut dyn RandomAccessSource> = None;
    let (decoded, colr) = decode_primary_avif_to_image_from_resolved_graph(
        input,
        &mut source,
        &meta,
        &resolved,
        guardrails.max_pixels,
    )?;
    guardrails.enforce_pixel_count(decoded.width, decoded.height)?;
    decoded_avif_to_rgba8_slice(decoded, colr, &transforms.transforms, out)
}

#[cfg(feature = "image-integration")]
fn decode_avif_bytes_to_rgba16_native_endian_bytes(
    input: &[u8],
    guardrails: DecodeGuardrails,
    out: &mut [u8],
) -> Result<(), DecodeError> {
    let (meta, resolved) = isobmff::resolve_primary_avif_item_graph(input)
        .map_err(DecodeAvifError::ExtractPrimaryPayload)?;
    let transforms =
        isobmff::parse_primary_item_transform_properties_from_resolved_graph(&resolved)
            .map_err(DecodeAvifError::ParsePrimaryTransforms)?;
    let mut source: Option<&mut dyn RandomAccessSource> = None;
    let (decoded, colr) = decode_primary_avif_to_image_from_resolved_graph(
        input,
        &mut source,
        &meta,
        &resolved,
        guardrails.max_pixels,
    )?;
    guardrails.enforce_pixel_count(decoded.width, decoded.height)?;
    decoded_avif_to_rgba16_native_endian_bytes(decoded, colr, &transforms.transforms, out)
}

#[cfg(feature = "image-integration")]
fn decoded_avif_to_rgba8_slice(
    mut decoded: DecodedAvifImage,
    colr: HeicColrOverride,
    transforms: &[isobmff::PrimaryItemTransformProperty],
    out: &mut [u8],
) -> Result<(), DecodeError> {
    if decoded.bit_depth > 8 {
        return Err(DecodeError::Unsupported(
            "AVIF storage is RGBA16, not RGBA8".to_string(),
        ));
    }
    if avif_needs_libheif_yuv_transforms(&decoded, transforms) {
        let (decoded, alpha) = avif_into_heic_planes(decoded)?;
        return decoded_heic_to_rgba8_slice(decoded, colr, transforms, alpha.as_ref(), out);
    }
    colr.apply_to_avif(&mut decoded);
    decoded_avif_to_rgba_output(
        &decoded,
        transforms,
        &mut SliceRgbaOutput(out),
        "AVIF direct transformed RGBA8 image adapter output",
        plane_samples_u8,
        avif_auxiliary_alpha_sample_to_u8,
        scale_sample_to_u8,
        u8::MAX,
    )
}

#[cfg(feature = "image-integration")]
fn decoded_avif_to_rgba16_native_endian_bytes(
    mut decoded: DecodedAvifImage,
    colr: HeicColrOverride,
    transforms: &[isobmff::PrimaryItemTransformProperty],
    out: &mut [u8],
) -> Result<(), DecodeError> {
    if decoded.bit_depth <= 8 {
        return Err(DecodeError::Unsupported(
            "AVIF storage is RGBA8, not RGBA16".to_string(),
        ));
    }
    if avif_needs_libheif_yuv_transforms(&decoded, transforms) {
        let (decoded, alpha) = avif_into_heic_planes(decoded)?;
        return decoded_heic_to_rgba16_native_endian_bytes(
            decoded,
            colr,
            transforms,
            alpha.as_ref(),
            out,
        );
    }
    colr.apply_to_avif(&mut decoded);
    decoded_avif_to_rgba_output(
        &decoded,
        transforms,
        &mut NativeEndianRgba16Output(out),
        "AVIF direct transformed RGBA16 image adapter output",
        plane_samples_u16,
        avif_auxiliary_alpha_sample_to_u16,
        scale_sample_to_u16,
        u16::MAX,
    )
}

#[cfg(feature = "image-integration")]
#[allow(clippy::too_many_arguments)]
fn decoded_avif_to_rgba_output<S, T, O>(
    decoded: &DecodedAvifImage,
    transforms: &[isobmff::PrimaryItemTransformProperty],
    out: &mut O,
    sample_count_stage: &'static str,
    plane_samples: for<'a> fn(&'a AvifPlane, &'static str) -> Result<&'a [S], DecodeAvifError>,
    alpha_sample: fn(&AvifAuxiliaryAlpha<'_>, usize) -> T,
    scale_sample: fn(u16, u8) -> T,
    opaque_alpha: T,
) -> Result<(), DecodeError>
where
    S: Copy + Into<i32>,
    T: Copy,
    O: RgbaSampleOutput<T>,
{
    let transform_plan =
        RgbaTransformPlan::from_primary_transforms(decoded.width, decoded.height, transforms)?;
    let expected = checked_rgba_sample_count(
        transform_plan.destination_width,
        transform_plan.destination_height,
    )?;
    if out.sample_len() != expected {
        return Err(DecodeError::TransformGuard(
            TransformGuardError::RgbaSampleCountMismatch {
                stage: sample_count_stage,
                actual: out.sample_len(),
                expected,
                width: transform_plan.destination_width,
                height: transform_plan.destination_height,
            },
        ));
    }

    let ycbcr_transform =
        ycbcr_transform_from_matrix(decoded.ycbcr_matrix).map_err(|matrix_coefficients| {
            DecodeAvifError::UnsupportedMatrixCoefficients {
                matrix_coefficients,
            }
        })?;
    validate_plane_dimensions(&decoded.y_plane, decoded.width, decoded.height, "Y")?;
    let y_samples = plane_samples(&decoded.y_plane, "Y")?;
    let expected_y_samples = sample_count(decoded.width, decoded.height, "Y")?;
    if y_samples.len() != expected_y_samples {
        return Err(DecodeAvifError::PlaneSampleCountMismatch {
            plane: "Y",
            expected: expected_y_samples,
            actual: y_samples.len(),
        }
        .into());
    }
    let source_width =
        usize::try_from(decoded.width).map_err(|_| DecodeAvifError::PlaneSizeOverflow {
            plane: "RGBA",
            width: decoded.width,
            height: decoded.height,
        })?;
    let destination_width = usize::try_from(transform_plan.destination_width).map_err(|_| {
        DecodeAvifError::PlaneSizeOverflow {
            plane: "RGBA",
            width: transform_plan.destination_width,
            height: transform_plan.destination_height,
        }
    })?;
    let destination_height = usize::try_from(transform_plan.destination_height).map_err(|_| {
        DecodeAvifError::PlaneSizeOverflow {
            plane: "RGBA",
            width: transform_plan.destination_width,
            height: transform_plan.destination_height,
        }
    })?;
    let chroma = prepare_chroma(decoded, plane_samples)?;
    let alpha = prepare_avif_auxiliary_alpha(decoded, expected_y_samples)?;
    let chroma_midpoint = chroma_midpoint(decoded.bit_depth);
    let converter = PreparedYcbcrToRgb::new(
        decoded.bit_depth,
        decoded.ycbcr_range,
        ycbcr_transform,
        decoded.layout == AvifPixelLayout::Yuv420,
    );
    let mono_verbatim = matches!(chroma, ChromaPlanes::Monochrome) && decoded.bit_depth == 8;

    for destination_y in 0..destination_height {
        for destination_x in 0..destination_width {
            let (source_x, source_y) =
                transform_plan.map_destination_pixel(destination_x, destination_y)?;
            let source_index = source_y * source_width + source_x;
            let y_sample: i32 = y_samples[source_index].into();
            let (cb_sample, cr_sample) = match &chroma {
                ChromaPlanes::Monochrome => (chroma_midpoint, chroma_midpoint),
                ChromaPlanes::Color {
                    u_samples,
                    v_samples,
                    chroma_width,
                    layout,
                } => {
                    let chroma_index =
                        chroma_sample_index(source_x, source_y, *chroma_width, *layout);
                    (
                        u_samples[chroma_index].into(),
                        v_samples[chroma_index].into(),
                    )
                }
            };
            let (red, green, blue) = if mono_verbatim {
                let value = y_sample.clamp(0, 255) as u16;
                (value, value, value)
            } else {
                converter.convert(y_sample, cb_sample, cr_sample)
            };
            let destination_index = (destination_y * destination_width + destination_x) * 4;
            out.write_sample(destination_index, scale_sample(red, decoded.bit_depth));
            out.write_sample(
                destination_index + 1,
                scale_sample(green, decoded.bit_depth),
            );
            out.write_sample(destination_index + 2, scale_sample(blue, decoded.bit_depth));
            out.write_sample(
                destination_index + 3,
                alpha
                    .as_ref()
                    .map(|plane| alpha_sample(plane, source_index))
                    .unwrap_or(opaque_alpha),
            );
        }
    }

    Ok(())
}

#[cfg(feature = "image-integration")]
fn try_decode_uncompressed_heif_to_rgba_output<T: Copy, O: RgbaSampleOutput<T>>(
    input: &[u8],
    guardrails: &DecodeGuardrails,
    out: &mut O,
    storage_bit_depth: u8,
    scale_sample: fn(u16, u8) -> T,
) -> Result<bool, DecodeError> {
    let properties = match isobmff::parse_primary_uncompressed_item_properties(input) {
        Ok(properties) => properties,
        Err(isobmff::ParsePrimaryUncompressedPropertiesError::UnexpectedPrimaryItemType {
            ..
        }) => return Ok(false),
        Err(err) => return Err(DecodeUncompressedError::ParsePrimaryProperties(err).into()),
    };
    guardrails.enforce_pixel_count(properties.ispe.width, properties.ispe.height)?;
    let transforms = isobmff::parse_primary_item_transform_properties(input)
        .map_err(DecodeUncompressedError::ParsePrimaryTransforms)?
        .transforms;
    let mut source: Option<&mut dyn RandomAccessSource> = None;
    let decoded = decode_primary_uncompressed_to_channels_internal(input, &mut source)?;
    let source_storage_bit_depth = heic_storage_bit_depth(decoded.output_bit_depth);
    if source_storage_bit_depth != storage_bit_depth {
        return Err(DecodeError::Unsupported(format!(
            "uncompressed HEIF storage is RGBA{source_storage_bit_depth}, not RGBA{storage_bit_depth}"
        )));
    }

    let transform_plan =
        RgbaTransformPlan::from_primary_transforms(decoded.width, decoded.height, &transforms)?;
    let expected = checked_rgba_sample_count(
        transform_plan.destination_width,
        transform_plan.destination_height,
    )?;
    if out.sample_len() != expected {
        return Err(DecodeError::TransformGuard(
            TransformGuardError::RgbaSampleCountMismatch {
                stage: "uncompressed HEIF direct transformed image adapter output",
                actual: out.sample_len(),
                expected,
                width: transform_plan.destination_width,
                height: transform_plan.destination_height,
            },
        ));
    }

    let source_width =
        usize::try_from(decoded.width).map_err(|_| DecodeUncompressedError::InvalidInput {
            detail: format!(
                "uncompressed image width {} cannot be represented",
                decoded.width
            ),
        })?;
    let destination_width = usize::try_from(transform_plan.destination_width).map_err(|_| {
        DecodeUncompressedError::InvalidInput {
            detail: format!(
                "uncompressed transformed width {} cannot be represented",
                transform_plan.destination_width
            ),
        }
    })?;
    let destination_height = usize::try_from(transform_plan.destination_height).map_err(|_| {
        DecodeUncompressedError::InvalidInput {
            detail: format!(
                "uncompressed transformed height {} cannot be represented",
                transform_plan.destination_height
            ),
        }
    })?;
    for destination_y in 0..destination_height {
        for destination_x in 0..destination_width {
            let (source_x, source_y) =
                transform_plan.map_destination_pixel(destination_x, destination_y)?;
            let source_index = source_y * source_width + source_x;
            let rgba = decoded.rgba_at(source_index)?;
            let destination_index = (destination_y * destination_width + destination_x) * 4;
            for (channel, sample) in rgba.into_iter().enumerate() {
                out.write_sample(
                    destination_index + channel,
                    scale_sample(sample, decoded.output_bit_depth),
                );
            }
        }
    }

    Ok(true)
}

#[cfg(feature = "image-integration")]
fn decode_heif_bytes_to_rgba8_slice(
    input: &[u8],
    guardrails: DecodeGuardrails,
    preextracted: Option<isobmff::HeicPrimaryItemDataWithGrid>,
    out: &mut [u8],
) -> Result<(), DecodeError> {
    let mut output = SliceRgbaOutput(out);
    if try_decode_uncompressed_heif_to_rgba_output(
        input,
        &guardrails,
        &mut output,
        8,
        scale_sample_to_u8,
    )? {
        return Ok(());
    }
    decode_heif_bytes_to_rgba_slice(
        input,
        guardrails,
        preextracted,
        out,
        decode_primary_heic_grid_to_rgba8_slice,
        decoded_heic_to_rgba8_slice,
    )
}

#[cfg(feature = "image-integration")]
fn decode_heif_bytes_to_rgba16_native_endian_bytes(
    input: &[u8],
    guardrails: DecodeGuardrails,
    preextracted: Option<isobmff::HeicPrimaryItemDataWithGrid>,
    out: &mut [u8],
) -> Result<(), DecodeError> {
    let mut output = NativeEndianRgba16Output(out);
    if try_decode_uncompressed_heif_to_rgba_output(
        input,
        &guardrails,
        &mut output,
        16,
        scale_sample_to_u16,
    )? {
        return Ok(());
    }
    // The 16-bit functions write native-endian u16 samples into the byte
    // slice, so they instantiate the shared dispatch at T = u8 just like the
    // RGBA8 twin above.
    decode_heif_bytes_to_rgba_slice(
        input,
        guardrails,
        preextracted,
        out,
        decode_primary_heic_grid_to_rgba16_native_endian_bytes,
        decoded_heic_to_rgba16_native_endian_bytes,
    )
}

#[cfg(feature = "image-integration")]
type HeicGridSliceDecode<T> = fn(
    &isobmff::HeicGridPrimaryItemData,
    &[isobmff::PrimaryItemTransformProperty],
    Option<&HeicAuxiliaryAlphaPlane>,
    &mut [T],
) -> Result<(), DecodeError>;

#[cfg(feature = "image-integration")]
type HeicCodedSliceDecode<T> = fn(
    DecodedHeicImage,
    HeicColrOverride,
    &[isobmff::PrimaryItemTransformProperty],
    Option<&HeicAuxiliaryAlphaPlane>,
    &mut [T],
) -> Result<(), DecodeError>;

#[cfg(feature = "image-integration")]
fn decode_heif_bytes_to_rgba_slice<T>(
    input: &[u8],
    guardrails: DecodeGuardrails,
    preextracted: Option<isobmff::HeicPrimaryItemDataWithGrid>,
    out: &mut [T],
    decode_grid_slice: HeicGridSliceDecode<T>,
    decode_coded_slice: HeicCodedSliceDecode<T>,
) -> Result<(), DecodeError> {
    let transforms = isobmff::parse_primary_item_transform_properties(input)
        .map_err(DecodeHeicError::ParsePrimaryTransforms)?
        .transforms;
    let mut source: Option<&mut dyn RandomAccessSource> = None;
    let primary_with_grid = match preextracted {
        Some(primary_with_grid) => primary_with_grid,
        None => isobmff::extract_primary_heic_item_data_with_grid(input)
            .map_err(DecodeHeicError::from)?,
    };

    match primary_with_grid {
        isobmff::HeicPrimaryItemDataWithGrid::Grid(grid_data) => {
            let auxiliary_alpha = decode_primary_heic_grid_auxiliary_alpha(
                input,
                &mut source,
                &grid_data,
                &guardrails,
            )?;
            decode_grid_slice(&grid_data, &transforms, auxiliary_alpha.as_ref(), out)
        }
        isobmff::HeicPrimaryItemDataWithGrid::Coded(item_data) => {
            let (decoded, colr, auxiliary_alpha) = decode_primary_heic_coded_item_with_alpha(
                input,
                &mut source,
                &item_data,
                &guardrails,
            )?;
            decode_coded_slice(decoded, colr, &transforms, auxiliary_alpha.as_ref(), out)
        }
    }
}

fn enforce_and_resolve_input_family(
    input: &[u8],
    hint: Option<HeifInputFamily>,
    guardrails: &DecodeGuardrails,
) -> Result<HeifInputFamily, DecodeError> {
    guardrails.enforce_input_bytes(input.len() as u64)?;
    detect_input_family_from_ftyp(input)
        .or(hint)
        .ok_or_else(unknown_input_family_error)
}

fn unknown_input_family_error() -> DecodeError {
    DecodeError::Unsupported(
        "Unsupported HEIF/AVIF file type: could not infer image family from ftyp brands"
            .to_string(),
    )
}

#[cfg(feature = "image-integration")]
fn decode_bytes_to_rgba_layout_with_hint_and_guardrails(
    input: &[u8],
    hint: Option<HeifInputFamily>,
    guardrails: DecodeGuardrails,
) -> Result<RgbaLayoutProbe, DecodeError> {
    match enforce_and_resolve_input_family(input, hint, &guardrails)? {
        HeifInputFamily::Heif => decode_heif_bytes_to_rgba_layout(input, guardrails),
        HeifInputFamily::Avif => decode_avif_bytes_to_rgba_layout(input, guardrails)
            .map(RgbaLayoutProbe::without_extraction),
    }
}

#[cfg(feature = "image-integration")]
fn decode_bytes_to_rgba8_slice_with_hint_and_guardrails(
    input: &[u8],
    hint: Option<HeifInputFamily>,
    guardrails: DecodeGuardrails,
    preextracted_heic: Option<isobmff::HeicPrimaryItemDataWithGrid>,
    out: &mut [u8],
) -> Result<(), DecodeError> {
    match enforce_and_resolve_input_family(input, hint, &guardrails)? {
        HeifInputFamily::Heif => {
            decode_heif_bytes_to_rgba8_slice(input, guardrails, preextracted_heic, out)
        }
        HeifInputFamily::Avif => decode_avif_bytes_to_rgba8_slice(input, guardrails, out),
    }
}

#[cfg(feature = "image-integration")]
fn decode_bytes_to_rgba16_native_endian_bytes_with_hint_and_guardrails(
    input: &[u8],
    hint: Option<HeifInputFamily>,
    guardrails: DecodeGuardrails,
    preextracted_heic: Option<isobmff::HeicPrimaryItemDataWithGrid>,
    out: &mut [u8],
) -> Result<(), DecodeError> {
    if !out.len().is_multiple_of(std::mem::size_of::<u16>()) {
        return Err(DecodeError::Unsupported(
            "RGBA16 image adapter output has an odd byte length".to_string(),
        ));
    }
    match enforce_and_resolve_input_family(input, hint, &guardrails)? {
        HeifInputFamily::Heif => decode_heif_bytes_to_rgba16_native_endian_bytes(
            input,
            guardrails,
            preextracted_heic,
            out,
        ),
        HeifInputFamily::Avif => {
            decode_avif_bytes_to_rgba16_native_endian_bytes(input, guardrails, out)
        }
    }
}

fn decode_avif_bytes_to_png(
    input: &[u8],
    output_path: &Path,
    guardrails: DecodeGuardrails,
) -> Result<(), DecodeError> {
    let decoded = decode_avif_bytes_to_rgba(input, guardrails)?;
    write_decoded_rgba_image_to_png(&decoded, output_path)
}

fn decode_heif_bytes_to_png(
    input: &[u8],
    output_path: &Path,
    guardrails: DecodeGuardrails,
) -> Result<(), DecodeError> {
    let decoded = decode_heif_bytes_to_rgba(input, guardrails)?;
    write_decoded_rgba_image_to_png(&decoded, output_path)
}

fn extension_family_hint(path: &Path) -> Option<HeifInputFamily> {
    let extension = path.extension()?.to_str()?;
    if extension.eq_ignore_ascii_case("avif") {
        return Some(HeifInputFamily::Avif);
    }
    if extension.eq_ignore_ascii_case("heic")
        || extension.eq_ignore_ascii_case("heif")
        || extension.eq_ignore_ascii_case("hif")
    {
        return Some(HeifInputFamily::Heif);
    }
    None
}

pub fn path_extension_is_heif(path: &Path) -> bool {
    matches!(extension_family_hint(path), Some(HeifInputFamily::Heif))
}

pub fn path_extension_is_heif_family(path: &Path) -> bool {
    extension_family_hint(path).is_some()
}

fn has_file_brand(ftyp: &isobmff::FileTypeBox, accepted: &[[u8; 4]]) -> bool {
    accepted.contains(&ftyp.major_brand.as_bytes())
        || ftyp
            .compatible_brands
            .iter()
            .any(|brand| accepted.contains(&brand.as_bytes()))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SourceTopLevelBoxHeader {
    box_type: [u8; 4],
    box_size: u64,
    header_size: u8,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SourceTopLevelBox {
    offset: u64,
    header: SourceTopLevelBoxHeader,
    bytes: Vec<u8>,
}

fn read_u32_be_from(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn read_u64_be_from(bytes: &[u8]) -> u64 {
    u64::from_be_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ])
}

fn parse_source_top_level_box_header(
    probe: &[u8],
    offset: u64,
    available: u64,
) -> Result<SourceTopLevelBoxHeader, DecodeError> {
    if probe.len() < BASIC_BOX_HEADER_SIZE {
        return Err(DecodeError::Unsupported(format!(
            "truncated BMFF box header at offset {offset} (available: {} bytes, required: {BASIC_BOX_HEADER_SIZE})",
            probe.len()
        )));
    }

    let size32 = read_u32_be_from(&probe[0..4]);
    let box_type = [probe[4], probe[5], probe[6], probe[7]];

    let mut header_size = BASIC_BOX_HEADER_SIZE;
    let box_size = if size32 == 1 {
        let needed = BASIC_BOX_HEADER_SIZE + LARGE_BOX_SIZE_FIELD_SIZE;
        if probe.len() < needed {
            return Err(DecodeError::Unsupported(format!(
                "truncated BMFF largesize field at offset {offset} (available: {} bytes, required: {needed})",
                probe.len()
            )));
        }
        header_size = needed;
        read_u64_be_from(&probe[BASIC_BOX_HEADER_SIZE..needed])
    } else if size32 == 0 {
        available
    } else {
        u64::from(size32)
    };

    if box_type == UUID_BOX_TYPE {
        let needed = header_size + UUID_EXTENDED_TYPE_SIZE;
        if probe.len() < needed {
            return Err(DecodeError::Unsupported(format!(
                "truncated BMFF uuid extended type at offset {offset} (available: {} bytes, required: {needed})",
                probe.len()
            )));
        }
        header_size = needed;
    }

    let header_size_u8 = u8::try_from(header_size).map_err(|_| {
        DecodeError::Unsupported(format!(
            "BMFF header size {header_size} at offset {offset} does not fit in u8"
        ))
    })?;
    let header_size_u64 = u64::from(header_size_u8);
    if box_size < header_size_u64 {
        return Err(DecodeError::Unsupported(format!(
            "invalid BMFF box size at offset {offset}: box_size={box_size}, header_size={header_size_u8}"
        )));
    }
    if box_size > available {
        return Err(DecodeError::Unsupported(format!(
            "BMFF box at offset {offset} exceeds available bytes: box_size={box_size}, available={available}"
        )));
    }

    Ok(SourceTopLevelBoxHeader {
        box_type,
        box_size,
        header_size: header_size_u8,
    })
}

fn read_selected_top_level_boxes_from_source<S: RandomAccessSource>(
    source: &mut S,
    selected_types: &[[u8; 4]],
) -> Result<Vec<SourceTopLevelBox>, DecodeError> {
    if selected_types.is_empty() {
        return Ok(Vec::new());
    }

    let mut selected = Vec::new();
    let mut found = vec![false; selected_types.len()];
    let source_len = source.len();
    let mut cursor = 0_u64;

    while cursor < source_len {
        let available = source_len - cursor;
        let probe_len_u64 = available.min(TOP_LEVEL_BOX_HEADER_PROBE_SIZE as u64);
        let probe_len = usize::try_from(probe_len_u64).map_err(|_| {
            DecodeError::Unsupported(format!(
                "top-level box probe size {probe_len_u64} at offset {cursor} does not fit in usize"
            ))
        })?;
        let probe = source
            .read_range(cursor, probe_len)
            .map_err(decode_error_from_source_read_error)?;
        let header = parse_source_top_level_box_header(&probe, cursor, available)?;
        let box_size_usize = usize::try_from(header.box_size).map_err(|_| {
            DecodeError::Unsupported(format!(
                "top-level box {} at offset {cursor} has size {} that does not fit in usize",
                String::from_utf8_lossy(&header.box_type),
                header.box_size
            ))
        })?;

        if let Some(selected_index) = selected_types
            .iter()
            .position(|kind| *kind == header.box_type)
            && !found[selected_index]
        {
            let box_bytes = source
                .read_range(cursor, box_size_usize)
                .map_err(decode_error_from_source_read_error)?;
            selected.push(SourceTopLevelBox {
                offset: cursor,
                header,
                bytes: box_bytes,
            });
            found[selected_index] = true;
            if found.iter().all(|value| *value) {
                break;
            }
        }

        cursor = cursor.checked_add(header.box_size).ok_or_else(|| {
            DecodeError::Unsupported(format!(
                "top-level box offset overflow while scanning source at offset {cursor} (size {})",
                header.box_size
            ))
        })?;
    }

    Ok(selected)
}

fn detect_input_family_from_source_selected_boxes(
    selected: &[SourceTopLevelBox],
) -> Result<Option<HeifInputFamily>, DecodeError> {
    let Some(ftyp_box) = selected
        .iter()
        .find(|candidate| candidate.header.box_type == FTYP_BOX_TYPE)
    else {
        return Ok(None);
    };
    let parsed = isobmff::parse_boxes(&ftyp_box.bytes).map_err(|err| {
        DecodeError::Unsupported(format!(
            "failed to parse top-level ftyp box from source at offset {}: {err}",
            ftyp_box.offset
        ))
    })?;
    let Some(parsed_ftyp_box) = parsed.first() else {
        return Ok(None);
    };
    let ftyp = parsed_ftyp_box.parse_ftyp().map_err(|err| {
        DecodeError::Unsupported(format!(
            "failed to parse ftyp payload from source at offset {}: {err}",
            ftyp_box.offset
        ))
    })?;
    if has_file_brand(&ftyp, &AVIF_FILE_BRANDS) {
        return Ok(Some(HeifInputFamily::Avif));
    }
    if has_file_brand(&ftyp, &HEIF_FILE_BRANDS) {
        return Ok(Some(HeifInputFamily::Heif));
    }
    Ok(None)
}

fn encode_source_selected_top_level_boxes(selected: &[SourceTopLevelBox]) -> Vec<u8> {
    let mut ordered: Vec<&SourceTopLevelBox> = selected.iter().collect();
    ordered.sort_by_key(|entry| entry.offset);
    let mut bytes = Vec::new();
    for entry in ordered {
        if entry.header.box_type == FTYP_BOX_TYPE || entry.header.box_type == META_BOX_TYPE {
            bytes.extend_from_slice(&entry.bytes);
        }
    }
    bytes
}

fn detect_input_family_from_ftyp(input: &[u8]) -> Option<HeifInputFamily> {
    let boxes = isobmff::parse_boxes(input).ok()?;
    let ftyp_box = boxes
        .iter()
        .find(|parsed| parsed.header.box_type.as_bytes() == *b"ftyp")?;
    let ftyp = ftyp_box.parse_ftyp().ok()?;
    if has_file_brand(&ftyp, &AVIF_FILE_BRANDS) {
        return Some(HeifInputFamily::Avif);
    }
    if has_file_brand(&ftyp, &HEIF_FILE_BRANDS) {
        return Some(HeifInputFamily::Heif);
    }
    None
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DecodeGuardrails {
    pub max_input_bytes: Option<u64>,
    pub max_pixels: Option<u64>,
    pub max_temp_spool_bytes: Option<u64>,
    pub temp_spool_directory: Option<PathBuf>,
}

impl DecodeGuardrails {
    fn enforce_input_bytes(&self, actual_bytes: u64) -> Result<(), DecodeError> {
        if let Some(max_input_bytes) = self.max_input_bytes
            && actual_bytes > max_input_bytes
        {
            return Err(DecodeGuardrailError::InputTooLarge {
                actual_bytes,
                max_input_bytes,
            }
            .into());
        }
        Ok(())
    }

    fn enforce_pixel_count(&self, width: u32, height: u32) -> Result<(), DecodeError> {
        if let Some(max_pixels) = self.max_pixels {
            let actual_pixels = u64::from(width) * u64::from(height);
            if actual_pixels > max_pixels {
                return Err(DecodeGuardrailError::PixelCountExceeded {
                    width,
                    height,
                    actual_pixels,
                    max_pixels,
                }
                .into());
            }
        }
        Ok(())
    }

    fn temp_spool_options(&self) -> TempFileSpoolOptions {
        TempFileSpoolOptions {
            max_spool_bytes: self.max_temp_spool_bytes,
            spool_directory: self.temp_spool_directory.clone(),
        }
    }
}

fn decode_bytes_to_rgba_with_hint_and_guardrails(
    input: &[u8],
    hint: Option<HeifInputFamily>,
    guardrails: DecodeGuardrails,
) -> Result<DecodedRgbaImage, DecodeError> {
    match enforce_and_resolve_input_family(input, hint, &guardrails)? {
        HeifInputFamily::Avif => decode_avif_bytes_to_rgba(input, guardrails),
        HeifInputFamily::Heif => decode_heif_bytes_to_rgba(input, guardrails),
    }
}

fn decode_bytes_to_rgb8_with_hint_and_guardrails(
    input: &[u8],
    hint: Option<HeifInputFamily>,
    guardrails: DecodeGuardrails,
) -> Result<DecodedRgbImage, DecodeError> {
    match enforce_and_resolve_input_family(input, hint, &guardrails)? {
        HeifInputFamily::Heif => decode_heif_bytes_to_rgb8(input, guardrails),
        HeifInputFamily::Avif => Err(DecodeError::Unsupported(
            "direct RGB8 output currently supports coded HEIC/HEIF inputs".to_string(),
        )),
    }
}

fn decode_bytes_to_png_with_hint_and_guardrails(
    input: &[u8],
    hint: Option<HeifInputFamily>,
    output_path: &Path,
    guardrails: DecodeGuardrails,
) -> Result<(), DecodeError> {
    match enforce_and_resolve_input_family(input, hint, &guardrails)? {
        HeifInputFamily::Avif => decode_avif_bytes_to_png(input, output_path, guardrails),
        HeifInputFamily::Heif => decode_heif_bytes_to_png(input, output_path, guardrails),
    }
}

fn decode_error_from_source_read_error(err: SourceReadError) -> DecodeError {
    match err {
        SourceReadError::Io { source, .. } => DecodeError::Io(source),
        SourceReadError::SpoolLimitExceeded {
            attempted,
            max_allowed,
        } => DecodeGuardrailError::TempSpoolLimitExceeded {
            attempted_bytes: attempted,
            max_temp_spool_bytes: max_allowed,
        }
        .into(),
        SourceReadError::SpoolDirectoryCreateFailed { directory, source } => {
            DecodeGuardrailError::TempSpoolDirectoryCreateFailed {
                directory,
                io_error_kind: source.kind(),
            }
            .into()
        }
        SourceReadError::SpoolDirectoryOpenFailed { directory, source } => {
            DecodeGuardrailError::TempSpoolDirectoryOpenFailed {
                directory,
                io_error_kind: source.kind(),
            }
            .into()
        }
        SourceReadError::RangeOverflow { .. } | SourceReadError::OutOfBounds { .. } => {
            DecodeError::Unsupported(err.to_string())
        }
    }
}

fn decode_source_to_rgba_with_hint_and_guardrails<S: RandomAccessSource>(
    source: &mut S,
    hint: Option<HeifInputFamily>,
    guardrails: DecodeGuardrails,
) -> Result<DecodedRgbaImage, DecodeError> {
    guardrails.enforce_input_bytes(source.len())?;
    let selected =
        read_selected_top_level_boxes_from_source(source, &[FTYP_BOX_TYPE, META_BOX_TYPE])?;
    let source_family_hint = detect_input_family_from_source_selected_boxes(&selected)?;
    let input = encode_source_selected_top_level_boxes(&selected);
    let family = source_family_hint
        .or(hint)
        .ok_or_else(unknown_input_family_error)?;
    match family {
        HeifInputFamily::Avif => decode_avif_source_to_rgba(source, &input, guardrails),
        HeifInputFamily::Heif => decode_heif_source_to_rgba(source, &input, guardrails),
    }
}

fn decode_source_to_rgb8_with_hint_and_guardrails<S: RandomAccessSource>(
    source: &mut S,
    hint: Option<HeifInputFamily>,
    guardrails: DecodeGuardrails,
) -> Result<DecodedRgbImage, DecodeError> {
    guardrails.enforce_input_bytes(source.len())?;
    let selected =
        read_selected_top_level_boxes_from_source(source, &[FTYP_BOX_TYPE, META_BOX_TYPE])?;
    let source_family_hint = detect_input_family_from_source_selected_boxes(&selected)?;
    let input = encode_source_selected_top_level_boxes(&selected);
    match source_family_hint
        .or(hint)
        .ok_or_else(unknown_input_family_error)?
    {
        HeifInputFamily::Heif => decode_heif_source_to_rgb8(source, &input, guardrails),
        HeifInputFamily::Avif => Err(DecodeError::Unsupported(
            "direct RGB8 output currently supports coded HEIC/HEIF inputs".to_string(),
        )),
    }
}

fn decode_source_to_png_with_hint_and_guardrails<S: RandomAccessSource>(
    source: &mut S,
    hint: Option<HeifInputFamily>,
    output_path: &Path,
    guardrails: DecodeGuardrails,
) -> Result<(), DecodeError> {
    let decoded = decode_source_to_rgba_with_hint_and_guardrails(source, hint, guardrails)?;
    write_decoded_rgba_image_to_png(&decoded, output_path)
}

fn decode_read_to_rgba_with_hint_and_guardrails<R: Read>(
    input_reader: R,
    hint: Option<HeifInputFamily>,
    guardrails: DecodeGuardrails,
) -> Result<DecodedRgbaImage, DecodeError> {
    let mut source = TempFileSpoolSource::from_reader_with_options(
        input_reader,
        guardrails.temp_spool_options(),
    )
    .map_err(decode_error_from_source_read_error)?;
    decode_source_to_rgba_with_hint_and_guardrails(&mut source, hint, guardrails)
}

fn decode_read_to_png_with_hint_and_guardrails<R: Read>(
    input_reader: R,
    hint: Option<HeifInputFamily>,
    output_path: &Path,
    guardrails: DecodeGuardrails,
) -> Result<(), DecodeError> {
    let mut source = TempFileSpoolSource::from_reader_with_options(
        input_reader,
        guardrails.temp_spool_options(),
    )
    .map_err(decode_error_from_source_read_error)?;
    decode_source_to_png_with_hint_and_guardrails(&mut source, hint, output_path, guardrails)
}

pub fn decode_bytes_to_rgba_with_guardrails(
    input: &[u8],
    guardrails: DecodeGuardrails,
) -> Result<DecodedRgbaImage, DecodeError> {
    decode_bytes_to_rgba_with_hint_and_guardrails(input, None, guardrails)
}

pub fn decode_bytes_to_rgba(input: &[u8]) -> Result<DecodedRgbaImage, DecodeError> {
    decode_bytes_to_rgba_with_guardrails(input, DecodeGuardrails::default())
}

pub fn decode_bytes_to_rgb8_with_guardrails(
    input: &[u8],
    guardrails: DecodeGuardrails,
) -> Result<DecodedRgbImage, DecodeError> {
    decode_bytes_to_rgb8_with_hint_and_guardrails(input, Some(HeifInputFamily::Heif), guardrails)
}

pub fn decode_bytes_to_rgb8(input: &[u8]) -> Result<DecodedRgbImage, DecodeError> {
    decode_bytes_to_rgb8_with_guardrails(input, DecodeGuardrails::default())
}

pub fn decode_read_to_rgba_with_guardrails<R: Read>(
    input_reader: R,
    guardrails: DecodeGuardrails,
) -> Result<DecodedRgbaImage, DecodeError> {
    decode_read_to_rgba_with_hint_and_guardrails(input_reader, None, guardrails)
}

pub fn decode_read_to_rgba<R: Read>(input_reader: R) -> Result<DecodedRgbaImage, DecodeError> {
    decode_read_to_rgba_with_guardrails(input_reader, DecodeGuardrails::default())
}

pub fn decode_bufread_to_rgba_with_guardrails<R: BufRead>(
    input_reader: R,
    guardrails: DecodeGuardrails,
) -> Result<DecodedRgbaImage, DecodeError> {
    decode_read_to_rgba_with_hint_and_guardrails(input_reader, None, guardrails)
}

pub fn decode_bufread_to_rgba<R: BufRead>(
    input_reader: R,
) -> Result<DecodedRgbaImage, DecodeError> {
    decode_bufread_to_rgba_with_guardrails(input_reader, DecodeGuardrails::default())
}

pub fn decode_path_to_rgba_with_guardrails(
    input_path: &Path,
    guardrails: DecodeGuardrails,
) -> Result<DecodedRgbaImage, DecodeError> {
    if !input_path.exists() {
        return Err(DecodeError::Unsupported(format!(
            "Input file does not exist: {}",
            input_path.display()
        )));
    }
    let mut source = FileSource::open(input_path).map_err(decode_error_from_source_read_error)?;
    decode_source_to_rgba_with_hint_and_guardrails(
        &mut source,
        extension_family_hint(input_path),
        guardrails,
    )
}

pub fn decode_path_to_rgba(input_path: &Path) -> Result<DecodedRgbaImage, DecodeError> {
    decode_path_to_rgba_with_guardrails(input_path, DecodeGuardrails::default())
}

pub fn decode_path_to_rgb8_with_guardrails(
    input_path: &Path,
    guardrails: DecodeGuardrails,
) -> Result<DecodedRgbImage, DecodeError> {
    if !input_path.exists() {
        return Err(DecodeError::Unsupported(format!(
            "Input file does not exist: {}",
            input_path.display()
        )));
    }
    let mut source = FileSource::open(input_path).map_err(decode_error_from_source_read_error)?;
    decode_source_to_rgb8_with_hint_and_guardrails(
        &mut source,
        extension_family_hint(input_path),
        guardrails,
    )
}

pub fn decode_path_to_rgb8(input_path: &Path) -> Result<DecodedRgbImage, DecodeError> {
    decode_path_to_rgb8_with_guardrails(input_path, DecodeGuardrails::default())
}

pub fn decode_file_to_rgba(input_path: &Path) -> Result<DecodedRgbaImage, DecodeError> {
    decode_path_to_rgba(input_path)
}

pub fn decode_bytes_to_png_with_guardrails(
    input: &[u8],
    output_path: &Path,
    guardrails: DecodeGuardrails,
) -> Result<(), DecodeError> {
    decode_bytes_to_png_with_hint_and_guardrails(input, None, output_path, guardrails)
}

pub fn decode_bytes_to_png(input: &[u8], output_path: &Path) -> Result<(), DecodeError> {
    decode_bytes_to_png_with_guardrails(input, output_path, DecodeGuardrails::default())
}

pub fn decode_read_to_png_with_guardrails<R: Read>(
    input_reader: R,
    output_path: &Path,
    guardrails: DecodeGuardrails,
) -> Result<(), DecodeError> {
    decode_read_to_png_with_hint_and_guardrails(input_reader, None, output_path, guardrails)
}

pub fn decode_read_to_png<R: Read>(input_reader: R, output_path: &Path) -> Result<(), DecodeError> {
    decode_read_to_png_with_guardrails(input_reader, output_path, DecodeGuardrails::default())
}

pub fn decode_bufread_to_png_with_guardrails<R: BufRead>(
    input_reader: R,
    output_path: &Path,
    guardrails: DecodeGuardrails,
) -> Result<(), DecodeError> {
    decode_read_to_png_with_hint_and_guardrails(input_reader, None, output_path, guardrails)
}

pub fn decode_bufread_to_png<R: BufRead>(
    input_reader: R,
    output_path: &Path,
) -> Result<(), DecodeError> {
    decode_bufread_to_png_with_guardrails(input_reader, output_path, DecodeGuardrails::default())
}

pub fn decode_path_to_png_with_guardrails(
    input_path: &Path,
    output_path: &Path,
    guardrails: DecodeGuardrails,
) -> Result<(), DecodeError> {
    if !input_path.exists() {
        return Err(DecodeError::Unsupported(format!(
            "Input file does not exist: {}",
            input_path.display()
        )));
    }
    let mut source = FileSource::open(input_path).map_err(decode_error_from_source_read_error)?;
    decode_source_to_png_with_hint_and_guardrails(
        &mut source,
        extension_family_hint(input_path),
        output_path,
        guardrails,
    )
}

pub fn decode_path_to_png(input_path: &Path, output_path: &Path) -> Result<(), DecodeError> {
    decode_path_to_png_with_guardrails(input_path, output_path, DecodeGuardrails::default())
}

pub fn decode_file_to_png(input_path: &Path, output_path: &Path) -> Result<(), DecodeError> {
    decode_path_to_png(input_path, output_path)
}

pub fn write_decoded_rgba_to_png(
    decoded: &DecodedRgbaImage,
    output_path: &Path,
) -> Result<(), DecodeError> {
    write_decoded_rgba_image_to_png(decoded, output_path)
}

fn primary_icc_profile_from_resolved_avif_graph(
    resolved: &isobmff::ResolvedPrimaryItemGraph<'_>,
) -> Option<Vec<u8>> {
    let mut colr = isobmff::PrimaryItemColorProperties::default();
    for property in &resolved.primary_item.properties {
        if property.property.header.box_type.as_bytes() != *b"colr" {
            continue;
        }
        // Tolerate individually malformed colr boxes (libheif parses each
        // independently) instead of discarding an already-found profile.
        if let Ok(parsed_colr) = property.property.parse_colr() {
            match parsed_colr.information {
                isobmff::ColorInformation::Nclx(profile) => {
                    colr.nclx = Some(profile);
                }
                isobmff::ColorInformation::Icc(profile) => {
                    colr.icc = Some(profile);
                }
            }
        }
    }

    icc_profile_from_color_properties(&colr)
}

fn primary_icc_profile_from_heic(input: &[u8]) -> Option<Vec<u8>> {
    isobmff::primary_heic_color_properties(input)
        .and_then(|colr| icc_profile_from_color_properties(&colr))
}

fn icc_profile_from_color_properties(
    colr: &isobmff::PrimaryItemColorProperties,
) -> Option<Vec<u8>> {
    if let Some(profile) = &colr.icc {
        return Some(profile.profile.clone());
    }

    colr.nclx.as_ref().and_then(nclx_to_icc_profile)
}

const ICC_D50_X: f64 = 63190.0 / 65536.0;
const ICC_D50_Z: f64 = 54061.0 / 65536.0;

fn nclx_to_icc_profile(nclx: &isobmff::NclxColorProfile) -> Option<Vec<u8>> {
    if nclx.is_undefined() {
        return None;
    }

    // H.273 defines transfer codes 6 (BT.601) and 14/15 (BT.2020 10/12-bit)
    // as functionally identical to 1 (BT.709). Still-image pipelines render
    // that OETF as sRGB — Apple ColorSync aliases nclx transfer 1 to sRGB
    // while honouring genuinely different curves — so encode the sRGB curve.
    // A literal 709-curve profile renders brighter in lcms-class viewers and
    // darker on Apple than the source image.
    //
    // DELIBERATE DIVERGENCE — do not "fix" this to the mathematically
    // literal BT.709 OETF. The synthesized profile intentionally describes
    // how still-image consumers render these transfers, not the coded curve;
    // making it literal reintroduces the brightness mismatches above. The
    // qcms rendering-contract tests
    // (bt709_family_profiles_are_srgb_identity_in_qcms and friends) encode
    // this decision and fail on any change to the aliasing.
    let transfer_characteristics = match nclx.transfer_characteristics {
        1 | 6 | 14 | 15 => 13,
        other => other,
    };

    let cicp = CicpProfile {
        color_primaries: CicpColorPrimaries::try_from(u8::try_from(nclx.colour_primaries).ok()?)
            .ok()?,
        transfer_characteristics: TransferCharacteristics::try_from(
            u8::try_from(transfer_characteristics).ok()?,
        )
        .ok()?,
        // The profile describes the decoded full-range RGB output, so the ICC
        // cicp tag must carry identity matrix coefficients and the full-range
        // flag (ICC.1:2022 cicpTag); the stream's own matrix and range only
        // govern the YCbCr-to-RGB conversion, which happens separately.
        matrix_coefficients: MatrixCoefficients::Identity,
        full_range: true,
    };

    let mut profile = ColorProfile::new_from_cicp(cicp);
    if !profile.is_matrix_shaper() {
        return None;
    }

    // ICC v4 requires the canonical D50 PCS illuminant plus desc/wtpt/cprt
    // tags; moxcms leaves them unset and ColorSync's validator flags such
    // profiles. moxcms also writes text tags unpadded, so both strings below
    // keep an even UTF-16 length (CICP code points are at most two digits) to
    // preserve the 4-byte tag alignment ICC mandates.
    let d50 = Xyzd::new(ICC_D50_X, 1.0, ICC_D50_Z);
    profile.white_point = d50;
    profile.media_white_point = Some(d50);
    profile.description = Some(ProfileText::Localizable(vec![LocalizableString::new(
        "en".to_string(),
        "US".to_string(),
        format!(
            "CICP {:02}/{:02} RGB",
            nclx.colour_primaries, transfer_characteristics
        ),
    )]));
    profile.copyright = Some(ProfileText::Localizable(vec![LocalizableString::new(
        "en".to_string(),
        "US".to_string(),
        "Public Domain.".to_string(),
    )]));

    let mut encoded = profile.encode().ok()?;
    // Synthesized profiles are a pure function of nclx metadata. moxcms
    // stamps the current wall-clock time into bytes 24..36 of every encoded
    // ICC header, ignoring ColorProfile::creation_date_time. Normalize that
    // dateTimeNumber so separate direct and hook decodes are byte-identical.
    encoded
        .get_mut(24..36)?
        .copy_from_slice(&[0x07, 0xB2, 0, 1, 0, 1, 0, 0, 0, 0, 0, 0]);
    Some(encoded)
}

fn ycbcr_range_from_primary_colr(colr: &isobmff::PrimaryItemColorProperties) -> YCbCrRange {
    ycbcr_range_override_from_primary_colr(colr).unwrap_or(YCbCrRange::Full)
}

fn ycbcr_range_override_from_primary_colr(
    colr: &isobmff::PrimaryItemColorProperties,
) -> Option<YCbCrRange> {
    colr.nclx
        .as_ref()
        .filter(|nclx| !nclx.is_undefined())
        .map(|nclx| {
            if nclx.full_range_flag {
                YCbCrRange::Full
            } else {
                YCbCrRange::Limited
            }
        })
}

fn ycbcr_matrix_from_primary_colr(
    colr: &isobmff::PrimaryItemColorProperties,
) -> YCbCrMatrixCoefficients {
    ycbcr_matrix_override_from_primary_colr(colr).unwrap_or_default()
}

fn ycbcr_matrix_override_from_primary_colr(
    colr: &isobmff::PrimaryItemColorProperties,
) -> Option<YCbCrMatrixCoefficients> {
    colr.nclx
        .as_ref()
        .filter(|nclx| !nclx.is_undefined())
        .map(|nclx| YCbCrMatrixCoefficients {
            matrix_coefficients: nclx.matrix_coefficients,
            colour_primaries: nclx.colour_primaries,
        })
}

#[derive(Clone, Copy)]
enum YCbCrToRgbTransform {
    Identity,
    Matrix(YCbCrToRgbCoefficients),
}

#[derive(Clone, Copy)]
struct YCbCrToRgbCoefficients {
    r_cr_fp8: i32,
    g_cb_fp8: i32,
    g_cr_fp8: i32,
    b_cb_fp8: i32,
    r_cr_f32: f32,
    g_cb_f32: f32,
    g_cr_f32: f32,
    b_cb_f32: f32,
}

#[derive(Clone, Copy)]
struct ColourPrimaries {
    red_x: f32,
    red_y: f32,
    green_x: f32,
    green_y: f32,
    blue_x: f32,
    blue_y: f32,
    white_x: f32,
    white_y: f32,
}

const DEFAULT_YCBCR_TO_RGB_COEFFICIENTS: YCbCrToRgbCoefficients = YCbCrToRgbCoefficients {
    r_cr_fp8: 359,
    g_cb_fp8: -88,
    g_cr_fp8: -183,
    b_cb_fp8: 454,
    r_cr_f32: 1.402_f32,
    g_cb_f32: -0.344_136_f32,
    g_cr_f32: -0.714_136_f32,
    b_cb_f32: 1.772_f32,
};

fn ycbcr_transform_from_matrix(
    matrix: YCbCrMatrixCoefficients,
) -> Result<YCbCrToRgbTransform, u16> {
    if matrix.matrix_coefficients == 0 {
        return Ok(YCbCrToRgbTransform::Identity);
    }

    // libheif rejects 11 and 14, and converts 8 (YCgCo) and 16 (ICtCp) through
    // dedicated paths this decoder does not implement.
    if matches!(matrix.matrix_coefficients, 8 | 11 | 14 | 16) {
        return Err(matrix.matrix_coefficients);
    }

    Ok(YCbCrToRgbTransform::Matrix(ycbcr_coefficients_from_matrix(
        matrix.matrix_coefficients,
        matrix.colour_primaries,
    )))
}

fn ycbcr_coefficients_from_matrix(
    matrix_coefficients: u16,
    colour_primaries: u16,
) -> YCbCrToRgbCoefficients {
    let Some((kr, kb)) = kr_kb_from_matrix(matrix_coefficients, colour_primaries) else {
        return DEFAULT_YCBCR_TO_RGB_COEFFICIENTS;
    };

    if kr == 0.0_f32 && kb == 0.0_f32 {
        return DEFAULT_YCBCR_TO_RGB_COEFFICIENTS;
    }

    let denom = kb + kr - 1.0;
    if denom == 0.0_f32 {
        return DEFAULT_YCBCR_TO_RGB_COEFFICIENTS;
    }

    ycbcr_coefficients_from_kr_kb(kr, kb)
}

fn ycbcr_coefficients_from_kr_kb(kr: f32, kb: f32) -> YCbCrToRgbCoefficients {
    // f32 twins first, with f32 arithmetic mirroring libheif's
    // get_YCbCr_to_RGB_coefficients (nclx.cc) bit-for-bit.
    let r_cr_f32 = 2.0_f32 * (1.0_f32 - kr);
    let g_cb_f32 = 2.0_f32 * kb * (1.0_f32 - kb) / (kb + kr - 1.0_f32);
    let g_cr_f32 = 2.0_f32 * kr * (1.0_f32 - kr) / (kb + kr - 1.0_f32);
    let b_cb_f32 = 2.0_f32 * (1.0_f32 - kb);

    YCbCrToRgbCoefficients {
        r_cr_fp8: (256.0_f64 * f64::from(r_cr_f32)).round() as i32,
        g_cb_fp8: (256.0_f64 * f64::from(g_cb_f32)).round() as i32,
        g_cr_fp8: (256.0_f64 * f64::from(g_cr_f32)).round() as i32,
        b_cb_fp8: (256.0_f64 * f64::from(b_cb_f32)).round() as i32,
        r_cr_f32,
        g_cb_f32,
        g_cr_f32,
        b_cb_f32,
    }
}

fn kr_kb_from_matrix(matrix_coefficients: u16, colour_primaries: u16) -> Option<(f32, f32)> {
    match matrix_coefficients {
        1 => Some((0.2126_f32, 0.0722_f32)),
        4 => Some((0.30_f32, 0.11_f32)),
        5 | 6 => Some((0.299_f32, 0.114_f32)),
        7 => Some((0.212_f32, 0.087_f32)),
        9 | 10 => Some((0.2627_f32, 0.0593_f32)),
        12 | 13 => chromaticity_derived_kr_kb(colour_primaries),
        _ => None,
    }
}

fn chromaticity_derived_kr_kb(colour_primaries: u16) -> Option<(f32, f32)> {
    let p = colour_primaries_from_index(colour_primaries)?;
    let zr = 1.0_f32 - (p.red_x + p.red_y);
    let zg = 1.0_f32 - (p.green_x + p.green_y);
    let zb = 1.0_f32 - (p.blue_x + p.blue_y);
    let zw = 1.0_f32 - (p.white_x + p.white_y);

    let denom = p.white_y
        * (p.red_x * (p.green_y * zb - p.blue_y * zg)
            + p.green_x * (p.blue_y * zr - p.red_y * zb)
            + p.blue_x * (p.red_y * zg - p.green_y * zr));
    if denom == 0.0_f32 {
        return None;
    }

    let kr = (p.red_y
        * (p.white_x * (p.green_y * zb - p.blue_y * zg)
            + p.white_y * (p.blue_x * zg - p.green_x * zb)
            + zw * (p.green_x * p.blue_y - p.blue_x * p.green_y)))
        / denom;
    let kb = (p.blue_y
        * (p.white_x * (p.red_y * zg - p.green_y * zr)
            + p.white_y * (p.green_x * zr - p.red_x * zg)
            + zw * (p.red_x * p.green_y - p.green_x * p.red_y)))
        / denom;
    Some((kr, kb))
}

fn colour_primaries_from_index(primaries_idx: u16) -> Option<ColourPrimaries> {
    match primaries_idx {
        1 => Some(ColourPrimaries {
            green_x: 0.300,
            green_y: 0.600,
            blue_x: 0.150,
            blue_y: 0.060,
            red_x: 0.640,
            red_y: 0.330,
            white_x: 0.3127,
            white_y: 0.3290,
        }),
        4 => Some(ColourPrimaries {
            green_x: 0.21,
            green_y: 0.71,
            blue_x: 0.14,
            blue_y: 0.08,
            red_x: 0.67,
            red_y: 0.33,
            white_x: 0.310,
            white_y: 0.316,
        }),
        5 => Some(ColourPrimaries {
            green_x: 0.29,
            green_y: 0.60,
            blue_x: 0.15,
            blue_y: 0.06,
            red_x: 0.64,
            red_y: 0.33,
            white_x: 0.3127,
            white_y: 0.3290,
        }),
        6 | 7 => Some(ColourPrimaries {
            green_x: 0.310,
            green_y: 0.595,
            blue_x: 0.155,
            blue_y: 0.070,
            red_x: 0.630,
            red_y: 0.340,
            white_x: 0.3127,
            white_y: 0.3290,
        }),
        8 => Some(ColourPrimaries {
            green_x: 0.243,
            green_y: 0.692,
            blue_x: 0.145,
            blue_y: 0.049,
            red_x: 0.681,
            red_y: 0.319,
            white_x: 0.310,
            white_y: 0.316,
        }),
        9 => Some(ColourPrimaries {
            green_x: 0.170,
            green_y: 0.797,
            blue_x: 0.131,
            blue_y: 0.046,
            red_x: 0.708,
            red_y: 0.292,
            white_x: 0.3127,
            white_y: 0.3290,
        }),
        10 => Some(ColourPrimaries {
            green_x: 0.0,
            green_y: 1.0,
            blue_x: 0.0,
            blue_y: 0.0,
            red_x: 1.0,
            red_y: 0.0,
            white_x: 0.333333,
            white_y: 0.333333,
        }),
        11 => Some(ColourPrimaries {
            green_x: 0.265,
            green_y: 0.690,
            blue_x: 0.150,
            blue_y: 0.060,
            red_x: 0.680,
            red_y: 0.320,
            white_x: 0.314,
            white_y: 0.351,
        }),
        12 => Some(ColourPrimaries {
            green_x: 0.265,
            green_y: 0.690,
            blue_x: 0.150,
            blue_y: 0.060,
            red_x: 0.680,
            red_y: 0.320,
            white_x: 0.3127,
            white_y: 0.3290,
        }),
        22 => Some(ColourPrimaries {
            green_x: 0.295,
            green_y: 0.605,
            blue_x: 0.155,
            blue_y: 0.077,
            red_x: 0.630,
            red_y: 0.340,
            white_x: 0.3127,
            white_y: 0.3290,
        }),
        _ => None,
    }
}

fn decoded_avif_to_rgba_image(
    mut decoded: DecodedAvifImage,
    colr: HeicColrOverride,
    transforms: &[isobmff::PrimaryItemTransformProperty],
    icc_profile: Option<Vec<u8>>,
) -> Result<DecodedRgbaImage, DecodeError> {
    if avif_needs_libheif_yuv_transforms(&decoded, transforms) {
        let (decoded, alpha) = avif_into_heic_planes(decoded)?;
        return decoded_heic_to_rgba_image(decoded, colr, transforms, alpha.as_ref(), icc_profile);
    }
    colr.apply_to_avif(&mut decoded);
    let decoded = &decoded;
    if decoded.bit_depth <= 8 {
        let pixels = convert_avif_to_rgba8(decoded)?;
        let (width, height, transformed) =
            apply_primary_item_transforms_rgba(decoded.width, decoded.height, pixels, transforms)?;
        return Ok(DecodedRgbaImage {
            width,
            height,
            source_bit_depth: decoded.bit_depth,
            pixels: DecodedRgbaPixels::U8(transformed),
            icc_profile,
        });
    }

    let pixels = convert_avif_to_rgba16(decoded)?;
    let (width, height, transformed) =
        apply_primary_item_transforms_rgba(decoded.width, decoded.height, pixels, transforms)?;
    Ok(DecodedRgbaImage {
        width,
        height,
        source_bit_depth: decoded.bit_depth,
        pixels: DecodedRgbaPixels::U16(transformed),
        icc_profile,
    })
}

fn heic_layout_from_avif(layout: AvifPixelLayout) -> HeicPixelLayout {
    match layout {
        AvifPixelLayout::Yuv400 => HeicPixelLayout::Yuv400,
        AvifPixelLayout::Yuv420 => HeicPixelLayout::Yuv420,
        AvifPixelLayout::Yuv422 => HeicPixelLayout::Yuv422,
        AvifPixelLayout::Yuv444 => HeicPixelLayout::Yuv444,
    }
}

fn avif_needs_libheif_yuv_transforms(
    decoded: &DecodedAvifImage,
    transforms: &[isobmff::PrimaryItemTransformProperty],
) -> bool {
    yuv_transforms::libheif_yuv_transform_count(
        heic_layout_from_avif(decoded.layout),
        decoded.width,
        decoded.height,
        transforms,
    ) > 0
}

fn avif_into_heic_planes(
    decoded: DecodedAvifImage,
) -> Result<(DecodedHeicImage, Option<HeicAuxiliaryAlphaPlane>), DecodeError> {
    let DecodedAvifImage {
        width,
        height,
        bit_depth,
        layout,
        ycbcr_range,
        ycbcr_matrix,
        y_plane,
        u_plane,
        v_plane,
        alpha_plane,
    } = decoded;
    let plane = |plane: AvifPlane, label| {
        Ok::<_, DecodeError>(HeicPlane {
            width: plane.width,
            height: plane.height,
            samples: avif_samples_into_u16(plane.samples, bit_depth, label)?,
        })
    };
    let alpha = alpha_plane
        .map(|alpha| {
            Ok::<_, DecodeError>(HeicAuxiliaryAlphaPlane {
                width: alpha.width,
                height: alpha.height,
                bit_depth: alpha.bit_depth,
                samples: avif_samples_into_u16(alpha.samples, alpha.bit_depth, "A")?,
            })
        })
        .transpose()?;
    let decoded = DecodedHeicImage {
        width,
        height,
        bit_depth_luma: bit_depth,
        bit_depth_chroma: bit_depth,
        layout: heic_layout_from_avif(layout),
        ycbcr_range,
        ycbcr_matrix,
        y_plane: plane(y_plane, "Y")?,
        u_plane: u_plane.map(|u_plane| plane(u_plane, "U")).transpose()?,
        v_plane: v_plane.map(|v_plane| plane(v_plane, "V")).transpose()?,
    };
    Ok((decoded, alpha))
}

fn avif_samples_into_u16(
    samples: AvifPlaneSamples,
    bit_depth: u8,
    plane: &'static str,
) -> Result<Vec<u16>, DecodeError> {
    match samples {
        AvifPlaneSamples::U8(samples) if bit_depth <= 8 => {
            let mut widened = try_rgba_buffer(samples.len(), "AVIF plane widening")?;
            widened.extend(samples.into_iter().map(u16::from));
            Ok(widened)
        }
        AvifPlaneSamples::U16(samples) if bit_depth > 8 => Ok(samples),
        AvifPlaneSamples::U8(_) => Err(DecodeAvifError::PlaneSampleTypeMismatch {
            plane,
            expected: "u16",
            actual: "u8",
        }
        .into()),
        AvifPlaneSamples::U16(_) => Err(DecodeAvifError::PlaneSampleTypeMismatch {
            plane,
            expected: "u8",
            actual: "u16",
        }
        .into()),
    }
}

fn decoded_heic_to_rgba_image(
    decoded: DecodedHeicImage,
    colr: HeicColrOverride,
    transforms: &[isobmff::PrimaryItemTransformProperty],
    auxiliary_alpha: Option<&HeicAuxiliaryAlphaPlane>,
    icc_profile: Option<Vec<u8>>,
) -> Result<DecodedRgbaImage, DecodeError> {
    let (mut source, mut remaining_transforms, auxiliary_alpha) =
        prepare_heic_color_source(decoded, colr, transforms, auxiliary_alpha)?;
    let auxiliary_alpha = auxiliary_alpha.as_deref();
    if auxiliary_alpha.is_none() {
        (source, remaining_transforms) =
            source.crop_by_leading_chroma_aligned_clean_apertures(remaining_transforms)?;
    }

    let (width, height) = source.dimensions();
    let source_bit_depth = source.bit_depth()?;
    if source_bit_depth <= 8 {
        let mut pixels = source.convert(4, convert_heic_to_rgba8)?;
        if let Some(alpha) = auxiliary_alpha {
            apply_auxiliary_alpha_to_rgba8(&mut pixels, width, height, alpha)?;
        }
        let (width, height, transformed) =
            apply_primary_item_transforms_rgba(width, height, pixels, remaining_transforms)?;
        return Ok(DecodedRgbaImage {
            width,
            height,
            source_bit_depth,
            pixels: DecodedRgbaPixels::U8(transformed),
            icc_profile,
        });
    }

    let mut pixels = source.convert(4, convert_heic_to_rgba16)?;
    if let Some(alpha) = auxiliary_alpha {
        apply_auxiliary_alpha_to_rgba16(&mut pixels, width, height, alpha)?;
    }
    let (width, height, transformed) =
        apply_primary_item_transforms_rgba(width, height, pixels, remaining_transforms)?;
    Ok(DecodedRgbaImage {
        width,
        height,
        source_bit_depth,
        pixels: DecodedRgbaPixels::U16(transformed),
        icc_profile,
    })
}

fn decoded_heic_to_rgb8_image(
    decoded: DecodedHeicImage,
    colr: HeicColrOverride,
    transforms: &[isobmff::PrimaryItemTransformProperty],
    icc_profile: Option<Vec<u8>>,
) -> Result<DecodedRgbImage, DecodeError> {
    let (source, transforms, _) = prepare_heic_color_source(decoded, colr, transforms, None)?;
    let (source, remaining_transforms) =
        source.crop_by_leading_chroma_aligned_clean_apertures(transforms)?;
    let (width, height) = source.dimensions();
    let source_bit_depth = source.bit_depth()?;
    let pixels = source.convert(3, convert_heic_to_rgb8)?;
    let (width, height, pixels) =
        apply_primary_item_transforms_rgb8(width, height, pixels, remaining_transforms)?;
    Ok(DecodedRgbImage {
        width,
        height,
        source_bit_depth,
        pixels,
        icc_profile,
    })
}

fn apply_primary_item_transforms_rgb8(
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    transforms: &[isobmff::PrimaryItemTransformProperty],
) -> Result<(u32, u32, Vec<u8>), DecodeError> {
    let expected = checked_interleaved_sample_count(width, height, 3)?;
    if pixels.len() != expected {
        return Err(DecodeError::Unsupported(format!(
            "RGB8 transform input has {} samples, expected {expected}",
            pixels.len()
        )));
    }

    let plan = RgbaTransformPlan::from_primary_transforms(width, height, transforms)?;
    if plan.is_identity() {
        return Ok((width, height, pixels));
    }

    let source_width = usize::try_from(width).map_err(|_| {
        DecodeError::Unsupported(format!("RGB8 source width cannot be represented ({width})"))
    })?;
    let destination_width = usize::try_from(plan.destination_width).map_err(|_| {
        DecodeError::Unsupported(format!(
            "RGB8 destination width cannot be represented ({})",
            plan.destination_width
        ))
    })?;
    let destination_height = usize::try_from(plan.destination_height).map_err(|_| {
        DecodeError::Unsupported(format!(
            "RGB8 destination height cannot be represented ({})",
            plan.destination_height
        ))
    })?;
    let mut transformed =
        vec![
            0_u8;
            checked_interleaved_sample_count(plan.destination_width, plan.destination_height, 3,)?
        ];
    for destination_y in 0..destination_height {
        for destination_x in 0..destination_width {
            let (source_x, source_y) = plan.map_destination_pixel(destination_x, destination_y)?;
            let source_sample = (source_y * source_width + source_x) * 3;
            let destination_sample = (destination_y * destination_width + destination_x) * 3;
            transformed[destination_sample..destination_sample + 3]
                .copy_from_slice(&pixels[source_sample..source_sample + 3]);
        }
    }

    Ok((plan.destination_width, plan.destination_height, transformed))
}

fn decoded_uncompressed_to_rgba_image(
    decoded: DecodedUncompressedImage,
    transforms: &[isobmff::PrimaryItemTransformProperty],
) -> Result<DecodedRgbaImage, DecodeError> {
    let DecodedUncompressedImage {
        width,
        height,
        bit_depth,
        rgba,
        icc_profile,
    } = decoded;

    if bit_depth == 0 || bit_depth > 16 {
        return Err(DecodeUncompressedError::InvalidInput {
            detail: format!(
                "uncompressed output bit depth {} is outside supported range 1..=16",
                bit_depth
            ),
        }
        .into());
    }

    let expected_sample_count = checked_rgba_sample_count(width, height)?;
    if rgba.len() != expected_sample_count {
        return Err(DecodeError::TransformGuard(
            TransformGuardError::RgbaSampleCountMismatch {
                stage: "uncompressed RGBA input",
                actual: rgba.len(),
                expected: expected_sample_count,
                width,
                height,
            },
        ));
    }

    if bit_depth <= 8 {
        let mut rgba8 = try_rgba_buffer(rgba.len(), "uncompressed RGBA8 conversion")?;
        for sample in rgba {
            rgba8.push(scale_sample_to_u8(sample, bit_depth));
        }
        let (width, height, transformed) =
            apply_primary_item_transforms_rgba(width, height, rgba8, transforms)?;
        return Ok(DecodedRgbaImage {
            width,
            height,
            source_bit_depth: bit_depth,
            pixels: DecodedRgbaPixels::U8(transformed),
            icc_profile,
        });
    }

    if bit_depth == 16 {
        let (width, height, transformed) =
            apply_primary_item_transforms_rgba(width, height, rgba, transforms)?;
        return Ok(DecodedRgbaImage {
            width,
            height,
            source_bit_depth: bit_depth,
            pixels: DecodedRgbaPixels::U16(transformed),
            icc_profile,
        });
    }

    let mut rgba16 = try_rgba_buffer(rgba.len(), "uncompressed RGBA16 conversion")?;
    for sample in rgba {
        rgba16.push(scale_sample_to_u16(sample, bit_depth));
    }
    let (width, height, transformed) =
        apply_primary_item_transforms_rgba(width, height, rgba16, transforms)?;
    Ok(DecodedRgbaImage {
        width,
        height,
        source_bit_depth: bit_depth,
        pixels: DecodedRgbaPixels::U16(transformed),
        icc_profile,
    })
}

fn write_decoded_rgba_image_to_png(
    decoded: &DecodedRgbaImage,
    output_path: &Path,
) -> Result<(), DecodeError> {
    match &decoded.pixels {
        DecodedRgbaPixels::U8(pixels) => write_rgba8_png(
            decoded.width,
            decoded.height,
            pixels,
            decoded.icc_profile.as_deref(),
            output_path,
        ),
        DecodedRgbaPixels::U16(pixels) => {
            // The in-memory RGBA16 API uses full-range bit replication, but
            // heif-dec's PNG writer expands samples by a plain left shift (its
            // replication term is a no-op). Mask the replicated low bits back
            // off the color channels so PNG output stays byte-identical to
            // the parity oracle; alpha keeps full range (heif-dec emits no
            // alpha channel for opaque images, and downstream 16-to-8
            // conversion expects opaque == 65535).
            let shift = 16_u32.saturating_sub(u32::from(decoded.source_bit_depth));
            if shift > 0 {
                let mask = u16::MAX << shift;
                let masked: Vec<u16> = pixels
                    .iter()
                    .enumerate()
                    .map(|(i, &v)| if i % 4 == 3 { v } else { v & mask })
                    .collect();
                write_rgba16_png(
                    decoded.width,
                    decoded.height,
                    &masked,
                    decoded.icc_profile.as_deref(),
                    output_path,
                )
            } else {
                write_rgba16_png(
                    decoded.width,
                    decoded.height,
                    pixels,
                    decoded.icc_profile.as_deref(),
                    output_path,
                )
            }
        }
    }
}

fn apply_auxiliary_alpha_to_rgba8(
    rgba: &mut [u8],
    width: u32,
    height: u32,
    alpha: &HeicAuxiliaryAlphaPlane,
) -> Result<(), DecodeHeicError> {
    let pixel_count = validate_auxiliary_alpha_plane(alpha, width, height)?;
    let expected_rgba_samples =
        pixel_count
            .checked_mul(4)
            .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
                detail: format!(
                    "RGBA8 alpha composition sample-count overflow for {width}x{height}"
                ),
            })?;
    if rgba.len() != expected_rgba_samples {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "RGBA8 alpha composition input has {} samples, expected {expected_rgba_samples}",
                rgba.len()
            ),
        });
    }

    for (pixel, alpha_sample) in rgba.chunks_exact_mut(4).zip(alpha.samples.iter()) {
        pixel[3] = scale_sample_to_u8(*alpha_sample, alpha.bit_depth);
    }

    Ok(())
}

fn apply_auxiliary_alpha_to_rgba16(
    rgba: &mut [u16],
    width: u32,
    height: u32,
    alpha: &HeicAuxiliaryAlphaPlane,
) -> Result<(), DecodeHeicError> {
    let pixel_count = validate_auxiliary_alpha_plane(alpha, width, height)?;
    let expected_rgba_samples =
        pixel_count
            .checked_mul(4)
            .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
                detail: format!(
                    "RGBA16 alpha composition sample-count overflow for {width}x{height}"
                ),
            })?;
    if rgba.len() != expected_rgba_samples {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "RGBA16 alpha composition input has {} samples, expected {expected_rgba_samples}",
                rgba.len()
            ),
        });
    }

    for (pixel, alpha_sample) in rgba.chunks_exact_mut(4).zip(alpha.samples.iter()) {
        pixel[3] = scale_sample_to_u16(*alpha_sample, alpha.bit_depth);
    }

    Ok(())
}

fn validate_auxiliary_alpha_plane(
    alpha: &HeicAuxiliaryAlphaPlane,
    width: u32,
    height: u32,
) -> Result<usize, DecodeHeicError> {
    if alpha.width != width || alpha.height != height {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "auxiliary alpha plane dimensions {}x{} do not match primary image {}x{}",
                alpha.width, alpha.height, width, height
            ),
        });
    }

    if alpha.bit_depth == 0 || alpha.bit_depth > 16 {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "auxiliary alpha bit depth {} is outside supported range 1..=16",
                alpha.bit_depth
            ),
        });
    }

    let pixel_count = heic_sample_count(width, height, "alpha")?;
    if alpha.samples.len() != pixel_count {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "auxiliary alpha plane has {} samples, expected {pixel_count}",
                alpha.samples.len()
            ),
        });
    }

    Ok(pixel_count)
}

fn apply_primary_item_transforms_rgba<T: Copy + Default>(
    width: u32,
    height: u32,
    pixels: Vec<T>,
    transforms: &[isobmff::PrimaryItemTransformProperty],
) -> Result<(u32, u32, Vec<T>), DecodeError> {
    let expected = checked_rgba_sample_count(width, height)?;
    if pixels.len() != expected {
        return Err(DecodeError::TransformGuard(
            TransformGuardError::RgbaSampleCountMismatch {
                stage: "transform input",
                actual: pixels.len(),
                expected,
                width,
                height,
            },
        ));
    }

    let mut current_width = width;
    let mut current_height = height;
    let mut current_pixels = pixels;

    for transform in transforms {
        match transform {
            isobmff::PrimaryItemTransformProperty::CleanAperture(clean_aperture) => {
                let (next_width, next_height, next_pixels) = crop_rgba_by_clean_aperture(
                    current_width,
                    current_height,
                    current_pixels,
                    *clean_aperture,
                )?;
                current_width = next_width;
                current_height = next_height;
                current_pixels = next_pixels;
            }
            isobmff::PrimaryItemTransformProperty::Rotation(rotation) => {
                if is_identity_rotation(rotation.rotation_ccw_degrees) {
                    continue;
                }
                let (next_width, next_height, next_pixels) = rotate_rgba_ccw(
                    current_width,
                    current_height,
                    &current_pixels,
                    rotation.rotation_ccw_degrees,
                )?;
                current_width = next_width;
                current_height = next_height;
                current_pixels = next_pixels;
            }
            isobmff::PrimaryItemTransformProperty::Mirror(mirror) => {
                current_pixels = mirror_rgba(
                    current_width,
                    current_height,
                    &current_pixels,
                    mirror.direction,
                )?;
            }
        }
    }

    Ok((current_width, current_height, current_pixels))
}

fn checked_rgba_sample_count(width: u32, height: u32) -> Result<usize, DecodeError> {
    checked_interleaved_sample_count(width, height, 4)
}

fn checked_interleaved_sample_count(
    width: u32,
    height: u32,
    channels: u64,
) -> Result<usize, DecodeError> {
    let pixel_count = u64::from(width).checked_mul(u64::from(height)).ok_or({
        DecodeError::TransformGuard(TransformGuardError::PixelCountOverflow { width, height })
    })?;
    let sample_count = pixel_count.checked_mul(channels).ok_or({
        DecodeError::TransformGuard(TransformGuardError::SampleCountOverflow { width, height })
    })?;
    usize::try_from(sample_count).map_err(|_| {
        DecodeError::TransformGuard(TransformGuardError::SampleCountExceedsAddressSpace {
            width,
            height,
        })
    })
}

fn try_rgba_buffer<T>(samples: usize, stage: &'static str) -> Result<Vec<T>, DecodeError> {
    let mut buffer = Vec::new();
    buffer.try_reserve_exact(samples).map_err(|_| {
        DecodeError::TransformGuard(TransformGuardError::AllocationFailed { stage, samples })
    })?;
    Ok(buffer)
}

fn rotate_rgba_ccw<T: Copy + Default>(
    width: u32,
    height: u32,
    pixels: &[T],
    rotation_ccw_degrees: u16,
) -> Result<(u32, u32, Vec<T>), DecodeError> {
    let normalized = rotation_ccw_degrees % 360;
    if normalized == 0 {
        let mut unrotated = try_rgba_buffer(pixels.len(), "rotation")?;
        unrotated.extend_from_slice(pixels);
        return Ok((width, height, unrotated));
    }

    let (dst_width, dst_height) = match normalized {
        90 | 270 => (height, width),
        180 => (width, height),
        _ => {
            return Err(DecodeError::TransformGuard(
                TransformGuardError::UnsupportedRotation {
                    rotation_ccw_degrees,
                },
            ));
        }
    };

    let src_width = usize::try_from(width).map_err(|_| {
        DecodeError::TransformGuard(TransformGuardError::DimensionTooLargeForPlatform {
            stage: "rotation",
            dimension: "source width",
            value: u64::from(width),
        })
    })?;
    let src_height = usize::try_from(height).map_err(|_| {
        DecodeError::TransformGuard(TransformGuardError::DimensionTooLargeForPlatform {
            stage: "rotation",
            dimension: "source height",
            value: u64::from(height),
        })
    })?;
    let dst_width_usize = usize::try_from(dst_width).map_err(|_| {
        DecodeError::TransformGuard(TransformGuardError::DimensionTooLargeForPlatform {
            stage: "rotation",
            dimension: "destination width",
            value: u64::from(dst_width),
        })
    })?;
    let output_len = checked_rgba_sample_count(dst_width, dst_height)?;
    let mut out = try_rgba_buffer(output_len, "rotation")?;
    out.resize(output_len, T::default());

    for y in 0..src_height {
        for x in 0..src_width {
            let (dst_x, dst_y) = match normalized {
                90 => (y, src_width - 1 - x),
                180 => (src_width - 1 - x, src_height - 1 - y),
                270 => (src_height - 1 - y, x),
                _ => unreachable!(),
            };

            let src_index = y
                .checked_mul(src_width)
                .and_then(|row| row.checked_add(x))
                .and_then(|pixel| pixel.checked_mul(4))
                .ok_or({
                    DecodeError::TransformGuard(TransformGuardError::PixelIndexOverflow {
                        stage: "rotation source",
                        x,
                        y,
                        width,
                        height,
                    })
                })?;
            let dst_index = dst_y
                .checked_mul(dst_width_usize)
                .and_then(|row| row.checked_add(dst_x))
                .and_then(|pixel| pixel.checked_mul(4))
                .ok_or({
                    DecodeError::TransformGuard(TransformGuardError::PixelIndexOverflow {
                        stage: "rotation destination",
                        x: dst_x,
                        y: dst_y,
                        width: dst_width,
                        height: dst_height,
                    })
                })?;

            out[dst_index..dst_index + 4].copy_from_slice(&pixels[src_index..src_index + 4]);
        }
    }

    Ok((dst_width, dst_height, out))
}

fn mirror_rgba<T: Copy + Default>(
    width: u32,
    height: u32,
    pixels: &[T],
    direction: isobmff::ImageMirrorDirection,
) -> Result<Vec<T>, DecodeError> {
    let src_width = usize::try_from(width).map_err(|_| {
        DecodeError::TransformGuard(TransformGuardError::DimensionTooLargeForPlatform {
            stage: "mirror",
            dimension: "source width",
            value: u64::from(width),
        })
    })?;
    let src_height = usize::try_from(height).map_err(|_| {
        DecodeError::TransformGuard(TransformGuardError::DimensionTooLargeForPlatform {
            stage: "mirror",
            dimension: "source height",
            value: u64::from(height),
        })
    })?;
    let output_len = checked_rgba_sample_count(width, height)?;
    let mut out = try_rgba_buffer(output_len, "mirror")?;
    out.resize(output_len, T::default());

    for y in 0..src_height {
        for x in 0..src_width {
            let (dst_x, dst_y) = match direction {
                isobmff::ImageMirrorDirection::Horizontal => (src_width - 1 - x, y),
                isobmff::ImageMirrorDirection::Vertical => (x, src_height - 1 - y),
            };

            let src_index = y
                .checked_mul(src_width)
                .and_then(|row| row.checked_add(x))
                .and_then(|pixel| pixel.checked_mul(4))
                .ok_or({
                    DecodeError::TransformGuard(TransformGuardError::PixelIndexOverflow {
                        stage: "mirror source",
                        x,
                        y,
                        width,
                        height,
                    })
                })?;
            let dst_index = dst_y
                .checked_mul(src_width)
                .and_then(|row| row.checked_add(dst_x))
                .and_then(|pixel| pixel.checked_mul(4))
                .ok_or({
                    DecodeError::TransformGuard(TransformGuardError::PixelIndexOverflow {
                        stage: "mirror destination",
                        x: dst_x,
                        y: dst_y,
                        width,
                        height,
                    })
                })?;

            out[dst_index..dst_index + 4].copy_from_slice(&pixels[src_index..src_index + 4]);
        }
    }

    Ok(out)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct CleanApertureCropBounds {
    left: i128,
    right: i128,
    top: i128,
    bottom: i128,
    width: u32,
    height: u32,
}

fn clean_aperture_crop_bounds(
    width: u32,
    height: u32,
    clean_aperture: isobmff::ImageCleanApertureProperty,
) -> Result<CleanApertureCropBounds, DecodeError> {
    if width == 0 || height == 0 {
        return Err(DecodeError::TransformGuard(
            TransformGuardError::EmptyImageGeometry { width, height },
        ));
    }

    let mut left = clap_left_rounded(clean_aperture, width);
    let mut right = clap_right_rounded(clean_aperture, width);
    let mut top = clap_top_rounded(clean_aperture, height);
    let mut bottom = clap_bottom_rounded(clean_aperture, height);

    left = left.max(0);
    top = top.max(0);
    let max_x = i128::from(width) - 1;
    let max_y = i128::from(height) - 1;
    right = right.min(max_x);
    bottom = bottom.min(max_y);

    if left > right || top > bottom {
        return Err(DecodeError::TransformGuard(
            TransformGuardError::InvalidCleanApertureBounds {
                width,
                height,
                left,
                right,
                top,
                bottom,
            },
        ));
    }

    let crop_width_i128 = right - left + 1;
    let crop_height_i128 = bottom - top + 1;
    let crop_width = u32::try_from(crop_width_i128).map_err(|_| {
        DecodeError::TransformGuard(TransformGuardError::CleanApertureCropDimensionOutOfRange {
            dimension: "width",
            value: crop_width_i128,
        })
    })?;
    let crop_height = u32::try_from(crop_height_i128).map_err(|_| {
        DecodeError::TransformGuard(TransformGuardError::CleanApertureCropDimensionOutOfRange {
            dimension: "height",
            value: crop_height_i128,
        })
    })?;

    Ok(CleanApertureCropBounds {
        left,
        right,
        top,
        bottom,
        width: crop_width,
        height: crop_height,
    })
}

#[cfg(feature = "image-integration")]
fn transformed_rgba_dimensions(
    width: u32,
    height: u32,
    transforms: &[isobmff::PrimaryItemTransformProperty],
) -> Result<(u32, u32), DecodeError> {
    let mut current_width = width;
    let mut current_height = height;

    for transform in transforms {
        match *transform {
            isobmff::PrimaryItemTransformProperty::CleanAperture(clean_aperture) => {
                let crop =
                    clean_aperture_crop_bounds(current_width, current_height, clean_aperture)?;
                current_width = crop.width;
                current_height = crop.height;
            }
            isobmff::PrimaryItemTransformProperty::Rotation(rotation) => {
                match rotation.rotation_ccw_degrees % 360 {
                    0 | 180 => {}
                    90 | 270 => std::mem::swap(&mut current_width, &mut current_height),
                    _ => {
                        return Err(DecodeError::TransformGuard(
                            TransformGuardError::UnsupportedRotation {
                                rotation_ccw_degrees: rotation.rotation_ccw_degrees,
                            },
                        ));
                    }
                }
            }
            isobmff::PrimaryItemTransformProperty::Mirror(_) => {}
        }
    }

    Ok((current_width, current_height))
}

fn crop_rgba_by_clean_aperture<T: Copy>(
    width: u32,
    height: u32,
    pixels: Vec<T>,
    clean_aperture: isobmff::ImageCleanApertureProperty,
) -> Result<(u32, u32, Vec<T>), DecodeError> {
    let expected = checked_rgba_sample_count(width, height)?;
    if pixels.len() != expected {
        return Err(DecodeError::TransformGuard(
            TransformGuardError::RgbaSampleCountMismatch {
                stage: "clean-aperture input",
                actual: pixels.len(),
                expected,
                width,
                height,
            },
        ));
    }

    let crop = clean_aperture_crop_bounds(width, height, clean_aperture)?;

    if crop.left == 0 && crop.top == 0 && crop.width == width && crop.height == height {
        return Ok((width, height, pixels));
    }

    let src_width = usize::try_from(width).map_err(|_| {
        DecodeError::TransformGuard(TransformGuardError::DimensionTooLargeForPlatform {
            stage: "clean aperture",
            dimension: "source width",
            value: u64::from(width),
        })
    })?;
    let left_usize = usize::try_from(crop.left).map_err(|_| {
        DecodeError::TransformGuard(TransformGuardError::CleanApertureBoundOutOfRange {
            bound: "left",
            value: crop.left,
        })
    })?;
    let right_usize = usize::try_from(crop.right).map_err(|_| {
        DecodeError::TransformGuard(TransformGuardError::CleanApertureBoundOutOfRange {
            bound: "right",
            value: crop.right,
        })
    })?;
    let top_usize = usize::try_from(crop.top).map_err(|_| {
        DecodeError::TransformGuard(TransformGuardError::CleanApertureBoundOutOfRange {
            bound: "top",
            value: crop.top,
        })
    })?;
    let bottom_usize = usize::try_from(crop.bottom).map_err(|_| {
        DecodeError::TransformGuard(TransformGuardError::CleanApertureBoundOutOfRange {
            bound: "bottom",
            value: crop.bottom,
        })
    })?;

    let out_len = checked_rgba_sample_count(crop.width, crop.height)?;
    let mut out = try_rgba_buffer(out_len, "clean aperture")?;
    for y in top_usize..=bottom_usize {
        let row_pixel_start = y
            .checked_mul(src_width)
            .and_then(|row| row.checked_add(left_usize))
            .ok_or({
                DecodeError::TransformGuard(TransformGuardError::CleanApertureRowOffsetOverflow {
                    stage: "source row start",
                    y,
                    width,
                    height,
                })
            })?;
        let row_pixel_end = y
            .checked_mul(src_width)
            .and_then(|row| row.checked_add(right_usize))
            .and_then(|pixel| pixel.checked_add(1))
            .ok_or({
                DecodeError::TransformGuard(TransformGuardError::CleanApertureRowOffsetOverflow {
                    stage: "source row end",
                    y,
                    width,
                    height,
                })
            })?;
        let row_sample_start = row_pixel_start.checked_mul(4).ok_or({
            DecodeError::TransformGuard(TransformGuardError::CleanApertureRowOffsetOverflow {
                stage: "source row sample start",
                y,
                width,
                height,
            })
        })?;
        let row_sample_end = row_pixel_end.checked_mul(4).ok_or({
            DecodeError::TransformGuard(TransformGuardError::CleanApertureRowOffsetOverflow {
                stage: "source row sample end",
                y,
                width,
                height,
            })
        })?;

        out.extend_from_slice(&pixels[row_sample_start..row_sample_end]);
    }

    debug_assert_eq!(out.len(), out_len);
    Ok((crop.width, crop.height, out))
}

#[derive(Clone, Copy)]
struct RationalValue {
    numerator: i128,
    denominator: i128,
}

impl RationalValue {
    fn new(numerator: i128, denominator: i128) -> Self {
        Self {
            numerator,
            denominator,
        }
    }

    fn integer(value: i128) -> Self {
        Self::new(value, 1)
    }

    fn add(self, other: Self) -> Self {
        Self::new(
            self.numerator * other.denominator + other.numerator * self.denominator,
            self.denominator * other.denominator,
        )
    }

    fn sub(self, other: Self) -> Self {
        Self::new(
            self.numerator * other.denominator - other.numerator * self.denominator,
            self.denominator * other.denominator,
        )
    }

    fn sub_int(self, value: i128) -> Self {
        Self::new(self.numerator - value * self.denominator, self.denominator)
    }

    fn div_int(self, value: i128) -> Self {
        Self::new(self.numerator, self.denominator * value)
    }

    fn round_down(self) -> i128 {
        self.numerator / self.denominator
    }

    fn round(self) -> i128 {
        (self.numerator + self.denominator / 2) / self.denominator
    }
}

fn clap_left_rounded(
    clean_aperture: isobmff::ImageCleanApertureProperty,
    image_width: u32,
) -> i128 {
    let principal_x = RationalValue::new(
        i128::from(clean_aperture.horizontal_offset_num),
        i128::from(clean_aperture.horizontal_offset_den),
    )
    .add(RationalValue::new(i128::from(image_width) - 1, 2));
    principal_x
        .sub(
            RationalValue::new(
                i128::from(clean_aperture.clean_aperture_width_num),
                i128::from(clean_aperture.clean_aperture_width_den),
            )
            .sub_int(1)
            .div_int(2),
        )
        .round_down()
}

fn clap_right_rounded(
    clean_aperture: isobmff::ImageCleanApertureProperty,
    image_width: u32,
) -> i128 {
    RationalValue::new(
        i128::from(clean_aperture.clean_aperture_width_num),
        i128::from(clean_aperture.clean_aperture_width_den),
    )
    .sub_int(1)
    .add(RationalValue::integer(clap_left_rounded(
        clean_aperture,
        image_width,
    )))
    .round()
}

fn clap_top_rounded(
    clean_aperture: isobmff::ImageCleanApertureProperty,
    image_height: u32,
) -> i128 {
    let principal_y = RationalValue::new(
        i128::from(clean_aperture.vertical_offset_num),
        i128::from(clean_aperture.vertical_offset_den),
    )
    .add(RationalValue::new(i128::from(image_height) - 1, 2));
    principal_y
        .sub(
            RationalValue::new(
                i128::from(clean_aperture.clean_aperture_height_num),
                i128::from(clean_aperture.clean_aperture_height_den),
            )
            .sub_int(1)
            .div_int(2),
        )
        .round()
}

fn clap_bottom_rounded(
    clean_aperture: isobmff::ImageCleanApertureProperty,
    image_height: u32,
) -> i128 {
    RationalValue::new(
        i128::from(clean_aperture.clean_aperture_height_num),
        i128::from(clean_aperture.clean_aperture_height_den),
    )
    .sub_int(1)
    .add(RationalValue::integer(clap_top_rounded(
        clean_aperture,
        image_height,
    )))
    .round()
}

fn append_hvcc_header_nals(
    nal_arrays: &[isobmff::HevcNalArray],
    stream: &mut Vec<u8>,
) -> Result<(), DecodeHeicError> {
    for nal_array in nal_arrays {
        for nal_unit in &nal_array.nal_units {
            append_nal_with_u32_length_prefix(nal_unit, stream)?;
        }
    }

    Ok(())
}

fn append_normalized_hevc_payload_nals(
    payload: &[u8],
    nal_length_size: usize,
    stream: &mut Vec<u8>,
) -> Result<(), DecodeHeicError> {
    walk_length_prefixed_payload_nals(payload, nal_length_size, |_, nal_unit| {
        append_nal_with_u32_length_prefix(nal_unit, stream)?;
        Ok(false)
    })
}

fn walk_length_prefixed_payload_nals(
    payload: &[u8],
    nal_length_size: usize,
    mut visit: impl FnMut(usize, &[u8]) -> Result<bool, DecodeHeicError>,
) -> Result<(), DecodeHeicError> {
    let mut cursor = 0usize;
    while cursor < payload.len() {
        let length_field_start = cursor;
        let remaining = payload.len() - cursor;
        if remaining < nal_length_size {
            return Err(DecodeHeicError::TruncatedNalLengthField {
                offset: length_field_start,
                nal_length_size: nal_length_size as u8,
                available: remaining,
            });
        }

        let mut nal_size: usize = 0;
        for byte in &payload[cursor..cursor + nal_length_size] {
            nal_size = (nal_size << 8) | usize::from(*byte);
        }
        cursor += nal_length_size;

        let available = payload.len() - cursor;
        if available < nal_size {
            return Err(DecodeHeicError::TruncatedNalUnit {
                offset: cursor,
                declared: nal_size,
                available,
            });
        }

        let nal_end = cursor + nal_size;
        if visit(cursor, &payload[cursor..nal_end])? {
            return Ok(());
        }
        cursor = nal_end;
    }

    Ok(())
}

fn append_nal_with_u32_length_prefix(
    nal_unit: &[u8],
    stream: &mut Vec<u8>,
) -> Result<(), DecodeHeicError> {
    let nal_size = nal_unit.len();
    let nal_size_u32 =
        u32::try_from(nal_size).map_err(|_| DecodeHeicError::NalUnitTooLarge { nal_size })?;
    stream.extend_from_slice(&nal_size_u32.to_be_bytes());
    stream.extend_from_slice(nal_unit);
    Ok(())
}

fn write_rgba8_png(
    width: u32,
    height: u32,
    pixels: &[u8],
    icc_profile: Option<&[u8]>,
    output_path: &Path,
) -> Result<(), DecodeError> {
    let file = File::create(output_path)?;
    let writer = BufWriter::new(file);

    let encoder = rgba_png_encoder_with_optional_icc_profile(
        writer,
        width,
        height,
        png::BitDepth::Eight,
        icc_profile,
    )?;
    let mut png_writer = encoder.write_header()?;
    png_writer.write_image_data(pixels)?;

    Ok(())
}

fn write_rgba16_png(
    width: u32,
    height: u32,
    pixels: &[u16],
    icc_profile: Option<&[u8]>,
    output_path: &Path,
) -> Result<(), DecodeError> {
    let file = File::create(output_path)?;
    let writer = BufWriter::new(file);

    let encoder = rgba_png_encoder_with_optional_icc_profile(
        writer,
        width,
        height,
        png::BitDepth::Sixteen,
        icc_profile,
    )?;
    let mut png_writer = encoder.write_header()?;

    let byte_len = pixels
        .len()
        .checked_mul(2)
        .ok_or(DecodeError::OutputBufferOverflow {
            buffer_name: "RGBA16 PNG byte buffer",
            element_count: pixels.len(),
            element_size_bytes: 2,
        })?;
    let mut bytes = Vec::with_capacity(byte_len);
    for sample in pixels {
        bytes.extend_from_slice(&sample.to_be_bytes());
    }
    png_writer.write_image_data(&bytes)?;

    Ok(())
}

fn rgba_png_encoder_with_optional_icc_profile<W: std::io::Write>(
    writer: W,
    width: u32,
    height: u32,
    bit_depth: png::BitDepth,
    icc_profile: Option<&[u8]>,
) -> Result<png::Encoder<'static, W>, DecodeError> {
    let mut info = png::Info::with_size(width, height);
    info.color_type = png::ColorType::Rgba;
    info.bit_depth = bit_depth;
    if let Some(profile) = icc_profile {
        info.icc_profile = Some(Cow::Owned(profile.to_vec()));
    }

    png::Encoder::with_info(writer, info).map_err(DecodeError::PngEncoding)
}

fn convert_avif_to_rgba8(decoded: &DecodedAvifImage) -> Result<Vec<u8>, DecodeAvifError> {
    let ycbcr_transform =
        ycbcr_transform_from_matrix(decoded.ycbcr_matrix).map_err(|matrix_coefficients| {
            DecodeAvifError::UnsupportedMatrixCoefficients {
                matrix_coefficients,
            }
        })?;

    validate_plane_dimensions(&decoded.y_plane, decoded.width, decoded.height, "Y")?;
    let y_samples = plane_samples_u8(&decoded.y_plane, "Y")?;
    let expected_y_samples = sample_count(decoded.width, decoded.height, "Y")?;
    if y_samples.len() != expected_y_samples {
        return Err(DecodeAvifError::PlaneSampleCountMismatch {
            plane: "Y",
            expected: expected_y_samples,
            actual: y_samples.len(),
        });
    }

    let width = usize::try_from(decoded.width).map_err(|_| DecodeAvifError::PlaneSizeOverflow {
        plane: "RGBA",
        width: decoded.width,
        height: decoded.height,
    })?;
    let height =
        usize::try_from(decoded.height).map_err(|_| DecodeAvifError::PlaneSizeOverflow {
            plane: "RGBA",
            width: decoded.width,
            height: decoded.height,
        })?;
    let output_len =
        expected_y_samples
            .checked_mul(4)
            .ok_or(DecodeAvifError::PlaneSizeOverflow {
                plane: "RGBA",
                width: decoded.width,
                height: decoded.height,
            })?;
    let mut out = vec![0_u8; output_len];

    let chroma = prepare_chroma_u8(decoded)?;
    let alpha = prepare_avif_auxiliary_alpha(decoded, expected_y_samples)?;
    let chroma_midpoint = chroma_midpoint(decoded.bit_depth);
    let converter = PreparedYcbcrToRgb::new(
        decoded.bit_depth,
        decoded.ycbcr_range,
        ycbcr_transform,
        decoded.layout == AvifPixelLayout::Yuv420,
    );
    // 8-bit grayscale: libheif's Op_mono_to_RGB24_32 copies Y verbatim.
    let mono_verbatim = matches!(chroma, ChromaPlanesU8::Monochrome) && decoded.bit_depth == 8;

    for y in 0..height {
        let row_start = y * width;
        let out_row_start = row_start * 4;

        for x in 0..width {
            let y_index = row_start + x;
            let y_sample = i32::from(y_samples[y_index]);

            let (cb_sample, cr_sample) = match &chroma {
                ChromaPlanesU8::Monochrome => (chroma_midpoint, chroma_midpoint),
                ChromaPlanesU8::Color {
                    u_samples,
                    v_samples,
                    chroma_width,
                    layout,
                } => {
                    let chroma_index = chroma_sample_index(x, y, *chroma_width, *layout);
                    (
                        i32::from(u_samples[chroma_index]),
                        i32::from(v_samples[chroma_index]),
                    )
                }
            };

            let (r, g, b) = if mono_verbatim {
                let y_u16 = y_sample.clamp(0, 255) as u16;
                (y_u16, y_u16, y_u16)
            } else {
                converter.convert(y_sample, cb_sample, cr_sample)
            };
            let out_index = out_row_start + (x * 4);
            out[out_index] = scale_sample_to_u8(r, decoded.bit_depth);
            out[out_index + 1] = scale_sample_to_u8(g, decoded.bit_depth);
            out[out_index + 2] = scale_sample_to_u8(b, decoded.bit_depth);
            let alpha_sample = alpha
                .as_ref()
                .map(|plane| avif_auxiliary_alpha_sample_to_u8(plane, y_index))
                .unwrap_or(u8::MAX);
            out[out_index + 3] = alpha_sample;
        }
    }

    Ok(out)
}

fn convert_avif_to_rgba16(decoded: &DecodedAvifImage) -> Result<Vec<u16>, DecodeAvifError> {
    let ycbcr_transform =
        ycbcr_transform_from_matrix(decoded.ycbcr_matrix).map_err(|matrix_coefficients| {
            DecodeAvifError::UnsupportedMatrixCoefficients {
                matrix_coefficients,
            }
        })?;

    validate_plane_dimensions(&decoded.y_plane, decoded.width, decoded.height, "Y")?;
    let y_samples = plane_samples_u16(&decoded.y_plane, "Y")?;
    let expected_y_samples = sample_count(decoded.width, decoded.height, "Y")?;
    if y_samples.len() != expected_y_samples {
        return Err(DecodeAvifError::PlaneSampleCountMismatch {
            plane: "Y",
            expected: expected_y_samples,
            actual: y_samples.len(),
        });
    }

    let width = usize::try_from(decoded.width).map_err(|_| DecodeAvifError::PlaneSizeOverflow {
        plane: "RGBA",
        width: decoded.width,
        height: decoded.height,
    })?;
    let height =
        usize::try_from(decoded.height).map_err(|_| DecodeAvifError::PlaneSizeOverflow {
            plane: "RGBA",
            width: decoded.width,
            height: decoded.height,
        })?;
    let output_len =
        expected_y_samples
            .checked_mul(4)
            .ok_or(DecodeAvifError::PlaneSizeOverflow {
                plane: "RGBA",
                width: decoded.width,
                height: decoded.height,
            })?;
    let mut out = vec![0_u16; output_len];

    let chroma = prepare_chroma_u16(decoded)?;
    let alpha = prepare_avif_auxiliary_alpha(decoded, expected_y_samples)?;
    let chroma_midpoint = chroma_midpoint(decoded.bit_depth);
    let converter = PreparedYcbcrToRgb::new(
        decoded.bit_depth,
        decoded.ycbcr_range,
        ycbcr_transform,
        decoded.layout == AvifPixelLayout::Yuv420,
    );

    for y in 0..height {
        let row_start = y * width;
        let out_row_start = row_start * 4;

        for x in 0..width {
            let y_index = row_start + x;
            let y_sample = i32::from(y_samples[y_index]);

            let (cb_sample, cr_sample) = match &chroma {
                ChromaPlanesU16::Monochrome => (chroma_midpoint, chroma_midpoint),
                ChromaPlanesU16::Color {
                    u_samples,
                    v_samples,
                    chroma_width,
                    layout,
                } => {
                    let chroma_index = chroma_sample_index(x, y, *chroma_width, *layout);
                    (
                        i32::from(u_samples[chroma_index]),
                        i32::from(v_samples[chroma_index]),
                    )
                }
            };

            let (r, g, b) = converter.convert(y_sample, cb_sample, cr_sample);
            let out_index = out_row_start + (x * 4);
            out[out_index] = scale_sample_to_u16(r, decoded.bit_depth);
            out[out_index + 1] = scale_sample_to_u16(g, decoded.bit_depth);
            out[out_index + 2] = scale_sample_to_u16(b, decoded.bit_depth);
            let alpha_sample = alpha
                .as_ref()
                .map(|plane| avif_auxiliary_alpha_sample_to_u16(plane, y_index))
                .unwrap_or(u16::MAX);
            out[out_index + 3] = alpha_sample;
        }
    }

    Ok(out)
}

fn convert_heic_to_rgba8(decoded: &DecodedHeicImage) -> Result<Vec<u8>, DecodeHeicError> {
    let mut out = Vec::new();
    convert_heic_to_rgba8_into(decoded, &mut out)?;
    Ok(out)
}

fn convert_heic_to_rgba8_into(
    decoded: &DecodedHeicImage,
    out: &mut Vec<u8>,
) -> Result<(), DecodeHeicError> {
    let output_len = checked_heic_rgba_output_len(decoded)?;
    out.resize(output_len, 0);
    convert_heic_to_interleaved_rgb8_slice::<4>(decoded, out, scale_sample_to_u8, "RGBA8")
}

fn convert_heic_to_rgb8(decoded: &DecodedHeicImage) -> Result<Vec<u8>, DecodeHeicError> {
    let mut out = Vec::new();
    convert_heic_to_rgb8_into(decoded, &mut out)?;
    Ok(out)
}

fn convert_heic_to_rgb8_into(
    decoded: &DecodedHeicImage,
    out: &mut Vec<u8>,
) -> Result<(), DecodeHeicError> {
    let output_len = checked_heic_interleaved_output_len(decoded, 3, "RGB")?;
    out.resize(output_len, 0);
    convert_heic_to_interleaved_rgb8_slice::<3>(
        decoded,
        out,
        scale_heic_sample_to_image_rgb8,
        "RGB8",
    )
}

fn checked_heic_rgba_output_len(decoded: &DecodedHeicImage) -> Result<usize, DecodeHeicError> {
    checked_heic_interleaved_output_len(decoded, 4, "RGBA")
}

fn checked_heic_interleaved_output_len(
    decoded: &DecodedHeicImage,
    channels: usize,
    label: &str,
) -> Result<usize, DecodeHeicError> {
    let expected_y_samples = heic_sample_count(decoded.width, decoded.height, "Y")?;
    expected_y_samples
        .checked_mul(channels)
        .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "{label} output sample count overflow for {}x{}",
                decoded.width, decoded.height
            ),
        })
}

fn convert_heic_to_interleaved_rgb8_slice<const CHANNELS: usize>(
    decoded: &DecodedHeicImage,
    out: &mut [u8],
    scale_sample: fn(u16, u8) -> u8,
    output_label: &str,
) -> Result<(), DecodeHeicError> {
    let width =
        usize::try_from(decoded.width).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!("HEIC width does not fit in usize ({})", decoded.width),
        })?;
    let height =
        usize::try_from(decoded.height).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!("HEIC height does not fit in usize ({})", decoded.height),
        })?;
    convert_heic_to_interleaved_rgb8_region_slice::<CHANNELS>(
        decoded,
        0,
        0,
        width,
        height,
        out,
        scale_sample,
        output_label,
    )
}

#[allow(clippy::too_many_arguments)]
fn convert_heic_to_interleaved_rgb8_region_slice<const CHANNELS: usize>(
    decoded: &DecodedHeicImage,
    source_x_start: usize,
    source_y_start: usize,
    width: usize,
    height: usize,
    out: &mut [u8],
    scale_sample: fn(u16, u8) -> u8,
    output_label: &str,
) -> Result<(), DecodeHeicError> {
    debug_assert!(matches!(CHANNELS, 3 | 4));
    let conversion = HeicRegionConversion::new(
        decoded,
        source_x_start,
        source_y_start,
        width,
        height,
        CHANNELS,
        out.len(),
        output_label,
    )?;

    if let (
        HeicChromaPlanes::Color {
            u_samples,
            v_samples,
            chroma_width,
            layout: HeicPixelLayout::Yuv420,
        },
        PreparedYcbcrTransform::MatrixFull { coeffs, .. },
    ) = (&conversion.chroma, conversion.converter.transform)
    {
        heic_decoder::hevc::color_convert::convert_420_8bit_region_to_interleaved(
            conversion.y_samples,
            u_samples,
            v_samples,
            conversion.source_width,
            *chroma_width,
            source_x_start,
            source_y_start,
            width,
            height,
            coeffs.r_cr_fp8,
            coeffs.g_cb_fp8,
            coeffs.g_cr_fp8,
            coeffs.b_cb_fp8,
            CHANNELS,
            out,
        );
        return Ok(());
    }

    // libheif routes limited-range 4:2:0 and all matrix 4:2:2/4:4:4
    // conversions through its generic f32 operation. On AArch64, preserve
    // that exact operation graph in four-lane NEON; other targets retain the
    // scalar implementation selected by the converter module. High-bit-depth
    // RGB8 has distinct image-crate rounding, so it stays on the established
    // loop below (the production RGBA16 hook is accelerated separately).
    if conversion.bit_depth == 8
        && let HeicChromaPlanes::Color {
            u_samples,
            v_samples,
            chroma_width,
            layout,
        } = &conversion.chroma
        && let Some(params) = prepared_float_matrix_params(conversion.converter.transform)
    {
        let (subsample_x, subsample_y) = heic_chroma_subsampling(*layout);
        heic_decoder::hevc::color_convert::convert_float_matrix_8bit_region_to_interleaved(
            conversion.y_samples,
            u_samples,
            v_samples,
            conversion.source_width,
            *chroma_width,
            subsample_x as usize,
            subsample_y as usize,
            source_x_start,
            source_y_start,
            width,
            height,
            params,
            CHANNELS,
            out,
        );
        return Ok(());
    }

    conversion.convert::<u8, CHANNELS>(
        source_x_start,
        source_y_start,
        width,
        height,
        out,
        scale_sample,
        u8::MAX,
    );
    Ok(())
}

fn convert_heic_to_rgb_samples_region_slice(
    decoded: &DecodedHeicImage,
    source_x_start: usize,
    source_y_start: usize,
    width: usize,
    height: usize,
    out: &mut [u16],
) -> Result<(), DecodeHeicError> {
    let conversion = HeicRegionConversion::new(
        decoded,
        source_x_start,
        source_y_start,
        width,
        height,
        3,
        out.len(),
        "RGB samples",
    )?;
    conversion.convert::<u16, 3>(
        source_x_start,
        source_y_start,
        width,
        height,
        out,
        |sample, _| sample,
        u16::MAX,
    );
    Ok(())
}

struct HeicRegionConversion<'a> {
    bit_depth: u8,
    source_width: usize,
    y_samples: &'a [u16],
    chroma: HeicChromaPlanes<'a>,
    converter: PreparedYcbcrToRgb,
}

impl<'a> HeicRegionConversion<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        decoded: &'a DecodedHeicImage,
        source_x_start: usize,
        source_y_start: usize,
        width: usize,
        height: usize,
        channels: usize,
        actual_output_len: usize,
        output_label: &str,
    ) -> Result<Self, DecodeHeicError> {
        let ycbcr_transform =
            ycbcr_transform_from_matrix(decoded.ycbcr_matrix).map_err(|matrix_coefficients| {
                DecodeHeicError::UnsupportedMatrixCoefficients {
                    matrix_coefficients,
                }
            })?;

        let bit_depth = heic_bit_depth_for_png_conversion(decoded)?;

        validate_heic_plane_dimensions(&decoded.y_plane, decoded.width, decoded.height, "Y")?;
        let expected_y_samples = heic_sample_count(decoded.width, decoded.height, "Y")?;
        if decoded.y_plane.samples.len() != expected_y_samples {
            return Err(DecodeHeicError::InvalidDecodedFrame {
                detail: format!(
                    "Y plane has {} samples, expected {expected_y_samples}",
                    decoded.y_plane.samples.len()
                ),
            });
        }

        let source_width =
            usize::try_from(decoded.width).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
                detail: format!("HEIC width does not fit in usize ({})", decoded.width),
            })?;
        let source_height =
            usize::try_from(decoded.height).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
                detail: format!("HEIC height does not fit in usize ({})", decoded.height),
            })?;
        let source_x_end = source_x_start.checked_add(width).ok_or_else(|| {
            DecodeHeicError::InvalidDecodedFrame {
                detail: format!("{output_label} source region x extent overflow"),
            }
        })?;
        let source_y_end = source_y_start.checked_add(height).ok_or_else(|| {
            DecodeHeicError::InvalidDecodedFrame {
                detail: format!("{output_label} source region y extent overflow"),
            }
        })?;
        if source_x_end > source_width || source_y_end > source_height {
            return Err(DecodeHeicError::InvalidDecodedFrame {
                detail: format!(
                    "{output_label} source region ({source_x_start},{source_y_start}) {width}x{height} exceeds {}x{}",
                    decoded.width, decoded.height
                ),
            });
        }
        let output_len = width
            .checked_mul(height)
            .and_then(|pixels| pixels.checked_mul(channels))
            .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
                detail: format!(
                    "{output_label} region output sample count overflow for {width}x{height}"
                ),
            })?;
        if actual_output_len != output_len {
            return Err(DecodeHeicError::InvalidDecodedFrame {
                detail: format!(
                    "{output_label} output has {actual_output_len} samples, expected {output_len}"
                ),
            });
        }

        let chroma = prepare_heic_chroma(decoded)?;
        // Alpha does not change kernel selection: libheif's fixed-point
        // Op_YCbCr420_to_RGB32 handles the with-alpha case.
        let converter = PreparedYcbcrToRgb::new(
            bit_depth,
            decoded.ycbcr_range,
            ycbcr_transform,
            decoded.layout == HeicPixelLayout::Yuv420,
        );
        Ok(Self {
            bit_depth,
            source_width,
            y_samples: &decoded.y_plane.samples,
            chroma,
            converter,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn convert<T: Copy, const CHANNELS: usize>(
        &self,
        source_x_start: usize,
        source_y_start: usize,
        width: usize,
        height: usize,
        out: &mut [T],
        scale_sample: fn(u16, u8) -> T,
        opaque: T,
    ) {
        let midpoint = chroma_midpoint(self.bit_depth);
        // 8-bit grayscale: libheif's Op_mono_to_RGB24_32 copies Y verbatim.
        let mono_verbatim =
            matches!(self.chroma, HeicChromaPlanes::Monochrome) && self.bit_depth == 8;

        for output_y in 0..height {
            let source_y = source_y_start + output_y;
            let row_start = source_y * self.source_width;
            let out_row_start = output_y * width * CHANNELS;

            for output_x in 0..width {
                let source_x = source_x_start + output_x;
                let y_index = row_start + source_x;
                let y_sample = i32::from(self.y_samples[y_index]);

                let (cb_sample, cr_sample) = match &self.chroma {
                    HeicChromaPlanes::Monochrome => (midpoint, midpoint),
                    HeicChromaPlanes::Color {
                        u_samples,
                        v_samples,
                        chroma_width,
                        layout,
                    } => {
                        let chroma_index =
                            heic_chroma_sample_index(source_x, source_y, *chroma_width, *layout);
                        (
                            i32::from(u_samples[chroma_index]),
                            i32::from(v_samples[chroma_index]),
                        )
                    }
                };

                let (r, g, b) = if mono_verbatim {
                    let y_u16 = y_sample.clamp(0, 255) as u16;
                    (y_u16, y_u16, y_u16)
                } else {
                    self.converter.convert(y_sample, cb_sample, cr_sample)
                };
                let out_index = out_row_start + (output_x * CHANNELS);
                out[out_index] = scale_sample(r, self.bit_depth);
                out[out_index + 1] = scale_sample(g, self.bit_depth);
                out[out_index + 2] = scale_sample(b, self.bit_depth);
                if CHANNELS == 4 {
                    out[out_index + 3] = opaque;
                }
            }
        }
    }
}

fn convert_heic_to_rgba16(decoded: &DecodedHeicImage) -> Result<Vec<u16>, DecodeHeicError> {
    let mut out = Vec::new();
    convert_heic_to_rgba16_into(decoded, &mut out)?;
    Ok(out)
}

fn convert_heic_to_rgba16_into(
    decoded: &DecodedHeicImage,
    out: &mut Vec<u16>,
) -> Result<(), DecodeHeicError> {
    let output_len = checked_heic_rgba_output_len(decoded)?;
    out.resize(output_len, 0);
    convert_heic_to_rgba16_slice(decoded, out)
}

fn convert_heic_to_rgba16_slice(
    decoded: &DecodedHeicImage,
    out: &mut [u16],
) -> Result<(), DecodeHeicError> {
    let ycbcr_transform =
        ycbcr_transform_from_matrix(decoded.ycbcr_matrix).map_err(|matrix_coefficients| {
            DecodeHeicError::UnsupportedMatrixCoefficients {
                matrix_coefficients,
            }
        })?;

    let bit_depth = heic_bit_depth_for_png_conversion(decoded)?;

    validate_heic_plane_dimensions(&decoded.y_plane, decoded.width, decoded.height, "Y")?;
    let expected_y_samples = heic_sample_count(decoded.width, decoded.height, "Y")?;
    if decoded.y_plane.samples.len() != expected_y_samples {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "Y plane has {} samples, expected {expected_y_samples}",
                decoded.y_plane.samples.len()
            ),
        });
    }

    let width =
        usize::try_from(decoded.width).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!("HEIC width does not fit in usize ({})", decoded.width),
        })?;
    let height =
        usize::try_from(decoded.height).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!("HEIC height does not fit in usize ({})", decoded.height),
        })?;
    let output_len =
        expected_y_samples
            .checked_mul(4)
            .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
                detail: format!(
                    "RGBA output sample count overflow for {}x{}",
                    decoded.width, decoded.height
                ),
            })?;
    if out.len() != output_len {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "RGBA16 output has {} samples, expected {output_len}",
                out.len()
            ),
        });
    }

    let chroma = prepare_heic_chroma(decoded)?;
    let chroma_midpoint = chroma_midpoint(bit_depth);
    let converter = PreparedYcbcrToRgb::new(
        bit_depth,
        decoded.ycbcr_range,
        ycbcr_transform,
        decoded.layout == HeicPixelLayout::Yuv420,
    );

    if let HeicChromaPlanes::Color {
        u_samples,
        v_samples,
        chroma_width,
        layout,
    } = &chroma
        && let Some(params) = prepared_float_matrix_params(converter.transform)
    {
        let (subsample_x, subsample_y) = heic_chroma_subsampling(*layout);
        heic_decoder::hevc::color_convert::convert_float_matrix_region_to_rgba16(
            &decoded.y_plane.samples,
            u_samples,
            v_samples,
            width,
            *chroma_width,
            subsample_x as usize,
            subsample_y as usize,
            0,
            0,
            width,
            height,
            bit_depth,
            params,
            out,
        );
        return Ok(());
    }

    for y in 0..height {
        let row_start = y * width;
        let out_row_start = row_start * 4;

        for x in 0..width {
            let y_index = row_start + x;
            let y_sample = i32::from(decoded.y_plane.samples[y_index]);

            let (cb_sample, cr_sample) = match &chroma {
                HeicChromaPlanes::Monochrome => (chroma_midpoint, chroma_midpoint),
                HeicChromaPlanes::Color {
                    u_samples,
                    v_samples,
                    chroma_width,
                    layout,
                } => {
                    let chroma_index = heic_chroma_sample_index(x, y, *chroma_width, *layout);
                    (
                        i32::from(u_samples[chroma_index]),
                        i32::from(v_samples[chroma_index]),
                    )
                }
            };

            let (r, g, b) = converter.convert(y_sample, cb_sample, cr_sample);
            let out_index = out_row_start + (x * 4);
            out[out_index] = scale_sample_to_u16(r, bit_depth);
            out[out_index + 1] = scale_sample_to_u16(g, bit_depth);
            out[out_index + 2] = scale_sample_to_u16(b, bit_depth);
            out[out_index + 3] = u16::MAX;
        }
    }

    Ok(())
}

enum AvifAuxiliaryAlphaSamples<'a> {
    U8(&'a [u8]),
    U16(&'a [u16]),
}

struct AvifAuxiliaryAlpha<'a> {
    bit_depth: u8,
    samples: AvifAuxiliaryAlphaSamples<'a>,
}

fn prepare_avif_auxiliary_alpha(
    decoded: &DecodedAvifImage,
    expected_samples: usize,
) -> Result<Option<AvifAuxiliaryAlpha<'_>>, DecodeAvifError> {
    let Some(alpha_plane) = decoded.alpha_plane.as_ref() else {
        return Ok(None);
    };

    if alpha_plane.width != decoded.width || alpha_plane.height != decoded.height {
        return Err(DecodeAvifError::PlaneDimensionsMismatch {
            plane: "A",
            expected_width: decoded.width,
            expected_height: decoded.height,
            actual_width: alpha_plane.width,
            actual_height: alpha_plane.height,
        });
    }
    if alpha_plane.bit_depth == 0 || alpha_plane.bit_depth > 16 {
        return Err(DecodeAvifError::UnsupportedBitDepth {
            bit_depth: i32::from(alpha_plane.bit_depth),
        });
    }

    let samples = match &alpha_plane.samples {
        AvifPlaneSamples::U8(samples) => {
            if samples.len() != expected_samples {
                return Err(DecodeAvifError::PlaneSampleCountMismatch {
                    plane: "A",
                    expected: expected_samples,
                    actual: samples.len(),
                });
            }
            AvifAuxiliaryAlphaSamples::U8(samples)
        }
        AvifPlaneSamples::U16(samples) => {
            if samples.len() != expected_samples {
                return Err(DecodeAvifError::PlaneSampleCountMismatch {
                    plane: "A",
                    expected: expected_samples,
                    actual: samples.len(),
                });
            }
            AvifAuxiliaryAlphaSamples::U16(samples)
        }
    };

    Ok(Some(AvifAuxiliaryAlpha {
        bit_depth: alpha_plane.bit_depth,
        samples,
    }))
}

fn avif_auxiliary_alpha_sample_to_u8(alpha: &AvifAuxiliaryAlpha<'_>, index: usize) -> u8 {
    match alpha.samples {
        AvifAuxiliaryAlphaSamples::U8(samples) => {
            scale_sample_to_u8(u16::from(samples[index]), alpha.bit_depth)
        }
        AvifAuxiliaryAlphaSamples::U16(samples) => {
            scale_sample_to_u8(samples[index], alpha.bit_depth)
        }
    }
}

fn avif_auxiliary_alpha_sample_to_u16(alpha: &AvifAuxiliaryAlpha<'_>, index: usize) -> u16 {
    match alpha.samples {
        AvifAuxiliaryAlphaSamples::U8(samples) => {
            scale_sample_to_u16(u16::from(samples[index]), alpha.bit_depth)
        }
        AvifAuxiliaryAlphaSamples::U16(samples) => {
            scale_sample_to_u16(samples[index], alpha.bit_depth)
        }
    }
}

enum HeicChromaPlanes<'a> {
    Monochrome,
    Color {
        u_samples: &'a [u16],
        v_samples: &'a [u16],
        chroma_width: usize,
        layout: HeicPixelLayout,
    },
}

fn heic_bit_depth_for_png_conversion(decoded: &DecodedHeicImage) -> Result<u8, DecodeHeicError> {
    if decoded.bit_depth_luma != decoded.bit_depth_chroma {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "HEIC luma/chroma bit-depth mismatch during PNG conversion: {}/{}",
                decoded.bit_depth_luma, decoded.bit_depth_chroma
            ),
        });
    }

    if decoded.bit_depth_luma == 0 || decoded.bit_depth_luma > 16 {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "HEIC bit depth {} is outside supported PNG conversion range 1..=16",
                decoded.bit_depth_luma
            ),
        });
    }

    Ok(decoded.bit_depth_luma)
}

fn prepare_heic_chroma(
    decoded: &DecodedHeicImage,
) -> Result<HeicChromaPlanes<'_>, DecodeHeicError> {
    if decoded.layout == HeicPixelLayout::Yuv400 {
        return Ok(HeicChromaPlanes::Monochrome);
    }

    let (u_plane, v_plane, expected_width, expected_height) = require_heic_chroma_planes(decoded)?;
    validate_heic_plane_dimensions(u_plane, expected_width, expected_height, "U")?;
    validate_heic_plane_dimensions(v_plane, expected_width, expected_height, "V")?;

    let expected_samples = heic_sample_count(expected_width, expected_height, "U/V")?;
    if u_plane.samples.len() != expected_samples {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "U plane has {} samples, expected {expected_samples}",
                u_plane.samples.len()
            ),
        });
    }
    if v_plane.samples.len() != expected_samples {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "V plane has {} samples, expected {expected_samples}",
                v_plane.samples.len()
            ),
        });
    }

    let chroma_width =
        usize::try_from(expected_width).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!("HEIC chroma width does not fit in usize ({expected_width})"),
        })?;
    Ok(HeicChromaPlanes::Color {
        u_samples: &u_plane.samples,
        v_samples: &v_plane.samples,
        chroma_width,
        layout: decoded.layout,
    })
}

fn require_heic_chroma_planes(
    decoded: &DecodedHeicImage,
) -> Result<(&HeicPlane, &HeicPlane, u32, u32), DecodeHeicError> {
    let (expected_width, expected_height) =
        heic_chroma_dimensions(decoded.width, decoded.height, decoded.layout);
    let u_plane = decoded
        .u_plane
        .as_ref()
        .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "decoded HEIC frame is missing U plane for {:?}",
                decoded.layout
            ),
        })?;
    let v_plane = decoded
        .v_plane
        .as_ref()
        .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "decoded HEIC frame is missing V plane for {:?}",
                decoded.layout
            ),
        })?;
    Ok((u_plane, v_plane, expected_width, expected_height))
}

fn validate_heic_plane_dimensions(
    plane: &HeicPlane,
    expected_width: u32,
    expected_height: u32,
    plane_name: &'static str,
) -> Result<(), DecodeHeicError> {
    if plane.width != expected_width || plane.height != expected_height {
        return Err(DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "{plane_name} plane has dimensions {}x{}, expected {expected_width}x{expected_height}",
                plane.width, plane.height
            ),
        });
    }

    Ok(())
}

fn heic_sample_count(
    width: u32,
    height: u32,
    plane_name: &'static str,
) -> Result<usize, DecodeHeicError> {
    let width_usize = usize::try_from(width).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
        detail: format!("{plane_name} plane width does not fit in usize ({width})"),
    })?;
    let height_usize =
        usize::try_from(height).map_err(|_| DecodeHeicError::InvalidDecodedFrame {
            detail: format!("{plane_name} plane height does not fit in usize ({height})"),
        })?;
    width_usize
        .checked_mul(height_usize)
        .ok_or_else(|| DecodeHeicError::InvalidDecodedFrame {
            detail: format!(
                "{plane_name} plane sample count overflow for {width_usize}x{height_usize}"
            ),
        })
}

fn heic_chroma_dimensions(width: u32, height: u32, layout: HeicPixelLayout) -> (u32, u32) {
    if layout == HeicPixelLayout::Yuv400 {
        return (0, 0);
    }

    let (subsample_x, subsample_y) = heic_chroma_subsampling(layout);
    (width.div_ceil(subsample_x), height.div_ceil(subsample_y))
}

fn heic_chroma_sample_index(
    x: usize,
    y: usize,
    chroma_width: usize,
    layout: HeicPixelLayout,
) -> usize {
    match layout {
        HeicPixelLayout::Yuv400 => 0,
        HeicPixelLayout::Yuv420 => (y / 2) * chroma_width + (x / 2),
        HeicPixelLayout::Yuv422 => y * chroma_width + (x / 2),
        HeicPixelLayout::Yuv444 => y * chroma_width + x,
    }
}

enum ChromaPlanes<'a, S> {
    Monochrome,
    Color {
        u_samples: &'a [S],
        v_samples: &'a [S],
        chroma_width: usize,
        layout: AvifPixelLayout,
    },
}

type ChromaPlanesU8<'a> = ChromaPlanes<'a, u8>;
type ChromaPlanesU16<'a> = ChromaPlanes<'a, u16>;

fn prepare_chroma<S>(
    decoded: &DecodedAvifImage,
    plane_samples: for<'a> fn(&'a AvifPlane, &'static str) -> Result<&'a [S], DecodeAvifError>,
) -> Result<ChromaPlanes<'_, S>, DecodeAvifError> {
    if decoded.layout == AvifPixelLayout::Yuv400 {
        return Ok(ChromaPlanes::Monochrome);
    }

    let (u_plane, v_plane, expected_width, expected_height) = require_chroma_planes(decoded)?;
    validate_plane_dimensions(u_plane, expected_width, expected_height, "U")?;
    validate_plane_dimensions(v_plane, expected_width, expected_height, "V")?;

    let u_samples = plane_samples(u_plane, "U")?;
    let v_samples = plane_samples(v_plane, "V")?;
    let expected_samples = sample_count(expected_width, expected_height, "U/V")?;
    if u_samples.len() != expected_samples {
        return Err(DecodeAvifError::PlaneSampleCountMismatch {
            plane: "U",
            expected: expected_samples,
            actual: u_samples.len(),
        });
    }
    if v_samples.len() != expected_samples {
        return Err(DecodeAvifError::PlaneSampleCountMismatch {
            plane: "V",
            expected: expected_samples,
            actual: v_samples.len(),
        });
    }

    let chroma_width =
        usize::try_from(expected_width).map_err(|_| DecodeAvifError::PlaneSizeOverflow {
            plane: "U",
            width: expected_width,
            height: expected_height,
        })?;
    Ok(ChromaPlanes::Color {
        u_samples,
        v_samples,
        chroma_width,
        layout: decoded.layout,
    })
}

fn prepare_chroma_u8(decoded: &DecodedAvifImage) -> Result<ChromaPlanesU8<'_>, DecodeAvifError> {
    prepare_chroma(decoded, plane_samples_u8)
}

fn prepare_chroma_u16(decoded: &DecodedAvifImage) -> Result<ChromaPlanesU16<'_>, DecodeAvifError> {
    prepare_chroma(decoded, plane_samples_u16)
}

fn require_chroma_planes(
    decoded: &DecodedAvifImage,
) -> Result<(&AvifPlane, &AvifPlane, u32, u32), DecodeAvifError> {
    let (expected_width, expected_height) =
        chroma_dimensions(decoded.width, decoded.height, decoded.layout);
    let u_plane = decoded
        .u_plane
        .as_ref()
        .ok_or(DecodeAvifError::MissingPlane {
            plane: "U",
            layout: decoded.layout,
        })?;
    let v_plane = decoded
        .v_plane
        .as_ref()
        .ok_or(DecodeAvifError::MissingPlane {
            plane: "V",
            layout: decoded.layout,
        })?;
    Ok((u_plane, v_plane, expected_width, expected_height))
}

fn plane_samples_u8<'a>(
    plane: &'a AvifPlane,
    plane_name: &'static str,
) -> Result<&'a [u8], DecodeAvifError> {
    match &plane.samples {
        AvifPlaneSamples::U8(samples) => Ok(samples),
        AvifPlaneSamples::U16(_) => Err(DecodeAvifError::PlaneSampleTypeMismatch {
            plane: plane_name,
            expected: "u8",
            actual: "u16",
        }),
    }
}

fn plane_samples_u16<'a>(
    plane: &'a AvifPlane,
    plane_name: &'static str,
) -> Result<&'a [u16], DecodeAvifError> {
    match &plane.samples {
        AvifPlaneSamples::U8(_) => Err(DecodeAvifError::PlaneSampleTypeMismatch {
            plane: plane_name,
            expected: "u16",
            actual: "u8",
        }),
        AvifPlaneSamples::U16(samples) => Ok(samples),
    }
}

fn validate_plane_dimensions(
    plane: &AvifPlane,
    expected_width: u32,
    expected_height: u32,
    plane_name: &'static str,
) -> Result<(), DecodeAvifError> {
    if plane.width != expected_width || plane.height != expected_height {
        return Err(DecodeAvifError::PlaneDimensionsMismatch {
            plane: plane_name,
            expected_width,
            expected_height,
            actual_width: plane.width,
            actual_height: plane.height,
        });
    }

    Ok(())
}

fn sample_count(
    width: u32,
    height: u32,
    plane_name: &'static str,
) -> Result<usize, DecodeAvifError> {
    let width_usize = usize::try_from(width).map_err(|_| DecodeAvifError::PlaneSizeOverflow {
        plane: plane_name,
        width,
        height,
    })?;
    let height_usize = usize::try_from(height).map_err(|_| DecodeAvifError::PlaneSizeOverflow {
        plane: plane_name,
        width,
        height,
    })?;
    width_usize
        .checked_mul(height_usize)
        .ok_or(DecodeAvifError::PlaneSizeOverflow {
            plane: plane_name,
            width,
            height,
        })
}

fn chroma_sample_index(x: usize, y: usize, chroma_width: usize, layout: AvifPixelLayout) -> usize {
    match layout {
        AvifPixelLayout::Yuv400 => 0,
        AvifPixelLayout::Yuv420 => (y / 2) * chroma_width + (x / 2),
        AvifPixelLayout::Yuv422 => y * chroma_width + (x / 2),
        AvifPixelLayout::Yuv444 => y * chroma_width + x,
    }
}

#[derive(Clone, Copy)]
enum PreparedYcbcrTransform {
    IdentityFull,
    IdentityLimited {
        limited_offset: f32,
    },
    MatrixFull {
        coeffs: YCbCrToRgbCoefficients,
        chroma_midpoint: i32,
    },
    MatrixFullFloat {
        coeffs: YCbCrToRgbCoefficients,
        chroma_midpoint: i32,
    },
    MatrixLimited {
        coeffs: YCbCrToRgbCoefficients,
        limited_offset: f32,
        chroma_midpoint: f32,
    },
}

fn prepared_float_matrix_params(
    transform: PreparedYcbcrTransform,
) -> Option<heic_decoder::hevc::color_convert::FloatMatrixParams> {
    let (coeffs, y_offset, y_scale, chroma_midpoint, chroma_scale) = match transform {
        PreparedYcbcrTransform::MatrixFullFloat {
            coeffs,
            chroma_midpoint,
        } => (coeffs, 0.0_f32, 1.0_f32, chroma_midpoint as f32, 1.0_f32),
        PreparedYcbcrTransform::MatrixLimited {
            coeffs,
            limited_offset,
            chroma_midpoint,
        } => (
            coeffs,
            limited_offset,
            1.1689_f32,
            chroma_midpoint,
            1.1429_f32,
        ),
        PreparedYcbcrTransform::IdentityFull
        | PreparedYcbcrTransform::IdentityLimited { .. }
        | PreparedYcbcrTransform::MatrixFull { .. } => return None,
    };
    Some(heic_decoder::hevc::color_convert::FloatMatrixParams {
        y_offset,
        y_scale,
        chroma_midpoint,
        chroma_scale,
        r_cr: coeffs.r_cr_f32,
        g_cb: coeffs.g_cb_f32,
        g_cr: coeffs.g_cr_f32,
        b_cb: coeffs.b_cb_f32,
    })
}

#[derive(Clone, Copy)]
struct PreparedYcbcrToRgb {
    bit_depth: u8,
    transform: PreparedYcbcrTransform,
}

impl PreparedYcbcrToRgb {
    fn new(
        bit_depth: u8,
        range: YCbCrRange,
        transform: YCbCrToRgbTransform,
        layout_is_420: bool,
    ) -> Self {
        let transform = match (transform, range) {
            (YCbCrToRgbTransform::Identity, YCbCrRange::Full) => {
                PreparedYcbcrTransform::IdentityFull
            }
            (YCbCrToRgbTransform::Identity, YCbCrRange::Limited) => {
                PreparedYcbcrTransform::IdentityLimited {
                    limited_offset: limited_range_offset(bit_depth) as f32,
                }
            }
            (YCbCrToRgbTransform::Matrix(coeffs), YCbCrRange::Full) => {
                // libheif uses the fixed-point kernel (Op_YCbCr420_to_RGB24)
                // only for full-range 8-bit 4:2:0; every other combination
                // goes through the generic float op. Mirror that selection so
                // outputs stay bit-identical to the heif-dec oracle.
                if bit_depth == 8 && layout_is_420 {
                    PreparedYcbcrTransform::MatrixFull {
                        coeffs,
                        chroma_midpoint: chroma_midpoint(bit_depth),
                    }
                } else {
                    PreparedYcbcrTransform::MatrixFullFloat {
                        coeffs,
                        chroma_midpoint: chroma_midpoint(bit_depth),
                    }
                }
            }
            (YCbCrToRgbTransform::Matrix(coeffs), YCbCrRange::Limited) => {
                PreparedYcbcrTransform::MatrixLimited {
                    coeffs,
                    limited_offset: limited_range_offset(bit_depth) as f32,
                    chroma_midpoint: chroma_midpoint(bit_depth) as f32,
                }
            }
        };

        Self {
            bit_depth,
            transform,
        }
    }

    #[inline]
    fn convert(self, y_sample: i32, cb_sample: i32, cr_sample: i32) -> (u16, u16, u16) {
        match self.transform {
            PreparedYcbcrTransform::IdentityFull => (
                clip_to_bit_depth(i64::from(cr_sample), self.bit_depth),
                clip_to_bit_depth(i64::from(y_sample), self.bit_depth),
                clip_to_bit_depth(i64::from(cb_sample), self.bit_depth),
            ),
            PreparedYcbcrTransform::IdentityLimited { limited_offset } => {
                let r = (cr_sample as f32 - limited_offset) * 1.1429_f32;
                let g = (y_sample as f32 - limited_offset) * 1.1689_f32;
                let b = (cb_sample as f32 - limited_offset) * 1.1429_f32;
                (
                    clip_f32_to_bit_depth(r, self.bit_depth),
                    clip_f32_to_bit_depth(g, self.bit_depth),
                    clip_f32_to_bit_depth(b, self.bit_depth),
                )
            }
            PreparedYcbcrTransform::MatrixFullFloat {
                coeffs,
                chroma_midpoint,
            } => {
                // Mirrors libheif's generic float op (yuv2rgb.cc
                // Op_YCbCr_to_RGB / Op_YCbCr420_to_RRGGBBaa): f32 arithmetic,
                // clip_f_u16-style rounding.
                let yf = y_sample as f32;
                let cbf = (cb_sample - chroma_midpoint) as f32;
                let crf = (cr_sample - chroma_midpoint) as f32;
                let r = fmaf_parity(coeffs.r_cr_f32, crf, yf);
                let g = fmaf_parity(coeffs.g_cr_f32, crf, fmaf_parity(coeffs.g_cb_f32, cbf, yf));
                let b = fmaf_parity(coeffs.b_cb_f32, cbf, yf);
                (
                    clip_f32_to_bit_depth(r, self.bit_depth),
                    clip_f32_to_bit_depth(g, self.bit_depth),
                    clip_f32_to_bit_depth(b, self.bit_depth),
                )
            }
            PreparedYcbcrTransform::MatrixFull {
                coeffs,
                chroma_midpoint,
            } => {
                let cb_centered = cb_sample - chroma_midpoint;
                let cr_centered = cr_sample - chroma_midpoint;
                let r = i64::from(y_sample)
                    + ((i64::from(coeffs.r_cr_fp8) * i64::from(cr_centered) + 128) >> 8);
                let g = i64::from(y_sample)
                    + ((i64::from(coeffs.g_cb_fp8) * i64::from(cb_centered)
                        + i64::from(coeffs.g_cr_fp8) * i64::from(cr_centered)
                        + 128)
                        >> 8);
                let b = i64::from(y_sample)
                    + ((i64::from(coeffs.b_cb_fp8) * i64::from(cb_centered) + 128) >> 8);

                (
                    clip_to_bit_depth(r, self.bit_depth),
                    clip_to_bit_depth(g, self.bit_depth),
                    clip_to_bit_depth(b, self.bit_depth),
                )
            }
            PreparedYcbcrTransform::MatrixLimited {
                coeffs,
                limited_offset,
                chroma_midpoint,
            } => {
                // Evaluated in f32 (with FMA fusion) exactly like libheif's compiled kernel.
                let yv = (y_sample as f32 - limited_offset) * 1.1689_f32;
                let cb = (cb_sample as f32 - chroma_midpoint) * 1.1429_f32;
                let cr = (cr_sample as f32 - chroma_midpoint) * 1.1429_f32;
                let r = fmaf_parity(coeffs.r_cr_f32, cr, yv);
                let g = fmaf_parity(coeffs.g_cr_f32, cr, fmaf_parity(coeffs.g_cb_f32, cb, yv));
                let b = fmaf_parity(coeffs.b_cb_f32, cb, yv);
                (
                    clip_f32_to_bit_depth(r, self.bit_depth),
                    clip_f32_to_bit_depth(g, self.bit_depth),
                    clip_f32_to_bit_depth(b, self.bit_depth),
                )
            }
        }
    }
}

/// `a * b + c` with single rounding where the target has hardware FMA (this
/// mirrors clang's default fp-contract fusion in libheif's float kernels).
/// On targets without FMA (baseline x86-64, wasm32) `mul_add` would lower to
/// a slow libm call per sample, so use the unfused form there — matching what
/// a libheif build on the same hardware computes.
#[inline(always)]
fn fmaf_parity(a: f32, b: f32, c: f32) -> f32 {
    #[cfg(any(
        target_arch = "aarch64",
        all(target_arch = "x86_64", target_feature = "fma")
    ))]
    {
        a.mul_add(b, c)
    }
    #[cfg(not(any(
        target_arch = "aarch64",
        all(target_arch = "x86_64", target_feature = "fma")
    )))]
    {
        a * b + c
    }
}

/// f32 variant matching libheif's clip_f_u16 (common_utils.h) exactly:
/// (int32)(x + 0.5f), clamped to [0, max].
fn clip_f32_to_bit_depth(value: f32, bit_depth: u8) -> u16 {
    let rounded = (value + 0.5_f32) as i32;
    let max_value = ((1_i32 << bit_depth) - 1).max(0);
    rounded.clamp(0, max_value) as u16
}

fn limited_range_offset(bit_depth: u8) -> i32 {
    if bit_depth == 0 {
        return 0;
    }
    if bit_depth >= 8 {
        16_i32 << u32::from(bit_depth - 8)
    } else {
        16_i32 >> u32::from(8 - bit_depth)
    }
}

fn chroma_midpoint(bit_depth: u8) -> i32 {
    1_i32 << u32::from(bit_depth.saturating_sub(1))
}

fn clip_to_bit_depth(value: i64, bit_depth: u8) -> u16 {
    let max_value = ((1_i64 << bit_depth) - 1).max(0);
    value.clamp(0, max_value) as u16
}

fn scale_sample_to_u8(sample: u16, bit_depth: u8) -> u8 {
    if bit_depth == 8 {
        return sample as u8;
    }

    let max_value = (1_u32 << bit_depth) - 1;
    let scaled = (u32::from(sample) * u32::from(u8::MAX) + (max_value / 2)) / max_value;
    scaled as u8
}

fn scale_sample_to_u16(sample: u16, bit_depth: u8) -> u16 {
    if bit_depth >= 16 {
        return sample;
    }

    // True bit replication: peak sample maps to u16::MAX (65535), matching
    // the usual full-range convention for RGBA16 consumers and keeping opaque
    // alpha equal to u16::MAX. heif-dec's PNG writer emits a plain left shift
    // instead (its replication term is a no-op), but the difference lives in
    // the low bits only and vanishes in the harness's 8-bit pixel comparison.
    let shift = 16 - u32::from(bit_depth);
    let v = u32::from(sample);
    ((v << shift) | (v >> (u32::from(bit_depth).saturating_sub(shift)))).min(u32::from(u16::MAX))
        as u16
}

/// Match `image`'s RGBA16-to-RGB8 conversion for high-bit-depth HEIC while
/// avoiding the intermediate RGBA16 allocation. Eight-bit inputs retain their
/// existing direct scaling path.
fn scale_heic_sample_to_image_rgb8(sample: u16, bit_depth: u8) -> u8 {
    if bit_depth <= 8 {
        return scale_sample_to_u8(sample, bit_depth);
    }

    ((u32::from(scale_sample_to_u16(sample, bit_depth)) + 128) / 257) as u8
}

#[cfg(feature = "avif")]
#[derive(Default)]
struct DecoderContextGuard(Option<Dav1dContext>);

#[cfg(feature = "avif")]
impl Drop for DecoderContextGuard {
    fn drop(&mut self) {
        // SAFETY: `dav1d_close` accepts a pointer to optional context and
        // safely handles `None` by doing nothing.
        unsafe { dav1d_close(Some(NonNull::from(&mut self.0))) };
    }
}

#[cfg(feature = "avif")]
#[derive(Default)]
struct DecoderDataGuard(Dav1dData);

#[cfg(feature = "avif")]
impl Drop for DecoderDataGuard {
    fn drop(&mut self) {
        // SAFETY: `dav1d_data_unref` accepts initialized/default `Dav1dData`
        // and clears associated references if present.
        unsafe { dav1d_data_unref(Some(NonNull::from(&mut self.0))) };
    }
}

#[cfg(feature = "avif")]
#[derive(Default)]
struct DecoderPictureGuard(Dav1dPicture);

#[cfg(feature = "avif")]
impl Drop for DecoderPictureGuard {
    fn drop(&mut self) {
        // SAFETY: `dav1d_picture_unref` accepts initialized/default
        // `Dav1dPicture` and clears associated references if present.
        unsafe { dav1d_picture_unref(Some(NonNull::from(&mut self.0))) };
    }
}

#[cfg(all(feature = "avif", feature = "image-integration"))]
fn av1_sequence_header_bit_depth(obus: &[u8]) -> Option<u8> {
    if obus.is_empty() {
        return None;
    }
    let mut header = MaybeUninit::<Dav1dSequenceHeader>::uninit();
    let result = unsafe {
        // SAFETY: `header` is valid writable storage for one sequence header
        // and `obus` is a live slice for the duration of the call.
        dav1d_parse_sequence_header(
            Some(NonNull::new_unchecked(header.as_mut_ptr())),
            NonNull::new(obus.as_ptr().cast_mut()),
            obus.len(),
        )
    };
    if result.0 != 0 {
        return None;
    }
    // SAFETY: initialized by the successful parse above.
    let header = unsafe { header.assume_init() };
    Some(match header.hbd {
        0 => 8,
        1 => 10,
        _ => 12,
    })
}

#[cfg(all(not(feature = "avif"), feature = "image-integration"))]
fn avif_probe_source_bit_depth(
    _: &[u8],
    _: &isobmff::MetaBox<'_>,
    _: &isobmff::ResolvedPrimaryItemGraph<'_>,
    _: &[u8],
) -> Result<u8, DecodeAvifError> {
    Err(DecodeAvifError::DecoderUnavailable)
}

/// Coded bit depth for the AVIF layout probe, read from the actual AV1
/// sequence header rather than the av1C flags. The slice decode validates
/// its output depth against the decoded frame (and the direct API trusts
/// only the decoded frame), so trusting flags that can disagree with the
/// coded stream would advertise a layout `read_image` then rejects. The
/// sequence header normally sits in av1C's configOBUs; fall back to the
/// primary item payload when it is not there.
#[cfg(all(feature = "avif", feature = "image-integration"))]
fn avif_probe_source_bit_depth(
    input: &[u8],
    meta: &isobmff::MetaBox<'_>,
    resolved: &isobmff::ResolvedPrimaryItemGraph<'_>,
    config_obus: &[u8],
) -> Result<u8, DecodeAvifError> {
    if let Some(bit_depth) = av1_sequence_header_bit_depth(config_obus) {
        return Ok(bit_depth);
    }
    let mut source: Option<&mut dyn RandomAccessSource> = None;
    let (_, payload) = isobmff::extract_avif_item_payload_from_location(
        input,
        &mut source,
        meta,
        &resolved.primary_item.location,
        resolved.primary_item.item_id,
    )
    .map_err(DecodeAvifError::ExtractPrimaryPayload)?;
    av1_sequence_header_bit_depth(&payload).ok_or(DecodeAvifError::MissingSequenceHeader)
}

#[cfg(not(feature = "avif"))]
fn decode_av1_bitstream_to_image(
    _: &[u8],
    _: Option<(u32, u32)>,
    _: Option<u64>,
) -> Result<DecodedAvifImage, DecodeAvifError> {
    Err(DecodeAvifError::DecoderUnavailable)
}

#[cfg(feature = "avif")]
fn decode_av1_bitstream_to_image(
    bitstream: &[u8],
    expected: Option<(u32, u32)>,
    max_pixels: Option<u64>,
) -> Result<DecodedAvifImage, DecodeAvifError> {
    let enforce_pixels = |width: u32, height: u32| {
        let actual_pixels = u64::from(width) * u64::from(height);
        if let Some(max_pixels) = max_pixels
            && actual_pixels > max_pixels
        {
            return Err(DecodeAvifError::Guardrail(
                DecodeGuardrailError::PixelCountExceeded {
                    width,
                    height,
                    actual_pixels,
                    max_pixels,
                },
            ));
        }
        Ok(())
    };
    if let Some((width, height)) = expected {
        enforce_pixels(width, height)?;
    }
    if let Some((width, height)) = av1_geometry::coded_dimensions(bitstream)? {
        enforce_pixels(width, height)?;
        if let Some((expected_width, expected_height)) = expected
            && (width, height) != (expected_width, expected_height)
        {
            return Err(DecodeAvifError::DecodedGeometryMismatch {
                expected_width,
                expected_height,
                actual_width: width,
                actual_height: height,
            });
        }
    }

    let mut settings = MaybeUninit::<Dav1dSettings>::uninit();
    // SAFETY: `dav1d_default_settings` writes a full valid `Dav1dSettings`.
    unsafe { dav1d_default_settings(NonNull::new_unchecked(settings.as_mut_ptr())) };
    // SAFETY: initialized by `dav1d_default_settings`.
    let mut settings = unsafe { settings.assume_init() };
    settings.n_threads = 1;
    settings.max_frame_delay = 1;
    let expected_pixels = expected.map(|(width, height)| u64::from(width) * u64::from(height));
    let frame_limit = max_pixels
        .into_iter()
        .chain(expected_pixels)
        .min()
        .unwrap_or(u64::from(u32::MAX));
    settings.frame_size_limit = frame_limit.clamp(1, u64::from(u32::MAX)) as u32;

    let mut context = DecoderContextGuard::default();
    let open_result = unsafe {
        // SAFETY: pointers point to valid initialized storage.
        dav1d_open(
            Some(NonNull::from(&mut context.0)),
            Some(NonNull::from(&mut settings)),
        )
    };
    ensure_dav1d_ok("dav1d_open", open_result)?;

    let mut data = DecoderDataGuard::default();
    let input_ptr = unsafe {
        // SAFETY: `data.0` points to valid storage for output data wrapper.
        dav1d_data_create(Some(NonNull::from(&mut data.0)), bitstream.len())
    };
    if input_ptr.is_null() {
        return Err(DecodeAvifError::DecoderAllocationFailed {
            length: bitstream.len(),
        });
    }
    // SAFETY: `dav1d_data_create` allocated `bitstream.len()` bytes at
    // `input_ptr` and `bitstream` has exactly that length.
    unsafe {
        ptr::copy_nonoverlapping(bitstream.as_ptr(), input_ptr, bitstream.len());
    }

    let send_result = unsafe {
        // SAFETY: context was opened successfully and data pointer is valid.
        dav1d_send_data(context.0, Some(NonNull::from(&mut data.0)))
    };
    ensure_dav1d_ok("dav1d_send_data", send_result)?;

    let mut picture = DecoderPictureGuard::default();
    for _ in 0..16 {
        let result = unsafe {
            // SAFETY: context remains valid until guard drop and picture points
            // to valid writable storage.
            dav1d_get_picture(context.0, Some(NonNull::from(&mut picture.0)))
        };
        if result.0 == 0 {
            return picture_to_internal_image(&picture.0);
        }
        if result != Dav1dResult::from(Err::<(), Rav1dError>(Rav1dError::TryAgain)) {
            return Err(DecodeAvifError::DecoderApi {
                stage: "dav1d_get_picture",
                code: result.0,
            });
        }
    }

    Err(DecodeAvifError::DecoderNoFrameOutput)
}

#[cfg(feature = "avif")]
fn ensure_dav1d_ok(stage: &'static str, result: Dav1dResult) -> Result<(), DecodeAvifError> {
    if result.0 == 0 {
        Ok(())
    } else {
        Err(DecodeAvifError::DecoderApi {
            stage,
            code: result.0,
        })
    }
}

#[cfg(feature = "avif")]
fn picture_to_internal_image(picture: &Dav1dPicture) -> Result<DecodedAvifImage, DecodeAvifError> {
    let width = u32::try_from(picture.p.w).map_err(|_| DecodeAvifError::InvalidImageGeometry {
        width: picture.p.w,
        height: picture.p.h,
    })?;
    let height = u32::try_from(picture.p.h).map_err(|_| DecodeAvifError::InvalidImageGeometry {
        width: picture.p.w,
        height: picture.p.h,
    })?;
    if width == 0 || height == 0 {
        return Err(DecodeAvifError::InvalidImageGeometry {
            width: picture.p.w,
            height: picture.p.h,
        });
    }

    let bit_depth_i32 = picture.p.bpc;
    let bit_depth =
        u8::try_from(bit_depth_i32).map_err(|_| DecodeAvifError::UnsupportedBitDepth {
            bit_depth: bit_depth_i32,
        })?;
    let bytes_per_sample = match bit_depth {
        1..=8 => 1,
        9..=16 => 2,
        _ => {
            return Err(DecodeAvifError::UnsupportedBitDepth {
                bit_depth: bit_depth_i32,
            });
        }
    };

    let layout = decode_layout_from_dav1d(picture.p.layout)?;
    let y_ptr = picture.data[0].ok_or(DecodeAvifError::MissingPlane { plane: "Y", layout })?;
    let y_plane = AvifPlane {
        width,
        height,
        samples: copy_plane_samples(
            y_ptr,
            picture.stride[0],
            width,
            height,
            bytes_per_sample,
            "Y",
        )?,
    };

    let (u_plane, v_plane) = match layout {
        AvifPixelLayout::Yuv400 => (None, None),
        AvifPixelLayout::Yuv420 | AvifPixelLayout::Yuv422 | AvifPixelLayout::Yuv444 => {
            let (chroma_width, chroma_height) = chroma_dimensions(width, height, layout);
            let u_ptr =
                picture.data[1].ok_or(DecodeAvifError::MissingPlane { plane: "U", layout })?;
            let v_ptr =
                picture.data[2].ok_or(DecodeAvifError::MissingPlane { plane: "V", layout })?;

            let u_plane = AvifPlane {
                width: chroma_width,
                height: chroma_height,
                samples: copy_plane_samples(
                    u_ptr,
                    picture.stride[1],
                    chroma_width,
                    chroma_height,
                    bytes_per_sample,
                    "U",
                )?,
            };
            let v_plane = AvifPlane {
                width: chroma_width,
                height: chroma_height,
                samples: copy_plane_samples(
                    v_ptr,
                    picture.stride[1],
                    chroma_width,
                    chroma_height,
                    bytes_per_sample,
                    "V",
                )?,
            };
            (Some(u_plane), Some(v_plane))
        }
    };

    let (ycbcr_range, ycbcr_matrix) = picture.seq_hdr.map_or(
        (YCbCrRange::Full, YCbCrMatrixCoefficients::default()),
        |sequence_header| {
            // SAFETY: the picture keeps its sequence header alive until it is unreferenced.
            let sequence_header = unsafe { sequence_header.as_ref() };
            (
                if sequence_header.color_range == 0 {
                    YCbCrRange::Limited
                } else {
                    YCbCrRange::Full
                },
                YCbCrMatrixCoefficients {
                    matrix_coefficients: sequence_header.mtrx as u16,
                    colour_primaries: sequence_header.pri as u16,
                },
            )
        },
    );

    Ok(DecodedAvifImage {
        width,
        height,
        bit_depth,
        layout,
        ycbcr_range,
        ycbcr_matrix,
        y_plane,
        u_plane,
        v_plane,
        alpha_plane: None,
    })
}

#[cfg(feature = "avif")]
fn decode_layout_from_dav1d(layout: u32) -> Result<AvifPixelLayout, DecodeAvifError> {
    if layout == DAV1D_PIXEL_LAYOUT_I400 {
        Ok(AvifPixelLayout::Yuv400)
    } else if layout == DAV1D_PIXEL_LAYOUT_I420 {
        Ok(AvifPixelLayout::Yuv420)
    } else if layout == DAV1D_PIXEL_LAYOUT_I422 {
        Ok(AvifPixelLayout::Yuv422)
    } else if layout == DAV1D_PIXEL_LAYOUT_I444 {
        Ok(AvifPixelLayout::Yuv444)
    } else {
        Err(DecodeAvifError::UnsupportedPixelLayout { layout })
    }
}

fn chroma_dimensions(width: u32, height: u32, layout: AvifPixelLayout) -> (u32, u32) {
    match layout {
        AvifPixelLayout::Yuv400 => (0, 0),
        AvifPixelLayout::Yuv420 => (width.div_ceil(2), height.div_ceil(2)),
        AvifPixelLayout::Yuv422 => (width.div_ceil(2), height),
        AvifPixelLayout::Yuv444 => (width, height),
    }
}

#[cfg(feature = "avif")]
fn copy_plane_samples(
    plane_ptr: NonNull<c_void>,
    stride: isize,
    width: u32,
    height: u32,
    bytes_per_sample: usize,
    plane: &'static str,
) -> Result<AvifPlaneSamples, DecodeAvifError> {
    let width_usize = usize::try_from(width).map_err(|_| DecodeAvifError::PlaneSizeOverflow {
        plane,
        width,
        height,
    })?;
    let height_usize = usize::try_from(height).map_err(|_| DecodeAvifError::PlaneSizeOverflow {
        plane,
        width,
        height,
    })?;
    let row_bytes =
        width_usize
            .checked_mul(bytes_per_sample)
            .ok_or(DecodeAvifError::PlaneSizeOverflow {
                plane,
                width,
                height,
            })?;

    let stride_abs = stride.unsigned_abs();
    if stride_abs < row_bytes {
        return Err(DecodeAvifError::PlaneStrideTooSmall {
            plane,
            stride,
            required: row_bytes,
        });
    }

    let sample_count =
        width_usize
            .checked_mul(height_usize)
            .ok_or(DecodeAvifError::PlaneSizeOverflow {
                plane,
                width,
                height,
            })?;
    let src_base = plane_ptr.cast::<u8>().as_ptr();

    if bytes_per_sample == 1 {
        let mut out = vec![0_u8; sample_count];
        for row in 0..height_usize {
            let row_offset = (row as isize)
                .checked_mul(stride)
                .ok_or(DecodeAvifError::PlaneStrideOverflow { plane, stride })?;
            // SAFETY: rav1d guarantees decoded plane buffers are valid for the
            // frame dimensions and stride. Bounds are validated by row_bytes.
            let src_row = unsafe { src_base.offset(row_offset) };
            // SAFETY: row pointer and length are validated by decoder contract
            // and stride checks above.
            let src_slice = unsafe { std::slice::from_raw_parts(src_row, row_bytes) };
            let dst_offset =
                row.checked_mul(width_usize)
                    .ok_or(DecodeAvifError::PlaneSizeOverflow {
                        plane,
                        width,
                        height,
                    })?;
            let dst_end =
                dst_offset
                    .checked_add(width_usize)
                    .ok_or(DecodeAvifError::PlaneSizeOverflow {
                        plane,
                        width,
                        height,
                    })?;
            out[dst_offset..dst_end].copy_from_slice(src_slice);
        }
        return Ok(AvifPlaneSamples::U8(out));
    }

    let mut out = vec![0_u16; sample_count];
    for row in 0..height_usize {
        let row_offset = (row as isize)
            .checked_mul(stride)
            .ok_or(DecodeAvifError::PlaneStrideOverflow { plane, stride })?;
        // SAFETY: rav1d guarantees decoded plane buffers are valid for the
        // frame dimensions and stride. Bounds are validated by row_bytes.
        let src_row = unsafe { src_base.offset(row_offset) };
        // SAFETY: row pointer and length are validated by decoder contract and
        // stride checks above.
        let src_slice = unsafe { std::slice::from_raw_parts(src_row, row_bytes) };

        let dst_offset =
            row.checked_mul(width_usize)
                .ok_or(DecodeAvifError::PlaneSizeOverflow {
                    plane,
                    width,
                    height,
                })?;
        for (col, bytes) in src_slice.chunks_exact(2).enumerate() {
            out[dst_offset + col] = u16::from_ne_bytes([bytes[0], bytes[1]]);
        }
    }

    Ok(AvifPlaneSamples::U16(out))
}

#[cfg(test)]
mod tests {
    use moxcms::{
        CicpColorPrimaries, ColorProfile, DataColorSpace, MatrixCoefficients,
        TransferCharacteristics,
    };

    use super::{isobmff, nclx_to_icc_profile};

    #[test]
    fn synthesizes_icc_profile_from_display_p3_nclx() {
        let nclx = isobmff::NclxColorProfile {
            colour_primaries: 12,
            transfer_characteristics: 13,
            matrix_coefficients: 1,
            full_range_flag: true,
        };

        let icc = nclx_to_icc_profile(&nclx).expect("expected synthesized ICC");
        assert_eq!(icc.len() % 4, 0);
        let parsed = ColorProfile::new_from_slice(&icc).expect("synthesized ICC should parse");

        assert_eq!(parsed.color_space, DataColorSpace::Rgb);
        let cicp = parsed.cicp.expect("synthesized ICC should carry CICP");
        assert_eq!(cicp.color_primaries, CicpColorPrimaries::Smpte432);
        assert_eq!(cicp.transfer_characteristics, TransferCharacteristics::Srgb);
        assert_eq!(cicp.matrix_coefficients, MatrixCoefficients::Identity);
        assert!(cicp.full_range);
        assert!(parsed.media_white_point.is_some());
        assert!(parsed.description.is_some());
        assert!(parsed.copyright.is_some());
    }

    // Rendering-contract tests: qcms (Firefox's colour engine) acts as an
    // independent CMS, so these catch semantic regressions in synthesized
    // profiles that moxcms round-trips cannot see (it validating its own
    // output). The contracts encode measured viewer behaviour: still-image
    // pipelines render the 709-OETF family as sRGB, so those profiles must be
    // exact no-op transforms against sRGB.

    fn synthesize_nclx_icc(
        colour_primaries: u16,
        transfer_characteristics: u16,
        matrix_coefficients: u16,
    ) -> Option<Vec<u8>> {
        nclx_to_icc_profile(&isobmff::NclxColorProfile {
            colour_primaries,
            transfer_characteristics,
            matrix_coefficients,
            full_range_flag: true,
        })
    }

    fn qcms_through_to_srgb(icc: &[u8], rgb: [u8; 3]) -> [u8; 3] {
        let profile =
            qcms::Profile::new_from_slice(icc, false).expect("qcms should parse synthesized ICC");
        let srgb = qcms::Profile::new_sRGB();
        let transform = qcms::Transform::new(
            &profile,
            &srgb,
            qcms::DataType::RGB8,
            qcms::Intent::Perceptual,
        )
        .expect("qcms should build a transform from the synthesized ICC");
        let mut pixel = rgb.to_vec();
        transform.apply(&mut pixel);
        [pixel[0], pixel[1], pixel[2]]
    }

    fn test_rgba_pixels(width: u32, height: u32, base: u8) -> Vec<u8> {
        let mut pixels = Vec::new();
        for y in 0..height {
            for x in 0..width {
                let value = base.wrapping_add((y * width + x) as u8);
                pixels.extend_from_slice(&[
                    value,
                    value.wrapping_add(1),
                    value.wrapping_add(2),
                    value.wrapping_add(3),
                ]);
            }
        }
        pixels
    }

    #[test]
    fn direct_grid_orientation_paste_matches_rgba_transform_path() {
        let transforms = [
            isobmff::PrimaryItemTransformProperty::Mirror(isobmff::ImageMirrorProperty {
                direction: isobmff::ImageMirrorDirection::Horizontal,
            }),
            isobmff::PrimaryItemTransformProperty::Rotation(isobmff::ImageRotationProperty {
                rotation_ccw_degrees: 90,
            }),
        ];
        let orientation_transform =
            super::rgba_orientation_transform_from_primary_transforms(3, 2, &transforms)
                .expect("orientation transform should parse")
                .expect("orientation transform should be effective");

        let left_tile = test_rgba_pixels(2, 2, 10);
        let right_tile = test_rgba_pixels(2, 2, 40);
        let mut untransformed = vec![0_u8; 3 * 2 * 4];
        super::paste_rgba_tile_with_clip(
            &left_tile,
            2,
            2,
            &mut untransformed,
            3,
            2,
            0,
            0,
            "test RGBA",
        )
        .expect("left tile paste should succeed");
        super::paste_rgba_tile_with_clip(
            &right_tile,
            2,
            2,
            &mut untransformed,
            3,
            2,
            2,
            0,
            "test RGBA",
        )
        .expect("right tile paste should succeed");

        let mut direct = vec![
            0_u8;
            orientation_transform.destination_width as usize
                * orientation_transform.destination_height as usize
                * 4
        ];
        super::paste_transformed_rgba_tile_with_clip(
            &left_tile,
            2,
            2,
            &mut direct,
            &orientation_transform,
            0,
            0,
            "test RGBA",
        )
        .expect("left transformed paste should succeed");
        super::paste_transformed_rgba_tile_with_clip(
            &right_tile,
            2,
            2,
            &mut direct,
            &orientation_transform,
            2,
            0,
            "test RGBA",
        )
        .expect("right transformed paste should succeed");

        let (width, height, transformed) =
            super::apply_primary_item_transforms_rgba(3, 2, untransformed, &transforms)
                .expect("reference transform should succeed");
        assert_eq!(width, orientation_transform.destination_width);
        assert_eq!(height, orientation_transform.destination_height);
        assert_eq!(direct, transformed);
    }

    #[cfg(feature = "parallel-grid")]
    #[test]
    fn grid_parallel_stream_exposes_decode_errors_in_row_major_order() {
        let inputs = [0_usize, 1, 2, 3];
        let mut consumed = Vec::new();
        let result: Result<(), usize> = super::for_each_ordered_bounded_parallel(
            &inputs,
            10,
            3,
            64,
            |_| Some(1),
            |value| {
                if *value == 1 {
                    Err(77_usize)
                } else {
                    Ok(*value)
                }
            },
            &mut |tile_index, value| {
                consumed.push((tile_index, value));
                Ok(())
            },
        );

        assert_eq!(result, Err(77));
        assert_eq!(consumed, [(10, 0)]);
    }

    #[cfg(feature = "parallel-grid")]
    #[test]
    fn grid_parallel_stream_stops_consuming_after_callback_error() {
        let inputs = [0_usize, 1, 2, 3];
        let mut consumed = Vec::new();
        let result: Result<(), usize> = super::for_each_ordered_bounded_parallel(
            &inputs,
            20,
            3,
            64,
            |_| Some(1),
            |value| Ok::<_, usize>(*value),
            &mut |tile_index, value| {
                if tile_index == 21 {
                    return Err(88_usize);
                }
                consumed.push((tile_index, value));
                Ok(())
            },
        );

        assert_eq!(result, Err(88));
        assert_eq!(consumed, [(20, 0)]);
    }

    #[cfg(feature = "parallel-grid")]
    #[test]
    fn grid_parallel_stream_retains_each_tiles_memory_permit_until_consumed() {
        use std::sync::Mutex;
        use std::time::Duration;

        let events = Mutex::new(Vec::new());
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .expect("test pool should build");
        let result: Result<(), usize> = pool.install(|| {
            super::for_each_ordered_bounded_parallel(
                &[0_usize, 1],
                40,
                2,
                64,
                |value| Some(if *value == 0 { 4 } else { 80 }),
                |value| {
                    events
                        .lock()
                        .expect("test mutex poisoned")
                        .push(('d', *value));
                    if *value == 0 {
                        // If the second 80-byte job incorrectly inherited the
                        // first job's small estimate, the dedicated pool has
                        // ample time to start it before tile 0 is consumed.
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Ok::<_, usize>(*value)
                },
                &mut |_, value| {
                    events
                        .lock()
                        .expect("test mutex poisoned")
                        .push(('c', value));
                    Ok(())
                },
            )
        });

        assert_eq!(result, Ok(()));
        assert_eq!(
            *events.lock().expect("test mutex poisoned"),
            [('d', 0), ('c', 0), ('d', 1), ('c', 1)]
        );
    }

    #[cfg(feature = "parallel-grid")]
    #[test]
    fn grid_parallel_stream_decodes_unestimable_input_on_caller_thread() {
        use std::sync::Mutex;

        let caller_thread = std::thread::current().id();
        let unestimable_thread = Mutex::new(None);
        let mut consumed = Vec::new();
        let result: Result<(), usize> = super::for_each_ordered_bounded_parallel(
            &[0_usize, 1, 2],
            30,
            3,
            64,
            |value| (*value != 1).then_some(1),
            |value| {
                if *value == 1 {
                    *unestimable_thread.lock().expect("test mutex poisoned") =
                        Some(std::thread::current().id());
                }
                Ok::<_, usize>(*value)
            },
            &mut |tile_index, value| {
                consumed.push((tile_index, value));
                Ok(())
            },
        );

        assert_eq!(result, Ok(()));
        assert_eq!(consumed, [(30, 0), (31, 1), (32, 2)]);
        assert_eq!(
            *unestimable_thread.lock().expect("test mutex poisoned"),
            Some(caller_thread)
        );
    }

    #[cfg(feature = "parallel-grid")]
    #[test]
    fn grid_parallel_stream_propagates_worker_panics_without_hanging() {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut consume = |_: usize, _: usize| Ok::<_, usize>(());
            let _: Result<(), usize> = super::for_each_ordered_bounded_parallel(
                &[0_usize, 1],
                0,
                2,
                64,
                |_| Some(1),
                |value| {
                    if *value == 0 {
                        panic!("intentional grid worker panic");
                    }
                    Ok::<_, usize>(*value)
                },
                &mut consume,
            );
        }));

        assert!(result.is_err());
    }

    #[cfg(feature = "parallel-grid")]
    #[test]
    fn grid_parallel_estimate_uses_coded_sps_geometry_and_both_stream_copies() {
        use super::isobmff::{HeicGridTileItemData, HevcNalArray};

        // x265 SPS for a 126x126 visible 4:2:0 image whose coded frame is
        // 128x128. The decoder allocates the coded geometry before applying
        // the two-pixel SPS conformance window.
        let sps_nal = vec![
            0x42, 0x01, 0x01, 0x03, 0x70, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00,
            0x00, 0x03, 0x00, 0x1e, 0xa0, 0x10, 0x20, 0x20, 0x75, 0x59, 0x65, 0x66, 0x92, 0x4c,
            0xae, 0x01, 0x00, 0x00, 0x03, 0x03, 0xe8, 0x00, 0x00, 0x03, 0x03, 0xe8, 0x08,
        ];
        let tile = HeicGridTileItemData {
            item_id: 1,
            construction_method: 0,
            hvcc: test_hvcc(
                vec![HevcNalArray {
                    array_completeness: true,
                    nal_unit_type: 33,
                    nal_units: vec![sps_nal.clone()],
                }],
                4,
            )
            .into(),
            colr: Default::default(),
            transforms: Default::default(),
            payload: Default::default(),
        };

        let sps = super::hevc_sps_from_nal(&sps_nal, 0).expect("SPS should parse");
        let metadata = super::hevc_metadata_from_sps(&sps).expect("SPS metadata should parse");
        assert_eq!((metadata.width, metadata.height), (126, 126));

        let decoded_bytes = super::estimate_heic_grid_sps_decode_bytes(&sps)
            .expect("SPS allocation estimate should parse");
        let mut stream_memory = super::HeicGridTileStreamMemoryEstimate::default();
        stream_memory
            .add_nal(&sps_nal)
            .expect("SPS stream estimate should fit");
        assert_eq!(
            super::estimate_heic_grid_tile_decode_bytes(&tile).expect("tile estimate should parse"),
            decoded_bytes + stream_memory.estimated_decoder_bytes(),
        );
        assert_eq!(decoded_bytes, 128 * 128 * 6);
    }

    #[cfg(feature = "parallel-grid")]
    #[test]
    fn grid_parallel_estimate_uses_largest_sps_across_hvcc_and_payload() {
        use super::isobmff::{HeicGridTileItemData, HevcNalArray};

        let small_sps = vec![
            0x42, 0x01, 0x01, 0x03, 0x70, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00,
            0x00, 0x03, 0x00, 0x1e, 0xa0, 0x20, 0x81, 0x05, 0x96, 0xea, 0xae, 0x9a, 0xe6, 0xe0,
            0x21, 0xa0, 0xc0, 0x80, 0x00, 0x00, 0x0c, 0x80, 0x00, 0x00, 0x03, 0x00, 0x84,
        ];
        let large_sps = vec![
            0x42, 0x01, 0x01, 0x03, 0x70, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00,
            0x00, 0x03, 0x00, 0x78, 0xa0, 0x07, 0xd2, 0x00, 0x53, 0x9f, 0x59, 0x6e, 0xa4, 0x92,
            0x9a, 0xe6, 0xe0, 0x21, 0xa0, 0xc0, 0x80, 0x00, 0x00, 0x0c, 0x80, 0x00, 0x00, 0x03,
            0x00, 0x84,
        ];
        let mut payload = Vec::new();
        payload.extend_from_slice(&(large_sps.len() as u32).to_be_bytes());
        payload.extend_from_slice(&large_sps);
        let tile = HeicGridTileItemData {
            item_id: 1,
            construction_method: 0,
            hvcc: test_hvcc(
                vec![HevcNalArray {
                    array_completeness: true,
                    nal_unit_type: 33,
                    nal_units: vec![small_sps.clone()],
                }],
                4,
            )
            .into(),
            colr: Default::default(),
            transforms: Default::default(),
            payload: payload.into(),
        };

        let small = super::hevc_sps_from_nal(&small_sps, 0).expect("small SPS should parse");
        let large = super::hevc_sps_from_nal(&large_sps, 0).expect("large SPS should parse");
        let small_bytes = super::estimate_heic_grid_sps_decode_bytes(&small)
            .expect("small SPS estimate should parse");
        let large_bytes = super::estimate_heic_grid_sps_decode_bytes(&large)
            .expect("large SPS estimate should parse");
        assert!(large_bytes > small_bytes);

        let mut stream_memory = super::HeicGridTileStreamMemoryEstimate::default();
        stream_memory
            .add_nal(&small_sps)
            .expect("small SPS stream estimate should fit");
        stream_memory
            .add_nal(&large_sps)
            .expect("large SPS stream estimate should fit");
        assert_eq!(
            super::estimate_heic_grid_tile_decode_bytes(&tile).expect("tile estimate should parse"),
            large_bytes + stream_memory.estimated_decoder_bytes(),
        );
    }

    #[cfg(feature = "parallel-grid")]
    #[test]
    fn grid_parallel_stream_estimate_counts_epb_positions_and_nal_metadata() {
        let nal = [
            0x4e, 0x01, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x01, 0x00, 0x00, 0x03, 0x02,
        ];
        let mut stream_memory = super::HeicGridTileStreamMemoryEstimate::default();
        stream_memory
            .add_nal(&nal)
            .expect("NAL stream estimate should fit");

        assert_eq!(stream_memory.normalized_stream_bytes, nal.len() as u64 + 4);
        assert_eq!(stream_memory.rbsp_bytes, nal.len() as u64 - 2);
        assert_eq!(stream_memory.emulation_prevention_position_bytes, 40);
        assert!(
            stream_memory.estimated_decoder_bytes()
                > stream_memory.normalized_stream_bytes * 2 + stream_memory.rbsp_bytes,
            "parsed-NAL metadata and EPB positions must add memory beyond the stream and RBSP copies"
        );
    }

    #[cfg(any(feature = "image-integration", feature = "parallel-grid"))]
    fn test_hvcc(
        nal_arrays: Vec<super::isobmff::HevcNalArray>,
        nal_length_size: u8,
    ) -> super::isobmff::HevcDecoderConfigurationBox {
        super::isobmff::HevcDecoderConfigurationBox {
            configuration_version: 1,
            general_profile_space: 0,
            general_tier_flag: false,
            general_profile_idc: 1,
            general_profile_compatibility_flags: 0,
            general_constraint_indicator_flags: [0; 6],
            general_level_idc: 0,
            min_spatial_segmentation_idc: 0,
            parallelism_type: 0,
            chroma_format: 1,
            bit_depth_luma: 8,
            bit_depth_chroma: 8,
            avg_frame_rate: 0,
            constant_frame_rate: 0,
            num_temporal_layers: 1,
            temporal_id_nested: true,
            nal_length_size,
            nal_arrays,
        }
    }

    #[cfg(feature = "image-integration")]
    #[test]
    fn hevc_probe_metadata_scans_payload_when_hvcc_lacks_sps() {
        use super::DecodeHeicError;
        use super::isobmff::HevcNalArray;

        let vps_only = test_hvcc(
            vec![HevcNalArray {
                array_completeness: true,
                nal_unit_type: 32,
                nal_units: vec![vec![0x40, 0x01]],
            }],
            4,
        );
        let payload_with_sps = [0, 0, 0, 2, 0x42, 0x01];
        assert!(matches!(
            super::decode_hevc_metadata_from_hvcc_or_payload(&vps_only, &payload_with_sps),
            Err(DecodeHeicError::SpsParseFailed { offset: 4, .. })
        ));

        let payload_without_sps = [0, 0, 0, 2, 0x40, 0x01];
        assert!(matches!(
            super::decode_hevc_metadata_from_hvcc_or_payload(&vps_only, &payload_without_sps),
            Err(DecodeHeicError::MissingSpsNalUnit)
        ));

        let sps_in_hvcc = test_hvcc(
            vec![HevcNalArray {
                array_completeness: true,
                nal_unit_type: 33,
                nal_units: vec![vec![0x42, 0x01]],
            }],
            4,
        );
        assert!(matches!(
            super::decode_hevc_metadata_from_hvcc_or_payload(&sps_in_hvcc, &payload_with_sps),
            Err(DecodeHeicError::SpsParseFailed { offset: 0, .. })
        ));

        assert!(matches!(
            super::decode_hevc_metadata_from_hvcc_or_payload(&vps_only, &[0, 0]),
            Err(DecodeHeicError::TruncatedNalLengthField { .. })
        ));
        assert!(matches!(
            super::decode_hevc_metadata_from_hvcc_or_payload(&vps_only, &[0, 0, 0, 9, 0x42]),
            Err(DecodeHeicError::TruncatedNalUnit { .. })
        ));

        let bad_length_size = test_hvcc(Vec::new(), 0);
        assert!(matches!(
            super::decode_hevc_metadata_from_hvcc_or_payload(&bad_length_size, &payload_with_sps),
            Err(DecodeHeicError::InvalidNalLengthSize { nal_length_size: 0 })
        ));
    }

    #[cfg(all(feature = "avif", feature = "image-integration"))]
    #[test]
    fn av1_sequence_header_bit_depth_reads_coded_depth() {
        // Minimal monochrome reduced-still-picture sequence-header OBUs,
        // preceded by a temporal-delimiter OBU to exercise the OBU scan the
        // layout probe relies on for av1C configOBUs.
        let eight_bit = [0x12, 0x00, 0x0A, 0x04, 0x18, 0x00, 0x00, 0x15];
        let ten_bit = [0x12, 0x00, 0x0A, 0x04, 0x18, 0x00, 0x00, 0x35];
        assert_eq!(super::av1_sequence_header_bit_depth(&eight_bit), Some(8));
        assert_eq!(super::av1_sequence_header_bit_depth(&ten_bit), Some(10));
        assert_eq!(super::av1_sequence_header_bit_depth(&[]), None);
        assert_eq!(super::av1_sequence_header_bit_depth(&[0x12, 0x00]), None);
    }

    #[test]
    fn grid_gap_pixel_matches_plane_canvas_conversion() {
        let reference = super::HeicGridTileReference {
            tile_width: 3,
            tile_height: 2,
            layout: super::HeicPixelLayout::Yuv420,
            bit_depth_luma: 8,
            bit_depth_chroma: 8,
            ycbcr_range: super::YCbCrRange::Limited,
            ycbcr_matrix: super::YCbCrMatrixCoefficients::default(),
            conversion_ycbcr_range: super::YCbCrRange::Limited,
            conversion_ycbcr_matrix: super::YCbCrMatrixCoefficients::default(),
        };
        let gap_pixel =
            super::heic_grid_gap_rgba_pixel(&reference, super::convert_heic_to_rgba8_into)
                .expect("gap pixel conversion should succeed");

        let zero_canvas = super::DecodedHeicImage {
            width: 2,
            height: 2,
            bit_depth_luma: 8,
            bit_depth_chroma: 8,
            layout: super::HeicPixelLayout::Yuv420,
            ycbcr_range: super::YCbCrRange::Limited,
            ycbcr_matrix: super::YCbCrMatrixCoefficients::default(),
            y_plane: super::HeicPlane {
                width: 2,
                height: 2,
                samples: vec![0; 4],
            },
            u_plane: Some(super::HeicPlane {
                width: 1,
                height: 1,
                samples: vec![0],
            }),
            v_plane: Some(super::HeicPlane {
                width: 1,
                height: 1,
                samples: vec![0],
            }),
        };
        let converted =
            super::convert_heic_to_rgba8(&zero_canvas).expect("zero canvas should convert");
        assert_eq!(gap_pixel.as_slice(), &converted[..4]);
        assert_eq!(gap_pixel[3], u8::MAX);

        let descriptor = super::isobmff::HeicGridDescriptor {
            version: 0,
            rows: 1,
            columns: 3,
            output_width: 10,
            output_height: 2,
        };
        assert!(!super::heic_grid_tiles_cover_descriptor(
            &descriptor,
            &reference
        ));
        let covering = super::HeicGridTileReference {
            tile_width: 4,
            ..reference
        };
        assert!(super::heic_grid_tiles_cover_descriptor(
            &descriptor,
            &covering
        ));
    }

    #[test]
    fn unaligned_grid_tile_origin_is_rejected() {
        assert!(
            super::validate_heic_grid_tile_origin_alignment(super::HeicPixelLayout::Yuv420, 99, 0)
                .is_err()
        );
        assert!(
            super::validate_heic_grid_tile_origin_alignment(super::HeicPixelLayout::Yuv420, 0, 99)
                .is_err()
        );
        assert!(
            super::validate_heic_grid_tile_origin_alignment(super::HeicPixelLayout::Yuv420, 98, 98)
                .is_ok()
        );

        assert!(
            super::validate_heic_grid_tile_origin_alignment(super::HeicPixelLayout::Yuv422, 99, 0)
                .is_err()
        );
        assert!(
            super::validate_heic_grid_tile_origin_alignment(super::HeicPixelLayout::Yuv422, 0, 99)
                .is_ok()
        );

        assert!(
            super::validate_heic_grid_tile_origin_alignment(super::HeicPixelLayout::Yuv444, 99, 99)
                .is_ok()
        );
        assert!(
            super::validate_heic_grid_tile_origin_alignment(super::HeicPixelLayout::Yuv400, 99, 99)
                .is_ok()
        );
    }

    fn synthetic_yuv_image(layout: super::HeicPixelLayout) -> super::DecodedHeicImage {
        let width = 8_u32;
        let height = 8_u32;
        let y_samples = (0..width * height)
            .map(|index| (64 + index) as u16)
            .collect();
        let (subsample_x, subsample_y) = super::heic_chroma_subsampling(layout);
        let chroma_width = width.div_ceil(subsample_x);
        let chroma_height = height.div_ceil(subsample_y);
        let mut u_samples = Vec::new();
        let mut v_samples = Vec::new();
        for chroma_y in 0..chroma_height {
            for chroma_x in 0..chroma_width {
                u_samples.push((100 + chroma_x * 12) as u16);
                v_samples.push((96 + chroma_y * 12) as u16);
            }
        }
        super::DecodedHeicImage {
            width,
            height,
            bit_depth_luma: 8,
            bit_depth_chroma: 8,
            layout,
            ycbcr_range: super::YCbCrRange::Full,
            ycbcr_matrix: super::YCbCrMatrixCoefficients {
                matrix_coefficients: 1,
                colour_primaries: 1,
            },
            y_plane: super::HeicPlane {
                width,
                height,
                samples: y_samples,
            },
            u_plane: Some(super::HeicPlane {
                width: chroma_width,
                height: chroma_height,
                samples: u_samples,
            }),
            v_plane: Some(super::HeicPlane {
                width: chroma_width,
                height: chroma_height,
                samples: v_samples,
            }),
        }
    }

    fn synthetic_clean_aperture(
        horizontal_offset: i32,
        vertical_offset: i32,
    ) -> isobmff::ImageCleanApertureProperty {
        isobmff::ImageCleanApertureProperty {
            clean_aperture_width_num: 4,
            clean_aperture_width_den: 1,
            clean_aperture_height_num: 4,
            clean_aperture_height_den: 1,
            horizontal_offset_num: horizontal_offset,
            horizontal_offset_den: 1,
            vertical_offset_num: vertical_offset,
            vertical_offset_den: 1,
        }
    }

    fn rgba8_reference_after_transforms(
        image: &super::DecodedHeicImage,
        transforms: &[isobmff::PrimaryItemTransformProperty],
    ) -> (u32, u32, Vec<u8>) {
        let pixels =
            super::convert_heic_to_rgba8(image).expect("full-frame conversion should succeed");
        super::apply_primary_item_transforms_rgba(image.width, image.height, pixels, transforms)
            .expect("reference RGBA transform should succeed")
    }

    fn rgba8_to_rgb8(pixels: &[u8]) -> Vec<u8> {
        pixels
            .chunks_exact(4)
            .flat_map(|pixel| pixel[..3].iter().copied())
            .collect()
    }

    #[test]
    fn direct_rgb8_matches_final_rgba8_output_with_transforms() {
        let image = synthetic_yuv_image(super::HeicPixelLayout::Yuv420);
        let transforms = [
            isobmff::PrimaryItemTransformProperty::CleanAperture(synthetic_clean_aperture(-1, -1)),
            isobmff::PrimaryItemTransformProperty::Mirror(isobmff::ImageMirrorProperty {
                direction: isobmff::ImageMirrorDirection::Horizontal,
            }),
            isobmff::PrimaryItemTransformProperty::Rotation(isobmff::ImageRotationProperty {
                rotation_ccw_degrees: 90,
            }),
        ];
        let rgba = super::decoded_heic_to_rgba_image(
            image.clone(),
            super::HeicColrOverride::default(),
            &transforms,
            None,
            None,
        )
        .expect("RGBA decode should succeed");
        let direct = super::decoded_heic_to_rgb8_image(
            image,
            super::HeicColrOverride::default(),
            &transforms,
            None,
        )
        .expect("direct RGB8 decode should succeed");
        let super::DecodedRgbaPixels::U8(rgba_pixels) = rgba.pixels else {
            panic!("eight-bit input should produce RGBA8");
        };

        assert_eq!((direct.width, direct.height), (rgba.width, rgba.height));
        assert_eq!(direct.pixels, rgba8_to_rgb8(&rgba_pixels));
    }

    #[test]
    fn direct_rgb8_matches_rgba16_to_rgb8_rounding() {
        let mut image = synthetic_yuv_image(super::HeicPixelLayout::Yuv444);
        image.bit_depth_luma = 10;
        image.bit_depth_chroma = 10;
        for sample in &mut image.y_plane.samples {
            *sample *= 4;
        }
        for sample in image.u_plane.as_mut().expect("U plane").samples.iter_mut() {
            *sample *= 4;
        }
        for sample in image.v_plane.as_mut().expect("V plane").samples.iter_mut() {
            *sample *= 4;
        }
        let transforms = [isobmff::PrimaryItemTransformProperty::Rotation(
            isobmff::ImageRotationProperty {
                rotation_ccw_degrees: 270,
            },
        )];
        let rgba = super::decoded_heic_to_rgba_image(
            image.clone(),
            super::HeicColrOverride::default(),
            &transforms,
            None,
            None,
        )
        .expect("RGBA16 decode should succeed");
        let direct = super::decoded_heic_to_rgb8_image(
            image,
            super::HeicColrOverride::default(),
            &transforms,
            None,
        )
        .expect("direct RGB8 decode should succeed");
        let super::DecodedRgbaPixels::U16(rgba_pixels) = rgba.pixels else {
            panic!("ten-bit input should produce RGBA16");
        };
        let expected: Vec<u8> = rgba_pixels
            .chunks_exact(4)
            .flat_map(|pixel| {
                pixel[..3]
                    .iter()
                    .map(|sample| ((u32::from(*sample) + 128) / 257) as u8)
            })
            .collect();

        assert_eq!((direct.width, direct.height), (rgba.width, rgba.height));
        assert_eq!(direct.pixels, expected);
    }

    fn clean_aperture(
        width: (u32, u32),
        height: (u32, u32),
        horizontal_offset: (i32, u32),
        vertical_offset: (i32, u32),
    ) -> isobmff::ImageCleanApertureProperty {
        isobmff::ImageCleanApertureProperty {
            clean_aperture_width_num: width.0,
            clean_aperture_width_den: width.1,
            clean_aperture_height_num: height.0,
            clean_aperture_height_den: height.1,
            horizontal_offset_num: horizontal_offset.0,
            horizontal_offset_den: horizontal_offset.1,
            vertical_offset_num: vertical_offset.0,
            vertical_offset_den: vertical_offset.1,
        }
    }

    fn bilinear_yuv444_crop(
        image: super::DecodedHeicImage,
        clean_aperture: isobmff::ImageCleanApertureProperty,
    ) -> super::DecodedHeicImage {
        let upsampled = super::chroma_upsampling::upsample_heic_to_yuv444(&image)
            .expect("4:4:4 conversion should succeed");
        super::crop_heic_by_clean_aperture(upsampled, clean_aperture)
            .expect("4:4:4 clap crop should succeed")
    }

    fn rgba8_pixels(image: super::DecodedRgbaImage) -> Vec<u8> {
        match image.pixels {
            super::DecodedRgbaPixels::U8(pixels) => pixels,
            other => panic!("expected RGBA8 pixels, got {other:?}"),
        }
    }

    #[test]
    fn odd_clean_aperture_crop_converts_to_bilinear_yuv444_before_cropping() {
        for layout in [
            super::HeicPixelLayout::Yuv420,
            super::HeicPixelLayout::Yuv422,
        ] {
            let image = synthetic_yuv_image(layout);
            let clean_aperture = synthetic_clean_aperture(-1, -1);
            assert!(!super::heic_clean_aperture_crop_preserves_chroma_phase(
                image.layout,
                image.width,
                image.height,
                clean_aperture
            ));
            let transforms = [isobmff::PrimaryItemTransformProperty::CleanAperture(
                clean_aperture,
            )];
            let expected =
                super::convert_heic_to_rgba8(&bilinear_yuv444_crop(image.clone(), clean_aperture))
                    .expect("cropped conversion should succeed");
            let (_, _, nearest) = rgba8_reference_after_transforms(&image, &transforms);
            assert_ne!(
                expected, nearest,
                "{layout:?} fixture must expose the filter"
            );

            let decoded = super::decoded_heic_to_rgba_image(
                image.clone(),
                super::HeicColrOverride::default(),
                &transforms,
                None,
                None,
            )
            .expect("RGBA decode should succeed");
            assert_eq!((decoded.width, decoded.height), (4, 4));
            assert_eq!(rgba8_pixels(decoded), expected);
            let direct = super::decoded_heic_to_rgb8_image(
                image,
                super::HeicColrOverride::default(),
                &transforms,
                None,
            )
            .expect("RGB8 decode should succeed");
            assert_eq!(direct.pixels, rgba8_to_rgb8(&expected));
        }
    }

    #[test]
    fn grid_tile_odd_clean_aperture_converts_to_bilinear_yuv444_before_cropping() {
        let mut image = synthetic_yuv_image(super::HeicPixelLayout::Yuv420);
        image.ycbcr_range = super::YCbCrRange::Limited;
        let odd = synthetic_clean_aperture(0, -1);
        let tile = super::apply_heic_grid_tile_transforms(
            image.clone(),
            &[isobmff::PrimaryItemTransformProperty::CleanAperture(odd)],
        )
        .expect("tile transforms should succeed");
        assert_eq!(tile.layout, super::HeicPixelLayout::Yuv444);
        assert_eq!(tile, bilinear_yuv444_crop(image.clone(), odd));

        let aligned = synthetic_clean_aperture(0, 0);
        let tile = super::apply_heic_grid_tile_transforms(
            image.clone(),
            &[isobmff::PrimaryItemTransformProperty::CleanAperture(
                aligned,
            )],
        )
        .expect("tile transforms should succeed");
        assert_eq!(
            tile,
            super::crop_heic_by_clean_aperture(image, aligned).expect("crop should succeed")
        );
    }

    #[test]
    fn odd_clean_aperture_crop_converts_with_stream_colour_before_colr_override() {
        let mut image = synthetic_yuv_image(super::HeicPixelLayout::Yuv420);
        image.ycbcr_range = super::YCbCrRange::Limited;
        let clean_aperture = synthetic_clean_aperture(-1, 0);
        let transforms = [isobmff::PrimaryItemTransformProperty::CleanAperture(
            clean_aperture,
        )];
        let colr = super::HeicColrOverride {
            ycbcr_range: Some(super::YCbCrRange::Limited),
            ycbcr_matrix: Some(super::YCbCrMatrixCoefficients {
                matrix_coefficients: 9,
                colour_primaries: 9,
            }),
        };
        let converted = bilinear_yuv444_crop(image.clone(), clean_aperture);
        assert_eq!(converted.ycbcr_range, super::YCbCrRange::Full);
        let mut relabelled = converted.clone();
        colr.apply(&mut relabelled);

        let decoded =
            super::decoded_heic_to_rgba_image(image.clone(), colr, &transforms, None, None)
                .expect("RGBA decode should succeed");
        let expected = super::convert_heic_to_rgba8(&relabelled).expect("conversion");
        assert_eq!(rgba8_pixels(decoded), expected);
        assert_ne!(
            expected,
            super::convert_heic_to_rgba8(&converted).expect("conversion"),
            "the override must apply after the 4:4:4 conversion"
        );

        let mut overridden_first = image;
        colr.apply(&mut overridden_first);
        let mut reconverted = bilinear_yuv444_crop(overridden_first, clean_aperture);
        colr.apply(&mut reconverted);
        assert_ne!(
            expected,
            super::convert_heic_to_rgba8(&reconverted).expect("conversion"),
            "the conversion must use the coded stream colour"
        );
    }

    #[test]
    fn aligned_clean_aperture_before_odd_crop_upsamples_the_cropped_image() {
        let image = synthetic_yuv_image(super::HeicPixelLayout::Yuv420);
        let aligned = clean_aperture((6, 1), (6, 1), (-1, 1), (-1, 1));
        let odd = clean_aperture((5, 1), (5, 1), (1, 2), (1, 2));
        let transforms = [
            isobmff::PrimaryItemTransformProperty::CleanAperture(aligned),
            isobmff::PrimaryItemTransformProperty::CleanAperture(odd),
        ];
        let first = super::crop_heic_by_clean_aperture(image.clone(), aligned)
            .expect("aligned crop should succeed");
        assert_eq!((first.width, first.height), (6, 6));
        let expected = super::convert_heic_to_rgba8(&bilinear_yuv444_crop(first, odd))
            .expect("conversion should succeed");
        let upsampled_first =
            super::crop_heic_by_clean_aperture(bilinear_yuv444_crop(image.clone(), aligned), odd)
                .expect("crop should succeed");
        assert_ne!(
            expected,
            super::convert_heic_to_rgba8(&upsampled_first).expect("conversion"),
            "fixture must expose the clamped edge of the first crop"
        );

        let decoded = super::decoded_heic_to_rgba_image(
            image,
            super::HeicColrOverride::default(),
            &transforms,
            None,
            None,
        )
        .expect("RGBA decode should succeed");
        assert_eq!((decoded.width, decoded.height), (5, 5));
        assert_eq!(rgba8_pixels(decoded), expected);
    }

    #[test]
    fn odd_clean_aperture_crop_crops_auxiliary_alpha_with_colour() {
        let image = synthetic_yuv_image(super::HeicPixelLayout::Yuv420);
        let alpha = super::HeicAuxiliaryAlphaPlane {
            width: image.width,
            height: image.height,
            bit_depth: 8,
            samples: (0..image.width * image.height)
                .map(|index| (index * 3) as u16)
                .collect(),
        };
        let transforms = [
            isobmff::PrimaryItemTransformProperty::CleanAperture(synthetic_clean_aperture(-1, -1)),
            isobmff::PrimaryItemTransformProperty::Mirror(isobmff::ImageMirrorProperty {
                direction: isobmff::ImageMirrorDirection::Horizontal,
            }),
        ];
        let opaque = rgba8_pixels(
            super::decoded_heic_to_rgba_image(
                image.clone(),
                super::HeicColrOverride::default(),
                &transforms,
                None,
                None,
            )
            .expect("opaque decode should succeed"),
        );
        let translucent = rgba8_pixels(
            super::decoded_heic_to_rgba_image(
                image,
                super::HeicColrOverride::default(),
                &transforms,
                Some(&alpha),
                None,
            )
            .expect("alpha decode should succeed"),
        );
        for (index, (opaque, translucent)) in opaque
            .chunks_exact(4)
            .zip(translucent.chunks_exact(4))
            .enumerate()
        {
            let (x, y) = (index % 4, index / 4);
            assert_eq!(opaque[..3], translucent[..3]);
            assert_eq!(usize::from(translucent[3]), ((1 + y) * 8 + 4 - x) * 3);
        }
    }

    fn patterned_yuv_image(
        layout: super::HeicPixelLayout,
        width: u32,
        height: u32,
    ) -> super::DecodedHeicImage {
        let (chroma_width, chroma_height) = super::heic_chroma_dimensions(width, height, layout);
        let plane = |width: u32, height: u32, step: u32| super::HeicPlane {
            width,
            height,
            samples: (0..width * height)
                .map(|index| (16 + (index * step + index / width * 31) % 220) as u16)
                .collect(),
        };
        super::DecodedHeicImage {
            width,
            height,
            bit_depth_luma: 8,
            bit_depth_chroma: 8,
            layout,
            ycbcr_range: super::YCbCrRange::Limited,
            ycbcr_matrix: super::YCbCrMatrixCoefficients {
                matrix_coefficients: 1,
                colour_primaries: 1,
            },
            y_plane: plane(width, height, 7),
            u_plane: Some(plane(chroma_width, chroma_height, 53)),
            v_plane: Some(plane(chroma_width, chroma_height, 97)),
        }
    }

    fn rotation(degrees: u16) -> isobmff::PrimaryItemTransformProperty {
        isobmff::PrimaryItemTransformProperty::Rotation(isobmff::ImageRotationProperty {
            rotation_ccw_degrees: degrees,
        })
    }

    fn mirror(direction: isobmff::ImageMirrorDirection) -> isobmff::PrimaryItemTransformProperty {
        isobmff::PrimaryItemTransformProperty::Mirror(isobmff::ImageMirrorProperty { direction })
    }

    fn upsampled(image: &super::DecodedHeicImage) -> super::DecodedHeicImage {
        super::chroma_upsampling::upsample_heic_to_yuv444(image)
            .expect("4:4:4 conversion should succeed")
    }

    fn assert_rgba8_and_rgb8_decode(
        image: &super::DecodedHeicImage,
        transforms: &[isobmff::PrimaryItemTransformProperty],
        expected: &(u32, u32, Vec<u8>),
        context: &str,
    ) {
        let decoded = super::decoded_heic_to_rgba_image(
            image.clone(),
            super::HeicColrOverride::default(),
            transforms,
            None,
            None,
        )
        .expect("RGBA decode should succeed");
        assert_eq!((decoded.width, decoded.height), (expected.0, expected.1));
        assert_eq!(rgba8_pixels(decoded), expected.2, "RGBA {context}");
        let direct = super::decoded_heic_to_rgb8_image(
            image.clone(),
            super::HeicColrOverride::default(),
            transforms,
            None,
        )
        .expect("RGB8 decode should succeed");
        assert_eq!((direct.width, direct.height), (expected.0, expected.1));
        assert_eq!(direct.pixels, rgba8_to_rgb8(&expected.2), "RGB8 {context}");
    }

    #[test]
    fn odd_rotations_and_mirrors_convert_to_bilinear_yuv444_like_libheif() {
        use super::HeicPixelLayout::{Yuv420, Yuv422};
        use isobmff::ImageMirrorDirection::{Horizontal, Vertical};
        for (layout, width, height, transform, converts) in [
            (Yuv420, 7, 6, rotation(90), true),
            (Yuv420, 6, 7, rotation(90), false),
            (Yuv420, 7, 6, rotation(180), true),
            (Yuv420, 6, 7, rotation(270), true),
            (Yuv420, 7, 6, rotation(270), false),
            (Yuv420, 7, 6, mirror(Vertical), true),
            (Yuv420, 6, 7, mirror(Horizontal), true),
            (Yuv420, 6, 6, mirror(Horizontal), false),
            (Yuv422, 6, 6, rotation(90), true),
            (Yuv422, 6, 7, rotation(180), true),
            (Yuv422, 7, 6, mirror(Horizontal), true),
            (Yuv422, 7, 6, mirror(Vertical), false),
        ] {
            let context = format!("{layout:?} {width}x{height} {transform:?}");
            let image = patterned_yuv_image(layout, width, height);
            let transforms = [transform];
            let nearest = rgba8_reference_after_transforms(&image, &transforms);
            let expected = if converts {
                let expected = rgba8_reference_after_transforms(&upsampled(&image), &transforms);
                assert_ne!(expected.2, nearest.2, "{context} must expose the filter");
                expected
            } else {
                nearest
            };
            assert_rgba8_and_rgb8_decode(&image, &transforms, &expected, &context);
        }
    }

    #[test]
    fn odd_width_half_turn_of_yuv422_rotates_the_subsampled_planes() {
        let image = patterned_yuv_image(super::HeicPixelLayout::Yuv422, 7, 6);
        let transforms = [rotation(180)];
        let reversed = |plane: &super::HeicPlane| super::HeicPlane {
            samples: plane.samples.iter().rev().copied().collect(),
            ..plane.clone()
        };
        let rotated = super::DecodedHeicImage {
            y_plane: reversed(&image.y_plane),
            u_plane: image.u_plane.as_ref().map(reversed),
            v_plane: image.v_plane.as_ref().map(reversed),
            ..image.clone()
        };
        let expected = (
            7,
            6,
            super::convert_heic_to_rgba8(&rotated).expect("conversion should succeed"),
        );
        assert_ne!(
            expected.2,
            rgba8_reference_after_transforms(&image, &transforms).2,
            "the half turn must move chroma by half a sample"
        );
        assert_rgba8_and_rgb8_decode(&image, &transforms, &expected, "4:2:2 half turn");
    }

    #[test]
    fn transforms_before_the_conversion_apply_to_the_subsampled_planes() {
        let image = patterned_yuv_image(super::HeicPixelLayout::Yuv420, 6, 7);
        let transforms = [
            rotation(90),
            mirror(isobmff::ImageMirrorDirection::Vertical),
        ];
        let expected = rgba8_reference_after_transforms(&upsampled(&image), &transforms);
        assert_rgba8_and_rgb8_decode(&image, &transforms, &expected, "turn then mirror");

        let image = patterned_yuv_image(super::HeicPixelLayout::Yuv420, 8, 8);
        let aligned = clean_aperture((5, 1), (8, 1), (1, 2), (0, 1));
        let transforms = [
            isobmff::PrimaryItemTransformProperty::CleanAperture(aligned),
            rotation(90),
        ];
        let cropped = super::crop_heic_by_clean_aperture(image.clone(), aligned)
            .expect("crop should succeed");
        let expected = rgba8_reference_after_transforms(&upsampled(&cropped), &transforms[1..]);
        assert_ne!(
            expected.2,
            rgba8_reference_after_transforms(&upsampled(&image), &transforms).2,
            "the aligned crop must precede the conversion"
        );
        assert_rgba8_and_rgb8_decode(&image, &transforms, &expected, "crop then turn");
    }

    #[test]
    fn odd_rotation_converts_with_stream_colour_before_colr_override() {
        let image = patterned_yuv_image(super::HeicPixelLayout::Yuv420, 7, 6);
        let transforms = [rotation(90)];
        let colr = super::HeicColrOverride {
            ycbcr_range: Some(super::YCbCrRange::Limited),
            ycbcr_matrix: Some(super::YCbCrMatrixCoefficients {
                matrix_coefficients: 9,
                colour_primaries: 9,
            }),
        };
        let mut relabelled = upsampled(&image);
        colr.apply(&mut relabelled);
        let expected = rgba8_reference_after_transforms(&relabelled, &transforms).2;
        let decoded =
            super::decoded_heic_to_rgba_image(image.clone(), colr, &transforms, None, None)
                .expect("RGBA decode should succeed");
        assert_eq!(rgba8_pixels(decoded), expected);

        let mut overridden_first = image;
        colr.apply(&mut overridden_first);
        let mut reconverted = upsampled(&overridden_first);
        colr.apply(&mut reconverted);
        assert_ne!(
            expected,
            rgba8_reference_after_transforms(&reconverted, &transforms).2,
            "the conversion must use the coded stream colour"
        );
    }

    #[test]
    fn odd_rotation_reorients_auxiliary_alpha_with_colour() {
        let image = patterned_yuv_image(super::HeicPixelLayout::Yuv420, 7, 6);
        let alpha = super::HeicAuxiliaryAlphaPlane {
            width: 7,
            height: 6,
            bit_depth: 8,
            samples: (0..42).map(|index| index * 5).collect(),
        };
        let transforms = [
            rotation(90),
            mirror(isobmff::ImageMirrorDirection::Horizontal),
        ];
        let decode = |alpha| {
            rgba8_pixels(
                super::decoded_heic_to_rgba_image(
                    image.clone(),
                    super::HeicColrOverride::default(),
                    &transforms,
                    alpha,
                    None,
                )
                .expect("decode should succeed"),
            )
        };
        let opaque = decode(None);
        let translucent = decode(Some(&alpha));
        let alpha_rgba = alpha
            .samples
            .iter()
            .flat_map(|&sample| [sample as u8; 4])
            .collect();
        let (_, _, expected_alpha) =
            super::apply_primary_item_transforms_rgba(7, 6, alpha_rgba, &transforms)
                .expect("alpha transform should succeed");
        assert_eq!(
            opaque,
            rgba8_reference_after_transforms(&upsampled(&image), &transforms).2
        );
        for ((opaque, translucent), expected_alpha) in opaque
            .chunks_exact(4)
            .zip(translucent.chunks_exact(4))
            .zip(expected_alpha.chunks_exact(4))
        {
            assert_eq!(opaque[..3], translucent[..3]);
            assert_eq!(translucent[3], expected_alpha[3]);
        }
    }

    #[cfg(feature = "image-integration")]
    #[test]
    fn odd_rotation_slice_decodes_match_owned_decodes() {
        let image = patterned_yuv_image(super::HeicPixelLayout::Yuv420, 7, 6);
        let transforms = [rotation(180)];
        let owned = rgba8_pixels(
            super::decoded_heic_to_rgba_image(
                image.clone(),
                super::HeicColrOverride::default(),
                &transforms,
                None,
                None,
            )
            .expect("owned decode should succeed"),
        );
        assert_eq!(
            owned,
            rgba8_reference_after_transforms(&upsampled(&image), &transforms).2
        );
        let mut out = vec![0_u8; owned.len()];
        super::decoded_heic_to_rgba8_slice(
            image.clone(),
            super::HeicColrOverride::default(),
            &transforms,
            None,
            &mut out,
        )
        .expect("RGBA8 slice decode should succeed");
        assert_eq!(out, owned);

        let image16 = super::DecodedHeicImage {
            bit_depth_luma: 10,
            bit_depth_chroma: 10,
            ..image
        };
        let owned16 = match super::decoded_heic_to_rgba_image(
            image16.clone(),
            super::HeicColrOverride::default(),
            &transforms,
            None,
            None,
        )
        .expect("owned RGBA16 decode should succeed")
        .pixels
        {
            super::DecodedRgbaPixels::U16(pixels) => pixels,
            other => panic!("expected RGBA16 pixels, got {other:?}"),
        };
        let mut bytes = vec![0_u8; owned16.len() * 2];
        super::decoded_heic_to_rgba16_native_endian_bytes(
            image16,
            super::HeicColrOverride::default(),
            &transforms,
            None,
            &mut bytes,
        )
        .expect("RGBA16 slice decode should succeed");
        let decoded16: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_ne_bytes([pair[0], pair[1]]))
            .collect();
        assert_eq!(decoded16, owned16);
    }

    fn avif_image(image: &super::DecodedHeicImage) -> super::DecodedAvifImage {
        let bit_depth = image.bit_depth_luma;
        let plane = |plane: &super::HeicPlane| super::AvifPlane {
            width: plane.width,
            height: plane.height,
            samples: if bit_depth <= 8 {
                super::AvifPlaneSamples::U8(
                    plane.samples.iter().map(|&sample| sample as u8).collect(),
                )
            } else {
                super::AvifPlaneSamples::U16(plane.samples.clone())
            },
        };
        super::DecodedAvifImage {
            width: image.width,
            height: image.height,
            bit_depth,
            layout: match image.layout {
                super::HeicPixelLayout::Yuv400 => super::AvifPixelLayout::Yuv400,
                super::HeicPixelLayout::Yuv420 => super::AvifPixelLayout::Yuv420,
                super::HeicPixelLayout::Yuv422 => super::AvifPixelLayout::Yuv422,
                super::HeicPixelLayout::Yuv444 => super::AvifPixelLayout::Yuv444,
            },
            ycbcr_range: image.ycbcr_range,
            ycbcr_matrix: image.ycbcr_matrix,
            y_plane: plane(&image.y_plane),
            u_plane: image.u_plane.as_ref().map(plane),
            v_plane: image.v_plane.as_ref().map(plane),
            alpha_plane: None,
        }
    }

    fn bt2020_full_range_colr() -> super::HeicColrOverride {
        super::HeicColrOverride {
            ycbcr_range: Some(super::YCbCrRange::Full),
            ycbcr_matrix: Some(super::YCbCrMatrixCoefficients {
                matrix_coefficients: 9,
                colour_primaries: 9,
            }),
        }
    }

    #[test]
    fn avif_transforms_follow_the_libheif_yuv_conversion_of_heic() {
        use super::HeicPixelLayout::{Yuv420, Yuv422};
        use isobmff::ImageMirrorDirection::Horizontal;
        let odd_crop =
            isobmff::PrimaryItemTransformProperty::CleanAperture(synthetic_clean_aperture(-1, -1));
        let odd_left_crop =
            isobmff::PrimaryItemTransformProperty::CleanAperture(synthetic_clean_aperture(-1, 0));
        let aligned_crop =
            isobmff::PrimaryItemTransformProperty::CleanAperture(synthetic_clean_aperture(0, 0));
        let colr = bt2020_full_range_colr();
        for bit_depth in [8, 10] {
            for (layout, width, height, transform, matches_rgba_transforms) in [
                (Yuv420, 8, 8, odd_crop, false),
                (Yuv422, 8, 8, odd_left_crop, false),
                (Yuv420, 7, 6, rotation(90), false),
                (Yuv420, 6, 7, mirror(Horizontal), false),
                (Yuv422, 6, 6, rotation(270), false),
                (Yuv422, 7, 6, rotation(180), false),
                (Yuv420, 8, 8, aligned_crop, true),
                (Yuv420, 7, 6, rotation(270), true),
            ] {
                let context = format!("{bit_depth}-bit {layout:?} {width}x{height} {transform:?}");
                let image = super::DecodedHeicImage {
                    bit_depth_luma: bit_depth,
                    bit_depth_chroma: bit_depth,
                    ..patterned_yuv_image(layout, width, height)
                };
                let transforms = [transform];
                let heic =
                    super::decoded_heic_to_rgba_image(image.clone(), colr, &transforms, None, None)
                        .expect("HEIC decode should succeed");
                let avif =
                    super::decoded_avif_to_rgba_image(avif_image(&image), colr, &transforms, None)
                        .expect("AVIF decode should succeed");
                assert_eq!(avif, heic, "{context}");

                let mut relabelled = avif_image(&image);
                colr.apply_to_avif(&mut relabelled);
                let nearest = super::decoded_avif_to_rgba_image(
                    relabelled,
                    super::HeicColrOverride::default(),
                    &[],
                    None,
                )
                .expect("untransformed AVIF decode should succeed");
                let nearest = match nearest.pixels {
                    super::DecodedRgbaPixels::U8(pixels) => super::DecodedRgbaPixels::U8(
                        super::apply_primary_item_transforms_rgba(
                            width,
                            height,
                            pixels,
                            &transforms,
                        )
                        .expect("RGBA transform should succeed")
                        .2,
                    ),
                    super::DecodedRgbaPixels::U16(pixels) => super::DecodedRgbaPixels::U16(
                        super::apply_primary_item_transforms_rgba(
                            width,
                            height,
                            pixels,
                            &transforms,
                        )
                        .expect("RGBA transform should succeed")
                        .2,
                    ),
                };
                assert_eq!(avif.pixels == nearest, matches_rgba_transforms, "{context}");
            }
        }
    }

    #[cfg(feature = "image-integration")]
    #[test]
    fn avif_converting_transform_slice_decodes_match_owned_decodes() {
        let transforms = [
            rotation(90),
            mirror(isobmff::ImageMirrorDirection::Horizontal),
        ];
        let colr = bt2020_full_range_colr();
        for bit_depth in [8_u8, 10] {
            let image = super::DecodedHeicImage {
                bit_depth_luma: bit_depth,
                bit_depth_chroma: bit_depth,
                ..patterned_yuv_image(super::HeicPixelLayout::Yuv420, 7, 6)
            };
            let alpha = super::HeicAuxiliaryAlphaPlane {
                width: 7,
                height: 6,
                bit_depth,
                samples: (0..42).map(|index| index * 5).collect(),
            };
            let mut avif = avif_image(&image);
            avif.alpha_plane = Some(super::AvifAuxiliaryAlphaPlane {
                width: 7,
                height: 6,
                bit_depth,
                samples: avif_image(&super::DecodedHeicImage {
                    y_plane: super::HeicPlane {
                        width: 7,
                        height: 6,
                        samples: alpha.samples.clone(),
                    },
                    ..image.clone()
                })
                .y_plane
                .samples,
            });
            let owned = super::decoded_avif_to_rgba_image(avif.clone(), colr, &transforms, None)
                .expect("owned AVIF decode should succeed");
            assert_eq!(
                owned,
                super::decoded_heic_to_rgba_image(image, colr, &transforms, Some(&alpha), None)
                    .expect("HEIC decode should succeed"),
                "{bit_depth}-bit"
            );
            match owned.pixels {
                super::DecodedRgbaPixels::U8(pixels) => {
                    let mut out = vec![0_u8; pixels.len()];
                    super::decoded_avif_to_rgba8_slice(avif, colr, &transforms, &mut out)
                        .expect("RGBA8 slice decode should succeed");
                    assert_eq!(out, pixels);
                }
                super::DecodedRgbaPixels::U16(pixels) => {
                    let mut bytes = vec![0_u8; pixels.len() * 2];
                    super::decoded_avif_to_rgba16_native_endian_bytes(
                        avif,
                        colr,
                        &transforms,
                        &mut bytes,
                    )
                    .expect("RGBA16 slice decode should succeed");
                    let decoded: Vec<u16> = bytes
                        .chunks_exact(2)
                        .map(|pair| u16::from_ne_bytes([pair[0], pair[1]]))
                        .collect();
                    assert_eq!(decoded, pixels);
                }
            }
        }
    }

    #[test]
    fn avif_plane_samples_must_match_the_bit_depth_to_widen() {
        assert_eq!(
            super::avif_samples_into_u16(super::AvifPlaneSamples::U8(vec![0, 7, 255]), 8, "Y")
                .expect("8-bit samples should widen"),
            [0, 7, 255]
        );
        assert_eq!(
            super::avif_samples_into_u16(super::AvifPlaneSamples::U16(vec![0, 1023]), 10, "Y")
                .expect("10-bit samples should pass through"),
            [0, 1023]
        );
        for (samples, bit_depth) in [
            (super::AvifPlaneSamples::U8(vec![1]), 10),
            (super::AvifPlaneSamples::U16(vec![1]), 8),
        ] {
            assert!(matches!(
                super::avif_samples_into_u16(samples, bit_depth, "U"),
                Err(super::DecodeError::AvifDecode(
                    super::DecodeAvifError::PlaneSampleTypeMismatch { plane: "U", .. }
                ))
            ));
        }
    }

    #[test]
    fn chroma_aligned_clean_aperture_yuv_crop_matches_rgba_transform_path() {
        let image = synthetic_yuv_image(super::HeicPixelLayout::Yuv420);
        let clean_aperture = synthetic_clean_aperture(0, 0);
        assert!(super::heic_clean_aperture_crop_preserves_chroma_phase(
            image.layout,
            image.width,
            image.height,
            clean_aperture
        ));

        let transforms = [isobmff::PrimaryItemTransformProperty::CleanAperture(
            clean_aperture,
        )];
        let (_, _, reference_pixels) = rgba8_reference_after_transforms(&image, &transforms);

        let decoded = super::decoded_heic_to_rgba_image(
            image,
            super::HeicColrOverride::default(),
            &transforms,
            None,
            None,
        )
        .expect("decode should succeed");
        assert_eq!((decoded.width, decoded.height), (4, 4));
        assert_eq!(
            decoded.pixels,
            super::DecodedRgbaPixels::U8(reference_pixels)
        );
    }

    #[test]
    fn clean_aperture_chroma_phase_guard_mirrors_libheif_conditions() {
        let odd_left = synthetic_clean_aperture(-1, 0);
        let odd_top = synthetic_clean_aperture(0, -1);
        let aligned = synthetic_clean_aperture(0, 0);

        let yuv420 = synthetic_yuv_image(super::HeicPixelLayout::Yuv420);
        assert!(!super::heic_clean_aperture_crop_preserves_chroma_phase(
            yuv420.layout,
            yuv420.width,
            yuv420.height,
            odd_left
        ));
        assert!(!super::heic_clean_aperture_crop_preserves_chroma_phase(
            yuv420.layout,
            yuv420.width,
            yuv420.height,
            odd_top
        ));
        assert!(super::heic_clean_aperture_crop_preserves_chroma_phase(
            yuv420.layout,
            yuv420.width,
            yuv420.height,
            aligned
        ));

        let yuv422 = synthetic_yuv_image(super::HeicPixelLayout::Yuv422);
        assert!(!super::heic_clean_aperture_crop_preserves_chroma_phase(
            yuv422.layout,
            yuv422.width,
            yuv422.height,
            odd_left
        ));
        assert!(super::heic_clean_aperture_crop_preserves_chroma_phase(
            yuv422.layout,
            yuv422.width,
            yuv422.height,
            odd_top
        ));

        let yuv444 = synthetic_yuv_image(super::HeicPixelLayout::Yuv444);
        assert!(super::heic_clean_aperture_crop_preserves_chroma_phase(
            yuv444.layout,
            yuv444.width,
            yuv444.height,
            odd_left
        ));
        assert!(super::heic_clean_aperture_crop_preserves_chroma_phase(
            yuv444.layout,
            yuv444.width,
            yuv444.height,
            odd_top
        ));
    }

    #[test]
    fn odd_clean_aperture_crop_spanning_many_bands_matches_whole_image_conversion() {
        let (width, height) = (1031_u32, 700_u32);
        let layout = super::HeicPixelLayout::Yuv420;
        let (chroma_width, chroma_height) = super::heic_chroma_dimensions(width, height, layout);
        let plane = |width: u32, height: u32, step: u32| super::HeicPlane {
            width,
            height,
            samples: (0..width * height)
                .map(|index| (16 + (index * step + index / width * 31) % 220) as u16)
                .collect(),
        };
        let image = super::DecodedHeicImage {
            width,
            height,
            bit_depth_luma: 8,
            bit_depth_chroma: 8,
            layout,
            ycbcr_range: super::YCbCrRange::Limited,
            ycbcr_matrix: super::YCbCrMatrixCoefficients {
                matrix_coefficients: 1,
                colour_primaries: 1,
            },
            y_plane: plane(width, height, 7),
            u_plane: Some(plane(chroma_width, chroma_height, 53)),
            v_plane: Some(plane(chroma_width, chroma_height, 97)),
        };
        let alpha = super::HeicAuxiliaryAlphaPlane {
            width,
            height,
            bit_depth: 8,
            samples: (0..width * height)
                .map(|index| (index * 13 % 256) as u16)
                .collect(),
        };
        let (crop_width, crop_height) = (1027_u32, 698_u32);
        let clean_aperture = isobmff::ImageCleanApertureProperty {
            clean_aperture_width_num: crop_width,
            clean_aperture_width_den: 1,
            clean_aperture_height_num: crop_height,
            clean_aperture_height_den: 1,
            horizontal_offset_num: -1,
            horizontal_offset_den: 1,
            vertical_offset_num: 0,
            vertical_offset_den: 1,
        };
        assert!(!super::heic_clean_aperture_crop_preserves_chroma_phase(
            layout,
            width,
            height,
            clean_aperture
        ));
        assert!(super::HEIC_YUV444_BAND_PIXELS / crop_width < crop_height / 2);
        let rotation =
            isobmff::PrimaryItemTransformProperty::Rotation(isobmff::ImageRotationProperty {
                rotation_ccw_degrees: 90,
            });
        let transforms = [
            isobmff::PrimaryItemTransformProperty::CleanAperture(clean_aperture),
            rotation,
        ];

        let cropped = bilinear_yuv444_crop(image.clone(), clean_aperture);
        assert_eq!((cropped.width, cropped.height), (crop_width, crop_height));
        let mut pixels = super::convert_heic_to_rgba8(&cropped).expect("conversion");
        let source_alpha = &alpha.samples;
        let cropped_alpha = super::HeicAuxiliaryAlphaPlane {
            width: crop_width,
            height: crop_height,
            bit_depth: 8,
            samples: (1..=crop_height)
                .flat_map(|y| (1..=crop_width).map(move |x| source_alpha[(y * width + x) as usize]))
                .collect(),
        };
        super::apply_auxiliary_alpha_to_rgba8(&mut pixels, crop_width, crop_height, &cropped_alpha)
            .expect("alpha");
        let (_, _, expected) =
            super::apply_primary_item_transforms_rgba(crop_width, crop_height, pixels, &[rotation])
                .expect("rotation");

        let decoded = super::decoded_heic_to_rgba_image(
            image.clone(),
            super::HeicColrOverride::default(),
            &transforms,
            Some(&alpha),
            None,
        )
        .expect("RGBA decode should succeed");
        assert_eq!((decoded.width, decoded.height), (crop_height, crop_width));
        assert!(rgba8_pixels(decoded) == expected);
        let direct = super::decoded_heic_to_rgb8_image(
            image.clone(),
            super::HeicColrOverride::default(),
            &transforms,
            None,
        )
        .expect("RGB8 decode should succeed");
        assert!(direct.pixels == rgba8_to_rgb8(&expected));
        #[cfg(feature = "image-integration")]
        {
            let mut out = vec![0_u8; expected.len()];
            super::decoded_heic_to_rgba8_slice(
                image,
                super::HeicColrOverride::default(),
                &transforms,
                Some(&alpha),
                &mut out,
            )
            .expect("slice decode should succeed");
            assert!(out == expected);
        }
    }

    #[cfg(feature = "image-integration")]
    #[test]
    fn odd_clean_aperture_slice_decode_matches_bilinear_yuv444_crop() {
        let image = synthetic_yuv_image(super::HeicPixelLayout::Yuv420);
        let clean_aperture = synthetic_clean_aperture(-1, -1);
        let transforms = [isobmff::PrimaryItemTransformProperty::CleanAperture(
            clean_aperture,
        )];
        let reference_pixels =
            super::convert_heic_to_rgba8(&bilinear_yuv444_crop(image.clone(), clean_aperture))
                .expect("cropped conversion should succeed");

        let mut out = vec![0_u8; reference_pixels.len()];
        super::decoded_heic_to_rgba8_slice(
            image,
            super::HeicColrOverride::default(),
            &transforms,
            None,
            &mut out,
        )
        .expect("slice decode should succeed");
        assert_eq!(out, reference_pixels);
    }

    #[cfg(feature = "image-integration")]
    #[test]
    fn transformed_alpha_rgba16_byte_output_matches_owned_path_when_unaligned() {
        let mut image = synthetic_yuv_image(super::HeicPixelLayout::Yuv420);
        image.bit_depth_luma = 10;
        image.bit_depth_chroma = 10;
        let alpha = super::HeicAuxiliaryAlphaPlane {
            width: image.width,
            height: image.height,
            bit_depth: 10,
            samples: (0..image.width * image.height)
                .map(|index| ((index * 13) % 1024) as u16)
                .collect(),
        };
        let transforms = [
            isobmff::PrimaryItemTransformProperty::CleanAperture(synthetic_clean_aperture(-1, -1)),
            isobmff::PrimaryItemTransformProperty::Mirror(isobmff::ImageMirrorProperty {
                direction: isobmff::ImageMirrorDirection::Horizontal,
            }),
            isobmff::PrimaryItemTransformProperty::Rotation(isobmff::ImageRotationProperty {
                rotation_ccw_degrees: 90,
            }),
        ];

        let owned = super::decoded_heic_to_rgba_image(
            image.clone(),
            super::HeicColrOverride::default(),
            &transforms,
            Some(&alpha),
            None,
        )
        .expect("owned transformed decode should succeed");
        let expected = match owned.pixels {
            super::DecodedRgbaPixels::U16(pixels) => pixels,
            other => panic!("expected RGBA16 pixels, got {other:?}"),
        };

        let mut storage = vec![0_u8; expected.len() * 2 + 1];
        let unaligned = &mut storage[1..];
        super::decoded_heic_to_rgba16_native_endian_bytes(
            image,
            super::HeicColrOverride::default(),
            &transforms,
            Some(&alpha),
            unaligned,
        )
        .expect("unaligned direct byte decode should succeed");
        let actual: Vec<u16> = unaligned
            .chunks_exact(2)
            .map(|chunk| u16::from_ne_bytes([chunk[0], chunk[1]]))
            .collect();
        assert_eq!(actual, expected);
    }

    #[cfg(feature = "image-integration")]
    #[test]
    fn identity_alpha_float_matrix_slice_paths_match_owned_output() {
        let mut image8 = synthetic_yuv_image(super::HeicPixelLayout::Yuv422);
        image8.ycbcr_range = super::YCbCrRange::Limited;
        let alpha8 = super::HeicAuxiliaryAlphaPlane {
            width: image8.width,
            height: image8.height,
            bit_depth: 8,
            samples: (0..image8.width * image8.height)
                .map(|index| ((index * 29) & 255) as u16)
                .collect(),
        };
        let owned8 = super::decoded_heic_to_rgba_image(
            image8.clone(),
            super::HeicColrOverride::default(),
            &[],
            Some(&alpha8),
            None,
        )
        .expect("owned RGBA8 alpha conversion should succeed");
        let expected8 = match owned8.pixels {
            super::DecodedRgbaPixels::U8(pixels) => pixels,
            other => panic!("expected RGBA8 pixels, got {other:?}"),
        };
        let mut actual8 = vec![0_u8; expected8.len()];
        super::decoded_heic_to_rgba8_slice(
            image8,
            super::HeicColrOverride::default(),
            &[],
            Some(&alpha8),
            &mut actual8,
        )
        .expect("identity RGBA8 alpha slice conversion should succeed");
        assert_eq!(actual8, expected8);

        let mut image16 = synthetic_yuv_image(super::HeicPixelLayout::Yuv420);
        image16.bit_depth_luma = 10;
        image16.bit_depth_chroma = 10;
        for sample in &mut image16.y_plane.samples {
            *sample *= 4;
        }
        for sample in image16
            .u_plane
            .as_mut()
            .expect("U plane")
            .samples
            .iter_mut()
        {
            *sample *= 4;
        }
        for sample in image16
            .v_plane
            .as_mut()
            .expect("V plane")
            .samples
            .iter_mut()
        {
            *sample *= 4;
        }
        let alpha16 = super::HeicAuxiliaryAlphaPlane {
            width: image16.width,
            height: image16.height,
            bit_depth: 10,
            samples: (0..image16.width * image16.height)
                .map(|index| ((index * 37) & 1023) as u16)
                .collect(),
        };
        let owned16 = super::decoded_heic_to_rgba_image(
            image16.clone(),
            super::HeicColrOverride::default(),
            &[],
            Some(&alpha16),
            None,
        )
        .expect("owned RGBA16 alpha conversion should succeed");
        let expected16 = match owned16.pixels {
            super::DecodedRgbaPixels::U16(pixels) => pixels,
            other => panic!("expected RGBA16 pixels, got {other:?}"),
        };
        let mut actual16 = vec![0_u16; expected16.len()];
        // SAFETY: the byte view spans the initialized u16 allocation exactly;
        // the production API writes native-endian u16 bytes.
        let actual16_bytes = unsafe {
            std::slice::from_raw_parts_mut(
                actual16.as_mut_ptr().cast::<u8>(),
                actual16.len() * std::mem::size_of::<u16>(),
            )
        };
        super::decoded_heic_to_rgba16_native_endian_bytes(
            image16,
            super::HeicColrOverride::default(),
            &[],
            Some(&alpha16),
            actual16_bytes,
        )
        .expect("identity RGBA16 alpha byte conversion should succeed");
        assert_eq!(actual16, expected16);
    }

    #[cfg(feature = "image-integration")]
    #[test]
    fn transformed_avif_rgba16_byte_output_matches_owned_path() {
        let width = 3;
        let height = 2;
        let decoded = super::DecodedAvifImage {
            width,
            height,
            bit_depth: 10,
            layout: super::AvifPixelLayout::Yuv400,
            ycbcr_range: super::YCbCrRange::Full,
            ycbcr_matrix: super::YCbCrMatrixCoefficients {
                matrix_coefficients: 1,
                colour_primaries: 1,
            },
            y_plane: super::AvifPlane {
                width,
                height,
                samples: super::AvifPlaneSamples::U16(vec![64, 128, 256, 512, 768, 960]),
            },
            u_plane: None,
            v_plane: None,
            alpha_plane: Some(super::AvifAuxiliaryAlphaPlane {
                width,
                height,
                bit_depth: 10,
                samples: super::AvifPlaneSamples::U16(vec![0, 100, 200, 400, 800, 1023]),
            }),
        };
        let transforms = [
            isobmff::PrimaryItemTransformProperty::Mirror(isobmff::ImageMirrorProperty {
                direction: isobmff::ImageMirrorDirection::Vertical,
            }),
            isobmff::PrimaryItemTransformProperty::Rotation(isobmff::ImageRotationProperty {
                rotation_ccw_degrees: 270,
            }),
        ];
        let owned = super::decoded_avif_to_rgba_image(
            decoded.clone(),
            super::HeicColrOverride::default(),
            &transforms,
            None,
        )
        .expect("owned AVIF conversion should succeed");
        let expected = match owned.pixels {
            super::DecodedRgbaPixels::U16(pixels) => pixels,
            other => panic!("expected RGBA16 pixels, got {other:?}"),
        };

        let mut bytes = vec![0_u8; expected.len() * 2];
        super::decoded_avif_to_rgba16_native_endian_bytes(
            decoded,
            super::HeicColrOverride::default(),
            &transforms,
            &mut bytes,
        )
        .expect("direct AVIF byte conversion should succeed");
        let actual: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|chunk| u16::from_ne_bytes([chunk[0], chunk[1]]))
            .collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn bt709_family_profiles_are_srgb_identity_in_qcms() {
        for transfer in [1u16, 6, 14, 15] {
            let icc = synthesize_nclx_icc(1, transfer, 1).expect("expected synthesized ICC");
            for v in [0u8, 32, 64, 128, 192, 224, 255] {
                let out = qcms_through_to_srgb(&icc, [v, v, v]);
                for channel in out {
                    assert!(
                        channel.abs_diff(v) <= 1,
                        "transfer {transfer}: gray {v} rendered as {out:?}; \
                         709-family profiles must be sRGB no-ops"
                    );
                }
            }
        }
    }

    #[test]
    fn display_p3_profile_expands_red_and_keeps_grays_neutral_in_qcms() {
        let icc = synthesize_nclx_icc(12, 13, 1).expect("expected synthesized ICC");

        let red = qcms_through_to_srgb(&icc, [200, 0, 0]);
        assert!(
            (210..=228).contains(&red[0]) && red[1] <= 3 && red[2] <= 3,
            "P3 (200,0,0) rendered as {red:?}"
        );

        let gray = qcms_through_to_srgb(&icc, [128, 128, 128]);
        for channel in gray {
            assert!(
                channel.abs_diff(128) <= 1,
                "P3 gray must stay neutral, got {gray:?}"
            );
        }
    }

    #[test]
    fn pq_profile_is_not_an_srgb_identity_in_qcms() {
        let icc = synthesize_nclx_icc(9, 16, 9).expect("expected synthesized ICC");
        let out = qcms_through_to_srgb(&icc, [128, 128, 128]);
        assert!(
            out[0].abs_diff(128) > 50,
            "PQ gray 128 rendered as {out:?}; the PQ curve must be honoured, not aliased"
        );
    }

    #[test]
    fn all_synthesized_profiles_parse_and_transform_in_qcms() {
        let mut checked = 0;
        for primaries in [1u16, 4, 5, 6, 7, 8, 9, 10, 11, 12, 22] {
            for transfer in [1u16, 4, 5, 6, 7, 8, 13, 14, 15, 16, 18] {
                let Some(icc) = synthesize_nclx_icc(primaries, transfer, 1) else {
                    continue;
                };
                let profile = qcms::Profile::new_from_slice(&icc, false).unwrap_or_else(|| {
                    panic!("qcms rejected synthesized ICC for primaries {primaries} transfer {transfer}")
                });
                assert!(
                    qcms::Transform::new(
                        &profile,
                        &qcms::Profile::new_sRGB(),
                        qcms::DataType::RGB8,
                        qcms::Intent::Perceptual,
                    )
                    .is_some(),
                    "qcms could not build a transform for primaries {primaries} transfer {transfer}"
                );
                checked += 1;
            }
        }
        assert!(checked >= 50, "sweep only produced {checked} profiles");
    }

    #[test]
    fn remaps_bt709_family_transfers_to_srgb() {
        for transfer in [1u16, 6, 14, 15] {
            let nclx = isobmff::NclxColorProfile {
                colour_primaries: 1,
                transfer_characteristics: transfer,
                matrix_coefficients: 1,
                full_range_flag: true,
            };

            let icc = nclx_to_icc_profile(&nclx).expect("expected synthesized ICC");
            let parsed = ColorProfile::new_from_slice(&icc).expect("synthesized ICC should parse");
            let cicp = parsed.cicp.expect("synthesized ICC should carry CICP");
            assert_eq!(
                cicp.transfer_characteristics,
                TransferCharacteristics::Srgb,
                "transfer {transfer} should be aliased to sRGB"
            );
            assert_eq!(cicp.color_primaries, CicpColorPrimaries::Bt709);
        }
    }

    #[test]
    fn preserves_genuinely_different_transfer_curves() {
        let nclx = isobmff::NclxColorProfile {
            colour_primaries: 9,
            transfer_characteristics: 16,
            matrix_coefficients: 9,
            full_range_flag: true,
        };

        let icc = nclx_to_icc_profile(&nclx).expect("expected synthesized ICC");
        let parsed = ColorProfile::new_from_slice(&icc).expect("synthesized ICC should parse");
        let cicp = parsed.cicp.expect("synthesized ICC should carry CICP");
        assert_eq!(
            cicp.transfer_characteristics,
            TransferCharacteristics::Smpte2084
        );
        assert_eq!(cicp.color_primaries, CicpColorPrimaries::Bt2020);
    }

    #[test]
    fn synthesizes_icc_profile_despite_exotic_matrix_coefficients() {
        let nclx = isobmff::NclxColorProfile {
            colour_primaries: 1,
            transfer_characteristics: 13,
            matrix_coefficients: 255,
            full_range_flag: false,
        };

        let icc = nclx_to_icc_profile(&nclx).expect("expected synthesized ICC");
        let parsed = ColorProfile::new_from_slice(&icc).expect("synthesized ICC should parse");

        let cicp = parsed.cicp.expect("synthesized ICC should carry CICP");
        assert_eq!(cicp.color_primaries, CicpColorPrimaries::Bt709);
        assert_eq!(cicp.matrix_coefficients, MatrixCoefficients::Identity);
        assert!(cicp.full_range);
    }

    #[test]
    fn skips_undefined_nclx_profile() {
        let nclx = isobmff::NclxColorProfile {
            colour_primaries: 2,
            transfer_characteristics: 2,
            matrix_coefficients: 2,
            full_range_flag: true,
        };

        assert!(nclx_to_icc_profile(&nclx).is_none());
    }

    #[test]
    fn synthesized_icc_creation_time_is_deterministic() {
        let first = synthesize_nclx_icc(1, 13, 1).expect("expected synthesized ICC");
        let second = synthesize_nclx_icc(1, 13, 1).expect("expected synthesized ICC");
        assert_eq!(first, second);
        assert_eq!(
            &first[24..36],
            &[0x07, 0xB2, 0, 1, 0, 1, 0, 0, 0, 0, 0, 0],
            "ICC dateTimeNumber must stay pinned to 1970-01-01T00:00:00"
        );
    }

    #[test]
    fn eager_decode_supports_minimal_uncompressed_heif() {
        let (file, expected_rgba) = isobmff::test_support::minimal_uncompressed_rgb3_heif();

        let decoded = super::decode_bytes_to_rgba(&file).expect("eager decode should succeed");
        assert_eq!((decoded.width, decoded.height), (2, 1));
        assert_eq!(decoded.pixels, super::DecodedRgbaPixels::U8(expected_rgba));
    }

    pub(super) fn zlib_compress(data: &[u8]) -> Vec<u8> {
        use std::io::Write as _;

        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).expect("zlib encode");
        encoder.finish().expect("zlib finish")
    }

    #[test]
    fn eager_decode_supports_zlib_generic_compressed_uncompressed_heif() {
        let pixels_rgb: [u8; 6] = [10, 20, 30, 200, 150, 100];
        let compressed = zlib_compress(&pixels_rgb);
        let file = isobmff::test_support::minimal_uncompressed_rgb3_heif_generic_compression(
            b"zlib",
            &compressed,
        );

        let decoded = super::decode_bytes_to_rgba(&file).expect("eager decode should succeed");
        assert_eq!((decoded.width, decoded.height), (2, 1));
        assert_eq!(
            decoded.pixels,
            super::DecodedRgbaPixels::U8(vec![10, 20, 30, 255, 200, 150, 100, 255])
        );
    }

    #[test]
    fn generic_compression_unit_bomb_is_rejected() {
        let compressed = zlib_compress(&[0_u8; 64 * 1024]);
        let file = isobmff::test_support::minimal_uncompressed_rgb3_heif_generic_compression(
            b"zlib",
            &compressed,
        );

        let err = super::decode_bytes_to_rgba(&file).expect_err("bomb must be rejected");
        let detail = err.to_string();
        assert!(
            detail.contains("output budget"),
            "expected a geometry-budget error, got: {detail}"
        );
    }

    struct EndlessZeros {
        produced: usize,
    }

    impl std::io::Read for EndlessZeros {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            buffer.fill(0);
            self.produced += buffer.len();
            Ok(buffer.len())
        }
    }

    #[test]
    fn generic_compression_bomb_stops_one_byte_past_the_budget() {
        let mut bomb = EndlessZeros { produced: 0 };
        let mut output = Vec::new();

        let err = super::read_unit_into_budget(&mut bomb, 0, "zlib", &mut output, 1024)
            .expect_err("bomb must be rejected");

        let detail = err.to_string();
        assert!(
            detail.contains("output budget"),
            "expected a geometry-budget error, got: {detail}"
        );
        assert_eq!(output.len(), 1024);
        assert_eq!(output.capacity(), 1024);
        assert_eq!(bomb.produced, 1025);
    }

    #[test]
    fn generic_compression_small_image_cannot_declare_a_padding_only_layout() {
        let floor = super::GENERIC_COMPRESSION_UNCONDITIONAL_LAYOUT_BYTES as u32;
        let ceiling = super::GENERIC_COMPRESSION_LIMITS.max_total_bytes as u32;
        let mono = [(0_u16, 7_u8, 0_u8)];
        let mut mono_with_padding = vec![(0_u16, 7_u8, 0_u8)];
        mono_with_padding.resize(4097, (1, 15, 0));
        let file = |extent: u32,
                    component_types: &[u16],
                    components: &[(u16, u8, u8)],
                    (pixel_size, row_align, tile_align): (u32, u32, u32)| {
            isobmff::test_support::minimal_uncompressed_heif_custom_layout(
                &[
                    isobmff::test_support::ispe_box(extent, extent),
                    isobmff::test_support::cmpd_box(component_types),
                    isobmff::test_support::uncc_v0_box_with_layout(
                        components,
                        0,
                        super::UNCOMPRESSED_INTERLEAVE_PIXEL,
                        pixel_size,
                        row_align,
                        tile_align,
                        (1, 1),
                    ),
                    isobmff::test_support::cmpc_box(b"zlib", 0),
                ],
                b"not a zlib stream",
            )
        };

        for file in [
            file(1, &[0], &mono, (floor + 1, 0, 0)),
            file(1, &[0], &mono, (ceiling + 1, 0, 0)),
            file(1, &[0], &mono, (0, floor + 1, 0)),
            file(1, &[0], &mono, (0, 0, floor + 1)),
            file(64, &[0, 12], &mono_with_padding, (65_536, 0, 0)),
        ] {
            let err = super::decode_bytes_to_rgba(&file).expect_err("layout must be rejected");

            assert_eq!(err.category(), super::DecodeErrorCategory::ResourceLimit);
        }
    }

    #[test]
    fn generic_compression_limits_keep_layouts_backed_by_samples() {
        let megabyte = 1024 * 1024;
        let limits = |layout_bytes: usize, sample_bytes: usize| {
            super::generic_compression_limits_for_layout(layout_bytes, sample_bytes as u64 * 8)
        };

        let unconditional = limits(16 * megabyte, 1).expect("floor applies to every layout");
        assert_eq!(unconditional.max_total_bytes, 16 * megabyte);
        assert!(limits(16 * megabyte + 1, 1).is_err());

        let backed = limits(800 * megabyte, 100 * megabyte).expect("8x samples is allowed");
        assert_eq!(backed.max_total_bytes, 800 * megabyte);
        assert!(limits(800 * megabyte + 1, 100 * megabyte).is_err());

        let ceiling = limits(1024 * megabyte, 1024 * megabyte).expect("ceiling is inclusive");
        assert_eq!(ceiling.max_total_bytes, 1024 * megabyte);
        assert!(limits(1024 * megabyte + 1, 1024 * megabyte).is_err());
    }

    #[test]
    fn generic_compression_limits_are_only_evaluated_for_supported_codecs() {
        let no_compression = isobmff::UncompressedGenericCompressionProperties {
            cmpc: vec![],
            icef: vec![],
        };
        let payload = [1_u8, 2, 3];
        let plain = super::maybe_decode_primary_uncompressed_generic_compression_payload(
            1,
            &no_compression,
            &payload,
            || panic!("plain items have no output budget"),
        )
        .expect("plain payload passes through");
        assert_eq!(plain.as_ref(), &payload);

        let mut cmpc_payload = vec![0_u8; 4];
        cmpc_payload.extend_from_slice(b"lz4 ");
        cmpc_payload.push(super::GENERIC_COMPRESSED_UNIT_FULL_ITEM);
        let unknown_codec = isobmff::UncompressedGenericCompressionProperties {
            cmpc: vec![isobmff::GenericCompressionPropertyPayload {
                offset: 0,
                payload: cmpc_payload,
            }],
            icef: vec![],
        };
        let err = super::maybe_decode_primary_uncompressed_generic_compression_payload(
            1,
            &unknown_codec,
            &payload,
            || panic!("unknown codecs have no output budget"),
        )
        .expect_err("unknown codec must be rejected");
        assert_eq!(
            err.category(),
            super::DecodeErrorCategory::UnsupportedFeature
        );
    }

    #[test]
    fn uncompressed_multi_y_without_subsampling_is_unsupported() {
        let layout = [
            isobmff::test_support::ispe_box(2, 1),
            isobmff::test_support::cmpd_box(&[1, 2, 3]),
            isobmff::test_support::uncc_v0_box(
                &[(0, 7), (1, 7), (0, 7), (2, 7)],
                0,
                super::UNCOMPRESSED_INTERLEAVE_MULTI_Y,
            ),
        ];
        let compressed = [
            &layout[..],
            &[isobmff::test_support::cmpc_box(b"zlib", 0)][..],
        ]
        .concat();
        let pixels = [0_u8; 4];

        for file in [
            isobmff::test_support::minimal_uncompressed_heif_custom_layout(&layout, &pixels),
            isobmff::test_support::minimal_uncompressed_heif_custom_layout(
                &compressed,
                &zlib_compress(&pixels),
            ),
        ] {
            let err = super::decode_bytes_to_rgba(&file).expect_err("layout is unsupported");
            assert_eq!(
                err.category(),
                super::DecodeErrorCategory::UnsupportedFeature
            );
        }
    }

    #[test]
    fn uncompressed_multi_y_with_alpha_is_unsupported_before_the_budget() {
        let layout = |pixel_size: u32| {
            vec![
                isobmff::test_support::ispe_box(2, 1),
                isobmff::test_support::cmpd_box(&[1, 2, 3, 7]),
                isobmff::test_support::uncc_v0_box_with_layout(
                    &[(0, 7, 0), (1, 7, 0), (0, 7, 0), (2, 7, 0), (3, 7, 0)],
                    1,
                    super::UNCOMPRESSED_INTERLEAVE_MULTI_Y,
                    pixel_size,
                    0,
                    0,
                    (1, 1),
                ),
            ]
        };
        let compressed = |pixel_size: u32| {
            let mut properties = layout(pixel_size);
            properties.push(isobmff::test_support::cmpc_box(b"zlib", 0));
            properties
        };
        let exact = [0_u8; 5];
        let oversized = [0_u8; 6];

        for file in [
            isobmff::test_support::minimal_uncompressed_heif_custom_layout(&layout(0), &exact),
            isobmff::test_support::minimal_uncompressed_heif_custom_layout(
                &compressed(0),
                &zlib_compress(&exact),
            ),
            isobmff::test_support::minimal_uncompressed_heif_custom_layout(
                &compressed(0),
                &zlib_compress(&oversized),
            ),
            isobmff::test_support::minimal_uncompressed_heif_custom_layout(
                &compressed(300 * 1024 * 1024),
                &zlib_compress(&exact),
            ),
        ] {
            let err = super::decode_bytes_to_rgba(&file).expect_err("layout is unsupported");
            assert_eq!(
                err.category(),
                super::DecodeErrorCategory::UnsupportedFeature
            );
        }
    }

    fn assert_compressed_budget_is_exactly(layout: &[Vec<u8>], payload: &[u8]) {
        let compressed_layout =
            [layout, &[isobmff::test_support::cmpc_box(b"zlib", 0)][..]].concat();
        let control = super::decode_bytes_to_rgba(
            &isobmff::test_support::minimal_uncompressed_heif_custom_layout(layout, payload),
        )
        .expect("uncompressed control should succeed");
        let decoded = super::decode_bytes_to_rgba(
            &isobmff::test_support::minimal_uncompressed_heif_custom_layout(
                &compressed_layout,
                &zlib_compress(payload),
            ),
        )
        .expect("compressed decode should succeed");
        assert_eq!(decoded.pixels, control.pixels);

        let err = super::decode_bytes_to_rgba(
            &isobmff::test_support::minimal_uncompressed_heif_custom_layout(
                &compressed_layout,
                &zlib_compress(&[payload, &[0]].concat()),
            ),
        )
        .expect_err("expansion beyond the layout must be rejected");
        let detail = err.to_string();
        assert!(
            detail.contains("output budget"),
            "expected a geometry-budget error, got: {detail}"
        );
    }

    #[test]
    fn generic_compression_budget_covers_pixel_size_with_a_sub_byte_residual() {
        assert_compressed_budget_is_exactly(
            &[
                isobmff::test_support::ispe_box(1, 1),
                isobmff::test_support::cmpd_box(&[4, 5, 6]),
                isobmff::test_support::uncc_v0_box_with_layout(
                    &[(0, 3, 0), (1, 3, 0), (2, 3, 0)],
                    0,
                    super::UNCOMPRESSED_INTERLEAVE_PIXEL,
                    2,
                    0,
                    0,
                    (1, 1),
                ),
            ],
            &[0xAB, 0xCD],
        );
    }

    #[test]
    fn generic_compression_budget_packs_sub_byte_pixels_across_the_row() {
        assert_compressed_budget_is_exactly(
            &[
                isobmff::test_support::ispe_box(8, 1),
                isobmff::test_support::cmpd_box(&[0]),
                isobmff::test_support::uncc_v0_box(
                    &[(0, 0)],
                    0,
                    super::UNCOMPRESSED_INTERLEAVE_PIXEL,
                ),
            ],
            &[0b1010_0101],
        );
    }

    #[test]
    fn generic_compression_mixed_budget_ignores_row_alignment_like_the_reader() {
        assert_compressed_budget_is_exactly(
            &[
                isobmff::test_support::ispe_box(2, 2),
                isobmff::test_support::cmpd_box(&[1, 2, 3]),
                isobmff::test_support::uncc_v0_box_with_aligns(
                    &[(0, 7, 0), (1, 7, 0), (2, 7, 0)],
                    2,
                    super::UNCOMPRESSED_INTERLEAVE_MIXED,
                    16,
                    0,
                ),
            ],
            &[10, 20, 30, 40, 128, 128],
        );
    }

    #[test]
    fn generic_compression_component_budget_aligns_the_tile_once() {
        assert_compressed_budget_is_exactly(
            &[
                isobmff::test_support::ispe_box(2, 1),
                isobmff::test_support::cmpd_box(&[4, 5, 6]),
                isobmff::test_support::uncc_v0_box_with_aligns(
                    &[(0, 7, 0), (1, 7, 0), (2, 7, 0)],
                    0,
                    super::UNCOMPRESSED_INTERLEAVE_COMPONENT,
                    0,
                    16,
                ),
            ],
            &[7_u8; 16],
        );
    }

    #[test]
    fn generic_compression_tile_component_budget_aligns_each_component() {
        assert_compressed_budget_is_exactly(
            &[
                isobmff::test_support::ispe_box(2, 1),
                isobmff::test_support::cmpd_box(&[4, 5, 6]),
                isobmff::test_support::uncc_v0_box_with_aligns(
                    &[(0, 7, 0), (1, 7, 0), (2, 7, 0)],
                    0,
                    super::UNCOMPRESSED_INTERLEAVE_TILE_COMPONENT,
                    0,
                    16,
                ),
            ],
            &[7_u8; 48],
        );
    }

    #[test]
    fn generic_compression_expansion_beyond_geometry_is_rejected_before_decode() {
        let mut pixels_rgb = vec![10_u8, 20, 30, 200, 150, 100];
        pixels_rgb.push(0);
        let compressed = zlib_compress(&pixels_rgb);
        let file = isobmff::test_support::minimal_uncompressed_rgb3_heif_generic_compression(
            b"zlib",
            &compressed,
        );

        let err =
            super::decode_bytes_to_rgba(&file).expect_err("excess expansion must be rejected");
        let detail = err.to_string();
        assert!(
            detail.contains("output budget"),
            "expected a geometry-budget error, got: {detail}"
        );
    }

    #[test]
    fn generic_compression_exact_budget_multi_unit_decodes() {
        let unit_a = zlib_compress(&[10_u8, 20, 30]);
        let unit_b = zlib_compress(&[200_u8, 150, 100]);
        let file = isobmff::test_support::minimal_uncompressed_rgb3_heif_generic_compression_units(
            b"zlib",
            &[unit_a, unit_b],
        );

        let decoded = super::decode_bytes_to_rgba(&file).expect("multi-unit decode should succeed");
        assert_eq!((decoded.width, decoded.height), (2, 1));
        assert_eq!(
            decoded.pixels,
            super::DecodedRgbaPixels::U8(vec![10, 20, 30, 255, 200, 150, 100, 255])
        );
    }

    #[test]
    fn generic_compression_multi_y_respects_geometry_budget() {
        let pixels = [40_u8, 240, 60, 110];
        let exact = zlib_compress(&pixels);
        let exact_file =
            isobmff::test_support::minimal_uncompressed_multi_y_heif_generic_compression(
                b"zlib", &exact,
            );
        let decoded =
            super::decode_bytes_to_rgba(&exact_file).expect("multi-y decode should succeed");
        assert_eq!((decoded.width, decoded.height), (2, 1));

        let mut padded = pixels.to_vec();
        padded.push(0);
        let overflow = zlib_compress(&padded);
        let overflow_file =
            isobmff::test_support::minimal_uncompressed_multi_y_heif_generic_compression(
                b"zlib", &overflow,
            );
        let err = super::decode_bytes_to_rgba(&overflow_file)
            .expect_err("multi-y expansion beyond geometry must be rejected");
        let detail = err.to_string();
        assert!(
            detail.contains("output budget"),
            "expected a geometry-budget error, got: {detail}"
        );
    }

    fn deflate_compress(data: &[u8]) -> Vec<u8> {
        use std::io::Write as _;

        let mut encoder =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).expect("deflate encode");
        encoder.finish().expect("deflate finish")
    }

    fn brotli_compress(data: &[u8]) -> Vec<u8> {
        let params = brotli::enc::BrotliEncoderParams {
            quality: 1,
            ..Default::default()
        };
        let mut reader = std::io::Cursor::new(data);
        let mut writer = Vec::new();
        brotli::enc::BrotliCompress(&mut reader, &mut writer, &params).expect("brotli encode");
        writer
    }

    #[test]
    fn generic_compression_brotli_exact_budget_decodes() {
        let pixels_rgb: [u8; 6] = [10, 20, 30, 200, 150, 100];
        let compressed = brotli_compress(&pixels_rgb);
        let file = isobmff::test_support::minimal_uncompressed_rgb3_heif_generic_compression(
            b"brot",
            &compressed,
        );

        let decoded = super::decode_bytes_to_rgba(&file).expect("brotli decode should succeed");
        assert_eq!((decoded.width, decoded.height), (2, 1));
        assert_eq!(
            decoded.pixels,
            super::DecodedRgbaPixels::U8(vec![10, 20, 30, 255, 200, 150, 100, 255])
        );
    }

    #[test]
    fn generic_compression_deflate_exact_budget_decodes() {
        let pixels_rgb: [u8; 6] = [10, 20, 30, 200, 150, 100];
        let compressed = deflate_compress(&pixels_rgb);
        let file = isobmff::test_support::minimal_uncompressed_rgb3_heif_generic_compression(
            b"defl",
            &compressed,
        );

        let decoded = super::decode_bytes_to_rgba(&file).expect("deflate decode should succeed");
        assert_eq!((decoded.width, decoded.height), (2, 1));
        assert_eq!(
            decoded.pixels,
            super::DecodedRgbaPixels::U8(vec![10, 20, 30, 255, 200, 150, 100, 255])
        );
    }

    #[test]
    fn generic_compression_mixed_alignment_pixel_layout_decodes() {
        let pixels = [0xA0_u8, 0xBB, 0xC0, 0xDD];
        let properties = |cmpc: Option<Vec<u8>>| {
            let mut properties = vec![
                isobmff::test_support::ispe_box(1, 1),
                isobmff::test_support::cmpd_box(&[4, 5, 6, 7]),
                isobmff::test_support::uncc_v0_box_with_aligns(
                    &[(0, 3, 0), (1, 7, 1), (2, 3, 0), (3, 7, 1)],
                    0,
                    super::UNCOMPRESSED_INTERLEAVE_PIXEL,
                    0,
                    0,
                ),
            ];
            if let Some(cmpc) = cmpc {
                properties.push(cmpc);
            }
            properties
        };
        let compressed_file = isobmff::test_support::minimal_uncompressed_heif_custom_layout(
            &properties(Some(isobmff::test_support::cmpc_box(b"zlib", 0))),
            &zlib_compress(&pixels),
        );
        let control_file = isobmff::test_support::minimal_uncompressed_heif_custom_layout(
            &properties(None),
            &pixels,
        );

        let decoded = super::decode_bytes_to_rgba(&compressed_file)
            .expect("compressed decode should succeed");
        let control = super::decode_bytes_to_rgba(&control_file)
            .expect("uncompressed control should succeed");
        assert_eq!((decoded.width, decoded.height), (1, 1));
        assert_eq!(decoded.pixels, control.pixels);
    }

    #[derive(Clone, Copy, Debug)]
    struct PixelGroupLayout {
        width: u32,
        height: u32,
        component_types: &'static [u16],
        component_indices: &'static [u16],
        bit_depth: u8,
        sampling_type: u8,
        interleave_type: u8,
        pixel_size: u32,
        row_align_size: u32,
        tile_grid: (u32, u32),
    }

    const RGB10_IN_FOUR_BYTES: PixelGroupLayout = PixelGroupLayout {
        width: 2,
        height: 1,
        component_types: &[4, 5, 6],
        component_indices: &[0, 1, 2],
        bit_depth: 10,
        sampling_type: 0,
        interleave_type: super::UNCOMPRESSED_INTERLEAVE_PIXEL,
        pixel_size: 4,
        row_align_size: 0,
        tile_grid: (1, 1),
    };

    impl PixelGroupLayout {
        fn file(&self, pixel_size: u32, payload: &[u8], compressed: bool) -> Vec<u8> {
            let components: Vec<(u16, u8, u8)> = self
                .component_indices
                .iter()
                .map(|index| (*index, self.bit_depth - 1, 0))
                .collect();
            let mut properties = vec![
                isobmff::test_support::ispe_box(self.width, self.height),
                isobmff::test_support::cmpd_box(self.component_types),
                isobmff::test_support::uncc_v0_box_with_layout(
                    &components,
                    self.sampling_type,
                    self.interleave_type,
                    pixel_size,
                    self.row_align_size,
                    0,
                    self.tile_grid,
                ),
            ];
            if compressed {
                properties.push(isobmff::test_support::cmpc_box(b"zlib", 0));
                return isobmff::test_support::minimal_uncompressed_heif_custom_layout(
                    &properties,
                    &zlib_compress(payload),
                );
            }
            isobmff::test_support::minimal_uncompressed_heif_custom_layout(&properties, payload)
        }

        fn payload(&self, pixel_size: usize) -> Vec<u8> {
            let bit_depth = usize::from(self.bit_depth);
            let samples_per_group = self.component_indices.len();
            let subsample_x = match self.sampling_type {
                super::UNCOMPRESSED_SAMPLING_NO_SUBSAMPLING => 1,
                _ => 2,
            };
            let groups_per_row = (self.width / self.tile_grid.0 / subsample_x) as usize;
            let stored_rows = (self.height * self.tile_grid.0) as usize;
            let samples: Vec<u16> = (0..stored_rows * groups_per_row * samples_per_group)
                .map(|index| ((index * 37 + 11) % (1 << bit_depth)) as u16)
                .collect();

            let mut payload = Vec::new();
            for row in samples.chunks(samples_per_group * groups_per_row) {
                let mut row_bytes = if pixel_size == 0 {
                    pack_msb_first(row, bit_depth)
                } else {
                    row.chunks(samples_per_group)
                        .flat_map(|group| {
                            let mut group_bytes = pack_msb_first(group, bit_depth);
                            group_bytes.resize(pixel_size, 0);
                            group_bytes
                        })
                        .collect()
                };
                if self.row_align_size != 0 {
                    let row_bytes_aligned = row_bytes
                        .len()
                        .next_multiple_of(self.row_align_size as usize);
                    row_bytes.resize(row_bytes_aligned, 0);
                }
                payload.extend_from_slice(&row_bytes);
            }
            payload
        }
    }

    fn pack_msb_first(samples: &[u16], bit_depth: usize) -> Vec<u8> {
        let mut bytes = vec![0_u8; (samples.len() * bit_depth).div_ceil(8)];
        for (sample_index, sample) in samples.iter().enumerate() {
            for bit in 0..bit_depth {
                let position = sample_index * bit_depth + bit;
                let value = u8::from((sample >> (bit_depth - 1 - bit)) & 1 != 0);
                bytes[position / 8] |= value << (7 - position % 8);
            }
        }
        bytes
    }

    #[test]
    fn pixel_size_starts_the_next_pixel_on_its_own_boundary() {
        for padding_bits in [0x00_u8, 0x03] {
            let payload = [
                0x55,
                0x6A,
                0xA3,
                0xC0 | padding_bits,
                0xF0,
                0xD2,
                0xDA,
                0xD8 | padding_bits,
            ];
            let decoded = super::decode_primary_uncompressed_to_image(
                &RGB10_IN_FOUR_BYTES.file(4, &payload, false),
            )
            .expect("spec-sized payload should decode");
            assert_eq!(
                decoded.rgba,
                [0x155, 0x2AA, 0x0F0, 0x3FF, 0x3C3, 0x12D, 0x2B6, 0x3FF]
            );
        }
    }

    #[test]
    fn pixel_size_is_an_exact_stride_for_sub_byte_groups() {
        const MONO7_IN_TWO_BYTES: PixelGroupLayout = PixelGroupLayout {
            width: 8,
            component_types: &[0],
            component_indices: &[0],
            bit_depth: 7,
            pixel_size: 2,
            ..RGB10_IN_FOUR_BYTES
        };
        const MULTI_Y7_IN_FOUR_BYTES: PixelGroupLayout = PixelGroupLayout {
            width: 8,
            component_types: &[1, 2, 3],
            component_indices: &[0, 1, 0, 2],
            bit_depth: 7,
            sampling_type: super::UNCOMPRESSED_SAMPLING_422,
            interleave_type: super::UNCOMPRESSED_INTERLEAVE_MULTI_Y,
            ..RGB10_IN_FOUR_BYTES
        };

        let layouts = [
            RGB10_IN_FOUR_BYTES,
            PixelGroupLayout {
                width: 3,
                ..RGB10_IN_FOUR_BYTES
            },
            PixelGroupLayout {
                width: 4,
                ..RGB10_IN_FOUR_BYTES
            },
            PixelGroupLayout {
                width: 5,
                ..RGB10_IN_FOUR_BYTES
            },
            PixelGroupLayout {
                width: 8,
                height: 3,
                ..RGB10_IN_FOUR_BYTES
            },
            PixelGroupLayout {
                width: 7,
                pixel_size: 5,
                ..RGB10_IN_FOUR_BYTES
            },
            PixelGroupLayout {
                height: 2,
                row_align_size: 16,
                ..RGB10_IN_FOUR_BYTES
            },
            PixelGroupLayout {
                width: 8,
                height: 2,
                tile_grid: (2, 2),
                ..RGB10_IN_FOUR_BYTES
            },
            MONO7_IN_TWO_BYTES,
            PixelGroupLayout {
                pixel_size: 1,
                ..MONO7_IN_TWO_BYTES
            },
            MULTI_Y7_IN_FOUR_BYTES,
            PixelGroupLayout {
                pixel_size: 5,
                height: 2,
                ..MULTI_Y7_IN_FOUR_BYTES
            },
        ];

        for layout in layouts {
            let payload = layout.payload(layout.pixel_size as usize);
            let plain = super::decode_primary_uncompressed_to_image(&layout.file(
                layout.pixel_size,
                &payload,
                false,
            ))
            .unwrap_or_else(|err| panic!("plain {layout:?}: {err}"));
            let compressed = super::decode_primary_uncompressed_to_image(&layout.file(
                layout.pixel_size,
                &payload,
                true,
            ))
            .unwrap_or_else(|err| panic!("compressed {layout:?}: {err}"));
            let tight = super::decode_primary_uncompressed_to_image(&layout.file(
                0,
                &layout.payload(0),
                false,
            ))
            .unwrap_or_else(|err| panic!("tight {layout:?}: {err}"));
            assert_eq!(plain.rgba, tight.rgba, "{layout:?}");
            assert_eq!(compressed.rgba, tight.rgba, "{layout:?}");

            let mut oversized = payload;
            oversized.push(0);
            let err = super::decode_primary_uncompressed_to_image(&layout.file(
                layout.pixel_size,
                &oversized,
                true,
            ))
            .expect_err("expansion beyond the stride must be rejected");
            assert!(
                err.to_string().contains("output budget"),
                "{layout:?}: {err}"
            );
        }
    }

    #[test]
    fn pixel_size_smaller_than_a_sub_byte_group_is_rejected() {
        let layout = PixelGroupLayout {
            width: 1,
            pixel_size: 3,
            ..RGB10_IN_FOUR_BYTES
        };
        let payload = layout.payload(0);
        let err = super::decode_primary_uncompressed_to_image(&layout.file(3, &payload, false))
            .expect_err("a 30-bit group cannot fit a 3-byte pixel");
        assert!(
            err.to_string()
                .contains("uncC pixel_size 3 is smaller than decoded pixel payload"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn generic_compression_mixed_interleave_aligned_chroma_decodes() {
        let pixels = [0_u8; 8];
        let properties = |cmpc: Option<Vec<u8>>| {
            let mut properties = vec![
                isobmff::test_support::ispe_box(4, 1),
                isobmff::test_support::cmpd_box(&[1, 2, 3]),
                isobmff::test_support::uncc_v0_box_with_aligns(
                    &[(0, 7, 0), (1, 7, 1), (2, 0, 0)],
                    1,
                    super::UNCOMPRESSED_INTERLEAVE_MIXED,
                    0,
                    0,
                ),
            ];
            if let Some(cmpc) = cmpc {
                properties.push(cmpc);
            }
            properties
        };
        let compressed_file = isobmff::test_support::minimal_uncompressed_heif_custom_layout(
            &properties(Some(isobmff::test_support::cmpc_box(b"zlib", 0))),
            &zlib_compress(&pixels),
        );
        let control_file = isobmff::test_support::minimal_uncompressed_heif_custom_layout(
            &properties(None),
            &pixels,
        );

        let decoded = super::decode_bytes_to_rgba(&compressed_file)
            .expect("compressed decode should succeed");
        let control = super::decode_bytes_to_rgba(&control_file)
            .expect("uncompressed control should succeed");
        assert_eq!((decoded.width, decoded.height), (4, 1));
        assert_eq!(decoded.pixels, control.pixels);
    }

    #[test]
    fn generic_compression_mixed_interleave_tile_alignment_decodes() {
        let pixels = [0_u8; 16];
        let properties = |cmpc: Option<Vec<u8>>| {
            let mut properties = vec![
                isobmff::test_support::ispe_box(4, 1),
                isobmff::test_support::cmpd_box(&[1, 2, 3]),
                isobmff::test_support::uncc_v0_box_with_aligns(
                    &[(0, 15, 0), (1, 7, 0), (2, 7, 0)],
                    1,
                    super::UNCOMPRESSED_INTERLEAVE_MIXED,
                    0,
                    8,
                ),
            ];
            if let Some(cmpc) = cmpc {
                properties.push(cmpc);
            }
            properties
        };
        let compressed_file = isobmff::test_support::minimal_uncompressed_heif_custom_layout(
            &properties(Some(isobmff::test_support::cmpc_box(b"zlib", 0))),
            &zlib_compress(&pixels),
        );
        let control_file = isobmff::test_support::minimal_uncompressed_heif_custom_layout(
            &properties(None),
            &pixels,
        );

        let decoded = super::decode_bytes_to_rgba(&compressed_file)
            .expect("compressed decode should succeed");
        let control = super::decode_bytes_to_rgba(&control_file)
            .expect("uncompressed control should succeed");
        assert_eq!((decoded.width, decoded.height), (4, 1));
        assert_eq!(decoded.pixels, control.pixels);
    }

    #[test]
    fn generic_compression_total_cap_spans_units() {
        let limits = super::GenericCompressionLimits {
            max_total_bytes: 1024,
            max_units: 65536,
        };
        let unit_a = zlib_compress(&[7_u8; 600]);
        let unit_b = zlib_compress(&[9_u8; 600]);
        let mut payload = Vec::new();
        payload.extend_from_slice(&unit_a);
        payload.extend_from_slice(&unit_b);

        let icef_box = isobmff::test_support::icef_implied_box(&[
            u8::try_from(unit_a.len()).expect("unit a fits a size byte"),
            u8::try_from(unit_b.len()).expect("unit b fits a size byte"),
        ]);

        let mut cmpc_payload = Vec::new();
        cmpc_payload.extend_from_slice(&[0_u8; 4]);
        cmpc_payload.extend_from_slice(b"zlib");
        cmpc_payload.push(super::GENERIC_COMPRESSED_UNIT_FULL_ITEM);

        let properties = isobmff::UncompressedGenericCompressionProperties {
            cmpc: vec![isobmff::GenericCompressionPropertyPayload {
                offset: 0,
                payload: cmpc_payload,
            }],
            icef: vec![isobmff::GenericCompressionPropertyPayload {
                offset: 0,
                payload: icef_box[8..].to_vec(),
            }],
        };

        let err = super::maybe_decode_primary_uncompressed_generic_compression_payload(
            1,
            &properties,
            &payload,
            || Ok(limits),
        )
        .expect_err("total cap must reject");
        let detail = err.to_string();
        assert!(
            detail.contains("across units"),
            "expected a cumulative-limit error, got: {detail}"
        );
    }

    #[test]
    fn uncompressed_channel_allocation_requires_matching_payload() {
        let (file, _) =
            isobmff::test_support::minimal_uncompressed_rgb3_heif_with_dimensions(65_535, 65_535);

        let err = super::decode_bytes_to_rgba(&file).expect_err("lying ispe must be rejected");
        let detail = err.to_string();
        assert!(
            detail.contains("cannot supply"),
            "expected a payload-geometry mismatch error, got: {detail}"
        );
    }

    #[test]
    fn uncompressed_multi_y_minimum_payload_is_not_overcounted() {
        let (file, _) = isobmff::test_support::minimal_uncompressed_multi_y_heif();

        let decoded = super::decode_bytes_to_rgba(&file).expect("multi-y decode should succeed");
        assert_eq!((decoded.width, decoded.height), (2, 1));
    }

    #[test]
    fn generic_compression_unit_count_cap() {
        let limits = super::GenericCompressionLimits {
            max_total_bytes: 65536,
            max_units: 1,
        };
        let payload = vec![0_u8, 0];
        let icef_box = isobmff::test_support::icef_implied_box(&[1, 1]);

        let mut cmpc_payload = Vec::new();
        cmpc_payload.extend_from_slice(&[0_u8; 4]);
        cmpc_payload.extend_from_slice(b"zlib");
        cmpc_payload.push(super::GENERIC_COMPRESSED_UNIT_FULL_ITEM);

        let properties = isobmff::UncompressedGenericCompressionProperties {
            cmpc: vec![isobmff::GenericCompressionPropertyPayload {
                offset: 0,
                payload: cmpc_payload,
            }],
            icef: vec![isobmff::GenericCompressionPropertyPayload {
                offset: 0,
                payload: icef_box[8..].to_vec(),
            }],
        };

        let err = super::maybe_decode_primary_uncompressed_generic_compression_payload(
            1,
            &properties,
            &payload,
            || Ok(limits),
        )
        .expect_err("unit-count cap must reject");
        let detail = err.to_string();
        assert!(
            detail.contains("units"),
            "expected a unit-count-limit error, got: {detail}"
        );
    }

    pub(super) fn zlib_full_item_properties() -> isobmff::UncompressedGenericCompressionProperties {
        let mut cmpc_payload = vec![0_u8; 4];
        cmpc_payload.extend_from_slice(b"zlib");
        cmpc_payload.push(super::GENERIC_COMPRESSED_UNIT_FULL_ITEM);
        isobmff::UncompressedGenericCompressionProperties {
            cmpc: vec![isobmff::GenericCompressionPropertyPayload {
                offset: 0,
                payload: cmpc_payload,
            }],
            icef: vec![],
        }
    }

    #[test]
    fn generic_compression_grows_past_the_initial_reserve_without_losing_bytes() {
        let expanded: Vec<u8> = (0..3 * 1024 * 1024_usize)
            .map(|index| (index / 4096) as u8 ^ (index % 7) as u8)
            .collect();
        let compressed = zlib_compress(&expanded);
        assert!(compressed.len() * 4 < expanded.len());
        let limits = super::GenericCompressionLimits {
            max_total_bytes: expanded.len(),
            max_units: 65536,
        };

        let mut decompressed =
            super::maybe_decode_primary_uncompressed_generic_compression_payload(
                1,
                &zlib_full_item_properties(),
                &compressed,
                || Ok(limits),
            )
            .expect("stream within the budget must decode");

        assert_eq!(decompressed.as_ref(), expanded.as_slice());
        assert_eq!(decompressed.to_mut().capacity(), expanded.len());
    }

    #[test]
    fn generic_compression_initial_reserve_is_bounded_by_input_size() {
        let compressed = zlib_compress(&[7_u8; 8]);
        let properties = zlib_full_item_properties();
        let limits = super::GenericCompressionLimits {
            max_total_bytes: 1024 * 1024 * 1024,
            max_units: 65536,
        };

        let mut decompressed =
            super::maybe_decode_primary_uncompressed_generic_compression_payload(
                1,
                &properties,
                &compressed,
                || Ok(limits),
            )
            .expect("tiny unit must decode within the large budget");
        assert_eq!(decompressed.as_ref(), &[7_u8; 8]);
        let owned = decompressed.to_mut();
        assert!(
            owned.capacity() <= 1024 * 1024,
            "initial reservation must stay bounded by the compressed input size, got {}",
            owned.capacity()
        );
    }

    #[cfg(feature = "image-integration")]
    #[test]
    fn lazy_layout_probe_accepts_uncompressed_heif() {
        let (file, _) = isobmff::test_support::minimal_uncompressed_rgb3_heif();

        let layout = super::decode_bytes_to_rgba_layout_with_hint_and_guardrails(
            &file,
            None,
            super::DecodeGuardrails::default(),
        )
        .expect("layout probe must accept uncompressed HEIF")
        .layout;
        assert_eq!((layout.width, layout.height), (2, 1));
        assert_eq!(layout.source_bit_depth, 8);
        assert_eq!(layout.storage_bit_depth, 8);
    }

    #[cfg(feature = "image-integration")]
    #[test]
    fn lazy_slice_decodes_uncompressed_heif() {
        let (file, expected_rgba) = isobmff::test_support::minimal_uncompressed_rgb3_heif();

        let mut rgba8 = vec![0_u8; expected_rgba.len()];
        super::decode_bytes_to_rgba8_slice_with_hint_and_guardrails(
            &file,
            None,
            super::DecodeGuardrails::default(),
            None,
            &mut rgba8,
        )
        .expect("RGBA8 slice decode must support uncompressed HEIF");
        assert_eq!(rgba8, expected_rgba);
    }
}
