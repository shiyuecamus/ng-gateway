//! Native MC binary frame, address, planning and association facts without SDK or I/O.

#![forbid(unsafe_code)]

pub mod error;
pub mod frame;

pub mod command;
pub mod device;
pub mod planner;
pub mod random;
pub mod transaction;
