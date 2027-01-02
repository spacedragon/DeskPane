//! Isolated single-application catalog, safe launcher, window ownership tree,
//! and per-window remote sessions (P3).

pub mod backend;
pub mod geometry;
pub mod ownership;
pub mod registry;
pub mod session;
#[cfg(windows)]
pub mod windows;

pub use backend::{
    create_default_remote_app_backend, LaunchError, MockRemoteAppBackend, MockRemoteAppState,
    RemoteAppBackend, UnsupportedRemoteAppBackend, WindowInspection,
};
pub use ownership::{HitTestOutcome, WindowNode};
pub use registry::{
    ControlDispatch, ControlGrant, ControlRevokeHook, GenerationBoundReader, RemoteAppRegistry,
};
pub use session::{handle_app_catalog_session, handle_remote_app_session};
