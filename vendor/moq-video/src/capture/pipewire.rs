//! Screen and camera capture via PipeWire (Linux, Wayland and X11).
//!
//! The ScreenCast portal owns screen selection: [`open`] pops the compositor's
//! picker dialog, the user chooses a monitor or window, and the portal hands us
//! a PipeWire fd + node id. Cameras are PipeWire nodes too, reached as described in
//! [`camera`]. For either, a dedicated thread then runs the PipeWire main loop,
//! forwarding DMA-BUF frames without copying when the producer offers them and
//! converting shared-memory frames to CPU [`I420`] otherwise. It pushes both into
//! the shared [`FrameChannel`] (callback-driven like the macOS delegate, not a
//! pull-style pump).
//!
//! Two screen quirks worth knowing:
//! - An on-demand `publish_capture` releases the capture while unwatched and
//!   reopens it for the next viewer. A fresh portal session would re-prompt the
//!   picker every time, so the portal's restore token is kept with the selection
//!   and consumed by the next [`open`], which restores the same grant without a
//!   dialog (on compositors that support persistence). The grant lasts until the
//!   user revokes it, so a caller can also persist the token for a later process
//!   (`Selection::restore_token`). The token is forgotten when the
//!   compositor ends the stream (the user hit "stop sharing"), so a revoked
//!   grant is asked for again rather than silently resumed.
//! - Compositors only deliver frames on damage, so a still screen would starve
//!   the encoder and stall the player. The screen's channel repeats the last
//!   frame at a 20 Hz floor (see [`FrameChannel::repeating`]). Cameras deliver
//!   every interval, so their channels never repeat.

use std::borrow::Cow;
use std::cell::RefCell;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::rc::Rc;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use ashpd::desktop::PersistMode;
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use kio::clock::Instant;
use pipewire as pw;
use pw::spa;
use spa::buffer::DataType;
use spa::param::video::{VideoFormat, VideoInfoRaw};

use super::channel::FrameChannel;
use super::mode::Request;
use super::portal;
use super::pump::Geometry;
use super::settle::{Settle, Settled};
use super::{Config, Stream};
use crate::color::{Primaries, Range};
use crate::frame::{DmaBuf, DmaBufFrame, DmaBufLayout, DmaBufPlane, DrmFormat, I420, Surface, wait_dma_buf_readable};
use crate::{Color, Error, Size};

const DEFAULT_FRAMERATE: u32 = 30;
// libspa 0.10 omits this flag from its safe wrapper, but exposes the raw bits.
const CHUNK_FLAG_EMPTY: i32 = 1 << 1;
/// The producer sends the negotiated format right after the stream connects;
/// if nothing arrives the session is broken (or the grant was revoked mid-setup).
const FORMAT_TIMEOUT: Duration = Duration::from_secs(10);
/// ScreenCast compositors deliver the current content as a first frame right
/// after negotiation, and a camera starts streaming once linked; none arriving
/// means the session is broken, so fail `open` rather than hand the encoder a
/// stream that will never produce (same first-frame wait as the macOS
/// ScreenCaptureKit backend).
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

fn err(ctx: &str, e: impl std::fmt::Display) -> Error {
	Error::codec(anyhow::anyhow!("{ctx}: {e}"))
}

pub(super) mod camera;

/// Open a system-picked screen or window and stream frames from a PipeWire thread.
pub(super) async fn open(config: &Config, selection: &portal::Selection) -> Result<Stream, Error> {
	let (node_id, fd, session) = portal_negotiate(config.cursor.drawn(), selection).await?;
	start(
		config,
		Capture {
			kind: Kind::Screen,
			selection: Some(selection.clone()),
			remote: Some(fd),
			target: Target::Node(node_id),
			label: format!("pipewire:{node_id}"),
		},
		Some(session),
	)
	.await
}

/// What a capture loop streams, and where it finds it.
struct Capture {
	kind: Kind,
	selection: Option<portal::Selection>,
	/// A portal's PipeWire remote, or `None` for the session's own socket.
	remote: Option<OwnedFd>,
	target: Target,
	label: String,
}

/// Whether a loop captures a screen or a camera.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
	Screen,
	Camera,
}

impl Kind {
	/// The producer, as error messages name it.
	fn producer(self) -> &'static str {
		match self {
			Self::Screen => "the compositor",
			Self::Camera => "the camera",
		}
	}
}

/// The node a capture loop links to.
enum Target {
	/// A node id granted by the ScreenCast portal.
	Node(u32),
	/// A camera by `node.name`, or `None` for the default one, streaming the
	/// mode nearest the request.
	Camera(Option<String>, Request),
}

/// Spawn the PipeWire loop for `capture` and wait for its format and first frame.
async fn start(config: &Config, capture: Capture, session: Option<SessionGuard>) -> Result<Stream, Error> {
	let kind = capture.kind;
	let framerate = config
		.framerate
		.unwrap_or(crate::FrameRate::integer(DEFAULT_FRAMERATE))
		.rounded();
	let chan = match kind {
		Kind::Screen => FrameChannel::repeating(Duration::from_micros(1_000_000 / u64::from(framerate.max(1)))),
		Kind::Camera => FrameChannel::new(),
	};
	let (geo_tx, geo_rx) = tokio::sync::oneshot::channel();
	let (quit_tx, quit_rx) = pw::channel::channel::<()>();
	let (return_tx, return_rx) = pw::channel::channel::<Lease>();

	let handle = std::thread::spawn({
		let chan = chan.clone();
		move || {
			let state = Rc::new(RefCell::new(State {
				format: VideoInfoRaw::default(),
				geometry: None,
				color: None,
				geo_tx: Some(geo_tx),
				generation: 0,
				dmabuf_modifier: None,
				terminal: None,
				resize: None,
				framed: false,
				cropped: None,
			}));
			if let Err(e) = run_loop(CaptureLoop {
				capture,
				framerate,
				chan: chan.clone(),
				state: state.clone(),
				quit_rx,
				return_rx,
				return_tx,
			}) {
				// Surface a setup failure through the awaiting `open`; a mid-stream
				// failure just ends the stream (the encode loop reopens it).
				match state.borrow_mut().geo_tx.take() {
					Some(tx) => drop(tx.send(Err(e))),
					None => chan.fail(e),
				}
			}
			chan.close();
		}
	});

	// Own the thread from here on, so cancelling this `await` still stops and
	// joins it instead of detaching a loop that holds the portal session open.
	// `Drop` quits and joins the loop first, then its `session` field closes the
	// portal session, so the compositor's sharing indicator turns off and the
	// token-clearing `Unconnected` path can't fire on our own teardown.
	let guard = LoopGuard {
		quit: quit_tx,
		handle: Some(handle),
		_session: session,
	};

	let geo = match kio::clock::timeout(FORMAT_TIMEOUT, geo_rx).await {
		Ok(Ok(result)) => result?,
		Ok(Err(_)) => {
			return Err(Error::codec(anyhow::anyhow!(
				"{kind:?} capture thread exited before negotiating a format"
			)));
		}
		Err(_) => {
			return Err(Error::codec(anyhow::anyhow!(
				"no video format from {} within {FORMAT_TIMEOUT:?}",
				kind.producer()
			)));
		}
	};

	let first = match kio::clock::timeout(FIRST_FRAME_TIMEOUT, chan.recv()).await {
		Ok(Ok(Some(frame))) => frame,
		Ok(Err(error)) => return Err(error),
		Ok(Ok(None)) | Err(_) => {
			return Err(Error::codec(anyhow::anyhow!(
				"no frames from {} within {FIRST_FRAME_TIMEOUT:?}",
				kind.producer()
			)));
		}
	};

	tracing::info!(
		?kind,
		source = %geo.label,
		width = first.size().width,
		height = first.size().height,
		"opened PipeWire capture"
	);

	// The first picture may be a region cropped out of the negotiated frame.
	let size = first.size();
	Ok(Stream::new(
		chan,
		size.width,
		size.height,
		geo.framerate,
		geo.label,
		Some(first),
		Box::new(guard),
	))
}

/// Ask the ScreenCast portal for a screen or window: create a session, (re)select the
/// source, and start it, returning the PipeWire node to stream, the fd of the
/// portal's PipeWire remote, and a guard that closes the session on drop.
async fn portal_negotiate(cursor: bool, selection: &portal::Selection) -> Result<(u32, OwnedFd, SessionGuard), Error> {
	let proxy = Screencast::new().await.map_err(|e| err("screencast portal", e))?;
	let available = proxy
		.available_source_types()
		.await
		.map_err(|e| err("portal source types", e))?;
	selection
		.kind()
		.validate(available.bits())
		.map_err(|e| Error::Unsupported(e.into()))?;
	let requested = match selection.kind() {
		portal::Kind::Screen => SourceType::Monitor,
		portal::Kind::Window => SourceType::Window,
	};
	let session = proxy
		.create_session(Default::default())
		.await
		.map_err(|e| err("portal session", e))?;
	let session = Arc::new(session);
	let guard = SessionGuard(session.clone());

	let restore = selection.take_restore();
	proxy
		.select_sources(
			&session,
			SelectSourcesOptions::default()
				.set_cursor_mode(if cursor {
					CursorMode::Embedded
				} else {
					CursorMode::Hidden
				})
				.set_sources(ashpd::enumflags2::BitFlags::from(requested))
				.set_multiple(false)
				// A grant that ends with the process would make a token persisted
				// through `Selection::restore_token` useless to the next one.
				.set_persist_mode(PersistMode::ExplicitlyRevoked)
				.set_restore_token(restore.as_ref().map(portal::RestoreToken::as_str)),
		)
		.await
		.map_err(|e| err("portal select sources", e))?
		.response()
		.map_err(|e| Error::PermissionDenied(format!("capture source request: {e}")))?;

	// This is where the compositor's picker dialog appears (unless the restore
	// token silently re-grants), so it blocks on the user.
	let response = proxy
		.start(&session, None, Default::default())
		.await
		.map_err(|e| err("portal start", e))?
		.response()
		.map_err(|e| Error::PermissionDenied(format!("screen capture request: {e}")))?;
	selection
		.accept(
			proxy.version(),
			portal::Grant {
				streams: response.streams().len(),
				source: response
					.streams()
					.first()
					.and_then(|stream| stream.source_type())
					.map(|kind| kind as u32),
				token: response.restore_token(),
			},
		)
		.map_err(|e| Error::SourceUnavailable(e.into()))?;

	let stream = response
		.streams()
		.first()
		.ok_or_else(|| Error::codec(anyhow::anyhow!("portal granted no streams")))?;
	let node_id = stream.pipe_wire_node_id();

	let fd = proxy
		.open_pipe_wire_remote(&session, Default::default())
		.await
		.map_err(|e| err("portal pipewire remote", e))?;
	Ok((node_id, fd, guard))
}

/// Closes the portal session when dropped, so the compositor's "screen is being
/// shared" indicator turns off, a picker still open is dismissed, and sessions
/// don't pile up across an on-demand capture's reopens. Closing does not
/// invalidate the restore token.
struct SessionGuard(Arc<ashpd::desktop::Session<Screencast>>);

impl Drop for SessionGuard {
	fn drop(&mut self) {
		close_apart(async {
			if let Err(e) = self.0.close().await {
				tracing::debug!(error = %e, "failed to close portal session");
			}
		});
	}
}

/// How long a drop waits for the portal to close a session.
const CLOSE_LIMIT: Duration = Duration::from_secs(2);

/// Run `close` to its end, for at most [`CLOSE_LIMIT`], on a thread and runtime
/// of its own, and wait for it. A capture is dropped by a runtime that ends
/// right after, so a task spawned there never ran and the session stayed open.
fn close_apart(close: impl Future<Output = ()> + Send) {
	std::thread::scope(|scope| {
		scope.spawn(
			|| match tokio::runtime::Builder::new_current_thread().enable_time().build() {
				Ok(runtime) => {
					if runtime
						.block_on(async { tokio::time::timeout(CLOSE_LIMIT, close).await })
						.is_err()
					{
						tracing::debug!("the portal did not close the session in time");
					}
				}
				Err(e) => tracing::debug!(error = %e, "failed to close portal session"),
			},
		);
	});
}

/// Stops the PipeWire loop and joins its thread on drop, then (via the
/// `session` field, which drops after `drop` runs) closes the portal session
/// and thereby the frame channel's upstream.
struct LoopGuard {
	quit: pw::channel::Sender<()>,
	handle: Option<JoinHandle<()>>,
	/// Held so the portal session outlives the loop; dropping it closes the
	/// session only after the loop thread has been joined above. Cameras have
	/// no portal session to hold.
	_session: Option<SessionGuard>,
}

impl Drop for LoopGuard {
	fn drop(&mut self) {
		let _ = self.quit.send(());
		if let Some(handle) = self.handle.take() {
			let _ = handle.join();
		}
	}
}

/// How often a pending resize is checked: a source that goes still after its
/// last resize sends nothing else to check it on.
const RESIZE_POLL: Duration = Duration::from_millis(50);

/// What a running stream renegotiated to, against what its encoder opened with.
struct Resize {
	opened: (u32, u32),
	color: Option<Color>,
	latest: (u32, u32),
	settle: Settle<(u32, u32)>,
}

impl Resize {
	fn new(opened: (u32, u32), color: Option<Color>) -> Self {
		Self {
			opened,
			color,
			latest: opened,
			settle: Settle::new(opened),
		}
	}

	/// A format was negotiated. `true` ends the stream now: the color space is
	/// fixed in the encoder's VUI, so it cannot wait.
	fn negotiated(&mut self, size: (u32, u32), color: Option<Color>, now: Instant) -> bool {
		color != self.color || self.resized(size, now)
	}

	/// The pictures are `size` now. `true` once that has held long enough.
	fn resized(&mut self, size: (u32, u32), now: Instant) -> bool {
		self.latest = size;
		self.poll(now)
	}

	/// `true` once a new size has held for [`HOLD`](super::settle::HOLD), which ends the stream so the
	/// encode loop reopens it at that size.
	fn poll(&mut self, now: Instant) -> bool {
		self.settle.observe(&self.latest, now) == Settled::Changed
	}

	/// Whether the stream's frames are no longer the size the encoder opened with.
	fn holding(&self) -> bool {
		self.latest != self.opened
	}
}

