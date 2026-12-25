pub mod common;
pub mod error;
pub mod harness;
#[cfg(not(target_arch = "wasm32"))]
pub mod local;
#[cfg(feature = "search")]
pub mod search;
pub mod text;
mod transcript;

#[cfg(feature = "wasm")]
mod wasm;

pub use error::{Error, Result};
pub use transcript::{
    Codec, Common, CropError, Discovered, Harness, HarnessId, Saved, Span, Store, TextCodec,
    Transcript, convert,
};
