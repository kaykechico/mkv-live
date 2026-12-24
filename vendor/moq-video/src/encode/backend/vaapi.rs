//! Intel/AMD VAAPI hardware backend via the `kodecs-vaapi` crate on Linux.
//!
//! `kodecs-vaapi` is a focused VA-API H.264 and H.265 encoder forked and trimmed
//! from cros-libva + discord/cros-codecs. It emits an Annex-B elementary stream
//! with the parameter sets in band, matching avc3 and hev1, and labels the color
//! space in the VUI. H.265 is the Main profile.
//!
//! libva is `dlopen`'d at runtime, so a VAAPI-enabled build
//! needs no libva at build time and the binary carries no `NEEDED libva`. A
//! libva-less host, or a present-but-unusable VA stack (no render node, no usable
//! driver), makes `Encoder::new` return an error; under automatic selection
//! [`backend::open`](super::open) then moves on to openh264, like the NVENC backend.
//! The render node is the one the decoder and the GPU resize share, unless that
//! one cannot encode H.265, and `Config::device` can name it; see
//! `frame::vaapi::device`.
//!
//! A [`Surface::DmaBuf`] is encoded without touching the CPU. An NV12 buffer at
//! the encoder's size (a VA-API decode, or one [`Surface::resize`] already
//! scaled on the GPU) is imported and encoded in place when the encoder codes
//! exactly that size, with no padding to whole coding blocks. Anything else the
//! driver imports, packed RGB
//! from a PipeWire screen capture above all, goes through the video processor
//! into the encoder's own surface first. RGB and YUV labelled with another
//! space are converted into the stream's; unlabelled YUV is taken to be in it.
//!
//! When the driver refuses to encode a buffer, the backend says so once and
//! sends every later buffer of the same format and modifier through the CPU
//! path. A failure before the driver sees the buffer affects that frame only:
//! one whose producer fence times out is dropped, and any other goes through
//! the CPU. When the CPU path's encode fails too, as after the kernel resets the
//! GPU, the encoder is opened again, on a keyframe, before the error is passed
//! on, and only so often.
//!
//! Every other surface takes the CPU path: [`Surface::to_i420`], interleaved to
//! NV12, and uploaded.
//!
//! Validated on Intel Meteor Lake with iHD 26.1.5: the tests below encode CPU
//! frames, VA-API decodes handed over as DMA-BUFs, and packed RGB buffers at
//! and above the encoder's size, decode each stream with openh264, and compare
//! pixels. The H.265 case decodes with the VA-API decoder, since there is no
//! software one, and was validated on Intel Arrow Lake (iHD 26.1.2). All of
//! them, ignored ones included, also pass on an AMD RX 9070 with radeonsi (Mesa
//! 26.2.6). They skip on a machine without a VA-API device, except the ignored
//! `vaapi_1080p_ladder_stays_on_the_gpu`, which requests hardware explicitly and
//! fails without it.

use std::collections::{HashMap, VecDeque};
use std::time::Instant;

use bytes::Bytes;
use kodecs_vaapi::encode::{Config as VaapiConfig, Encoder, HRD_FRAMES, RateControl};

use super::super::encoder::{Applied, Codec, Config, FrameDrops, Preset};
use super::super::pace::Pace;
use super::{Backend, Encoded, keyframe_annexb};
use crate::color::Matrix;
use crate::frame::{
	DmaBuf, DrmFormat, I420,
	vaapi::{self, REFUSAL},
};
use crate::{Color, Error, Frame, Size, Surface};

pub(crate) const NAME: &str = "vaapi";

/// What [`Vaapi::encode_dmabuf`] made of a frame.
enum Gpu {
	Coded(Vec<u8>),
	/// It takes the CPU path.
	Cpu,
	/// Nothing can read it in time.
	Drop,
}

pub(crate) struct Vaapi {
	encoder: Encoder,
	/// The rate the encoder is told to budget pictures for.
	pace: Pace,
	codec: Codec,
	/// Buffer layouts the driver refused to encode, by format and modifier, and
	/// when, so each costs one failed attempt per [`REFUSAL`] rather than one per
	/// frame.
	refused: HashMap<(DrmFormat, u64), Instant>,
	/// The CPU path's NV12 staging buffer, kept so a frame reuses the last one's
	/// allocation.
	nv12: Vec<u8>,
	ready: VecDeque<Encoded>,
	/// A keyframe asked for on a frame that was dropped, owed to the next one.
	owed_cut: bool,
	/// When the encoder was last opened again, which happens once per [`REFUSAL`].
	reopened: Option<Instant>,
	/// Encodes still to fail, standing in for a driver whose context was lost.
	#[cfg(test)]
	failures: u32,
	/// Frames encoded from a DMA-BUF on the GPU, for the tests to tell the two
	/// paths apart.
	#[cfg(test)]
	gpu_frames: u64,
}

impl Vaapi {
	pub(crate) fn open(config: &Config) -> Result<Box<dyn Backend>, Error> {
		Self::new(config)?.prove()?;
		// The stream gets an encoder of its own: the gray picture stays in the
		// first one's rate control, which the driver does not reset when asked.
		Ok(Box::new(Self::new(config)?))
	}

	/// Codes one gray picture, since a driver can open an encoder it cannot code
	/// with: failing here leaves [`open`](super::open) the next hardware backend,
	/// where a failure on the first frame goes straight to software.
	fn prove(mut self) -> Result<(), Error> {
		let config = self.encoder.config();
		let pixels = config.width as usize * config.height as usize;
		self.nv12.resize(pixels + pixels / 2, 0x80);
		self.submit_nv12(true)
			.map(drop)
			.map_err(|e| Error::codec(e.context("VAAPI cannot code a picture")))
	}