/// Shared by the stream callbacks, all on the loop thread.
struct State {
	format: VideoInfoRaw,
	/// The even-clamped size of the first format, set once it arrived.
	geometry: Option<(u32, u32)>,
	/// The NV12 color space used to configure the encoder.
	color: Option<Color>,
	geo_tx: Option<tokio::sync::oneshot::Sender<Result<Geometry, Error>>>,
	/// Buffer-pool generation. Returns from superseded pools are discarded.
	generation: u64,
	/// Explicit DRM modifier from the negotiated DMA-BUF format.
	dmabuf_modifier: Option<u64>,
	/// Why a live stream ended, if it was not an intentional restart or teardown.
	terminal: Option<Error>,
	/// Set once the first format opened the stream.
	resize: Option<Resize>,
	/// Whether a picture arrived, which settles the size the stream opened at.
	framed: bool,
	/// The size of the last picture, when the producer cropped it out of its frame.
	cropped: Option<(u32, u32)>,
}

impl State {
	/// PipeWire freed a buffer of the pool: a lease still out on it must not be
	/// queued back.
	fn buffer_removed(&mut self) {
		self.generation = self.generation.wrapping_add(1);
	}
}

#[derive(Clone, Copy)]
struct FrameLayout {
	stride: u32,
	width: u32,
	height: u32,
	source_height: u32,
}

/// A dequeued PipeWire DMA-BUF kept out of the producer's pool until every
/// frame clone drops. Duplicating the fd alone is not enough: it preserves the
/// allocation, but the compositor may overwrite its pixels as soon as the
/// original buffer is queued again.
struct PipeWireDmaBuf {
	fd: OwnedFd,
	return_tx: pw::channel::Sender<Lease>,
	lease: Lease,
	map_offset: u32,
	allocation_size: Option<usize>,
	data_offset: usize,
	layout: FrameLayout,
	planes: Vec<DmaBufPlane>,
	/// The column of the whole frame the picture starts at, and that frame's
	/// width: both say the picture was not cropped when they match `layout`.
	origin_x: u32,
	frame_width: u32,
	format: DrmFormat,
	modifier: u64,
	color: Option<Color>,
}

impl Drop for PipeWireDmaBuf {
	fn drop(&mut self) {
		// A failed send means the stream and its pool have already been destroyed.
		// The duplicated fd still closes normally; the stale pointer is never used.
		let _ = self.return_tx.send(self.lease);
	}
}

impl DmaBufFrame for PipeWireDmaBuf {
	fn export(&self) -> std::io::Result<OwnedFd> {
		self.fd.as_fd().try_clone_to_owned()
	}

	fn download_i420(&self) -> Result<I420, Error> {
		// A mapping reads every byte straight from video memory, so let the GPU
		// copy the picture out, and keep the mapping for when that fails.
		#[cfg(feature = "vaapi")]
		match self.download_through_gpu() {
			Ok(frame) => return Ok(frame),
			Err(error) => tracing::debug!(%error, "GPU read-back failed; mapping the DMA-BUF"),
		}
		self.download_mapped()
	}
}

impl PipeWireDmaBuf {
	/// Read back through the VA-API video processor, the path a resize takes.
	#[cfg(feature = "vaapi")]
	fn download_through_gpu(&self) -> Result<I420, Error> {
		let fd = self.export().map_err(|e| err("duplicate DMA-BUF", e))?;
		let (width, planes) = self.gpu_import()?;
		let size = Size::new(width, self.layout.height);
		let layout = DmaBufLayout {
			format: self.format,
			modifier: self.modifier,
			size,
			planes,
			color: self.color,
		};
		// This borrows the buffer: `self` outlives the blit, so it needs no owner.
		let buffer = DmaBuf::new(fd, layout, ())?;
		let copy = crate::frame::vaapi::resize(&buffer, size, None)?;
		let frame = Surface::DmaBuf(copy).to_i420()?.into_owned();
		if width == self.layout.width {
			return Ok(frame);
		}
		columns(&frame, self.origin_x, self.layout.width)
	}

	/// The width and planes the video processor imports: whole rows, since a
	/// driver may refuse a plane that starts partway into one, and a refusal
	/// leaves only the slow mapping. The columns are cut afterwards. The rows
	/// stay cropped, which keeps the color space the height implies.
	#[cfg(feature = "vaapi")]
	fn gpu_import(&self) -> Result<(u32, Vec<DmaBufPlane>), Error> {
		if self.layout.width == self.frame_width {
			return Ok((self.layout.width, self.planes.clone()));
		}
		// Only packed RGB is cropped, so there is one plane of 4-byte pixels.
		let row_start = self
			.planes
			.first()
			.and_then(|plane| plane.offset().checked_sub(self.origin_x * 4))
			.ok_or_else(|| Error::codec(anyhow::anyhow!("DMA-BUF crop starts before its plane")))?;
		Ok((self.frame_width, vec![DmaBufPlane::new(row_start, self.layout.stride)]))
	}

	fn download_mapped(&self) -> Result<I420, Error> {
		// DRM_FORMAT_MOD_LINEAR is zero. A tiled allocation cannot be interpreted
		// as strided rows; its fallback needs a GPU/VPP download instead.
		if self.modifier != 0 {
			return Err(Error::codec(anyhow::anyhow!(
				"cannot download DMA-BUF modifier {:#x} as linear rows",
				self.modifier
			)));
		}

		wait_dma_buf_readable(self.fd.as_fd())
			.map_err(|e| Error::codec(anyhow::anyhow!("waiting for DMA-BUF producer: {e}")))?;
		with_dma_buf_read(self.fd.as_fd(), || {
			let allocation_size = self
				.allocation_size
				.ok_or_else(|| Error::codec(anyhow::anyhow!("DMA-BUF descriptor does not report a mappable size")))?;
			let mapping = Mapping::new(&self.fd, self.map_offset, allocation_size)?;
			let data = mapping
				.as_slice()
				.get(self.data_offset..)
				.ok_or_else(|| Error::codec(anyhow::anyhow!("DMA-BUF chunk starts outside its allocation")))?;

			match self.format {
				DrmFormat::NV12 => {
					let frame = nv12_to_i420(data, self.layout)?;
					Ok(match self.color {
						Some(color) => frame.with_color(color),
						None => frame,
					})
				}
				DrmFormat::XRGB8888 | DrmFormat::ARGB8888 => I420::from_bgra(
					data,
					self.layout.stride,
					crate::Size::new(self.layout.width, self.layout.height),
				),
				DrmFormat::XBGR8888 | DrmFormat::ABGR8888 => I420::from_rgba(
					data,
					self.layout.stride,
					crate::Size::new(self.layout.width, self.layout.height),
				),
				other => Err(Error::codec(anyhow::anyhow!(
					"cannot download DMA-BUF format {:#x}",
					other.as_raw()
				))),
			}
		})
	}
}

const DMA_BUF_SYNC_READ: u64 = 1 << 0;
const DMA_BUF_SYNC_END: u64 = 1 << 2;

#[repr(C)]
struct DmaBufSync {
	flags: u64,
}

/// Brackets CPU reads with the cache-coherency protocol required by DMA-BUF.
fn with_dma_buf_read<T>(fd: BorrowedFd<'_>, read: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
	let sync = DmaBufRead::new(fd)?;
	let result = read();
	let end = sync.finish();
	match (result, end) {
		(Ok(value), Ok(())) => Ok(value),
		(Err(err), _) => Err(err),
		(Ok(_), Err(err)) => Err(err),
	}
}

struct DmaBufRead<'a> {
	fd: BorrowedFd<'a>,
	finished: bool,
}

impl<'a> DmaBufRead<'a> {
	fn new(fd: BorrowedFd<'a>) -> Result<Self, Error> {
		dma_buf_sync(fd, DMA_BUF_SYNC_READ)?;
		Ok(Self { fd, finished: false })
	}

	fn finish(mut self) -> Result<(), Error> {
		self.finished = true;
		dma_buf_sync(self.fd, DMA_BUF_SYNC_READ | DMA_BUF_SYNC_END)
	}
}

impl Drop for DmaBufRead<'_> {
	fn drop(&mut self) {
		if !self.finished
			&& let Err(err) = dma_buf_sync(self.fd, DMA_BUF_SYNC_READ | DMA_BUF_SYNC_END)
		{
			tracing::warn!(%err, "ending DMA-BUF CPU access failed");
		}
	}
}

fn dma_buf_sync(fd: BorrowedFd<'_>, flags: u64) -> Result<(), Error> {
	let mut sync = DmaBufSync { flags };
	loop {
		// SAFETY: this is the DMA-BUF sync ioctl with its matching UAPI payload,
		// and `fd` stays open for the duration of the call.
		let result = unsafe {
			libc::ioctl(
				std::os::fd::AsRawFd::as_raw_fd(&fd),
				linux_raw_sys::ioctl::DMA_BUF_IOCTL_SYNC as libc::Ioctl,
				&mut sync,
			)
		};
		if result == 0 {
			return Ok(());
		}
		let err = std::io::Error::last_os_error();
		if err.kind() != std::io::ErrorKind::Interrupted {
			return Err(Error::codec(anyhow::anyhow!("DMA-BUF sync: {err}")));
		}
	}
}

fn dma_buf_allocation_size(fd: BorrowedFd<'_>, map_offset: u32) -> std::io::Result<Option<usize>> {
	let raw = std::os::fd::AsRawFd::as_raw_fd(&fd);
	dma_buf_allocation_size_with_seek(map_offset, |offset, whence| seek_fd(raw, offset, whence))
}

fn dma_buf_allocation_size_with_seek(
	map_offset: u32,
	mut seek: impl FnMut(libc::off_t, libc::c_int) -> std::io::Result<libc::off_t>,
) -> std::io::Result<Option<usize>> {
	// DMA-BUF supports SEEK_END specifically so userspace can discover the
	// allocation size even though fstat commonly reports zero.
	let end = seek(0, libc::SEEK_END)?;
	// DMA-BUF also supports SEEK_SET. Reset the shared file description to the
	// canonical position before handing the descriptor to another subsystem.
	seek(0, libc::SEEK_SET)?;
	let Ok(end) = usize::try_from(end) else {
		return Ok(None);
	};
	Ok(end.checked_sub(map_offset as usize).filter(|size| *size > 0))
}

fn seek_fd(fd: std::os::fd::RawFd, offset: libc::off_t, whence: libc::c_int) -> std::io::Result<libc::off_t> {
	loop {
		// SAFETY: the caller keeps `fd` open for the duration of this syscall.
		let result = unsafe { libc::lseek(fd, offset, whence) };
		if result >= 0 {
			return Ok(result);
		}
		let error = std::io::Error::last_os_error();
		if error.kind() != std::io::ErrorKind::Interrupted {
			return Err(error);
		}
	}
}

/// Read-only mmap of one linear DMA-BUF allocation.
struct Mapping {
	ptr: *mut libc::c_void,
	len: usize,
}

impl Mapping {
	fn new(fd: &OwnedFd, offset: u32, len: usize) -> Result<Self, Error> {
		if len == 0 {
			return Err(Error::codec(anyhow::anyhow!("cannot map an empty DMA-BUF")));
		}
		// SAFETY: `fd` stays open for the mapping's lifetime, `len` is non-zero,
		// and the kernel validates the PipeWire-provided offset and allocation.
		let ptr = unsafe {
			libc::mmap(
				std::ptr::null_mut(),
				len,
				libc::PROT_READ,
				libc::MAP_SHARED,
				std::os::fd::AsRawFd::as_raw_fd(fd),
				offset as libc::off_t,
			)
		};
		if ptr == libc::MAP_FAILED {
			return Err(Error::codec(anyhow::anyhow!(
				"DMA-BUF mmap: {}",
				std::io::Error::last_os_error()
			)));
		}
		Ok(Self { ptr, len })
	}

	fn as_slice(&self) -> &[u8] {
		// SAFETY: `ptr` and `len` came from a successful `mmap`, and `self`
		// keeps that mapping alive for the returned slice's lifetime.
		unsafe { std::slice::from_raw_parts(self.ptr.cast(), self.len) }
	}
}

impl Drop for Mapping {
	fn drop(&mut self) {
		// SAFETY: this exact pointer and length came from the successful `mmap`
		// in `Mapping::new`, and the mapping is released exactly once here.
		unsafe {
			libc::munmap(self.ptr, self.len);
		}
	}
}

/// Deinterleave strided NV12 into the crate's tightly packed I420 layout.
fn nv12_to_i420(data: &[u8], layout: FrameLayout) -> Result<I420, Error> {
	let (stride, width, height, source_height) = (
		layout.stride as usize,
		layout.width as usize,
		layout.height as usize,
		layout.source_height as usize,
	);
	if source_height < height {
		return Err(Error::codec(anyhow::anyhow!(
			"NV12 source is shorter than the cropped output"
		)));
	}
	let y_len = stride
		.checked_mul(source_height)
		.ok_or_else(|| Error::codec(anyhow::anyhow!("NV12 luma size overflow")))?;
	let uv_rows = height / 2;
	let uv_len = uv_rows
		.checked_sub(1)
		.and_then(|rows| rows.checked_mul(stride))
		.and_then(|offset| offset.checked_add(width))
		.ok_or_else(|| Error::codec(anyhow::anyhow!("NV12 chroma size overflow")))?;
	let frame_len = y_len
		.checked_add(uv_len)
		.ok_or_else(|| Error::codec(anyhow::anyhow!("NV12 frame size overflow")))?;
	if stride < width || data.len() < frame_len {
		return Err(Error::codec(anyhow::anyhow!(
			"NV12 frame is shorter than its declared rows"
		)));
	}

	let mut packed = vec![0; width * height * 3 / 2];
	for row in 0..height {
		packed[row * width..(row + 1) * width].copy_from_slice(&data[row * stride..row * stride + width]);
	}
	let uv = &data[y_len..frame_len];
	let packed_uv = width * height;
	for row in 0..uv_rows {
		packed[packed_uv + row * width..packed_uv + (row + 1) * width]
			.copy_from_slice(&uv[row * stride..row * stride + width]);
	}
	I420::from_nv12(&packed, crate::Size::new(width as u32, height as u32))
}

/// Queues a raw PipeWire buffer unless ownership is transferred to a DMA-BUF
/// surface. This mirrors `pipewire::buffer::Buffer` while allowing the surface
/// to return the buffer asynchronously on the PipeWire loop thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Lease {
	buffer: usize,
	generation: u64,
}

impl Lease {
	fn current(self, generation: u64) -> Option<*mut pw::sys::pw_buffer> {
		(self.generation == generation).then_some(self.buffer as *mut pw::sys::pw_buffer)
	}
}

struct Dequeued<'a> {
	stream: &'a pw::stream::Stream,
	raw: *mut pw::sys::pw_buffer,
	queue: bool,
}

