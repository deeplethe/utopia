//! worker 的闸读的 cgroup v2 数字：工作集 = `memory.current` 减 `inactive_file`。

use super::parse;
use utopia_store::jobs::MemoryUse;

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;
const CURRENT: &str = "1073741824\n";

fn memory_use(working_set_bytes: u64) -> Option<MemoryUse> {
    Some(MemoryUse {
        working_set_bytes,
        limit_bytes: 2 * GIB,
    })
}

#[test]
fn working_set_is_1_gib_minus_100_mib_of_inactive_file_under_a_2_gib_limit() {
    assert_eq!(
        parse(
            "2147483648\n",
            CURRENT,
            "anon 1234\ninactive_file 104857600\nactive_anon 4096\n"
        ),
        memory_use(GIB - 100 * MIB)
    );
}

#[test]
fn surrounding_whitespace_and_trailing_newlines_are_accepted() {
    assert_eq!(
        parse(
            "  2147483648 \n\n",
            "\t1073741824\n",
            "inactive_file 104857600  \n\n"
        ),
        memory_use(GIB - 100 * MIB)
    );
}

#[test]
fn no_gate_when_memory_max_is_max() {
    assert_eq!(parse("max\n", CURRENT, "inactive_file 1"), None);
}

#[test]
fn no_gate_when_memory_max_is_empty() {
    assert_eq!(parse("", CURRENT, "inactive_file 1"), None);
}

#[test]
fn no_gate_when_memory_current_is_not_a_number() {
    assert_eq!(parse("2147483648\n", "plenty\n", "inactive_file 1"), None);
}

#[test]
fn working_set_is_memory_current_without_an_inactive_file_line() {
    assert_eq!(
        parse("2147483648\n", CURRENT, "anon 1234\n"),
        memory_use(GIB)
    );
}

#[test]
fn working_set_is_0_when_inactive_file_exceeds_memory_current() {
    assert_eq!(
        parse("2147483648\n", "104857600\n", "inactive_file 209715200"),
        memory_use(0)
    );
}

#[test]
fn lines_that_merely_contain_inactive_file_are_not_mistaken_for_it() {
    assert_eq!(
        parse(
            "2147483648\n",
            CURRENT,
            "inactive_file_extra 5\nworkingset_inactive_file 7\nactive_inactive_file 9\n"
        ),
        memory_use(GIB)
    );
}
