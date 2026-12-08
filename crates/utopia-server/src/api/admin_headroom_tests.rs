//! 系统部署页上的 `headroom`：worker 认领前的闸看到的数，运维读的那一份。
use super::headroom_json;
use serde_json::json;
use utopia_store::jobs::{Headroom, MemoryUse};

const MIB: u64 = 1024 * 1024;
const LIMIT_BYTES: u64 = 2048 * MIB;

fn headroom(free_connections: u32, working_set_mib: Option<u64>) -> Headroom {
    Headroom {
        max_connections: 32,
        free_connections,
        memory: working_set_mib.map(|mib| MemoryUse {
            working_set_bytes: mib * MIB,
            limit_bytes: LIMIT_BYTES,
        }),
    }
}

#[test]
fn claiming_ok_with_the_exact_numbers_when_connections_and_memory_have_room() {
    assert_eq!(
        headroom_json(headroom(30, Some(1042))),
        json!({
            "max_connections": 32,
            "free_connections": 30,
            "memory": { "working_set_bytes": 1042 * MIB, "limit_bytes": LIMIT_BYTES },
            "claiming": "ok"
        })
    );
}

#[test]
fn memory_is_null_and_claiming_ok_when_no_limit_is_known() {
    assert_eq!(
        headroom_json(headroom(30, None)),
        json!({ "max_connections": 32, "free_connections": 30, "memory": null, "claiming": "ok" })
    );
}

#[test]
fn claiming_paused_for_connections_with_1_free_and_for_memory_at_1771_mib() {
    assert_eq!(
        headroom_json(headroom(1, Some(1042)))["claiming"],
        "paused: connections"
    );
    assert_eq!(
        headroom_json(headroom(30, Some(1771)))["claiming"],
        "paused: memory"
    );
}