impl<'a> Dequeued<'a> {
	unsafe fn new(stream: &'a pw::stream::Stream) -> Option<Self> {
		// SAFETY: the caller is in this stream's process callback. The wrapper
		// below returns the pointer to this same stream unless leased.
		let raw = unsafe { stream.dequeue_raw_buffer() };
		// Built only when there is a buffer: dropping one would queue the null.
		(!raw.is_null()).then(|| Self {
			stream,
			raw,
			queue: true,
		})
	}

	fn datas_mut(&mut self) -> &mut [spa::buffer::Data] {
		// SAFETY: `raw` is a non-null buffer dequeued from `stream` and remains
		// out of PipeWire's pool while this wrapper owns it.
		let buffer = unsafe { (*self.raw).buffer };
		if buffer.is_null() || unsafe { (*buffer).n_datas == 0 || (*buffer).datas.is_null() } {
			return &mut [];
		}
		// SAFETY: PipeWire owns this SPA buffer and guarantees its `datas` array
		// has `n_datas` entries until the buffer is queued back.
		unsafe {
			std::slice::from_raw_parts_mut((*buffer).datas.cast::<spa::buffer::Data>(), (*buffer).n_datas as usize)
		}
	}

	/// Whether the buffer carries a picture: not empty, cursor-only, or corrupted.
	fn has_picture(&mut self) -> bool {
		let datas = self.datas_mut();
		let [data] = datas else {
			tracing::warn!(
				blocks = datas.len(),
				"pipewire ignored the negotiated single-block layout"
			);
			return false;
		};
		// A DMA-BUF's chunk size sizes only an encoded frame, which spans its
		// chunk; a raw frame's size comes from its layout.
		let size = clamp_chunk_size(data.chunk().size(), data.as_raw().maxsize);
		let dmabuf = data.type_() == DataType::DmaBuf;
		chunk_kind(size, data.chunk().flags(), dmabuf) == ChunkKind::Data
	}

	/// The region of the frame that holds the picture, when the producer says.
	fn video_crop(&self) -> Option<spa::sys::spa_region> {
		// SAFETY: `raw` is a dequeued buffer, whose SPA buffer and metadata
		// stay valid until it is queued back.
		unsafe { video_crop((*self.raw).buffer) }
	}

	fn lease(mut self, generation: u64) -> Lease {
		self.queue = false;
		Lease {
			buffer: self.raw as usize,
			generation,
		}
	}
}

impl Drop for Dequeued<'_> {
	fn drop(&mut self) {
		if self.queue {
			// SAFETY: the pointer came from `self.stream` and has not previously
			// been returned or transferred to a leased surface.
			unsafe { self.stream.queue_raw_buffer(self.raw) };
		}
	}
}

/// Drain the queue and keep the newest buffer that carries a picture: after a
/// stall the older ones would be converted for nothing, and an empty one behind
/// it must not cost that picture. The rest drop, which queues them back.
fn newest_picture<T>(next: impl FnMut() -> Option<T>, mut has_picture: impl FnMut(&mut T) -> bool) -> Option<T> {
	std::iter::from_fn(next)
		.filter_map(|mut buffer| has_picture(&mut buffer).then_some(buffer))
		.last()
}

/// The `SPA_META_VideoCrop` region of `buffer`.
///
/// # Safety
///
/// `buffer` is null or a valid SPA buffer.
unsafe fn video_crop(buffer: *const spa::sys::spa_buffer) -> Option<spa::sys::spa_region> {
	if buffer.is_null() {
		return None;
	}
	// SAFETY: the buffer is valid, and the lookup returns null or metadata at
	// least as long as the size asked for.
	unsafe {
		spa::sys::spa_buffer_find_meta_data(
			buffer,
			spa::sys::SPA_META_VideoCrop,
			std::mem::size_of::<spa::sys::spa_meta_region>(),
		)
		.cast::<spa::sys::spa_meta_region>()
		.as_ref()
		.map(|meta| meta.region)
	}
}

/// The part of a `full` frame to encode, as `(x, y, width, height)`. Mutter
/// draws a window into a frame the size of the monitor and says where. A region
/// reaching past the frame is cut to it, and onto the even grid 4:2:0 samples
/// on; one with nothing left is ignored.
fn crop_of(region: Option<spa::sys::spa_region>, full: (u32, u32)) -> (u32, u32, u32, u32) {
	let span = |start: i32, length: u32, full: u32| {
		let first = i64::from(start).max(0);
		// Inward, never taking in a pixel outside the region.
		let first = first + (first & 1);
		let end = (i64::from(start) + i64::from(length)).min(i64::from(full));
		let length = (end - first) & !1;
		(length > 0).then_some((first as u32, length as u32))
	};
	region
		.and_then(|region| {
			let (x, width) = span(region.position.x, region.size.width, full.0)?;
			let (y, height) = span(region.position.y, region.size.height, full.1)?;
			Some((x, y, width, height))
		})
		.unwrap_or((0, 0, full.0, full.1))
}

/// Where the `(x, y, width, height)` picture starts in a packed RGB frame's
/// bytes, and the layout to read it with from there.
fn crop_layout(layout: FrameLayout, (x, y, width, height): (u32, u32, u32, u32)) -> (usize, FrameLayout) {
	let skip = y as usize * layout.stride as usize + x as usize * 4;
	(
		skip,
		FrameLayout {
			width,
			height,
			..layout
		},
	)
}

/// The columns `[x, x + width)` of `frame`, both even.
#[cfg(feature = "vaapi")]
fn columns(frame: &I420, x: u32, width: u32) -> Result<I420, Error> {
	let (stride, x) = (frame.width() as usize, x as usize);
	let cut = I420::from_planes(
		&frame.y()[x..],
		&frame.u()[x / 2..],
		&frame.v()[x / 2..],
		stride,
		stride / 2,
		Size::new(width, frame.height()),
	)?;
	Ok(match frame.color() {
		Some(color) => cut.with_color(color),
		None => cut,
	})
}

struct CaptureLoop {
	capture: Capture,
	framerate: u32,
	chan: Arc<FrameChannel>,
	state: Rc<RefCell<State>>,
	quit_rx: pw::channel::Receiver<()>,
	return_rx: pw::channel::Receiver<Lease>,
	return_tx: pw::channel::Sender<Lease>,
}

#[derive(Debug, PartialEq, Eq)]
enum NegotiatedMemory {
	Fixating,
	SharedMemory,
	DmaBuf(u64),
}

fn negotiated_memory(param: &spa::pod::Pod, format: VideoInfoRaw) -> Option<NegotiatedMemory> {
	let object = param.as_object().ok()?;
	let modifier = object.find_prop(spa::utils::Id(
		spa::param::format::FormatProperties::VideoModifier.as_raw(),
	));
	Some(match modifier {
		Some(modifier) if modifier.flags().contains(spa::pod::PodPropFlags::DONT_FIXATE) => NegotiatedMemory::Fixating,
		Some(_) => NegotiatedMemory::DmaBuf(format.modifier()),
		None => NegotiatedMemory::SharedMemory,
	})
}

fn fixate_modifier(param: &spa::pod::Pod, modifier: u64) -> Option<Vec<u8>> {
	let (_, value) = spa::pod::deserialize::PodDeserializer::deserialize_any_from(param.as_bytes()).ok()?;
	let spa::pod::Value::Object(mut object) = value else {
		return None;
	};
	let property = object
		.properties
		.iter_mut()
		.find(|property| property.key == spa::param::format::FormatProperties::VideoModifier.as_raw())?;
	property.flags.remove(spa::pod::PropertyFlags::from_bits_retain(
		spa::sys::SPA_POD_PROP_FLAG_DONT_FIXATE,
	));
	property.value = spa::pod::Value::Long(modifier as i64);
	spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &spa::pod::Value::Object(object))
		.ok()
		.map(|serialized| serialized.0.into_inner())
}

/// Connect to a portal's PipeWire remote, or to the session's own socket when
/// there is none.
fn connect(context: &pw::context::ContextRc, remote: Option<OwnedFd>) -> Result<pw::core::CoreRc, pw::Error> {
	match remote {
		Some(fd) => context.connect_fd_rc(fd, None),
		None => context.connect_rc(None),
	}
}

