//! CPU statistics for every thread in the Strom process.

use crate::FlowId;
use serde::{Deserialize, Serialize};

#[cfg(feature = "openapi")]
use utoipa::ToSchema;

/// CPU use of one OS thread in the Strom process.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ProcessThreadCpu {
    /// Native thread ID (OS-specific)
    pub thread_id: u64,
    /// Thread name as the OS reports it (Linux truncates it to 15 characters)
    pub name: String,
    /// CPU usage over the sampling window, where 100 is one fully used core
    pub cpu_usage: f32,
    /// GStreamer element that owns the thread, when it is in the thread registry
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element_name: Option<String>,
    /// Flow the thread belongs to, when it is in the thread registry
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, format = Uuid))]
    pub flow_id: Option<FlowId>,
    /// Block the element is inside, when it is in the thread registry
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_id: Option<String>,
}

/// CPU use of the Strom process: the total and one entry per OS thread.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ProcessThreadStats {
    /// CPU usage of the whole process over the sampling window, where 100 is one
    /// fully used core. Includes threads that have exited, so it is at least the
    /// sum of the listed threads.
    pub process_cpu_usage: f32,
    /// True when `threads` is filled in on this platform. False means per-thread
    /// numbers are not available here, and an empty `threads` does not mean the
    /// process has no threads.
    pub per_thread_available: bool,
    /// One entry per live OS thread. Empty when `per_thread_available` is false.
    pub threads: Vec<ProcessThreadCpu>,
    /// Length of the window the percentages are averaged over, in milliseconds
    pub window_ms: u64,
    /// Timestamp when this snapshot was taken (Unix timestamp in milliseconds)
    pub timestamp: i64,
}
