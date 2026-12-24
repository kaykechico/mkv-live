// Copyright 2022 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use kodecs_h264::{Marking, NaluHeader, NaluType, PicOrderCnt, SliceHeader};

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum Reference {
	#[default]
	None,
	ShortTerm,
	LongTerm,
}

/// A progressive frame, as the reference marking and output processes see it.
#[derive(Debug, Default)]
pub struct PictureData {
	pub top_field_order_cnt: i32,
	pub bottom_field_order_cnt: i32,
	pub pic_order_cnt: i32,
	pub pic_order_cnt_msb: i32,
	pub pic_order_cnt_lsb: i32,
	pub delta_pic_order_cnt_bottom: i32,
	pub delta_pic_order_cnt0: i32,
	pub delta_pic_order_cnt1: i32,

	pub pic_num: i32,
	pub long_term_pic_num: u32,
	pub frame_num: u32,
	pub frame_num_offset: u32,
	pub frame_num_wrap: i32,
	pub long_term_frame_idx: u32,

	pub nal_ref_idc: u8,
	pub idr: bool,
	reference: Reference,

	// Does memory management op 5 needs to be executed after this
	// picture has finished decoding?
	pub has_mmco_5: bool,

	// Created by the decoding process for gaps in frame_num.
	// Not for decode or output.
	pub nonexisting: bool,

	// The slice header's reference marking, run once this picture has
	// finished decoding; `None` for a non-reference picture.
	pub marking: Option<Marking>,
}

impl PictureData {
	pub fn new_non_existing(frame_num: u32) -> Self {
		PictureData {
			frame_num,
			nonexisting: true,
			nal_ref_idc: 1,
			pic_num: frame_num as i32,
			reference: Reference::ShortTerm,
			..Default::default()
		}
	}

	/// Creates the picture the slice with header `hdr`, in the NAL unit `nal`, starts.
	pub fn new_from_slice(hdr: &SliceHeader, nal: NaluHeader, poc: &PicOrderCnt) -> Self {
		let reference = match nal.ref_idc {
			0 => Reference::None,
			_ => Reference::ShortTerm,
		};

		let (pic_order_cnt_lsb, delta_pic_order_cnt_bottom, delta_pic_order_cnt0, delta_pic_order_cnt1) = match poc {
			// The slice header bounds the LSB below 2^16.
			PicOrderCnt::Lsb { .. } => (hdr.pic_order_cnt_lsb as i32, hdr.delta_pic_order_cnt_bottom, 0, 0),
			PicOrderCnt::Cycle { .. } => (0, 0, hdr.delta_pic_order_cnt[0], hdr.delta_pic_order_cnt[1]),
			PicOrderCnt::Decode => (0, 0, 0, 0),
		};

		PictureData {
			pic_order_cnt_lsb,
			delta_pic_order_cnt_bottom,
			delta_pic_order_cnt0,
			delta_pic_order_cnt1,
			// Below MaxFrameNum, at most 2^16.
			pic_num: hdr.frame_num as i32,
			frame_num: hdr.frame_num,
			nal_ref_idc: nal.ref_idc,
			idr: nal.type_ == NaluType::SliceIdr,
			reference,
			marking: hdr.marking.clone(),
			..Default::default()
		}
	}

	/// Whether the current picture is a reference, either ShortTerm or LongTerm.
	pub fn is_ref(&self) -> bool {
		!matches!(self.reference, Reference::None)
	}

	/// Returns a reference to the picture's Reference
	pub fn reference(&self) -> &Reference {
		&self.reference
	}

	/// Mark the picture as a reference picture.
	pub fn set_reference(&mut self, reference: Reference) {
		tracing::debug!(
			frame_num = self.frame_num,
			poc = self.pic_order_cnt,
			?reference,
			"set reference"
		);
		self.reference = reference;
	}

	pub fn pic_num_f(&self, max_pic_num: i32) -> i32 {
		if !matches!(self.reference(), Reference::LongTerm) {
			self.pic_num
		} else {
			max_pic_num
		}
	}

	/// `LongTermPicNumF` (8-38), given `MaxLongTermFrameIdx + 1`, zero for "no long-term frame indices".
	pub fn long_term_pic_num_f(&self, max_long_term_frame_idx_plus1: u32) -> u64 {
		if matches!(self.reference(), Reference::LongTerm) {
			u64::from(self.long_term_pic_num)
		} else {
			2 * u64::from(max_long_term_frame_idx_plus1)
		}
	}
}
