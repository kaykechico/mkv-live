//! Linux applications as per-application audio names them, from `/proc` and
//! Flatpak's instance records.
//!
//! The PipeWire backend reads these through the client that owns each playback
//! stream. They need no PipeWire, so their tests run without the `pipewire`
//! feature.

use std::path::{Path, PathBuf};

use crate::Error;

/// Who opened a PipeWire client, read from its properties.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Owner {
	/// A Flatpak app, by its app id. Its process ids are the sandbox's own, so
	/// the host's process tree says nothing about it.
	Flatpak(String),
	/// An unsandboxed process.
	Process(u32),
}

impl Owner {
	/// Read the owner from a client's properties, or `None` when they don't say.
	///
	/// A native client is named by `pipewire.sec.pid`, which the server reads
	/// from the socket, since the pid a client reports itself may come from
	/// another pid namespace. A PulseAudio client reaches PipeWire through
	/// `pipewire-pulse`, so its `pipewire.sec.pid` is that server's, and only
	/// `application.process.id`, which the client reports itself, names it.
	pub(super) fn from_props<'a>(prop: impl Fn(&str) -> Option<&'a str>) -> Option<Self> {
		if let Some(app) = prop("pipewire.access.portal.app_id") {
			return Some(Self::Flatpak(app.to_string()));
		}
		// A sandbox without a portal app id reports pids no host process has.
		if prop("pipewire.access") == Some("flatpak") {
			return None;
		}
		let pid = match prop("client.api") {
			Some("pipewire-pulse") => prop("application.process.id")?,
			_ => prop("pipewire.sec.pid")?,
		};
		pid.parse().ok().filter(|&pid| pid > 0).map(Self::Process)
	}

	/// Whether this owner is this process.
	pub(super) fn is_us(&self) -> bool {
		matches!(self, Self::Process(pid) if *pid == std::process::id())
	}
}

/// Marks an identity read from stream properties alone, which no path starts with.
const PROP: &str = "prop:";

/// Joins an executable's path to the `application.name` that tells its programs
/// apart, as in `/usr/bin/wine-preloader<TAB>Game.exe`.
const SEP: char = '\t';

// shortcut: a program whose executable can't be read, or one that shares its binary with others (Wine, Electron), is told apart by `application.name` and `application.process.binary`, which a client sets itself and so can spoof or reuse, redo with a per-stream tag if upstream adds one. A named program's capture also ends only when the last process of its binary exits, and a program that renames its stream mid-way (changes `application.name`) has its new streams missed, redo with a per-stream tag if upstream adds one.
/// A PipeWire client: who opened it, and what it calls itself.
#[derive(Clone, Debug)]
pub(super) struct Client {
	owner: Option<Owner>,
	/// `application.name`, trimmed.
	name: Option<String>,
	/// `application.process.binary`, trimmed.
	binary: Option<String>,
}

impl Client {
	/// Read the client from its properties, or `None` when they say nothing
	/// about who it is.
	pub(super) fn from_props<'a>(prop: impl Fn(&str) -> Option<&'a str>) -> Option<Self> {
		let text = |key| prop(key).map(str::trim).filter(|text| !text.is_empty()).map(str::to_string);
		let client = Self {
			owner: Owner::from_props(&prop),
			name: text("application.name"),
			binary: text("application.process.binary"),
		};
		(client.owner.is_some() || client.name.is_some() || client.binary.is_some()).then_some(client)
	}

	/// The application's identity, the same after it restarts: a Flatpak's app
	/// id, otherwise the executable's path joined to the client's name, so two
	/// programs on one binary stay apart. A client whose executable is not ours
	/// to inspect, or a sandbox with no app id, is `prop:` and its binary and name.
	/// `None` when nothing identifies it.
	pub(super) fn identity(&self) -> Option<String> {
		self.identity_with(executable)
	}

	fn identity_with(&self, exe_of: impl Fn(u32) -> Option<String>) -> Option<String> {
		let by_props = || match (&self.binary, &self.name) {
			(Some(binary), Some(name)) => Some(format!("{PROP}{binary}{SEP}{name}")),
			(Some(only), None) | (None, Some(only)) => Some(format!("{PROP}{only}")),
			(None, None) => None,
		};
		match &self.owner {
			Some(Owner::Flatpak(app)) => Some(app.clone()),
			Some(Owner::Process(pid)) => match exe_of(*pid) {
				Some(exe) => Some(match &self.name {
					Some(name) => format!("{exe}{SEP}{name}"),
					None => exe,
				}),
				None => by_props(),
			},
			None => by_props(),
		}
	}

	/// What to call the application `id` identifies: the client's own name, else
	/// the one [`name`] makes from `id`.
	pub(super) fn display_name(&self, id: &str) -> String {
		self.name.clone().unwrap_or_else(|| name(id))
	}

	/// Whether this client is this process, or another process running our
	/// executable (see [`is_ours`]).
	pub(super) fn is_ours(&self) -> bool {
		self.is_ours_with(executable)
	}

	fn is_ours_with(&self, exe_of: impl Fn(u32) -> Option<String>) -> bool {
		self.owner.as_ref().is_some_and(|owner| is_ours(owner, exe_of))
	}
}

