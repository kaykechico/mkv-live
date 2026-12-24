//! Native X11 display and window capture.
//!
//! Wayland capture goes through the desktop portal because direct global
//! capture is intentionally forbidden there. An X11 session does expose stable
//! monitor and window ids, so this backend enumerates them with RandR and pulls
//! pixels through MIT-SHM, falling back to `GetImage` without local shared
//! memory. It is the only Linux backend for `Source::Display`, so a display
//! that X11 cannot reach is refused rather than handed to the portal.

use kio::clock::Instant;
use std::os::fd::AsRawFd;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event;
use x11rb::protocol::composite::{self, ConnectionExt as _};
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::xfixes::{ConnectionExt as _, GetCursorImageReply};
use x11rb::protocol::xproto::{
	AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, Drawable, EventMask, ImageFormat, ImageOrder, MapState,
	VisualClass, Window as XWindow,
};
use x11rb::rust_connection::RustConnection;

use super::channel::FrameChannel;
use super::pump::{self, Geometry};
use super::settle::{Mark, Settle, Settled, is_reopen, missing_display};
use super::{Config, Display, Stream, Window};
use crate::Error;
use crate::frame::{I420, Surface};

const DEFAULT_FRAMERATE: u32 = 30;

/// The source whose capture last ended for a reopen: opening it again retries a
/// missing monitor instead of refusing it.
// shortcut: one slot, as one source is shared at a time; keep a set if several are ever captured at once.
static REOPENING: Mutex<Option<Mark>> = Mutex::new(None);

/// Whether a display selector belongs to X11. A desktop without Wayland also
/// selects X11 by default.
fn selected(selector: Option<&str>) -> bool {
	selects_x11(selector, std::env::var_os("WAYLAND_DISPLAY").is_some())
}

fn selects_x11(selector: Option<&str>, wayland: bool) -> bool {
	selector.is_some_and(|selector| selector.starts_with("x11:")) || !wayland
}

fn available() -> bool {
	is_available(
		std::env::var_os("WAYLAND_DISPLAY").is_some(),
		std::env::var_os("DISPLAY").is_some(),
	)
}

fn is_available(wayland: bool, x11: bool) -> bool {
	x11 || !wayland
}

pub(super) fn displays() -> Result<Vec<Display>, Error> {
	if !available() {
		return Err(Error::Unsupported(
			"listing displays on Wayland without XWayland; the desktop portal owns selection".to_string(),
		));
	}
	let (connection, screen) = connect()?;
	let root = connection.setup().roots[screen].root;
	let monitors = monitors(&connection, root)?;
	Ok(monitors
		.into_iter()
		.map(|monitor| Display {
			// The name, not the position: after a layout change the same index
			// can be another monitor, which a reopen must not start sharing.
			id: format!("x11:{}", monitor.name),
			name: monitor.name,
			width: monitor.width,
			height: monitor.height,
		})
		.collect())
}

pub(super) fn windows() -> Result<Vec<Window>, Error> {
	if !available() {
		return Err(Error::Unsupported(
			"listing windows on Wayland without XWayland; the desktop portal does not expose them".to_string(),
		));
	}
	let (connection, screen) = connect()?;
	let root = connection.setup().roots[screen].root;
	let name_atom = intern(&connection, b"_NET_WM_NAME")?;
	let utf8_atom = intern(&connection, b"UTF8_STRING")?;

	let mut result = Vec::new();
	for id in client_windows(&connection, root)? {
		match connection.get_window_attributes(id).map_err(codec)?.reply() {
			Ok(attributes) if attributes.map_state == MapState::VIEWABLE => {}
			_ => continue,
		}
		let geometry = match connection.get_geometry(id).map_err(codec)?.reply() {
			Ok(geometry) if geometry.width > 1 && geometry.height > 1 => geometry,
			_ => continue,
		};
		let title = property(&connection, id, name_atom, utf8_atom)
			.or_else(|| property(&connection, id, AtomEnum::WM_NAME.into(), AtomEnum::STRING.into()))
			.unwrap_or_default();
		if title.is_empty() {
			continue;
		}
		let app = property(&connection, id, AtomEnum::WM_CLASS.into(), AtomEnum::STRING.into())
			.map(|value| wm_class(&value))
			.unwrap_or_default();
		result.push(Window {
			id: format!("x11:{id}"),
			title,
			app,
			width: geometry.width.into(),
			height: geometry.height.into(),
		});
	}
	Ok(result)
}

pub(super) async fn open_display(config: &Config, selector: Option<&str>) -> Result<Stream, Error> {
	if !selected(selector) {
		let display = selector.map_or("the main display".to_string(), |selector| {
			format!("display {selector:?}")
		});
		return Err(Error::Unsupported(format!(
			"{display} on Wayland; only XWayland `x11:` displays are capturable by id, and the system portal picker chooses Wayland screens"
		)));
	}
	let selector = selector.map(|selector| selector.strip_prefix("x11:").unwrap_or(selector).to_string());
	open(config, Target::Display(selector)).await
}

pub(super) async fn open_window(config: &Config, selector: &str) -> Result<Stream, Error> {
	if !selected(Some(selector)) {
		return Err(Error::Unsupported("window capture on Wayland".to_string()));
	}
	let id = parse_selector(selector, "x11:")?;
	open(config, Target::Window(id)).await
}

async fn open(config: &Config, target: Target) -> Result<Stream, Error> {
	let config = config.clone();
	// A minimized window delivers nothing, and a viewer who joins then needs
	// its last picture.
	let framerate = config.framerate.unwrap_or(crate::FrameRate::integer(DEFAULT_FRAMERATE));
	let chan = FrameChannel::repeating(Duration::from_secs_f64(1.0 / framerate.as_f64()));
	let (geometry, guard) = pump::spawn(
		chan.clone(),
		move || {
			let capture = Capture::open(&config, target)?;
			let geometry = Geometry {
				width: capture.width,
				height: capture.height,
				framerate: Some(capture.framerate),
				label: capture.name.clone(),
			};
			Ok((capture, geometry))
		},
		Capture::read,
	)
	.await?;

	Ok(Stream::new(
		chan,
		geometry.width,
		geometry.height,
		geometry.framerate,
		geometry.label,
		None,
		Box::new(guard),
	))
}

#[derive(Clone, Debug)]
enum Target {
	/// A monitor by name, or `None` for the primary one.
	Display(Option<String>),
	Window(usize),
}

struct Capture {
	connection: Arc<RustConnection>,
	drawable: Drawable,
	x: i16,
	y: i16,
	width: u32,
	height: u32,
	format: PixelFormat,
	shm: Option<SharedMemory>,
	rgb: Vec<u8>,
	observed: Observed,
	framerate: crate::FrameRate,
	interval: Duration,
	next: Instant,
	name: String,
	root: XWindow,
	/// For a redirected window, the id its off-screen storage is named by and
	/// the border that storage includes. A read of the window itself over
	/// MIT-SHM still fails while part of it is off the screen.
	backing: Option<(x11rb::protocol::xproto::Pixmap, i16)>,
	cursor: bool,
	display: Option<DisplayTarget>,
	settle: Settle<Observed>,
	/// Whether the window was unmapped on the previous read, so the hold is
	/// logged when it starts and ends rather than once per frame.
	unmapped: bool,
	/// What was asked for, to mark it when the stream ends for a reopen.
	asked: String,
	/// Whether the previous read failed with the source looking unchanged.
	failed: bool,
}

/// What the backend watches for a change: window size or destruction, or
/// whether the selected monitor is still the one the stream opened with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Observed {
	Size(u32, u32),
	Monitor(bool),
	Destroyed,
}