	fn new(config: &Config) -> Result<Self, Error> {
		let bitrate = config.resolved_bitrate().as_bps().min(u32::MAX as u64) as u32;
		let interval = config.keyframe_interval();
		// kodecs-vaapi derives the VUI's primaries and transfer from the matrix, the
		// way SD and HD video pair them, so any other pairing is refused.
		let color = config.resolved_color();
		let paired = match color.matrix {
			Matrix::Bt601 => Color::BT601,
			_ => Color::BT709,
		};
		if color != paired.with_range(color.range) {
			return Err(Error::Unsupported(format!("VA-API cannot signal {color:?}")));
		}
		let codec = match config.codec {
			Codec::H264 => kodecs_vaapi::Codec::H264,
			Codec::H265 => kodecs_vaapi::Codec::H265,
		};
		let (min_qp, max_qp) = config.qp.resolve(kodecs_vaapi::encode::DEFAULT_MIN_QP);
		if max_qp == 0 {
			// libva reads a zero ceiling as none at all.
			return Err(Error::UnsupportedConfig("VA-API cannot hold a QP ceiling of 0".into()));
		}
		let vaapi = VaapiConfig {
			codec,
			width: config.width,
			height: config.height,
			framerate: config.framerate.rounded(),
			bitrate,
			gop: std::num::NonZeroU32::new(interval).unwrap_or(std::num::NonZeroU32::MIN),
			qp: min_qp..=max_qp,
			device: vaapi::device(codec, config.device.render()),
			color: vaapi::color(color)?,
		};
		let encoder = Encoder::new(vaapi).map_err(|e| Error::codec(anyhow::anyhow!("VAAPI encoder init: {e:?}")))?;

		tracing::info!(
			encoder = NAME,
			codec = ?config.codec,
			device = ?encoder.config().device,
			width = config.width,
			height = config.height,
			"opened encoder"
		);
		Ok(Self {
			pace: Pace::new(encoder.config().framerate),
			encoder,
			codec: config.codec,
			refused: HashMap::new(),
			nv12: Vec::new(),
			ready: VecDeque::new(),
			owed_cut: false,
			reopened: None,
			#[cfg(test)]
			failures: 0,
			#[cfg(test)]
			gpu_frames: 0,
		})
	}

	/// Whether the driver refused this layout less than [`REFUSAL`] ago. A refusal
	/// is often a passing one, a driver out of memory, so it is forgotten.
	fn is_refused(&self, key: (DrmFormat, u64)) -> bool {
		self.refused.get(&key).is_some_and(|at| at.elapsed() < REFUSAL)
	}

	/// Encodes `buffer` on the GPU, or says what else to do with its frame.
	///
	/// Holds the producer's lease until the encode has read the buffer.
	fn encode_dmabuf(&mut self, buffer: &DmaBuf, cut: bool) -> Gpu {
		// The fence comes first: a refused layout takes the CPU path, which would
		// wait on a late one again.
		let (descriptor, lease) = match vaapi::import(buffer) {
			Ok(imported) => imported,
			// The CPU path would wait on the same fence again, and fail the
			// encoder over one late frame.
			Err(err) if err.kind() == std::io::ErrorKind::TimedOut => {
				tracing::debug!(encoder = NAME, "the producer's fence timed out; dropping the frame");
				return Gpu::Drop;
			}
			Err(err) => {
				tracing::debug!(encoder = NAME, %err, "DMA-BUF export failed; encoding this frame through the CPU");
				return Gpu::Cpu;
			}
		};
		let key = (buffer.format(), buffer.modifier());
		if self.is_refused(key) {
			return Gpu::Cpu;
		}
		let annexb = self.encoder.encode_dmabuf(descriptor, cut);
		drop(lease);
		match annexb {
			Ok(annexb) => {
				#[cfg(test)]
				{
					self.gpu_frames += 1;
				}
				Gpu::Coded(annexb)
			}
			Err(err) => {
				// Warned the first time only: a layout the GPU never takes is refused
				// again after every `REFUSAL`.
				if self.refused.insert(key, Instant::now()).is_none() {
					tracing::warn!(
						encoder = NAME,
						format = ?key.0,
						modifier = format_args!("{:#x}", key.1),
						err = format!("{err:#}"),
						"VAAPI cannot encode this DMA-BUF layout on the GPU; encoding it through the CPU, retrying now and then"
					);
				}
				Gpu::Cpu
			}
		}
	}

	fn encode_cpu(&mut self, frame: &Frame, cut: bool) -> Result<Vec<u8>, Error> {
		// Only a buffer that `scales` took and the driver then refused is another size.
		let size = Size::new(self.encoder.config().width, self.encoder.config().height);
		let resized;
		let surface = if frame.size() == size {
			&frame.surface
		} else {
			resized = frame.surface.resize(size, &crate::resize::Config::default())?;
			&resized
		};
		let i420 = surface.to_i420()?;
		i420_to_nv12(&i420, &mut self.nv12);
		let err = match self.submit_nv12(cut) {
			Ok(annexb) => return Ok(annexb),
			Err(err) => err,
		};
		// A driver that codes the keyframe and fails every picture after it would
		// otherwise be opened again forever, and the error never passed on.
		if self.reopened.is_some_and(|at| at.elapsed() < REFUSAL) {
			return Err(Error::codec(err.context("VAAPI encode")));
		}
		self.reopened = Some(Instant::now());
		// A reset of the GPU loses the context for good, so only a new encoder codes again.
		tracing::warn!(
			encoder = NAME,
			err = format!("{err:#}"),
			"VAAPI encode failed; opening the encoder again"
		);
		match Encoder::new(self.encoder.config().clone()) {
			Ok(encoder) => self.encoder = encoder,
			Err(reopen) => {
				return Err(Error::codec(
					err.context(format!("VAAPI encode, and opening again failed: {reopen:#}")),
				));
			}
		}
		// Those refusals were the old context's, and so was what its pictures spent.
		self.refused.clear();
		self.pace = Pace::new(self.encoder.config().framerate);
		self.submit_nv12(true)
			.map_err(|e| Error::codec(e.context("VAAPI encode")))
	}

	/// Encodes the staged NV12 picture.
	fn submit_nv12(&mut self, cut: bool) -> anyhow::Result<Vec<u8>> {
		#[cfg(test)]
		if self.failures > 0 {
			self.failures -= 1;
			anyhow::bail!("a simulated lost context");
		}
		self.encoder.encode_nv12(&self.nv12, cut)
	}
}

impl Backend for Vaapi {
	fn encode(&mut self, frame: &Frame, cut: bool) -> Result<(), Error> {
		let cut = cut || self.owed_cut;
		// Rate control budgets each picture by the source's real frame rate.
		self.pace.picture(frame.timestamp);
		self.encoder
			.set_frame_rate(self.pace.rate(self.encoder.config().bitrate));
		let gpu = match &frame.surface {
			Surface::DmaBuf(buffer) => self.encode_dmabuf(buffer, cut),
			_ => Gpu::Cpu,
		};
		let annexb = match gpu {
			Gpu::Coded(annexb) => annexb,
			Gpu::Cpu => self.encode_cpu(frame, cut)?,
			Gpu::Drop => {
				self.owed_cut = cut;
				return Ok(());
			}
		};
		self.owed_cut = false;

		// Submitted and read back within the call, so this is that frame's output.
		// kodecs-vaapi places the IDRs but reports only the bytes.
		let keyframe = keyframe_annexb(self.codec, &annexb);
		self.pace.coded(annexb.len(), keyframe);
		self.ready
			.push_back(Encoded::new(frame.timestamp, Bytes::from(annexb), keyframe));
		Ok(())
	}