/// Connect to the target PipeWire node and run until the stream ends, the
/// consumer drops, or the format changes.
fn run_loop(args: CaptureLoop) -> Result<(), Error> {
	let CaptureLoop {
		capture: Capture {
			kind,
			selection,
			remote,
			target,
			label,
		},
		framerate,
		chan,
		state,
		quit_rx,
		return_rx,
		return_tx,
	} = args;
	pw::init();

	let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(|e| err("pipewire main loop", e))?;
	let context = pw::context::ContextRc::new(&mainloop, None).map_err(|e| err("pipewire context", e))?;
	let core = connect(&context, remote).map_err(|e| err("pipewire connect", e))?;
	let (node_id, offers) = match target {
		Target::Node(id) => (id, format_offers(framerate, dmabuf_importable())),
		Target::Camera(name, want) => {
			let (id, mode) = camera::choose(&mainloop, &core, name.as_deref(), want)?;
			tracing::debug!(node = id, ?mode, "chose PipeWire camera mode");
			(id, mode.offers())
		}
	};

	let (name, role) = match kind {
		Kind::Screen => ("moq-screen", "Screen"),
		Kind::Camera => ("moq-camera", "Camera"),
	};
	// When the producer's node goes (the user stopped sharing from the
	// compositor, the output or camera went away), the stream only pauses, so
	// the node's removal is what ends the capture.
	let registry = core.get_registry_rc().map_err(|e| err("pipewire registry", e))?;
	let stream = pw::stream::StreamRc::new(
		core,
		name,
		pw::properties::properties! {
			*pw::keys::MEDIA_TYPE => "Video",
			*pw::keys::MEDIA_CATEGORY => "Capture",
			*pw::keys::MEDIA_ROLE => role,
		},
	)
	.map_err(|e| err("pipewire stream", e))?;

	// DMA-BUF surfaces return their dequeued PipeWire buffer here on the loop
	// thread. A surface may drop on an encoder or renderer task, where calling
	// `pw_stream_queue_buffer` directly would violate PipeWire's threading model.
	let _returns = return_rx.attach(mainloop.loop_(), {
		let stream = stream.downgrade();
		let state = state.clone();
		move |lease| {
			if let Some(stream) = stream.upgrade()
				&& let Some(raw) = lease.current(state.borrow().generation)
			{
				// SAFETY: leased surfaces send each pointer exactly once, and every
				// current-generation pointer was dequeued from this stream's pool.
				unsafe { stream.queue_raw_buffer(raw) };
			}
		}
	});

	let removed_selection = selection.clone();
	let _listener = stream
		.add_local_listener::<()>()
		.state_changed({
			let mainloop = mainloop.downgrade();
			let state = state.clone();
			move |_, _, _, new| {
				// Error is fatal; Unconnected after setup means the user stopped
				// sharing from the compositor. Either way the stream is over.
				let done = matches!(
					new,
					pw::stream::StreamState::Error(_) | pw::stream::StreamState::Unconnected
				);
				if done {
					// The producer ended the stream while our loop was live (the
					// user hit "stop sharing", or the output or camera went away).
					// Forget the screen restore token so the next reopen
					// asks again instead of silently resuming a grant the user just
					// revoked. Our own teardown quits the loop before anything
					// disconnects, so it never reaches this path.
					if let Some(selection) = &selection {
						selection.replace_restore(None);
					}
					state.borrow_mut().terminal = Some(Error::SourceUnavailable(match &new {
						pw::stream::StreamState::Error(error) => format!("PipeWire stream failed: {error}"),
						_ => format!("the selected {} is no longer available", role.to_lowercase()),
					}));
					tracing::debug!(?kind, state = ?new, "capture stream ended");
					if let Some(mainloop) = mainloop.upgrade() {
						mainloop.quit();
					}
				}
			}
		})
		.param_changed({
			let state = state.clone();
			let chan = chan.clone();
			let mainloop = mainloop.downgrade();
			move |stream, _, id, param| {
				let Some(param) = param else { return };
				if id != spa::param::ParamType::Format.as_raw() {
					return;
				}
				let Ok((media_type, media_subtype)) = spa::param::format_utils::parse_format(param) else {
					return;
				};
				if media_type != spa::param::format::MediaType::Video {
					return;
				}

				let mut state = state.borrow_mut();
				if media_subtype == spa::param::format::MediaSubtype::Mjpg {
					// libspa parses only raw formats. MJPEG is recorded as an
					// `Encoded` raw format carrying the negotiated size and rate.
					let Some(format) = camera::mjpeg_format(param) else {
						tracing::warn!("failed to parse the pipewire MJPEG format");
						return;
					};
					state.format = format;
				} else if media_subtype != spa::param::format::MediaSubtype::Raw {
					return;
				} else if let Err(e) = replace_video_format(&mut state.format, |format| format.parse(param)) {
					tracing::warn!(error = %e, "failed to parse pipewire video format");
					return;
				}
				let Some(memory) = negotiated_memory(param, state.format) else {
					return;
				};
				let dmabuf_modifier = match memory {
					NegotiatedMemory::DmaBuf(modifier) => Some(modifier),
					NegotiatedMemory::SharedMemory => None,
					NegotiatedMemory::Fixating => {
						let Some(fixed) = fixate_modifier(param, state.format.modifier()) else {
							tracing::warn!("failed to fixate the PipeWire DMA-BUF modifier");
							return;
						};
						let Some(param) = spa::pod::Pod::from_bytes(&fixed) else {
							return;
						};
						let mut params = [param];
						if let Err(e) = stream.update_params(&mut params) {
							tracing::warn!(error = %e, "failed to fixate the PipeWire DMA-BUF modifier");
						}
						return;
					}
				};
				// A repeat in the old format would not match the new one.
				chan.forget();
				state.dmabuf_modifier = dmabuf_modifier;
				let buffers = buffer_offer(state.dmabuf_modifier.is_some());
				let crop = (kind == Kind::Screen).then(crop_offer);
				if let Some(param) = spa::pod::Pod::from_bytes(&buffers) {
					let mut params = vec![param];
					params.extend(crop.as_deref().and_then(spa::pod::Pod::from_bytes));
					if let Err(e) = stream.update_params(&mut params) {
						tracing::warn!(error = %e, "DMA-BUF buffer negotiation failed; capture may use shared memory");
					} else {
						state.generation = state.generation.wrapping_add(1);
					}
				}

				let size = state.format.size();
				// I420 chroma is 2x2 subsampled; clamp down (drop the last odd
				// row/column, the stride still covers the full source row).
				let (width, height) = (size.width & !1, size.height & !1);
				if width == 0 || height == 0 {
					tracing::warn!(width = size.width, height = size.height, "unusable capture size");
					return;
				}
				let color = match pipewire_color(kind, state.format, width, height) {
					Ok(color) => color,
					Err(e) => {
						match state.geo_tx.take() {
							Some(tx) => drop(tx.send(Err(e))),
							None => {
								tracing::warn!(error = %e, "unsupported pipewire video color space");
								state.terminal = Some(e);
								if let Some(mainloop) = mainloop.upgrade() {
									mainloop.quit();
								}
							}
						}
						return;
					}
				};

				if let Some(tx) = state.geo_tx.take() {
					state.geometry = Some((width, height));
					state.color = color;
					state.resize = Some(Resize::new((width, height), color));
					// The compositor reports 0/1 for a variable rate; only a real
					// rate is worth forwarding to the encoder.
					let fr = state.format.framerate();
					let framerate = crate::FrameRate::new(fr.num, fr.denom).ok();
					let _ = tx.send(Ok(Geometry {
						width,
						height,
						framerate,
						label: label.clone(),
					}));
				} else if let size = state.cropped.unwrap_or((width, height))
					&& state
						.resize
						.as_mut()
						.is_some_and(|resize| resize.negotiated(size, color, Instant::now()))
				{
					// The encoder's geometry and VUI are fixed when it opens. End the
					// stream so the encode loop reopens it with the new format.
					tracing::info!(width, height, ?color, "capture format changed; restarting the stream");
					if let Some(mainloop) = mainloop.upgrade() {
						mainloop.quit();
					}
				}
			}
		})
		.process({
			let state = state.clone();
			let chan = chan.clone();
			let mainloop = mainloop.downgrade();
			let return_tx = return_tx.clone();
			move |stream, _| {
				let mut state = state.borrow_mut();
				if state.geometry.is_none() {
					return;
				}
				let size = state.format.size();
				let (width, height) = (size.width & !1, size.height & !1);
				let source_height = size.height;
				let color = state.color;
				// SAFETY: this is PipeWire's process callback for `stream`; `Dequeued`
				// returns the buffer on drop unless a DMA-BUF surface leases it.
				let next = || unsafe { Dequeued::new(stream) };
				let Some(mut buffer) = newest_picture(next, Dequeued::has_picture) else {
					return;
				};
				let packed = matches!(
					state.format.format(),
					VideoFormat::BGRx | VideoFormat::BGRA | VideoFormat::RGBx | VideoFormat::RGBA
				);
				// shortcut: only packed RGB is cropped, which is all a compositor
				// that crops (Mutter) sends; add NV12 when one crops it.
				let region = packed.then(|| buffer.video_crop()).flatten();
				let (crop_x, crop_y, crop_width, crop_height) = crop_of(region, (width, height));
				let picture = (crop_width, crop_height);
				state.cropped = (picture != (width, height)).then_some(picture);
				if !state.framed {
					// The stream opens at the size of its first picture.
					state.framed = true;
					state.resize = Some(Resize::new(picture, color));
				} else if state
					.resize
					.as_mut()
					.is_some_and(|resize| resize.resized(picture, Instant::now()))
				{
					tracing::info!(crop_width, crop_height, "capture size changed; restarting the stream");
					if let Some(mainloop) = mainloop.upgrade() {
						mainloop.quit();
					}
				}
				// The encoder cannot take the new size, and the old layout would crop
				// or stretch it: drop the frame, returning the buffer to the pool.
				if state.resize.as_ref().is_some_and(Resize::holding) {
					return;
				}
				let datas = buffer.datas_mut();
				let [data] = datas else {
					return;
				};

				let chunk_offset = data.chunk().offset();
				let (map_offset, maxsize) = {
					let raw = data.as_raw();
					(raw.mapoffset, raw.maxsize)
				};
				let dmabuf = data.type_() == DataType::DmaBuf;
				let size = clamp_chunk_size(data.chunk().size(), maxsize);
				let stride = match u32::try_from(data.chunk().stride()) {
					Ok(stride) if stride > 0 => stride,
					_ => match state.format.format() {
						VideoFormat::NV12 => state.format.size().width,
						VideoFormat::YUY2 => state.format.size().width.saturating_mul(2),
						VideoFormat::BGRx | VideoFormat::BGRA | VideoFormat::RGBx | VideoFormat::RGBA => {
							state.format.size().width.saturating_mul(4)
						}
						_ => 0,
					},
				};
				let layout = FrameLayout {
					stride,
					width,
					height,
					source_height,
				};
				// A JPEG spans its chunk, whatever its layout would suggest. An
				// empty one carries no frame.
				let required = match state.format.format() {
					VideoFormat::Encoded if size == 0 => return,
					VideoFormat::Encoded => size,
					format => {
						let Some(required) = frame_data_size(format, layout) else {
							tracing::warn!("pipewire frame layout overflows its buffer");
							return;
						};
						required
					}
				};
				let (skip, cropped) = crop_layout(layout, (crop_x, crop_y, crop_width, crop_height));
				// Import a DMA-BUF only in a format and modifier this stream
				// negotiated. Anything else goes to the CPU path below.
				if dmabuf && let Some((format, modifier)) = drm_format(state.format.format()).zip(state.dmabuf_modifier)
				{
					if data.fd() < 0 || stride == 0 {
						tracing::warn!("DMA-BUF has no valid fd or row stride");
						return;
					}
					// SAFETY: PipeWire owns this fd while the buffer is dequeued. It is
					// duplicated immediately, before the buffer can be queued again.
					let fd = unsafe { BorrowedFd::borrow_raw(data.fd()) };
					let Ok(fd) = fd.try_clone_to_owned() else {
						return;
					};
					let offset = normalize_dma_buf_offset(chunk_offset, maxsize);
					// The fd's own allocation is the bound: the chunk size and maxsize are advisory.
					let allocation_size = match dma_buf_allocation_size(fd.as_fd(), map_offset) {
						Ok(Some(size)) if dma_buf_frame_fits(offset, required, size) => Some(size),
						Ok(Some(size)) => {
							tracing::warn!(
								required,
								available = size,
								"DMA-BUF allocation is shorter than its frame layout"
							);
							return;
						}
						Ok(None) => None,
						Err(error) => {
							tracing::debug!(%error, "could not query DMA-BUF allocation size; CPU fallback is unavailable");
							None
						}
					};
					let Some(data_offset) = offset.checked_add(skip) else {
						tracing::warn!("DMA-BUF plane offset overflow");
						return;
					};
					let Some(base) = u32::try_from(data_offset)
						.ok()
						.and_then(|offset| map_offset.checked_add(offset))
					else {
						tracing::warn!("DMA-BUF plane offset overflow");
						return;
					};
					let planes = if format == DrmFormat::NV12 {
						let Some(uv) = layout
							.stride
							.checked_mul(layout.source_height)
							.and_then(|size| base.checked_add(size))
						else {
							tracing::warn!("DMA-BUF chroma plane offset overflow");
							return;
						};
						vec![
							DmaBufPlane::new(base, layout.stride),
							DmaBufPlane::new(uv, layout.stride),
						]
					} else {
						vec![DmaBufPlane::new(base, layout.stride)]
					};
					let lease = buffer.lease(state.generation);
					let inner = Arc::new(PipeWireDmaBuf {
						fd,
						return_tx: return_tx.clone(),
						lease,
						map_offset,
						allocation_size,
						data_offset,
						layout: cropped,
						planes: planes.clone(),
						origin_x: crop_x,
						frame_width: width,
						format,
						modifier,
						color,
					});
					// A column crop starts its plane partway into a row, which the video
					// processor may refuse, then remembering it against every frame of
					// this format. Hand those on as pixels, so nothing imports one.
					if crop_x != 0 {
						match inner.download_i420() {
							Ok(i420) => chan.push(Surface::I420(i420)),
							Err(error) => tracing::warn!(%error, "could not read a cropped DMA-BUF"),
						}
						return;
					}
					match DmaBuf::adopt(
						DmaBufLayout {
							format,
							modifier,
							size: Size::new(cropped.width, cropped.height),
							planes,
							color,
						},
						inner,
					) {
						Ok(frame) => chan.push(Surface::DmaBuf(frame)),
						Err(e) => tracing::warn!(error = %e, "invalid PipeWire DMA-BUF"),
					}
					return;
				}
				let allocation_size = maxsize as usize;
				let Some(offset) = normalize_chunk_offset(chunk_offset, maxsize) else {
					tracing::warn!("pipewire buffer has zero maximum size");
					return;
				};
				if !cpu_frame_fits(dmabuf, offset, required, size, allocation_size) {
					tracing::warn!(
						required,
						offset,
						available = size,
						allocation = allocation_size,
						"pipewire chunk does not contain a complete frame"
					);
					return;
				}
				// A DMA-BUF that gets here is one this stream cannot import: a
				// camera another client already runs keeps the buffers it
				// allocated for that client, so a stream that negotiated shared
				// memory can still receive DMA-BUFs. A camera's V4L2 buffer is
				// linear, so it reads like shared memory once PipeWire has mapped
				// it, inside the DMA-BUF sync bracket.
				// SAFETY: PipeWire owns this fd while the buffer is dequeued, and
				// `buffer` stays dequeued until the read below has finished.
				let dma_buf = (dmabuf && data.fd() >= 0).then(|| unsafe { BorrowedFd::borrow_raw(data.fd()) });
				// MAP_BUFFERS maps MemPtr/MemFd, and a DMA-BUF flagged MAPPABLE, for
				// the CPU fallback. `None` here means the producer forced a buffer
				// representation this stream cannot read.
				let Some(bytes) = data.data() else {
					tracing::warn!("pipewire buffer is not CPU-mapped; stopping capture");
					state.terminal = Some(Error::SourceUnavailable(
						"PipeWire buffer is not CPU-mapped".to_string(),
					));
					if let Some(mainloop) = mainloop.upgrade() {
						mainloop.quit();
					}
					return;
				};
				let Some(allocation) = bytes.get(..allocation_size) else {
					return;
				};
				let format = state.format.format();
				// PipeWire hands a V4L2 camera's buffer back to the driver after
				// about 70 ms even while this stream holds it, so a frame read late
				// shows the next one's rows (a JPEG decode takes longer than that
				// in a debug build). Copy the JPEG out and give the buffer back
				// before decoding. Raw frames convert in well under a frame.
				let read = || {
					chunk_bytes(allocation, offset, required)
						.map(|bytes| match format {
							VideoFormat::Encoded => Ok(Picture::Jpeg(bytes.into_owned())),
							_ => convert(format, bytes.get(skip..).unwrap_or_default(), cropped, color)
								.map(Picture::I420),
						})
						.transpose()
				};
				let converted = match dma_buf {
					Some(fd) => {
						// The sync ioctl only keeps caches coherent. Waiting for the
						// producer's write fence is the reader's job, as in
						// `download_i420`. A late fence costs this frame, not the
						// capture.
						if let Err(error) = wait_dma_buf_readable(fd) {
							tracing::warn!(%error, "DMA-BUF producer did not finish the frame; dropping it");
							return;
						}
						with_dma_buf_read(fd, read)
					}
					None => read(),
				};
				drop(buffer);
				let converted = match converted {
					Ok(Some(Picture::Jpeg(jpeg))) => convert(format, &jpeg, layout, color).map(Some),
					Ok(Some(Picture::I420(i420))) => Ok(Some(i420)),
					Ok(None) => Ok(None),
					Err(e) => Err(e),
				};
				match converted {
					Ok(None) => {}
					Ok(Some(i420)) => chan.push(Surface::I420(i420)),
					Err(e) => {
						// Persistent (bad format), not per-frame; stop rather than spam.
						tracing::warn!(?kind, error = %e, "frame conversion failed; stopping capture");
						state.terminal = Some(e);
						if let Some(mainloop) = mainloop.upgrade() {
							mainloop.quit();
						}
					}
				}
			}
		})
		.remove_buffer({
			let state = state.clone();
			let chan = chan.clone();
			move |_, _, _| {
				state.borrow_mut().buffer_removed();
				// The repeated frame may point into the freed buffer.
				chan.forget();
			}
		})
		.register()
		.map_err(|e| err("pipewire listener", e))?;

	let _node_listener = registry
		.add_listener_local()
		.global_remove({
			let mainloop = mainloop.downgrade();
			let state = state.clone();
			move |id| {
				if id != node_id {
					return;
				}
				// As for `Unconnected` above: the producer ended it.
				if let Some(selection) = &removed_selection {
					selection.replace_restore(None);
				}
				state.borrow_mut().terminal = Some(Error::SourceUnavailable(format!(
					"the selected {} is no longer available",
					role.to_lowercase()
				)));
				tracing::debug!(?kind, node = id, "capture node removed");
				if let Some(mainloop) = mainloop.upgrade() {
					mainloop.quit();
				}
			}
		})
		.register();

	// DMA-BUF formats come first so PipeWire prefers them. Each has a matching
	// shared-memory offer without a modifier as the required fallback.
	let mut params = offers
		.iter()
		.map(|offer| {
			spa::pod::Pod::from_bytes(offer)
				.ok_or_else(|| Error::codec(anyhow::anyhow!("failed to build pipewire format offer")))
		})
		.collect::<Result<Vec<_>, _>>()?;
	stream
		.connect(
			spa::utils::Direction::Input,
			Some(node_id),
			pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
			&mut params,
		)
		.map_err(|e| err("pipewire stream connect", e))?;

	// Quit when the Stream drops.
	let _quit = quit_rx.attach(mainloop.loop_(), {
		let mainloop = mainloop.downgrade();
		move |_| {
			if let Some(mainloop) = mainloop.upgrade() {
				mainloop.quit();
			}
		}
	});

	// A resize settles on the clock, not on a callback: see `Resize::poll`.
	let settle = mainloop.loop_().add_timer({
		let state = state.clone();
		let mainloop = mainloop.downgrade();
		move |_| {
			let settled = state
				.borrow_mut()
				.resize
				.as_mut()
				.is_some_and(|resize| resize.poll(Instant::now()));
			if settled && let Some(mainloop) = mainloop.upgrade() {
				tracing::info!("capture size settled; restarting the stream");
				mainloop.quit();
			}
		}
	});
	settle
		.update_timer(Some(RESIZE_POLL), Some(RESIZE_POLL))
		.into_result()
		.map_err(|e| err("pipewire timer", e))?;

	mainloop.run();
	let terminal = state.borrow_mut().terminal.take();
	match terminal {
		Some(error) => Err(error),
		None => Ok(()),
	}
}

fn normalize_chunk_offset(offset: u32, maxsize: u32) -> Option<usize> {
	(maxsize != 0).then(|| (offset % maxsize) as usize)
}

