//! Windows.Graphics.Capture notification ownership and selector validation.
//! Native API calls live separately so the stop/wakeup contract runs in host CI.

use std::sync::{Condvar, Mutex};
use std::time::Duration;

use kio::clock::Instant;

use super::Source;
use super::settle::{Mark, Settle, Settled, is_reopen, missing_display};
use crate::{Error, Size};

#[cfg(target_os = "windows")]
mod native;
#[cfg(target_os = "windows")]
pub(super) use native::{displays, open, windows};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
	Stop,
	Closed,
	Borderless,
	Frame,
	Deadline,
}

#[derive(Default)]
struct Events {
	stop: bool,
	closed: bool,
	borderless: bool,
	frame: bool,
}

impl Events {
	fn next(&mut self) -> Option<Event> {
		if self.stop {
			Some(Event::Stop)
		} else if self.closed {
			Some(Event::Closed)
		} else if std::mem::take(&mut self.borderless) {
			Some(Event::Borderless)
		} else if std::mem::take(&mut self.frame) {
			Some(Event::Frame)
		} else {
			None
		}
	}
}

#[derive(Default)]
struct Signal {
	state: Mutex<Events>,
	wake: Condvar,
}

impl Signal {
	fn notify(&self, event: Event) {
		let mut state = self.state.lock().unwrap();
		match event {
			Event::Stop => state.stop = true,
			Event::Closed => state.closed = true,
			Event::Borderless => state.borderless = true,
			Event::Frame => state.frame = true,
			Event::Deadline => unreachable!("deadlines are derived from the clock"),
		}
		drop(state);
		self.wake.notify_one();
	}

	/// Whether a stop was asked for.
	#[cfg(target_os = "windows")]
	fn stopped(&self) -> bool {
		self.state.lock().unwrap().stop
	}

	fn wait(&self, deadline: Option<Instant>) -> Event {
		let mut state = self.state.lock().unwrap();
		loop {
			if let Some(event) = state.next() {
				return event;
			}
			state = match deadline {
				Some(deadline) => {
					let now = Instant::now();
					if now >= deadline {
						return Event::Deadline;
					}
					self.wake.wait_timeout(state, deadline - now).unwrap().0
				}
				None => self.wake.wait(state).unwrap(),
			};
		}
	}
}

/// How a capture ends when its item closes. A monitor's item closes when the
/// monitor sleeps or is switched off, as a DisplayPort one does, and it comes
/// back: an ordered end, which the caller reopens. A closed window is gone.
fn closed(source: &Source) -> Result<(), Error> {
	match source {
		Source::Display(_) => Ok(()),
		_ => Err(Error::SourceUnavailable(format!("{} closed", source.label()))),
	}
}

/// A capture that ended cleanly before its first picture, as for a size change or
/// a monitor that closed meanwhile: an open that failed in passing.
fn no_first_frame(label: &str) -> Error {
	Error::codec(anyhow::anyhow!("{label} ended before its first frame"))
}

// A source can stop producing events before its first frame, for example if
// a window is minimized just after capture starts. Startup must still finish.
struct Startup {
	deadline: Option<Instant>,
}

impl Startup {
	fn new(now: Instant) -> Self {
		Self {
			deadline: Some(now.saturating_add(Duration::from_secs(5))),
		}
	}

	/// The source was delivering before a reopen, so silence there is passing.
	fn check(&self, now: Instant, reopening: bool) -> Result<(), Error> {
		if self.deadline.is_some_and(|deadline| now >= deadline) {
			let silent = Error::SourceUnavailable("WGC did not deliver its first frame within 5 seconds".into());
			return Err(missing_display(silent, reopening));
		}
		Ok(())
	}

	fn delivered(&mut self) {
		self.deadline = None;
	}
}

// WGC delivers a changed frame as often as the display refreshes. The newest
// waits for its slot, so changes reach the encoder at the configured rate. A
// still source delivers nothing, and the channel repeats its last picture.
struct Pace {
	interval: Duration,
	/// The next slot. A frame may take it from [`EARLY`] before.
	next: Instant,
}