/// A human-readable name for application `id` when its client gave none: the
/// last part of a Flatpak app id, the property it was identified by, or the
/// executable's file stem. Never empty.
pub(super) fn name(id: &str) -> String {
	let name = if let Some(prop) = id.strip_prefix(PROP) {
		prop.split_once(SEP).map_or(prop, |(_, name)| name).to_string()
	} else if flatpak(id) {
		id.rsplit('.').next().unwrap_or(id).to_string()
	} else {
		let path = id.split_once(SEP).map_or(id, |(path, _)| path);
		Path::new(path)
			.file_stem()
			.map_or_else(|| id.to_string(), |stem| stem.to_string_lossy().into_owned())
	};
	if name.trim().is_empty() { id.to_string() } else { name }
}

/// Executable paths are absolute, and a Flatpak app id never starts with `/`.
fn flatpak(id: &str) -> bool {
	!id.starts_with('/')
}

/// Every running copy of one application, as [`Source::App`](super::Source::App)
/// names it: a Flatpak app id, an executable's path with the name its programs
/// give, or a `prop:` identity. Separate copies are not told apart, so a capture
/// mixes them all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Application {
	/// Every sandbox of a Flatpak app, including those it starts itself.
	Flatpak(String),
	/// Every process running an executable, each with what it started. With a
	/// `name`, only the clients that call themselves that.
	Executable { path: String, name: Option<String> },
	/// A program known only by what its streams say (see [`Client`]), since
	/// there is no executable to read.
	Props(String),
}

impl Application {
	pub(super) fn new(id: &str) -> Self {
		if let Some(prop) = id.strip_prefix(PROP) {
			return Self::Props(prop.to_string());
		}
		if flatpak(id) {
			return Self::Flatpak(id.to_string());
		}
		match id.split_once(SEP) {
			Some((path, name)) => Self::Executable {
				path: path.to_string(),
				name: Some(name.to_string()),
			},
			None => Self::Executable {
				path: id.to_string(),
				name: None,
			},
		}
	}

	/// Whether a client opened by `owner` belongs to the application: the same
	/// Flatpak app, or a process that runs the executable or descends from one
	/// that does. A `prop:` application has no owner to match.
	pub(super) fn owns(&self, owner: &Owner) -> bool {
		match (self, owner) {
			(Self::Flatpak(app), Owner::Flatpak(other)) => app == other,
			(Self::Executable { path, .. }, Owner::Process(pid)) => runs_under(*pid, path),
			_ => false,
		}
	}

	/// Whether `client` belongs to the application: its owner does, and when the
	/// application carries a name, the client calls itself that. A `prop:`
	/// application owns the clients that identify as it.
	pub(super) fn owns_client(&self, client: &Client) -> bool {
		self.owns_client_with(client, executable)
	}

	fn owns_client_with(&self, client: &Client, exe_of: impl Fn(u32) -> Option<String>) -> bool {
		match self {
			Self::Props(prop) => client.identity().is_some_and(|id| id.strip_prefix(PROP) == Some(prop)),
			// The bare executable stands for its clients with no name; a named one has its own entry.
			Self::Executable { path, name: None } if has_own_entry(path, client, exe_of) => false,
			Self::Executable { name: Some(name), .. } if client.name.as_deref() != Some(name) => false,
			_ => client.owner.as_ref().is_some_and(|owner| self.owns(owner)),
		}
	}

