// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]

use systemd_resource_control::{parse_byte_limit, parse_cpu_quota};

#[test]
fn parse_byte_limit_and_cpu_quota() {
    // Arrange & Act & Assert
    assert!(parse_byte_limit("512M").is_some());
    assert!(parse_byte_limit("2G").is_some());
    assert!(parse_cpu_quota("50%").is_some());
    assert!(parse_byte_limit("not-a-size").is_none());
}
