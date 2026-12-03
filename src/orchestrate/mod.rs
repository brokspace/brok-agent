//! Model orchestration (ADR 0022 in brokspace/brok): choosing models by role
//! and, in later steps, running bounded workflows with them. Off unless
//! `shards.brok-agent.settings.orchestration.enabled` is true, and then it
//! only decides; it never runs tools or commands.

pub mod classifier;
#[cfg(feature = "onnx")]
mod e5;
pub mod routing;
pub mod workflow;
