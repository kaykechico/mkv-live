// Copyright 2022 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
//
// Adapted from discord/cros-codecs (encoder/stateless/h264/vaapi.rs), itself
// BSD-3-Clause / Copyright The ChromiumOS Authors. See LICENSE.cros-codecs.

//! Thin VA-API H.264 and H.265 encoder built on the vendored libva binding.
//!
//! For H.264 it writes the SPS, PPS, and slice headers with kodecs-h264, and
//! drives libva directly for surface upload +
//! slice submission, rather than vendoring cros-codecs's generic multi-backend
//! encoder framework. The per-frame VA buffer population is ported from
//! cros-codecs's `encoder/stateless/h264/vaapi.rs`. H.265 writes its own
//! parameter sets and slice headers (see `h265.rs`).
//!
//! Low-latency only: IPPP (no B-frames), one reference frame, matching the
//! VideoToolbox / Media Foundation / NVENC backends in moq-video.
//!
//! Three ways in, cheapest first:
//! - [`Encoder::encode_dmabuf`] with an NV12 DMA-BUF at the encoder's size
//!   encodes the producer's memory in place.
//! - [`Encoder::encode_dmabuf`] with any other importable DMA-BUF (packed RGB
//!   from a screen capture, YUYV from a camera, NV12 at another size) converts
//!   and scales it into the encoder's own surface with the video processor, on
//!   the GPU.
//! - [`Encoder::encode_nv12`] uploads CPU pixels.
//!
//! Checked on Intel Meteor Lake and Arrow Lake with the iHD driver, and on an
//! AMD RX 9070 with radeonsi, by decoding with ffmpeg's software decoder: CPU
//! and DMA-BUF input come back above 35 dB luma PSNR, and BGRX converts to
//! BT.601 and BT.709 with every channel within 6 code values of the reference.
//! The low-power entrypoint is untested, since those devices expose the full
//! one.

use std::num::NonZeroU32;
use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::Context as _;

use crate::codec::Codec;
use crate::compute::Compute;
use crate::dmabuf::DmaBuf;
use crate::vpp::Processor;
use crate::{
	BufferType, Color, Config as VaConfig, Context, Display, EncCodedBuffer, EncMiscParameter,
	EncMiscParameterFrameRate, EncMiscParameterHRD, EncMiscParameterRateControl, EncPackedHeaderParameter,
	EncPackedHeaderType, EncPictureParameter, EncPictureParameterBufferH264, EncSequenceParameter,
	EncSequenceParameterBufferH264, EncSliceParameter, EncSliceParameterBufferH264, GenericValue,
	H264EncFrameCropOffsets, H264EncPicFields, H264EncSeqFields, H264VuiFields, ImageMut, MappedCodedBuffer, Picture,
	PictureH264, RcFlags, Surface, SurfaceMemoryDescriptor, UsageHint, VA_ATTRIB_NOT_SUPPORTED,
	VA_ENC_PACKED_HEADER_PICTURE, VA_ENC_PACKED_HEADER_SEQUENCE, VA_ENC_PACKED_HEADER_SLICE, VA_FOURCC_ARGB,
	VA_FOURCC_BGRA, VA_FOURCC_BGRX, VA_FOURCC_NV12, VA_FOURCC_RGBA, VA_FOURCC_RGBX, VA_FOURCC_XRGB, VA_INVALID_ID,
	VA_PICTURE_H264_INVALID, VA_PICTURE_H264_SHORT_TERM_REFERENCE, VA_RC_CBR, VA_RC_VBR, VA_RT_FORMAT_YUV420,
	VAConfigAttrib, VAConfigAttribType, VAEntrypoint, VAImageFormat, VAProfile, VASurfaceAttribType,
};
use kodecs_h264::{
	AspectRatio, Colour, Level, NaluHeader, NaluType, Parser, PicOrderCnt, Pps, PpsBuilder, Profile, Restriction,
	SliceHeader, SliceHeaderBuilder, SliceType, Sps, SpsBuilder, Timing, Unit, VideoSignal, Vui,
};

mod h265;

/// The recommended quantizer floor, the start of [`Config::qp`].
///
/// This is a recommendation, not the finest floor [`Encoder::new`] accepts,
/// which is 0. The floor is the quality: the rate controller holds the stream to
/// [`Config::bitrate`], and a calm scene the floor already codes cleanly spends
/// less instead of buying a finer quantizer than anyone can see. 24 is the
/// coarsest that kept a 720p30 talking head at VMAF 95, the usual mark for
/// transparent, on both iHD (Arrow Lake: 95.8 at 2.9 Mbit/s under a 4 Mbit/s
/// cap, H.265 95.7 at 1.6 under 2.8) and radeonsi (RX 9070: 95.4 at 1.7, H.265
/// 95.4 at 1.5). It also keeps an IDR on easy content from taking a large share
/// of the rate.
pub const DEFAULT_MIN_QP: u8 = 24;
/// The coarsest quantizer H.264 and H.265 define, the recommended ceiling and
/// the end of [`Config::qp`].
///
/// iHD and radeonsi both honor the ceiling, so a lower one sets a smallest
/// picture, and a stream asked for less overshoots its rate several times
/// over. A lower ceiling steadies iHD's H.264 IDRs and keeps a still, detailed
/// picture's IDRs sharp, but under congestion missing the rate can cost more
/// than that.
pub const MAX_QP: u8 = 51;
/// The HRD buffer, in frames of the bitrate, sent with every picture. The
/// driver's own default is a second of the rate, which let a second of high
/// motion run half again over the bitrate on radeonsi. It is also what a still
/// scene banks: the first busy frames after one spend all of it. That does not
/// hold the busy second to this many frames over: radeonsi, asked for 2 Mbit/s,
/// peaked at 5.41 Mbit/s in H.264 as a still picture turned to noise. Twelve,
/// for the keyframe an encoder opens with: at 1080p60 and 10 Mbit/s a desktop's
/// comes out at 35.5 dB PSNR and dense text's at 23.7, taking up to 184 ms of a
/// 12 Mbit/s link, and a game at 30 fps queues 360 ms on that link.
pub const HRD_FRAMES: u32 = 12;
/// Window over which libva's rate controller targets the configured bitrate; matches cros-codecs.
pub const RATE_CONTROL_WINDOW_MS: u32 = 1_500;
/// `max_frame_num` upper bound for the low-delay GOP; matches cros-codecs.
const LIMIT: u32 = 2048;
/// Longest H.264 slice header, in bytes with the NAL unit header: under 80 bits
/// after it with the largest `idr_pic_id` radeonsi's VCE counts to, plus escapes.
const SLICE_HEADER_LIMIT: usize = 13;
/// Recodes of a picture with a broken slice header. The next `idr_pic_id` codes
/// another header, so the first one should do.
const HEADER_RETRIES: u32 = 2;

/// Encoder configuration. Dimensions must be even (4:2:0 chroma).
///
/// Build it as a struct literal naming every field:
///
/// ```no_run
/// use std::num::NonZeroU32;
///
/// use kodecs_vaapi::encode::{Config, DEFAULT_MIN_QP, MAX_QP};
/// use kodecs_vaapi::{Codec, Color};
///
/// let config = Config {
///     codec: Codec::H264,
///     width: 1280,
///     height: 720,
///     framerate: 30,
///     bitrate: 2_000_000,
///     gop: NonZeroU32::new(60).unwrap(),
///     qp: DEFAULT_MIN_QP..=MAX_QP,
///     device: None,
///     color: Color::infer(720),
/// };
/// ```
#[derive(Clone, Debug)]
pub struct Config {
	/// The format to encode, Main profile either way.
	pub codec: Codec,
	pub width: u32,
	pub height: u32,
	pub framerate: u32,
	/// The bitrate in bits per second the stream is held to. A calm scene
	/// spends less; see [`RateControl`]. A picture [`qp`](Self::qp)'s ceiling
	/// cannot code within it spends past it.
	pub bitrate: u32,
	/// Keyframe interval in frames.
	pub gop: NonZeroU32,
	/// The quantizers the rate controller may pick between, from the finest to
	/// the coarsest. [`DEFAULT_MIN_QP`]`..=`[`MAX_QP`] leaves the ceiling to
	/// the bitrate. A picture the bitrate cannot code at the ceiling spends past
	/// the bitrate instead.
	///
	/// [`Encoder::new`] refuses a range past [`MAX_QP`], an empty one, and a
	/// ceiling of 0, which libva reads as no ceiling at all.
	pub qp: RangeInclusive<u8>,
	/// DRM render node to open (e.g. `/dev/dri/renderD128`).
	///
	/// `None` opens the first node whose driver can encode
	/// [`codec`](Self::codec) at this frame size, and [`Encoder::config`] then
	/// names the node it picked.
	pub device: Option<PathBuf>,
	/// Color space written into the SPS, and the target of a conversion from RGB.
	///
	/// [`Color::infer`] for the height is what a decoder assumes for an
	/// unlabelled stream.
	pub color: Color,
}

/// The rate control mode that holds a stream to [`Config::bitrate`], picked at
/// open for the driver.
///
/// Either way the bitrate is the ceiling the driver's rate controller aims to
/// hold the stream under, through the [`HRD_FRAMES`] buffer, and the quantizer
/// floor is its quality, so a calm scene falls below the bitrate. It is a
/// target, not a guarantee: a busy second can still overshoot it by a few
/// percent (iHD's H.264 peaked at 4.36 Mbit/s in one second under 4 Mbit/s). Neither driver's
/// `VA_RC_QVBR` gets there: on iHD it held a high-motion clip to 59% of the
/// bitrate whatever the quality factor, and on radeonsi it scored 93.3 VMAF at
/// the full bitrate where CBR and the floor scored 95.4 at 43% of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RateControl {
	/// `VA_RC_VBR` with the bitrate as both target and peak, for iHD, whose CBR
	/// ignores the floor and spends the bitrate on a still picture.
	Variable,
	/// `VA_RC_CBR` without filler, for every other driver. radeonsi honors the
	/// floor and the HRD here, where its VBR let a high-motion second run half
	/// again over the bitrate.
	Constant,
}

impl RateControl {
	/// The mode for the driver named `vendor` (`vaQueryVendorString`), whose
	/// `VAConfigAttribRateControl` reads `offered`.
	fn pick(vendor: &str, offered: u32) -> Self {
		match vendor.starts_with("Intel iHD driver") && offered & VA_RC_VBR != 0 {
			true => Self::Variable,
			false => Self::Constant,
		}
	}

	fn va(self) -> u32 {
		match self {
			Self::Variable => VA_RC_VBR,
			Self::Constant => VA_RC_CBR,
		}
	}
}

/// Per-frame reference metadata.
#[derive(Copy, Clone)]
struct FrameMeta {
	poc: u32,
	frame_num: u32,
}

impl FrameMeta {
	/// Returns the H.264 order count and frame number of the picture `count` pictures after an IDR.
	///
	/// frame_num counts modulo MaxFrameNum, and the slice header carries only
	/// the low bits of the picture order count; the full count goes to the
	/// driver in the picture parameters.
	fn new(count: u32) -> Self {
		Self {
			poc: count.wrapping_mul(2),
			frame_num: count % LIMIT,
		}
	}
}

/// The picture a P picture predicts from: the previous one.
#[derive(Copy, Clone)]
struct Reference {
	/// Its reconstructed surface.
	surface: crate::bindings::VASurfaceID,
	/// How many pictures after the IDR it came.
	count: u32,
}

/// What one picture's parameter buffers are built from.
struct PictureInfo<'a> {
	idr: bool,
	/// How many IDR pictures came before this one.
	idr_id: u32,
	/// How many pictures after the IDR this one comes.
	count: u32,
	/// The surface its reconstruction is written to.
	recon: crate::bindings::VASurfaceID,
	reference: Option<Reference>,
	coded: &'a EncCodedBuffer,
	bitrate: u32,
}

/// The bitstream syntax of the stream being encoded.
#[expect(clippy::large_enum_variant, reason = "one per encoder, built once and never moved")]
enum Syntax {
	H264 {
		sps: Sps,
		pps: Pps,
		/// The packed header kinds the driver takes from us; it writes the rest.
		packed: u32,
	},
	H265 {
		stream: h265::Stream,
		/// The packed header kinds the driver takes from us; it writes the rest.
		packed: u32,
	},
}

/// A VA-API H.264 or H.265 encoder. Built once, fed NV12 frames, emits an Annex-B stream.
pub struct Encoder {
	config: Config,
	syntax: Syntax,

	// Source surface (reused; NV12 re-uploaded per frame) and a 2-deep
	// reconstructed surface ring (current + previous reference for IPPP).
	input: Option<Surface<()>>,
	/// The driver's NV12 image format, which [`Encoder::encode_nv12`] uploads through; `None` when it has none.
	nv12: Option<VAImageFormat>,
	recon: Vec<Surface<()>>,
	/// Reference from the previous encoded frame: (recon index, pictures after the IDR).
	reference: Option<(usize, u32)>,

	counter: u32,
	/// IDR pictures coded so far, so two in a row carry different H.264 `idr_pic_id`s.
	idrs: u32,

	/// The video processor converting and scaling DMA-BUF input, opened on the
	/// first frame that needs it.
	processor: Option<Processor>,
	/// Does the conversions it can on a queue that a game does not keep full.
	compute: Option<Compute>,
	compute_retry: Retry,
	/// Set by a bitrate change, and cleared by the next frame, which asks the
	/// driver to restart its rate controller at the new target.
	reset_rate_control: bool,
	rate_control: RateControl,
	/// The frame rate the rate control is told. See [`Encoder::set_frame_rate`].
	rate: u32,
	/// Under CBR, the budget banked since the rate control was last configured.
	banked: Banked,
	/// Reads back the H.264 slice headers the driver writes.
	headers: Parser,

	// Drop order: encode resources before the display they belong to.
	coded: EncCodedBuffer,
	context: Rc<Context>,
	_va_config: VaConfig,
	display: Display,
}

