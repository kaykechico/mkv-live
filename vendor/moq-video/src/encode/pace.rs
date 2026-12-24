//! [`Pace`]: the frame rate each encoder budgets its pictures by.
//!
//! Rate control gives each picture the bitrate over the declared frame rate, and capture only delivers new pictures, so
//! a source slower than declared would get a fraction of the bitrate. Every backend asks here, then tells its encoder
//! however that encoder takes a change in flight.

use std::collections::VecDeque;
use std::time::Duration;

use moq_net::Timestamp;

use crate::FrameRate;

/// The span a source's frame rate is counted over.
const RATE_WINDOW: Duration = Duration::from_millis(500);
/// A longer gap is a break in the source, not a slow one: a still screen is repeated every 50 ms.
const RATE_BREAK: Duration = Duration::from_secs(1);
/// Short gaps in a row that put the rate back up at once, and the fewest a rate is measured from: one alone is uneven
/// pacing, or one late picture after a break.
const RATE_RISE: usize = 3;

/// The frame rate to budget the picture at `pts` for, `seen` holding the times of the ones before it. Rate control
/// gives each picture the bitrate over this, so a source slower than declared would get only a fraction of it.
/// 70% of `declared` or more counts as `declared`, and half of it is the floor, which bounds the burst after a stall.
fn measured_rate(seen: &mut VecDeque<Duration>, pts: Duration, declared: u32) -> u32 {
	if !seen.back().is_some_and(|&last| pts > last && pts - last <= RATE_BREAK) {
		seen.clear();
	}
	seen.push_back(pts);
	// The newest picture a window old or older stays, as the start of the count.
	while seen.len() > RATE_RISE + 1 && pts - seen[1] >= RATE_WINDOW {
		seen.pop_front();
	}
	let intervals = seen.len() - 1;
	if intervals < RATE_RISE {
		return declared;
	}
	let full = |count: usize, span: Duration| span.as_secs_f64() * f64::from(declared) * 0.7 <= count as f64;
	let span = pts - seen[0];
	if full(intervals, span) {
		return declared;
	}
	if (intervals - RATE_RISE..intervals).all(|i| full(1, seen[i + 1] - seen[i])) {
		// The slow gaps before the rise go, or the next uneven gap would bring the rate back down.
		seen.drain(..intervals - RATE_RISE);
		return declared;
	}
	((intervals as f64 / span.as_secs_f64()).round() as u32).max(declared.div_ceil(2))
}
/// Changing the rate itself makes radeonsi overshoot, so a step of 2 fps or less keeps the one it has.
fn held_rate(previous: u32, measured: u32) -> u32 {
	if previous.abs_diff(measured) <= 2 {
		previous
	} else {
		measured
	}
}
/// The frame rate the rate control is told: `measured` while pictures spend three quarters or more of what `declared`
/// gives each, `spent` being their bytes on average. Rate control banks what a cheap picture leaves and spends it on
/// the next busy ones, so the larger budget of a slow source would double that burst after a still stretch.
fn budgeted_rate(spent: u64, bitrate: u32, declared: u32, measured: u32) -> u32 {
	if spent * 8 * u64::from(declared) * 4 >= u64::from(bitrate) * 3 {
		measured
	} else {
		declared
	}
}

/// One encoder's view of its source.
pub(super) struct Pace {
	declared: u32,
	/// Times of the latest pictures, and the frame rate they give. See [`measured_rate`].
	seen: VecDeque<Duration>,
	measured: u32,
	/// Bytes of the latest P pictures, averaged. See [`budgeted_rate`].
	spent: u64,
}

impl Pace {
	pub fn new(declared: u32) -> Self {
		Self {
			declared,
			seen: VecDeque::new(),
			measured: declared,
			spent: 0,
		}
	}

	/// The time of the next picture.
	pub fn picture(&mut self, at: Timestamp) {
		if let Ok(at) = Duration::try_from(at) {
			self.measured = held_rate(self.measured, measured_rate(&mut self.seen, at, self.declared));
		}
	}

	/// What a coded picture took.
	pub fn coded(&mut self, bytes: usize, keyframe: bool) {
		if !keyframe {
			self.spent = (self.spent * 7 + bytes as u64) / 8;
		}
	}

	/// The frame rate to budget the next picture for at `bitrate`: the declared one, or down to half of it.
	pub fn rate(&self, bitrate: u32) -> u32 {
		budgeted_rate(self.spent, bitrate, self.declared, self.measured)
	}
}