	fn receive(&mut self) -> Result<Option<Encoded>, Error> {
		Ok(self.ready.pop_front())
	}

	fn flush(&mut self) -> Result<(), Error> {
		// The encoder submits and reads back synchronously per frame, so nothing
		// is ever buffered.
		Ok(())
	}

	fn set_bitrate(&mut self, bitrate: u64) -> Result<(), Error> {
		// The rate control parameters go out with every frame, so the new rate
		// applies from the next one without an IDR.
		self.encoder
			.set_bitrate(bitrate.min(u32::MAX as u64) as u32)
			.map_err(|e| Error::codec(e.context("VAAPI bitrate change")))
	}

	fn can_cut(&self) -> bool {
		true
	}

	/// Packed RGB is converted on the way into the encoder's surface anyway, so
	/// scaling in that same pass saves a wait on a GPU a game keeps busy.
	fn scales(&self, surface: &Surface) -> bool {
		matches!(surface, Surface::DmaBuf(buffer)
			if vaapi::is_rgb(buffer.format()) && !self.is_refused((buffer.format(), buffer.modifier())))
	}

	fn name(&self) -> &'static str {
		NAME
	}

	fn applied(&self) -> Applied {
		// kodecs-vaapi codes IDR and P pictures one frame at a time and exposes no
		// effort control, so every preset gets the same controls. It sets
		// `disable_frame_skip` on every picture, so rate control never drops one.
		let rate = match self.encoder.rate_control() {
			RateControl::Variable => "VBR",
			RateControl::Constant => "CBR",
		};
		let qp = &self.encoder.config().qp;
		Applied::new(
			Preset::LowLatency,
			format!(
				"IDR/P only, one frame in flight, {rate} within QP {}-{}, {HRD_FRAMES}-frame HRD, no frame skipping",
				qp.start(),
				qp.end()
			),
		)
		.with_frame_drops(FrameDrops::Never)
	}
}

/// Interleave tightly-packed I420 into tightly-packed NV12 in `out`: copy Y
/// as-is, then interleave U and V into the chroma plane.
///
/// `out` is resized to the frame and every byte of it is written, so it can be
/// reused from frame to frame without clearing.
fn i420_to_nv12(i420: &I420, out: &mut Vec<u8>) {
	let (w, h) = (i420.width as usize, i420.height as usize);
	let (cw, ch) = (w / 2, h / 2);

	out.resize(w * h + 2 * cw * ch, 0);
	let (y, uv) = out.split_at_mut(w * h);
	y.copy_from_slice(i420.y());
	for ((pair, &u), &v) in uv.as_chunks_mut::<2>().0.iter_mut().zip(i420.u()).zip(i420.v()) {
		*pair = [u, v];
	}
}

// The round trips decode with openh264, an independent decoder.
#[cfg(all(test, feature = "openh264"))]
mod tests {
	use moq_net::Timestamp;

	use super::*;
	use crate::decode::backend as decode_backend;
	use crate::decode::{Backend as DecodeBackend, Codec as DecodeCodec, Config as DecodeConfig};
	use crate::encode::{Backend as EncodeBackend, Encoder as CrateEncoder, Qp};
	use crate::{FrameRate, Output, Size};

	const WIDTH: u32 = 320;
	const HEIGHT: u32 = 240;

	fn config() -> Config {
		config_at(Size::new(WIDTH, HEIGHT))
	}

	fn config_at(size: Size) -> Config {
		Config {
			backend: EncodeBackend::Named(NAME.into()),
			..Config::new(size.width, size.height, FrameRate::new(30, 1).unwrap())
		}
	}

	/// Real hardware only: the backend itself, so a test can see which path
	/// it took, or `None` to skip on a box with no VA-API H.264 encoder.
	fn backend() -> Option<Vaapi> {
		match Vaapi::new(&config()) {
			Ok(backend) => Some(backend),
			Err(err) => {
				eprintln!("skipping: no VA-API H.264 encoder: {err}");
				None
			}
		}
	}

	/// What a still stretch leaves unspent goes to the next busy pictures, and a slower source must not get twice that.
	#[test]
	#[ignore = "requires a VA-API render node"]
	fn a_slower_source_turning_busy_bursts_no_more() {
		// 5 s still, then noise at 30 pictures a second: the bytes of the first busy second. Times that stand still say
		// nothing about the rate.
		let burst = |gap: u64| -> usize {
			let size = Size::new(640, 480);
			let config = Config {
				framerate: FrameRate::new(60, 1).unwrap(),
				bitrate: Some(moq_net::bandwidth::Rate::from_bps(4_000_000)),
				join: std::time::Duration::from_secs(10),
				..config_at(size)
			};
			let mut backend = Vaapi::new(&config).expect("open the VA-API encoder");
			let mut x = 1u32;
			let sizes: Vec<usize> = (0..180u64)
				.map(|step| {
					let mut bytes = vec![128u8; I420::len(size).unwrap()];
					if step >= 150 {
						for p in &mut bytes[..(size.width * size.height) as usize] {
							x ^= x << 13;
							x ^= x >> 17;
							x ^= x << 5;
							*p = 96 + (x % 64) as u8;
						}
					}
					let at = Timestamp::from_micros(step * gap).unwrap();
					let frame = Frame::new(at, Surface::I420(I420::new(size, bytes).unwrap()));
					backend.encode(&frame, false).expect("encode");
					backend.receive().unwrap().expect("a picture").payload.len()
				})
				.collect();
			sizes[150..].iter().sum()
		};
		let (declared, timed) = (burst(0), burst(33_333));
		eprintln!("first busy second after a still stretch: {declared} bytes budgeted as 60, {timed} with the times");
		assert!(timed <= declared * 11 / 10, "{timed} bytes against {declared}");
	}

	fn decoder(name: &str, output: Output) -> Box<dyn decode_backend::Backend> {
		let config = DecodeConfig {
			backend: DecodeBackend::Named(name.into()),
			output,
			..DecodeConfig::new()
		};
		decode_backend::open(&DecodeCodec::H264.into(), &config).expect("open the decoder")
	}

	/// A static RGBA gradient that varies in both axes, so the chroma planes have
	/// spatial structure and a pitch or plane-split bug corrupts the picture.
	fn gradient_rgba(size: Size) -> Vec<u8> {
		let (w, h) = (size.width as usize, size.height as usize);
		let mut rgba = vec![0u8; w * h * 4];
		for y in 0..h {
			for x in 0..w {
				let i = (y * w + x) * 4;
				rgba[i] = (x * 255 / w) as u8;
				rgba[i + 1] = (y * 255 / h) as u8;
				rgba[i + 2] = ((x + y) * 255 / (w + h)) as u8;
				rgba[i + 3] = 255;
			}
		}
		rgba
	}

