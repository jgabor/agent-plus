//! The virtio-MMIO transport and its virtqueues.

mod mem;
mod mmio;
mod queue;

pub use mem::{BLOCK_SIZE, Mem};
pub use mmio::Transport;
pub use queue::{Buffer, Chain, Queue, QueueError};
