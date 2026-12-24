// Copyright 2022 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use thiserror::Error;

use crate::bindings;

/// A `VAGenericValue`, carrying the integer member, the only one this crate reads.
#[derive(Debug)]
pub enum GenericValue {
	/// VAGenericValueTypeInteger
	Integer(i32),
	/// VAGenericValueTypeFloat
	Float,
	/// VAGenericValueTypePointer
	Pointer,
	/// VAGenericValueTypeFunc
	Func,
}

#[derive(Debug, Error)]
pub enum GenericValueError {
	#[error("unexpected VAGenericValueType {0}")]
	UnexpectedType(u32),
}

impl TryFrom<bindings::VAGenericValue> for GenericValue {
	type Error = GenericValueError;

	fn try_from(value: bindings::VAGenericValue) -> Result<Self, Self::Error> {
		match value.type_ {
			// Safe because the type says the union holds its integer member.
			bindings::VAGenericValueType::VAGenericValueTypeInteger => Ok(Self::Integer(unsafe { value.value.i })),
			bindings::VAGenericValueType::VAGenericValueTypeFloat => Ok(Self::Float),
			bindings::VAGenericValueType::VAGenericValueTypePointer => Ok(Self::Pointer),
			bindings::VAGenericValueType::VAGenericValueTypeFunc => Ok(Self::Func),
			_ => Err(GenericValueError::UnexpectedType(value.type_)),
		}
	}
}
