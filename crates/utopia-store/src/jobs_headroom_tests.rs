//! 认领前的闸：池子里空闲连接够、内存没逼近上限，worker 才再认领一个任务；手上没有任务时内存这一道闸放行一个。

use super::{may_claim, pause_for, Headroom, MemoryUse, PauseReason};

const CLAIMING: bool = false;
const PAUSED: bool = true;

fn headroom(free_connections: u32, memory: Option<(u64, u64)>) -> Headroom {
    Headroom {
        max_connections: 32,
        free_connections,
        memory: memory.map(|(working_set_bytes, limit_bytes)| MemoryUse {
            working_set_bytes,
            limit_bytes,
        }),
    }
}

fn short_memory() -> PauseReason {
    PauseReason::Memory(MemoryUse {
        working_set_bytes: 851,
        limit_bytes: 1000,
    })
}

#[test]
fn allows_with_2_free_connections_and_no_memory_limit() {
    assert_eq!(may_claim(CLAIMING, headroom(2, None)), Ok(()));
}

#[test]
fn pauses_on_connections_with_1_free() {
    assert_eq!(
        may_claim(CLAIMING, headroom(1, None)),
        Err(PauseReason::Connections { free: 1 })
    );
}

#[test]
fn allows_at_exactly_85_percent_memory() {
    assert_eq!(may_claim(CLAIMING, headroom(2, Some((850, 1000)))), Ok(()));
}

#[test]
fn pauses_on_memory_at_851_of_1000_bytes() {
    assert_eq!(
        may_claim(CLAIMING, headroom(2, Some((851, 1000)))),
        Err(short_memory())
    );
}

#[test]
fn reports_connections_when_1_free_and_memory_at_99_percent() {
    assert_eq!(
        may_claim(CLAIMING, headroom(1, Some((990, 1000)))),
        Err(PauseReason::Connections { free: 1 })
    );
}

#[test]
fn allows_a_0_byte_limit_because_it_is_no_usable_limit() {
    assert_eq!(may_claim(CLAIMING, headroom(2, Some((500, 0)))), Ok(()));
}

#[test]
fn an_idle_worker_claims_through_a_memory_shortage() {
    assert_eq!(pause_for(Some(short_memory()), 0), None);
}

#[test]
fn a_worker_with_1_job_running_pauses_for_a_memory_shortage() {
    assert_eq!(pause_for(Some(short_memory()), 1), Some(short_memory()));
}

#[test]
fn an_idle_worker_still_pauses_for_connections() {
    let shortage = PauseReason::Connections { free: 1 };
    assert_eq!(pause_for(Some(shortage), 0), Some(shortage));
}

#[test]
fn allows_with_1_free_connection_in_a_pool_of_2_whose_other_one_the_listener_holds() {
    let pool_of_2 = Headroom {
        max_connections: 2,
        ..headroom(1, None)
    };
    assert_eq!(may_claim(CLAIMING, pool_of_2), Ok(()));
}

#[test]
fn pauses_with_0_free_connections_in_a_pool_of_2() {
    let pool_of_2 = Headroom {
        max_connections: 2,
        ..headroom(0, None)
    };
    assert_eq!(
        may_claim(CLAIMING, pool_of_2),
        Err(PauseReason::Connections { free: 0 })
    );
}

#[test]
fn a_paused_worker_resumes_at_3_free_connections_not_2() {
    assert_eq!(
        [2, 3].map(|free| may_claim(PAUSED, headroom(free, None))),
        [Err(PauseReason::Connections { free: 2 }), Ok(())]
    );
}

#[test]
fn a_paused_worker_resumes_at_80_percent_memory_not_81() {
    assert_eq!(
        [810, 800].map(|working_set| may_claim(PAUSED, headroom(3, Some((working_set, 1000))))),
        [
            Err(PauseReason::Memory(MemoryUse {
                working_set_bytes: 810,
                limit_bytes: 1000
            })),
            Ok(())
        ]
    );
}
