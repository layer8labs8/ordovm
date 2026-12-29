//! Android guest support for OrdoVM.
//!
//! - [`kernel_config`]: the kernel configuration Android needs on OrdoVM hardware.
//! - [`kernel_build`]: builds that kernel inside an OrdoVM Debian builder VM.
//! - [`system`]: gets the Android that devices are copies of.
//! - [`probe`]: boots a kernel on OrdoVM and verifies binder, input, GPU and network.

pub mod android_disk;
pub mod boot;
pub mod devices;
pub mod kernel_build;
pub mod kernel_config;
pub mod probe;
pub mod system;
