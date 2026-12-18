//! Wire subset of the Android SDK's android.emulation.control.EmulatorController.
use prost::Message;

#[derive(Clone, Copy, PartialEq, Message)]
pub(super) struct Status {
    #[prost(bool, tag = "3")]
    pub booted: bool,
}

#[derive(Clone, Copy, PartialEq, Message)]
pub(super) struct Rotation {
    #[prost(int32, tag = "1")]
    pub value: i32,
}

#[derive(Clone, Copy, PartialEq, Message)]
pub(super) struct ImageFormat {
    #[prost(int32, tag = "1")]
    pub format: i32,
    #[prost(message, optional, tag = "2")]
    pub rotation: Option<Rotation>,
    #[prost(uint32, tag = "3")]
    pub width: u32,
    #[prost(uint32, tag = "4")]
    pub height: u32,
}

impl ImageFormat {
    pub(super) fn rgba() -> Self {
        Self {
            format: 1,
            ..Self::default()
        }
    }
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct Image {
    #[prost(message, optional, tag = "1")]
    pub format: Option<ImageFormat>,
    #[prost(bytes = "bytes", tag = "4")]
    pub pixels: prost::bytes::Bytes,
    #[prost(uint32, tag = "5")]
    pub sequence: u32,
    #[prost(uint64, tag = "6")]
    pub timestamp_us: u64,
}

#[derive(Clone, Copy, Eq, PartialEq, Message)]
pub(super) struct AudioFormat {
    #[prost(uint64, tag = "1")]
    pub rate: u64,
    #[prost(int32, tag = "2")]
    pub channels: i32,
    #[prost(int32, tag = "3")]
    pub format: i32,
}

pub(super) const STEREO: AudioFormat = AudioFormat {
    rate: 48_000,
    channels: 1,
    format: 1,
};

#[derive(Clone, PartialEq, Message)]
pub(super) struct Audio {
    #[prost(message, optional, tag = "1")]
    pub format: Option<AudioFormat>,
    #[prost(uint64, tag = "2")]
    pub timestamp_us: u64,
    #[prost(bytes, tag = "3")]
    pub samples: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Message)]
pub(super) struct Touch {
    #[prost(int32, tag = "1")]
    pub x: i32,
    #[prost(int32, tag = "2")]
    pub y: i32,
    #[prost(int32, tag = "3")]
    pub id: i32,
    #[prost(int32, tag = "4")]
    pub pressure: i32,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct TouchEvent {
    #[prost(message, repeated, tag = "1")]
    pub touches: Vec<Touch>,
}

#[derive(Clone, Copy, PartialEq, Message)]
pub(super) struct Mouse {
    #[prost(int32, tag = "1")]
    pub x: i32,
    #[prost(int32, tag = "2")]
    pub y: i32,
    #[prost(int32, tag = "3")]
    pub buttons: i32,
}

#[derive(Clone, Copy, PartialEq, Message)]
pub(super) struct Wheel {
    #[prost(int32, tag = "1")]
    pub dx: i32,
    #[prost(int32, tag = "2")]
    pub dy: i32,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct Key {
    #[prost(int32, tag = "1")]
    pub code_type: i32,
    #[prost(int32, tag = "2")]
    pub action: i32,
    #[prost(int32, tag = "3")]
    pub code: i32,
    #[prost(string, tag = "5")]
    pub text: String,
}