fn normalize_dma_buf_offset(offset: u32, maxsize: u32) -> usize {
	normalize_chunk_offset(offset, maxsize).unwrap_or(offset as usize)
}

fn clamp_chunk_size(size: u32, maxsize: u32) -> usize {
	size.min(maxsize) as usize
}

// A producer cannot always state a DMA-BUF's size: xdg-desktop-portal-hyprland
// leaves maxsize 0 and writes a placeholder chunk size of 9, flagging bad frames
// CORRUPTED instead (see `chunk_kind`). So the frame is bounded by the fd's own
// allocation, which must hold it at its offset.
fn dma_buf_frame_fits(offset: usize, required: usize, allocation: usize) -> bool {
	offset.checked_add(required).is_some_and(|end| end <= allocation)
}

/// Whether a frame read from a CPU mapping of `allocation` bytes lies whole in it.
/// A DMA-BUF's frame never wraps, so the mapping must hold it at its offset. A
/// shared-memory ring buffer's frame may wrap, so its offset is not bounded.
fn cpu_frame_fits(dmabuf: bool, offset: usize, required: usize, size: usize, allocation: usize) -> bool {
	if dmabuf {
		dma_buf_frame_fits(offset, required, allocation)
	} else {
		required <= size && required <= allocation
	}
}

fn chunk_bytes(data: &[u8], offset: usize, size: usize) -> Option<Cow<'_, [u8]>> {
	if offset >= data.len() || size > data.len() {
		return None;
	}
	let end = offset.checked_add(size)?;
	if end <= data.len() {
		return Some(Cow::Borrowed(&data[offset..end]));
	}

	let mut wrapped = Vec::with_capacity(size);
	wrapped.extend_from_slice(&data[offset..]);
	let head = size - wrapped.len();
	wrapped.extend_from_slice(&data[..head]);
	Some(Cow::Owned(wrapped))
}

fn frame_data_size(format: VideoFormat, layout: FrameLayout) -> Option<usize> {
	let stride = layout.stride as usize;
	let width = layout.width as usize;
	let height = layout.height as usize;
	let row_size = match format {
		VideoFormat::NV12 => width,
		VideoFormat::YUY2 => width.checked_mul(2)?,
		VideoFormat::BGRx | VideoFormat::BGRA | VideoFormat::RGBx | VideoFormat::RGBA => width.checked_mul(4)?,
		_ => return None,
	};
	if stride < row_size {
		return None;
	}

	match format {
		VideoFormat::NV12 => (layout.source_height as usize)
			.checked_add(height / 2)?
			.checked_sub(1)?
			.checked_mul(stride)?
			.checked_add(row_size),
		// The packed 4:2:2 converter reads whole rows, including the last row's
		// padding, so the frame has to span every stride it covers.
		VideoFormat::YUY2 => height.checked_mul(stride),
		_ => height.checked_sub(1)?.checked_mul(stride)?.checked_add(row_size),
	}
}

#[derive(Debug, PartialEq, Eq)]
enum ChunkKind {
	Data,
	Empty,
	Invalid,
}

fn chunk_kind(size: usize, flags: spa::buffer::ChunkFlags, dmabuf: bool) -> ChunkKind {
	if flags.contains(spa::buffer::ChunkFlags::CORRUPTED) {
		ChunkKind::Invalid
	} else if flags.bits() & CHUNK_FLAG_EMPTY != 0 {
		ChunkKind::Empty
	} else if size == 0 && !dmabuf {
		ChunkKind::Invalid
	} else {
		ChunkKind::Data
	}
}

/// Parse into a zeroed value before replacing the current format. libspa leaves
/// omitted optional properties untouched, so parsing into the reused value
/// would retain stale color metadata across renegotiation.
fn replace_video_format<T, E>(
	current: &mut VideoInfoRaw,
	parse: impl FnOnce(&mut VideoInfoRaw) -> Result<T, E>,
) -> Result<T, E> {
	let mut next = VideoInfoRaw::default();
	let result = parse(&mut next)?;
	*current = next;
	Ok(result)
}

/// Preserve the color description that names YUV samples. Unknown fields use
/// the same size-based, limited-range fallback as the encoder. Reject matrices
/// the crate cannot represent rather than writing a false 601/709 VUI.
fn pipewire_color(kind: Kind, format: VideoInfoRaw, width: u32, height: u32) -> Result<Option<Color>, Error> {
	if !matches!(format.format(), VideoFormat::NV12 | VideoFormat::YUY2) {
		return Ok(None);
	}
	let size = Size::new(width, height);
	let color = color_from_pipewire(format.color_range(), format.color_matrix(), size)?;
	validate_pipewire_description(
		kind,
		color.unwrap_or_else(|| Color::infer(size)),
		format.color_primaries(),
		format.transfer_function(),
	)?;
	Ok(color)
}

fn color_from_pipewire(range: u32, matrix: u32, size: Size) -> Result<Option<Color>, Error> {
	if range == spa::sys::SPA_VIDEO_COLOR_RANGE_UNKNOWN && matrix == spa::sys::SPA_VIDEO_COLOR_MATRIX_UNKNOWN {
		return Ok(None);
	}

	let range = match range {
		spa::sys::SPA_VIDEO_COLOR_RANGE_UNKNOWN | spa::sys::SPA_VIDEO_COLOR_RANGE_16_235 => Range::Limited,
		spa::sys::SPA_VIDEO_COLOR_RANGE_0_255 => Range::Full,
		_ => {
			return Err(Error::codec(anyhow::anyhow!(
				"unsupported PipeWire YUV color range {range}"
			)));
		}
	};
	let color = match matrix {
		spa::sys::SPA_VIDEO_COLOR_MATRIX_UNKNOWN => Color::infer(size),
		spa::sys::SPA_VIDEO_COLOR_MATRIX_BT709 => Color::BT709,
		spa::sys::SPA_VIDEO_COLOR_MATRIX_BT601 => Color::BT601,
		_ => {
			return Err(Error::codec(anyhow::anyhow!(
				"unsupported PipeWire YUV color matrix {matrix}"
			)));
		}
	};

	Ok(Some(color.with_range(range)))
}

/// `SPA_VIDEO_TRANSFER_BT2020_10` and `SPA_VIDEO_TRANSFER_BT601`, spelled out.
///
/// Both were appended to libspa's `spa_video_transfer_function`, so a header
/// older than they are does not define the names and `spa::sys` does not export
/// them. The values travel on the wire either way, and a build against an older
/// libspa still has to recognise a stream carrying one. libspa's own
/// documentation notes that both are functionally the same transfer function as
/// `BT709`, which is why all three are accepted together.
const SPA_VIDEO_TRANSFER_BT2020_10: spa::sys::spa_video_transfer_function = 13;
const SPA_VIDEO_TRANSFER_BT601: spa::sys::spa_video_transfer_function = 16;

fn validate_pipewire_description(kind: Kind, color: Color, primaries: u32, transfer: u32) -> Result<(), Error> {
	// Only the SDR pairings are labelled: VA-API derives its whole VUI from
	// the matrix, so a PQ, HLG or BT.2020 capture would be refused there.
	let expected_primaries = match color.primaries {
		Primaries::Smpte170m => spa::sys::SPA_VIDEO_COLOR_PRIMARIES_SMPTE170M,
		_ => spa::sys::SPA_VIDEO_COLOR_PRIMARIES_BT709,
	};
	// UVC webcams describe their YUY2 as a BT.601 matrix with BT.709 primaries
	// (an integrated USB webcam does, through spa-v4l2). The matrix and range
	// decide how the samples decode, and VA-API can only signal the classic
	// pairings, so a camera keeps those and accepts either SDR primaries.
	let primaries_match = primaries == spa::sys::SPA_VIDEO_COLOR_PRIMARIES_UNKNOWN
		|| primaries == expected_primaries
		|| (kind == Kind::Camera
			&& matches!(
				primaries,
				spa::sys::SPA_VIDEO_COLOR_PRIMARIES_SMPTE170M | spa::sys::SPA_VIDEO_COLOR_PRIMARIES_BT709
			));
	if !primaries_match {
		return Err(Error::codec(anyhow::anyhow!(
			"PipeWire YUV primaries {primaries} do not match the negotiated matrix"
		)));
	}
	if !matches!(
		transfer,
		spa::sys::SPA_VIDEO_TRANSFER_UNKNOWN
			| spa::sys::SPA_VIDEO_TRANSFER_BT709
			| SPA_VIDEO_TRANSFER_BT601
			| SPA_VIDEO_TRANSFER_BT2020_10
	) {
		return Err(Error::codec(anyhow::anyhow!(
			"unsupported PipeWire YUV transfer function {transfer}"
		)));
	}
	Ok(())
}

/// A frame read out of a PipeWire buffer: converted, or a JPEG still to decode.
enum Picture {
	I420(I420),
	Jpeg(Vec<u8>),
}

/// Convert one strided frame to tightly-packed I420.
fn convert(format: VideoFormat, bytes: &[u8], layout: FrameLayout, color: Option<Color>) -> Result<I420, Error> {
	match format {
		VideoFormat::NV12 | VideoFormat::YUY2 => {
			let frame = match format {
				VideoFormat::NV12 => nv12_to_i420(bytes, layout)?,
				_ => I420::from_yuyv(bytes, layout.stride, crate::Size::new(layout.width, layout.height))?,
			};
			Ok(match color {
				Some(color) => frame.with_color(color),
				None => frame,
			})
		}
		VideoFormat::BGRx | VideoFormat::BGRA => {
			I420::from_bgra(bytes, layout.stride, crate::Size::new(layout.width, layout.height))
		}
		VideoFormat::RGBx | VideoFormat::RGBA => {
			I420::from_rgba(bytes, layout.stride, crate::Size::new(layout.width, layout.height))
		}
		// Only a camera negotiates MJPEG, which the format records as `Encoded`.
		VideoFormat::Encoded => I420::from_mjpeg(bytes, crate::Size::new(layout.width, layout.height)),
		other => Err(Error::codec(anyhow::anyhow!(
			"pipewire negotiated an unsupported video format {other:?}"
		))),
	}
}

/// Map the negotiated SPA layout to its DRM fourcc.
fn drm_format(format: VideoFormat) -> Option<DrmFormat> {
	match format {
		VideoFormat::NV12 => Some(DrmFormat::NV12),
		VideoFormat::BGRx => Some(DrmFormat::XRGB8888),
		VideoFormat::BGRA => Some(DrmFormat::ARGB8888),
		VideoFormat::RGBx => Some(DrmFormat::XBGR8888),
		VideoFormat::RGBA => Some(DrmFormat::ABGR8888),
		_ => None,
	}
}

const SCREEN_FORMATS: [VideoFormat; 5] = [
	VideoFormat::BGRx,
	VideoFormat::BGRA,
	VideoFormat::RGBx,
	VideoFormat::RGBA,
	VideoFormat::NV12,
];

/// Serialize one `EnumFormat` pod for a concrete pixel format.
fn format_offer(framerate: u32, format: VideoFormat, dmabuf: bool) -> Vec<u8> {
	let mut obj = spa::pod::object!(
		spa::utils::SpaTypes::ObjectParamFormat,
		spa::param::ParamType::EnumFormat,
		spa::pod::property!(
			spa::param::format::FormatProperties::MediaType,
			Id,
			spa::param::format::MediaType::Video
		),
		spa::pod::property!(
			spa::param::format::FormatProperties::MediaSubtype,
			Id,
			spa::param::format::MediaSubtype::Raw
		),
		spa::pod::property!(spa::param::format::FormatProperties::VideoFormat, Id, format),
		spa::pod::property!(
			spa::param::format::FormatProperties::VideoSize,
			Choice,
			Range,
			Rectangle,
			spa::utils::Rectangle {
				width: 1920,
				height: 1080
			},
			spa::utils::Rectangle { width: 1, height: 1 },
			spa::utils::Rectangle {
				width: 8192,
				height: 8192
			}
		),
		spa::pod::property!(
			spa::param::format::FormatProperties::VideoFramerate,
			Choice,
			Range,
			Fraction,
			spa::utils::Fraction {
				num: framerate,
				denom: 1
			},
			spa::utils::Fraction { num: 0, denom: 1 },
			spa::utils::Fraction { num: 1000, denom: 1 }
		),
		// A compositor sends a changed frame as often as it repaints, up to this.
		spa::pod::property!(
			spa::param::format::FormatProperties::VideoMaxFramerate,
			Choice,
			Range,
			Fraction,
			spa::utils::Fraction {
				num: framerate,
				denom: 1
			},
			spa::utils::Fraction { num: 1, denom: 1 },
			spa::utils::Fraction {
				num: framerate,
				denom: 1
			}
		),
	);
	if dmabuf {
		obj.properties.push(linear_modifier());
	}
	serialize_format(obj)
}

/// The `VideoModifier` property of a DMA-BUF offer: linear only, left for the
/// producer to fixate.
fn linear_modifier() -> spa::pod::Property {
	spa::pod::Property {
		key: spa::param::format::FormatProperties::VideoModifier.as_raw(),
		flags: spa::pod::PropertyFlags::from_bits_retain(
			spa::sys::SPA_POD_PROP_FLAG_MANDATORY | spa::sys::SPA_POD_PROP_FLAG_DONT_FIXATE,
		),
		value: spa::pod::Value::Choice(spa::pod::ChoiceValue::Long(spa::utils::Choice(
			spa::utils::ChoiceFlags::empty(),
			spa::utils::ChoiceEnum::Enum {
				default: 0,
				alternatives: vec![0],
			},
		))),
	}
}

fn serialize_format(object: spa::pod::Object) -> Vec<u8> {
	spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &spa::pod::Value::Object(object))
		.expect("serializing a static format pod cannot fail")
		.0
		.into_inner()
}

/// Serialize DMA-BUF formats first and shared-memory fallbacks second.
fn format_offers(framerate: u32, dmabuf: bool) -> Vec<Vec<u8>> {
	SCREEN_FORMATS
		.into_iter()
		.filter(|_| dmabuf)
		.map(|format| format_offer(framerate, format, true))
		.chain(
			SCREEN_FORMATS
				.into_iter()
				.map(|format| format_offer(framerate, format, false)),
		)
		.collect()
}

/// Whether something here can read a DMA-BUF without mapping it. With no VA-API
/// device every frame would be read straight out of video memory, which can be
/// too slow to keep up, so shared memory is asked for instead.
// shortcut: asks for the node the codecs share, so a driver that cannot also
// decode gets shared memory; widen the check if one like that shows up.
fn dmabuf_importable() -> bool {
	// Probed once per process, and the encoder reuses the answer.
	#[cfg(feature = "vaapi")]
	return crate::frame::vaapi::device(kodecs_vaapi::Codec::H264, None).is_some();
	#[cfg(not(feature = "vaapi"))]
	false
}