impl Capture {
	fn open(config: &Config, target: Target) -> Result<Self, Error> {
		let (connection, screen_index) = connect()?;
		let connection = Arc::new(connection);
		let (root, root_depth, root_visual) = {
			let screen = &connection.setup().roots[screen_index];
			(screen.root, screen.root_depth, screen.root_visual)
		};
		let asked = format!("{target:?}");
		let reopening = is_reopen(REOPENING.lock().unwrap().as_ref(), &asked, Instant::now());
		let mut backing = None;
		let (drawable, x, y, width, height, depth, visual, name, display) = match target {
			Target::Display(selector) => {
				watch_display(&connection, root)?;
				let monitors = monitors(&connection, root)?;
				let index = select_monitor(&monitors, selector.as_deref()).ok_or_else(|| {
					let gone = match &selector {
						Some(name) => Error::SourceUnavailable(format!("no X11 display named {name:?}")),
						None => Error::SourceUnavailable("no X11 displays".to_string()),
					};
					missing_display(gone, reopening)
				})?;
				let monitor = &monitors[index];
				(
					root,
					monitor.x,
					monitor.y,
					monitor.width,
					monitor.height,
					root_depth,
					root_visual,
					format!("x11:{}", monitor.name),
					Some(DisplayTarget {
						selector,
						index,
						monitor: monitor.clone(),
					}),
				)
			}
			Target::Window(id) => {
				let drawable =
					u32::try_from(id).map_err(|_| Error::SourceUnavailable(format!("invalid X11 window id {id}")))?;
				// An id is not an identity: X clients allocate window ids out of their
				// own range and reuse freed ones, so a destroyed window can be replaced
				// by one wearing the same id, which then answers `get_geometry` as if
				// nothing happened. StructureNotify is what pins capture to the window
				// the user picked, since DestroyNotify arrives whatever becomes of the
				// id afterwards. Event masks are per-client, so the window's owner sees
				// nothing. Subscribe before reading the window back, so everything
				// below describes a window we are already watching.
				connection
					.change_window_attributes(
						drawable,
						&ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
					)
					.map_err(source)?
					.check()
					.map_err(source)?;
				let redirected = keep_contents(&connection, drawable)?;
				let attributes = connection
					.get_window_attributes(drawable)
					.map_err(source)?
					.reply()
					.map_err(source)?;
				let geometry = connection
					.get_geometry(drawable)
					.map_err(source)?
					.reply()
					.map_err(source)?;
				if redirected {
					let border = i16::try_from(geometry.border_width).map_err(codec)?;
					backing = Some((connection.generate_id().map_err(source)?, border));
				}
				(
					drawable,
					0,
					0,
					geometry.width.into(),
					geometry.height.into(),
					geometry.depth,
					attributes.visual,
					format!("x11:{id}"),
					None,
				)
			}
		};
		let width = width & !1;
		let height = height & !1;
		if width == 0 || height == 0 {
			let empty = Error::SourceUnavailable(format!("{name} has no capturable area"));
			return Err(missing_display(empty, reopening));
		}
		let format = PixelFormat::new(connection.setup(), depth, visual)?;
		let shm = SharedMemory::open(connection.clone(), format.required_len(width, height)?)?;
		tracing::debug!(source = %name, shared_memory = shm.is_some(), "X11 capture opened");
		let framerate = config.framerate.unwrap_or(crate::FrameRate::integer(DEFAULT_FRAMERATE));
		let interval = Duration::from_secs_f64(1.0 / framerate.as_f64());
		let cursor = config.cursor.drawn()
			&& connection
				.xfixes_query_version(5, 0)
				.ok()
				.and_then(|cookie| cookie.reply().ok())
				.is_some();
		let opened = if display.is_some() {
			Observed::Monitor(true)
		} else {
			Observed::Size(width, height)
		};
		if reopening {
			// It opened: what goes missing from now on is a new matter.
			*REOPENING.lock().unwrap() = None;
		}
		Ok(Self {
			connection,
			drawable,
			x,
			y,
			width,
			height,
			format,
			shm,
			rgb: Vec::new(),
			observed: opened,
			framerate,
			interval,
			next: Instant::now(),
			name,
			root,
			backing,
			cursor,
			display,
			settle: Settle::new(opened),
			unmapped: false,
			asked,
			failed: false,
		})
	}

	fn read(&mut self) -> Result<pump::Read, Error> {
		let now = Instant::now();
		if self.next > now {
			#[expect(
				clippy::disallowed_methods,
				reason = "the capture thread runs outside any runtime, so it blocks on the host clock"
			)]
			std::thread::sleep(self.next - now);
		}
		self.next = Instant::now().saturating_add(self.interval);
		// The encoder's geometry is fixed at open, so a settled change ends the
		// stream and the caller reopens against the new size.
		match self.settled()? {
			Settled::Open => {}
			Settled::Waiting => return Ok(pump::Read::Idle),
			Settled::Changed => return Ok(pump::Read::Done),
		}

		let width = u16::try_from(self.width).map_err(|_| Error::codec(anyhow::anyhow!("X11 width is too large")))?;
		let height =
			u16::try_from(self.height).map_err(|_| Error::codec(anyhow::anyhow!("X11 height is too large")))?;
		let mut image = match self.capture_image(width, height) {
			Ok(image) => image,
			// A resize can land after the state check but before the image request.
			// The reply has queued the preceding events; only a confirmed source
			// change can turn a failed read into a hold or an orderly close.
			Err(error) => {
				return match self.settled() {
					Ok(Settled::Waiting) => Ok(pump::Read::Idle),
					Ok(Settled::Changed) => Ok(pump::Read::Done),
					// The window can lose its storage before the event saying so
					// arrives: one failed read passes, a second in a row ends.
					Ok(Settled::Open) if !self.failed => {
						tracing::debug!(source = %self.name, %error, "X11 read failed; trying again");
						self.failed = true;
						Ok(pump::Read::Idle)
					}
					_ => Err(error),
				};
			}
		};
		self.failed = false;
		let mut cursor = None;
		if self.cursor
			&& self.pointer_over()
			&& let Some(image) = self
				.connection
				.xfixes_get_cursor_image()
				.ok()
				.and_then(|cookie| cookie.reply().ok())
		{
			cursor = Some((image, self.origin()?));
		}
		let data = match (&mut image, &mut self.shm) {
			(Some(data), _) => data.as_mut_slice(),
			// SAFETY: the image reply fenced the server's write, no further SHM
			// request is sent until conversion finishes, and no slice escapes
			// this capture read.
			(None, Some(shm)) => unsafe { std::slice::from_raw_parts_mut(shm.ptr.as_ptr(), shm.len) },
			(None, None) => return Err(codec("no image was captured")),
		};
		let size = crate::Size::new(self.width, self.height);
		let picture = self.format.picture(data, size, cursor.as_ref(), &mut self.rgb)?;
		Ok(pump::Read::Frame(Surface::I420(picture)))
	}

	/// Read the source, into the shared segment (`None`) or a reply of its own.
	fn capture_image(&mut self, width: u16, height: u16) -> Result<Option<Vec<u8>>, Error> {
		let Some((pixmap, border)) = self.backing else {
			return self.read_drawable(self.drawable, (self.x, self.y), width, height);
		};
		// Named for each read: a map or a resize gives the window new storage,
		// and an earlier name would keep showing the old one. A failure here
		// shows in the read that follows.
		self.connection
			.composite_name_window_pixmap(self.drawable, pixmap)
			.map_err(source)?
			.ignore_error();
		let image = self.read_drawable(pixmap, (border, border), width, height);
		self.connection.free_pixmap(pixmap).map_err(source)?.ignore_error();
		image
	}

	fn read_drawable(
		&mut self,
		drawable: Drawable,
		(x, y): (i16, i16),
		width: u16,
		height: u16,
	) -> Result<Option<Vec<u8>>, Error> {
		if let Some(shm) = &mut self.shm {
			let reply = self
				.connection
				.shm_get_image(
					drawable,
					x,
					y,
					width,
					height,
					u32::MAX,
					u8::from(ImageFormat::Z_PIXMAP),
					shm.segment,
					0,
				)
				.map_err(source)?
				.reply()
				.map_err(source)?;
			if reply.size as usize != shm.len {
				return Err(codec("unexpected XShm image size"));
			}
			Ok(None)
		} else {
			let image = self
				.connection
				.get_image(ImageFormat::Z_PIXMAP, drawable, x, y, width, height, u32::MAX)
				.map_err(source)?
				.reply()
				.map_err(source)?;
			Ok(Some(image.data))
		}
	}

	/// Whether the frame that is due now can be captured, and if not, whether the
	/// source is coming back. Checked before each frame, and again when a read
	/// fails, so a resize or a minimize landing between those two round trips is
	/// absorbed rather than reported as a dead source.
	fn settled(&mut self) -> Result<Settled, Error> {
		// An unmapped window (minimized, or on a workspace that isn't showing) has
		// nothing to copy and GetImage on it fails outright. Hold the capture
		// rather than ending it, so the broadcast resumes when the window returns.
		let hidden = self.hidden()?;
		let current = self.observe()?;
		if current == Observed::Destroyed {
			tracing::info!(source = %self.name, reason = "window destroyed", "X11 source changed; ending capture");
			self.mark_reopen();
			return Ok(Settled::Changed);
		}
		if hidden {
			if !self.unmapped {
				self.unmapped = true;
				tracing::info!(source = %self.name, "X11 window unmapped; holding capture");
			}
			return Ok(Settled::Waiting);
		}
		if self.unmapped {
			self.unmapped = false;
			tracing::info!(source = %self.name, "X11 window mapped; resuming capture");
		}

		let settled = self.settle.observe(&current, Instant::now());
		if settled == Settled::Changed {
			let reason = match current {
				Observed::Size(width, height) => {
					format!("resized from {}x{} to {width}x{height}", self.width, self.height)
				}
				Observed::Monitor(_) => "monitor layout changed".to_string(),
				Observed::Destroyed => unreachable!("handled above"),
			};
			tracing::info!(source = %self.name, %reason, "X11 source changed; ending capture");
			self.mark_reopen();
		}
		Ok(settled)
	}

	/// The caller reopens a stream that ended, and may land while the source is
	/// still changing.
	fn mark_reopen(&self) {
		*REOPENING.lock().unwrap() = Some(Mark {
			source: self.asked.clone(),
			at: Instant::now(),
		});
	}

	/// Whether a captured window is currently unmapped. A display target draws
	/// from the root window, which is always mapped. Query attributes rather
	/// than trusting MapNotify: an ancestor may become unmapped without a
	/// notification on the captured child. Its reply also fences queued events.
	fn hidden(&self) -> Result<bool, Error> {
		if self.display.is_some() {
			return Ok(false);
		}
		let attributes = self
			.connection
			.get_window_attributes(self.drawable)
			.map_err(source)?
			.reply()
			.map_err(source)?;
		Ok(attributes.map_state != MapState::VIEWABLE)
	}

	/// Drain every frame, but re-query monitors only after a layout event.
	fn observe(&mut self) -> Result<Observed, Error> {
		let mut layout_changed = false;
		while let Some(event) = self.connection.poll_for_event().map_err(source)? {
			layout_changed |= self.observed.event(&event, self.drawable);
		}
		if layout_changed && let Some(display) = &self.display {
			self.observed = Observed::Monitor(display.matches(&monitors(&self.connection, self.root)?));
		}
		Ok(self.observed)
	}

	/// Whether the cursor belongs in the picture: always on a display, and on a
	/// window only while the pointer is on it or on a window inside it. A
	/// window covering it would otherwise show the cursor wandering over it.
	/// One round trip for each level from the root down to the window.
	fn pointer_over(&self) -> bool {
		if self.display.is_some() {
			return true;
		}
		let mut window = self.root;
		while window != x11rb::NONE {
			if window == self.drawable {
				return true;
			}
			let Some(pointer) = self
				.connection
				.query_pointer(window)
				.ok()
				.and_then(|cookie| cookie.reply().ok())
			else {
				return false;
			};
			window = pointer.child;
		}
		false
	}

	fn origin(&self) -> Result<(i32, i32), Error> {
		if self.drawable == self.root {
			return Ok((self.x.into(), self.y.into()));
		}
		let translated = self
			.connection
			.translate_coordinates(self.drawable, self.root, self.x, self.y)
			.map_err(source)?
			.reply()
			.map_err(source)?;
		Ok((translated.dst_x.into(), translated.dst_y.into()))
	}
}