	/// Mean absolute difference between two planes.
	fn mae(a: &[u8], b: &[u8]) -> u64 {
		assert_eq!(a.len(), b.len());
		a.iter().zip(b).map(|(&x, &y)| x.abs_diff(y) as u64).sum::<u64>() / a.len() as u64
	}

	fn at(index: u64) -> Timestamp {
		Timestamp::from_micros(index * 33_333).unwrap()
	}

	/// Encodes each frame with `backend` and decodes the stream with openh264,
	/// an independent decoder.
	fn round_trip(backend: &mut Vaapi, frames: &[Frame]) -> Vec<Frame> {
		let mut software = decoder("openh264", Output::Cpu);
		let mut decoded = Vec::new();
		for (index, frame) in frames.iter().enumerate() {
			for encoded in backend.encode_all(frame, index == 0).expect("encode") {
				decoded.extend(
					software
						.decode_all(encoded.payload, encoded.timestamp, index == 0)
						.expect("decode"),
				);
			}
		}
		decoded.extend(software.flush_all().expect("flush"));
		assert_eq!(decoded.len(), frames.len(), "pictures went missing");
		decoded
	}

	/// Asserts every plane of `decoded` is within `tolerance` of `expected` on average.
	///
	/// A lossy round trip of this smooth gradient lands within 2 to 4 code
	/// values; 8 (10 across two generations of coding) leaves room for encoder
	/// variation while a swapped chroma plane or a stride bug misses by 30 or
	/// more.
	fn assert_close(decoded: &Frame, expected: &I420, tolerance: u64) {
		let i420 = decoded.surface.to_i420().unwrap();
		assert_eq!((i420.width(), i420.height()), (expected.width(), expected.height()));
		for (plane, (a, b)) in [
			(i420.y(), expected.y()),
			(i420.u(), expected.u()),
			(i420.v(), expected.v()),
		]
		.into_iter()
		.enumerate()
		{
			let error = mae(a, b);
			assert!(error < tolerance, "plane {plane} is off by {error} on average");
		}
	}

	/// The reused staging buffer takes each frame's size and carries nothing
	/// over from a larger frame before it. Needs no hardware.
	#[test]
	fn the_nv12_staging_buffer_is_rewritten_per_frame() {
		let mut nv12 = Vec::new();
		let large = Size::new(64, 64);
		let large = I420::from_rgba(&gradient_rgba(large), large.width * 4, large).unwrap();
		i420_to_nv12(&large, &mut nv12);

		let small = Size::new(32, 16);
		let small = I420::from_rgba(&gradient_rgba(small), small.width * 4, small).unwrap();
		i420_to_nv12(&small, &mut nv12);

		let luma = small.y().len();
		assert_eq!(nv12.len(), luma * 3 / 2);
		assert_eq!(&nv12[..luma], small.y());
		for (index, pair) in nv12[luma..].as_chunks::<2>().0.iter().enumerate() {
			assert_eq!(*pair, [small.u()[index], small.v()[index]], "chroma pair {index}");
		}
	}

	/// CPU frames come back from an independent decoder as the picture that
	/// went in, which a stride or chroma-order bug in the upload would break.
	#[test]
	fn cpu_frames_round_trip_through_a_software_decoder() {
		let Some(mut backend) = backend() else { return };
		let size = Size::new(WIDTH, HEIGHT);
		let rgba = gradient_rgba(size);
		let expected = I420::from_rgba(&rgba, WIDTH * 4, size).unwrap();
		let frames: Vec<Frame> = (0..5)
			.map(|i| Frame::new(at(i), Surface::rgba(&rgba, size).unwrap()))
			.collect();

		for frame in round_trip(&mut backend, &frames) {
			assert_close(&frame, &expected, 8);
		}
	}

	/// A VA-API decode handed out as DMA-BUFs is re-encoded without leaving the
	/// GPU, the transcode path, and still carries the picture.
	#[test]
	fn decoded_dmabufs_are_encoded_on_the_gpu() {
		let Some(mut backend) = backend() else { return };
		let size = Size::new(WIDTH, HEIGHT);
		let rgba = gradient_rgba(size);
		let expected = I420::from_rgba(&rgba, WIDTH * 4, size).unwrap();

		// A software-encoded source stream, decoded by VA-API into DMA-BUFs.
		let mut source = CrateEncoder::new(&Config {
			backend: EncodeBackend::Software,
			..Config::new(WIDTH, HEIGHT, FrameRate::new(30, 1).unwrap())
		})
		.unwrap();
		let mut hardware = decoder(NAME, Output::Native);
		let mut frames = Vec::new();
		for i in 0..5 {
			if i == 0 {
				source.cut().unwrap();
			}
			let frame = Frame::new(at(i), Surface::rgba(&rgba, size).unwrap());
			for encoded in source.encode_all(&frame).unwrap() {
				frames.extend(hardware.decode_all(encoded.payload, encoded.timestamp, i == 0).unwrap());
			}
		}
		frames.extend(hardware.flush_all().unwrap());
		assert!(
			frames.iter().all(|frame| matches!(frame.surface, Surface::DmaBuf(_))),
			"the decoder handed out CPU frames, so nothing here tests the GPU path"
		);

		let decoded = round_trip(&mut backend, &frames);
		assert!(
			backend.gpu_frames > 0 && backend.refused.is_empty(),
			"the encoder fell back to the CPU"
		);
		for frame in decoded {
			// Two generations of lossy coding.
			assert_close(&frame, &expected, 10);
		}
	}