/// Serialize `SPA_PARAM_Meta`, asking the producer to say which region of each
/// frame holds the picture.
fn crop_offer() -> Vec<u8> {
	let obj = spa::pod::Object {
		type_: spa::utils::SpaTypes::ObjectParamMeta.as_raw(),
		id: spa::param::ParamType::Meta.as_raw(),
		properties: vec![
			spa::pod::Property::new(
				spa::sys::SPA_PARAM_META_type,
				spa::pod::Value::Id(spa::utils::Id(spa::sys::SPA_META_VideoCrop)),
			),
			spa::pod::Property::new(
				spa::sys::SPA_PARAM_META_size,
				spa::pod::Value::Int(std::mem::size_of::<spa::sys::spa_meta_region>() as i32),
			),
		],
	};
	spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &spa::pod::Value::Object(obj))
		.expect("serializing a static meta pod cannot fail")
		.0
		.into_inner()
}

/// Serialize `SPA_PARAM_Buffers` for the negotiated memory representation.
fn buffer_offer(dmabuf: bool) -> Vec<u8> {
	let mem_ptr = 1 << DataType::MemPtr.as_raw();
	let mem_fd = 1 << DataType::MemFd.as_raw();
	let dma_buf = 1 << DataType::DmaBuf.as_raw();
	let data_types = if dmabuf { dma_buf } else { mem_fd | mem_ptr };

	let obj = spa::pod::Object {
		type_: spa::utils::SpaTypes::ObjectParamBuffers.as_raw(),
		id: spa::param::ParamType::Buffers.as_raw(),
		properties: vec![
			spa::pod::Property::new(
				spa::sys::SPA_PARAM_BUFFERS_buffers,
				spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(spa::utils::Choice(
					spa::utils::ChoiceFlags::empty(),
					spa::utils::ChoiceEnum::Range {
						default: 8,
						min: 2,
						max: 64,
					},
				))),
			),
			spa::pod::Property::new(spa::sys::SPA_PARAM_BUFFERS_blocks, spa::pod::Value::Int(1)),
			spa::pod::Property::new(
				spa::sys::SPA_PARAM_BUFFERS_dataType,
				spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(spa::utils::Choice(
					spa::utils::ChoiceFlags::empty(),
					spa::utils::ChoiceEnum::Flags {
						default: data_types,
						flags: Vec::new(),
					},
				))),
			),
		],
	};
	spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &spa::pod::Value::Object(obj))
		.expect("serializing a static buffer pod cannot fail")
		.0
		.into_inner()
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::capture::Config;
	use crate::capture::settle::HOLD;

	/// `SPA_VIDEO_TRANSFER_SMPTE2084`, spelled out: PipeWire 1.0.x headers predate it.
	const SPA_VIDEO_TRANSFER_SMPTE2084: spa::sys::spa_video_transfer_function = 14;

	/// The serialized format offer must parse back as a valid pod.
	#[test]
	fn the_newest_picture_wins_and_an_unusable_one_behind_it_does_not() {
		let mut queue = [1, 2, 3, 0].into_iter();
		let mut seen = Vec::new();
		let newest = newest_picture(
			|| queue.next(),
			|buffer| {
				seen.push(*buffer);
				*buffer != 0
			},
		);
		assert_eq!(newest, Some(3));
		assert_eq!(seen, [1, 2, 3, 0], "the whole queue is drained");
		assert_eq!(newest_picture(|| None::<u8>, |_| true), None);
	}

	/// The drain ends on an empty queue, which must not queue anything back.
	#[test]
	#[ignore = "needs a PipeWire daemon; creates a stream and connects it to nothing"]
	fn an_empty_queue_gives_no_buffer() {
		pw::init();
		let mainloop = pw::main_loop::MainLoopRc::new(None).expect("main loop");
		let context = pw::context::ContextRc::new(&mainloop, None).expect("context");
		let core = context.connect_rc(None).expect("a PipeWire daemon");
		let stream =
			pw::stream::StreamRc::new(core, "empty-queue-test", pw::properties::PropertiesBox::new()).expect("stream");
		// SAFETY: a stream with no buffers hands out null from any thread.
		assert!(unsafe { Dequeued::new(&stream) }.is_none());
	}

	#[test]
	fn crop_metadata_is_read_from_a_buffer_and_checked() {
		let region = |x, y, width, height| spa::sys::spa_region {
			position: spa::sys::spa_point { x, y },
			size: spa::sys::spa_rectangle { width, height },
		};
		let mut meta = spa::sys::spa_meta_region {
			region: region(8, 4, 301, 201),
		};
		let mut metas = [spa::sys::spa_meta {
			type_: spa::sys::SPA_META_VideoCrop,
			size: std::mem::size_of_val(&meta) as u32,
			data: (&mut meta as *mut spa::sys::spa_meta_region).cast(),
		}];
		let buffer = spa::sys::spa_buffer {
			n_metas: 1,
			n_datas: 0,
			metas: metas.as_mut_ptr(),
			datas: std::ptr::null_mut(),
		};
		// SAFETY: the buffer and its metadata live on this stack frame.
		let found = unsafe { video_crop(&buffer) };
		assert_eq!(crop_of(found, (1920, 1080)), (8, 4, 300, 200));

		let cut = |x, y, width, height| crop_of(Some(region(x, y, width, height)), (1920, 1080));
		// Past an edge, the part inside the frame is what stays.
		assert_eq!(cut(1900, 0, 100, 100), (1900, 0, 20, 100));
		assert_eq!(cut(0, 1000, 100, 100), (0, 1000, 100, 80));
		assert_eq!(cut(-11, -10, 100, 100), (0, 0, 88, 90));
		assert_eq!(cut(2, 0, u32::MAX, 100), (2, 0, 1918, 100));
		assert_eq!(cut(3, 5, 100, 100), (4, 6, 98, 98));

		let whole = (0, 0, 1920, 1080);
		assert_eq!(crop_of(None, (1920, 1080)), whole);
		for empty in [(0, 0, 0, 0), (-200, 0, 100, 100), (1920, 0, 100, 100), (0, 0, 1, 100)] {
			let (x, y, width, height) = empty;
			assert_eq!(cut(x, y, width, height), whole);
		}
	}

	/// What `process` reads out of a mapped frame: the cropped pixels, not just
	/// the right size.
	#[test]
	fn a_crop_reads_its_own_pixels_out_of_shared_memory() {
		let (width, height, stride) = (16usize, 8usize, 96usize);
		let pixel = |x: usize, y: usize| [(x * 16) as u8, (y * 31) as u8, (255 - x * 9 - y) as u8, 255];
		// The frame ends at its last pixel, as a mapped buffer may.
		let mut frame = vec![99u8; (height - 1) * stride + width * 4];
		for y in 0..height {
			for x in 0..width {
				frame[y * stride + x * 4..][..4].copy_from_slice(&pixel(x, y));
			}
		}
		let layout = FrameLayout {
			stride: stride as u32,
			width: width as u32,
			height: height as u32,
			source_height: height as u32,
		};
		for region in [(4, 2, 8, 4), (8, 4, 8, 4)] {
			let (skip, cropped) = crop_layout(layout, region);
			let found = convert(VideoFormat::BGRx, &frame[skip..], cropped, None).unwrap();

			let (x0, y0, w, h) = (region.0 as usize, region.1 as usize, region.2, region.3);
			let tight: Vec<u8> = (y0..y0 + h as usize)
				.flat_map(|y| (x0..x0 + w as usize).flat_map(move |x| pixel(x, y)))
				.collect();
			let expected = I420::from_bgra(&tight, w * 4, Size::new(w, h)).unwrap();
			assert_eq!(found.data(), expected.data(), "{region:?}");
		}
	}

	/// The video processor gets whole rows of a cropped frame, never a plane
	/// starting partway into one.
	#[cfg(feature = "vaapi")]
	#[test]
	fn a_cropped_dmabuf_is_imported_by_whole_rows() {
		let buffer = |x: u32, width: u32| {
			let size = Size::new(width, 4);
			let fd = OwnedFd::from(std::fs::File::open("/dev/null").expect("open /dev/null"));
			let offset = 4096 + 2 * 256 + x * 4;
			let mut buffer = read_back_buffer(fd, size, DrmFormat::XRGB8888, 0, vec![DmaBufPlane::new(offset, 256)]);
			(buffer.origin_x, buffer.frame_width) = (x, 64);
			buffer.gpu_import().expect("planes")
		};
		for (x, width) in [(6, 32), (0, 32), (32, 32)] {
			assert_eq!(buffer(x, width), (64, vec![DmaBufPlane::new(4096 + 2 * 256, 256)]));
		}
		assert_eq!(buffer(0, 64), (64, vec![DmaBufPlane::new(4096 + 2 * 256, 256)]));
	}

	#[test]
	fn crop_offer_is_valid_pod() {
		let bytes = crop_offer();
		let (remaining, value) = spa::pod::deserialize::PodDeserializer::deserialize_any_from(&bytes)
			.expect("crop offer did not round-trip");
		assert!(remaining.is_empty());
		let spa::pod::Value::Object(object) = value else {
			panic!("crop offer is not an object");
		};
		assert_eq!(object.id, spa::param::ParamType::Meta.as_raw());
		assert_eq!(object.properties.len(), 2);
	}

	/// A linear XRGB8888 buffer in video memory, filled with a gradient, as a
	/// compositor hands one over. Returns its descriptor and row pitch.
	#[cfg(feature = "vaapi")]
	fn linear_video_memory(width: u32, height: u32) -> (OwnedFd, u32) {
		use std::ffi::{c_char, c_int, c_void};
		const RENDERING_LINEAR: u32 = (1 << 2) | (1 << 4);
		const TRANSFER_WRITE: u32 = 1 << 1;

		let node = std::fs::File::options()
			.read(true)
			.write(true)
			.open("/dev/dri/renderD128")
			.expect("a render node");
		// SAFETY: the signatures match gbm.h. The device, the buffer, and the
		// library stay alive for the process, which a test can afford.
		unsafe {
			let library = libc::dlopen(c"libgbm.so.1".as_ptr(), libc::RTLD_NOW);
			assert!(!library.is_null(), "libgbm");
			let symbol = |name: *const c_char| {
				let address = libc::dlsym(library, name);
				assert!(!address.is_null());
				address
			};
			let create_device: unsafe extern "C" fn(c_int) -> *mut c_void =
				std::mem::transmute(symbol(c"gbm_create_device".as_ptr()));
			let create: unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32) -> *mut c_void =
				std::mem::transmute(symbol(c"gbm_bo_create".as_ptr()));
			type Map =
				unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32, u32, *mut u32, *mut *mut c_void) -> *mut c_void;
			let map: Map = std::mem::transmute(symbol(c"gbm_bo_map".as_ptr()));
			let unmap: unsafe extern "C" fn(*mut c_void, *mut c_void) =
				std::mem::transmute(symbol(c"gbm_bo_unmap".as_ptr()));
			let stride: unsafe extern "C" fn(*mut c_void) -> u32 =
				std::mem::transmute(symbol(c"gbm_bo_get_stride".as_ptr()));
			let export: unsafe extern "C" fn(*mut c_void) -> c_int =
				std::mem::transmute(symbol(c"gbm_bo_get_fd".as_ptr()));

			let device = create_device(std::os::fd::IntoRawFd::into_raw_fd(node));
			assert!(!device.is_null(), "gbm device");
			let format = DrmFormat::XRGB8888.as_raw();
			let bo = create(device, width, height, format, RENDERING_LINEAR);
			assert!(!bo.is_null(), "gbm buffer");
			let (mut pitch, mut mapping) = (0u32, std::ptr::null_mut());
			let pixels = map(bo, 0, 0, width, height, TRANSFER_WRITE, &mut pitch, &mut mapping).cast::<u8>();
			assert!(!pixels.is_null(), "gbm map");
			for y in 0..height {
				for x in 0..width {
					let pixel = [(x / 8) as u8, (y / 8) as u8, 128, 255];
					pixels
						.add((y * pitch + x * 4) as usize)
						.copy_from_nonoverlapping(pixel.as_ptr(), 4);
				}
			}
			unmap(bo, mapping);
			let fd = export(bo);
			assert!(fd >= 0, "gbm export");
			(std::os::fd::FromRawFd::from_raw_fd(fd), stride(bo))
		}
	}

	#[cfg(feature = "vaapi")]
	fn read_back_buffer(
		fd: OwnedFd,
		size: Size,
		format: DrmFormat,
		modifier: u64,
		planes: Vec<DmaBufPlane>,
	) -> PipeWireDmaBuf {
		let allocation_size = dma_buf_allocation_size(fd.as_fd(), 0).expect("allocation size");
		PipeWireDmaBuf {
			fd,
			return_tx: pw::channel::channel::<Lease>().0,
			lease: Lease {
				buffer: 0,
				generation: 0,
			},
			map_offset: 0,
			allocation_size,
			data_offset: 0,
			layout: FrameLayout {
				stride: planes[0].stride(),
				width: size.width,
				height: size.height,
				source_height: size.height,
			},
			planes,
			origin_x: 0,
			frame_width: size.width,
			format,
			modifier,
			color: None,
		}
	}

	/// The driver copies the picture out, the same one a mapping reads. Prints what each way costs: run with `--release --nocapture`.
	#[cfg(feature = "vaapi")]
	#[test]
	#[ignore = "needs a VA-API device at /dev/dri/renderD128 and libgbm"]
	fn a_dmabuf_is_read_back_through_the_gpu() {
		let start = Instant::now();
		assert!(dmabuf_importable());
		println!("VA-API probe: {:?}", start.elapsed());

		let size = Size::new(1920, 1080);
		let (fd, stride) = linear_video_memory(size.width, size.height);
		let planes = vec![DmaBufPlane::new(0, stride)];
		let buffer = read_back_buffer(fd, size, DrmFormat::XRGB8888, 0, planes);
		let near = |a: &I420, b: &I420| {
			let total: u64 = a
				.data()
				.iter()
				.zip(b.data())
				.map(|(a, b)| u64::from(a.abs_diff(*b)))
				.sum();
			total / (a.data().len() as u64) < 3
		};

		let mapped = buffer.download_mapped().expect("mapped read");
		let copied = buffer.download_through_gpu().expect("GPU read-back");
		assert!(near(&copied, &mapped), "the two ways read different pictures");
		let median = |read: &dyn Fn() -> Result<I420, Error>| {
			let mut times: Vec<_> = (0..31)
				.map(|_| {
					let start = Instant::now();
					read().expect("read");
					start.elapsed()
				})
				.collect();
			times.sort_unstable();
			times[times.len() / 2]
		};
		println!(
			"1080p linear BGRx: mmap {:?}, GPU copy {:?}",
			median(&|| buffer.download_mapped()),
			median(&|| buffer.download_through_gpu())
		);

		let downloaded = buffer.download_i420().expect("read-back");
		assert!(downloaded.data() == copied.data(), "the GPU copy was not taken");

		// Whether this driver imports a plane that starts partway into a row.
		// Capture does not depend on it; this only says.
		for offset in [4, 8, 256, stride] {
			let narrow = Size::new(size.width - 8, size.height - 8);
			let layout = DmaBufLayout {
				format: DrmFormat::XRGB8888,
				modifier: 0,
				size: narrow,
				planes: vec![DmaBufPlane::new(offset, stride)],
				color: None,
			};
			let shifted = DmaBuf::new(buffer.export().unwrap(), layout, ()).unwrap();
			// A thread each: the processor remembers a refusal on its thread.
			let result = std::thread::spawn(move || crate::frame::vaapi::resize(&shifted, narrow, None).map(drop));
			println!("OFFSET {offset}: {:?}", result.join().unwrap());
		}

		// A window cropped out of the monitor, on both sides of the BT.601 line.
		for (x, y, width, height) in [(6u32, 34u32, 800u32, 480u32), (0, 0, 1280, 720), (1110, 2, 810, 1078)] {
			let (skip, layout) = crop_layout(buffer.layout, (x, y, width, height));
			let mut cropped = read_back_buffer(
				buffer.export().unwrap(),
				Size::new(width, height),
				DrmFormat::XRGB8888,
				0,
				vec![DmaBufPlane::new(skip as u32, stride)],
			);
			(cropped.layout, cropped.data_offset) = (layout, skip);
			(cropped.origin_x, cropped.frame_width) = (x, size.width);
			let mapped = cropped.download_mapped().expect("mapped read");
			let copied = cropped.download_through_gpu().expect("GPU read-back");
			assert_eq!(copied.color(), mapped.color(), "{width}x{height} at {x},{y}");
			assert!(near(&copied, &mapped), "{width}x{height} at {x},{y}");
		}
	}

	#[test]
	fn format_offer_is_valid_pod() {
		// Without an importer, only the shared-memory half is offered.
		assert_eq!(
			format_offers(30, false),
			format_offers(30, true)[SCREEN_FORMATS.len()..]
		);
		let offers = format_offers(30, true);
		assert_eq!(offers.len(), SCREEN_FORMATS.len() * 2);
		for (index, bytes) in offers.iter().enumerate() {
			let (remaining, value) = spa::pod::deserialize::PodDeserializer::deserialize_any_from(bytes)
				.expect("format offer did not round-trip");
			assert!(remaining.is_empty());
			let spa::pod::Value::Object(object) = value else {
				panic!("format offer is not an object");
			};
			let property = |key| object.properties.iter().find(|property| property.key == key);
			let format = SCREEN_FORMATS[index % SCREEN_FORMATS.len()];
			assert_eq!(
				property(spa::param::format::FormatProperties::VideoFormat.as_raw()).map(|p| &p.value),
				Some(&spa::pod::Value::Id(spa::utils::Id(format.as_raw())))
			);
			// The compositor paces changed frames to the configured rate.
			assert!(matches!(
				property(spa::param::format::FormatProperties::VideoMaxFramerate.as_raw()).map(|p| &p.value),
				Some(spa::pod::Value::Choice(spa::pod::ChoiceValue::Fraction(spa::utils::Choice(
					_,
					spa::utils::ChoiceEnum::Range { max, .. },
				)))) if max.num == 30 && max.denom == 1
			));
			let modifier = property(spa::param::format::FormatProperties::VideoModifier.as_raw());
			if index < SCREEN_FORMATS.len() {
				let modifier = modifier.expect("DMA-BUF offer has no modifier");
				assert_eq!(
					modifier.flags.bits(),
					spa::sys::SPA_POD_PROP_FLAG_MANDATORY | spa::sys::SPA_POD_PROP_FLAG_DONT_FIXATE
				);
				assert_eq!(
					modifier.value,
					spa::pod::Value::Choice(spa::pod::ChoiceValue::Long(spa::utils::Choice(
						spa::utils::ChoiceFlags::empty(),
						spa::utils::ChoiceEnum::Enum {
							default: 0,
							alternatives: vec![0],
						},
					)))
				);
			} else {
				assert!(modifier.is_none(), "shared-memory offer contains a modifier");
			}
		}
	}

	#[test]
	fn negotiated_modifier_must_be_present_and_fixed() {
		let shared = format_offer(30, VideoFormat::BGRx, false);
		let shared = spa::pod::Pod::from_bytes(&shared).unwrap();
		let mut format = VideoInfoRaw::default();
		format.parse(shared).unwrap();
		assert_eq!(negotiated_memory(shared, format), Some(NegotiatedMemory::SharedMemory));

		let offered = format_offer(30, VideoFormat::BGRx, true);
		let offered = spa::pod::Pod::from_bytes(&offered).unwrap();
		format.parse(offered).unwrap();
		assert_eq!(negotiated_memory(offered, format), Some(NegotiatedMemory::Fixating));

		let fixed = fixate_modifier(offered, format.modifier()).unwrap();
		let fixed = spa::pod::Pod::from_bytes(&fixed).unwrap();
		replace_video_format(&mut format, |format| format.parse(fixed)).unwrap();
		assert_eq!(negotiated_memory(fixed, format), Some(NegotiatedMemory::DmaBuf(0)));
	}

	#[test]
	fn yuy2_converts_with_the_negotiated_color() {
		let layout = FrameLayout {
			stride: 10,
			width: 4,
			height: 2,
			source_height: 2,
		};
		assert_eq!(frame_data_size(VideoFormat::YUY2, layout), Some(20));
		// Y0 U Y1 V per pixel pair, then two bytes of row padding.
		let data = [
			1, 100, 2, 200, 3, 101, 4, 201, 99, 99, // row 0
			5, 100, 6, 200, 7, 101, 8, 201, 99, 99, // row 1
		];
		let frame = convert(VideoFormat::YUY2, &data, layout, Some(Color::BT601)).unwrap();
		assert_eq!(frame.y(), &[1, 2, 3, 4, 5, 6, 7, 8]);
		assert_eq!(frame.color(), Some(Color::BT601));
	}

	/// An integrated USB webcam's description through spa-v4l2: a camera
	/// accepts it, and a screen still rejects the same mismatch.
	#[test]
	fn camera_accepts_bt601_matrix_with_bt709_primaries() {
		let mut format = VideoInfoRaw::default();
		format.set_format(VideoFormat::YUY2);
		format.set_color_range(spa::sys::SPA_VIDEO_COLOR_RANGE_16_235);
		format.set_color_matrix(spa::sys::SPA_VIDEO_COLOR_MATRIX_BT601);
		format.set_color_primaries(spa::sys::SPA_VIDEO_COLOR_PRIMARIES_BT709);
		format.set_transfer_function(spa::sys::SPA_VIDEO_TRANSFER_BT709);
		assert_eq!(
			pipewire_color(Kind::Camera, format, 640, 480).unwrap(),
			Some(Color::BT601)
		);
		assert!(pipewire_color(Kind::Screen, format, 640, 480).is_err());

		format.set_color_primaries(spa::sys::SPA_VIDEO_COLOR_PRIMARIES_BT2020);
		assert!(pipewire_color(Kind::Camera, format, 640, 480).is_err());
	}

	#[test]
	fn buffer_offer_is_valid_pod() {
		let dma_buf = 1 << DataType::DmaBuf.as_raw();
		let mem_fd = 1 << DataType::MemFd.as_raw();
		let mem_ptr = 1 << DataType::MemPtr.as_raw();
		for (dmabuf, data_types) in [(true, dma_buf), (false, mem_fd | mem_ptr)] {
			let bytes = buffer_offer(dmabuf);
			let (remaining, value) = spa::pod::deserialize::PodDeserializer::deserialize_any_from(&bytes)
				.expect("buffer offer did not round-trip");
			assert!(remaining.is_empty());
			let spa::pod::Value::Object(object) = value else {
				panic!("buffer offer is not an object");
			};
			let property = |key| {
				&object
					.properties
					.iter()
					.find(|property| property.key == key)
					.unwrap_or_else(|| panic!("missing buffer property {key}"))
					.value
			};
			assert_eq!(
				property(spa::sys::SPA_PARAM_BUFFERS_buffers),
				&spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(spa::utils::Choice(
					spa::utils::ChoiceFlags::empty(),
					spa::utils::ChoiceEnum::Range {
						default: 8,
						min: 2,
						max: 64,
					},
				)))
			);
			assert_eq!(property(spa::sys::SPA_PARAM_BUFFERS_blocks), &spa::pod::Value::Int(1));
			assert_eq!(
				property(spa::sys::SPA_PARAM_BUFFERS_dataType),
				&spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(spa::utils::Choice(
					spa::utils::ChoiceFlags::empty(),
					spa::utils::ChoiceEnum::Flags {
						default: data_types,
						flags: Vec::new(),
					},
				)))
			);
		}
	}

	#[test]
	fn chunk_offset_wraps_to_the_allocation() {
		assert_eq!(normalize_chunk_offset(18, 16), Some(2));
		assert_eq!(normalize_chunk_offset(0, 0), None);
		assert_eq!(normalize_dma_buf_offset(18, 16), 2);
		assert_eq!(normalize_dma_buf_offset(18, 0), 18);
	}

	#[test]
	fn chunk_size_is_clamped_to_the_allocation() {
		assert_eq!(clamp_chunk_size(18, 16), 16);
		assert_eq!(clamp_chunk_size(8, 16), 8);
		assert_eq!(clamp_chunk_size(8, 0), 0);
	}

	// xdg-desktop-portal-hyprland's shape for a 4K BGRx frame: maxsize 0 and a
	// placeholder chunk size of 9, with the frame's allocation held by the fd.
	#[test]
	fn dma_buf_placeholder_chunk_size_is_accepted() {
		let layout = FrameLayout {
			stride: 3840 * 4,
			width: 3840,
			height: 2160,
			source_height: 2160,
		};
		let required = frame_data_size(VideoFormat::BGRx, layout).unwrap();
		assert_eq!(required, 33_177_600);
		// The clamped chunk size is 0 here, which a DMA-BUF chunk still accepts.
		assert_eq!(
			chunk_kind(clamp_chunk_size(9, 0), spa::buffer::ChunkFlags::empty(), true),
			ChunkKind::Data
		);
		assert!(dma_buf_frame_fits(0, required, required));
		// A bad frame is flagged, which still rejects it.
		assert_eq!(
			chunk_kind(9, spa::buffer::ChunkFlags::CORRUPTED, true),
			ChunkKind::Invalid
		);
	}

	#[test]
	fn dma_buf_frame_must_fit_its_allocation_at_its_offset() {
		assert!(dma_buf_frame_fits(0, 33_177_600, 33_177_600));
		assert!(!dma_buf_frame_fits(0, 33_177_600, 33_177_599));
		// The offset counts against the allocation, not only the frame.
		assert!(!dma_buf_frame_fits(4096, 33_177_600, 33_177_600));
		assert!(dma_buf_frame_fits(4096, 33_177_600 - 4096, 33_177_600));
		assert!(!dma_buf_frame_fits(usize::MAX, 1, usize::MAX));
	}

	/// A CPU-mapped DMA-BUF frame at a nonzero offset must not wrap to the mapping's
	/// start. A shared-memory ring buffer's frame still may.
	#[test]
	fn cpu_dma_buf_frame_does_not_wrap() {
		let maxsize = 33_177_600u32;
		let frame = maxsize as usize;
		let offset = normalize_chunk_offset(4096, maxsize).unwrap();
		assert_eq!(offset, 4096);
		// The placeholder chunk size 9 does not bound a DMA-BUF; the mapping does.
		assert!(!cpu_frame_fits(true, offset, frame, 9, frame));
		assert!(cpu_frame_fits(true, 0, frame, 9, frame));
		assert!(cpu_frame_fits(false, offset, frame, frame, frame));
		assert!(!cpu_frame_fits(false, offset, frame, frame - 1, frame));
		assert!(!cpu_frame_fits(false, 0, frame + 1, frame + 1, frame));

		// Every DMA-BUF frame the rule accepts is read whole, never wrapped.
		let mapping = [0u8; 16];
		for offset in 0..mapping.len() {
			for required in 0..=mapping.len() {
				if cpu_frame_fits(true, offset, required, 9, mapping.len()) {
					assert!(
						matches!(chunk_bytes(&mapping, offset, required), Some(Cow::Borrowed(_))),
						"offset {offset}, required {required} wrapped"
					);
				}
			}
		}
	}

	#[test]
	fn frame_data_size_covers_every_sampled_row() {
		let packed = FrameLayout {
			stride: 20,
			width: 4,
			height: 2,
			source_height: 2,
		};
		assert_eq!(frame_data_size(VideoFormat::BGRx, packed), Some(36));

		let nv12 = FrameLayout {
			stride: 6,
			width: 4,
			height: 2,
			source_height: 3,
		};
		assert_eq!(frame_data_size(VideoFormat::NV12, nv12), Some(22));
		assert_eq!(
			frame_data_size(VideoFormat::BGRx, FrameLayout { stride: 15, ..packed }),
			None
		);
	}

	#[test]
	fn wrapped_chunk_is_reassembled() {
		let data = [0, 1, 2, 3, 4, 5];
		assert_eq!(chunk_bytes(&data, 1, 3).as_deref(), Some([1, 2, 3].as_slice()));
		assert_eq!(chunk_bytes(&data, 4, 4).as_deref(), Some([4, 5, 0, 1].as_slice()));
	}

	#[test]
	fn chunk_flags_distinguish_empty_and_invalid_frames() {
		let empty = spa::buffer::ChunkFlags::from_bits_retain(CHUNK_FLAG_EMPTY);
		assert_eq!(
			chunk_kind(0, spa::buffer::ChunkFlags::empty(), false),
			ChunkKind::Invalid
		);
		assert_eq!(chunk_kind(0, spa::buffer::ChunkFlags::empty(), true), ChunkKind::Data);
		assert_eq!(
			chunk_kind(1, spa::buffer::ChunkFlags::CORRUPTED, false),
			ChunkKind::Invalid
		);
		assert_eq!(chunk_kind(1, empty, false), ChunkKind::Empty);
		assert_eq!(chunk_kind(0, empty, true), ChunkKind::Empty);
		assert_eq!(chunk_kind(1, spa::buffer::ChunkFlags::empty(), false), ChunkKind::Data);
	}

	#[test]
	fn dmabuf_size_comes_from_seek_end_not_stat() {
		let mut calls = Vec::new();
		let size = dma_buf_allocation_size_with_seek(1024, |offset, whence| {
			calls.push((offset, whence));
			match whence {
				libc::SEEK_END => Ok(4096),
				libc::SEEK_SET => Ok(0),
				_ => panic!("unexpected seek mode {whence}"),
			}
		})
		.unwrap();

		// This models a DMA-BUF anon inode: no stat size is available, and the
		// allocation length comes exclusively from its SEEK_END operation.
		assert_eq!(size, Some(3072));
		assert_eq!(calls, [(0, libc::SEEK_END), (0, libc::SEEK_SET)]);
		assert_eq!(
			dma_buf_allocation_size_with_seek(4096, |_, whence| match whence {
				libc::SEEK_END => Ok(4096),
				libc::SEEK_SET => Ok(0),
				_ => unreachable!(),
			})
			.unwrap(),
			None
		);
	}

	#[test]
	fn negotiated_nv12_color_overrides_size_inference() {
		let size = Size::new(1920, 1080);
		assert_eq!(
			color_from_pipewire(
				spa::sys::SPA_VIDEO_COLOR_RANGE_0_255,
				spa::sys::SPA_VIDEO_COLOR_MATRIX_BT601,
				size,
			)
			.unwrap(),
			Some(Color::BT601.with_range(Range::Full))
		);
		assert_eq!(
			color_from_pipewire(
				spa::sys::SPA_VIDEO_COLOR_RANGE_UNKNOWN,
				spa::sys::SPA_VIDEO_COLOR_MATRIX_UNKNOWN,
				size,
			)
			.unwrap(),
			None
		);
		assert!(
			color_from_pipewire(
				spa::sys::SPA_VIDEO_COLOR_RANGE_16_235,
				spa::sys::SPA_VIDEO_COLOR_MATRIX_BT2020,
				size,
			)
			.is_err()
		);
		let mut format = VideoInfoRaw::default();
		format.set_format(VideoFormat::NV12);
		format.set_color_range(spa::sys::SPA_VIDEO_COLOR_RANGE_16_235);
		format.set_color_matrix(spa::sys::SPA_VIDEO_COLOR_MATRIX_BT709);
		format.set_color_primaries(spa::sys::SPA_VIDEO_COLOR_PRIMARIES_BT2020);
		format.set_transfer_function(spa::sys::SPA_VIDEO_TRANSFER_BT709);
		assert!(pipewire_color(Kind::Screen, format, 1920, 1080).is_err());
		format.set_color_range(spa::sys::SPA_VIDEO_COLOR_RANGE_UNKNOWN);
		format.set_color_matrix(spa::sys::SPA_VIDEO_COLOR_MATRIX_UNKNOWN);
		format.set_transfer_function(SPA_VIDEO_TRANSFER_SMPTE2084);
		assert!(pipewire_color(Kind::Screen, format, 1920, 1080).is_err());

		let layout = FrameLayout {
			stride: 4,
			width: 4,
			height: 2,
			source_height: 2,
		};
		let frame = convert(
			VideoFormat::NV12,
			&[16, 16, 16, 16, 16, 16, 16, 16, 128, 128, 128, 128],
			layout,
			Some(Color::BT601.with_range(Range::Full)),
		)
		.unwrap();
		assert_eq!(frame.color(), Some(Color::BT601.with_range(Range::Full)));
	}

	#[test]
	fn color_renegotiation_restarts_the_capture() {
		let now = Instant::now();
		let mut resize = Resize::new((1920, 1080), Some(Color::BT709));
		assert!(!resize.negotiated((1920, 1080), Some(Color::BT709), now));
		assert!(!resize.holding());
		assert!(resize.negotiated((1920, 1080), Some(Color::BT709.with_range(Range::Full)), now));
	}

	#[test]
	fn a_drag_restarts_the_capture_once_after_it_stops() {
		let start = Instant::now();
		let mut resize = Resize::new((1920, 1080), None);
		assert!(!resize.negotiated((1800, 1000), None, start));
		assert!(
			resize.holding(),
			"frames of the new size must not reach the old encoder"
		);
		assert!(!resize.negotiated((1700, 900), None, start.saturating_add(HOLD / 2)));
		assert!(!resize.poll(start.saturating_add(HOLD)), "a new size restarts the wait");
		assert!(resize.poll(start.saturating_add(HOLD + HOLD / 2)));
	}

	/// The guard drops on the capture's runtime, which then ends: the close has to
	/// be done by the time the drop returns.
	#[test]
	fn a_close_is_done_before_the_drop_returns() {
		let closed = std::sync::atomic::AtomicBool::new(false);
		let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
		runtime.block_on(async {
			close_apart(async {
				tokio::time::sleep(Duration::from_millis(20)).await;
				closed.store(true, std::sync::atomic::Ordering::Relaxed);
			});
		});
		assert!(closed.load(std::sync::atomic::Ordering::Relaxed));
	}

	#[test]
	fn a_portal_that_never_answers_does_not_hold_the_drop() {
		let start = std::time::Instant::now();
		close_apart(std::future::pending());
		assert!(start.elapsed() >= CLOSE_LIMIT && start.elapsed() < CLOSE_LIMIT * 2);
	}

	#[test]
	fn a_drag_back_to_the_open_size_keeps_the_stream() {
		let start = Instant::now();
		let mut resize = Resize::new((1920, 1080), None);
		assert!(!resize.negotiated((1280, 720), None, start));
		assert!(!resize.negotiated((1920, 1080), None, start.saturating_add(HOLD / 2)));
		assert!(!resize.holding());
		assert!(!resize.poll(start.saturating_add(HOLD * 4)));
	}

	#[test]
	fn omitted_color_fields_reset_on_renegotiation() {
		let mut format = VideoInfoRaw::default();
		format.set_color_range(spa::sys::SPA_VIDEO_COLOR_RANGE_0_255);
		format.set_color_matrix(spa::sys::SPA_VIDEO_COLOR_MATRIX_BT709);
		replace_video_format(&mut format, |next| {
			next.set_format(VideoFormat::NV12);
			Ok::<_, std::convert::Infallible>(())
		})
		.unwrap();
		assert_eq!(format.color_range(), spa::sys::SPA_VIDEO_COLOR_RANGE_UNKNOWN);
		assert_eq!(format.color_matrix(), spa::sys::SPA_VIDEO_COLOR_MATRIX_UNKNOWN);
	}

	#[test]
	fn stale_pool_lease_is_not_current() {
		let buffer = std::ptr::dangling_mut::<pw::sys::pw_buffer>();
		let lease = Lease {
			buffer: buffer as usize,
			generation: 2,
		};
		assert_eq!(lease.current(1), None);
		assert_eq!(lease.current(2), Some(buffer));
	}

	/// A buffer PipeWire removes is freed, so a lease taken from it before must
	/// not be queued back.
	#[test]
	fn removed_buffer_retires_its_leases() {
		let mut state = State {
			format: VideoInfoRaw::default(),
			geometry: None,
			color: None,
			geo_tx: None,
			generation: 1,
			dmabuf_modifier: None,
			terminal: None,
			resize: None,
			framed: false,
			cropped: None,
		};
		let buffer = std::ptr::dangling_mut::<pw::sys::pw_buffer>();
		let lease = Lease {
			buffer: buffer as usize,
			generation: state.generation,
		};
		state.buffer_removed();
		assert_eq!(lease.current(state.generation), None);
	}

	#[test]
	fn nv12_stride_is_removed_and_chroma_is_deinterleaved() {
		let data = [
			1, 2, 3, 4, 99, 99, // Y row 0 plus padding
			5, 6, 7, 8, 99, 99, // Y row 1 plus padding
			9, 10, 11, 12, 99, 99, // UV row plus padding
		];
		let frame = nv12_to_i420(
			&data,
			FrameLayout {
				stride: 6,
				width: 4,
				height: 2,
				source_height: 2,
			},
		)
		.unwrap();
		assert_eq!(frame.y(), &[1, 2, 3, 4, 5, 6, 7, 8]);
		assert_eq!(frame.u(), &[9, 11]);
		assert_eq!(frame.v(), &[10, 12]);
	}

	#[test]
	fn nv12_accepts_a_width_precise_final_row() {
		let layout = FrameLayout {
			stride: 6,
			width: 4,
			height: 2,
			source_height: 2,
		};
		let mut data = vec![99; frame_data_size(VideoFormat::NV12, layout).unwrap()];
		data[..4].copy_from_slice(&[1, 2, 3, 4]);
		data[6..10].copy_from_slice(&[5, 6, 7, 8]);
		data[12..16].copy_from_slice(&[9, 10, 11, 12]);

		let frame = nv12_to_i420(&data, layout).unwrap();
		assert_eq!(frame.y(), &[1, 2, 3, 4, 5, 6, 7, 8]);
		assert_eq!(frame.u(), &[9, 11]);
		assert_eq!(frame.v(), &[10, 12]);
	}

	#[test]
	fn nv12_crop_uses_the_source_height_for_chroma() {
		let data = [
			1, 2, 3, 4, // Y row 0
			5, 6, 7, 8, // Y row 1
			99, 99, 99, 99, // cropped Y row 2
			9, 10, 11, 12, // UV row 0
		];
		let frame = nv12_to_i420(
			&data,
			FrameLayout {
				stride: 4,
				width: 4,
				height: 2,
				source_height: 3,
			},
		)
		.unwrap();
		assert_eq!(frame.y(), &[1, 2, 3, 4, 5, 6, 7, 8]);
		assert_eq!(frame.u(), &[9, 11]);
		assert_eq!(frame.v(), &[10, 12]);
	}

	/// A duplicated fd does not protect the pixels from producer reuse. The
	/// dequeued PipeWire buffer must be returned only after the last surface
	/// clone drops, and its return crosses back onto the PipeWire loop.
	#[test]
	fn dmabuf_returns_on_last_drop() {
		use std::cell::Cell;
		use std::io::Write;
		use std::os::fd::OwnedFd;
		use std::os::unix::net::UnixStream;
		use std::rc::Rc;

		pw::init();
		let mainloop = pw::main_loop::MainLoopRc::new(None).expect("main loop");
		let (return_tx, return_rx) = pw::channel::channel::<Lease>();
		let returned = Rc::new(Cell::new(None));
		let _returns = return_rx.attach(mainloop.loop_(), {
			let mainloop = mainloop.downgrade();
			let returned = returned.clone();
			move |raw| {
				returned.set(Some(raw));
				mainloop.upgrade().expect("live loop").quit();
			}
		});
		let timer = mainloop.loop_().add_timer({
			let mainloop = mainloop.downgrade();
			move |_| mainloop.upgrade().expect("live loop").quit()
		});

		let (socket, mut peer) = UnixStream::pair().expect("fd pair");
		peer.write_all(&[0]).expect("signal readable");
		let inner = Arc::new(PipeWireDmaBuf {
			fd: OwnedFd::from(socket),
			return_tx,
			lease: Lease {
				buffer: 7,
				generation: 1,
			},
			planes: vec![DmaBufPlane::new(0, 2), DmaBufPlane::new(4, 2)],
			origin_x: 0,
			frame_width: 2,
			map_offset: 0,
			allocation_size: Some(6),
			data_offset: 0,
			layout: FrameLayout {
				stride: 2,
				width: 2,
				height: 2,
				source_height: 2,
			},
			format: DrmFormat::NV12,
			modifier: 0,
			color: Some(Color::BT709.with_range(Range::Full)),
		});
		let frame = DmaBuf::adopt(
			DmaBufLayout {
				format: DrmFormat::NV12,
				modifier: 0,
				size: Size::new(2, 2),
				planes: vec![DmaBufPlane::new(0, 2), DmaBufPlane::new(4, 2)],
				color: Some(Color::BT709.with_range(Range::Full)),
			},
			inner,
		)
		.expect("DMA-BUF");
		assert_eq!(frame.format(), DrmFormat::NV12);
		assert_eq!(frame.modifier(), 0);
		assert_eq!((frame.width(), frame.height()), (2, 2));
		assert_eq!(frame.planes()[1], DmaBufPlane::new(4, 2));
		assert_eq!(
			Surface::DmaBuf(frame.clone()).color(),
			Some(Color::BT709.with_range(Range::Full))
		);
		let export = frame.export().expect("exported fd");
		let clone = frame.clone();

		drop(frame);
		timer
			.update_timer(Some(Duration::from_millis(10)), None)
			.into_result()
			.expect("timer");
		mainloop.run();
		assert_eq!(returned.get(), None, "one live clone still owns the lease");

		drop(clone);
		timer
			.update_timer(Some(Duration::from_millis(10)), None)
			.into_result()
			.expect("timer");
		mainloop.run();
		assert_eq!(returned.get(), None, "one live export still owns the lease");

		drop(export);
		timer
			.update_timer(Some(Duration::from_secs(1)), None)
			.into_result()
			.expect("timeout timer");
		mainloop.run();
		assert_eq!(
			returned.get(),
			Some(Lease {
				buffer: 7,
				generation: 1
			})
		);
	}

	/// Open the portal, grab a few frames, and check geometry. Ignored because it
	/// needs a desktop session, PipeWire, and a human clicking the picker dialog:
	/// `cargo test -p moq-video --features pipewire portal_capture -- --ignored`.
	#[tokio::test]
	#[ignore = "needs a desktop portal and a human at the picker; see quest/parked/video-hardware.md"]
	async fn portal_captures_frames() {
		let mut stream = match open(&Config::default(), &portal::Selection::new(portal::Kind::Screen)).await {
			Ok(stream) => stream,
			Err(e) => {
				eprintln!("skipping: no portal screen capture available: {e}");
				return;
			}
		};

		assert!(stream.width() >= 2 && stream.width().is_multiple_of(2), "bad width");
		assert!(stream.height() >= 2 && stream.height().is_multiple_of(2), "bad height");

		for i in 0..5 {
			let frame = stream
				.read()
				.await
				.unwrap_or_else(|error| panic!("read frame {i}: {error}"))
				.unwrap_or_else(|| panic!("no frame {i}"));
			assert_eq!(frame.surface.width(), stream.width());
			assert_eq!(frame.surface.height(), stream.height());
		}
		eprintln!("captured 5 frames at {}x{}", stream.width(), stream.height());
	}
}
