//! Guards `common::listener_port()`: the ports tests give their listeners do
//! not repeat in one process and stay below the ephemeral ranges (#1681).

use crate::common;
use std::collections::HashSet;

#[test]
fn listener_ports_are_distinct_and_below_the_ephemeral_ranges() {
    let mut seen = HashSet::new();
    for _ in 0..100 {
        let port = common::listener_port();
        assert!(port < 32_768, "port {port} is in an ephemeral range");
        assert!(seen.insert(port), "port {port} was handed out twice");
    }
}