/// How long the sample of a picture budgeted at `rate` lasts, in the 100 ns units of Media Foundation, whose MFTs learn
/// a source's rate from nothing else: the configured `framerate`'s own tick while the source keeps up.
#[cfg_attr(not(target_os = "windows"), allow(dead_code, reason = "Media Foundation's clock"))]
pub(super) fn sample_duration(rate: u32, framerate: FrameRate) -> i64 {
	const SECOND: i64 = 10_000_000;
	match rate < framerate.rounded() {
		true => SECOND / i64::from(rate.max(1)),
		false => SECOND * i64::from(framerate.denominator()) / i64::from(framerate.numerator()),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_budgeted_rate_follows_the_pictures() {
		// Pictures `gaps` microseconds apart, and what each was budgeted at.
		fn run(seen: &mut VecDeque<Duration>, at: &mut u64, gaps: &[u64], declared: u32) -> Vec<u32> {
			gaps.iter()
				.map(|gap| {
					*at += gap;
					measured_rate(seen, Duration::from_micros(*at), declared)
				})
				.collect()
		}
		let steady = |gap, declared| *run(&mut VecDeque::new(), &mut 0, &[gap; 90], declared).last().unwrap();
		assert_eq!(steady(16_667, 60), 60);
		// 45 is 70% or more of 60, so it counts as 60; 40 and 35 do not.
		assert_eq!(steady(22_222, 60), 60);
		assert_eq!(steady(25_000, 60), 40);
		assert_eq!(steady(28_571, 60), 35);
		assert_eq!(steady(33_333, 60), 30);
		// Half the declared rate is the floor.
		assert_eq!(steady(50_000, 60), 30);
		assert_eq!(steady(250_000, 60), 30);
		// The 480p rung declares 40 and gets every second frame of 60.
		assert_eq!(steady(33_333, 40), 40);
		assert_eq!(steady(50_000, 40), 20);

		let (mut seen, mut at) = (VecDeque::new(), 0);
		let first = run(&mut seen, &mut at, &[16_667; 60], 60);
		assert!(
			first.iter().all(|r| *r == 60),
			"the first picture and a steady 60: {first:?}"
		);
		// Falls over half a second, not on the first late picture.
		let falling = run(&mut seen, &mut at, &[50_000; 12], 60);
		assert_eq!((falling[0], falling[11]), (60, 30), "{falling:?}");
		// Back up on the third short gap: from 20 to 60.
		assert_eq!(run(&mut seen, &mut at, &[16_667; 4], 60), [30, 30, 60, 60]);
		// A still screen repeats at 20 a second for 10 s: the floor, half of the declared rate. Then it moves.
		assert_eq!(*run(&mut seen, &mut at, &[50_000; 200], 60).last().unwrap(), 30);
		assert_eq!(run(&mut seen, &mut at, &[16_667; 4], 60), [30, 30, 60, 60]);
		// Uneven pacing around 60 stays at 60.
		let uneven = run(&mut seen, &mut at, &[8_000, 25_000].repeat(30), 60);
		assert!(uneven.iter().all(|r| *r == 60), "{uneven:?}");

		// Uneven pacing around 30 never goes near 60: gaps of 25 to 42 ms, and a 60 Hz compositor showing a 30 fps game.
		let mut x = 1u32;
		let jitter: Vec<u64> = (0..2_000)
			.map(|_| {
				x ^= x << 13;
				x ^= x >> 17;
				x ^= x << 5;
				25_000 + u64::from(x) % 17_001
			})
			.collect();
		for gaps in [
			jitter,
			[16_667, 50_000, 16_667, 16_667, 50_000, 50_000].repeat(100),
			[25_000, 42_000].repeat(100),
		] {
			let rates = run(&mut VecDeque::new(), &mut 0, &gaps, 60);
			// Past the first half second, which has too little to go on.
			let (low, high) = (rates[20..].iter().min().unwrap(), rates[20..].iter().max().unwrap());
			assert!(*low >= 30 && *high <= 36, "{low} to {high}");
		}

		// 40 fps on a 60 Hz display alternates one and two refreshes: no run of short gaps, so no jump to 60.
		let rates = run(&mut VecDeque::new(), &mut 0, &[16_667, 33_333].repeat(100), 60);
		let (low, high) = (rates[20..].iter().min().unwrap(), rates[20..].iter().max().unwrap());
		assert!(*low >= 39 && *high <= 41, "{low} to {high}");
		// Two short gaps among 30 fps ones are not enough either.
		let (mut seen, mut at) = (VecDeque::new(), 0);
		run(&mut seen, &mut at, &[33_333; 30], 60);
		let pair = run(&mut seen, &mut at, &[16_667, 16_667, 33_333, 33_333], 60);
		assert!(pair.iter().all(|r| *r <= 34), "{pair:?}");
		// Fewer than three gaps say nothing yet, so one late picture after a break does not lower the rate.
		assert_eq!(
			run(&mut VecDeque::new(), &mut 0, &[0, 40_000, 40_000, 40_000], 60),
			[60, 60, 60, 30]
		);

		// A repeated time, one going back and a break say nothing about the rate.
		let (mut seen, mut at) = (VecDeque::new(), 0);
		run(&mut seen, &mut at, &[33_333; 30], 60);
		for pts in [
			Duration::from_micros(at),
			Duration::from_micros(at - 100_000),
			Duration::from_secs(3_600),
			Duration::MAX,
			Duration::ZERO,
		] {
			assert_eq!(measured_rate(&mut seen, pts, 60), 60, "{pts:?}");
		}

		// The edges: 42 is 70% of 60 and 41 is not, an odd rate has its floor rounded up, and 0 or 1 pass through.
		assert_eq!(steady(23_809, 60), 60);
		assert_eq!(steady(24_390, 60), 41);
		assert_eq!(steady(250_000, 25), 13);
		assert_eq!((steady(250_000, 1), steady(250_000, 0), steady(1, 0)), (1, 0, 0));
		// A gap of exactly a second is still the source being slow; a microsecond more is a break.
		for (gap, rate) in [(1_000_000, 30), (1_000_001, 60)] {
			let (mut seen, mut at) = (VecDeque::new(), 0);
			run(&mut seen, &mut at, &[33_333; 30], 60);
			assert_eq!(run(&mut seen, &mut at, &[gap], 60), [rate], "{gap}");
		}
	}

	#[test]
	fn a_step_of_two_keeps_the_rate() {
		assert_eq!((held_rate(30, 32), held_rate(32, 30)), (30, 32));
		assert_eq!((held_rate(30, 33), held_rate(33, 30), held_rate(30, 60)), (33, 30, 60));
	}

	#[test]
	fn the_slow_budget_waits_for_busy_pictures() {
		// 8 Mbit/s at 60 is 16,666 bytes a picture, three quarters of it 12,500.
		let rate = |spent| budgeted_rate(spent, 8_000_000, 60, 30);
		assert_eq!([rate(0), rate(12_499), rate(12_500), rate(40_000)], [60, 60, 30, 30]);
		assert_eq!(budgeted_rate(40_000, 8_000_000, 60, 60), 60);
	}

	/// The declared rate until pictures are both slow and busy.
	#[test]
	fn a_slow_busy_source_is_budgeted_at_its_rate() {
		let at = |step: u64| Timestamp::from_micros(step * 33_333).unwrap();
		let mut pace = Pace::new(60);
		for step in 0..30 {
			pace.picture(at(step));
		}
		// Slow, but nothing spent yet.
		assert_eq!(pace.rate(8_000_000), 60);
		for _ in 0..30 {
			pace.coded(16_000, false);
		}
		assert_eq!(pace.rate(8_000_000), 30);
		// Keyframes say nothing about what the other pictures spend.
		let spent = pace.spent;
		pace.coded(1_000_000, true);
		assert_eq!(pace.spent, spent);
		// The same pictures no longer fill a doubled budget.
		assert_eq!(pace.rate(16_000_000), 60);
	}

	#[test]
	fn a_slower_source_lasts_longer_per_sample() {
		let at = |rate, numerator, denominator| sample_duration(rate, FrameRate::new(numerator, denominator).unwrap());
		assert_eq!(
			(at(60, 60, 1), at(40, 60, 1), at(30, 60, 1)),
			(166_666, 250_000, 333_333)
		);
		// A fractional rate keeps its own tick until the source is slower.
		assert_eq!((at(30, 30_000, 1_001), at(15, 30_000, 1_001)), (333_666, 666_666));
	}
}