impl Encoder {
	/// Opens [`Config::device`], or the first render node that encodes [`Config::codec`] at the frame size, and sets up an encode session for `config`.
	///
	/// # Errors
	///
	/// Fails when the frame size is zero or odd or outside the driver's [`Limits`], when [`Config::qp`] is empty,
	/// reaches past [`MAX_QP`] or ends at 0, when libva cannot be loaded, when the named node cannot be opened
	/// or does not encode the codec (a named node is never swapped for
	/// another), when no node encodes it, and when the driver refuses the
	/// session or, for H.265, requires a coding tool this encoder does not write
	/// or takes no packed sequence header. H.264 also fails on a frame larger than
	/// the highest level (6.2) allows.
	pub fn new(mut config: Config) -> anyhow::Result<Self> {
		let (width, height) = (config.width, config.height);
		if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
			anyhow::bail!("a {width}x{height} frame, which 4:2:0 chroma needs nonzero and even");
		}
		// libva reads a zero ceiling as unset, so 0..=0 would lift the ceiling.
		// `is_empty` also refuses an exhausted range, whose bounds are unspecified.
		if config.qp.is_empty() || !(1..=MAX_QP).contains(config.qp.end()) {
			anyhow::bail!(
				"a QP range of {:?}, which needs a floor at or below a ceiling of 1 to {MAX_QP}",
				config.qp
			);
		}
		let codec = config.codec;
		let (device, display) = match config.device.take() {
			Some(device) => {
				let display = Display::open_drm_display(&device)
					.map_err(|e| anyhow::anyhow!("open DRM display {device:?}: {e:?}"))?;
				(device, display)
			}
			None => crate::display::open_first(|display| probe(display, codec)?.check(width, height))
				.map_err(|e| e.context(format!("find a render node that encodes {codec:?} at {width}x{height}")))?,
		};

		let entrypoint = encode_entrypoint(&display, codec)?;
		let rate_control = RateControl::pick(
			&display.query_vendor_string().unwrap_or_default(),
			config_attribute(
				&display,
				codec,
				entrypoint,
				VAConfigAttribType::VAConfigAttribRateControl,
			),
		);
		let mut attrs = vec![
			VAConfigAttrib {
				type_: VAConfigAttribType::VAConfigAttribRTFormat,
				value: VA_RT_FORMAT_YUV420,
			},
			VAConfigAttrib {
				type_: VAConfigAttribType::VAConfigAttribRateControl,
				value: rate_control.va(),
			},
		];
		// The parameter sets go out as packed headers, so the VUI (color, frame
		// buffering) and the level are ours. For H.264 that is the SPS and PPS;
		// iHD takes them without being told, and a driver that follows the spec
		// writes its own unless the config asks. For H.265 it is the VPS, SPS and
		// PPS as one sequence header. Each slice header is packed too, as ffmpeg
		// packs them; the driver writes the slice headers if it does not take
		// them. radeonsi needs them for H.264: it takes the slice's NAL header
		// from the packed one, and drops the packed parameter sets without one.
		let wanted = match codec {
			Codec::H264 => VA_ENC_PACKED_HEADER_SEQUENCE | VA_ENC_PACKED_HEADER_PICTURE | VA_ENC_PACKED_HEADER_SLICE,
			Codec::H265 => VA_ENC_PACKED_HEADER_SEQUENCE | VA_ENC_PACKED_HEADER_SLICE,
		};
		let packed = config_attribute(
			&display,
			codec,
			entrypoint,
			VAConfigAttribType::VAConfigAttribEncPackedHeaders,
		) & wanted;
		// VA's H.265 sequence parameters have no conformance window and carry no
		// VUI here, so an SPS the driver writes would lose the crop and the color.
		if codec == Codec::H265 && packed & VA_ENC_PACKED_HEADER_SEQUENCE == 0 {
			anyhow::bail!("the driver takes no packed H.265 sequence header, which the crop and color need");
		}
		if packed != 0 {
			attrs.push(VAConfigAttrib {
				type_: VAConfigAttribType::VAConfigAttribEncPackedHeaders,
				value: packed,
			});
		} else {
			tracing::warn!("the driver takes no packed {codec:?} headers; the stream carries the driver's own");
		}
		let mut va_config = display
			.create_config(attrs, profile(codec), entrypoint)
			.map_err(|e| anyhow::anyhow!("create VA config: {e:?}"))?;
		limits(&display, codec, entrypoint, &mut va_config)?.check(width, height)?;

		let syntax = match codec {
			Codec::H264 => {
				let (sps, pps) = build_sps_pps(&config)?;
				Syntax::H264 { sps, pps, packed }
			}
			Codec::H265 => Syntax::H265 {
				stream: h265::Stream::new(&display, entrypoint, &mut va_config, &config)?,
				packed,
			},
		};
		// H.264 sizes the context and its references to the frame, which has
		// always worked; H.265 to whole minimum coding blocks, as ffmpeg does,
		// and to the driver's surface alignment.
		let size = match &syntax {
			Syntax::H264 { .. } => (config.width, config.height),
			Syntax::H265 { stream, .. } => stream.coded(),
		};

		let context = display
			.create_context::<()>(&va_config, size.0, size.1, None, true)
			.map_err(|e| anyhow::anyhow!("create VA context: {e:?}"))?;

		let coded = context
			.create_enc_coded(coded_size(size))
			.map_err(|e| anyhow::anyhow!("create coded buffer: {e:?}"))?;

		let input = make_surface(&display, (config.width, config.height))?;
		let nv12 = display
			.query_image_formats()
			.map_err(|e| anyhow::anyhow!("query image formats: {e:?}"))?
			.into_iter()
			.find(|format| format.fourcc == VA_FOURCC_NV12);
		let recon = vec![make_surface(&display, size)?, make_surface(&display, size)?];

		tracing::info!(
			"opened VA-API {codec:?} encoder on {:?}: {}x{} @ {}fps, {} bps, {:?} rate control, low power: {}",
			device,
			config.width,
			config.height,
			config.framerate,
			config.bitrate,
			rate_control,
			entrypoint == VAEntrypoint::VAEntrypointEncSliceLP,
		);
		config.device = Some(device);
		Ok(Self {
			rate: config.framerate,
			config,
			syntax,
			input: Some(input),
			nv12,
			recon,
			reference: None,
			counter: 0,
			idrs: 0,
			headers: Parser::new(usize::MAX),
			processor: None,
			compute: Compute::open(display.node()),
			compute_retry: Retry::default(),
			reset_rate_control: false,
			rate_control,
			banked: Banked::default(),
			coded,
			context,
			_va_config: va_config,
			display,
		})
	}

	/// The frame rate the next pictures are budgeted at, for a source slower than [`Config::framerate`], which they
	/// are budgeted at until this is called. Rate control gives each picture the bitrate over it.
	pub fn set_frame_rate(&mut self, fps: u32) {
		self.rate = fps;
	}

	/// Encodes one tightly-packed NV12 frame, returning Annex-B (with the
	/// parameter sets inline on each IDR). `keyframe` forces an IDR.
	///
	/// # Errors
	///
	/// Fails when `nv12` is shorter than a frame at the encoder's size, when the
	/// driver has no NV12 image format, and when the upload or the encode fails.
	/// A picture the driver reports overflowing the coded buffer fails too,
	/// rather than return a truncated one, and so does one it codes to nothing. The frame is dropped: after a
	/// dropped P picture the next call predicts from the picture before it, and
	/// after a dropped IDR the next call is an IDR.
	pub fn encode_nv12(&mut self, nv12: &[u8], keyframe: bool) -> anyhow::Result<Vec<u8>> {
		let format = self
			.nv12
			.ok_or_else(|| anyhow::anyhow!("driver has no NV12 image format"))?;
		let mut input = self.input.take().expect("input surface present");
		let result = upload_nv12(format, &mut input, self.config.width, self.config.height, nv12)
			.and_then(|()| self.encode_surface(&input, keyframe));
		self.input = Some(input);
		result
	}

	/// Encodes one frame held in a DMA-BUF, returning Annex-B like
	/// [`encode_nv12`](Self::encode_nv12).
	///
	/// An NV12 buffer at the encoder's size, which the encoder reads without
	/// padding (whole macroblocks for H.264; for H.265, whole minimum coding
	/// blocks at the driver's surface alignment), and whose
	/// [`color`](DmaBuf::color) is the stream's or unknown, is imported and
	/// encoded in place. Any other mapped format or size goes through the video processor into the encoder's own surface
	/// first: scaled to the encoder's size and converted to [`Config::color`].
	/// A YUV buffer with no color of its own is taken to be in that space
	/// already. Nothing reaches the CPU on either path.
	///
	/// The macroblock condition is not a formality: the encoder reads whole
	/// macroblocks, so it reads 1088 rows of a 1080-row picture, and a producer
	/// that places the chroma plane right after the last visible luma row
	/// (PipeWire does) has nothing there to read.
	///
	/// The producer must have finished writing the buffer; this does not wait
	/// on its fence.
	///
	/// # Errors
	///
	/// Fails when the driver refuses to import the buffer (an unsupported
	/// modifier or layout), when the device has no video processor and the
	/// buffer needs one, and when the encode itself fails, as
	/// [`encode_nv12`](Self::encode_nv12) does on an overflow. The encoder stays
	/// usable after a refused import, so a caller can fall back to
	/// [`encode_nv12`](Self::encode_nv12) for the same frame.
	pub fn encode_dmabuf(&mut self, buffer: DmaBuf, keyframe: bool) -> anyhow::Result<Vec<u8>> {
		let fourcc = buffer
			.fourcc()
			.ok_or_else(|| anyhow::anyhow!("no VA-API format for DRM format {:#010x}", buffer.drm_format))?;
		let color = self.config.color;
		let size = (self.config.width, self.config.height);
		let unpadded = match &self.syntax {
			Syntax::H264 { .. } => size.0.is_multiple_of(16) && size.1.is_multiple_of(16),
			Syntax::H265 { stream, .. } => stream.coded() == size,
		};
		let in_place = fourcc == VA_FOURCC_NV12
			&& (buffer.width, buffer.height) == size
			&& unpadded
			&& buffer.color.is_none_or(|own| own == color);
		if in_place {
			let source = buffer.import(&self.display, Some(UsageHint::USAGE_HINT_ENCODER))?;
			return self.encode_surface(&source, keyframe);
		}

		let input_color = match is_rgb(fourcc) {
			true => None,
			false => Some(buffer.color.unwrap_or(color)),
		};
		let input = self.input.take().expect("input surface present");
		let converted = match self.compute_blit(&buffer, &input, input_color, color) {
			true => Ok(()),
			false => buffer
				.import(&self.display, Some(UsageHint::USAGE_HINT_VPP_READ))
				.and_then(|source| self.processor()?.blit(&source, &input, input_color, Some(color))),
		};
		let result = converted.and_then(|()| self.encode_surface(&input, keyframe));
		self.input = Some(input);
		result
	}

	/// Changes [`Config::bitrate`], in bits per second, from the next frame on.
	///
	/// The rate control parameters go out with every frame, so this neither
	/// forces an IDR nor rebuilds the session; the next frame also asks the
	/// driver to reset its rate controller. It then converges over its window,
	/// [`RATE_CONTROL_WINDOW_MS`].
	///
	/// The level in the SPS is not revisited, so a rate far above the one the
	/// stream opened with can exceed what that level allows.
	///
	/// # Errors
	///
	/// Fails for a bitrate of zero, in which case the old rate stays.
	pub fn set_bitrate(&mut self, bitrate: u32) -> anyhow::Result<()> {
		if bitrate == 0 {
			anyhow::bail!("a bitrate of zero");
		}
		if bitrate != self.config.bitrate {
			self.reset_rate_control = true;
		}
		self.config.bitrate = bitrate;
		Ok(())
	}

	/// Returns how the bitrate is spent, picked at open from what the driver offers.
	pub fn rate_control(&self) -> RateControl {
		self.rate_control
	}

	/// Returns the configuration in effect, including a bitrate changed since opening and the render node picked when none was named.
	pub fn config(&self) -> &Config {
		&self.config
	}

	/// Converts `source` into `input` on the compute queue, or returns `false` to leave it to the video processor.
	///
	/// A failure turns the compute queue off, and [`Retry`] opens it again later.
	fn compute_blit(&mut self, source: &DmaBuf, input: &Surface<()>, input_color: Option<Color>, color: Color) -> bool {
		if self.compute_retry.due(Instant::now()) {
			self.compute = Compute::open(self.display.node());
			if self.compute.is_none() {
				self.compute_retry.failed(Instant::now());
			}
		}
		let Some(compute) = &mut self.compute else {
			return false;
		};
		let result = input
			.export_prime_for_writing()
			.map_err(|e| anyhow::anyhow!("export the input surface: {e:?}"))
			.and_then(DmaBuf::from_prime)
			.and_then(|target| compute.blit(source, &target, input_color, Some(color)));
		result.unwrap_or_else(|err| {
			tracing::warn!("compute blit failed, back to the VA-API video processor: {err:#}");
			self.compute = None;
			self.compute_retry.failed(Instant::now());
			false
		})
	}

	/// Returns the video processor, opening it on first use.
	fn processor(&mut self) -> anyhow::Result<&Processor> {
		if self.processor.is_none() {
			self.processor = Some(Processor::with_display(self.display.clone())?);
		}
		Ok(self.processor.as_ref().expect("opened above"))
	}

	/// Encodes the picture in `source`, which must be NV12 at the encoder's size.
	/// Codes one picture. radeonsi's VCE writes a broken H.264 slice header when the
	/// header needs an emulation prevention byte, and a hardware decoder paints the
	/// top of that picture green, so such a picture is dropped and coded again as a
	/// keyframe.
	fn encode_surface<D: SurfaceMemoryDescriptor>(
		&mut self,
		source: &Surface<D>,
		keyframe: bool,
	) -> anyhow::Result<Vec<u8>> {
		let mut keyframe = keyframe;
		for _ in 0..=HEADER_RETRIES {
			let bitstream = self.encode_picture(source, keyframe)?;
			if !matches!(self.syntax, Syntax::H264 { .. }) || !slice_header_broken(&mut self.headers, &bitstream) {
				return Ok(bitstream);
			}
			tracing::debug!("the driver broke a slice header; coding the picture again as a keyframe");
			keyframe = true;
		}
		// Nothing may predict from a picture that never goes out.
		self.counter = 0;
		anyhow::bail!(
			"the driver broke the slice header {} times in a row",
			HEADER_RETRIES + 1
		)
	}

	fn encode_picture<D: SurfaceMemoryDescriptor>(
		&mut self,
		source: &Surface<D>,
		keyframe: bool,
	) -> anyhow::Result<Vec<u8>> {
		let is_idr = keyframe || self.counter.is_multiple_of(self.config.gop.get());
		if is_idr {
			// An IDR restarts the picture count and drops the reference.
			self.counter = 0;
			self.reference = None;
		}

		let recon_idx = (self.counter as usize) % self.recon.len();
		// The reference is the previous picture's reconstruction, for a P picture.
		let reference = match (is_idr, self.reference) {
			(false, Some((index, count))) => Some(Reference {
				surface: self.recon[index].id(),
				count,
			}),
			_ => None,
		};
		let info = PictureInfo {
			idr: is_idr,
			idr_id: self.idrs,
			count: self.counter,
			recon: self.recon[recon_idx].id(),
			reference,
			coded: &self.coded,
			bitrate: self.config.bitrate,
		};
		let buffers = match &self.syntax {
			Syntax::H264 { sps, pps, packed } => h264_buffers(sps, pps, &info, *packed)?,
			Syntax::H265 { stream, packed } => stream.buffers(&self.config, &info, *packed),
		};

		let mut picture = Picture::new(Rc::clone(&self.context), source);

		// VA-API spec buffer order: sequence, picture, slice, then packed headers,
		// then rate-control misc params.
		for buffer in buffers {
			picture.add_buffer(self.create(buffer)?);
		}

		let bits_per_second = self.config.bitrate;
		// libva reads a zero bound as unset. `new` refuses a ceiling of 0, and a
		// floor of 0 is no floor either way.
		let (min_qp, max_qp) = (*self.config.qp.start(), *self.config.qp.end());
		let rc = EncMiscParameterRateControl::new(
			bits_per_second,
			100,                    // target_percentage: VBR's target is its peak
			RATE_CONTROL_WINDOW_MS, // window_size (ms)
			// libva reads an initial QP of 0, 0..=1's midpoint, as unset too.
			u32::from(min_qp.midpoint(max_qp).max(1)),
			u32::from(min_qp),
			0, // basic_unit_size
			// Do not let rate control drop a frame to meet the bitrate. A live
			// encoder has already admitted this frame into the media timeline.
			// Nor pad a cheap one up to it: filler bits carry no picture.
			RcFlags::new(u32::from(self.reset_rate_control), 1, 1, 0, 0, 0, 0, 0, 0),
			0, // icq_quality_factor
			u32::from(max_qp),
			0, // quality_factor
			0, // target_frame_size
		);
		picture.add_buffer(self.create(BufferType::EncMiscParameter(EncMiscParameter::RateControl(rc)))?);
		// After the rate control parameters, which radeonsi reads as resetting the buffer.
		let hrd = hrd_size(bits_per_second, self.config.framerate);
		picture.add_buffer(self.create(BufferType::EncMiscParameter(EncMiscParameter::Hrd(
			EncMiscParameterHRD::new(hrd, hrd),
		)))?);

		// The HRD above stays sized for the declared rate: a slow source gets the same largest picture.
		// One less while nudged, see [`Banked`].
		let rate = self.banked.declared(self.rate);
		let framerate = EncMiscParameterFrameRate::new(rate, 0);
		picture.add_buffer(self.create(BufferType::EncMiscParameter(EncMiscParameter::FrameRate(framerate)))?);

		let picture = picture.begin().map_err(|e| anyhow::anyhow!("picture begin: {e:?}"))?;
		let picture = picture.render().map_err(|e| anyhow::anyhow!("picture render: {e:?}"))?;
		let picture = picture.end().map_err(|e| anyhow::anyhow!("picture end: {e:?}"))?;
		// Sync (PictureEnd -> PictureSync) so the source is no longer read and
		// the coded buffer is ready.
		picture
			.sync()
			.map_err(|(e, _)| anyhow::anyhow!("picture sync: {e:?}"))?;

		// The reconstructed surface syncs implicitly; read the coded bitstream.
		let bitstream = self.read_coded()?;
		if self.rate_control == RateControl::Constant {
			self.banked.coded(bits_per_second, rate, bitstream.len(), is_idr);
		}
		self.reference = Some((recon_idx, self.counter));
		self.counter += 1;
		self.idrs = self.idrs.wrapping_add(u32::from(is_idr));
		self.reset_rate_control = false;
		Ok(bitstream)
	}

	fn create(&self, buffer: BufferType) -> anyhow::Result<crate::Buffer> {
		self.context
			.create_buffer(buffer)
			.map_err(|e| anyhow::anyhow!("create VA buffer: {e:?}"))
	}

	fn read_coded(&self) -> anyhow::Result<Vec<u8>> {
		let mapped = MappedCodedBuffer::new(&self.coded).map_err(|e| anyhow::anyhow!("map coded buffer: {e:?}"))?;
		concat_coded(mapped.iter().map(|segment| (segment.status, segment.buf)))
	}
}