	/// A packed RGB DMA-BUF, what a PipeWire screen capture delivers, is scaled
	/// and converted on the GPU and encoded from there.
	#[test]
	fn an_rgb_dmabuf_is_scaled_and_encoded_on_the_gpu() {
		let Some(mut backend) = backend() else { return };
		let source_size = Size::new(WIDTH * 2, HEIGHT * 2);
		let rgba = gradient_rgba(source_size);
		let Some(buffer) = vaapi::testing::bgrx_dmabuf(&rgba, source_size) else {
			eprintln!("skipping: no VA-API device to allocate a BGRX surface on");
			return;
		};
		let frame = Frame::new(at(0), Surface::DmaBuf(buffer));

		let scaled = frame
			.resize(Size::new(WIDTH, HEIGHT), &crate::resize::Config::default())
			.expect("resize");
		let Surface::DmaBuf(ref buffer) = scaled.surface else {
			panic!("the resize left the GPU");
		};
		assert_eq!(buffer.format(), crate::DrmFormat::NV12);
		assert_eq!((buffer.width(), buffer.height()), (WIDTH, HEIGHT));

		let expected = I420::from_rgba(&rgba, source_size.width * 4, source_size)
			.unwrap()
			.resize(Size::new(WIDTH, HEIGHT))
			.unwrap();
		// The GPU read-back of the scaled buffer, before any coding.
		let read_back = scaled.surface.to_i420().expect("read the scaled buffer back");
		assert_eq!(read_back.color(), Some(crate::Color::infer(source_size)));

		let decoded = round_trip(&mut backend, std::slice::from_ref(&scaled));
		assert!(
			backend.gpu_frames > 0 && backend.refused.is_empty(),
			"the encoder fell back to the CPU"
		);
		assert_close(&decoded[0], &expected, 10);
	}

	/// The encoder takes a packed RGB DMA-BUF at its own size directly.
	#[test]
	fn an_rgb_dmabuf_at_the_encoder_size_is_converted_on_the_gpu() {
		let Some(mut backend) = backend() else { return };
		let size = Size::new(WIDTH, HEIGHT);
		let rgba = gradient_rgba(size);
		let Some(buffer) = vaapi::testing::bgrx_dmabuf(&rgba, size) else {
			eprintln!("skipping: no VA-API device to allocate a BGRX surface on");
			return;
		};
		let expected = I420::from_rgba(&rgba, WIDTH * 4, size).unwrap();

		let decoded = round_trip(&mut backend, &[Frame::new(at(0), Surface::DmaBuf(buffer))]);
		assert!(
			backend.gpu_frames > 0 && backend.refused.is_empty(),
			"the encoder fell back to the CPU"
		);
		assert_close(&decoded[0], &expected, 10);
	}

	/// H.265 takes the same GPU path: a packed RGB DMA-BUF is converted on the
	/// GPU and encoded from there, and the VA-API decoder, the H.265 decoder a
	/// Linux box without NVIDIA has, gets the picture back.
	#[test]
	fn an_rgb_dmabuf_is_encoded_as_h265_on_the_gpu() {
		// radeonsi encodes H.265 no narrower than 384.
		let size = Size::new(640, 480);
		let Ok(mut backend) = Vaapi::new(&Config {
			backend: EncodeBackend::Named(NAME.into()),
			codec: Codec::H265,
			..Config::new(size.width, size.height, FrameRate::new(30, 1).unwrap())
		}) else {
			eprintln!("skipping: no VA-API H.265 encoder");
			return;
		};
		let rgba = gradient_rgba(size);
		let expected = I420::from_rgba(&rgba, size.width * 4, size).unwrap();
		let mut frames = Vec::new();
		for i in 0..3 {
			let Some(buffer) = vaapi::testing::bgrx_dmabuf(&rgba, size) else {
				eprintln!("skipping: no VA-API device to allocate a BGRX surface on");
				return;
			};
			frames.push(Frame::new(at(i), Surface::DmaBuf(buffer)));
		}
		let config = DecodeConfig {
			backend: DecodeBackend::Named(NAME.into()),
			output: Output::Cpu,
			..DecodeConfig::new()
		};
		let mut hardware = decode_backend::open(&DecodeCodec::H265.into(), &config).expect("the VA-API H.265 decoder");

		let mut decoded = Vec::new();
		for (index, frame) in frames.iter().enumerate() {
			for encoded in backend.encode_all(frame, index == 0).expect("encode") {
				assert_eq!(encoded.keyframe, index == 0, "picture {index} keyframe flag");
				decoded.extend(
					hardware
						.decode_all(encoded.payload, encoded.timestamp, encoded.keyframe)
						.expect("decode"),
				);
			}
		}
		decoded.extend(hardware.flush_all().expect("flush"));
		assert_eq!(backend.gpu_frames, 3, "the encoder fell back to the CPU");
		assert!(backend.refused.is_empty());
		assert_eq!(decoded.len(), frames.len(), "pictures went missing");
		for frame in decoded {
			assert_close(&frame, &expected, 10);
		}
	}

	/// A capture at another size reaches the backend as it is, so it is scaled
	/// once into the encoder's own surface, not first into a copy of its own.
	#[test]
	fn an_rgb_capture_is_scaled_by_the_encoder() {
		let size = Size::new(WIDTH * 2, HEIGHT * 2);
		let rgba = gradient_rgba(size);
		let Some(buffer) = vaapi::testing::bgrx_dmabuf(&rgba, size) else {
			eprintln!("skipping: no VA-API device to allocate a BGRX surface on");
			return;
		};
		let layout = (buffer.format(), buffer.modifier());
		let frames = [Frame::new(at(0), Surface::DmaBuf(buffer))];
		let expected = I420::from_rgba(&rgba, size.width * 4, size)
			.unwrap()
			.resize(Size::new(WIDTH, HEIGHT))
			.unwrap();

		// A layout the driver refuses still comes out right, through the CPU.
		for refused in [false, true] {
			let Some(mut backend) = backend() else { return };
			if refused {
				backend.refused.insert(layout, Instant::now());
			}
			assert_eq!(backend.scales(&frames[0].surface), !refused);
			let decoded = round_trip(&mut backend, &frames);
			assert_eq!(backend.gpu_frames, u64::from(!refused));
			assert_close(&decoded[0], &expected, 10);
		}
	}

	/// A refusal is forgotten after a while, so a passing driver failure does not
	/// keep a capture on the CPU for the rest of the broadcast.
	#[test]
	fn a_refused_layout_is_tried_again_later() {
		let size = Size::new(WIDTH, HEIGHT);
		let Some(buffer) = vaapi::testing::bgrx_dmabuf(&gradient_rgba(size), size) else {
			eprintln!("skipping: no VA-API device to allocate a BGRX surface on");
			return;
		};
		let Some(mut backend) = backend() else { return };
		let layout = (buffer.format(), buffer.modifier());
		backend.refused.insert(layout, Instant::now());
		assert!(backend.is_refused(layout));
		let past = Instant::now().checked_sub(REFUSAL).expect("a clock that far back");
		backend.refused.insert(layout, past);
		let frames = [Frame::new(at(0), Surface::DmaBuf(buffer))];
		round_trip(&mut backend, &frames);
		assert_eq!(backend.gpu_frames, 1, "the layout stayed on the CPU");
	}

