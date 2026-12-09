//! Compiled per-channel collection planning and capability-fenced caching.

pub(crate) mod plan;

#[cfg(test)]
#[path = "../../tests/unit/collection_planner.rs"]
mod tests;