/// Joins the coded segments, refusing a picture a driver reports it cut off at
/// the end of the coded buffer: a decoder would show garbage and predict from
/// it. radeonsi reports no such cut, which [`coded_size`] leaves no room for.
fn concat_coded<'a>(segments: impl IntoIterator<Item = (u32, &'a [u8])>) -> anyhow::Result<Vec<u8>> {
	let mut out = Vec::new();
	for (status, buf) in segments {
		if status & crate::bindings::VA_CODED_BUF_STATUS_SLICE_OVERFLOW_MASK != 0 {
			anyhow::bail!("the coded picture overflowed its buffer");
		}
		out.extend_from_slice(buf);
	}
	// No picture is ever skipped here, so nothing coded is a failure: passed on,
	// it would freeze the stream without a word.
	anyhow::ensure!(!out.is_empty(), "the driver coded nothing");
	Ok(out)
}

/// Returns whether the driver broke the first H.264 slice header of `annexb`,
/// seen as an emulation prevention byte inside it.
///
/// `headers` is the stream's parser, which keeps its parameter sets. The slice
/// data escapes too, a still picture's right after the header, so the header's
/// own length bounds the search. One that does not even parse is searched as far
/// as the longest header goes.
fn slice_header_broken(headers: &mut Parser, annexb: &[u8]) -> bool {
	let mut rest = annexb;
	while let Ok(Some(nal)) = kodecs_h264::split_annex_b(&mut rest, usize::MAX) {
		match nal.first().map(|byte| byte & 0x1f) {
			Some(7 | 8) => drop(headers.parse(nal)),
			Some(1 | 5) => {
				let bytes = match headers.parse(nal) {
					Ok(Unit::Slice { header, .. }) => header.header_bit_size.div_ceil(8),
					_ => SLICE_HEADER_LIMIT,
				};
				// The third byte of `00 00 03` has to come before the header ends.
				return nal.windows(3).take(bytes.saturating_sub(2)).any(|w| w == [0, 0, 3]);
			}
			_ => {}
		}
	}
	false
}

/// The frame sizes a driver encodes a codec at, as [`probe`] reports them.
///
/// Each bound is `None` where the driver names none, which leaves it unknown
/// rather than zero. The driver holds the size the frame is coded at to them,
/// which for H.265 is the frame rounded up to whole minimum coding blocks and
/// to the surface alignment, so compare a frame with [`Limits::check`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
	pub min_width: Option<u32>,
	pub min_height: Option<u32>,
	pub max_width: Option<u32>,
	pub max_height: Option<u32>,
	/// The multiple, across and down, a frame is rounded up to when it is coded.
	round: (u32, u32),
}

impl Limits {
	/// Checks that the driver encodes a `width` by `height` frame.
	///
	/// # Errors
	///
	/// Fails naming the bound that the frame, at the size it is coded at, breaks.
	pub fn check(&self, width: u32, height: u32) -> anyhow::Result<()> {
		let round = |size: u32, to: u32| size.checked_next_multiple_of(to).unwrap_or(u32::MAX);
		let coded = (round(width, self.round.0), round(height, self.round.1));
		let at = match coded == (width, height) {
			true => String::new(),
			false => format!(" (coded {}x{})", coded.0, coded.1),
		};
		for (axis, size, min, max) in [
			("width", coded.0, self.min_width, self.max_width),
			("height", coded.1, self.min_height, self.max_height),
		] {
			if let Some(min) = min.filter(|&min| size < min) {
				anyhow::bail!("a {width}x{height} frame{at} is under the driver's minimum encode {axis} of {min}");
			}
			if let Some(max) = max.filter(|&max| size > max) {
				anyhow::bail!("a {width}x{height} frame{at} is over the driver's maximum encode {axis} of {max}");
			}
		}
		Ok(())
	}
}

/// Returns the frame sizes `display`'s driver encodes `codec` at, which is what [`Encoder::new`] checks of a render node.
///
/// # Errors
///
/// Fails when the driver offers neither the full nor the low-power Main
/// profile encode entrypoint for `codec`, refuses an encode config for it, or
/// cannot be asked, and for H.265 when it requires a coding tool this encoder
/// does not write.
pub fn probe(display: &Display, codec: Codec) -> anyhow::Result<Limits> {
	let entrypoint = encode_entrypoint(display, codec)?;
	let attrs = vec![VAConfigAttrib {
		type_: VAConfigAttribType::VAConfigAttribRTFormat,
		value: VA_RT_FORMAT_YUV420,
	}];
	let mut va_config = display
		.create_config(attrs, profile(codec), entrypoint)
		.map_err(|e| anyhow::anyhow!("create {codec:?} encode config: {e:?}"))?;
	limits(display, codec, entrypoint, &mut va_config)
}

/// Returns the [`Limits`] of `va_config`, an encode config for `codec` at `entrypoint`.
fn limits(
	display: &Display,
	codec: Codec,
	entrypoint: VAEntrypoint::Type,
	va_config: &mut VaConfig,
) -> anyhow::Result<Limits> {
	let mut bound = |type_: VASurfaceAttribType::Type| -> anyhow::Result<Option<u32>> {
		let values = va_config
			.query_surface_attributes_by_type(type_)
			.map_err(|e| anyhow::anyhow!("query {codec:?} encode surface attributes: {e:?}"))?;
		Ok(match values.first() {
			Some(&GenericValue::Integer(value)) => u32::try_from(value).ok().filter(|&value| value > 0),
			_ => None,
		})
	};
	let (min_width, min_height, max_width, max_height) = (
		bound(VASurfaceAttribType::VASurfaceAttribMinWidth)?,
		bound(VASurfaceAttribType::VASurfaceAttribMinHeight)?,
		bound(VASurfaceAttribType::VASurfaceAttribMaxWidth)?,
		bound(VASurfaceAttribType::VASurfaceAttribMaxHeight)?,
	);
	let round = match codec {
		Codec::H264 => (1, 1),
		Codec::H265 => h265::round(display, entrypoint, va_config)?,
	};
	Ok(Limits {
		min_width,
		min_height,
		max_width,
		max_height,
		round,
	})
}

/// Returns the VA profile `codec` is encoded in.
fn profile(codec: Codec) -> VAProfile::Type {
	match codec {
		Codec::H264 => VAProfile::VAProfileH264Main,
		Codec::H265 => h265::PROFILE,
	}
}

/// Returns the entrypoint to encode `codec` with: the full one, or the low-power one where it is all there is.
///
/// Some Intel parts expose encode only through `VAEntrypointEncSliceLP`.
fn encode_entrypoint(display: &Display, codec: Codec) -> anyhow::Result<VAEntrypoint::Type> {
	let entrypoints = display
		.query_config_entrypoints(profile(codec))
		.map_err(|e| anyhow::anyhow!("query {codec:?} Main entrypoints: {e:?}"))?;
	[VAEntrypoint::VAEntrypointEncSlice, VAEntrypoint::VAEntrypointEncSliceLP]
		.into_iter()
		.find(|entrypoint| entrypoints.contains(entrypoint))
		.ok_or_else(|| anyhow::anyhow!("the device has no {codec:?} Main encode entrypoint"))
}

/// Returns the bits of attribute `type_` the driver offers for encoding `codec`, or none when it does not say.
fn config_attribute(
	display: &Display,
	codec: Codec,
	entrypoint: VAEntrypoint::Type,
	type_: VAConfigAttribType::Type,
) -> u32 {
	let mut attrs = [VAConfigAttrib { type_, value: 0 }];
	if display
		.get_config_attributes(profile(codec), entrypoint, &mut attrs)
		.is_err()
		|| attrs[0].value & VA_ATTRIB_NOT_SUPPORTED != 0
	{
		return 0;
	}
	attrs[0].value
}

/// Returns the lowest H.264 level, from 4 up, whose frame size, frame shape, and macroblock rate
/// cover the stream.
///
/// Only those limits: the level's maximum bitrate is not checked.
///
/// Level 4 is the floor because it was the fixed level before, and decoders
/// take the DPB size from `max_dec_frame_buffering` rather than from the level,
/// so a lower one would buy nothing. Above 1080p (a 1440p or 4K screen share) a
/// fixed level 4 would declare a stream its decoder may refuse.
fn level(width: u32, height: u32, framerate: u32) -> Level {
	// H.264 Table A-1: (level, MaxMBPS, MaxFS).
	const LEVELS: [(Level, u64, u64); 8] = [
		(Level::L4, 245_760, 8_192),
		(Level::L4_2, 522_240, 8_704),
		(Level::L5, 589_824, 22_080),
		(Level::L5_1, 983_040, 36_864),
		(Level::L5_2, 2_073_600, 36_864),
		(Level::L6, 4_177_920, 139_264),
		(Level::L6_1, 8_355_840, 139_264),
		(Level::L6_2, 16_711_680, 139_264),
	];
	let (width_mbs, height_mbs) = (u64::from(width.div_ceil(16)), u64::from(height.div_ceil(16)));
	let frame = width_mbs * height_mbs;
	let rate = frame * u64::from(framerate.max(1));
	// A.3.1 also bounds each side: PicWidthInMbs² and FrameHeightInMbs² <= 8 * MaxFS.
	let side = width_mbs.max(height_mbs);
	LEVELS
		.into_iter()
		.find(|&(_, max_rate, max_frame)| frame <= max_frame && side * side <= 8 * max_frame && rate <= max_rate)
		.map(|(level, _, _)| level)
		.unwrap_or(Level::L6_2)
}

/// How long the compute queue stays off after a failure.
const RETRY_AFTER: Duration = Duration::from_secs(10);
/// How many times a failed compute queue is opened again.
const RETRIES: u32 = 3;

/// When to try again something that failed. A GPU reset or a moment out of
/// memory passes; a driver that cannot do the work fails every time.
// shortcut: four failures over the encoder's life turn it off for good, forget
// the count after a stretch of good blits if long broadcasts run out of them.
#[derive(Default)]
struct Retry {
	failures: u32,
	at: Option<Instant>,
}

impl Retry {
	fn failed(&mut self, now: Instant) {
		self.failures += 1;
		self.at = (self.failures <= RETRIES).then(|| now + RETRY_AFTER);
	}

	/// Returns `true` once per failure, when its pause is over.
	fn due(&mut self, now: Instant) -> bool {
		let due = self.at.is_some_and(|at| now >= at);
		if due {
			self.at = None;
		}
		due
	}
}