/// The server owns the fd-backed segment; dropping capture detaches it and
/// unmaps our view even when opening or conversion fails.
struct SharedMemory {
	connection: Arc<RustConnection>,
	segment: shm::Seg,
	ptr: NonNull<u8>,
	len: usize,
}

impl SharedMemory {
	fn open(connection: Arc<RustConnection>, len: usize) -> Result<Option<Self>, Error> {
		// DISPLAY's spelling is not a transport check (localhost may be SSH
		// forwarding). FD segments work only across a Unix-domain connection.
		let mut domain: libc::c_int = 0;
		let mut size = std::mem::size_of_val(&domain) as libc::socklen_t;
		// SAFETY: both output pointers name live, correctly sized integers.
		let status = unsafe {
			libc::getsockopt(
				connection.stream().as_raw_fd(),
				libc::SOL_SOCKET,
				libc::SO_DOMAIN,
				(&mut domain as *mut libc::c_int).cast(),
				&mut size,
			)
		};
		if status != 0 {
			return Err(codec(std::io::Error::last_os_error()));
		}
		if domain != libc::AF_UNIX
			|| connection
				.extension_information(shm::X11_EXTENSION_NAME)
				.map_err(source)?
				.is_none()
		{
			return Ok(None);
		}
		let version = connection
			.shm_query_version()
			.map_err(source)?
			.reply()
			.map_err(source)?;
		if (version.major_version, version.minor_version) < (1, 2) {
			return Ok(None);
		}
		let size = u32::try_from(len).map_err(|_| codec("XShm frame is too large"))?;
		let segment = connection.generate_id().map_err(source)?;
		let reply = connection
			.shm_create_segment(segment, size, false)
			.map_err(source)?
			.reply()
			.map_err(source)?;
		// SAFETY: the server returned an owned fd for this size. shm_get_image
		// writes through the server's mapping; this one is written only to draw
		// the cursor over a finished picture.
		let mapped = unsafe {
			libc::mmap(
				std::ptr::null_mut(),
				len,
				libc::PROT_READ | libc::PROT_WRITE,
				libc::MAP_SHARED,
				reply.shm_fd.as_raw_fd(),
				0,
			)
		};
		if mapped == libc::MAP_FAILED {
			let error = std::io::Error::last_os_error();
			let _ = connection.shm_detach(segment);
			let _ = connection.flush();
			return Err(codec(error));
		}
		let Some(ptr) = NonNull::new(mapped.cast::<u8>()) else {
			// SAFETY: even address zero is a successful mapping, but Rust slices
			// cannot represent it. Release both sides before refusing capture.
			unsafe {
				libc::munmap(mapped, len);
			}
			let _ = connection.shm_detach(segment);
			let _ = connection.flush();
			return Err(codec("XShm mapped a null address"));
		};
		Ok(Some(Self {
			connection,
			segment,
			ptr,
			len,
		}))
	}
}

impl Drop for SharedMemory {
	fn drop(&mut self) {
		// All reads wait for their reply, so no server write is outstanding.
		let _ = self.connection.shm_detach(self.segment);
		let _ = self.connection.flush();
		// SAFETY: this object uniquely owns the mapping returned by mmap.
		unsafe {
			libc::munmap(self.ptr.as_ptr().cast(), self.len);
		}
	}
}

struct DisplayTarget {
	selector: Option<String>,
	index: usize,
	monitor: Monitor,
}

impl DisplayTarget {
	fn matches(&self, monitors: &[Monitor]) -> bool {
		select_monitor(monitors, self.selector.as_deref())
			.is_some_and(|index| index == self.index && self.monitor.same_region(&monitors[index]))
	}
}

#[derive(Clone)]
struct Monitor {
	x: i16,
	y: i16,
	width: u32,
	height: u32,
	name: String,
	primary: bool,
}

impl Monitor {
	fn same_region(&self, other: &Self) -> bool {
		(self.x, self.y, self.width, self.height, &self.name)
			== (other.x, other.y, other.width, other.height, &other.name)
	}
}