	/// A bitrate change reaches the encoder instead of being refused.
	#[test]
	fn the_bitrate_can_change_mid_stream() {
		let Some(mut backend) = backend() else { return };
		let size = Size::new(WIDTH, HEIGHT);
		let rgba = gradient_rgba(size);
		let frames: Vec<Frame> = (0..6)
			.map(|i| Frame::new(at(i), Surface::rgba(&rgba, size).unwrap()))
			.collect();
		for (index, frame) in frames.iter().enumerate() {
			if index == 3 {
				backend.set_bitrate(250_000).expect("set the bitrate");
			}
			assert!(!backend.encode_all(frame, index == 0).expect("encode").is_empty());
		}
		assert_eq!(backend.encoder.config().bitrate, 250_000);
	}

	/// A calm scene spends well under a generous bitrate, held there by the
	/// quantizer floor; a busy one is held to its bitrate, and to a lower one once
	/// `set_bitrate` moves it. One opening keyframe, so the seconds measured are
	/// rate control's alone. The busy rates leave room above what noise costs at
	/// the coarsest quantizer, which on VCN 4 is about 350 kbit/s in H.265 at this
	/// size. iHD's H.264 rate control lets single seconds of noise run a fifth over
	/// the bitrate (a seventh in CBR), so the peak bound is loose; radeonsi held
	/// these within 2%. Measured on Arrow Lake (iHD 26.1.2), an RX 9070 (Mesa
	/// 26.0.8, whose VCN 5 encodes no H.265 this narrow), and a Raphael iGPU
	/// (Mesa 26.3), whose H.264 spent 1.9 Mbit/s on the calm scene.
	#[test]
	fn quality_under_the_bitrate() {
		use super::super::test_util::{Scene, spend};

		for codec in [Codec::H264, Codec::H265] {
			let at = |bps: u64| Config {
				bitrate: Some(moq_net::bandwidth::Rate::from_bps(bps)),
				codec,
				join: std::time::Duration::from_secs(10),
				..config()
			};
			let Some(calm) = spend(&at(8_000_000), Scene::Calm, None) else {
				eprintln!("skipping: no VA-API {codec:?} encoder");
				continue;
			};
			assert!(
				calm.mean < 8_000_000 / 3,
				"{codec:?}: a calm scene filled the bitrate: {calm:?}"
			);

			let busy = spend(&at(2_000_000), Scene::Busy, None).unwrap();
			assert!(busy.mean > 1_600_000, "{codec:?}: a busy scene fell short: {busy:?}");
			assert!(
				busy.peak <= 2_600_000,
				"{codec:?}: a busy scene broke the bitrate: {busy:?}"
			);

			let moved = spend(&at(2_000_000), Scene::Busy, Some(1_000_000)).unwrap();
			assert!(
				(800_000..=1_300_000).contains(&moved.peak),
				"{codec:?}: the bitrate did not follow set_bitrate: {moved:?}"
			);
		}
	}

	/// A still picture that turns to noise is held to the bitrate about as well
	/// as noise throughout: the first busy frames spend what the still one left in
	/// the [`HRD_FRAMES`] buffer. A known failure on radeonsi, which peaks at 5.41
	/// Mbit/s with twelve frames (4.83 with six). With three it was measured at 2.18 to 2.24 Mbit/s
	/// here on an RX 9070 (Mesa
	/// 26.0.8 and 26.3) and a Radeon 610M (Mesa 26.3); FFmpeg's
	/// `{h264,hevc}_vaapi` with a second of buffer, as OBS sets it, peaked at
	/// 10.6 and 12.7 on the same switch. Wider than the test above, since VCN 5
	/// encodes no H.265 under 384 pixels wide.
	#[test]
	fn a_still_scene_turning_busy_holds_the_bitrate() {
		use super::super::test_util::{Scene, spend};

		for codec in [Codec::H264, Codec::H265] {
			let config = Config {
				bitrate: Some(moq_net::bandwidth::Rate::from_bps(2_000_000)),
				codec,
				join: std::time::Duration::from_secs(10),
				..config_at(Size::new(640, 360))
			};
			let Some(waking) = spend(&config, Scene::Waking, None) else {
				eprintln!("skipping: no VA-API {codec:?} encoder");
				continue;
			};
			assert!(
				waking.peak <= 2_600_000,
				"{codec:?}: a scene turning busy broke the bitrate: {waking:?}"
			);
		}
	}

	/// The configured bounds reach kodecs-vaapi's config, which every picture's
	/// rate control parameters read, and [`Applied`] names them: unset keeps
	/// kodecs-vaapi's 24-51, and a ceiling below that floor pulls it down. Skips
	/// without a VA-API H.264 encoder.
	#[test]
	fn the_qp_bounds_reach_the_encoder() {
		for (qp, expected) in [
			(Qp::default(), "QP 24-51"),
			(Qp::default().with_min(30), "QP 30-51"),
			(Qp::default().with_max(34), "QP 24-34"),
			(Qp::default().with_max(20), "QP 20-20"),
			(Qp::default().with_min(10).with_max(40), "QP 10-40"),
		] {
			let backend = match Vaapi::new(&Config { qp, ..config() }) {
				Ok(backend) => backend,
				Err(err) => {
					eprintln!("skipping: no VA-API H.264 encoder: {err}");
					return;
				}
			};
			let controls = backend.applied().controls;
			assert!(controls.contains(expected), "{qp:?}: {controls}");
		}
	}

	/// A ceiling of 0, which libva would read as none, is refused before any
	/// device opens.
	#[test]
	fn a_zero_qp_ceiling_is_refused() {
		let qp = Qp::default().with_max(0);
		let err = Vaapi::new(&Config { qp, ..config() }).err().expect("refused");
		assert!(matches!(err, Error::UnsupportedConfig(_)), "{err:?}");
	}

	/// A still, detailed picture's periodic keyframe is held to the HRD, a few
	/// frames of the bitrate; a ceiling keeps it sharp by spending past the
	/// bitrate instead. Skips a codec without a VA-API encoder.
	#[test]
	fn a_qp_ceiling_keeps_a_still_keyframe_sharp() {
		use super::super::test_util::still_keyframe;

		for codec in [Codec::H264, Codec::H265] {
			// Half the default rate, so the 12-frame HRD holds the tight budget this test needs.
			let at = |qp| Config {
				codec,
				qp,
				bitrate: Some(moq_net::bandwidth::Rate::from_kbps(700)),
				..config_at(Size::new(640, 360))
			};
			let Some((held, _)) = still_keyframe(&at(Qp::default())) else {
				eprintln!("skipping: no VA-API {codec:?} encoder");
				continue;
			};
			let (sharp, _) = still_keyframe(&at(Qp::default().with_max(34))).unwrap();
			eprintln!("{codec:?} second keyframe: {held} bytes without a ceiling, {sharp} with QP 34");
			assert!(
				sharp > 2 * held,
				"{codec:?}: the ceiling did not sharpen the keyframe: {held} -> {sharp}"
			);
		}
	}