/// Banked budget, in bits, at which the declared frame rate is nudged at 10 Mbit/s and above; below, the same 6.7 s
/// of budget, safe whether the driver's limit is fixed or follows the bitrate. Half of it on a keyframe: a nudge
/// restarts the rate control with an empty bank, and a keyframe soon after comes out starved.
const BANKED_LIMIT: u64 = 1 << 26;

/// The budget CBR has banked since it was last configured. radeonsi's VCE keeps what pictures leave unspent, and
/// past about 133 Mbit of it (RX 580, 1080p at 10 Mbit/s and 720p at 6) the quantizer climbs from 24 to 36 while the stream stays
/// under its bitrate, motion falling from 41 to 25 dB with no recovery in 240 s. Its reset flag does nothing; a new
/// frame rate configures the rate control again, so the rate declared moves by one picture a second and back.
#[derive(Default)]
struct Banked {
	bits: u64,
	nudged: bool,
}

impl Banked {
	/// The frame rate to declare for a source at `rate`.
	fn declared(&self, rate: u32) -> u32 {
		if self.nudged && rate > 1 { rate - 1 } else { rate }
	}

	/// Counts a picture of `bytes` bytes, budgeted at `bitrate` over `rate` pictures a second.
	fn coded(&mut self, bitrate: u32, rate: u32, bytes: usize, keyframe: bool) {
		let budget = u64::from(bitrate / rate.max(1));
		self.bits = (self.bits + budget).saturating_sub(bytes as u64 * 8);
		let limit = (BANKED_LIMIT * u64::from(bitrate) / 10_000_000).min(BANKED_LIMIT);
		if self.bits >= limit >> u32::from(keyframe) {
			*self = Self {
				bits: 0,
				nudged: !self.nudged,
			};
		}
	}
}

/// Returns the HRD buffer in bits for `bitrate`: [`HRD_FRAMES`] frames of it.
fn hrd_size(bitrate: u32, framerate: u32) -> u32 {
	(u64::from(bitrate) * u64::from(HRD_FRAMES) / u64::from(framerate.max(1))).min(u64::from(u32::MAX)) as u32
}

/// Returns the coded buffer size in bytes for a `size` picture: twice its raw
/// NV12 macroblocks plus 64 KiB of headers, as FFmpeg sizes it.
///
/// No bitrate bounds a picture: rate control lets one run over, and a driver
/// that runs out of buffer can return the truncated picture as if whole, as
/// radeonsi does. A 4K noise keyframe at QP 8 codes to about 15 MB, inside
/// this 25 MB.
fn coded_size(size: (u32, u32)) -> usize {
	let (width, height) = (
		size.0.next_multiple_of(16) as usize,
		size.1.next_multiple_of(16) as usize,
	);
	3 * width * height + (1 << 16)
}

/// Returns whether the VA fourcc `fourcc` is packed RGB, which has no YUV matrix of its own.
fn is_rgb(fourcc: u32) -> bool {
	matches!(
		fourcc,
		VA_FOURCC_BGRX | VA_FOURCC_BGRA | VA_FOURCC_RGBX | VA_FOURCC_RGBA | VA_FOURCC_XRGB | VA_FOURCC_ARGB
	)
}

/// Allocate one NV12 encode surface.
fn make_surface(display: &Display, (width, height): (u32, u32)) -> anyhow::Result<Surface<()>> {
	let mut surfaces = display
		.create_surfaces::<()>(
			VA_RT_FORMAT_YUV420,
			Some(VA_FOURCC_NV12),
			width,
			height,
			Some(UsageHint::USAGE_HINT_ENCODER),
			vec![()],
		)
		.map_err(|e| anyhow::anyhow!("create surface: {e:?}"))?;
	surfaces.pop().ok_or_else(|| anyhow::anyhow!("no surface created"))
}

/// Uploads tightly-packed NV12 into `surface` through an image in `format`,
/// honoring the image's per-plane offsets and pitches, without reading the
/// surface back first.
fn upload_nv12(
	format: VAImageFormat,
	surface: &mut Surface<()>,
	width: u32,
	height: u32,
	data: &[u8],
) -> anyhow::Result<()> {
	let (w, h) = (width as usize, height as usize);
	let luma = w * h;
	let expected = luma + w * (h / 2);
	if data.len() < expected {
		anyhow::bail!("NV12 frame is {} bytes, {width}x{height} needs {expected}", data.len());
	}

	let mut image =
		ImageMut::create_uninitialized(surface, format).map_err(|e| anyhow::anyhow!("create image: {e:?}"))?;
	let va_image = *image.image();
	let dest: &mut [u8] = image.as_mut();
	let planes = [(&data[..luma], h), (&data[luma..expected], h / 2)];
	for (plane, (src, rows)) in planes.into_iter().enumerate() {
		let (offset, pitch) = (va_image.offsets[plane] as usize, va_image.pitches[plane] as usize);
		fill_plane(dest, offset, pitch, src, w, rows)?;
	}
	image.put().map_err(|e| anyhow::anyhow!("put image: {e:?}"))
}

/// Copies `rows` rows of `width` bytes from tightly packed `src` into the image
/// plane at `offset` with `pitch` bytes per row, failing when the plane does
/// not hold them.
fn fill_plane(
	dst: &mut [u8],
	offset: usize,
	pitch: usize,
	src: &[u8],
	width: usize,
	rows: usize,
) -> anyhow::Result<()> {
	if rows == 0 || width == 0 {
		return Ok(());
	}
	// The last row needs only `width` bytes, not a whole pitch.
	let end = (rows - 1)
		.checked_mul(pitch)
		.and_then(|start| start.checked_add(offset)?.checked_add(width));
	if pitch < width || end.is_none_or(|end| end > dst.len()) {
		anyhow::bail!("VA image plane (offset {offset}, pitch {pitch}) does not hold {rows} rows of {width} bytes");
	}
	for (row, src) in src.chunks_exact(width).take(rows).enumerate() {
		let start = offset + row * pitch;
		dst[start..start + width].copy_from_slice(src);
	}
	Ok(())
}

/// Build the SPS/PPS for a low-latency IPPP stream. Ported from
/// discord/cros-codecs `LowDelayH264Delegate::new_sequence` (BSD-3-Clause).
///
/// Fails when the frame is larger than the highest level allows.
fn build_sps_pps(config: &Config) -> anyhow::Result<(Sps, Pps)> {
	let (primaries, transfer, matrix) = config.color.vui();
	let vui = Vui {
		aspect_ratio: Some(AspectRatio {
			idc: 1, // 1:1, square samples (Table E-1)
			sar_width: 0,
			sar_height: 0,
		}),
		overscan_appropriate: None,
		video_signal: Some(VideoSignal {
			video_format: 5, // unspecified, what a decoder infers when it is absent
			full_range: config.color.full_range,
			colour: Some(Colour {
				primaries,
				transfer,
				matrix,
			}),
		}),
		chroma_loc: None,
		timing: Some(Timing {
			num_units_in_tick: 1,
			// A frame rate of 0 (unknown) writes 1, as the H.265 VUI does, since a zero time_scale is invalid.
			time_scale: config.framerate.max(1) * 2,
			fixed_frame_rate: false,
		}),
		nal_hrd: None,
		vcl_hrd: None,
		low_delay_hrd: false,
		pic_struct_present: false,
		// E.2.1's inferred values, but for the reordering and buffering an IPPP
		// stream needs.
		restriction: Some(Restriction {
			motion_vectors_over_pic_boundaries: true,
			max_bytes_per_pic_denom: 2,
			max_bits_per_mb_denom: 1,
			log2_max_mv_length_horizontal: 16,
			log2_max_mv_length_vertical: 16,
			max_num_reorder_frames: 0,
			max_dec_frame_buffering: 1,
		}),
	};
	let sps = SpsBuilder::new(Profile::Main, level(config.width, config.height, config.framerate))
		.log2_max_frame_num(LIMIT.ilog2() as u8)
		.pic_order_cnt(PicOrderCnt::Lsb {
			log2_max_lsb: (LIMIT * 2).ilog2() as u8,
		})
		.max_num_ref_frames(1)
		.resolution(config.width, config.height)
		.vui(vui)
		.build()
		.context("build the SPS")?;

	let pps = PpsBuilder::new(&sps)
		.entropy_coding_mode(true)
		.deblocking_filter_control_present(true)
		.build()
		.context("build the PPS")?;

	Ok((sps, pps))
}

/// Returns the parameter buffers of one H.264 picture, then the packed headers the driver takes: the SPS and PPS on an IDR, and the slice header.
fn h264_buffers(sps: &Sps, pps: &Pps, picture: &PictureInfo<'_>, packed: u32) -> anyhow::Result<Vec<BufferType>> {
	let meta = FrameMeta::new(picture.count);
	// Every picture is a short-term reference, an IDR the strongest.
	let (slice_type, nal) = match picture.idr {
		true => (
			SliceType::I,
			NaluHeader {
				ref_idc: 3,
				type_: NaluType::SliceIdr,
			},
		),
		false => (
			SliceType::P,
			NaluHeader {
				ref_idc: 1,
				type_: NaluType::Slice,
			},
		),
	};
	let mut builder = SliceHeaderBuilder::new(sps, pps, slice_type)
		.frame_num(meta.frame_num)
		.pic_order_cnt_lsb(meta.poc % (LIMIT * 2));
	if picture.idr {
		// Only consecutive IDRs must differ.
		builder = builder.idr_pic_id(picture.idr_id % 2);
	}
	let header = builder.build(nal).context("build the slice header")?;
	let macroblocks = sps.width_mbs * sps.height_mbs;
	let reference = picture
		.reference
		.map(|reference| (reference.surface, FrameMeta::new(reference.count)));

	let mut buffers = vec![
		build_enc_seq_param(sps, picture.bitrate, LIMIT, 0),
		build_enc_pic_param(pps, picture.coded, picture.recon, meta, picture.idr, reference),
		build_enc_slice_param(pps, &header, reference, macroblocks),
	];
	if picture.idr && packed & VA_ENC_PACKED_HEADER_SEQUENCE != 0 {
		buffers.extend(packed_parameter_sets(sps, pps)?);
	}
	if packed & VA_ENC_PACKED_HEADER_SLICE != 0 {
		let mut out = Vec::new();
		let trailing = header
			.write(nal, sps, pps, &mut out)
			.context("write the slice header")?;
		// The slice data follows the header's last bit, not its padded last byte.
		let bits = out.len() * 8 - usize::from(trailing);
		buffers.extend(packed_header(EncPackedHeaderType::Slice, &out, bits));
	}
	Ok(buffers)
}

/// Returns the SPS and PPS as packed headers, which go out with every IDR.
fn packed_parameter_sets(sps: &Sps, pps: &Pps) -> anyhow::Result<[BufferType; 4]> {
	let mut sps_nal = Vec::new();
	sps.write(3, &mut sps_nal).context("write the SPS")?;
	let mut pps_nal = Vec::new();
	pps.write(3, &mut pps_nal).context("write the PPS")?;

	let [sps_param, sps_data] = packed_header(EncPackedHeaderType::Sequence, &sps_nal, sps_nal.len() * 8);
	let [pps_param, pps_data] = packed_header(EncPackedHeaderType::Picture, &pps_nal, pps_nal.len() * 8);
	Ok([sps_param, sps_data, pps_param, pps_data])
}

fn build_invalid_pic() -> PictureH264 {
	PictureH264::new(VA_INVALID_ID, 0, VA_PICTURE_H264_INVALID, 0, 0)
}

fn build_h264_pic(surface_id: u32, meta: FrameMeta) -> PictureH264 {
	PictureH264::new(
		surface_id,
		meta.frame_num,
		VA_PICTURE_H264_SHORT_TERM_REFERENCE,
		meta.poc as i32,
		meta.poc as i32,
	)
}

/// Ported from cros-codecs `build_enc_seq_param` (BSD-3-Clause).
fn build_enc_seq_param(sps: &Sps, bits_per_second: u32, intra_period: u32, ip_period: u32) -> BufferType {
	let PicOrderCnt::Lsb { log2_max_lsb } = sps.pic_order_cnt else {
		unreachable!("build_sps_pps writes picture order count type 0")
	};
	let seq_fields = H264EncSeqFields::new(
		1, // chroma_format_idc: 4:2:0
		1, // frame_mbs_only_flag
		0, // mb_adaptive_frame_field_flag
		sps.scaling.is_some() as u32,
		sps.direct_8x8_inference as u32,
		u32::from(sps.log2_max_frame_num - 4),
		0, // pic_order_cnt_type
		u32::from(log2_max_lsb - 4),
		0, // delta_pic_order_always_zero_flag
	);

	// VA takes the offsets in 4:2:0 crop units, two luma samples each.
	let frame_crop = sps
		.crop
		.map(|crop| H264EncFrameCropOffsets::new(crop.left / 2, crop.right / 2, crop.top / 2, crop.bottom / 2));

	let vui = sps.vui.as_ref();
	let aspect_ratio = vui.and_then(|vui| vui.aspect_ratio);
	let timing = vui.and_then(|vui| vui.timing);
	let restriction = vui.and_then(|vui| vui.restriction);
	let vui_fields = vui.map(|vui| {
		H264VuiFields::new(
			aspect_ratio.is_some() as u32,
			timing.is_some() as u32,
			restriction.is_some() as u32,
			restriction.map_or(0, |r| u32::from(r.log2_max_mv_length_horizontal)),
			restriction.map_or(0, |r| u32::from(r.log2_max_mv_length_vertical)),
			timing.is_some_and(|t| t.fixed_frame_rate) as u32,
			vui.low_delay_hrd as u32,
			restriction.is_some_and(|r| r.motion_vectors_over_pic_boundaries) as u32,
		)
	});

	// The parser bounds the frame to 1055 macroblocks a side.
	BufferType::EncSequenceParameter(EncSequenceParameter::H264(EncSequenceParameterBufferH264::new(
		sps.id,
		sps.level.value(),
		intra_period,
		intra_period,
		ip_period,
		bits_per_second,
		u32::from(sps.max_num_ref_frames),
		sps.width_mbs as u16,
		sps.height_mbs as u16,
		&seq_fields,
		0, // bit_depth_luma_minus8
		0, // bit_depth_chroma_minus8
		0,
		0,
		0,
		[0; 256],
		frame_crop,
		vui_fields,
		aspect_ratio.map_or(0, |a| a.idc),
		aspect_ratio.map_or(0, |a| u32::from(a.sar_width)),
		aspect_ratio.map_or(0, |a| u32::from(a.sar_height)),
		timing.map_or(0, |t| t.num_units_in_tick),
		timing.map_or(0, |t| t.time_scale),
	)))
}