fn monitors(connection: &RustConnection, root: XWindow) -> Result<Vec<Monitor>, Error> {
	let reply = connection.randr_get_monitors(root, true).map_err(codec)?.reply();
	if let Ok(reply) = reply {
		let mut result = Vec::new();
		for monitor in reply.monitors {
			let name = connection
				.get_atom_name(monitor.name)
				.map_err(codec)?
				.reply()
				.map_err(codec)
				.map(|reply| String::from_utf8_lossy(&reply.name).into_owned())
				.unwrap_or_else(|_| format!("Monitor {}", result.len() + 1));
			result.push(Monitor {
				x: monitor.x,
				y: monitor.y,
				width: monitor.width.into(),
				height: monitor.height.into(),
				name,
				primary: monitor.primary,
			});
		}
		if !result.is_empty() {
			return Ok(result);
		}
	}

	let geometry = connection.get_geometry(root).map_err(codec)?.reply().map_err(codec)?;
	Ok(vec![Monitor {
		x: 0,
		y: 0,
		width: geometry.width.into(),
		height: geometry.height.into(),
		name: "X11 display".to_string(),
		primary: true,
	}])
}

fn select_monitor(monitors: &[Monitor], selector: Option<&str>) -> Option<usize> {
	match selector {
		Some(name) => monitors.iter().position(|monitor| monitor.name == name),
		None => monitors
			.iter()
			.position(|monitor| monitor.primary)
			.or_else(|| (!monitors.is_empty()).then_some(0)),
	}
}

impl Observed {
	/// Update window state, or mark the monitor snapshot dirty. Destruction is
	/// terminal even if the server reuses the XID before the next capture read.
	fn event(&mut self, event: &Event, drawable: Drawable) -> bool {
		if *self == Self::Destroyed {
			return false;
		}
		match event {
			Event::DestroyNotify(event) if event.window == drawable => *self = Self::Destroyed,
			Event::ConfigureNotify(event) if event.window == drawable => {
				if matches!(self, Self::Monitor(_)) {
					return true;
				}
				*self = Self::Size(u32::from(event.width) & !1, u32::from(event.height) & !1);
			}
			Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => {
				return matches!(self, Self::Monitor(_));
			}
			_ => {}
		}
		false
	}
}

fn watch_display(connection: &RustConnection, root: XWindow) -> Result<(), Error> {
	// Also watch the root for servers without RandR. Subscribe before reading
	// the initial geometry, so a change during open cannot go unnoticed.
	connection
		.change_window_attributes(
			root,
			&ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
		)
		.map_err(source)?
		.check()
		.map_err(source)?;
	if connection
		.extension_information(randr::X11_EXTENSION_NAME)
		.map_err(source)?
		.is_some()
	{
		let version = connection
			.randr_query_version(1, 5)
			.map_err(source)?
			.reply()
			.map_err(source)?;
		let mut mask = randr::NotifyMask::SCREEN_CHANGE;
		if (version.major_version, version.minor_version) >= (1, 2) {
			mask |= randr::NotifyMask::CRTC_CHANGE | randr::NotifyMask::OUTPUT_CHANGE;
		}
		if (version.major_version, version.minor_version) >= (1, 4) {
			mask |= randr::NotifyMask::RESOURCE_CHANGE;
		}
		connection
			.randr_select_input(root, mask)
			.map_err(source)?
			.check()
			.map_err(source)?;
	}
	Ok(())
}

/// Have the server keep `window`'s own pixels. Without a compositor it has no
/// storage of its own: reading it returns whatever covers it, and fails while
/// part of it is off the screen. Automatic redirection keeps it on screen as
/// before, sits beside a compositor's own, and ends with this connection. A
/// server without the extension reads the screen as before, and returns `false`.
fn keep_contents(connection: &RustConnection, window: XWindow) -> Result<bool, Error> {
	if connection
		.extension_information(composite::X11_EXTENSION_NAME)
		.map_err(source)?
		.is_none()
	{
		return Ok(false);
	}
	connection
		.composite_query_version(0, 4)
		.map_err(source)?
		.reply()
		.map_err(source)?;
	let redirected = connection
		.composite_redirect_window(window, composite::Redirect::AUTOMATIC)
		.map_err(source)?
		.check();
	if let Err(error) = &redirected {
		tracing::debug!(%error, "X11 window not redirected");
	}
	Ok(redirected.is_ok())
}

fn client_windows(connection: &RustConnection, root: XWindow) -> Result<Vec<XWindow>, Error> {
	let clients_atom = intern(connection, b"_NET_CLIENT_LIST")?;
	let clients = connection
		.get_property(false, root, clients_atom, AtomEnum::WINDOW, 0, u32::MAX)
		.map_err(codec)?
		.reply()
		.map_err(codec)?
		.value32()
		.map(|windows| windows.collect::<Vec<_>>())
		.unwrap_or_default();
	if !clients.is_empty() {
		return Ok(clients);
	}

	let mut windows = Vec::new();
	let mut pending = connection
		.query_tree(root)
		.map_err(codec)?
		.reply()
		.map_err(codec)?
		.children;
	while let Some(window) = pending.pop() {
		windows.push(window);
		if let Ok(cookie) = connection.query_tree(window)
			&& let Ok(tree) = cookie.reply()
		{
			pending.extend(tree.children);
		}
	}
	Ok(windows)
}

/// The bytes per pixel of a layout, and where its red, green, and blue sit.
type ByteOrder = (usize, [usize; 3]);
const RGB: ByteOrder = (3, [0, 1, 2]);
const BGRA: ByteOrder = (4, [2, 1, 0]);

fn blend_cursor(
	pixels: &mut [u8],
	(bytes, channels): ByteOrder,
	width: u32,
	height: u32,
	(origin_x, origin_y): (i32, i32),
	cursor: &GetCursorImageReply,
) {
	let cursor_x = i32::from(cursor.x) - i32::from(cursor.xhot);
	let cursor_y = i32::from(cursor.y) - i32::from(cursor.yhot);
	for (index, pixel) in cursor.cursor_image.iter().copied().enumerate() {
		let x = cursor_x + (index % usize::from(cursor.width)) as i32 - origin_x;
		let y = cursor_y + (index / usize::from(cursor.width)) as i32 - origin_y;
		if x < 0 || y < 0 || x >= width as i32 || y >= height as i32 {
			continue;
		}
		let alpha = (pixel >> 24) as u8;
		if alpha == 0 {
			continue;
		}
		let offset = (y as usize * width as usize + x as usize) * bytes;
		let source = [
			((pixel >> 16) & 0xff) as u8,
			((pixel >> 8) & 0xff) as u8,
			(pixel & 0xff) as u8,
		];
		for (channel, source) in channels.into_iter().zip(source) {
			let target = &mut pixels[offset + channel];
			*target = source.saturating_add(blend_background(*target, alpha));
		}
	}
}

fn blend_background(value: u8, alpha: u8) -> u8 {
	((u16::from(value) * u16::from(255 - alpha) + 127) / 255) as u8
}

struct PixelFormat {
	byte_order: ImageOrder,
	bits_per_pixel: u8,
	scanline_pad: u8,
	red_mask: u32,
	green_mask: u32,
	blue_mask: u32,
}

impl PixelFormat {
	fn new(setup: &x11rb::protocol::xproto::Setup, depth: u8, visual_id: u32) -> Result<Self, Error> {
		let visual = setup
			.roots
			.iter()
			.flat_map(|screen| &screen.allowed_depths)
			.flat_map(|depth| &depth.visuals)
			.find(|visual| visual.visual_id == visual_id)
			.ok_or_else(|| Error::codec(anyhow::anyhow!("X11 root visual is missing")))?;
		if visual.class != VisualClass::TRUE_COLOR {
			return Err(Error::codec(anyhow::anyhow!(
				"unsupported X11 visual class: {:?}",
				visual.class
			)));
		}
		let format = setup
			.pixmap_formats
			.iter()
			.find(|format| format.depth == depth)
			.ok_or_else(|| Error::codec(anyhow::anyhow!("X11 pixel format for depth {depth} is missing")))?;
		Ok(Self {
			byte_order: setup.image_byte_order,
			bits_per_pixel: format.bits_per_pixel,
			scanline_pad: format.scanline_pad,
			red_mask: visual.red_mask,
			green_mask: visual.green_mask,
			blue_mask: visual.blue_mask,
		})
	}

