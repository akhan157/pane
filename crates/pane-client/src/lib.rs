//! The client side of a Pane session, independent of any platform: used by the Android app and by
//! the benchmark. Decoding is behind [`VideoSink`], the user interface behind [`Events`].

mod cursor;
mod order;
mod session;
mod stats;

pub use order::{Arrival, Frame};
pub use session::{
    AudioSink, Client, ClientConfig, ClientEvent, EndReason, Events, Feedback, StreamConfig,
    VideoSink,
};
pub use stats::{Stats, StatsTracker};
