#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![cfg_attr(
    test,
    expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic when verification fails"
    )
)]

/// Detection and resolution for AI coding agent execution environments.
pub mod agent;
/// Application configuration loading, builder, and runtime settings.
pub mod configuration;
/// Error types for core configuration, profile, and keystore operations.
pub mod error;
/// Operating system keystore abstraction for storing connection profile secrets.
pub mod keystore;
/// Named connection profile storage, policy overrides, and URL secret resolution.
pub mod profile;
mod theme;

pub use agent::{
    AgentMode, DetectedAgent, detect_agent, detect_agent_with, resolve_agent_mode,
    resolve_agent_output_format,
};
pub use configuration::{
    Configuration, ConfigurationBuilder, EchoMode, EditMode, LocalProgressGuard, ProgressGuard,
    is_progress_suppressed, parse_duration, restrict_file_permissions, suppress_local_progress,
    suppress_progress,
};
pub use error::{Error, Result};
pub use keystore::{MemoryKeystore, OsKeystore, SecretStore};
pub use profile::{
    Profile, ProfileStore, SECRET_PLACEHOLDER, extract_url_secret, has_secret_placeholder,
    inject_url_secret, redact_url, try_inject_url_secret, url_preserves_secret_target,
    validate_profile_name,
};