	/// Whether it has processes to watch. A `prop:` application has none we can
	/// read, and its capture runs until dropped, following its clients as they come.
	pub(super) fn watched(&self) -> bool {
		!matches!(self, Self::Props(_))
	}

	/// The host processes whose exit ends the application once none remain:
	/// each Flatpak sandbox, or each process running the executable. Empty when
	/// it is not running.
	pub(super) fn processes(&self) -> Result<Vec<u32>, Error> {
		Ok(match self {
			Self::Flatpak(app) => flatpak_sandboxes(&flatpak_dir()?, app),
			Self::Executable { path, .. } => processes(path),
			Self::Props(_) => Vec::new(),
		})
	}

	/// Whether `pid` is still one of [`processes`](Self::processes), checked
	/// after opening a handle to it in case it exited or the id was reused.
	pub(super) fn runs(&self, pid: u32) -> bool {
		match self {
			Self::Flatpak(_) => alive(pid),
			// A zombie's executable no longer resolves.
			Self::Executable { path, .. } => executable(pid).as_deref() == Some(path.as_str()),
			Self::Props(_) => false,
		}
	}
}

/// The processes running `executable` that this process can inspect.
fn processes(executable: &str) -> Vec<u32> {
	let Ok(entries) = std::fs::read_dir("/proc") else {
		return Vec::new();
	};
	let mut pids: Vec<u32> = entries
		.filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
		.filter(|&pid| self::executable(pid).as_deref() == Some(executable))
		.collect();
	pids.sort_unstable();
	pids
}

/// The executable's path, or `None` once the process is gone or is not ours to
/// inspect. A binary replaced on disk while running keeps its path.
fn executable(pid: u32) -> Option<String> {
	let path = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
	let path = path.to_str()?;
	Some(path.strip_suffix(" (deleted)").unwrap_or(path).to_string())
}

