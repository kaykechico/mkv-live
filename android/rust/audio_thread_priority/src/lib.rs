//! The one type cpal names on Android, where nothing ever makes it: AAudio gets its real time thread itself.

/// Never made.
#[derive(Debug)]
pub enum AudioThreadPriorityError {}

impl std::fmt::Display for AudioThreadPriorityError {
    fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {}
    }
}

impl std::error::Error for AudioThreadPriorityError {}