	fn stride(&self, width: u32) -> Result<usize, Error> {
		if !matches!(self.bits_per_pixel, 16 | 24 | 32) || !matches!(self.scanline_pad, 8 | 16 | 32) {
			return Err(codec("unsupported X11 pixel layout"));
		}
		let row_bits = (width as usize)
			.checked_mul(usize::from(self.bits_per_pixel))
			.ok_or_else(|| codec("X11 row size overflow"))?;
		let pad = usize::from(self.scanline_pad);
		row_bits
			.div_ceil(pad)
			.checked_mul(pad / 8)
			.ok_or_else(|| codec("X11 row size overflow"))
	}

	fn required_len(&self, width: u32, height: u32) -> Result<usize, Error> {
		self.stride(width)?
			.checked_mul(height as usize)
			.filter(|len| *len > 0)
			.ok_or_else(|| codec("invalid X11 frame size"))
	}

	/// Whether the pixels are BGRX bytes, as nearly every server's are.
	fn is_bgra(&self) -> bool {
		self.bits_per_pixel == 32
			&& self.byte_order == ImageOrder::LSB_FIRST
			&& (self.red_mask, self.green_mask, self.blue_mask) == (0xff_0000, 0x00_ff00, 0x00_00ff)
	}

	/// Convert a captured image to I420, the cursor drawn over it. BGRX goes
	/// straight to the converter; anything else is unpacked into `rgb` first,
	/// a component at a time.
	fn picture(
		&self,
		data: &mut [u8],
		size: crate::Size,
		cursor: Option<&(GetCursorImageReply, (i32, i32))>,
		rgb: &mut Vec<u8>,
	) -> Result<I420, Error> {
		let crate::Size { width, height } = size;
		if self.is_bgra() {
			let required = self.required_len(width, height)?;
			let pixels = data.get_mut(..required).ok_or_else(|| codec("short X11 frame"))?;
			if let Some((cursor, origin)) = cursor {
				blend_cursor(pixels, BGRA, width, height, *origin, cursor);
			}
			return I420::from_bgra(pixels, self.stride(width)? as u32, size);
		}
		self.rgb(data, width, height, rgb)?;
		if let Some((cursor, origin)) = cursor {
			blend_cursor(rgb, RGB, width, height, *origin, cursor);
		}
		I420::from_rgb(rgb, size)
	}

	fn rgb(&self, data: &[u8], width: u32, height: u32, rgb: &mut Vec<u8>) -> Result<(), Error> {
		let pixel_bytes = usize::from(self.bits_per_pixel / 8);
		let stride = self.stride(width)?;
		let required = self.required_len(width, height)?;
		if data.len() < required {
			return Err(Error::codec(anyhow::anyhow!(
				"short X11 frame: got {} bytes, need {required}",
				data.len()
			)));
		}

		let len = (width as usize)
			.checked_mul(height as usize)
			.and_then(|len| len.checked_mul(3))
			.ok_or_else(|| codec("X11 RGB size overflow"))?;
		rgb.clear();
		rgb.reserve(len);
		for row in data[..required].chunks_exact(stride) {
			for bytes in row[..width as usize * pixel_bytes].chunks_exact(pixel_bytes) {
				let mut pixel = 0u32;
				match self.byte_order {
					ImageOrder::LSB_FIRST => {
						for (shift, byte) in bytes.iter().enumerate() {
							pixel |= u32::from(*byte) << (shift * 8);
						}
					}
					_ => {
						for byte in bytes {
							pixel = (pixel << 8) | u32::from(*byte);
						}
					}
				}
				rgb.push(component(pixel, self.red_mask));
				rgb.push(component(pixel, self.green_mask));
				rgb.push(component(pixel, self.blue_mask));
			}
		}
		Ok(())
	}
}

fn component(pixel: u32, mask: u32) -> u8 {
	if mask == 0 {
		return 0;
	}
	let shift = mask.trailing_zeros();
	let maximum = mask >> shift;
	let value = (pixel & mask) >> shift;
	((u64::from(value) * 255 + u64::from(maximum) / 2) / u64::from(maximum)) as u8
}

fn connect() -> Result<(RustConnection, usize), Error> {
	x11rb::connect(None).map_err(|error| Error::SourceUnavailable(format!("X11 display: {error}")))
}

fn parse_selector(selector: &str, prefix: &str) -> Result<usize, Error> {
	selector
		.strip_prefix(prefix)
		.unwrap_or(selector)
		.parse()
		.map_err(|_| Error::SourceUnavailable(format!("invalid X11 selector {selector:?}")))
}

fn intern(connection: &RustConnection, name: &[u8]) -> Result<u32, Error> {
	Ok(connection
		.intern_atom(false, name)
		.map_err(codec)?
		.reply()
		.map_err(codec)?
		.atom)
}

fn property(connection: &RustConnection, window: XWindow, property: u32, kind: u32) -> Option<String> {
	connection
		.get_property(false, window, property, kind, 0, 4096)
		.ok()?
		.reply()
		.ok()
		.map(|reply| String::from_utf8_lossy(&reply.value).into_owned())
}

/// `WM_CLASS` is `instance\0class\0`; the class is the application name, which
/// is what the other platforms report.
fn wm_class(value: &str) -> String {
	let mut parts = value.split('\0').filter(|part| !part.is_empty());
	let instance = parts.next().unwrap_or_default();
	parts.next().unwrap_or(instance).to_string()
}

fn codec(error: impl std::fmt::Display) -> Error {
	Error::codec(anyhow::anyhow!("X11: {error}"))
}

fn source(error: impl std::fmt::Display) -> Error {
	Error::SourceUnavailable(format!("X11 source: {error}"))
}

#[cfg(test)]
mod tests {
	use x11rb::protocol::xproto::DestroyNotifyEvent;

	use super::*;

	fn monitor(primary: bool) -> Monitor {
		Monitor {
			x: 0,
			y: 0,
			width: 1920,
			height: 1080,
			name: String::new(),
			primary,
		}
	}

	#[test]
	fn default_display_uses_primary_monitor() {
		let monitors = [monitor(false), monitor(true), monitor(false)];
		assert_eq!(select_monitor(&monitors, None), Some(1));
	}

	/// After a layout change the capture is reopened with the same id, which
	/// must find that monitor again or nothing, never whatever took its place.
	#[test]
	fn a_display_id_follows_the_monitor_not_its_position() {
		let named = |name: &str, primary| Monitor {
			name: name.to_string(),
			..monitor(primary)
		};
		let monitors = [named("DP-1", true), named("HDMI-1", false)];
		assert_eq!(select_monitor(&monitors, Some("HDMI-1")), Some(1));
		let swapped = [monitors[1].clone(), monitors[0].clone()];
		assert_eq!(select_monitor(&swapped, Some("HDMI-1")), Some(0));
		assert_eq!(select_monitor(&monitors[..1], Some("HDMI-1")), None);
	}

	#[test]
	fn display_target_detects_geometry_and_selection_changes() {
		let initial = [monitor(true), monitor(false)];
		let target = DisplayTarget {
			selector: None,
			index: 0,
			monitor: initial[0].clone(),
		};
		assert!(target.matches(&initial));

		let mut resized = initial.clone();
		resized[0].width = 1280;
		assert!(!target.matches(&resized));

		let mut primary_changed = initial;
		primary_changed[0].primary = false;
		primary_changed[1].primary = true;
		assert!(!target.matches(&primary_changed));
	}

