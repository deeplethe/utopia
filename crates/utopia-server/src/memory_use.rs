//! 容器内存，读 cgroup v2，给 job worker 认领前的闸用。读不到就是没有这道闸：笔记本和 compose 里照旧。

use utopia_store::jobs::MemoryUse;

/// 工作集 = `memory.current` 减去 `memory.stat` 里的 `inactive_file`，Kubernetes 按这个数杀。
/// `memory.max` 是 `max`（不设限）或读不出数字时返回 `None`
pub fn parse(memory_max: &str, memory_current: &str, memory_stat: &str) -> Option<MemoryUse> {
    let limit_bytes = memory_max.trim().parse::<u64>().ok()?;
    let current = memory_current.trim().parse::<u64>().ok()?;
    let inactive_file = memory_stat
        .lines()
        .filter_map(|line| line.strip_prefix("inactive_file "))
        .find_map(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(0);
    Some(MemoryUse {
        working_set_bytes: current.saturating_sub(inactive_file),
        limit_bytes,
    })
}

pub fn read() -> Option<MemoryUse> {
    parse(
        &std::fs::read_to_string("/sys/fs/cgroup/memory.max").ok()?,
        &std::fs::read_to_string("/sys/fs/cgroup/memory.current").ok()?,
        &std::fs::read_to_string("/sys/fs/cgroup/memory.stat").ok()?,
    )
}

#[cfg(test)]
#[path = "memory_use_tests.rs"]
mod memory_use_tests;
