#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(super) use macos::Encoder;
#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub(super) use windows::Encoder;

pub(super) struct Encoded {
    pub(super) data: Vec<u8>,
    pub(super) pts_us: u64,
}