	#[test]
	fn a_destroyed_window_ends_capture_even_when_its_id_lives_on() {
		let destroy = |window| {
			Event::DestroyNotify(DestroyNotifyEvent {
				event: window,
				window,
				..Default::default()
			})
		};
		let mut observed = Observed::Size(640, 480);
		observed.event(&destroy(0x40_0002), 0x40_0001);
		assert_eq!(observed, Observed::Size(640, 480));
		observed.event(&destroy(0x40_0001), 0x40_0001);
		assert_eq!(observed, Observed::Destroyed);
		observed.event(&Event::Unknown(Vec::new()), 0x40_0001);
		assert_eq!(observed, Observed::Destroyed);
	}

	#[test]
	fn xwayland_is_available_without_becoming_the_default() {
		assert!(is_available(true, true));
		assert!(!selects_x11(None, true));
		assert!(selects_x11(Some("x11:0"), true));
		// A non-X11 id under Wayland is refused, never handed to the portal picker.
		assert!(!selects_x11(Some("0"), true));
	}

	#[test]
	fn cursor_is_cropped_and_alpha_blended() {
		let mut rgb = vec![100; 2 * 2 * 3];
		let cursor = GetCursorImageReply {
			x: 1,
			y: 1,
			width: 3,
			height: 1,
			xhot: 1,
			yhot: 0,
			cursor_image: vec![0, 0x8080_0000, 0xff00_00ff],
			..Default::default()
		};
		blend_cursor(&mut rgb, RGB, 2, 2, (1, 0), &cursor);
		assert_eq!(&rgb[..3], &[100; 3]);
		assert_eq!(&rgb[6..9], &[178, 50, 50]);
		assert_eq!(&rgb[9..12], &[0, 0, 255]);
	}

	#[test]
	fn the_direct_bgrx_conversion_matches_the_general_one() {
		let format = PixelFormat {
			byte_order: ImageOrder::LSB_FIRST,
			bits_per_pixel: 32,
			scanline_pad: 32,
			red_mask: 0xff_0000,
			green_mask: 0x00_ff00,
			blue_mask: 0x00_00ff,
		};
		let size = crate::Size::new(4, 4);
		let data: Vec<u8> = (0..4 * 4 * 4).map(|i| (i * 7 % 251) as u8).collect();
		let cursor = (
			GetCursorImageReply {
				x: 1,
				y: 1,
				width: 2,
				height: 1,
				cursor_image: vec![0x8080_2010, 0xff00_00ff],
				..Default::default()
			},
			(0, 0),
		);

		let mut rgb = Vec::new();
		format.rgb(&data, 4, 4, &mut rgb).unwrap();
		blend_cursor(&mut rgb, RGB, 4, 4, cursor.1, &cursor.0);
		let general = I420::from_rgb(&rgb, size).unwrap();
		let direct = format
			.picture(&mut data.clone(), size, Some(&cursor), &mut Vec::new())
			.unwrap();
		assert_eq!(direct.data(), general.data());
		assert_eq!(direct.color(), general.color());
	}

	#[test]
	fn wm_class_reports_the_application_class() {
		assert_eq!(wm_class("navigator\0Firefox\0"), "Firefox");
		assert_eq!(wm_class("xterm\0"), "xterm");
		assert_eq!(wm_class(""), "");
	}

	#[test]
	fn rgb_decodes_sixteen_bit_true_color() {
		let format = PixelFormat {
			byte_order: ImageOrder::LSB_FIRST,
			bits_per_pixel: 16,
			scanline_pad: 32,
			red_mask: 0xf800,
			green_mask: 0x07e0,
			blue_mask: 0x001f,
		};
		let mut rgb = Vec::new();
		format.rgb(&[0x00, 0xf8, 0xe0, 0x07], 2, 1, &mut rgb).unwrap();
		assert_eq!(rgb, [255, 0, 0, 0, 255, 0]);
	}
	fn configure(window: XWindow, width: u16, height: u16) -> Event {
		Event::ConfigureNotify(x11rb::protocol::xproto::ConfigureNotifyEvent {
			event: window,
			window,
			width,
			height,
			..Default::default()
		})
	}

	#[test]
	fn window_events_update_geometry_without_reviving_a_destroyed_source() {
		let mut observed = Observed::Size(640, 480);
		assert!(!observed.event(&configure(7, 801, 603), 7));
		assert_eq!(observed, Observed::Size(800, 602));
		observed.event(&configure(8, 320, 240), 7);
		assert_eq!(observed, Observed::Size(800, 602));
		observed.event(
			&Event::DestroyNotify(DestroyNotifyEvent {
				window: 7,
				..Default::default()
			}),
			7,
		);
		observed.event(&configure(7, 640, 480), 7);
		assert_eq!(observed, Observed::Destroyed);
	}

	#[test]
	fn a_window_resize_settles_without_another_event() {
		let now = Instant::now();
		let mut observed = Observed::Size(640, 480);
		let mut settle = Settle::new(observed);
		observed.event(&configure(7, 800, 600), 7);
		assert_eq!(settle.observe(&observed, now), Settled::Waiting);
		assert_eq!(
			settle.observe(&observed, now.saturating_add(super::super::settle::HOLD)),
			Settled::Changed
		);
		observed.event(&configure(7, 640, 480), 7);
		assert_eq!(settle.observe(&observed, now), Settled::Open);
	}

	#[test]
	fn only_layout_events_invalidate_the_monitor_snapshot() {
		let screen = Event::RandrScreenChangeNotify(Default::default());
		let resource = Event::RandrNotify(randr::NotifyEvent {
			response_type: 0,
			sequence: 0,
			sub_code: randr::Notify::RESOURCE_CHANGE,
			u: randr::ResourceChange::default().into(),
		});
		let mut display = Observed::Monitor(true);
		assert!(!display.event(&Event::Unknown(Vec::new()), 1));
		assert!(!display.event(&configure(2, 1280, 720), 1));
		assert!(display.event(&configure(1, 1280, 720), 1));
		assert!(display.event(&screen, 1));
		assert!(display.event(&resource, 1));
		assert_eq!(display, Observed::Monitor(true));
		let mut window = Observed::Size(640, 480);
		assert!(!window.event(&screen, 2));
		assert!(!window.event(&resource, 2));
	}

	fn bgra() -> PixelFormat {
		PixelFormat {
			byte_order: ImageOrder::LSB_FIRST,
			bits_per_pixel: 32,
			scanline_pad: 32,
			red_mask: 0xff0000,
			green_mask: 0xff00,
			blue_mask: 0xff,
		}
	}

	#[test]
	fn rgb_reuses_storage_and_overwrites_the_previous_frame() {
		let format = bgra();
		let mut rgb = Vec::new();
		format.rgb(&[0, 0, 255, 0, 0, 255, 0, 0], 2, 1, &mut rgb).unwrap();
		assert_eq!(rgb, [255, 0, 0, 0, 255, 0]);
		let ptr = rgb.as_ptr();
		let capacity = rgb.capacity();
		format.rgb(&[255, 0, 0, 0, 255, 255, 255, 0], 2, 1, &mut rgb).unwrap();
		assert_eq!(rgb, [0, 0, 255, 255, 255, 255]);
		assert_eq!(rgb.as_ptr(), ptr);
		assert_eq!(rgb.capacity(), capacity);
	}

	#[test]
	fn rgb_handles_row_padding_and_big_endian_pixels() {
		let mut format = bgra();
		format.byte_order = ImageOrder::MSB_FIRST;
		format.bits_per_pixel = 24;
		let mut rgb = Vec::new();
		assert_eq!(format.required_len(1, 2).unwrap(), 8);
		format.rgb(&[255, 0, 0, 99, 0, 255, 0, 99], 1, 2, &mut rgb).unwrap();
		assert_eq!(rgb, [255, 0, 0, 0, 255, 0]);
		assert!(format.rgb(&[0; 7], 1, 2, &mut rgb).is_err());
		assert!(format.required_len(0, 1).is_err());
		format.scanline_pad = 0;
		assert!(format.required_len(1, 1).is_err());
	}

	// The tests below need a local X server with no compositor and no window
	// manager, such as a rootful Xwayland inside a headless compositor:
	// `DISPLAY=:97 cargo test --features capture x11_server -- --ignored`.