/// Ported from cros-codecs `build_enc_pic_param` (BSD-3-Clause).
fn build_enc_pic_param(
	pps: &Pps,
	coded: &EncCodedBuffer,
	recon_id: u32,
	meta: FrameMeta,
	is_idr: bool,
	reference: Option<(u32, FrameMeta)>,
) -> BufferType {
	let pic_fields = H264EncPicFields::new(
		is_idr as u32,
		1, // reference_pic_flag: this frame is a short-term reference
		pps.entropy_coding_mode as u32,
		pps.weighted_pred as u32,
		u32::from(pps.weighted_bipred_idc),
		pps.constrained_intra_pred as u32,
		pps.transform_8x8_mode as u32,
		pps.deblocking_filter_control_present as u32,
		pps.redundant_pic_cnt_present as u32,
		0,
		pps.scaling.is_some() as u32,
	);

	let curr_pic = build_h264_pic(recon_id, meta);
	let mut reference_frames: [PictureH264; 16] = std::array::from_fn(|_| build_invalid_pic());
	if let Some((id, m)) = reference {
		reference_frames[0] = build_h264_pic(id, m);
	}

	// The parser bounds each value to the VA field's range.
	BufferType::EncPictureParameter(EncPictureParameter::H264(EncPictureParameterBufferH264::new(
		curr_pic,
		reference_frames,
		coded.id(),
		pps.id,
		pps.sps_id,
		0,
		meta.frame_num as u16,
		pps.pic_init_qp as u8,
		pps.num_ref_idx_l0_default_active - 1,
		pps.num_ref_idx_l1_default_active - 1,
		pps.chroma_qp_index_offset as i8,
		pps.second_chroma_qp_index_offset as i8,
		&pic_fields,
	)))
}

/// Ported from cros-codecs `build_enc_slice_param` (BSD-3-Clause), simplified for
/// IPPP (no weighted prediction, single reference in list 0).
fn build_enc_slice_param(
	pps: &Pps,
	header: &SliceHeader,
	reference: Option<(u32, FrameMeta)>,
	num_macroblocks: u32,
) -> BufferType {
	let mut ref_pic_list_0: [PictureH264; 32] = std::array::from_fn(|_| build_invalid_pic());
	if let Some((id, m)) = reference {
		ref_pic_list_0[0] = build_h264_pic(id, m);
	}
	let ref_pic_list_1: [PictureH264; 32] = std::array::from_fn(|_| build_invalid_pic());

	// The header holds the counts in effect, the PPS's defaults unless it
	// overrides them; an I slice uses neither, and no B slice is written.
	let override_counts =
		header.slice_type == SliceType::P && header.num_ref_idx_l0_active != pps.num_ref_idx_l0_default_active;
	let (l0, l1) = match override_counts {
		true => (header.num_ref_idx_l0_active, header.num_ref_idx_l1_active),
		false => (pps.num_ref_idx_l0_default_active, pps.num_ref_idx_l1_default_active),
	};

	// The parser bounds each value to the VA field's range.
	BufferType::EncSliceParameter(EncSliceParameter::H264(EncSliceParameterBufferH264::new(
		header.first_mb_in_slice,
		num_macroblocks,
		VA_INVALID_ID,
		header.slice_type_raw % 5,
		pps.id,
		header.idr_pic_id.unwrap_or(0) as u16,
		header.pic_order_cnt_lsb as u16,
		header.delta_pic_order_cnt_bottom,
		header.delta_pic_order_cnt,
		header.direct_spatial_mv_pred as u8,
		override_counts as u8,
		l0.saturating_sub(1),
		l1.saturating_sub(1),
		ref_pic_list_0,
		ref_pic_list_1,
		0,
		0,
		0,
		[0i16; 32],
		[0i16; 32],
		0,
		[[0i16; 2]; 32],
		[[0i16; 2]; 32],
		0,
		[0i16; 32],
		[0i16; 32],
		0,
		[[0i16; 2]; 32],
		[[0i16; 2]; 32],
		header.cabac_init_idc,
		(header.slice_qp - pps.pic_init_qp) as i8,
		header.disable_deblocking_filter_idc,
		header.slice_alpha_c0_offset_div2 as i8,
		header.slice_beta_offset_div2 as i8,
	)))
}

/// Returns the packed-header parameter and data buffers for the first `bits` of `data`, a NAL unit that carries its own emulation prevention.
fn packed_header(kind: EncPackedHeaderType, data: &[u8], bits: usize) -> [BufferType; 2] {
	let param = BufferType::EncPackedHeaderParameter(EncPackedHeaderParameter::new(kind, bits as u32, true));
	let payload = BufferType::EncPackedHeaderData(data.to_vec());
	[param, payload]
}

#[cfg(test)]
mod tests {
	/// radeonsi's CBR breaks once about 130 Mbit of budget go unspent, so the declared rate must change well before
	/// that, after some seconds of budget at a lower bitrate, and only then: every change costs a reconfiguration.
	#[test]
	fn the_declared_rate_changes_before_too_much_budget_is_banked() {
		// Pictures of `bytes` until the declared rate changes, and the budget left unspent until then.
		let until_changed = |banked: &mut super::Banked, bitrate: u32, rate: u32, bytes: usize| {
			let was = banked.declared(rate);
			let mut unspent = 0u64;
			(1..=10_000).find_map(|n| {
				let declared = banked.declared(rate);
				unspent += u64::from(bitrate / declared).saturating_sub(bytes as u64 * 8);
				banked.coded(bitrate, declared, bytes, false);
				(banked.declared(rate) != was).then_some((n, unspent))
			})
		};
		// A still screen on the 1080p and 480p rungs, then again from the nudged rate back to the plain one.
		for (bitrate, rate, bytes) in [(10_000_000, 60, 8_000), (3_000_000, 40, 3_000)] {
			let mut banked = super::Banked::default();
			for declared in [rate - 1, rate] {
				let (_, unspent) = until_changed(&mut banked, bitrate, rate, bytes).expect("a still screen changes it");
				assert_eq!(banked.declared(rate), declared);
				let seconds = unspent as f64 / f64::from(bitrate);
				assert!((3.0..10.0).contains(&seconds) && unspent < 100_000_000, "{bitrate}: {unspent}");
			}
		}
		// A source at 30 pictures a second banks twice as much a picture, so it changes sooner.
		let (slow, unspent) = until_changed(&mut super::Banked::default(), 10_000_000, 30, 1_000).expect("at 30 too");
		assert!(slow < 250 && unspent < 100_000_000, "{slow} {unspent}");
		// Pictures that spend their budget bank nothing.
		assert_eq!(until_changed(&mut super::Banked::default(), 10_000_000, 60, 21_000), None);
		// A keyframe changes it at half the budget, to leave the next keyframe the longest way off.
		let mut banked = super::Banked {
			bits: super::BANKED_LIMIT / 2,
			nudged: false,
		};
		banked.coded(10_000_000, 60, 20_000, false);
		assert_eq!(banked.declared(60), 60);
		banked.coded(10_000_000, 60, 0, true);
		assert_eq!(banked.declared(60), 59);
		// No rate to nudge.
		assert_eq!(super::Banked { bits: 0, nudged: true }.declared(1), 1);
	}

	use std::path::PathBuf;
	use std::process::Command;

	use super::*;
	use crate::dmabuf::DmaBuf;
	use crate::testing::{blank_surface, ffmpeg_decode, image_format, nv12_frame, surface_with, temp_path};
	use crate::{VA_RT_FORMAT_RGB32, VA_RT_FORMAT_YUV420};

	// A size every driver encodes: radeonsi's H.265 minimum on VCN 5 is 384 wide.
	const WIDTH: u32 = 640;
	const HEIGHT: u32 = 480;
	const CODECS: [Codec; 2] = [Codec::H264, Codec::H265];

	fn config(codec: Codec) -> Config {
		Config {
			codec,
			..crate::testing::encode_config(WIDTH, HEIGHT, 2_000_000, 30)
		}
	}

	/// Told the rate of a source at half the declared one, it still gets its bitrate.
	#[test]
	#[ignore = "requires a VA-API render node"]
	fn a_slower_source_keeps_its_bitrate() {
		const BITRATE: u32 = 4_000_000;
		let mut encoder = encoder(Config {
			framerate: 60,
			..crate::testing::encode_config(WIDTH, HEIGHT, BITRATE, 600)
		});
		// Fresh noise every picture, far more than the rate can hold.
		let mut x = 1u32;
		let bytes: usize = (0..120u64)
			.map(|_| {
				let mut frame = vec![128u8; (WIDTH * HEIGHT * 3 / 2) as usize];
				for p in &mut frame[..(WIDTH * HEIGHT) as usize] {
					x ^= x << 13;
					x ^= x >> 17;
					x ^= x << 5;
					*p = 96 + (x % 64) as u8;
				}
				encoder.set_frame_rate(30);
				encoder.encode_nv12(&frame, false).expect("encode").len()
			})
			.skip(30)
			.sum();
		// 90 pictures at 30 a second are 3 s.
		let rate = bytes * 8 / 3;
		eprintln!("30 pictures a second declared as 60: {rate} of {BITRATE} bit/s");
		assert!(rate >= BITRATE as usize * 85 / 100, "{rate} of {BITRATE} bit/s");
		assert!(rate <= BITRATE as usize * 115 / 100, "{rate} of {BITRATE} bit/s");
	}

	/// Opens an encoder for `config`, on the node under test unless it names one.
	fn encoder(config: Config) -> Encoder {
		Encoder::new(Config {
			device: config.device.clone().or_else(|| Some(crate::testing::device())),
			..config
		})
		.expect("open the VA-API encoder")
	}

	/// The NAL unit types that open an IDR access unit: the IDR slice, then the parameter sets it carries.
	fn idr_types(codec: Codec) -> (u8, &'static [u8]) {
		match codec {
			Codec::H264 => (5, &[7, 8]),
			Codec::H265 => (19, &[32, 33, 34]),
		}
	}

	/// Asks ffprobe for the stream's `color_range,color_space`.
	fn ffprobe_color(codec: Codec, stream: &[u8]) -> Option<String> {
		let path = temp_path(codec);
		std::fs::write(&path, stream).expect("write the elementary stream");
		let output = Command::new("ffprobe")
			.args([
				"-v",
				"error",
				"-show_entries",
				"stream=color_range,color_space",
				"-of",
				"csv=p=0",
			])
			.arg(&path)
			.output()
			.ok();
		let _ = std::fs::remove_file(&path);
		Some(String::from_utf8(output?.stdout).ok()?.trim().to_string())
	}

	/// Returns the peak signal-to-noise ratio of the luma planes, in dB.
	fn luma_psnr(a: &[u8], b: &[u8], width: u32, height: u32) -> f64 {
		let len = (width * height) as usize;
		let mse = a[..len]
			.iter()
			.zip(&b[..len])
			.map(|(&x, &y)| (x as f64 - y as f64).powi(2))
			.sum::<f64>()
			/ len as f64;
		10.0 * (255.0f64.powi(2) / mse.max(1e-9)).log10()
	}

	/// Returns the mean of the samples in a rectangle of one plane.
	fn mean(
		plane: &[u8],
		stride: usize,
		(x0, y0, x1, y1): (usize, usize, usize, usize),
		step: usize,
		at: usize,
	) -> f64 {
		let mut sum = 0.0;
		let mut count = 0.0;
		for y in y0..y1 {
			for x in x0..x1 {
				sum += plane[y * stride + x * step + at] as f64;
				count += 1.0;
			}
		}
		sum / count
	}

	/// Returns the NAL unit types in an Annex-B access unit.
	fn nal_types(codec: Codec, unit: &[u8]) -> Vec<u8> {
		let mut types = Vec::new();
		let mut i = 0;
		while i + 3 < unit.len() {
			if unit[i..i + 3] == [0, 0, 1] {
				types.push(match codec {
					Codec::H264 => unit[i + 3] & 0x1f,
					Codec::H265 => (unit[i + 3] >> 1) & 0x3f,
				});
				i += 3;
			}
			i += 1;
		}
		types
	}

	/// Returns an NV12 surface holding `nv12_frame`, exported as a DMA-BUF.
	fn nv12_dmabuf(display: &Display, (width, height): (u32, u32), step: u32) -> DmaBuf {
		let mut surface = blank_surface(display, VA_FOURCC_NV12, VA_RT_FORMAT_YUV420, (width, height));
		let format = image_format(display, VA_FOURCC_NV12);
		upload_nv12(format, &mut surface, width, height, &nv12_frame(width, height, step)).expect("upload");
		DmaBuf::from_prime(surface.export_prime().expect("export the surface")).expect("one object")
	}

	/// With no node named, the encoder opens one that encodes its codec and
	/// records which. A named node is used or refused, never swapped for another.
	#[test]
	#[ignore = "requires a VA-API render node"]
	fn the_render_node_is_found_or_named() {
		for codec in CODECS {
			let encoder = Encoder::new(config(codec)).expect("open the VA-API encoder");
			let device = encoder.config().device.clone().expect("the picked node is recorded");
			let display = Display::open_drm_display(&device).expect("reopen the picked node");
			probe(&display, codec).expect("the picked node encodes the codec");

			let named = Config {
				device: Some(PathBuf::from("/dev/null")),
				..config(codec)
			};
			assert!(
				Encoder::new(named).is_err(),
				"a named node that is not a render node was swapped for one that is"
			);
		}
	}

	/// CPU NV12 in, a stream out that an independent decoder reads back as the
	/// same pictures, at a size that is whole coding blocks and at one that is not.
	#[test]
	#[ignore = "requires a VA-API render node and FFmpeg"]
	fn nv12_round_trips_through_a_software_decoder() {
		for codec in CODECS {
			for (width, height) in [(WIDTH, HEIGHT), (852, 478)] {
				let mut encoder = encoder(Config {
					width,
					height,
					..config(codec)
				});
				let mut stream = Vec::new();
				let mut frames = Vec::new();
				for step in 0..10 {
					let frame = nv12_frame(width, height, step);
					stream.extend(encoder.encode_nv12(&frame, false).expect("encode"));
					frames.push(frame);
				}
				let decoded = ffmpeg_decode(codec, &stream);
				let len = frames[0].len();
				assert_eq!(
					decoded.len(),
					len * frames.len(),
					"{codec:?} at {width}x{height}: ffmpeg decoded a different count or size"
				);
				for (index, frame) in frames.iter().enumerate() {
					let psnr = luma_psnr(frame, &decoded[index * len..], width, height);
					assert!(
						psnr > 35.0,
						"{codec:?} at {width}x{height}: picture {index} decoded at {psnr:.1} dB"
					);
				}
			}
		}
	}

