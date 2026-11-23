// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock
//! Helpers for NotificationMessage types
use crate::{date_time::DateTime, NotificationMessage};

impl NotificationMessage {
    /// Construct an allocation-free keep-alive with the caller's original sequence and time.
    pub fn keep_alive(sequence_number: u32, publish_time: DateTime) -> Self {
        Self {
            sequence_number,
            publish_time,
            notification_data: None,
        }
    }
}