	/// The floor still holds a calm scene under a generous bitrate when a
	/// ceiling is set too. Skips a codec without a VA-API encoder.
	#[test]
	fn the_qp_floor_holds_under_a_ceiling() {
		use super::super::test_util::{Scene, spend};

		for codec in [Codec::H264, Codec::H265] {
			let at = |qp| Config {
				bitrate: Some(moq_net::bandwidth::Rate::from_bps(8_000_000)),
				codec,
				join: std::time::Duration::from_secs(10),
				qp,
				..config_at(Size::new(640, 360))
			};
			let Some(floored) = spend(&at(Qp::default().with_min(36).with_max(40)), Scene::Calm, None) else {
				eprintln!("skipping: no VA-API {codec:?} encoder");
				continue;
			};
			let unfloored = spend(&at(Qp::default().with_min(10).with_max(40)), Scene::Calm, None).unwrap();
			eprintln!("{codec:?} calm scene: {floored:?} with a floor of 36, {unfloored:?} with 10");
			assert!(
				unfloored.mean > floored.mean * 3 / 2,
				"{codec:?}: a floor of 36 {floored:?} against 10 {unfloored:?}"
			);
		}
	}

	/// A buffer the driver cannot import is encoded through the CPU, and its
	/// layout is not tried on the GPU again.
	#[test]
	fn a_refused_dmabuf_is_encoded_through_the_cpu() {
		let Some(mut backend) = backend() else { return };
		let size = Size::new(WIDTH, HEIGHT);
		let rgba = gradient_rgba(size);
		let expected = I420::from_rgba(&rgba, WIDTH * 4, size).unwrap();
		let frames: Vec<Frame> = (0..3)
			.map(|i| {
				let buffer = vaapi::testing::unimportable_dmabuf(expected.clone());
				Frame::new(at(i), Surface::DmaBuf(buffer))
			})
			.collect();

		let decoded = round_trip(&mut backend, &frames);
		assert_eq!(backend.gpu_frames, 0);
		assert_eq!(backend.refused.len(), 1, "the refused layout is remembered once");
		for frame in decoded {
			assert_close(&frame, &expected, 8);
		}
	}

	/// A buffer the video processor cannot import is resized on the CPU, the
	/// same as without VA-API.
	#[test]
	fn a_refused_dmabuf_is_resized_on_the_cpu() {
		let size = Size::new(WIDTH, HEIGHT);
		let expected = I420::from_rgba(&gradient_rgba(size), WIDTH * 4, size).unwrap();
		let buffer = vaapi::testing::unimportable_dmabuf(expected.clone());
		let half = Size::new(WIDTH / 2, HEIGHT / 2);
		let scaled = Frame::new(at(0), Surface::DmaBuf(buffer))
			.resize(half, &crate::resize::Config::default())
			.expect("resize");
		let Surface::I420(ref pixels) = scaled.surface else {
			panic!("a refused buffer came back on the GPU");
		};
		let reference = expected.resize(half).unwrap();
		assert_eq!(mae(pixels.y(), reference.y()), 0, "the CPU path is the CPU resize");
	}

	/// A producer fence that never signals costs that frame alone, and the
	/// keyframe asked for on it goes to the next one.
	#[test]
	fn a_fence_timeout_drops_only_its_frame() {
		use crate::frame::{DmaBufLayout, DmaBufPlane};

		let Some(mut backend) = backend() else { return };
		let size = Size::new(WIDTH, HEIGHT);
		let picture = |index| Frame::new(at(index), Surface::rgba(&gradient_rgba(size), size).unwrap());
		backend.encode_all(&picture(0), true).expect("encode");

		// A pipe nobody writes to polls as a fence that never signals.
		let (reader, _writer) = std::io::pipe().expect("a pipe");
		let layout = DmaBufLayout::new(
			DrmFormat::NV12,
			size,
			vec![DmaBufPlane::new(0, WIDTH), DmaBufPlane::new(WIDTH * HEIGHT, WIDTH)],
		);
		let stuck = DmaBuf::new(reader.into(), layout, ()).expect("a well-formed DMA-BUF");
		let lost = backend
			.encode_all(&Frame::new(at(1), Surface::DmaBuf(stuck.clone())), true)
			.expect("only the frame is lost");
		assert!(lost.is_empty());

		let next = backend.encode_all(&picture(2), false).expect("encode");
		assert!(next[0].keyframe, "the keyframe was still owed");
		assert!(backend.refused.is_empty(), "a late frame refused its layout");

		// A layout already refused goes to the CPU, which would wait all over again.
		backend
			.refused
			.insert((stuck.format(), stuck.modifier()), Instant::now());
		let lost = backend
			.encode_all(&Frame::new(at(3), Surface::DmaBuf(stuck)), false)
			.expect("refused or not, only the frame is lost");
		assert!(lost.is_empty());
	}

	/// A driver whose context is lost gets a new encoder, on a keyframe, but
	/// not a second one right away, and the error comes back.
	#[test]
	fn a_lost_context_reopens_the_encoder_once() {
		let Some(mut backend) = backend() else { return };
		let size = Size::new(WIDTH, HEIGHT);
		let picture = |index| Frame::new(at(index), Surface::rgba(&gradient_rgba(size), size).unwrap());
		backend.encode_all(&picture(0), true).expect("encode");

		backend.failures = 1;
		let again = backend.encode_all(&picture(1), false).expect("a new encoder");
		assert!(again[0].keyframe, "a new encoder starts on a keyframe");

		// A driver that codes the keyframe and nothing after it.
		backend.failures = 1;
		backend
			.encode_all(&picture(2), false)
			.expect_err("opened again moments ago");

		backend.reopened = Instant::now().checked_sub(REFUSAL);
		backend.failures = 1;
		backend
			.encode_all(&picture(3), false)
			.expect("long enough since the last one");

		backend.reopened = None;
		backend.failures = 2;
		backend
			.encode_all(&picture(4), false)
			.expect_err("the new encoder fails too");
		assert_eq!(backend.failures, 0, "it is opened again only once");
	}

	/// An encoder that opens but cannot code is refused at open, so the next
	/// backend is tried.
	#[test]
	fn an_encoder_that_cannot_code_does_not_open() {
		let Some(mut broken) = backend() else { return };
		broken.failures = 1;
		broken.prove().expect_err("it codes nothing");
		backend().expect("opened once already").prove().expect("this one codes");
	}

