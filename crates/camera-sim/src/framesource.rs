//! Live-view frame sources. The engine pulls frames independently of the
//! command channel, so control operations never stall the stream.

use std::sync::Arc;

/// A source of JPEG frames for the live-view socket.
pub trait FrameSource: Send {
    fn next_frame(&mut self) -> Option<Vec<u8>>;
}

/// Cycles through a fixed set of frames (e.g. a directory of MJPEG frames).
pub struct LoopingFrameSource {
    frames: Arc<[Vec<u8>]>,
    idx: usize,
}

impl LoopingFrameSource {
    pub fn new(frames: Vec<Vec<u8>>) -> Self {
        Self::from_shared(frames.into())
    }

    /// Start a fresh cursor over an already loaded set of frames.
    pub fn from_shared(frames: Arc<[Vec<u8>]>) -> Self {
        Self { frames, idx: 0 }
    }
}

impl FrameSource for LoopingFrameSource {
    fn next_frame(&mut self) -> Option<Vec<u8>> {
        if self.frames.is_empty() {
            return None;
        }
        let f = self.frames[self.idx % self.frames.len()].clone();
        self.idx += 1;
        Some(f)
    }
}