	/// A picture the driver cut off at the end of the coded buffer is refused,
	/// whichever segment says so, and segments are joined in order otherwise.
	#[test]
	fn a_truncated_picture_is_refused() {
		let joined = concat_coded([(0, &[1, 2][..]), (0, &[3][..])]).expect("no overflow");
		assert_eq!(joined, [1, 2, 3]);

		let overflow = crate::bindings::VA_CODED_BUF_STATUS_SLICE_OVERFLOW_MASK;
		for statuses in [[overflow, 0], [0, overflow | 1]] {
			let segments = statuses.into_iter().zip([&[1u8][..], &[2u8][..]]);
			concat_coded(segments).expect_err("an overflow is refused");
		}
	}

	/// Only an escape inside the first slice's header marks a picture broken.
	#[test]
	fn an_escape_in_a_slice_header_is_told_from_one_in_its_data() {
		// What radeonsi's VCE wrote, the escapes of its own SPS included.
		let sets = [
			0, 0, 0, 1, 0x67, 0x4d, 0x00, 0x28, 0x92, 0x25, 0x00, 0xf0, 0x04, 0x4f, 0xcb, 0x80, 0xb5, 0x01, 0x01, 0x01,
			0x40, 0x00, 0x00, 0x03, 0x00, 0x40, 0x00, 0x00, 0x0f, 0x03, 0xc2, 0x21, 0x1a, 0x80, 0, 0, 0, 1, 0x68, 0xee,
			0x38, 0x80,
		];
		let broken = |slice: &[u8]| {
			let picture = [&sets[..], &[0, 0, 0, 1], slice].concat();
			slice_header_broken(&mut Parser::new(usize::MAX), &picture)
		};

		// The 128th IDR, then the 127th, where `01 00 00 03 01 7f` belonged.
		assert!(!broken(&[
			0x65, 0x88, 0x80, 0x01, 0x02, 0x00, 0x01, 0x7f, 0xdf, 0xe8, 0x40, 0xb1
		]));
		assert!(broken(&[
			0x65, 0x88, 0x80, 0x01, 0x00, 0x00, 0x03, 0x2f, 0xdf, 0xe8, 0x40, 0xb1
		]));
		// A 63rd IDR, which does not even parse.
		assert!(broken(&[
			0x65, 0x88, 0x80, 0x02, 0x00, 0x00, 0x03, 0x0a, 0x7f, 0xef, 0xcf, 0x39
		]));
		// A P picture of a still source: its data escapes a few bytes in, as it should.
		let still = [
			0x41, 0x9a, 0x04, 0x00, 0x84, 0x57, 0xca, 0xa0, 0, 0, 3, 0, 0, 3, 0, 0, 3, 0, 1,
		];
		assert!(!broken(&still), "an escape in the slice data");
		assert!(!slice_header_broken(&mut Parser::new(usize::MAX), &sets), "no slice");
	}

	/// Every keyframe of a long session decodes. radeonsi's VCE broke the slice header of the
	/// 127th, and the hardware decoder painted the top of that picture green.
	#[test]
	#[ignore = "requires a VA-API render node"]
	fn every_keyframe_of_a_long_session_decodes() {
		let (width, height) = (1920, 1080);
		let grey = vec![128u8; (width * height * 3 / 2) as usize];
		for codec in CODECS {
			let mut encoder = Encoder::new(Config {
				codec,
				..crate::testing::encode_config(width, height, 6_000_000, 1)
			})
			.expect("encoder");
			let mut decoder = crate::decode::Decoder::new(crate::decode::Config {
				codec,
				device: Some(crate::testing::device()),
			})
			.expect("decoder");
			for index in 1..=600u32 {
				let unit = encoder.encode_nv12(&grey, true).expect("encode");
				if let Err(err) = decoder.decode(&unit, u64::from(index)) {
					panic!("{codec:?} keyframe {index}: {err:#}");
				}
			}
		}
	}

	/// The drift [`Banked`](super::Banked) avoids, on the hardware: a still screen long enough to bank far past the
	/// limit, then scrolling text, whose quantizer stays at the floor. It reaches 30 and more without the nudge.
	#[test]
	#[ignore = "requires a VA-API render node"]
	fn motion_after_a_long_still_screen_keeps_its_quantizer() {
		let (width, height) = (1920, 1080);
		let mut encoder = encoder(Config {
			framerate: 60,
			..crate::testing::encode_config(width, height, 10_000_000, 120)
		});
		let (width, height) = (width as usize, height as usize);
		// Lines of small random marks on white, taller than the picture, to scroll through.
		let mut seed = 0x2545_f491_u32;
		let mut page = vec![235u8; width * (height + 4800)];
		for y in (0..height + 4800).step_by(2).filter(|y| y % 18 < 12) {
			for x in (0..width).step_by(2).filter(|x| x % 10 < 8) {
				seed ^= seed << 13;
				seed ^= seed >> 17;
				seed ^= seed << 5;
				if seed % 3 == 0 {
					for row in [y, y + 1] {
						page[row * width + x..][..2].fill(16);
					}
				}
			}
		}
		let mut picture = vec![128u8; width * height * 3 / 2];
		let mut headers = super::Parser::new(usize::MAX);
		let mut quantizers = Vec::new();
		let still = 1_500;
		for index in 0..still + 1_200 {
			// Ten rows a picture, and no movement until the still stretch is over.
			let top = usize::saturating_sub(index, still) * 10 % 4800;
			picture[..width * height].copy_from_slice(&page[top * width..][..width * height]);
			let unit = encoder.encode_nv12(&picture, false).expect("encode");
			let mut rest = unit.as_slice();
			while let Ok(Some(nal)) = kodecs_h264::split_annex_b(&mut rest, usize::MAX) {
				if let Ok(kodecs_h264::Unit::Slice { header, .. }) = headers.parse(nal) {
					quantizers.push(f64::from(header.slice_qp));
				}
			}
		}
		assert_eq!(quantizers.len(), still + 1_200);
		let mean = quantizers[quantizers.len() - 300..].iter().sum::<f64>() / 300.0;
		assert!(mean < 28.0, "the last 300 moving pictures averaged QP {mean:.1}");
	}

	/// A picture coded to nothing is refused, with no segment or with empty ones.
	#[test]
	fn an_empty_picture_is_refused() {
		concat_coded([]).expect_err("no segment at all");
		concat_coded([(0, &[][..])]).expect_err("an empty segment");
	}

	/// The worst picture there is, noise as a keyframe at a low QP, fits the
	/// coded buffer whole: radeonsi would return a cut-off one as if complete.
	#[test]
	#[ignore = "requires a VA-API render node and FFmpeg"]
	fn a_noise_keyframe_at_a_low_qp_decodes_whole() {
		let (width, height) = (1920, 1080);
		let mut seed = 0x2545_f491_u32;
		let noise: Vec<u8> = (0..width * height * 3 / 2)
			.map(|_| {
				seed ^= seed << 13;
				seed ^= seed >> 17;
				seed ^= seed << 5;
				seed as u8
			})
			.collect();
		for codec in CODECS {
			let mut encoder = encoder(Config {
				codec,
				qp: 1..=8,
				..crate::testing::encode_config(width, height, 2_000_000, 30)
			});
			let unit = encoder.encode_nv12(&noise, true).expect("encode");
			// Past the 1.5 MB the buffer used to be, so this checks the sizing.
			assert!(unit.len() > 2_000_000, "{codec:?}: only {} bytes", unit.len());
			let decoded = ffmpeg_decode(codec, &unit);
			assert_eq!(decoded.len(), noise.len(), "{codec:?}: ffmpeg decoded a different size");
			let psnr = luma_psnr(&noise, &decoded, width, height);
			assert!(psnr > 40.0, "{codec:?}: decoded at {psnr:.1} dB");
		}
	}

	/// The SPS names the color space the encoder was configured with.
	#[test]
	#[ignore = "requires a VA-API render node and FFmpeg"]
	fn the_stream_is_labelled_with_its_color_space() {
		for codec in CODECS {
			for (color, expected) in [(Color::BT601, "tv,smpte170m"), (Color::BT709, "tv,bt709")] {
				let mut encoder = encoder(Config { color, ..config(codec) });
				let unit = encoder
					.encode_nv12(&nv12_frame(WIDTH, HEIGHT, 0), true)
					.expect("encode");
				let found = ffprobe_color(codec, &unit).expect("run the FFmpeg tools");
				assert_eq!(found, expected, "{codec:?}");
			}
		}
	}

	/// A plane fills when its last row holds just the frame's width, not a
	/// whole pitch, and fails rather than panics when it holds less.
	#[test]
	fn a_plane_fills_up_to_its_last_byte_and_no_further() {
		let src = [1, 2, 3, 4, 5, 6];
		// Three rows of two bytes at a pitch of four, starting at offset one:
		// the last row ends at byte 1 + 2 * 4 + 2 = 11.
		let mut tight = [0; 11];
		fill_plane(&mut tight, 1, 4, &src, 2, 3).expect("the last row fits");
		assert_eq!(tight, [0, 1, 2, 0, 0, 3, 4, 0, 0, 5, 6]);

		assert!(fill_plane(&mut [0; 10], 1, 4, &src, 2, 3).is_err(), "a byte short");
		assert!(
			fill_plane(&mut [0; 16], 0, 1, &src, 2, 3).is_err(),
			"a pitch narrower than a row"
		);
		assert!(
			fill_plane(&mut [0; 4], 0, usize::MAX, &src, 2, 3).is_err(),
			"a pitch that overflows"
		);
		fill_plane(&mut [], 0, 4, &[], 2, 0).expect("no rows need no room");
	}

	/// A bound holds on the coded size, and an absent bound holds nothing back.
	#[test]
	fn limits_check_the_coded_size_against_each_bound() {
		let limits = Limits {
			min_width: Some(384),
			min_height: None,
			max_width: Some(4096),
			max_height: Some(2304),
			round: (64, 16),
		};
		for (width, height) in [(384, 2), (322, 2304), (4096, 128)] {
			limits.check(width, height).expect("inside every bound");
		}
		for (width, height, named) in [
			(320, 240, "minimum encode width of 384"),
			(4098, 240, "maximum encode width of 4096"),
			(640, 2306, "maximum encode height of 2304"),
			(u32::MAX - 1, 240, "maximum encode width of 4096"),
		] {
			let err = limits.check(width, height).expect_err("outside a bound");
			assert!(err.to_string().contains(named), "{width}x{height}: {err:#}");
		}

		let unknown = Limits {
			min_width: None,
			min_height: None,
			max_width: None,
			max_height: None,
			round: (1, 1),
		};
		unknown.check(2, 2).expect("no bound to break");
		unknown.check(u32::MAX, u32::MAX).expect("no bound to break");
	}

	/// A frame whose coded width falls under the driver's minimum is refused
	/// naming it, and the narrowest frame coded at the minimum encodes, so the
	/// driver bounds the coded size rather than the frame's own.
	#[test]
	#[ignore = "requires a VA-API render node"]
	fn a_frame_under_the_minimum_width_is_refused_naming_it() {
		let display = crate::testing::display();
		let vendor = display.query_vendor_string().unwrap_or_default();
		for codec in CODECS {
			let limits = probe(&display, codec).unwrap_or_else(|e| panic!("{vendor}: no {codec:?} encoder: {e:#}"));
			eprintln!("{vendor} {codec:?}: {limits:?}");
			let min = limits.min_width.expect("the driver names a minimum width");
			// The widest frame coded under the minimum, and the narrowest coded at or above it.
			let step = limits.round.0.max(2);
			let (under, over) = ((min - 1) / step * step, min.next_multiple_of(step) - step + 2);
			let named = |width| Config {
				width,
				device: Some(crate::testing::device()),
				..config(codec)
			};
			if under > 0 {
				let err = Encoder::new(named(under))
					.err()
					.expect("a frame under the minimum is refused");
				let wanted = format!("minimum encode width of {min}");
				assert!(err.to_string().contains(&wanted), "{codec:?} {under} wide: {err:#}");
			}
			let mut encoder = Encoder::new(named(over)).unwrap_or_else(|e| panic!("{codec:?} {over} wide: {e:#}"));
			let frame = encoder.encode_nv12(&nv12_frame(over, HEIGHT, 0), true);
			assert!(
				!frame.expect("encode").is_empty(),
				"{codec:?} {over} wide coded nothing"
			);
		}
	}

	/// A size 4:2:0 chroma cannot halve is refused before any device opens.
	#[test]
	fn an_odd_or_empty_size_is_refused() {
		for (width, height) in [(641, 480), (640, 479), (0, 480), (640, 0)] {
			let err = Encoder::new(Config {
				width,
				height,
				..config(Codec::H264)
			})
			.err()
			.expect("refused");
			assert!(err.to_string().contains("even"), "{width}x{height}: {err:#}");
		}
	}

	/// A QP range past the codecs' coarsest quantizer, with its floor above its
	/// ceiling, or with a ceiling of 0 is refused before any device opens.
	#[test]
	fn an_invalid_qp_range_is_refused() {
		for qp in [30..=52, RangeInclusive::new(34, 30), 0..=0] {
			let err = Encoder::new(Config {
				qp: qp.clone(),
				..config(Codec::H264)
			})
			.err()
			.expect("refused");
			assert!(err.to_string().contains("QP range"), "{qp:?}: {err:#}");
		}
	}

	/// Encodes `frames` NV12 pictures from `picture`, returning each access unit's size.
	fn coded_sizes(config: Config, frames: u32, picture: impl Fn(u32) -> Vec<u8>) -> Vec<usize> {
		let mut encoder = encoder(config);
		(0..frames)
			.map(|step| encoder.encode_nv12(&picture(step), false).expect("encode").len())
			.collect()
	}