	/// Map a borderless 320x240 window of one color at the top left corner.
	fn solid_window(drawing: &RustConnection, screen: usize, color: u32) -> XWindow {
		use x11rb::protocol::xproto::{CreateWindowAux, WindowClass};

		let screen = &drawing.setup().roots[screen];
		let window = drawing.generate_id().unwrap();
		drawing
			.create_window(
				screen.root_depth,
				window,
				screen.root,
				0,
				0,
				320,
				240,
				0,
				WindowClass::INPUT_OUTPUT,
				screen.root_visual,
				&CreateWindowAux::new().override_redirect(1).background_pixel(color),
			)
			.unwrap()
			.check()
			.unwrap();
		drawing.map_window(window).unwrap().check().unwrap();
		window
	}

	#[test]
	#[ignore = "needs a local X server without a compositor"]
	fn x11_server_reads_a_covered_and_partly_offscreen_window() {
		use x11rb::protocol::xproto::ConfigureWindowAux;

		let (drawing, screen) = connect().unwrap();
		let window = solid_window(&drawing, screen, 0xff_0000);
		let cover = solid_window(&drawing, screen, 0x00_00ff);
		let config = Config {
			cursor: crate::capture::Cursor::Hidden,
			..Default::default()
		};
		let mut capture = Capture::open(&config, Target::Window(window as usize)).unwrap();
		let mut socket = Capture::open(&config, Target::Window(window as usize)).unwrap();
		drop(socket.shm.take());
		let red = I420::from_rgb(&[255, 0, 0].repeat(320 * 240), crate::Size::new(320, 240)).unwrap();

		for x in [0, -100] {
			drawing
				.configure_window(window, &ConfigureWindowAux::new().x(x))
				.unwrap()
				.check()
				.unwrap();
			drawing.clear_area(false, window, 0, 0, 0, 0).unwrap().check().unwrap();
			for capture in [&mut capture, &mut socket] {
				let (_, frame) = measure_capture(capture);
				assert!(frame.data() == red.data(), "not the window's own pixels at x={x}");
			}
		}
		// A map gives the window new storage; reads must follow it.
		drawing.unmap_window(window).unwrap().check().unwrap();
		drawing
			.change_window_attributes(window, &ChangeWindowAttributesAux::new().background_pixel(0x00_ff00))
			.unwrap()
			.check()
			.unwrap();
		drawing.map_window(window).unwrap().check().unwrap();
		drawing.clear_area(false, window, 0, 0, 0, 0).unwrap().check().unwrap();
		let green = I420::from_rgb(&[0, 255, 0].repeat(320 * 240), crate::Size::new(320, 240)).unwrap();
		let (_, frame) = measure_capture(&mut capture);
		assert!(frame.data() == green.data(), "stale pixels after a remap");
		for window in [window, cover] {
			drawing.destroy_window(window).unwrap().check().unwrap();
		}
	}

	/// The pointer is left where the server has it; the windows go to it.
	#[test]
	#[ignore = "needs a local X server without a compositor"]
	fn x11_server_draws_the_cursor_only_over_the_captured_window() {
		use x11rb::protocol::xproto::{ConfigureWindowAux, StackMode};

		let (drawing, screen) = connect().unwrap();
		let root = drawing.setup().roots[screen].root;
		let pointer = drawing.query_pointer(root).unwrap().reply().unwrap();
		let under = ConfigureWindowAux::new()
			.x(i32::from(pointer.root_x) - 160)
			.y(i32::from(pointer.root_y) - 120);
		let window = solid_window(&drawing, screen, 0xff_0000);
		let cover = solid_window(&drawing, screen, 0x00_00ff);
		drawing.unmap_window(cover).unwrap().check().unwrap();
		for target in [window, cover] {
			drawing.configure_window(target, &under).unwrap().check().unwrap();
		}
		let mut capture = Capture::open(&Config::default(), Target::Window(window as usize)).unwrap();
		drawing.clear_area(false, window, 0, 0, 0, 0).unwrap().check().unwrap();
		let red = I420::from_rgb(&[255, 0, 0].repeat(320 * 240), crate::Size::new(320, 240)).unwrap();

		let (_, frame) = measure_capture(&mut capture);
		assert!(frame.data() != red.data(), "no cursor over the captured window");

		drawing.map_window(cover).unwrap().check().unwrap();
		drawing
			.configure_window(cover, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))
			.unwrap()
			.check()
			.unwrap();
		let (_, frame) = measure_capture(&mut capture);
		assert!(frame.data() == red.data(), "the cursor over another window was drawn");