/// The state and parent pid of a process, from `/proc/<pid>/stat`.
fn stat(pid: u32) -> Option<(char, u32)> {
	stat_fields(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// The state and parent pid from a `/proc/<pid>/stat` line.
fn stat_fields(stat: &str) -> Option<(char, u32)> {
	// The command name is parenthesized and may itself hold spaces and parens,
	// so the fields start after the last `)`: the state, then the parent.
	let mut fields = stat.get(stat.rfind(')')? + 1..)?.split_whitespace();
	let state = fields.next()?.chars().next()?;
	let parent = fields.next()?.parse().ok()?;
	Some((state, parent))
}

/// The parent of a running process.
fn parent(pid: u32) -> Option<u32> {
	stat(pid).map(|(_, parent)| parent)
}

/// Whether `pid` runs: a zombie has exited and is only waiting to be reaped,
/// and its pidfd is already readable.
fn alive(pid: u32) -> bool {
	stat(pid).is_some_and(|(state, _)| state != 'Z')
}

/// Deeper than any real process tree, so a corrupt chain cannot loop.
const MAX_DEPTH: usize = 1024;

/// Whether `pid`, or a process it descends from, runs `executable`. Stops at
/// init, which starts everything.
fn runs_under(pid: u32, executable: &str) -> bool {
	let mut current = pid;
	for _ in 0..MAX_DEPTH {
		if current <= 1 {
			return false;
		}
		if self::executable(current).as_deref() == Some(executable) {
			return true;
		}
		match parent(current) {
			Some(parent) if parent != current => current = parent,
			_ => return false,
		}
	}
	false
}

/// Where Flatpak records its running instances: one directory per instance,
/// named by its instance id, holding the app's `info` and the sandbox's `pid`.
fn flatpak_dir() -> Result<PathBuf, Error> {
	let runtime = std::env::var_os("XDG_RUNTIME_DIR")
		.ok_or_else(|| Error::Device("XDG_RUNTIME_DIR is not set, so Flatpak apps cannot be found".into()))?;
	Ok(PathBuf::from(runtime).join(".flatpak"))
}

/// The host pids of the live sandboxes of Flatpak app `app` recorded under
/// `dir`. An app that starts sandboxes of its own, such as a Chromium-based one,
/// has a record for each.
fn flatpak_sandboxes(dir: &Path, app: &str) -> Vec<u32> {
	let Ok(entries) = std::fs::read_dir(dir) else {
		return Vec::new();
	};
	let mut pids: Vec<u32> = entries
		.filter_map(|entry| {
			let entry = entry.ok()?;
			// `<instance>-private` holds the sandbox's own runtime files.
			if !entry.file_name().to_str()?.bytes().all(|byte| byte.is_ascii_digit()) {
				return None;
			}
			let info = std::fs::read_to_string(entry.path().join("info")).ok()?;
			if flatpak_app(&info)? != app {
				return None;
			}
			let pid: u32 = std::fs::read_to_string(entry.path().join("pid"))
				.ok()?
				.trim()
				.parse()
				.ok()?;
			// Flatpak leaves the record of an instance that has exited.
			alive(pid).then_some(pid)
		})
		.collect();
	pids.sort_unstable();
	pids
}

/// The app id in a Flatpak instance's `info` keyfile: `name` in `[Application]`.
fn flatpak_app(info: &str) -> Option<&str> {
	let mut section = "";
	for line in info.lines().map(str::trim) {
		if let Some(name) = line.strip_prefix('[').and_then(|line| line.strip_suffix(']')) {
			section = name;
		} else if section == "Application"
			&& let Some(("name", value)) = line.split_once('=').map(|(key, value)| (key.trim(), value.trim()))
		{
			return Some(value);
		}
	}
	None
}

/// Which side of a stereo capture a source channel feeds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Side {
	Left,
	Right,
	Both,
}

/// The side of the stereo pair a source port's `audio.channel` feeds at full
/// gain, or `None` for one it doesn't: the LFE, an unpositioned aux past the
/// first two, or a surround, which the capture mixes down itself, as it does a
/// centre that is not its program's only channel. A "Pro Audio" card names every
/// channel `AUXn`, and its first two are the front pair.
pub(super) fn side(channel: &str) -> Option<Side> {
	match channel {
		"FL" | "FLC" | "RLC" | "TFL" | "TRL" | "TSL" | "FLW" | "AUX0" => Some(Side::Left),
		"FR" | "FRC" | "RRC" | "TFR" | "TRR" | "TSR" | "FRW" | "AUX1" => Some(Side::Right),
		"MONO" | "FC" | "TC" | "TFC" | "TRC" => Some(Side::Both),
		_ => None,
	}
}

/// Whether `owner` is this process, or another process running this same
/// executable (a second window of the same app, whose viewer would play our own
/// broadcast back to us). Executables are compared through `exe_of`, which reads
/// `/proc/<pid>/exe`: that link is already resolved, and a binary replaced on
/// disk keeps its path.
fn is_ours(owner: &Owner, exe_of: impl Fn(u32) -> Option<String>) -> bool {
	let Owner::Process(pid) = owner else { return false };
	owner.is_us() || exe_of(std::process::id()).is_some_and(|ours| exe_of(*pid).as_deref() == Some(ours.as_str()))
}

/// Whether a playback stream opened by `owner` is captured. An application
/// capture takes the streams `app` owns. System capture (`app` is `None`) takes
/// every stream except those of this process and of other processes running
/// our executable, so a viewer playing on this machine is not recorded back
/// into the broadcast; an owner we can't read is not ours to exclude, so it
/// counts.
// shortcut: system capture excludes by executable path, so any other program running the same binary is also left out and a viewer started from another path of the same program (a `target/debug` build beside a `target/release` one) is not excluded, so it must be the same executable path, redo with a per-stream tag if upstream adds one, and a client with no readable owner (see [`Client`]) is always included.
pub(super) fn captures(app: Option<&Application>, owner: Option<&Owner>) -> bool {
	match app {
		Some(app) => owner.is_some_and(|owner| app.owns(owner)),
		None => owner.is_none_or(|owner| !is_ours(owner, executable)),
	}
}

/// [`captures`] for a client read from properties, which an application capture
/// also matches by name. One that says nothing about itself is no application's,
/// and system capture takes it.
pub(super) fn captures_client(app: Option<&Application>, client: Option<&Client>) -> bool {
	match app {
		Some(app) => client.is_some_and(|client| app.owns_client(client)),
		None => captures(None, client.and_then(|client| client.owner.as_ref())),
	}
}

/// Whether `client` is listed under its own `path` and name, so the bare `path`
/// entry, which stands for the clients with no name, must not take it too.
fn has_own_entry(path: &str, client: &Client, exe_of: impl Fn(u32) -> Option<String>) -> bool {
	client.name.is_some()
		&& matches!(&client.owner, Some(Owner::Process(pid)) if exe_of(*pid).as_deref() == Some(path))
}

/// Whether any of `clients` belongs to `app`.
pub(super) fn running(app: &Application, clients: &[Client]) -> bool {
	clients.iter().any(|client| app.owns_client(client))
}

/// Whether a playback node is mixed into the capture. A node with a
/// `node.link-group` is the playback side of a filter-chain or loopback, which
/// replays what the streams feeding it already carry, so system capture skips it
/// and the program list does not offer it.
pub(super) fn mixable(app: Option<&Application>, link_group: Option<&str>) -> bool {
	app.is_some() || link_group.is_none()
}

#[cfg(test)]
mod tests {
	use super::*;

	fn props<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<&'a str> {
		move |key| pairs.iter().find(|(name, _)| *name == key).map(|(_, value)| *value)
	}

	fn client<'a>(pairs: &'a [(&'a str, &'a str)]) -> Client {
		Client::from_props(props(pairs)).expect("a client")
	}

	fn our_pid() -> String {
		std::process::id().to_string()
	}

	#[test]
	fn system_capture_excludes_a_named_client_of_ours() {
		let c = client(&[("pipewire.sec.pid", &our_pid()), ("application.name", "X")]);
		assert!(!captures_client(None, Some(&c)));
	}

	#[test]
	fn system_capture_takes_a_client_with_an_unreadable_owner() {
		let c = client(&[("pipewire.access", "flatpak"), ("application.name", "X")]);
		assert!(c.owner.is_none());
		assert!(captures_client(None, Some(&c)));
	}

	#[test]
	fn unreadable_executable_falls_back_to_stream_props() {
		let c = client(&[
			("client.api", "pipewire-pulse"),
			("application.process.id", "4294967295"),
			("application.process.binary", "chrome"),
			("application.name", "Google Chrome"),
		]);
		let id = c.identity().expect("an identity from the props");
		assert_eq!(c.display_name(&id), "Google Chrome");
		assert!(Application::new(&id).owns_client(&c));
	}

	#[test]
	fn display_name_prefers_application_name() {
		let c = client(&[("pipewire.sec.pid", &our_pid()), ("application.name", " Firefox ")]);
		let id = c.identity().unwrap();
		assert_eq!(c.display_name(&id), "Firefox");
	}

	#[test]
	fn same_binary_different_application_name_are_separate() {
		let pid = our_pid();
		let a = client(&[("pipewire.sec.pid", &pid), ("application.name", "Game A.exe")]);
		let b = client(&[("pipewire.sec.pid", &pid), ("application.name", "Game B.exe")]);
		let (id_a, id_b) = (a.identity().unwrap(), b.identity().unwrap());
		assert_ne!(id_a, id_b);
		let app_a = Application::new(&id_a);
		assert!(app_a.owns_client(&a));
		assert!(!app_a.owns_client(&b));
		// The bare path stands for the clients with no name: each named one has its own entry.
		assert!(!Application::new(&executable(std::process::id()).unwrap()).owns_client(&b));
	}

	#[test]
	fn same_binary_same_application_name_merge() {
		let pid = our_pid();
		let one = client(&[("pipewire.sec.pid", &pid), ("application.name", "Firefox")]);
		let two = client(&[("pipewire.sec.pid", &pid), ("application.name", "Firefox")]);
		assert_eq!(one.identity(), two.identity());
		let app = Application::new(&one.identity().unwrap());
		assert!(app.owns_client(&one) && app.owns_client(&two));
		// Two pids of one binary: the identity ignores the pid.
		let exe = |_| Some("/usr/lib/firefox/firefox".to_string());
		let other = client(&[("pipewire.sec.pid", "7"), ("application.name", "Firefox")]);
		let third = client(&[("pipewire.sec.pid", "9"), ("application.name", "Firefox")]);
		assert_eq!(other.identity_with(exe), third.identity_with(exe));
	}

	#[test]
	fn flatpak_without_app_id_is_listed() {
		let c = client(&[("pipewire.access", "flatpak"), ("application.name", "Spotify")]);
		let id = c.identity().expect("an identity from the props");
		assert_eq!(c.display_name(&id), "Spotify");
		assert!(Application::new(&id).owns_client(&c));
		assert!(!Application::new("prop:other").owns_client(&c));
	}

	#[test]
	fn a_blank_name_is_never_shown() {
		let c = client(&[("pipewire.sec.pid", &our_pid()), ("application.name", "  ")]);
		let id = c.identity().unwrap();
		assert!(!c.display_name(&id).trim().is_empty());
	}

	#[test]
	fn our_executable_in_another_process_is_ours_too() {
		let exe = |pid| match pid {
			10 | 20 => Some("/usr/bin/mkv-live".to_string()),
			30 => Some("/usr/bin/firefox".to_string()),
			_ => None,
		};
		let ours = |pid| is_ours(&Owner::Process(pid), |p| exe(if p == std::process::id() { 10 } else { p }));
		assert!(ours(20), "same executable, other pid");
		assert!(!ours(30), "other executable");
		assert!(!ours(40), "unreadable executable");
		assert!(!is_ours(&Owner::Flatpak("com.example.Game".into()), exe));
		assert!(is_ours(&Owner::Process(std::process::id()), |_| None), "our own pid");
	}

	fn exe_by_pid(pid: u32) -> Option<String> {
		match pid {
			10 | 20 => Some("/usr/bin/mkv-live".to_string()),
			30 => Some("/usr/bin/firefox".to_string()),
			_ => None,
		}
	}

	#[test]
	fn apps_nao_lista_a_si_mesmo() {
		let ours = |pid: u32| {
			client(&[("pipewire.sec.pid", &pid.to_string()), ("application.name", "MKV Live")])
				.is_ours_with(|p| exe_by_pid(if p == std::process::id() { 10 } else { p }))
		};
		assert!(ours(20), "a second window: our exe under another pid");
		assert!(!ours(30), "another program");
		assert!(client(&[("pipewire.sec.pid", &our_pid())]).is_ours_with(|_| None), "our own pid");
	}

	#[test]
	fn an_unnamed_exe_entry_excludes_clients_with_their_own_named_entry() {
		let named = client(&[("pipewire.sec.pid", "30"), ("application.name", "Tab")]);
		let unnamed = client(&[("pipewire.sec.pid", "30")]);
		// A named client of another executable, started by this one: no entry under it.
		let child = client(&[("pipewire.sec.pid", "20"), ("application.name", "Child")]);
		let exe = |pid| match pid {
			30 => Some("/usr/bin/firefox".to_string()),
			_ => Some("/usr/bin/other".to_string()),
		};
		let path = "/usr/bin/firefox";
		assert!(has_own_entry(path, &named, exe), "the named entry owns it");
		assert!(!has_own_entry(path, &unnamed, exe));
		assert!(!has_own_entry(path, &child, exe), "its own entry is under another exe");
	}

	#[test]
	fn a_prop_app_is_running_only_while_a_client_identifies_as_it() {
		let c = client(&[
			("client.api", "pipewire-pulse"),
			("application.process.id", "4294967295"),
			("application.process.binary", "chrome"),
			("application.name", "Google Chrome"),
		]);
		let app = Application::new(&c.identity().unwrap());
		assert!(matches!(app, Application::Props(_)));
		assert!(running(&app, &[c]));
		assert!(!running(&app, &[]), "no client: program not running");
		let other = client(&[("application.name", "Other")]);
		assert!(!running(&app, &[other]));
	}

	#[test]
	fn system_capture_skips_link_group_nodes() {
		assert!(!mixable(None, Some("filter-chain-1")));
		assert!(mixable(None, None));
		let app = Application::new("/usr/bin/firefox");
		assert!(mixable(Some(&app), Some("x")), "an application capture is not filtered");
	}

	#[test]
	fn system_capture_takes_other_apps_and_skips_this_process() {
		let other = Owner::Process(std::process::id().wrapping_add(1));
		assert!(captures(None, Some(&other)));
		assert!(captures(None, Some(&Owner::Flatpak("com.example.Game".into()))));
		assert!(captures(None, None));
		assert!(!captures(None, Some(&Owner::Process(std::process::id()))));
	}

	#[test]
	fn app_capture_takes_only_its_own_streams() {
		let game = Application::new("com.example.Game");
		assert!(captures(Some(&game), Some(&Owner::Flatpak("com.example.Game".into()))));
		assert!(!captures(Some(&game), Some(&Owner::Flatpak("com.example.Other".into()))));
		assert!(!captures(Some(&game), None));
	}

	#[test]
	fn a_flatpak_client_is_its_app_not_its_sandbox_pid() {
		let owner = Owner::from_props(props(&[
			("pipewire.access.portal.app_id", "com.example.Game"),
			("pipewire.access.portal.instance_id", "42"),
			("application.process.id", "2"),
			("pipewire.access", "flatpak"),
		]));
		assert_eq!(owner, Some(Owner::Flatpak("com.example.Game".into())));
	}

	/// Older PipeWire, such as the 1.0 releases LTS distributions ship, sets no
	/// instance id, and the app id alone names the client.
	#[test]
	fn a_flatpak_client_without_an_instance_id_is_still_its_app() {
		let owner = Owner::from_props(props(&[
			("pipewire.access.portal.app_id", "com.example.Game"),
			("application.process.id", "2"),
			("pipewire.access", "flatpak"),
		]))
		.unwrap();
		assert!(Application::new("com.example.Game").owns(&owner));
	}

	#[test]
	fn a_sandbox_without_an_app_id_has_no_owner() {
		let owner = Owner::from_props(props(&[
			("pipewire.access", "flatpak"),
			("application.process.id", "2"),
		]));
		assert_eq!(owner, None);
	}

	#[test]
	fn a_pulse_client_is_the_pid_it_reports_not_the_servers() {
		let pulse = [("client.api", "pipewire-pulse"), ("pipewire.sec.pid", "100")];
		assert_eq!(Owner::from_props(props(&pulse)), None);

		let reported = [
			("client.api", "pipewire-pulse"),
			("pipewire.sec.pid", "100"),
			("application.process.id", "200"),
		];
		assert_eq!(Owner::from_props(props(&reported)), Some(Owner::Process(200)));
	}

	#[test]
	fn a_native_client_is_its_socket_peer_not_the_pid_it_reports() {
		assert_eq!(
			Owner::from_props(props(&[("pipewire.sec.pid", "300"), ("application.process.id", "7")])),
			Some(Owner::Process(300))
		);
		assert_eq!(Owner::from_props(props(&[("application.process.id", "300")])), None);
		assert_eq!(Owner::from_props(props(&[("pipewire.sec.pid", "0")])), None);
	}

	#[test]
	fn names_come_from_the_identity() {
		assert_eq!(name("com.discordapp.Discord"), "Discord");
		assert_eq!(name("/usr/lib/firefox/firefox-bin"), "firefox-bin");
	}

	#[test]
	fn stat_fields_survive_a_command_with_parens_and_spaces() {
		let stat = "1234 (my (odd) app) Z 99 1234 1234 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 3 0 5678 1000 50";
		assert_eq!(stat_fields(stat), Some(('Z', 99)));
		assert_eq!(stat_fields("1234 (truncated) S"), None);
	}

	#[test]
	fn a_zombie_is_not_alive() {
		use std::io::Read;

		let mut child = std::process::Command::new("true")
			.stdout(std::process::Stdio::piped())
			.spawn()
			.unwrap();
		let pid = child.id();
		// Its stdout closes as it exits, and unreaped it then stays a zombie.
		child.stdout.take().unwrap().read_to_end(&mut Vec::new()).unwrap();
		while alive(pid) {
			std::thread::yield_now();
		}
		assert_eq!(stat(pid).map(|(state, _)| state), Some('Z'));
		child.wait().unwrap();
		assert!(alive(std::process::id()));
	}

	#[test]
	fn this_process_runs_under_its_own_executable_and_its_parents() {
		let us = std::process::id();
		let ours = executable(us).expect("our own executable");
		assert!(runs_under(us, &ours));
		let parent = parent(us).unwrap();
		if let Some(theirs) = executable(parent).filter(|theirs| *theirs != ours) {
			assert!(runs_under(us, &theirs));
			assert!(!runs_under(parent, &ours));
		}
		assert!(!runs_under(us, "/nonexistent/moq-audio-test-app"));
	}

	#[test]
	fn an_executable_is_every_process_running_it() {
		let us = std::process::id();
		let app = Application::new(&executable(us).expect("our own executable"));
		assert!(app.processes().unwrap().contains(&us));
		assert!(app.runs(us));
		assert!(app.owns(&Owner::Process(us)));
		assert!(!app.owns(&Owner::Flatpak("com.example.Game".into())));
	}

	#[test]
	fn a_missing_application_has_no_processes() {
		let app = Application::new("/nonexistent/moq-audio-test-app");
		assert_eq!(app.processes().unwrap(), Vec::<u32>::new());
	}

	#[test]
	fn the_flatpak_app_id_is_in_its_application_section() {
		let info = "[Application]\nname=com.example.Game\nruntime=runtime/x\n\n[Instance]\nname=other\n";
		assert_eq!(flatpak_app(info), Some("com.example.Game"));
		assert_eq!(flatpak_app("[Instance]\nname=other\n"), None);
	}

	/// Every live sandbox of the app counts, so an app that starts sandboxes of
	/// its own runs until the last one exits.
	#[test]
	fn flatpak_sandboxes_are_found_by_app_id_and_live_pid() {
		// A random name, from the standard library's randomly seeded hasher.
		let unique = std::hash::BuildHasher::hash_one(&std::collections::hash_map::RandomState::new(), 0u8);
		let dir = std::env::temp_dir().join(format!("moq-audio-flatpak-{unique:016x}"));
		// Fails rather than reuse a directory left by another run.
		std::fs::create_dir(&dir).unwrap();
		let record = |instance: &str, app: &str, pid: u32| {
			let path = dir.join(instance);
			std::fs::create_dir(&path).unwrap();
			std::fs::write(path.join("info"), format!("[Application]\nname={app}\n")).unwrap();
			std::fs::write(path.join("pid"), format!("{pid}\n")).unwrap();
		};
		let us = std::process::id();
		let parent = parent(us).unwrap();
		record("1", "com.example.Game", us);
		record("2", "com.example.Other", us);
		record("4", "com.example.Game", parent);
		// No live process has the largest pid Linux could assign.
		record("3", "com.example.Game", u32::MAX);
		std::fs::create_dir(dir.join("1-private")).unwrap();

		let found = flatpak_sandboxes(&dir, "com.example.Game");
		std::fs::remove_dir_all(&dir).unwrap();
		let mut expected = vec![us, parent];
		expected.sort_unstable();
		assert_eq!(found, expected);
	}

	#[test]
	fn a_flatpak_app_owns_every_client_with_its_app_id() {
		let app = Application::new("com.example.Game");
		assert!(app.owns(&Owner::Flatpak("com.example.Game".into())));
		assert!(!app.owns(&Owner::Flatpak("com.example.Other".into())));
		assert!(!app.owns(&Owner::Process(std::process::id())));
	}

	#[test]
	fn channels_fold_onto_their_side() {
		assert_eq!(side("FL"), Some(Side::Left));
		assert_eq!(side("TFR"), Some(Side::Right));
		assert_eq!(side("MONO"), Some(Side::Both));
		assert_eq!(side("FC"), Some(Side::Both));
		assert_eq!(side("RR"), None);
		assert_eq!(side("LFE"), None);
		assert_eq!(side("AUX0"), Some(Side::Left));
		assert_eq!(side("AUX1"), Some(Side::Right));
		assert_eq!(side("AUX2"), None);
	}
}