	/// A still, detailed picture's periodic IDR is held to the HRD, a few frames
	/// of the bitrate, which codes it coarsely. A ceiling keeps it sharp by
	/// spending past the bitrate instead.
	#[test]
	#[ignore = "requires a VA-API render node"]
	fn a_qp_ceiling_keeps_a_still_keyframe_sharp() {
		const SIZE: (u32, u32) = (640, 360);
		// Dark strokes on white, laid out like lines of text.
		let (w, h) = (SIZE.0 as usize, SIZE.1 as usize);
		let mut text = vec![128u8; w * h + w * h / 2];
		for y in 0..h {
			for x in 0..w {
				let stroke = y % 14 < 10 && x % 8 < 6 && (x / 8 * 31 + y / 14 * 17 + x % 8 * 3 + y % 14 * 5) % 7 < 3;
				text[y * w + x] = if stroke { 40 } else { 235 };
			}
		}
		for codec in CODECS {
			// The second IDR, at frame 30, is the first the rate controller holds:
			// the first opens an empty buffer.
			let second_idr = |qp: RangeInclusive<u8>| {
				let config = Config {
					codec,
					qp,
					..crate::testing::encode_config(SIZE.0, SIZE.1, 1_400_000, 30)
				};
				coded_sizes(config, 31, |_| text.clone())[30]
			};
			let held = second_idr(DEFAULT_MIN_QP..=MAX_QP);
			let sharp = second_idr(DEFAULT_MIN_QP..=34);
			eprintln!("{codec:?} second IDR: {held} bytes within QP 24-51, {sharp} within 24-34");
			assert!(
				sharp > 2 * held,
				"{codec:?}: the ceiling did not sharpen the IDR: {held} -> {sharp} bytes"
			);
		}
	}

	/// The floor still holds a calm scene under a generous bitrate when a
	/// ceiling is set too: a finer floor spends more on the same pictures.
	#[test]
	#[ignore = "requires a VA-API render node"]
	fn the_qp_floor_holds_under_a_ceiling() {
		const SIZE: (u32, u32) = (640, 360);
		// A detailed picture drifting a pixel a frame.
		let calm = |step: u32| {
			let (w, h) = (SIZE.0 as usize, SIZE.1 as usize);
			let mut frame = vec![128u8; w * h + w * h / 2];
			for y in 0..h {
				for x in 0..w {
					let sx = x + step as usize;
					frame[y * w + x] = (((sx * 7) ^ (y * 13)) & 0xff) as u8 / 2 + ((sx / 9 + y / 5) % 2) as u8 * 64;
				}
			}
			frame
		};
		for codec in CODECS {
			// The mean picture after the first second, with no IDR past the first.
			let mean = |qp: RangeInclusive<u8>| {
				let config = Config {
					codec,
					qp,
					..crate::testing::encode_config(SIZE.0, SIZE.1, 8_000_000, 300)
				};
				let sizes = coded_sizes(config, 90, calm);
				sizes[30..].iter().sum::<usize>() / 60
			};
			let floored = mean(36..=40);
			let unfloored = mean(10..=40);
			eprintln!("{codec:?} calm picture: {floored} bytes within QP 36-40, {unfloored} within 10-40");
			assert!(
				unfloored > floored * 3 / 2,
				"{codec:?}: a floor of 36 spent {floored} bytes a picture, a floor of 10 {unfloored}"
			);
		}
	}

	/// The write-only upload puts exactly the frame's pixels into the surface,
	/// as a `vaGetImage` read-back of it sees them.
	#[test]
	#[ignore = "requires a VA-API render node"]
	fn an_upload_reads_back_as_the_same_pixels() {
		let display = crate::testing::display();
		for (width, height) in [(WIDTH, HEIGHT), (852, 478)] {
			let frame = nv12_frame(width, height, 3);
			let mut surface = blank_surface(&display, VA_FOURCC_NV12, VA_RT_FORMAT_YUV420, (width, height));
			let format = image_format(&display, VA_FOURCC_NV12);
			upload_nv12(format, &mut surface, width, height, &frame).expect("upload");

			let image =
				crate::Image::create_from(&surface, format, (width, height), (width, height)).expect("read back");
			let (va_image, data) = (*image.image(), image.as_ref());
			let (w, h) = (width as usize, height as usize);
			for (plane, rows, src) in [(0, h, &frame[..w * h]), (1, h / 2, &frame[w * h..])] {
				let (offset, pitch) = (va_image.offsets[plane] as usize, va_image.pitches[plane] as usize);
				for (row, src) in src.chunks_exact(w).take(rows).enumerate() {
					let at = offset + row * pitch;
					assert_eq!(&data[at..at + w], src, "{width}x{height} plane {plane} row {row}");
				}
			}
		}
	}

	/// An IDR opens every group, and only there, carrying the parameter sets.
	#[test]
	#[ignore = "requires a VA-API render node"]
	fn keyframes_follow_the_group_length() {
		for codec in CODECS {
			let mut encoder = encoder(Config {
				gop: NonZeroU32::new(10).unwrap(),
				..config(codec)
			});
			let (idr_type, parameter_sets) = idr_types(codec);
			for step in 0..25 {
				let unit = encoder
					.encode_nv12(&nv12_frame(WIDTH, HEIGHT, step), false)
					.expect("encode");
				let types = nal_types(codec, &unit);
				let idr = types.contains(&idr_type);
				assert_eq!(idr, step % 10 == 0, "{codec:?} frame {step} has NAL types {types:?}");
				if idr {
					assert!(
						parameter_sets.iter().all(|kind| types.contains(kind)),
						"a {codec:?} IDR carries its parameter sets: {types:?}"
					);
				}
			}
			// A forced keyframe restarts the count: the next IDR is a group later.
			for step in 0..=10 {
				let unit = encoder
					.encode_nv12(&nv12_frame(WIDTH, HEIGHT, step), step == 0)
					.expect("encode");
				assert_eq!(
					nal_types(codec, &unit).contains(&idr_type),
					step % 10 == 0,
					"{codec:?} frame {step} after the forced keyframe"
				);
			}
		}
	}

	/// A buffer the driver refuses leaves the encoder usable, so the caller's
	/// CPU fallback can encode the same frame.
	#[test]
	#[ignore = "requires a VA-API render node and FFmpeg"]
	fn a_refused_import_leaves_the_encoder_usable() {
		let mut encoder = encoder(config(Codec::H264));
		let display = crate::testing::display();
		// A format with no mapping, and a real buffer under a modifier no driver has.
		let unmapped = DmaBuf {
			drm_format: u32::from_le_bytes(*b"ZZZZ"),
			..nv12_dmabuf(&display, (WIDTH, HEIGHT), 0)
		};
		assert!(encoder.encode_dmabuf(unmapped, true).is_err());
		let unknown_modifier = DmaBuf {
			modifier: 0x00ff_ffff_ffff_fffe,
			..nv12_dmabuf(&display, (WIDTH, HEIGHT), 0)
		};
		assert!(encoder.encode_dmabuf(unknown_modifier, true).is_err());

		let unit = encoder
			.encode_nv12(&nv12_frame(WIDTH, HEIGHT, 0), true)
			.expect("the CPU path still encodes");
		let decoded = ffmpeg_decode(Codec::H264, &unit);
		let psnr = luma_psnr(&nv12_frame(WIDTH, HEIGHT, 0), &decoded, WIDTH, HEIGHT);
		assert!(psnr > 35.0, "decoded at {psnr:.1} dB");
	}

	/// A buffer short of whole coding blocks is not encoded in place: the
	/// encoder reads whole blocks, so it goes through the video processor into
	/// the padded input surface. That is 1080 rows for H.264, which reads 1088,
	/// and 1076 for H.265, whose minimum coding blocks are 8 or 16 rows.
	#[test]
	#[ignore = "requires a VA-API render node and FFmpeg"]
	fn a_buffer_short_of_whole_coding_blocks_is_blitted() {
		for (codec, (width, height)) in [(Codec::H264, (1920, 1080)), (Codec::H265, (1920, 1076))] {
			let mut encoder = encoder(Config {
				width,
				height,
				bitrate: 4_000_000,
				color: Color::infer(height),
				..config(codec)
			});
			let display = crate::testing::display();
			let unit = encoder
				.encode_dmabuf(nv12_dmabuf(&display, (width, height), 0), true)
				.expect("encode the DMA-BUF");
			let decoded = ffmpeg_decode(codec, &unit);
			let frame = nv12_frame(width, height, 0);
			assert_eq!(decoded.len(), frame.len(), "{codec:?} decoded at another size");
			let psnr = luma_psnr(&frame, &decoded, width, height);
			assert!(psnr > 35.0, "{codec:?} decoded at {psnr:.1} dB");
		}
	}

	/// A YUV buffer labelled with another color space is converted into the
	/// stream's, not relabelled.
	#[test]
	#[ignore = "requires a VA-API render node and FFmpeg"]
	fn a_yuv_dmabuf_in_another_space_is_converted() {
		for codec in CODECS {
			let mut encoder = encoder(Config {
				color: Color::BT601,
				..config(codec)
			});
			let display = crate::testing::display();
			// Flat red, written in BT.709.
			let [y, u, v] = limited([255, 0, 0], Color::BT709).map(|value| value.round() as u8);
			let surface = surface_with(
				&display,
				VA_FOURCC_NV12,
				VA_RT_FORMAT_YUV420,
				(WIDTH, HEIGHT),
				|data, image| {
					for row in 0..HEIGHT as usize {
						let at = image.offsets[0] as usize + row * image.pitches[0] as usize;
						data[at..at + WIDTH as usize].fill(y);
					}
					for row in 0..HEIGHT as usize / 2 {
						let at = image.offsets[1] as usize + row * image.pitches[1] as usize;
						for pair in data[at..at + WIDTH as usize].as_chunks_mut::<2>().0 {
							pair.copy_from_slice(&[u, v]);
						}
					}
				},
			);
			let buffer = DmaBuf {
				color: Some(Color::BT709),
				..DmaBuf::from_prime(surface.export_prime().expect("export")).expect("one object")
			};
			let unit = encoder.encode_dmabuf(buffer, true).expect("encode");
			let decoded = ffmpeg_decode(codec, &unit);

			let (w, h) = (WIDTH as usize, HEIGHT as usize);
			let (luma, chroma) = decoded.split_at(w * h);
			let actual = [
				mean(luma, w, (w / 4, h / 4, w * 3 / 4, h * 3 / 4), 1, 0),
				mean(chroma, w, (w / 8, h / 8, w * 3 / 8, h * 3 / 8), 2, 0),
				mean(chroma, w, (w / 8, h / 8, w * 3 / 8, h * 3 / 8), 2, 1),
			];
			let expected = limited([255, 0, 0], Color::BT601);
			for (channel, (a, e)) in actual.iter().zip(expected).enumerate() {
				assert!(
					(a - e).abs() < 6.0,
					"{codec:?} channel {channel}: decoded {a:.1}, expected BT.601 {e:.1}"
				);
			}
		}
	}

	/// An NV12 DMA-BUF at the encoder's size is encoded from the producer's memory.
	#[test]
	#[ignore = "requires a VA-API render node and FFmpeg"]
	fn an_nv12_dmabuf_encodes_in_place() {
		for codec in CODECS {
			let mut encoder = encoder(config(codec));
			let display = crate::testing::display();
			let mut stream = Vec::new();
			for step in 0..5 {
				let buffer = nv12_dmabuf(&display, (WIDTH, HEIGHT), step);
				stream.extend(encoder.encode_dmabuf(buffer, false).expect("encode the DMA-BUF"));
			}
			let decoded = ffmpeg_decode(codec, &stream);
			let len = nv12_frame(WIDTH, HEIGHT, 0).len();
			assert_eq!(decoded.len(), 5 * len, "{codec:?}");
			for step in 0..5 {
				let psnr = luma_psnr(
					&nv12_frame(WIDTH, HEIGHT, step),
					&decoded[step as usize * len..],
					WIDTH,
					HEIGHT,
				);
				assert!(psnr > 35.0, "{codec:?} picture {step} decoded at {psnr:.1} dB");
			}
		}
	}

	/// An NV12 DMA-BUF at another size is scaled to the encoder's on the GPU.
	#[test]
	#[ignore = "requires a VA-API render node and FFmpeg"]
	fn a_dmabuf_at_another_size_is_scaled() {
		for codec in CODECS {
			let mut encoder = encoder(config(codec));
			let display = crate::testing::display();
			let mut stream = Vec::new();
			for step in 0..3 {
				let buffer = nv12_dmabuf(&display, (WIDTH * 2, HEIGHT * 2), step);
				stream.extend(encoder.encode_dmabuf(buffer, false).expect("encode the DMA-BUF"));
			}
			let decoded = ffmpeg_decode(codec, &stream);
			let len = nv12_frame(WIDTH, HEIGHT, 0).len();
			assert_eq!(decoded.len(), 3 * len, "{codec:?}: the output is at the encoder's size");
			// Compare against the source scaled on the CPU by point sampling, which
			// differs from the GPU filter only at edges. 25 dB separates a scale
			// from a crop, which scores about 16 dB on this gradient.
			for step in 0..3u32 {
				let source = nv12_frame(WIDTH * 2, HEIGHT * 2, step);
				let mut expected = vec![0u8; (WIDTH * HEIGHT) as usize];
				for y in 0..HEIGHT as usize {
					for x in 0..WIDTH as usize {
						expected[y * WIDTH as usize + x] = source[(y * 2) * (WIDTH as usize * 2) + x * 2];
					}
				}
				let psnr = luma_psnr(&expected, &decoded[step as usize * len..], WIDTH, HEIGHT);
				assert!(psnr > 25.0, "{codec:?} picture {step} decoded at {psnr:.1} dB");
			}
		}
	}

	/// An NV12 DMA-BUF is scaled on the compute queue with U and V left in their places.
	#[test]
	#[ignore = "requires a VA-API render node and FFmpeg"]
	fn a_larger_nv12_dmabuf_keeps_red_and_blue() {
		let mut encoder = encoder(config(Codec::H264));
		let display = crate::testing::display();
		let color = encoder.config().color;
		let (width, height) = (WIDTH * 2, HEIGHT * 2);
		// Red left of the middle and blue right of it.
		let [red, blue] = [[255, 0, 0], [0, 0, 255]].map(|rgb| limited(rgb, color).map(|value| value.round() as u8));
		let surface = surface_with(
			&display,
			VA_FOURCC_NV12,
			VA_RT_FORMAT_YUV420,
			(width, height),
			|data, image| {
				let middle = width as usize / 2;
				for row in 0..height as usize {
					let at = image.offsets[0] as usize + row * image.pitches[0] as usize;
					data[at..at + middle].fill(red[0]);
					data[at + middle..at + 2 * middle].fill(blue[0]);
				}
				for row in 0..height as usize / 2 {
					let at = image.offsets[1] as usize + row * image.pitches[1] as usize;
					for (pair, bytes) in data[at..at + width as usize]
						.as_chunks_mut::<2>()
						.0
						.iter_mut()
						.enumerate()
					{
						let yuv = if pair < middle / 2 { red } else { blue };
						bytes.copy_from_slice(&yuv[1..]);
					}
				}
			},
		);
		let buffer = DmaBuf::from_prime(surface.export_prime().expect("export")).expect("one object");
		let compute = encoder.compute.is_some();
		let unit = encoder.encode_dmabuf(buffer, false).expect("encode the DMA-BUF");
		assert_eq!(encoder.compute.is_some(), compute, "compute turned itself off");
		assert_eq!(encoder.processor.is_none(), compute, "the blit ran on the wrong queue");
		let decoded = ffmpeg_decode(Codec::H264, &unit);

		let (w, h) = (WIDTH as usize, HEIGHT as usize);
		let (luma, chroma) = decoded.split_at(w * h);
		for (half, expected) in [red, blue].into_iter().enumerate() {
			// The middle half of each side, clear of the chroma bleed at the edge.
			let left = half * w / 2;
			let actual = [
				mean(luma, w, (left + w / 8, h / 4, left + w * 3 / 8, h * 3 / 4), 1, 0),
				mean(
					chroma,
					w,
					(left / 2 + w / 16, h / 8, left / 2 + w * 3 / 16, h * 3 / 8),
					2,
					0,
				),
				mean(
					chroma,
					w,
					(left / 2 + w / 16, h / 8, left / 2 + w * 3 / 16, h * 3 / 8),
					2,
					1,
				),
			];
			for (channel, (a, e)) in actual.iter().zip(expected).enumerate() {
				assert!(
					(a - f64::from(e)).abs() < 6.0,
					"half {half} channel {channel}: decoded {a:.1}, expected {e}"
				);
			}
		}
	}