		let mut times: Vec<_> = (0..201)
			.map(|_| {
				let start = std::time::Instant::now();
				capture.pointer_over();
				start.elapsed()
			})
			.collect();
		times.sort_unstable();
		println!("POINTER median {:?}", times[100]);
		for window in [window, cover] {
			drawing.destroy_window(window).unwrap().check().unwrap();
		}
	}

	#[test]
	#[ignore = "needs a local X server without a compositor"]
	fn x11_server_survives_one_failed_read_not_two() {
		let (drawing, screen) = connect().unwrap();
		let window = solid_window(&drawing, screen, 0xff_0000);
		let mut capture = Capture::open(&Config::default(), Target::Window(window as usize)).unwrap();
		let mut read = |width| {
			(capture.width, capture.next) = (width, Instant::now());
			capture.read()
		};
		// Wider than the window: the server refuses the read, and nothing about
		// the source looks changed.
		for _ in 0..2 {
			assert!(matches!(read(400), Ok(pump::Read::Idle)));
			assert!(matches!(read(320), Ok(pump::Read::Frame(_))));
		}
		assert!(matches!(read(400), Ok(pump::Read::Idle)));
		assert!(read(400).is_err());
		drawing.destroy_window(window).unwrap().check().unwrap();
	}

	/// A game changing the resolution takes its output off for a moment. The
	/// reopen that lands there has to be tried again, unlike a first open.
	#[tokio::test]
	#[ignore = "needs a local X server without a compositor"]
	async fn x11_server_retries_a_monitor_that_dropped_out_for_a_moment() {
		let (drawing, screen) = connect().unwrap();
		let root = drawing.setup().roots[screen].root;
		drawing.randr_query_version(1, 5).unwrap().reply().unwrap();
		let name = intern(&drawing, b"TEST-1").unwrap();
		let add = || {
			let monitor = randr::MonitorInfo {
				name,
				width: 320,
				height: 240,
				..Default::default()
			};
			drawing.randr_set_monitor(root, monitor).unwrap().check().unwrap();
		};
		let refusal = async |id: &str| match open_display(&Config::default(), Some(id)).await {
			Ok(_) => panic!("{id} opened"),
			Err(error) => error,
		};

		add();
		let mut stream = open_display(&Config::default(), Some("x11:TEST-1")).await.unwrap();
		stream.read().await.unwrap().expect("a first frame");
		drawing.randr_delete_monitor(root, name).unwrap().check().unwrap();
		tokio::time::timeout(Duration::from_secs(5), async {
			while stream.read().await.unwrap().is_some() {}
		})
		.await
		.expect("the capture did not end for a reopen");
		drop(stream);

		for _ in 0..2 {
			let error = refusal("x11:TEST-1").await;
			assert!(!matches!(error, Error::SourceUnavailable(_)), "given up on: {error}");
			assert!(error.to_string().contains("no X11 display named"), "{error}");
		}
		assert!(matches!(refusal("x11:TEST-2").await, Error::SourceUnavailable(_)));
		add();
		drop(open_display(&Config::default(), Some("x11:TEST-1")).await.unwrap());
		drawing.randr_delete_monitor(root, name).unwrap().check().unwrap();
		// Opened again and dropped by the caller: the next refusal is a first open's.
		assert!(matches!(refusal("x11:TEST-1").await, Error::SourceUnavailable(_)));
	}

	#[tokio::test]
	#[ignore = "needs a local X server without a compositor"]
	async fn x11_server_repeats_a_minimized_window() {
		let (drawing, screen) = connect().unwrap();
		let window = solid_window(&drawing, screen, 0xff_0000);
		let mut stream = open(&Config::default(), Target::Window(window as usize)).await.unwrap();
		stream.read().await.unwrap().expect("a first frame");
		drawing.unmap_window(window).unwrap().check().unwrap();
		// Past the frames that were already on their way.
		for _ in 0..4 {
			tokio::time::timeout(Duration::from_secs(2), stream.read())
				.await
				.expect("no frame from a minimized window")
				.unwrap()
				.expect("the stream ended");
		}
		drawing.destroy_window(window).unwrap().check().unwrap();
	}

	#[tokio::test]
	#[ignore = "needs a local X server without a compositor"]
	async fn x11_server_opens_a_display_by_its_name_only() {
		for display in displays().unwrap() {
			assert_eq!(display.id, format!("x11:{}", display.name));
			open_display(&Config::default(), Some(&display.id)).await.unwrap();
		}
		assert!(matches!(
			open_display(&Config::default(), Some("x11:GONE-1")).await,
			Err(Error::SourceUnavailable(_))
		));
	}

	// The display must be a dedicated local server with a >=1920x1080 screen.
	// Xvfb exercises the actual protocol and shared segment, not GPU capture.
	#[test]
	#[ignore = "local X11 capture benchmark; run with just rs x11-bench (also run nightly)"]
	fn x11_capture_workload() {
		use x11rb::protocol::xproto::{CreateGCAux, CreateWindowAux, Rectangle, WindowClass};

		const WARMUP: usize = 8;
		const SAMPLES: usize = 41;
		let (drawing, screen) = connect().expect("a dedicated local X11 display is required");
		let screen = &drawing.setup().roots[screen];
		assert!(
			screen.width_in_pixels >= 1920 && screen.height_in_pixels >= 1080,
			"the X11 benchmark needs a screen of at least 1920x1080"
		);
		let config = Config {
			cursor: crate::capture::Cursor::Hidden,
			..Default::default()
		};
		for (width, height) in [(640u16, 480u16), (1280, 720), (1920, 1080)] {
			let window = drawing.generate_id().unwrap();
			drawing
				.create_window(
					screen.root_depth,
					window,
					screen.root,
					0,
					0,
					width,
					height,
					0,
					WindowClass::INPUT_OUTPUT,
					screen.root_visual,
					&CreateWindowAux::new().override_redirect(1).background_pixel(0),
				)
				.unwrap()
				.check()
				.unwrap();
			drawing.map_window(window).unwrap().check().unwrap();
			let mut shared = Capture::open(&config, Target::Window(window as usize)).unwrap();
			assert!(
				shared.shm.is_some(),
				"the benchmark requires active MIT-SHM, not fallback"
			);
			let mut socket = Capture::open(&config, Target::Window(window as usize)).unwrap();
			// Select the existing production fallback on the same server and drawable.
			drop(socket.shm.take());
			let black = drawing.generate_id().unwrap();
			let white = drawing.generate_id().unwrap();
			drawing
				.create_gc(black, window, &CreateGCAux::new().foreground(0))
				.unwrap()
				.check()
				.unwrap();
			drawing
				.create_gc(
					white,
					window,
					&CreateGCAux::new()
						.foreground(shared.format.red_mask | shared.format.green_mask | shared.format.blue_mask),
				)
				.unwrap()
				.check()
				.unwrap();
			let expected: Vec<_> = [false, true]
				.into_iter()
				.map(|inverted| {
					let rgb: Vec<_> = (0..height)
						.flat_map(|_| (0..width).flat_map(|x| [if (x < width / 2) ^ inverted { 0 } else { 255 }; 3]))
						.collect();
					let frame = I420::from_rgb(&rgb, crate::Size::new(width.into(), height.into())).unwrap();
					(rgb, frame)
				})
				.collect();
			for mode in ["static", "dynamic"] {
				let mut shared_times = Vec::with_capacity(SAMPLES);
				let mut socket_times = Vec::with_capacity(SAMPLES);
				for sample in 0..WARMUP + SAMPLES {
					let inverted = mode == "dynamic" && !sample.is_multiple_of(2);
					// Drawing and its server round-trip are outside both measured reads.
					// Static samples leave the drawable untouched after the first draw.
					if sample == 0 || mode == "dynamic" {
						for (x, gc) in [
							(0, if inverted { white } else { black }),
							(width / 2, if inverted { black } else { white }),
						] {
							drawing
								.poly_fill_rectangle(
									window,
									gc,
									&[Rectangle {
										x: x as i16,
										y: 0,
										width: width / 2,
										height,
									}],
								)
								.unwrap();
						}
						drawing.get_input_focus().unwrap().reply().unwrap();
					}
					let (shared_read, socket_read) = if sample.is_multiple_of(2) {
						(measure_capture(&mut shared), measure_capture(&mut socket))
					} else {
						let socket_read = measure_capture(&mut socket);
						(measure_capture(&mut shared), socket_read)
					};
					let (rgb, frame) = &expected[usize::from(inverted)];
					// The direct BGRX path fills no RGB buffer; the outputs below cover it.
					if !shared.format.is_bgra() {
						assert!(&shared.rgb == rgb, "SHM pixels differ from the drawn pattern");
						assert!(&socket.rgb == rgb, "GetImage pixels differ from the drawn pattern");
					}
					assert_eq!(shared_read.1.size(), frame.size());
					assert_eq!(socket_read.1.size(), frame.size());
					assert!(shared_read.1.data() == frame.data(), "SHM output differs");
					assert!(socket_read.1.data() == frame.data(), "GetImage output differs");
					if sample >= WARMUP {
						shared_times.push(shared_read.0.as_nanos());
						socket_times.push(socket_read.0.as_nanos());
					}
				}
				shared_times.sort_unstable();
				socket_times.sort_unstable();
				let shm = shared_times[SAMPLES / 2];
				let get_image = socket_times[SAMPLES / 2];
				// Keep the paired baseline instead of asserting a machine-specific time.
				println!(
					"X11_CAPTURE_BENCH {{\"width\":{width},\"height\":{height},\"mode\":\"{mode}\",\"samples\":{SAMPLES},\"shm_median_ns\":{shm},\"get_image_median_ns\":{get_image},\"shm_over_get_image\":{:.6}}}",
					shm as f64 / get_image as f64
				);
			}
			drop(shared);
			drop(socket);
			drawing.free_gc(black).unwrap().check().unwrap();
			drawing.free_gc(white).unwrap().check().unwrap();
			drawing.destroy_window(window).unwrap().check().unwrap();
		}
	}

	fn measure_capture(capture: &mut Capture) -> (Duration, I420) {
		// Bypass only frame-rate sleeping; geometry checks, transport, buffer reuse
		// and the conversion to I420 remain on the production Capture::read path.
		capture.next = Instant::now();
		let start = Instant::now();
		let result = capture.read().expect("X11 capture read failed");
		let elapsed = start.elapsed();
		let pump::Read::Frame(Surface::I420(frame)) = result else {
			panic!("the unchanged benchmark window must yield an I420 frame");
		};
		(elapsed, frame)
	}

	#[test]
	#[ignore = "conversion benchmark; run with just rs x11-rgb-bench"]
	fn x11_rgb_workload() {
		use std::hint::black_box;
		let format = bgra();
		for (width, height) in [(640, 480), (1280, 720), (1920, 1080)] {
			let data = [0x12, 0x34, 0x56, 0].repeat(width * height);
			let mut rgb = Vec::new();
			format.rgb(&data, width as u32, height as u32, &mut rgb).unwrap();
			let expected = rgb.clone();
			for reuse in [false, true] {
				let start = Instant::now();
				for _ in 0..32 {
					if !reuse {
						rgb = Vec::new();
					}
					format
						.rgb(black_box(&data), width as u32, height as u32, &mut rgb)
						.unwrap();
					black_box(&rgb);
				}
				let elapsed = start.elapsed();
				assert_eq!(rgb, expected);
				eprintln!("X11 RGB {width}x{height}, reuse={reuse}: 32 frames in {elapsed:?}");
			}
		}
	}
}
