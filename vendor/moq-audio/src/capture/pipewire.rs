//! System and per-application audio on Linux, through PipeWire.
//!
//! Both record through one capture stream of our own.
//!
//! System audio is linked by hand like an application's, to every playback
//! stream except those of this process and of other processes running our
//! executable. Upstream linked the capture to the default output's monitor,
//! which includes what this process plays, so a viewer on the same machine fed
//! the broadcast back into itself.
// shortcut: forked for MKV Live, the sink's volume and mute no longer apply and a stream with no readable owner is included, redo the fork when bumping iroh-live.
//!
//! An application has no node to target: each stream it opens is a playback
//! node of its own, linked to whichever sink the session manager picked. So
//! this links each of those nodes' output ports into the capture stream
//! itself, and PipeWire mixes everything linked to one port. Every running copy
//! of the application counts, so several copies are mixed together. A registry
//! listener links each stream the application opens later and forgets those it
//! closes. A pidfd on one of its processes wakes the loop when that one exits,
//! and the loop watches another, ending the capture once none remain. Our stream asks for a driver and to
//! process while nothing is linked, so it delivers silence rather than stalling
//! while the application plays nothing.
//!
//! A dedicated thread runs the PipeWire main loop and forwards each buffer
//! over the bounded channel the other loopback backends use. Dropping the
//! capture quits the loop and joins the thread.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::os::fd::{FromRawFd, OwnedFd};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use moq_net::clock::Instant;
use pipewire as pw;
use pw::spa;
use tokio::sync::oneshot;

use super::linux::{self, Application, Client, Side};
use super::{App, Layout, Samples, channel};
use crate::Error;

/// The rate asked of PipeWire when the caller doesn't pin one, matching the
/// macOS and Windows defaults. PipeWire resamples from the graph's rate.
const DEFAULT_SAMPLE_RATE: u32 = 48_000;

/// How long `open` waits for the first buffer. A stream nothing drives, such
/// as system audio with no session manager to link it, never delivers one.
const FIRST_BUFFER_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a listing waits for the daemon to answer.
const QUERY_TIMEOUT: Duration = Duration::from_secs(3);

/// The channels the capture stream asks for, in the order [`convert`] reads
/// them: the front pair, then the centre and surrounds it mixes down into that
/// pair, since a link cannot carry a gain.
// shortcut: counts on the session manager giving our stream a port for each of these; with only FL and FR ports the centre and surrounds would go unheard, link them to the pair again if such a setup shows up.
const CHANNELS: [(u32, &str); 8] = [
	(spa::sys::SPA_AUDIO_CHANNEL_FL, "FL"),
	(spa::sys::SPA_AUDIO_CHANNEL_FR, "FR"),
	(spa::sys::SPA_AUDIO_CHANNEL_FC, "FC"),
	(spa::sys::SPA_AUDIO_CHANNEL_RL, "RL"),
	(spa::sys::SPA_AUDIO_CHANNEL_RR, "RR"),
	(spa::sys::SPA_AUDIO_CHANNEL_SL, "SL"),
	(spa::sys::SPA_AUDIO_CHANNEL_SR, "SR"),
	(spa::sys::SPA_AUDIO_CHANNEL_RC, "RC"),
];

/// Whether a playback port of channel `source` links to our input of channel
/// `input`. `lone` is whether it is the only output port of its node.
fn feeds(source: &str, lone: bool, input: &str) -> bool {
	match source {
		// A lone centre or first aux is a mono program, which keeps its level on the pair.
		"FC" | "AUX0" if lone => matches!(input, "FL" | "FR"),
		// Each to an input of its own, to be mixed down at less than full gain.
		"FC" | "RL" | "RR" | "SL" | "SR" | "RC" => source == input,
		_ => match linux::side(source) {
			Some(Side::Both) => matches!(input, "FL" | "FR"),
			Some(Side::Left) => input == "FL",
			Some(Side::Right) => input == "FR",
			None => false,
		},
	}
}

/// Whose audio a capture records.
#[derive(Clone, Debug)]
pub(super) enum Target {
	/// Every playback stream except those of this process and our executable.
	System,
	/// One application, by the identity [`apps`] reports.
	App(String),
}

/// One buffer from the capture stream.
struct Packet {
	samples: Vec<f32>,
	captured: Instant,
}

/// The handoff from the loop thread to [`Capture::read`]. A buffer is one
/// quantum, which any program can force down to 32 frames (0.7 ms), so past the
/// usual number of buffers the queue still takes more until it holds 80 ms.
fn queue(layout: Layout) -> (channel::Sender<Packet>, channel::Receiver<Packet>) {
	let per_second = u64::from(layout.sample_rate) * u64::from(layout.channels);
	// Room for 80 ms even of 4-frame buffers at 48 kHz.
	channel::bounded_by(1024, per_second * 80 / 1000)
}

/// An open PipeWire capture, read buffer-by-buffer via [`read`](Self::read).
pub(crate) struct Capture {
	rx: channel::Receiver<Packet>,
	/// The first buffer, awaited during `open` to prove something drives the stream.
	pending: Option<Packet>,
	layout: Layout,
	/// Why the loop ended, read once the channel closes.
	failure: Arc<Mutex<Option<Error>>>,
	_worker: Worker,
}

impl Capture {
	/// Start capturing `target`, failing here when the application is not
	/// running or PipeWire delivers nothing.
	pub(super) async fn open(target: Target, sample_rate: Option<u32>, channels: Option<u32>) -> Result<Self, Error> {
		let channels = match channels.unwrap_or(super::LOOPBACK_CHANNELS) {
			channels @ (1 | 2) => channels,
			other => {
				return Err(Error::Unsupported(format!(
					"PipeWire system and application audio captures 1 or 2 channels, not {other}"
				)));
			}
		};
		let sample_rate = sample_rate.unwrap_or(DEFAULT_SAMPLE_RATE);
		if sample_rate == 0 {
			return Err(Error::Unsupported("PipeWire audio capture at 0 Hz".into()));
		}
		let layout = Layout { sample_rate, channels };
		let source = match &target {
			Target::System => Source::System,
			Target::App(id) => {
				let app = Application::new(id);
				// No process to look up, so ask who is playing: silence is not "running".
				if matches!(app, Application::Props(_)) && !linux::running(&app, &clients().await?) {
					return Err(Error::Device(format!("application {id:?}: program not running")));
				}
				let exit = match app.watched() {
					true => Some(
						watch(&app)?.ok_or_else(|| Error::Device(format!("application {id:?} is not running")))?,
					),
					false => None,
				};
				Source::App {
					id: id.clone(),
					app,
					exit,
				}
			}
		};

		let failure = Arc::new(Mutex::new(None));
		let (tx, mut rx) = queue(layout);
		let (quit_tx, quit_rx) = pw::channel::channel::<()>();
		let thread = {
			let failure = failure.clone();
			let target = target.clone();
			std::thread::Builder::new()
				.name("moq-audio-pipewire".into())
				.spawn(move || {
					// The loop holds one sender and this frame the other, which closes
					// the channel only once the failure is recorded, so a reader that
					// sees the end finds its cause.
					let tx = Rc::new(tx);
					if let Err(err) = run(source, layout, tx.clone(), quit_rx) {
						tracing::warn!(error = %err, ?target, "PipeWire audio capture ended");
						*failure.lock().unwrap() = Some(err);
					}
					drop(tx);
				})
				.map_err(|err| Error::Capture(format!("spawn PipeWire thread: {err}")))?
		};
		let worker = Worker {
			quit: quit_tx,
			thread: Some(thread),
		};

		let first = match kio::clock::timeout(FIRST_BUFFER_TIMEOUT, rx.recv()).await {
			Ok(Some(packet)) => packet,
			Ok(None) => {
				return Err(take(&failure)
					.unwrap_or_else(|| Error::Capture("PipeWire capture stopped before any samples".into())));
			}
			Err(_) => {
				return Err(Error::Capture(match target {
					Target::System => format!(
						"no system audio from PipeWire within {FIRST_BUFFER_TIMEOUT:?}: is a PipeWire daemon running?"
					),
					Target::App(_) => format!("no audio from PipeWire within {FIRST_BUFFER_TIMEOUT:?}"),
				}));
			}
		};

		tracing::info!(
			?target,
			sample_rate = layout.sample_rate,
			channels = layout.channels,
			"opened PipeWire audio capture"
		);

		Ok(Self {
			rx,
			pending: Some(first),
			layout,
			failure,
			_worker: worker,
		})
	}

