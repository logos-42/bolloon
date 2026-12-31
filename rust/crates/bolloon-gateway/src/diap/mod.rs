//! DIAP 平台模块（直连 iroh，需 `diap-backend` 特征）。

pub mod protocol;

#[cfg(feature = "diap-backend")]
mod platform;

#[cfg(feature = "diap-backend")]
pub use platform::{DiapPlatform, DiapSender, platform_from_config};