	/// A captured window is scaled into the stream's size on the compute queue
	/// where the GPU has one, not cropped, shifted or left to the video processor.
	#[test]
	#[ignore = "requires a VA-API render node"]
	fn a_larger_rgb_dmabuf_is_scaled() {
		let mut encoder = encoder(config(Codec::H264));
		let display = crate::testing::display();
		let (width, height) = (WIDTH * 5 / 4, HEIGHT * 5 / 4);
		// Black left of the middle and white right of it.
		let surface = surface_with(
			&display,
			VA_FOURCC_BGRX,
			VA_RT_FORMAT_RGB32,
			(width, height),
			|data, image| {
				for y in 0..height as usize {
					let row = image.offsets[0] as usize + y * image.pitches[0] as usize;
					let middle = width as usize * 2;
					data[row..row + middle].fill(0);
					data[row + middle..row + 2 * middle].fill(255);
				}
			},
		);
		let buffer = DmaBuf::from_prime(surface.export_prime().expect("export")).expect("one object");
		let compute = encoder.compute.is_some();
		let stream = encoder.encode_dmabuf(buffer, false).expect("encode");
		assert_eq!(encoder.compute.is_some(), compute, "compute turned itself off");
		assert_eq!(encoder.processor.is_none(), compute, "the blit ran on the wrong queue");
		let picture = ffmpeg_decode(Codec::H264, &stream);
		let (w, h) = (WIDTH as usize, HEIGHT as usize);
		for y in [1, h / 2, h - 2] {
			let row = &picture[y * w..][..w];
			assert!(row[1] < 24 && row[w / 2 - 8] < 24, "row {y} is not black on the left");
			assert!(
				row[w - 2] > 227 && row[w / 2 + 8] > 227,
				"row {y} is not white on the right"
			);
		}
	}

	/// A downscale past 2x averages every source pixel it covers: a one-pixel
	/// checkerboard comes out flat, in the mean of its two colors, where one
	/// bilinear tap per pixel leaves a moire of both.
	#[test]
	#[ignore = "requires a VA-API render node with a compute queue and FFmpeg"]
	fn a_fine_pattern_scaled_past_half_comes_out_grey() {
		const SOURCE: (u32, u32) = (1920, 1080);
		const TARGET: (u32, u32) = (854, 480);
		let grey = [[0, 0, 0], [255, 255, 255]];
		let coloured = [[255, 0, 0], [0, 0, 255]];
		for (fourcc, colors) in [
			(VA_FOURCC_NV12, grey),
			(VA_FOURCC_BGRX, grey),
			(VA_FOURCC_BGRX, coloured),
		] {
			let mut encoder = encoder(Config {
				width: TARGET.0,
				height: TARGET.1,
				..config(Codec::H264)
			});
			if encoder.compute.is_none() {
				return;
			}
			let display = crate::testing::display();
			let rt = if fourcc == VA_FOURCC_NV12 {
				VA_RT_FORMAT_YUV420
			} else {
				VA_RT_FORMAT_RGB32
			};
			let surface = surface_with(&display, fourcc, rt, SOURCE, |data, image| {
				let (width, height) = (SOURCE.0 as usize, SOURCE.1 as usize);
				for y in 0..height {
					let row = image.offsets[0] as usize + y * image.pitches[0] as usize;
					for x in 0..width {
						let odd = (x + y) % 2;
						if fourcc == VA_FOURCC_NV12 {
							data[row + x] = [16, 235][odd];
						} else {
							let [r, g, b] = colors[odd];
							data[row + x * 4..][..4].copy_from_slice(&[b, g, r, 255]);
						}
					}
				}
				if fourcc == VA_FOURCC_NV12 {
					for y in 0..height / 2 {
						let row = image.offsets[1] as usize + y * image.pitches[1] as usize;
						data[row..row + width].fill(128);
					}
				}
			});
			let buffer = DmaBuf::from_prime(surface.export_prime().expect("export")).expect("one object");
			let unit = encoder.encode_dmabuf(buffer, false).expect("encode the DMA-BUF");
			assert!(encoder.compute.is_some(), "compute turned itself off");
			assert!(encoder.processor.is_none(), "the blit ran on the wrong queue");
			let decoded = ffmpeg_decode(Codec::H264, &unit);

			let (w, h) = (TARGET.0 as usize, TARGET.1 as usize);
			let (luma, chroma) = decoded.split_at(w * h);
			let [first, second] = colors.map(|rgb| limited(rgb, encoder.config().color));
			let expected: [f64; 3] = std::array::from_fn(|channel| (first[channel] + second[channel]) / 2.0);
			let off = luma.iter().map(|&y| (f64::from(y) - expected[0]).abs()).sum::<f64>() / luma.len() as f64;
			assert!(off < 12.0, "{fourcc:#x} {colors:?}: luma is {off:.1} away on average");
			// Clear of the picture's edges, where the taps clamp.
			let stray = (4..h / 2 - 4)
				.flat_map(|y| (8..w - 8).map(move |x| (x, y)))
				.map(|(x, y)| (f64::from(chroma[y * w + x]) - expected[1 + x % 2]).abs())
				.fold(0.0, f64::max);
			assert!(stray < 20.0, "{fourcc:#x} {colors:?}: chroma strays {stray:.0}");
		}
	}

	/// A packed RGB DMA-BUF is converted on the GPU into the configured color space.
	#[test]
	#[ignore = "requires a VA-API render node and FFmpeg"]
	fn an_rgb_dmabuf_is_converted_to_the_configured_space() {
		// Four flat quadrants, so the check reads colors rather than edges.
		const QUADRANTS: [[u8; 3]; 4] = [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 255]];
		for (codec, color) in CODECS
			.into_iter()
			.flat_map(|codec| [(codec, Color::BT601), (codec, Color::BT709)])
		{
			let mut encoder = encoder(Config { color, ..config(codec) });
			let display = crate::testing::display();
			let surface = surface_with(
				&display,
				VA_FOURCC_BGRX,
				VA_RT_FORMAT_RGB32,
				(WIDTH, HEIGHT),
				|data, image| {
					let pitch = image.pitches[0] as usize;
					let offset = image.offsets[0] as usize;
					for y in 0..HEIGHT as usize {
						for x in 0..WIDTH as usize {
							let quadrant = (y >= HEIGHT as usize / 2) as usize * 2 + (x >= WIDTH as usize / 2) as usize;
							let [r, g, b] = QUADRANTS[quadrant];
							let at = offset + y * pitch + x * 4;
							data[at..at + 4].copy_from_slice(&[b, g, r, 255]);
						}
					}
				},
			);
			let exported = surface.export_prime().expect("export");
			let buffer = DmaBuf::from_prime(exported).expect("one object");
			assert_eq!(buffer.drm_format, crate::dmabuf::drm::XRGB8888);
			let compute = encoder.compute.is_some();
			let unit = encoder.encode_dmabuf(buffer, false).expect("encode the RGB DMA-BUF");
			assert_eq!(encoder.compute.is_some(), compute, "compute turned itself off");
			assert_eq!(encoder.processor.is_none(), compute, "the blit ran on the wrong queue");
			let decoded = ffmpeg_decode(codec, &unit);

			let (w, h) = (WIDTH as usize, HEIGHT as usize);
			let (luma, chroma) = decoded.split_at(w * h);
			for (quadrant, rgb) in QUADRANTS.iter().enumerate() {
				let (qx, qy) = (quadrant % 2, quadrant / 2);
				// The middle half of each quadrant, clear of the chroma bleed at its edges.
				let area = |scale: usize| {
					let (qw, qh) = (w / 2 / scale, h / 2 / scale);
					(
						qx * qw + qw / 4,
						qy * qh + qh / 4,
						qx * qw + qw * 3 / 4,
						qy * qh + qh * 3 / 4,
					)
				};
				let actual = [
					mean(luma, w, area(1), 1, 0),
					mean(chroma, w, area(2), 2, 0),
					mean(chroma, w, area(2), 2, 1),
				];
				let expected = limited(*rgb, color);
				for (channel, (a, e)) in actual.iter().zip(expected).enumerate() {
					assert!(
						(a - e).abs() < 6.0,
						"{codec:?} {color:?} quadrant {quadrant} channel {channel}: decoded {a:.1}, expected {e:.1}"
					);
				}
			}
		}
	}

	#[test]
	fn a_failed_compute_queue_is_tried_again_three_times() {
		let mut retry = Retry::default();
		let mut now = Instant::now();
		assert!(!retry.due(now), "nothing failed");
		for _ in 0..RETRIES {
			retry.failed(now);
			assert!(!retry.due(now + RETRY_AFTER - Duration::from_millis(1)));
			now += RETRY_AFTER;
			assert!(retry.due(now));
			assert!(!retry.due(now), "one attempt per failure");
		}
		retry.failed(now);
		assert!(!retry.due(now + RETRY_AFTER * 100), "a fourth failure is the last");
	}

	#[test]
	fn the_level_covers_the_frame_size_and_rate() {
		assert_eq!(level(320, 240, 30), Level::L4);
		assert_eq!(level(1920, 1080, 30), Level::L4);
		assert_eq!(level(1920, 1080, 60), Level::L4_2);
		assert_eq!(level(2560, 1440, 30), Level::L5);
		assert_eq!(level(3840, 2160, 30), Level::L5_1);
		assert_eq!(level(3840, 2160, 60), Level::L5_2);
		// 4080 macroblocks fit level 4's MaxFS, but 272 macroblocks across do not.
		assert_eq!(level(4352, 240, 30), Level::L5);
	}

	#[test]
	fn an_unknown_framerate_still_builds_the_parameter_sets() {
		build_sps_pps(&Config {
			framerate: 0,
			..config(Codec::H264)
		})
		.expect("build the SPS and PPS for framerate 0");
	}

	/// Returns the limited-range Y'CbCr of an RGB color, per BT.601 or BT.709.
	fn limited([r, g, b]: [u8; 3], color: Color) -> [f64; 3] {
		let (kr, kb) = match color.matrix {
			crate::Matrix::Bt601 => (0.299, 0.114),
			crate::Matrix::Bt709 => (0.2126, 0.0722),
		};
		let (r, g, b) = (r as f64, g as f64, b as f64);
		let y = kr * r + (1.0 - kr - kb) * g + kb * b;
		[
			16.0 + y * 219.0 / 255.0,
			128.0 + (b - y) / (2.0 * (1.0 - kb)) * 224.0 / 255.0,
			128.0 + (r - y) / (2.0 * (1.0 - kr)) * 224.0 / 255.0,
		]
	}

	/// Lowering the bitrate mid-stream shrinks the pictures without an IDR, and
	/// the rate controller holds the stream near each target.
	#[test]
	#[ignore = "requires a VA-API render node"]
	fn a_bitrate_change_takes_effect_without_a_keyframe() {
		for codec in CODECS {
			let mut encoder = encoder(Config {
				gop: NonZeroU32::new(1_000).unwrap(),
				..config(codec)
			});
			let (idr_type, _) = idr_types(codec);
			// A zone plate whose phase moves every picture: detail motion
			// compensation cannot predict, so 2 Mbps is spent, yet the drivers
			// can code it at 250 kbps when the quantizer may go high enough.
			let frame = |step: u32| {
				let (w, h) = (WIDTH as usize, HEIGHT as usize);
				let mut frame = vec![128u8; w * h + w * h.div_ceil(2)];
				for y in 0..h {
					for x in 0..w {
						let (dx, dy) = (x as f64 - w as f64 / 2.0, y as f64 - h as f64 / 2.0);
						let phase = (dx * dx + dy * dy) * 0.002 + f64::from(step) * 0.5;
						frame[y * w + x] = (128.0 + 100.0 * phase.cos()) as u8;
					}
				}
				frame
			};
			// The mean picture size over the second half of 60 frames, once the
			// rate controller has settled.
			// Also asserts that no picture after the first is an IDR.
			let average = |encoder: &mut Encoder, from: u32| {
				let sizes: Vec<usize> = (from..from + 60)
					.map(|step| {
						let unit = encoder.encode_nv12(&frame(step), false).expect("encode");
						if step > 0 {
							assert!(
								!nal_types(codec, &unit).contains(&idr_type),
								"{codec:?} picture {step} is an IDR"
							);
						}
						unit.len()
					})
					.collect();
				sizes[30..].iter().sum::<usize>() / 30
			};

			// A settled stream within a quarter above its target; a quantizer
			// ceiling the rate controller cannot get past misses by double or more.
			let within = |bytes: usize, bitrate: u32| {
				let target = bitrate as usize / 8 / 30;
				assert!(
					bytes * 4 <= target * 5,
					"{codec:?} at {bitrate} bps: {bytes} bytes per picture, the target is {target}"
				);
			};

			let high = average(&mut encoder, 0);
			within(high, 2_000_000);
			encoder.set_bitrate(250_000).expect("set the bitrate");
			assert_eq!(encoder.config().bitrate, 250_000);
			assert!(encoder.set_bitrate(0).is_err(), "a zero bitrate is refused");
			let low = average(&mut encoder, 60);
			eprintln!("{codec:?} mean picture at 2 Mbps: {high} bytes, at 250 kbps: {low} bytes");
			within(low, 250_000);
			assert!(
				low * 3 < high,
				"{codec:?}: the rate did not drop: {high} -> {low} bytes per picture"
			);
		}
	}
}
