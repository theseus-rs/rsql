#![cfg_attr(doc, doc = include_str!("../README.md"))]

/// Detection and resolution for AI coding agent execution environments.
pub mod agent;
/// Application configuration loading, builder, and runtime settings.
pub mod configuration;

pub use agent::{
    AgentMode, DetectedAgent, detect_agent, detect_agent_with, resolve_agent_mode,
    resolve_agent_output_format,
};
pub use configuration::{Configuration, ConfigurationBuilder, EchoMode, EditMode, parse_duration};