	/// Rate control never drops a frame, even under a cap far below what fresh
	/// noise costs, and the report says so whatever was asked for.
	#[test]
	fn every_frame_comes_out_under_a_tight_cap() {
		use super::super::test_util::noise_units;

		for codec in [Codec::H264, Codec::H265] {
			for frame_drops in [FrameDrops::Allowed, FrameDrops::Never] {
				let config = Config {
					bitrate: Some(moq_net::bandwidth::Rate::from_bps(50_000)),
					codec,
					frame_drops,
					..config_at(Size::new(640, 480))
				};
				let Some((fed, units)) = noise_units(&config, 30) else {
					eprintln!("skipping: no VA-API {codec:?} encoder");
					continue;
				};
				assert_eq!(units, fed, "{codec:?} {frame_drops:?} dropped a frame");
				let applied = CrateEncoder::new(&config).unwrap().applied();
				assert_eq!(applied.frame_drops, FrameDrops::Never, "{codec:?} {frame_drops:?}");
			}
		}
	}

	/// The SPS names the color space the stream was configured with, read back
	/// out of the bitstream.
	#[test]
	fn the_sps_declares_the_color_space() {
		use super::super::test_util::{BT601_DESCRIBED, BT709_DESCRIBED, declared_color, declared_reorder};
		use crate::Color;

		// Opposite of the space `resolved_color` would infer from the size, so a
		// backend that ignores `Config::color` cannot pass.
		for (size, color, described) in [
			(Size::new(640, 480), Color::BT709, BT709_DESCRIBED),
			(Size::new(1920, 1080), Color::BT601, BT601_DESCRIBED),
		] {
			let config = Config {
				backend: EncodeBackend::Named(NAME.into()),
				color: Some(color),
				..Config::new(size.width, size.height, FrameRate::new(30, 1).unwrap())
			};
			let Ok(mut backend) = Vaapi::new(&config) else {
				eprintln!("skipping: no VA-API H.264 encoder");
				return;
			};
			let rgba = [255u8, 0, 0, 255].repeat(size.pixels() as usize);
			let frame = Frame::new(at(0), Surface::rgba(&rgba, size).unwrap());
			let encoded = backend.encode_all(&frame, true).unwrap();
			let annexb = &encoded.first().expect("a keyframe").payload;
			assert_eq!(declared_color(annexb), Some(described), "{size} SPS color description");
			// MediaCodec holds pictures of a stream that does not say this.
			assert_eq!(declared_reorder(annexb), Some(0), "{size} SPS reordering");
		}
	}
}

#[cfg(test)]
mod hardware_tests {
	use super::*;
	use crate::{FrameRate, Output, Size, decode, encode};
	use moq_net::Timestamp;

	/// Decode one 1080p source and scale/encode every picture at each ladder size.
	/// Explicitly requested hardware must fail, never skip or accept CPU transfers.
	/// The tests above check pixels with an independent software decoder; this
	/// proof deliberately compiles without a software codec.
	#[test]
	#[ignore = "requires a VA-API decode/VPP/encode device"]
	fn vaapi_1080p_ladder_stays_on_the_gpu() {
		const FRAMES: usize = 12;
		let size = Size::new(1920, 1080);
		let mut config = Config::new(size.width, size.height, FrameRate::new(30, 1).unwrap());
		config.backend = encode::Backend::Hardware;
		let mut source = encode::Encoder::new(&config).expect("hardware source encoder");
		assert_eq!(source.name(), NAME, "run on a VA-API host without NVIDIA");
		let video = hang::catalog::VideoConfig::new(hang::catalog::H264 {
			in_band: true,
			profile: 0x4d,
			constraints: 0,
			level: 40,
		});
		let mut config = decode::Config::new();
		config.backend = decode::Backend::Hardware;
		config.output = Output::Native;
		let mut decoder = decode::Decoder::new(&video, &config).expect("hardware source decoder");
		assert_eq!(decoder.name(), crate::decode::backend::vaapi::NAME);

		let pixels = I420::new(size, vec![128; size.pixels() as usize * 3 / 2]).unwrap();
		let mut frames = Vec::new();
		for index in 0..FRAMES {
			let timestamp = Timestamp::from_micros(index as u64 * 33_333).unwrap();
			let frame = Frame::new(timestamp, Surface::I420(pixels.clone()));
			for packet in source.encode_all(&frame).expect("encode source") {
				frames.extend(
					decoder
						.decode_all(&packet.payload, packet.timestamp, packet.keyframe)
						.expect("decode source"),
				);
			}
		}
		for packet in source.flush_all().expect("finish source") {
			frames.extend(
				decoder
					.decode_all(&packet.payload, packet.timestamp, packet.keyframe)
					.expect("decode source tail"),
			);
		}
		frames.extend(decoder.flush_all().expect("flush source decoder"));
		assert_eq!(frames.len(), FRAMES);
		assert!(
			frames.iter().all(|frame| matches!(frame.surface, Surface::DmaBuf(_))),
			"decode downloaded pixels"
		);

		for size in [Size::new(1280, 720), Size::new(852, 480), Size::new(640, 360)] {
			let mut config = Config::new(size.width, size.height, FrameRate::new(30, 1).unwrap());
			config.color = frames[0].surface.color();
			let mut encoder = Vaapi::new(&config).expect("rung encoder");
			let mut output = decode::Decoder::new(
				&video,
				&decode::Config {
					backend: decode::Backend::Hardware,
					output: Output::Native,
					..decode::Config::new()
				},
			)
			.expect("rung decoder");
			assert_eq!(output.name(), crate::decode::backend::vaapi::NAME);
			let mut decoded = Vec::new();
			for (index, frame) in frames.iter().enumerate() {
				let scaled = frame
					.resize(size, &crate::resize::Config::default())
					.expect("VPP resize");
				assert!(
					matches!(scaled.surface, Surface::DmaBuf(_)),
					"{size}: resize downloaded pixels"
				);
				assert_eq!(scaled.size(), size);
				for packet in encoder.encode_all(&scaled, index == 0).expect("encode rung") {
					decoded.extend(
						output
							.decode_all(&packet.payload, packet.timestamp, packet.keyframe)
							.expect("decode rung"),
					);
				}
			}
			decoded.extend(output.flush_all().expect("flush rung decoder"));
			assert_eq!(encoder.gpu_frames, FRAMES as u64, "{size}: encoder used CPU transfers");
			assert!(encoder.refused.is_empty());
			assert_eq!(decoded.len(), FRAMES, "{size}: lost output pictures");
			assert!(
				decoded.iter().all(|frame| frame.size() == size),
				"{size}: wrong output size"
			);
		}
	}
}
