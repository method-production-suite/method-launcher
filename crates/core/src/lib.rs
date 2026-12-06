//! Method Launcher's logic, with no window and no network: the built-in catalog of the
//! suite's apps (`catalog`), the systems and the per-system traits (`platform`), version
//! comparison (`version`), release checksums (`checksums`), the macOS checks a downloaded app
//! must pass before it is copied (`verify`, `macho`), which of its own releases the launcher may
//! move to (`own_update`) and the hosts it may reach (`net`). The rules behind each are in docs/spec.md.

pub mod catalog;
pub mod checksums;
pub mod macho;
pub mod net;
pub mod own_update;
pub mod platform;
pub mod recent;
pub mod release;
pub mod verify;
pub mod version;