/// Arrival jitter this small ahead of a slot costs no wait.
const EARLY: Duration = Duration::from_micros(500);

impl Pace {
	fn new(interval: Duration, now: Instant) -> Self {
		Self {
			interval,
			next: now.saturating_add(EARLY),
		}
	}

	/// When a waiting frame may go out.
	fn deadline(&self) -> Instant {
		self.next.saturating_sub(EARLY)
	}

	/// Whether a frame may go out at `now`, taking the slot if so.
	fn take(&mut self, now: Instant) -> bool {
		if now < self.deadline() {
			return false;
		}
		// Counted from the slot, so a late wakeup is not added to every slot after it.
		// A source that paused starts over from now.
		let late = now > self.next.saturating_add(self.interval);
		self.next = if late { now } else { self.next }.saturating_add(self.interval);
		true
	}
}

fn display_index(selector: Option<&str>) -> Result<usize, Error> {
	selector.map_or(Ok(0), |selector| {
		selector
			.strip_prefix("display:")
			.unwrap_or(selector)
			.parse()
			.map_err(|_| Error::SourceUnavailable(format!("invalid Windows display selector {selector:?}")))
	})
}

/// The position of the display `selector` names among `devices`, listed primary
/// first. A device name (`\\.\DISPLAY1`) follows its display wherever it sorts;
/// an index or `None` (the primary) is a position, see [`display_index`].
fn display_position(selector: Option<&str>, devices: &[String]) -> Result<usize, Error> {
	let name = selector.map(|selector| selector.strip_prefix("display:").unwrap_or(selector));
	match name.filter(|name| name.starts_with(r"\\.\")) {
		Some(name) => devices
			.iter()
			.position(|device| device == name)
			.ok_or_else(|| Error::SourceUnavailable(format!("no display {name}"))),
		None => display_index(selector),
	}
}

/// Hold a reopen while its window shows no picture, looking again every `poll`.
/// `false` once the capture is told to stop.
fn wait_while_hidden(signal: &Signal, poll: Duration, mut hidden: impl FnMut() -> bool) -> bool {
	while hidden() {
		if signal.wait(Some(Instant::now().saturating_add(poll))) == Event::Stop {
			return false;
		}
	}
	true
}

/// Whether a capture that ended with `result` leaves its source marked: it ended for
/// a reopen, or a reopen failed before its picture in a way the caller retries.
fn keeps_mark(result: &Result<(), Error>, stopped: bool, reopening: bool, delivered: bool) -> bool {
	match result {
		Ok(()) => !stopped,
		Err(Error::Codec(_)) => reopening && !delivered,
		Err(_) => false,
	}
}

/// Whether the capture device still serves: the driver has not lost it, and it is on
/// the adapter that is the default now. An adapter that cannot be told keeps it.
fn keeps_device<A: PartialEq>(lost: bool, on: Option<A>, default: Option<A>) -> bool {
	!lost && on.zip(default).is_none_or(|(on, default)| on == default)
}

/// Judge a frame of a source now `content` large, out of a pool of `surface` large
/// buffers. The first frame sets the `opened` size, cut to the surface if the source
/// grew since the pool was made, and always goes out; the difference then settles
/// like any other resize.
fn observe(
	opened: &mut Option<Size>,
	settle: &mut Option<Settle<Size>>,
	content: Size,
	surface: Size,
	now: Instant,
) -> Settled {
	if opened.is_none() {
		let size = Size::new(content.width.min(surface.width), content.height.min(surface.height));
		*opened = Some(size);
		settle.insert(Settle::new(size)).observe(&content, now);
		return Settled::Open;
	}
	settle.as_mut().unwrap().observe(&content, now)
}

fn window_handle(selector: &str) -> Result<usize, Error> {
	let value = selector
		.strip_prefix("window:")
		.unwrap_or(selector)
		.parse::<usize>()
		.map_err(|_| Error::SourceUnavailable(format!("invalid Windows window selector {selector:?}")))?;
	if value == 0 {
		return Err(Error::SourceUnavailable("a window handle cannot be null".into()));
	}
	Ok(value)
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::sync::Arc;

	/// A DisplayPort monitor closes its item when it sleeps, and comes back.
	#[test]
	fn a_closing_monitor_reopens_and_a_closing_window_ends() {
		assert!(closed(&Source::Display(Default::default())).is_ok());
		assert!(matches!(
			closed(&Source::Window("window:1".into())),
			Err(Error::SourceUnavailable(_))
		));
	}

	/// The caller gives up on `SourceUnavailable`, so a reopen that gets no
	/// picture must not report one.
	#[test]
	fn a_reopen_without_a_picture_is_retried() {
		let now = Instant::now();
		let late = now.saturating_add(Duration::from_secs(5));
		assert!(matches!(Startup::new(now).check(late, true), Err(Error::Codec(_))));
		assert!(matches!(no_first_frame("display:0"), Error::Codec(_)));
	}

	#[test]
	fn startup_without_frame_events_expires() {
		let now = Instant::now();
		let startup = Startup::new(now);
		let deadline = now.saturating_add(Duration::from_secs(5));
		assert_eq!(startup.deadline, Some(deadline));
		assert!(
			startup
				.check(deadline.saturating_sub(Duration::from_nanos(1)), false)
				.is_ok()
		);
		// Model WGC silence after minimizing between StartCapture and its first
		// frame. No callback is required to reach the failure boundary.
		assert!(matches!(
			startup.check(deadline, false),
			Err(Error::SourceUnavailable(_))
		));
	}

	#[test]
	fn startup_callbacks_without_usable_frames_do_not_extend_the_deadline() {
		let now = Instant::now();
		let startup = Startup::new(now);
		let signal = Signal::default();
		for second in 1..=5 {
			signal.notify(Event::Frame);
			signal.notify(Event::Borderless);
			assert_eq!(signal.wait(startup.deadline), Event::Borderless);
			assert_eq!(signal.wait(startup.deadline), Event::Frame);
			// Empty pools and invalid content sizes do not deliver a frame.
			assert_eq!(startup.deadline, Some(now.saturating_add(Duration::from_secs(5))));
			assert_eq!(
				startup
					.check(now.saturating_add(Duration::from_secs(second)), false)
					.is_err(),
				second == 5
			);
		}
	}

	#[test]
	fn first_delivery_removes_the_startup_deadline() {
		let now = Instant::now();
		let mut startup = Startup::new(now);
		assert!(startup.check(now.saturating_add(Duration::from_secs(1)), false).is_ok());
		startup.delivered();
		assert_eq!(startup.deadline, None);
		assert!(
			startup
				.check(now.saturating_add(Duration::from_secs(10)), false)
				.is_ok()
		);
	}

	#[test]
	fn terminal_events_take_precedence_over_expired_startup() {
		let startup = Startup::new(Instant::now().saturating_sub(Duration::from_secs(5)));
		let signal = Signal::default();
		assert_eq!(signal.wait(startup.deadline), Event::Deadline);
		signal.notify(Event::Frame);
		signal.notify(Event::Borderless);
		signal.notify(Event::Closed);
		assert_eq!(signal.wait(startup.deadline), Event::Closed);
		signal.notify(Event::Stop);
		assert_eq!(signal.wait(startup.deadline), Event::Stop);
	}

	#[test]
	fn changes_go_out_at_most_once_per_interval() {
		let now = Instant::now();
		let interval = Duration::from_millis(20);
		let mut pace = Pace::new(interval, now);
		assert!(pace.take(now));
		// A display refreshing at 240 Hz offers a change every ~4 ms.
		let sent = (1..=50)
			.map(|step| now.saturating_add(Duration::from_millis(4 * step)))
			.filter(|&at| pace.take(at))
			.count();
		assert_eq!(sent, 10, "200 ms of changes at 50 fps");
		assert_eq!(pace.deadline(), now.saturating_add(Duration::from_millis(220)));
	}

	#[test]
	fn a_change_after_a_pause_goes_out_at_once() {
		let now = Instant::now();
		let interval = Duration::from_millis(20);
		let mut pace = Pace::new(interval, now);
		assert!(pace.take(now));
		let later = now.saturating_add(Duration::from_secs(3));
		assert!(pace.take(later));
		assert!(!pace.take(later.saturating_add(Duration::from_millis(19))));
		assert!(pace.take(later.saturating_add(interval)));
	}

	#[test]
	fn jitter_in_arrivals_and_wakeups_does_not_lower_the_rate() {
		let start = Instant::now();
		let micros = |step: u64| Duration::from_micros(step * 100);
		let interval = Duration::from_nanos(16_666_667);
		// Arrivals are 0-0.9 ms after their refresh, and wakeups 0-1 ms late.
		let arrival = |frame: u64| start.saturating_add(interval * frame as u32 + micros((frame * 7 + 9) % 10));
		let mut pace = Pace::new(interval, arrival(0));
		let (mut sent, mut pending) = (0, false);
		for frame in 0..=600u64 {
			let next = (frame < 600).then(|| arrival(frame));
			let wake = pace.deadline().saturating_add(micros(frame * 3 % 11));
			if pending && next.is_none_or(|next| wake < next) && pace.take(wake) {
				sent += 1;
				pending = false;
			}
			if let Some(next) = next {
				// A newer picture replaces one still waiting.
				pending = !pace.take(next);
				sent += usize::from(!pending);
			}
		}
		assert!(sent >= 598, "{sent} of 600 frames at 60 Hz");
	}

	#[test]
	fn a_first_frame_larger_than_its_surface_is_cut_to_it_and_then_reopens() {
		let now = Instant::now();
		let (mut opened, mut settle) = (None, None);
		let surface = Size::new(800, 600);
		let grown = Size::new(1000, 500);
		assert_eq!(observe(&mut opened, &mut settle, grown, surface, now), Settled::Open);
		assert_eq!(opened, Some(Size::new(800, 500)));
		// A still source sends nothing more, so the deadline alone must reopen it.
		let deadline = settle.as_ref().and_then(Settle::deadline).expect("a reopen is due");
		assert!(deadline > now);
		assert_eq!(
			observe(&mut opened, &mut settle, grown, surface, deadline),
			Settled::Changed
		);
	}

	#[test]
	fn a_first_frame_within_its_surface_keeps_its_size() {
		let now = Instant::now();
		let (mut opened, mut settle) = (None, None);
		let content = Size::new(640, 480);
		let surface = Size::new(800, 600);
		assert_eq!(observe(&mut opened, &mut settle, content, surface, now), Settled::Open);
		assert_eq!(opened, Some(content));
		assert_eq!(settle.as_ref().and_then(Settle::deadline), None);
	}

	#[test]
	fn a_reopen_waits_for_its_window_to_be_restored() {
		let signal = Signal::default();
		let mut polls = 0;
		assert!(wait_while_hidden(&signal, Duration::from_millis(1), || {
			polls += 1;
			polls < 4
		}));
		assert_eq!(polls, 4);
	}

	#[test]
	fn a_stop_ends_the_wait_for_a_window() {
		let signal = Signal::default();
		signal.notify(Event::Stop);
		assert!(!wait_while_hidden(&signal, Duration::from_secs(60), || true));
	}

	#[test]
	fn a_display_is_found_by_device_name_wherever_it_sorts() {
		let devices = [r"\\.\DISPLAY2".to_string(), r"\\.\DISPLAY1".to_string()];
		let position = |selector| display_position(selector, &devices);
		assert_eq!(position(Some(r"display:\\.\DISPLAY1")).unwrap(), 1);
		assert_eq!(position(Some(r"\\.\DISPLAY2")).unwrap(), 0);
		assert_eq!(position(None).unwrap(), 0);
		assert_eq!(position(Some("display:1")).unwrap(), 1);
		assert!(matches!(
			position(Some(r"display:\\.\DISPLAY9")),
			Err(Error::SourceUnavailable(_))
		));
	}

	#[test]
	fn the_capture_device_follows_the_default_adapter() {
		assert!(keeps_device(false, Some(1), Some(1)));
		assert!(!keeps_device(true, Some(1), Some(1)), "a lost device");
		assert!(!keeps_device(false, Some(1), Some(2)), "another default adapter");
		// An adapter that cannot be told says nothing against the device.
		assert!(keeps_device(false, None, Some(2)));
		assert!(keeps_device(false, Some(1), None));
		assert!(!keeps_device::<i32>(true, None, None));
	}

	#[test]
	fn a_mark_reopens_its_own_source_for_ten_seconds() {
		let at = Instant::now();
		let mark = Mark {
			source: "window:7".into(),
			at,
		};
		let after = |millis| at.saturating_add(Duration::from_millis(millis));
		assert!(is_reopen(Some(&mark), "window:7", at));
		assert!(is_reopen(Some(&mark), "window:7", after(10_000)));
		assert!(!is_reopen(Some(&mark), "window:7", after(10_001)));
		assert!(!is_reopen(Some(&mark), "window:8", at));
		assert!(!is_reopen(None, "window:7", at));
	}

	#[test]
	fn the_mark_is_kept_only_when_the_caller_will_open_again() {
		let codec = || Err(Error::codec(anyhow::anyhow!("transient")));
		let gone = || Err(Error::SourceUnavailable("closed".into()));
		for reopening in [false, true] {
			for delivered in [false, true] {
				// An end for a reopen, unless a stop asked for it.
				assert!(keeps_mark(&Ok(()), false, reopening, delivered));
				assert!(!keeps_mark(&Ok(()), true, reopening, delivered));
				for stopped in [false, true] {
					// Only a reopen that failed before its picture is retried.
					let retried = reopening && !delivered;
					assert_eq!(keeps_mark(&codec(), stopped, reopening, delivered), retried);
					assert!(!keeps_mark(&gone(), stopped, reopening, delivered));
				}
			}
		}
	}

	#[test]
	fn a_reopen_retries_a_display_that_is_missing() {
		let missing = || Error::SourceUnavailable("no display".into());
		assert!(matches!(missing_display(missing(), false), Error::SourceUnavailable(_)));
		assert!(matches!(missing_display(missing(), true), Error::Codec(_)));
		let denied = Error::PermissionDenied("denied".into());
		assert!(matches!(missing_display(denied, true), Error::PermissionDenied(_)));
	}

	#[test]
	fn selectors_preserve_native_ids_and_refuse_malformed_input() {
		assert_eq!(display_index(None).unwrap(), 0);
		assert_eq!(display_index(Some("display:2")).unwrap(), 2);
		assert_eq!(display_index(Some("2")).unwrap(), 2);
		assert_eq!(window_handle("window:1234").unwrap(), 1234);
		assert_eq!(window_handle("1234").unwrap(), 1234);
		for invalid in ["", "-1", "window:2", "display:"] {
			assert!(display_index(Some(invalid)).is_err());
		}
		for invalid in ["0", "window:0", "-1", "display:1"] {
			assert!(window_handle(invalid).is_err());
		}
	}

	#[test]
	fn stop_wakes_without_a_frame_or_polling_timeout() {
		let signal = Arc::new(Signal::default());
		let barrier = Arc::new(std::sync::Barrier::new(2));
		let worker = std::thread::spawn({
			let signal = signal.clone();
			let barrier = barrier.clone();
			move || {
				barrier.wait();
				signal.wait(None)
			}
		});
		barrier.wait();
		signal.notify(Event::Stop);
		assert_eq!(worker.join().unwrap(), Event::Stop);
	}

	#[test]
	fn terminal_events_win_over_queued_frames_and_access_callbacks() {
		let signal = Signal::default();
		signal.notify(Event::Frame);
		signal.notify(Event::Borderless);
		signal.notify(Event::Closed);
		assert_eq!(signal.wait(None), Event::Closed);
		signal.notify(Event::Stop);
		assert_eq!(signal.wait(None), Event::Stop);
	}

	#[test]
	fn notifications_are_retained_and_frames_coalesce() {
		let signal = Signal::default();
		signal.notify(Event::Frame);
		signal.notify(Event::Frame);
		signal.notify(Event::Borderless);
		assert_eq!(signal.wait(None), Event::Borderless);
		assert_eq!(signal.wait(None), Event::Frame);
		assert_eq!(signal.wait(Some(Instant::now())), Event::Deadline);
	}
}
