//! When the MediaCodec decoder waits for the picture of the access unit it was just given, instead of
//! leaving it in the codec until the next one arrives. Pure, so that `rustc --test` runs it on a PC.

use std::time::Duration;

/// A unit asked for this soon after the one before was already in line: the stream is catching up.
const QUEUED: Duration = Duration::from_millis(3);
/// This many pictures in a row that did not come in time, and the decoder is taken to hold them back.
const MISSES: u32 = 3;
/// Units that go by without waiting before it tries again, about 5 s at 60 fps.
const RETRY: u32 = 300;

/// What the decoder has shown since it opened or was last flushed.
#[derive(Debug, Default)]
pub(crate) struct Wait {
	/// A first picture came out, which a codec still starting up does not owe in time.
	started: bool,
	misses: u32,
	/// Units gone by since it gave up.
	skipped: u32,
}

impl Wait {
	/// Whether to wait for the picture of the unit going in. `gap` is the time since the decoder was done with the
	/// one before, `None` for the first. Call it once for every unit.
	pub(crate) fn wanted(&mut self, gap: Option<Duration>) -> bool {
		if self.gave_up() {
			self.skipped += 1;
			if self.skipped < RETRY {
				return false;
			}
			// Another try, which one more miss ends: joining mid group queues units, and the first waits fall behind.
			self.skipped = 0;
			self.misses = MISSES - 1;
		}
		gap.is_none_or(|gap| gap >= QUEUED)
	}

	/// Whether too many pictures were late for it to wait.
	pub(crate) fn gave_up(&self) -> bool {
		self.misses >= MISSES
	}

	/// A picture came out, whichever unit's it was.
	pub(crate) fn picture(&mut self) {
		self.started = true;
	}

	/// Whether the picture waited for came in time.
	pub(crate) fn ended(&mut self, arrived: bool) {
		if arrived {
			self.misses = 0;
		} else if self.started {
			self.misses += 1;
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const NEXT_FRAME: Option<Duration> = Some(Duration::from_millis(12));

	/// One that showed a picture and then was late every time.
	fn holding() -> Wait {
		let mut wait = Wait::default();
		wait.picture();
		for _ in 0..MISSES {
			wait.ended(false);
		}
		wait
	}

	#[test]
	fn waits_only_with_nothing_in_line() {
		let mut wait = Wait::default();
		assert!(wait.wanted(None));
		assert!(wait.wanted(NEXT_FRAME));
		// Asked again at once: the unit was already in line.
		assert!(!wait.wanted(Some(Duration::from_micros(400))));
	}

	#[test]
	fn gives_up_on_a_decoder_that_holds_pictures() {
		let mut wait = Wait::default();
		// A codec still starting up owes nothing yet.
		for _ in 0..10 {
			wait.ended(false);
		}
		assert!(wait.wanted(NEXT_FRAME));
		wait.picture();
		wait.ended(false);
		wait.ended(false);
		// One that arrives in time starts the count again.
		wait.ended(true);
		wait.ended(false);
		wait.ended(false);
		assert!(wait.wanted(NEXT_FRAME));
		wait.ended(false);
		assert!(wait.gave_up());
		assert!(!wait.wanted(NEXT_FRAME));
		// A flush starts over, with a new `Wait`.
		assert!(Wait::default().wanted(NEXT_FRAME));
	}

	#[test]
	fn tries_again_after_a_while() {
		let mut wait = holding();
		for _ in 1..RETRY {
			assert!(!wait.wanted(NEXT_FRAME));
		}
		assert!(wait.wanted(NEXT_FRAME));
		// Still holding: one miss is enough.
		wait.ended(false);
		assert!(!wait.wanted(NEXT_FRAME));
		for _ in 2..RETRY {
			assert!(!wait.wanted(NEXT_FRAME));
		}
		assert!(wait.wanted(NEXT_FRAME));
		// It caught up: three misses in a row again.
		wait.ended(true);
		wait.ended(false);
		wait.ended(false);
		assert!(wait.wanted(NEXT_FRAME));
	}
}