	/// The PCM layout PipeWire converts to.
	pub(super) fn layout(&self) -> Layout {
		self.layout
	}

	/// Await the next buffer, `None` once the stream stops, or the error that
	/// stopped it. Cancel-safe: drop the future to stop reading.
	pub(super) async fn read(&mut self) -> Result<Option<Samples>, Error> {
		if let Some(packet) = self.pending.take() {
			return Ok(Some(Samples::timed(packet.samples, false, 0, packet.captured)));
		}
		match self.rx.recv().await {
			Some(packet) => {
				let dropped = self.rx.gap();
				Ok(Some(Samples::timed(
					packet.samples,
					dropped.is_some(),
					dropped.unwrap_or(0),
					packet.captured,
				)))
			}
			None => match take(&self.failure) {
				Some(err) => Err(err),
				None => Ok(None),
			},
		}
	}
}

fn take(failure: &Mutex<Option<Error>>) -> Option<Error> {
	failure.lock().unwrap().take()
}

/// Quits the PipeWire loop and joins its thread on drop. The loop answers the
/// quit at once, so the join does not wait on the daemon.
struct Worker {
	quit: pw::channel::Sender<()>,
	thread: Option<JoinHandle<()>>,
}

impl Drop for Worker {
	fn drop(&mut self) {
		let _ = self.quit.send(());
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

/// A pidfd for one running process of `app`, readable once it exits, or `None`
/// when the application is not running. One is enough: when it exits, the
/// loop looks for another, so the capture ends only with the last. A pidfd
/// does not see an `exec`, so a watched process that becomes another program
/// counts until it exits, though its new streams are not the application's.
fn watch(app: &Application) -> Result<Option<OwnedFd>, Error> {
	for pid in app.processes()? {
		match pidfd(pid) {
			// Checked after opening, in case the id went to another process.
			Ok(fd) if app.runs(pid) => return Ok(Some(fd)),
			// The process exited since the scan.
			Ok(_) => {}
			Err(_) if !app.runs(pid) => {}
			Err(err) => return Err(err),
		}
	}
	Ok(None)
}

/// A pidfd for `pid`, readable once the process exits.
fn pidfd(pid: u32) -> Result<OwnedFd, Error> {
	let pid = libc::pid_t::try_from(pid).map_err(|_| Error::Device(format!("process {pid} is not a Linux pid")))?;
	// SAFETY: pidfd_open takes a pid and flags and returns a new descriptor or -1.
	let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
	if fd < 0 {
		return Err(Error::Capture(format!(
			"pidfd_open for process {pid}: {}",
			std::io::Error::last_os_error()
		)));
	}
	let fd = i32::try_from(fd).map_err(|_| Error::Capture("pidfd_open returned an invalid descriptor".into()))?;
	// SAFETY: the syscall just returned this descriptor, and nothing else owns it.
	Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// What the loop thread captures, resolved before it starts.
enum Source {
	System,
	App {
		id: String,
		app: Application,
		/// Readable once one of its processes exits, `None` when it has none to watch.
		exit: Option<OwnedFd>,
	},
}

/// Why the main loop stopped running.
enum Stop {
	/// The capture was dropped.
	Quit,
	/// The watched process of the application exited, so look for another.
	Exited,
	/// The stream failed or was disconnected.
	Failed(Error),
}

/// Record why the loop stops. A quit or failure outranks an exit, which only
/// asks for another look at the application's processes.
fn halt(stop: &RefCell<Option<Stop>>, why: Stop) {
	let mut stop = stop.borrow_mut();
	if matches!(*stop, None | Some(Stop::Exited)) {
		*stop = Some(why);
	}
}

fn err(ctx: &str, e: impl std::fmt::Display) -> Error {
	Error::Capture(format!("{ctx}: {e}"))
}

/// The capture thread: connect, start the stream, and run until told to quit,
/// the stream fails, or the application exits.
fn run(
	source: Source,
	layout: Layout,
	tx: Rc<channel::Sender<Packet>>,
	quit: pw::channel::Receiver<()>,
) -> Result<(), Error> {
	pw::init();
	let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(|e| err("PipeWire main loop", e))?;
	let context = pw::context::ContextRc::new(&mainloop, None).map_err(|e| err("PipeWire context", e))?;
	let core = context.connect_rc(None).map_err(|e| err("connect to PipeWire", e))?;
	let stop: Rc<RefCell<Option<Stop>>> = Rc::default();

	let _quit = quit.attach(mainloop.loop_(), {
		let mainloop = mainloop.downgrade();
		let stop = stop.clone();
		move |()| {
			halt(&stop, Stop::Quit);
			if let Some(mainloop) = mainloop.upgrade() {
				mainloop.quit();
			}
		}
	});

	// A request racing an object's removal, such as binding a client that just
	// disconnected, fails without harming the stream. Losing the daemon fails
	// the stream itself, which ends the capture below.
	let _core = core
		.add_listener_local()
		.error(|id, _seq, res, message| tracing::debug!(id, res, message, "PipeWire request failed"))
		.register();

	let mut props = pw::properties::properties! {
		*pw::keys::MEDIA_TYPE => "Audio",
		*pw::keys::MEDIA_CATEGORY => "Capture",
		*pw::keys::MEDIA_ROLE => "Music",
		*pw::keys::NODE_NAME => "moq-audio-capture",
	};
	let flags = pw::stream::StreamFlags::MAP_BUFFERS;
	// Linked by hand below (system and application alike), so the session manager
	// must leave it alone, and it runs with nothing linked so silence is silence.
	props.insert(*pw::keys::NODE_AUTOCONNECT, "false");
	props.insert(*pw::keys::NODE_DONT_RECONNECT, "true");
	props.insert(*pw::keys::NODE_WANT_DRIVER, "true");
	props.insert(*pw::keys::NODE_ALWAYS_PROCESS, "true");
	let stream =
		pw::stream::StreamRc::new(core.clone(), "moq-audio-capture", props).map_err(|e| err("PipeWire stream", e))?;

	let _stream = stream
		.add_local_listener::<()>()
		.state_changed({
			let mainloop = mainloop.downgrade();
			let stop = stop.clone();
			move |_, _, _, state| {
				let ended = match state {
					pw::stream::StreamState::Error(message) => err("PipeWire stream failed", message),
					pw::stream::StreamState::Unconnected => Error::Capture("PipeWire disconnected the capture".into()),
					_ => return,
				};
				halt(&stop, Stop::Failed(ended));
				if let Some(mainloop) = mainloop.upgrade() {
					mainloop.quit();
				}
			}
		})
		.process(move |stream, _| {
			let Some(mut buffer) = stream.dequeue_buffer() else {
				return;
			};
			let Some(data) = buffer.datas_mut().first_mut() else {
				return;
			};
			let chunk = data.chunk();
			let (offset, size) = (chunk.offset() as usize, chunk.size() as usize);
			let Some(bytes) = data
				.data()
				.and_then(|bytes| bytes.get(offset..offset.checked_add(size)?))
			else {
				return;
			};
			let samples = convert(bytes, layout.channels);
			if samples.is_empty() {
				return;
			}
			let frames = samples.len() as u64 / u64::from(layout.channels);
			let duration = Duration::from_nanos(frames * 1_000_000_000 / u64::from(layout.sample_rate));
			// The buffer holds the quantum that just ended.
			let now = Instant::now();
			let captured = now.checked_sub(duration).unwrap_or(now);
			let count = samples.len() as u64;
			tx.push(Packet { samples, captured }, count);
		})
		.register()
		.map_err(|e| err("PipeWire stream listener", e))?;

	let format = format(layout.sample_rate, &CHANNELS.map(|(position, _)| position))?;
	let mut params = [spa::pod::Pod::from_bytes(&format).ok_or_else(|| Error::Capture("audio format pod".into()))?];
	stream
		.connect(spa::utils::Direction::Input, None, flags, &mut params)
		.map_err(|e| err("connect PipeWire stream", e))?;

	// The streams are followed through the registry, and for an application the
	// exit of its last process ends the capture. A `prop:` one has no process to
	// watch, and its clients may come and go between sounds, so it runs on.
	let registry = core.get_registry_rc().map_err(|e| err("PipeWire registry", e))?;
	let (follow, app, mut exit) = match source {
		Source::System => (
			Follow::new("system".into(), None, core.clone(), registry.clone(), stream.clone()),
			None,
			None,
		),
		Source::App { id, app, exit } => {
			let follow = Follow::new(
				id.clone(),
				Some(app.clone()),
				core.clone(),
				registry.clone(),
				stream.clone(),
			);
			(follow, Some((id, app)), exit)
		}
	};
	let _registry = follow.listen(&registry);

	let loop_ = mainloop.loop_();
	let ended = loop {
		// Watched only for this run: a source can't be dropped from its own
		// callback, so the loop stops and another process is looked up.
		let _watch = exit.take().map(|fd| {
			let mainloop = mainloop.downgrade();
			let stop = stop.clone();
			loop_.add_io(fd, spa::support::system::IoFlags::IN, move |_: &mut OwnedFd| {
				halt(&stop, Stop::Exited);
				if let Some(mainloop) = mainloop.upgrade() {
					mainloop.quit();
				}
			})
		});
		mainloop.run();
		// Read why the loop stopped before tearing down, which reports our own
		// disconnect as a state change.
		match stop.borrow_mut().take() {
			Some(Stop::Exited) => {}
			Some(Stop::Quit) | None => break None,
			Some(Stop::Failed(err)) => break Some(err),
		}
		let Some((id, app)) = &app else { break None };
		match watch(app) {
			Ok(Some(fd)) => exit = Some(fd),
			Ok(None) => break Some(Error::Capture(format!("application {id:?} exited"))),
			Err(err) => break Some(err),
		}
	};
	let _ = stream.disconnect();
	drop(follow);
	match ended {
		Some(err) => Err(err),
		None => Ok(()),
	}
}

/// An `f32` format of `positions` at `rate`; the capture stream asks for that
/// of [`CHANNELS`], and PipeWire converts whatever it links into it.
fn format(rate: u32, positions: &[u32]) -> Result<Vec<u8>, Error> {
	let mut info = spa::param::audio::AudioInfoRaw::new();
	info.set_format(spa::param::audio::AudioFormat::F32LE);
	info.set_rate(rate);
	info.set_channels(positions.len() as u32);
	let mut position = [0; spa::param::audio::MAX_CHANNELS];
	position[..positions.len()].copy_from_slice(positions);
	info.set_position(position);
	let object = spa::pod::Object {
		type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
		id: spa::param::ParamType::EnumFormat.as_raw(),
		properties: info.into(),
	};
	spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &spa::pod::Value::Object(object))
		.map(|(cursor, _)| cursor.into_inner())
		.map_err(|e| err("serialize the audio format", format!("{e:?}")))
}

/// Interleaved little-endian `f32` bytes of [`CHANNELS`] as samples of
/// `channels`, mixed down as PipeWire does by default: the front pair as it is,
/// the centre and surrounds at 0.7071. The LFE is never asked for. A mono
/// capture folds the pair here, since linking both sides into one port would
/// sum them.
fn convert(bytes: &[u8], channels: u32) -> Vec<f32> {
	const GAIN: f32 = std::f32::consts::FRAC_1_SQRT_2;
	let (samples, _) = bytes.as_chunks::<4>();
	let (frames, _) = samples.as_chunks::<{ CHANNELS.len() }>();
	let stereo = frames.iter().map(|frame| {
		let [fl, fr, fc, rl, rr, sl, sr, rc] = frame.map(f32::from_le_bytes);
		let middle = fc + rc;
		[fl + GAIN * (middle + rl + sl), fr + GAIN * (middle + rr + sr)]
	});
	match channels {
		1 => stereo.map(|[left, right]| (left + right) * 0.5).collect(),
		_ => stereo.flatten().collect(),
	}
}

/// A playback stream's output port, or one of our capture stream's inputs.
#[derive(Clone, Debug)]
struct Port {
	node: u32,
	output: bool,
	channel: String,
}

/// Links every playback stream of one application (or, with no application,
/// every stream but ours) into the capture stream, as those streams come and go. All on the loop thread.
struct Follow {
	inner: Rc<RefCell<Graph>>,
}

/// What the registry has said so far.
struct Graph {
	id: String,
	/// `None` follows every playback stream except this process's own.
	app: Option<Application>,
	core: pw::core::CoreRc,
	registry: pw::registry::RegistryRc,
	stream: pw::stream::StreamRc,
	/// Playback stream nodes, by id, with the client that opened each.
	nodes: HashMap<u32, u32>,
	/// Playback stream nodes bound to read their link group, by id. Only system
	/// capture binds them, and each joins `nodes` once its info allows it.
	/// The listener comes first, so it unhooks while its proxy is alive.
	probes: HashMap<u32, (pw::node::NodeListener, pw::node::Node)>,
	/// Clients bound to read their owner, by id, and whether the application
	/// owns each. `false` until the info arrives.
	clients: HashMap<u32, (bool, pw::client::ClientListener, pw::client::Client)>,
	ports: HashMap<u32, Port>,
	/// The links we made, by output and input port.
	links: HashMap<(u32, u32), pw::link::Link>,
	/// The ports of each of our links the registry has announced, by link id, so
	/// a link the daemon destroys (as the link factory does one that fails) is
	/// forgotten and made again on a later graph event.
	link_ids: HashMap<u32, (u32, u32)>,
	/// Nodes already logged as followed, so each is logged once.
	followed: HashSet<u32>,
}

impl Follow {
	fn new(
		id: String,
		app: Option<Application>,
		core: pw::core::CoreRc,
		registry: pw::registry::RegistryRc,
		stream: pw::stream::StreamRc,
	) -> Self {
		Self {
			inner: Rc::new(RefCell::new(Graph {
				id,
				app,
				core,
				registry,
				stream,
				nodes: HashMap::new(),
				probes: HashMap::new(),
				clients: HashMap::new(),
				ports: HashMap::new(),
				links: HashMap::new(),
				link_ids: HashMap::new(),
				followed: HashSet::new(),
			})),
		}
	}

	fn listen(&self, registry: &pw::registry::RegistryRc) -> pw::registry::Listener {
		let added = Rc::downgrade(&self.inner);
		let removed = Rc::downgrade(&self.inner);
		registry
			.add_listener_local()
			.global(move |global| {
				let Some(graph) = added.upgrade() else { return };
				Graph::added(&graph, global);
			})
			.global_remove(move |id| {
				let Some(graph) = removed.upgrade() else { return };
				graph.borrow_mut().removed(id);
			})
			.register()
	}
}

impl Graph {
	fn added(this: &Rc<RefCell<Self>>, global: &pw::registry::GlobalObject<&spa::utils::dict::DictRef>) {
		let Some(props) = global.props else { return };
		match global.type_ {
			pw::types::ObjectType::Node => {
				if props.get(*pw::keys::MEDIA_CLASS) != Some("Stream/Output/Audio") {
					return;
				}
				let Some(client) = props.get(*pw::keys::CLIENT_ID).and_then(|id| id.parse().ok()) else {
					return;
				};
				// The global carries only some of the properties, never `node.link-group`.
				if this.borrow().app.is_none() {
					return Self::bind_node(this, global, client);
				}
				this.borrow_mut().nodes.insert(global.id, client);
			}
			pw::types::ObjectType::Port => {
				let node = props.get(*pw::keys::NODE_ID).and_then(|id| id.parse().ok());
				let output = props.get(*pw::keys::PORT_DIRECTION).map(|direction| direction == "out");
				let channel = props.get(*pw::keys::AUDIO_CHANNEL);
				let (Some(node), Some(output), Some(channel)) = (node, output, channel) else {
					return;
				};
				let port = Port {
					node,
					output,
					channel: channel.to_string(),
				};
				this.borrow_mut().ports.insert(global.id, port);
			}
			pw::types::ObjectType::Client => Self::bind_client(this, global),
			pw::types::ObjectType::Link => {
				let port = |key| props.get(key).and_then(|id| id.parse().ok());
				let (Some(output), Some(input)) = (port(*pw::keys::LINK_OUTPUT_PORT), port(*pw::keys::LINK_INPUT_PORT))
				else {
					return;
				};
				let mut graph = this.borrow_mut();
				if graph.links.contains_key(&(output, input)) {
					graph.link_ids.insert(global.id, (output, input));
				}
				// A link changes nothing to relink.
				return;
			}
			_ => return,
		}
		this.borrow_mut().relink();
	}

	/// Bind a playback node and follow it if its full properties say it is mixable.
	fn bind_node(this: &Rc<RefCell<Self>>, global: &pw::registry::GlobalObject<&spa::utils::dict::DictRef>, client: u32) {
		let node: pw::node::Node = match this.borrow().registry.bind(global) {
			Ok(node) => node,
			Err(error) => {
				tracing::debug!(%error, id = global.id, "skipping a PipeWire node that would not bind");
				return;
			}
		};
		let id = global.id;
		let graph = Rc::downgrade(this);
		let listener = node
			.add_listener_local()
			.info(move |info| {
				// A later info without the properties changed sends none of them.
				if !info.change_mask().contains(pw::node::NodeChangeMask::PROPS) {
					return;
				}
				let Some(props) = info.props() else { return };
				let Some(graph) = graph.upgrade() else { return };
				let mut graph = graph.borrow_mut();
				if linux::mixable(graph.app.as_ref(), props.get("node.link-group")) {
					graph.nodes.insert(id, client);
					graph.relink();
				}
			})
			.register();
		this.borrow_mut().probes.insert(id, (listener, node));
	}

	/// Bind a client to read its full properties: only those name the process
	/// or Flatpak app behind it.
	fn bind_client(this: &Rc<RefCell<Self>>, global: &pw::registry::GlobalObject<&spa::utils::dict::DictRef>) {
		let client: pw::client::Client = match this.borrow().registry.bind(global) {
			Ok(client) => client,
			Err(error) => {
				tracing::debug!(%error, id = global.id, "skipping a PipeWire client that would not bind");
				return;
			}
		};
		let id = global.id;
		let graph = Rc::downgrade(this);
		let listener = client
			.add_listener_local()
			.info(move |info| {
				let Some(props) = info.props() else { return };
				let Some(graph) = graph.upgrade() else { return };
				// Read once: a process tree only changes by exits, which end its streams.
				let owner = Client::from_props(|key| props.get(key));
				let mut graph = graph.borrow_mut();
				let member = linux::captures_client(graph.app.as_ref(), owner.as_ref());
				if let Some(entry) = graph.clients.get_mut(&id) {
					entry.0 = member;
				}
				graph.relink();
			})
			.register();
		this.borrow_mut().clients.insert(id, (false, listener, client));
	}

	fn removed(&mut self, id: u32) {
		self.nodes.remove(&id);
		self.probes.remove(&id);
		self.clients.remove(&id);
		self.followed.remove(&id);
		// The daemon destroys a link before either of its ports.
		if let Some(link) = self.link_ids.remove(&id) {
			self.links.remove(&link);
		}
		if self.ports.remove(&id).is_some() {
			// PipeWire destroys a port's links with it.
			self.links.retain(|&(output, input), _| output != id && input != id);
		}
	}

	/// Whether playback node `node` is one we follow.
	fn member(&self, node: u32) -> bool {
		self.nodes
			.get(&node)
			.and_then(|client| self.clients.get(client))
			.is_some_and(|(member, ..)| *member)
	}

	/// Link every output port of a followed node to the matching inputs of ours.
	fn relink(&mut self) {
		let ours = self.stream.node_id();
		let inputs: Vec<(u32, String)> = self
			.ports
			.iter()
			.filter(|(_, port)| port.node == ours && !port.output)
			.map(|(&id, port)| (id, port.channel.clone()))
			.collect();
		if inputs.is_empty() {
			return;
		}

		let mut wanted = Vec::new();
		for (&id, port) in &self.ports {
			if !port.output || !self.member(port.node) {
				continue;
			}
			let lone = self
				.ports
				.values()
				.filter(|other| other.output && other.node == port.node)
				.count()
				== 1;
			for (input, channel) in &inputs {
				if feeds(&port.channel, lone, channel) {
					if !self.links.contains_key(&(id, *input)) {
						wanted.push((port.node, id, *input));
					}
				} else if self.links.remove(&(id, *input)).is_some() {
					// Ports arrive one by one: one taken for a lone one leaves the
					// other side once another shows up. Dropping the link destroys it.
					self.link_ids.retain(|_, link| *link != (id, *input));
				}
			}
		}

		for (node, output, input) in wanted {
			if self.followed.insert(node) {
				tracing::debug!(app = %self.id, node, "following a playback stream");
			}
			let props = pw::properties::properties! {
				*pw::keys::LINK_OUTPUT_NODE => node.to_string(),
				*pw::keys::LINK_OUTPUT_PORT => output.to_string(),
				*pw::keys::LINK_INPUT_NODE => ours.to_string(),
				*pw::keys::LINK_INPUT_PORT => input.to_string(),
				*pw::keys::OBJECT_LINGER => "false",
			};
			match self.core.create_object::<pw::link::Link>("link-factory", &props) {
				Ok(link) => {
					self.links.insert((output, input), link);
				}
				Err(error) => tracing::warn!(%error, app = %self.id, node, "could not link a playback stream"),
			}
		}
	}
}

/// List the applications with a playback stream open, each once however many
/// copies of it run. Loopbacks and filters (see [`linux::mixable`]) are not
/// applications.
pub(super) async fn apps() -> Result<Vec<App>, Error> {
	let owners = clients().await?;

	let mut apps: Vec<App> = Vec::new();
	for owner in owners {
		if owner.is_ours() {
			continue;
		}
		// A client nothing identifies (no readable executable, name or binary) is not capturable.
		let Some(id) = owner.identity() else { continue };
		if apps.iter().any(|app| app.id == id) {
			continue;
		}
		apps.push(App {
			name: owner.display_name(&id),
			id,
		});
	}
	apps.sort_by(|a, b| {
		a.name
			.to_lowercase()
			.cmp(&b.name.to_lowercase())
			.then_with(|| a.id.cmp(&b.id))
	});
	Ok(apps)
}

/// The clients of every playback stream but loopbacks and filters, read on a thread of their own.
async fn clients() -> Result<Vec<Client>, Error> {
	clients_of(None).await
}

/// [`clients`] of the daemon at `remote`, the default one when `None`.
async fn clients_of(remote: Option<String>) -> Result<Vec<Client>, Error> {
	let (tx, rx) = oneshot::channel();
	std::thread::Builder::new()
		.name("moq-audio-apps".into())
		.spawn(move || {
			let _ = tx.send(owners(remote));
		})
		.map_err(|err| Error::Capture(format!("spawn PipeWire thread: {err}")))?;
	// Bounded here too: connecting to a stuck daemon can block the thread, which is then left behind.
	kio::clock::timeout(QUERY_TIMEOUT, rx)
		.await
		.map_err(|_| unanswered())?
		.map_err(|_| Error::Capture("PipeWire listing thread exited".into()))?
}

fn unanswered() -> Error {
	Error::Capture(format!("PipeWire did not answer within {QUERY_TIMEOUT:?}"))
}

/// The owners of every playback stream node that is a program's own, read on a
/// fresh connection.
fn owners(remote: Option<String>) -> Result<Vec<Client>, Error> {
	pw::init();
	let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(|e| err("PipeWire main loop", e))?;
	let context = pw::context::ContextRc::new(&mainloop, None).map_err(|e| err("PipeWire context", e))?;
	let props = remote.map(|remote| pw::properties::properties! { "remote.name" => remote });
	let core = context.connect_rc(props).map_err(|e| err("connect to PipeWire", e))?;
	let registry = core.get_registry_rc().map_err(|e| err("PipeWire registry", e))?;

	// Every global first, then each stream and its client bound for their properties.
	// Each stream node with its client.
	let nodes: Rc<RefCell<Vec<(u32, u32)>>> = Rc::default();
	let clients: Rc<RefCell<HashMap<u32, Option<Client>>>> = Rc::default();
	let bound: Rc<RefCell<Vec<(pw::client::ClientListener, pw::client::Client)>>> = Rc::default();
	let globals: Rc<RefCell<Vec<pw::registry::GlobalObject<pw::properties::PropertiesBox>>>> = Rc::default();
	let _listener = registry
		.add_listener_local()
		.global({
			let globals = globals.clone();
			move |global| globals.borrow_mut().push(global.to_owned())
		})
		.register();
	roundtrip(&mainloop, &core)?;

	// The global never carries `node.link-group`, so each stream is bound to read it.
	let mixable: Rc<RefCell<HashSet<u32>>> = Rc::default();
	let mut probes = Vec::new();
	for global in globals.borrow().iter() {
		let Some(props) = &global.props else { continue };
		if global.type_ == pw::types::ObjectType::Node
			&& props.get(*pw::keys::MEDIA_CLASS) == Some("Stream/Output/Audio")
			&& let Some(client) = props.get(*pw::keys::CLIENT_ID).and_then(|id| id.parse().ok())
			&& let Ok(node) = registry.bind::<pw::node::Node, _>(global)
		{
			nodes.borrow_mut().push((global.id, client));
			let id = global.id;
			let listener = node
				.add_listener_local()
				.info({
					let mixable = mixable.clone();
					move |info| {
						let Some(props) = info.props() else { return };
						if linux::mixable(None, props.get("node.link-group")) {
							mixable.borrow_mut().insert(id);
						}
					}
				})
				.register();
			probes.push((listener, node));
		}
	}
	for global in globals.borrow().iter() {
		if global.type_ != pw::types::ObjectType::Client
			|| !nodes.borrow().iter().any(|&(_, client)| client == global.id)
		{
			continue;
		}
		let Ok(client) = registry.bind::<pw::client::Client, _>(global) else {
			continue;
		};
		let id = global.id;
		let listener = client
			.add_listener_local()
			.info({
				let clients = clients.clone();
				move |info| {
					let owner = info.props().and_then(|props| Client::from_props(|key| props.get(key)));
					clients.borrow_mut().insert(id, owner);
				}
			})
			.register();
		bound.borrow_mut().push((listener, client));
	}
	roundtrip(&mainloop, &core)?;

	let clients = clients.borrow();
	let mixable = mixable.borrow();
	Ok(nodes
		.borrow()
		.iter()
		.filter(|(node, _)| mixable.contains(node))
		.filter_map(|(_, client)| clients.get(client).cloned().flatten())
		.collect())
}

/// Run `mainloop` until the daemon has answered every request sent before this
/// one on `core`.
fn roundtrip(mainloop: &pw::main_loop::MainLoopRc, core: &pw::core::CoreRc) -> Result<(), Error> {
	let outcome: Rc<RefCell<Option<Result<(), Error>>>> = Rc::default();
	let pending = core.sync(0).map_err(|e| err("PipeWire sync", e))?;
	let _core = core
		.add_listener_local()
		.done({
			let outcome = outcome.clone();
			let mainloop = mainloop.downgrade();
			move |id, seq| {
				if id == pw::core::PW_ID_CORE && seq == pending {
					outcome.borrow_mut().get_or_insert(Ok(()));
					if let Some(mainloop) = mainloop.upgrade() {
						mainloop.quit();
					}
				}
			}
		})
		.error({
			let outcome = outcome.clone();
			let mainloop = mainloop.downgrade();
			move |id, _, _, message| {
				if id == pw::core::PW_ID_CORE {
					outcome.borrow_mut().get_or_insert(Err(err("PipeWire", message)));
					if let Some(mainloop) = mainloop.upgrade() {
						mainloop.quit();
					}
				}
			}
		})
		.register();
	let timer = mainloop.loop_().add_timer({
		let mainloop = mainloop.downgrade();
		move |_| {
			if let Some(mainloop) = mainloop.upgrade() {
				mainloop.quit();
			}
		}
	});
	timer
		.update_timer(Some(QUERY_TIMEOUT), None)
		.into_result()
		.map_err(|e| err("PipeWire timer", e))?;

	mainloop.run();
	let outcome = outcome.borrow_mut().take();
	outcome.unwrap_or_else(|| Err(unanswered()))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn bytes(samples: &[f32]) -> Vec<u8> {
		samples.iter().flat_map(|sample| sample.to_le_bytes()).collect()
	}

	/// Capture bytes, one frame for each pair in `front`, everything else silent.
	fn front(front: &[[f32; 2]]) -> Vec<u8> {
		let frames: Vec<f32> = front
			.iter()
			.flat_map(|&[left, right]| [left, right, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0])
			.collect();
		bytes(&frames)
	}

	#[test]
	fn stereo_passes_through() {
		// Full scale and beyond included: nothing scales or clamps the front pair.
		let pairs = [[0.25, -0.5], [1.0, 0.0], [-1.5, 0.1]];
		assert_eq!(convert(&front(&pairs), 2), pairs.as_flattened());
	}

	#[test]
	fn mono_averages_the_pair() {
		assert_eq!(convert(&front(&[[0.25, 0.75], [-1.0, 1.0]]), 1), vec![0.5, 0.0]);
	}

	/// What a full-scale sample on a playback port of each channel adds to each
	/// side, through the links it gets and the mix after them.
	#[test]
	fn each_channel_arrives_at_its_gain() {
		const G: f32 = std::f32::consts::FRAC_1_SQRT_2;
		let gain = |source: &str, lone: bool| {
			let frame = CHANNELS.map(|(_, input)| f32::from(u8::from(feeds(source, lone, input))));
			convert(&bytes(&frame), 2)
		};
		for (layout, gains) in [
			("mono", &[("MONO", [1.0, 1.0])][..]),
			("lone", &[("FC", [1.0, 1.0])]),
			("stereo", &[("FL", [1.0, 0.0]), ("FR", [0.0, 1.0])]),
			(
				"5.1",
				&[("FC", [G, G]), ("LFE", [0.0, 0.0]), ("RL", [G, 0.0]), ("RR", [0.0, G])],
			),
			("7.1", &[("SL", [G, 0.0]), ("SR", [0.0, G])]),
			("6.1", &[("RC", [G, G])]),
			// A card in the "Pro Audio" profile: the first two are the front pair.
			(
				"pro audio",
				&[("AUX0", [1.0, 0.0]), ("AUX1", [0.0, 1.0]), ("AUX2", [0.0, 0.0])],
			),
			("lone", &[("AUX0", [1.0, 1.0])]),
		] {
			for &(channel, want) in gains {
				assert_eq!(gain(channel, layout == "lone"), want, "{layout} {channel}");
			}
		}
	}

	#[test]
	fn the_format_serializes() {
		let format = format(44_100, &CHANNELS.map(|(position, _)| position)).unwrap();
		assert!(spa::pod::Pod::from_bytes(&format).is_some());
	}

	/// PipeWire hands over one buffer a quantum, 1.3 ms at 64 frames, so a reader
	/// held up for 40 ms finds 30 of them waiting.
	#[tokio::test]
	async fn a_small_quantum_loses_nothing_while_the_reader_stalls() {
		let layout = Layout {
			sample_rate: 48_000,
			channels: 2,
		};
		let (tx, mut rx) = queue(layout);
		for _ in 0..30 {
			tx.push(
				Packet {
					samples: vec![0.0; 128],
					captured: Instant::now(),
				},
				128,
			);
		}
		drop(tx);
		let mut samples = 0;
		while let Some(packet) = rx.recv().await {
			assert_eq!(rx.gap(), None);
			samples += packet.samples.len();
		}
		assert_eq!(samples, 30 * 128);
	}

	/// Older audio is latency the reader never claws back: 80 ms at a small
	/// quantum, the usual eight buffers at the common one.
	#[tokio::test]
	async fn the_queue_is_bounded_at_any_quantum() {
		let layout = Layout {
			sample_rate: 48_000,
			channels: 2,
		};
		for (frames, want) in [(64, 60), (1024, 8)] {
			let (tx, mut rx) = queue(layout);
			for _ in 0..200 {
				tx.push(
					Packet {
						samples: vec![0.0; frames * 2],
						captured: Instant::now(),
					},
					frames as u64 * 2,
				);
			}
			drop(tx);
			let mut buffers = 0;
			while rx.recv().await.is_some() {
				buffers += 1;
			}
			assert_eq!(buffers, want, "{frames} frames");
		}
	}

	#[tokio::test]
	async fn a_daemon_that_never_answers_is_given_up_on() {
		kio::clock::host_time();
		let scratch = Scratch::new("stuck");
		let socket = scratch.0.join("pipewire-0");
		// Takes the connection and never says a word.
		let _daemon = std::os::unix::net::UnixListener::bind(&socket).unwrap();
		let started = std::time::Instant::now();
		let error = clients_of(Some(socket.to_str().unwrap().into())).await.unwrap_err();
		assert!(error.to_string().contains("did not answer"), "{error}");
		let waited = started.elapsed();
		assert!(waited < Duration::from_secs(4), "gave up only after {waited:?}");
	}

	#[tokio::test]
	async fn more_than_two_channels_are_refused() {
		let result = Capture::open(Target::System, None, Some(6)).await;
		assert!(matches!(result, Err(Error::Unsupported(_))));
	}

	/// A scratch directory holding copies of system binaries, so each copy is an
	/// application no other process on the host shares.
	struct Scratch(std::path::PathBuf);

	impl Scratch {
		fn new(name: &str) -> Self {
			let dir = std::env::temp_dir().join(format!("moq-audio-{name}-{}", std::process::id()));
			std::fs::create_dir_all(&dir).unwrap();
			Self(dir)
		}

		/// Copy the executable `name` on PATH under a name of our own.
		fn copy(&self, name: &str) -> String {
			let path = std::env::var_os("PATH")
				.and_then(|paths| {
					std::env::split_paths(&paths)
						.map(|dir| dir.join(name))
						.find(|path| path.is_file())
				})
				.unwrap_or_else(|| panic!("{name} is not on PATH"));
			let copy = self.0.join(format!("moq-test-{name}"));
			std::fs::copy(&path, &copy).unwrap();
			copy.to_str().unwrap().to_string()
		}

		/// Write `seconds` of a half-scale stereo tone at `hz` as raw `f32`.
		fn tone(&self, seconds: f32, hz: f32) -> String {
			let frames = (48_000.0 * seconds) as usize;
			let mut bytes = Vec::with_capacity(frames * 8);
			for frame in 0..frames {
				let value = (std::f32::consts::TAU * hz * frame as f32 / 48_000.0).sin() * 0.5;
				bytes.extend_from_slice(&value.to_le_bytes());
				bytes.extend_from_slice(&value.to_le_bytes());
			}
			let path = self.0.join(format!("tone-{seconds}-{hz}.raw"));
			std::fs::write(&path, bytes).unwrap();
			path.to_str().unwrap().to_string()
		}
		/// Write `seconds` of one tone at a level of its own in each channel.
		fn levels(&self, seconds: f32, levels: &[f32]) -> String {
			let frames = (48_000.0 * seconds) as usize;
			let mut bytes = Vec::with_capacity(frames * levels.len() * 4);
			for frame in 0..frames {
				let value = (std::f32::consts::TAU * 440.0 * frame as f32 / 48_000.0).sin();
				for level in levels {
					bytes.extend_from_slice(&(value * level).to_le_bytes());
				}
			}
			let path = self.0.join(format!("levels-{}.raw", levels.len()));
			std::fs::write(&path, bytes).unwrap();
			path.to_str().unwrap().to_string()
		}
	}

	impl Drop for Scratch {
		fn drop(&mut self) {
			let _ = std::fs::remove_dir_all(&self.0);
		}
	}

	/// A child in its own process group, killed with everything it started on
	/// drop, so a failed assertion leaves no player behind.
	struct Child(std::process::Child);

	impl Child {
		fn spawn(command: &mut std::process::Command) -> Self {
			use std::os::unix::process::CommandExt;
			Self(command.process_group(0).spawn().unwrap())
		}

		fn kill(&mut self) {
			let group = libc::pid_t::try_from(self.0.id()).unwrap();
			// SAFETY: signals the process group this child leads, which only it and
			// what it started belong to.
			unsafe { libc::kill(-group, libc::SIGKILL) };
			let _ = self.0.wait();
		}
	}

	impl Drop for Child {
		fn drop(&mut self) {
			self.kill();
		}
	}

	/// Play `file` unlinked, so only our capture's link drives it.
	const PLAY: &str = "--raw --format f32 --rate 48000 --channels 2 --target 0";

	/// What a stretch of capture held.
	struct Heard {
		/// How much of it was not silent.
		loud: Duration,
		/// How many separate sounds started in it, each after at least 50 ms of silence.
		onsets: usize,
	}

	/// Read `duration` of capture in 10 ms blocks, a block loud when any sample is.
	async fn listen(capture: &mut Capture, duration: Duration) -> Heard {
		let layout = capture.layout();
		let block = (layout.sample_rate / 100) as usize * layout.channels as usize;
		let blocks = (duration.as_millis() / 10) as usize;
		let mut pending = Vec::new();
		let (mut loud, mut onsets, mut quiet) = (0, 0, usize::MAX);
		for _ in 0..blocks {
			while pending.len() < block {
				let samples = capture.read().await.unwrap().expect("capture stopped");
				pending.extend_from_slice(&samples.data);
			}
			let rest = pending.split_off(block);
			if pending.iter().any(|sample| sample.abs() > 0.1) {
				loud += 1;
				if quiet >= 5 {
					onsets += 1;
				}
				quiet = 0;
			} else {
				quiet = quiet.saturating_add(1);
			}
			pending = rest;
		}
		Heard {
			loud: Duration::from_millis(loud * 10),
			onsets,
		}
	}

	async fn audible(capture: &mut Capture, duration: Duration) -> Duration {
		listen(capture, duration).await.loud
	}

	/// The mean square of `duration` of capture.
	async fn power(capture: &mut Capture, duration: Duration) -> f32 {
		let layout = capture.layout();
		let wanted = (duration.as_secs_f32() * layout.sample_rate as f32) as usize * layout.channels as usize;
		let (mut sum, mut count) = (0.0, 0);
		while count < wanted {
			let samples = capture.read().await.unwrap().expect("capture stopped");
			sum += samples.data.iter().map(|sample| sample * sample).sum::<f32>();
			count += samples.data.len();
		}
		sum / count as f32
	}

	/// Read until the capture ends, returning why.
	async fn ended(capture: &mut Capture) -> Error {
		loop {
			match capture.read().await {
				Ok(Some(_)) => continue,
				Ok(None) => panic!("capture ended without saying why"),
				Err(err) => return err,
			}
		}
	}

	/// Wait until `apps` lists the executable `id` (the id is its path, then a tab and
	/// the client's name), returning its entries.
	async fn listed(id: &str) -> Vec<App> {
		let deadline = Instant::now().saturating_add(Duration::from_secs(10));
		loop {
			let listed: Vec<App> = apps().await.unwrap().into_iter().filter(|app| app.id.split('\t').next() == Some(id)).collect();
			if !listed.is_empty() {
				return listed;
			}
			assert!(Instant::now() < deadline, "{id} was never listed");
			kio::clock::sleep(Duration::from_millis(100)).await;
		}
	}

	/// An application playing is listed by its executable, captured from its
	/// stream, and ends the capture when it exits.
	#[tokio::test]
	#[ignore = "needs a PipeWire daemon; run by just rs audio-devices"]
	async fn an_application_is_listed_captured_and_ends_with_it() {
		kio::clock::host_time();
		let scratch = Scratch::new("listed");
		let player = scratch.copy("pw-cat");
		let tone = scratch.tone(30.0, 440.0);
		let mut child = Child::spawn(
			std::process::Command::new(&player)
				.args(["--playback"])
				.args(PLAY.split(' '))
				.arg(&tone),
		);

		// The player's stream appears once it has connected.
		let app = listed(&player).await.remove(0);
		// pw-cat names itself from its executable, here the renamed copy.
		assert_eq!(app.name, "moq-test-pw-cat");

		let mut capture = Capture::open(Target::App(app.id), None, None).await.unwrap();
		let heard = audible(&mut capture, Duration::from_secs(1)).await;
		assert!(heard > Duration::from_millis(500), "heard only {heard:?} of the tone");

		child.kill();
		let why = ended(&mut capture).await;
		assert!(why.to_string().contains("exited"), "{why}");
	}

	/// Two separate copies of one executable are one application: listed once,
	/// mixed together, and captured until the last of them exits.
	#[tokio::test]
	#[ignore = "needs a PipeWire daemon; run by just rs audio-devices"]
	async fn every_copy_of_an_application_is_mixed_until_the_last_exits() {
		kio::clock::host_time();
		let scratch = Scratch::new("copies");
		let player = scratch.copy("pw-cat");
		let play = |tone: &str| {
			Child::spawn(
				std::process::Command::new(&player)
					.args(["--playback"])
					.args(PLAY.split(' '))
					.arg(tone),
			)
		};
		// Separate process groups, so neither started the other. Tones at
		// different pitches add their power when mixed.
		let mut first = play(&scratch.tone(30.0, 440.0));
		let mut second = play(&scratch.tone(30.0, 660.0));

		let mut entries = listed(&player).await;
		assert_eq!(entries.len(), 1, "one entry for every copy");
		// The bare path only takes clients with no name, so capture by the listed id.
		let mut capture = Capture::open(Target::App(entries.remove(0).id), None, None).await.unwrap();

		// One half-scale tone has a mean square of 1/8, and both together 1/4.
		let deadline = Instant::now().saturating_add(Duration::from_secs(10));
		loop {
			let power = power(&mut capture, Duration::from_millis(500)).await;
			if power > 0.19 {
				break;
			}
			assert!(
				Instant::now() < deadline,
				"never heard both copies (mean square {power})"
			);
		}

		first.kill();
		let heard = audible(&mut capture, Duration::from_secs(1)).await;
		assert!(
			heard > Duration::from_millis(500),
			"the second copy went quiet: {heard:?}"
		);

		second.kill();
		let why = ended(&mut capture).await;
		assert!(why.to_string().contains("exited"), "{why}");
	}

	/// A loopback or filter only replays what other programs play, so it is not
	/// a program to choose, though its executable plays a stream.
	#[tokio::test]
	#[ignore = "needs a PipeWire daemon; run by just rs audio-devices"]
	async fn a_loopback_is_not_listed_as_a_program() {
		kio::clock::host_time();
		let scratch = Scratch::new("filter");
		let loopback = scratch.copy("pw-loopback");
		let player = scratch.copy("pw-cat");
		let tone = scratch.tone(30.0, 440.0);
		let _loopback = Child::spawn(&mut std::process::Command::new(&loopback));
		kio::clock::sleep(Duration::from_secs(1)).await;
		let _player = Child::spawn(
			std::process::Command::new(&player)
				.args(["--playback"])
				.args(PLAY.split(' '))
				.arg(&tone),
		);

		listed(&player).await;
		let listed: Vec<String> = apps().await.unwrap().into_iter().map(|app| app.id).collect();
		assert!(!listed.iter().any(|id| id.starts_with(&loopback)), "{listed:?}");
	}

	/// A quantum of 64 frames, forced by another program, and a reader held up
	/// for 40 ms: nothing is lost.
	#[tokio::test]
	#[ignore = "needs a PipeWire daemon; run by just rs audio-devices"]
	async fn a_stalled_reader_loses_nothing_at_a_small_quantum() {
		kio::clock::host_time();
		let scratch = Scratch::new("quantum");
		let tone = scratch.tone(30.0, 440.0);
		let _player = Child::spawn(
			std::process::Command::new("pw-cat")
				.args(["--playback", "--latency=64"])
				.args(PLAY.split(' '))
				.arg(&tone),
		);
		let mut capture = Capture::open(Target::System, None, None).await.unwrap();
		// Past the first links and the quantum change.
		audible(&mut capture, Duration::from_millis(500)).await;
		let block = capture.read().await.unwrap().expect("capture stopped").data.len() / 2;
		assert!(block <= 128, "the quantum is {block} frames, not small");
		for _ in 0..10 {
			// Blocks the test's only thread, not the capture's.
			std::thread::sleep(Duration::from_millis(40));
			for _ in 0..40 {
				let samples = capture.read().await.unwrap().expect("capture stopped");
				assert!(!samples.gap, "lost samples");
			}
		}
	}

	/// The peak of each side over `duration` of capture.
	async fn peaks(capture: &mut Capture, duration: Duration) -> [f32; 2] {
		let layout = capture.layout();
		let wanted = (duration.as_secs_f32() * layout.sample_rate as f32) as usize;
		let (mut peaks, mut frames) = ([0f32; 2], 0);
		while frames < wanted {
			let samples = capture.read().await.unwrap().expect("capture stopped");
			for frame in samples.data.as_chunks::<2>().0 {
				peaks = [peaks[0].max(frame[0].abs()), peaks[1].max(frame[1].abs())];
				frames += 1;
			}
		}
		peaks
	}

	/// The gains a real player's channels arrive with, one layout at a time. Each
	/// channel carries the same tone at its own level, so a side's peak is the sum
	/// of what reached it. The player is not linked to any sink, so nothing sounds.
	#[tokio::test]
	#[ignore = "needs a PipeWire daemon; run by just rs audio-devices"]
	async fn surround_is_mixed_down_and_stereo_is_left_alone() {
		kio::clock::host_time();
		let scratch = Scratch::new("surround");
		const G: f32 = std::f32::consts::FRAC_1_SQRT_2;
		let cases: [(&str, &[f32], [f32; 2]); 9] = [
			("MONO", &[0.4], [0.4, 0.4]),
			// A lone centre is a mono program too.
			("FC", &[0.4], [0.4, 0.4]),
			// The centre's port comes first, and must not stay on the pair.
			("FC,FL,FR", &[0.2, 0.2, 0.0], [0.2 + G * 0.2, G * 0.2]),
			("FL,FR", &[0.4, 0.2], [0.4, 0.2]),
			(
				"FL,FR,FC,LFE,RL,RR",
				&[0.2, 0.0, 0.2, 0.2, 0.1, 0.05],
				[0.2 + G * 0.3, G * 0.25],
			),
			(
				"FL,FR,FC,LFE,RL,RR,SL,SR",
				&[0.2, 0.0, 0.1, 0.2, 0.1, 0.05, 0.1, 0.05],
				[0.2 + G * 0.3, G * 0.2],
			),
			// One port is a mono program. With two, the first must leave the pair.
			("AUX0,", &[0.4], [0.4, 0.4]),
			("AUX0,AUX1", &[0.4, 0.2], [0.4, 0.2]),
			("AUX0,AUX1,AUX2", &[0.4, 0.2, 0.1], [0.4, 0.2]),
		];
		for (index, (map, levels, want)) in cases.into_iter().enumerate() {
			let player = scratch.copy("pw-cat");
			let tone = scratch.levels(30.0, levels);
			let channels = levels.len().to_string();
			let play = |map: &str, channels: &str, tone: &str| {
				Child::spawn(std::process::Command::new(&player).args([
					"--playback",
					"--raw",
					"--format",
					"f32",
					"--rate",
					"48000",
					"--target",
					"0",
					"--volume",
					"1.0",
					"--channels",
					channels,
					"--channel-map",
					map,
					tone,
				]))
			};
			// A silent stream to open the capture on, so the one measured appears
			// while it runs, its ports one by one.
			let _idle = play("FL,FR,RL,RR", "4", &scratch.levels(30.0, &[0.0; 4]));
			let app = listed(&player).await.remove(0);
			let mut capture = Capture::open(Target::App(app.id), None, None).await.unwrap();
			let mut child = play(map, &channels, &tone);
			// Every channel linked before measuring.
			peaks(&mut capture, Duration::from_secs(1)).await;
			let got = peaks(&mut capture, Duration::from_millis(500)).await;
			child.kill();
			assert!(
				(got[0] - want[0]).abs() < 0.01 && (got[1] - want[1]).abs() < 0.01,
				"case {index} {map}: heard {got:?}, want {want:?}"
			);
		}
	}

	/// System audio hears every other process's playback: a player is heard.
	#[tokio::test]
	#[ignore = "needs a PipeWire daemon; run by just rs audio-devices"]
	async fn system_audio_hears_the_default_output() {
		kio::clock::host_time();
		let scratch = Scratch::new("system");
		let tone = scratch.tone(30.0, 440.0);
		let _child = Child::spawn(
			std::process::Command::new("pw-cat")
				.args([
					"--playback",
					"--raw",
					"--format",
					"f32",
					"--rate",
					"48000",
					"--channels",
					"2",
				])
				.arg(&tone),
		);

		let mut capture = Capture::open(Target::System, None, Some(1)).await.unwrap();
		assert_eq!(capture.layout().channels, 1);
		// The player may still be connecting when the capture opens.
		let heard = audible(&mut capture, Duration::from_secs(3)).await;
		assert!(heard > Duration::from_secs(1), "heard only {heard:?} of the tone");
	}

	/// A playback stream of this process, a 440 Hz tone, until dropped: what a
	/// viewer on this machine is. Counts the frames it has written.
	struct OwnTone {
		quit: pw::channel::Sender<()>,
		thread: Option<JoinHandle<()>>,
		frames: Arc<std::sync::atomic::AtomicUsize>,
	}

	impl OwnTone {
		fn start() -> Self {
			use std::sync::atomic::{AtomicUsize, Ordering};
			let frames = Arc::new(AtomicUsize::new(0));
			let (quit, quit_rx) = pw::channel::channel::<()>();
			let thread = std::thread::spawn({
				let frames = frames.clone();
				move || {
					pw::init();
					let mainloop = pw::main_loop::MainLoopRc::new(None).unwrap();
					let context = pw::context::ContextRc::new(&mainloop, None).unwrap();
					let core = context.connect_rc(None).unwrap();
					let _quit = quit_rx.attach(mainloop.loop_(), {
						let mainloop = mainloop.downgrade();
						move |()| {
							if let Some(mainloop) = mainloop.upgrade() {
								mainloop.quit();
							}
						}
					});
					let props = pw::properties::properties! {
						*pw::keys::MEDIA_TYPE => "Audio",
						*pw::keys::MEDIA_CATEGORY => "Playback",
						*pw::keys::MEDIA_ROLE => "Music",
						*pw::keys::NODE_NAME => "moq-audio-own-tone",
					};
					let stream = pw::stream::StreamRc::new(core.clone(), "moq-audio-own-tone", props).unwrap();
					let mut phase = 0f32;
					let _listener = stream
						.add_local_listener::<()>()
						.process(move |stream, _| {
							let Some(mut buffer) = stream.dequeue_buffer() else { return };
							let want = match buffer.requested() {
								0 => 1024,
								requested => requested as usize,
							};
							let Some(data) = buffer.datas_mut().first_mut() else { return };
							let Some(bytes) = data.data() else { return };
							let n = (bytes.len() / 8).min(want);
							for frame in bytes.chunks_exact_mut(8).take(n) {
								let value = (phase.sin() * 0.5).to_le_bytes();
								phase = (phase + std::f32::consts::TAU * 440.0 / 48_000.0) % std::f32::consts::TAU;
								frame[..4].copy_from_slice(&value);
								frame[4..].copy_from_slice(&value);
							}
							let chunk = data.chunk_mut();
							*chunk.offset_mut() = 0;
							*chunk.stride_mut() = 8;
							*chunk.size_mut() = (n * 8) as u32;
							frames.fetch_add(n, Ordering::Relaxed);
						})
						.register()
						.unwrap();
					let format = format(48_000, &[CHANNELS[0].0, CHANNELS[1].0]).unwrap();
					let mut params = [spa::pod::Pod::from_bytes(&format).unwrap()];
					stream
						.connect(
							spa::utils::Direction::Output,
							None,
							pw::stream::StreamFlags::AUTOCONNECT
								| pw::stream::StreamFlags::MAP_BUFFERS
								| pw::stream::StreamFlags::RT_PROCESS,
							&mut params,
						)
						.unwrap();
					mainloop.run();
				}
			});
			Self {
				quit,
				thread: Some(thread),
				frames,
			}
		}

		fn written(&self) -> usize {
			self.frames.load(std::sync::atomic::Ordering::Relaxed)
		}
	}

	impl Drop for OwnTone {
		fn drop(&mut self) {
			let _ = self.quit.send(());
			if let Some(thread) = self.thread.take() {
				let _ = thread.join();
			}
		}
	}

	/// What a viewer on this machine plays, a real stream of our own pid, is not
	/// mixed back into the system capture, while another program's is.
	#[tokio::test]
	#[ignore = "needs a PipeWire daemon with a session manager and nothing else playing"]
	async fn system_audio_does_not_hear_our_own_playback() {
		kio::clock::host_time();
		let own = OwnTone::start();
		let deadline = Instant::now().saturating_add(Duration::from_secs(5));
		while own.written() == 0 {
			assert!(Instant::now() < deadline, "our playback stream never started");
			kio::clock::sleep(Duration::from_millis(50)).await;
		}

		let mut capture = Capture::open(Target::System, None, Some(1)).await.unwrap();
		let heard = audible(&mut capture, Duration::from_millis(1500)).await;
		assert!(own.written() > 48_000, "our stream stopped playing");
		assert_eq!(heard, Duration::ZERO, "heard our own playback for {heard:?}");

		// Positive control: another process's stream is heard by the same capture.
		let scratch = Scratch::new("own");
		let tone = scratch.tone(30.0, 660.0);
		let _other = Child::spawn(
			std::process::Command::new("pw-cat")
				.args(["--playback"])
				.args(PLAY.split(' '))
				.arg(&tone),
		);
		let heard = audible(&mut capture, Duration::from_secs(3)).await;
		assert!(heard > Duration::from_secs(1), "the control player was heard only {heard:?}");
	}

	/// System audio opens and keeps delivering while nothing plays: the
	/// capture runs on its own clock.
	#[tokio::test]
	#[ignore = "needs a PipeWire daemon; run by just rs audio-devices"]
	async fn system_audio_runs_while_nothing_plays() {
		kio::clock::host_time();
		let mut capture = Capture::open(Target::System, Some(44_100), None).await.unwrap();
		assert_eq!(capture.layout().sample_rate, 44_100);
		let mut frames = 0;
		while frames < 44_100 {
			let samples = capture.read().await.unwrap().expect("capture stopped");
			frames += samples.data.len() / 2;
		}
	}

	/// A capture opened while the application plays nothing delivers silence,
	/// then follows each stream the application opens, including those of
	/// processes it starts.
	#[tokio::test]
	#[ignore = "needs a PipeWire daemon; run by just rs audio-devices"]
	async fn a_capture_follows_streams_the_application_opens_later() {
		kio::clock::host_time();
		let scratch = Scratch::new("follow");
		let shell = scratch.copy("sh");
		let tone = scratch.tone(0.4, 440.0);
		// Quiet for the open, then a fresh player, and so a fresh stream, for each
		// 0.4 s tone, with a pause between them.
		let script = format!("sleep 1; while :; do pw-cat --playback {PLAY} \"$1\" || exit 1; sleep 0.2; done");
		let _child = Child::spawn(
			std::process::Command::new(&shell)
				.args(["-c", &script, "sh"])
				.arg(&tone),
		);

		let mut capture = Capture::open(Target::App(shell), None, None).await.unwrap();
		let heard = listen(&mut capture, Duration::from_secs(4)).await;
		// Each tone is a stream the capture found after it opened.
		assert!(heard.onsets >= 2, "heard {} players in {:?}", heard.onsets, heard.loud);
	}
}
