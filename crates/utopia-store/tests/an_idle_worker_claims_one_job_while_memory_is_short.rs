//! 内存逼近上限时，没有任务在跑的 worker 照样认领一个，之后在手上有任务期间不再认领；内存降下来，同一个排队任务就被认领。
//!
//! 起真实的 `run_worker`，它会认领库里任何排队任务，所以自成一个二进制（见 `tests/store/main.rs`）。
//! 处理器只接带本测试标记的任务。

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use utopia_store::jobs::{self, MemoryUse};

const LIMIT_BYTES: u64 = 1000;
const SHORT_WORKING_SET: u64 = 900;
const ROOMY_WORKING_SET: u64 = 500;

// 优先级 0 的任务、放在一百年前，排在库里别的一切前面：内存紧时一次只认领一个，排在别的测试剩下的任务后面就等不到
async fn queue(pool: &sqlx::PgPool, mark: &str, kind: &str) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "INSERT INTO jobs (kind, payload, run_at) VALUES ($1, $2, now() - interval '100 years') RETURNING id",
    )
    .bind(kind)
    .bind(serde_json::json!({ "lane_test": mark }))
    .fetch_one(pool)
    .await?)
}

#[tokio::test]
async fn an_idle_worker_claims_one_job_while_memory_is_short() -> anyhow::Result<()> {
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let pool = sqlx::PgPool::connect(&url).await?;
    let mark = uuid::Uuid::now_v7().to_string();
    let working_set = Arc::new(AtomicU64::new(SHORT_WORKING_SET));
    let reading = working_set.clone();
    let (started, mut holding) = tokio::sync::mpsc::unbounded_channel();
    let (finished, mut ran) = tokio::sync::mpsc::unbounded_channel();
    let ours = mark.clone();
    let worker = tokio::spawn(jobs::run_worker(
        pool.clone(),
        Arc::new(AtomicUsize::new(2)),
        move || {
            Some(MemoryUse {
                working_set_bytes: reading.load(Ordering::Relaxed),
                limit_bytes: LIMIT_BYTES,
            })
        },
        move |job| {
            let (ours, started, finished) = (ours.clone(), started.clone(), finished.clone());
            async move {
                anyhow::ensure!(
                    job.payload["lane_test"] == ours.as_str(),
                    "not this test's job"
                );
                if job.kind == "process_document" {
                    started.send(())?;
                    std::future::pending::<()>().await;
                }
                finished.send(job.kind)?;
                Ok(())
            }
        },
        |_, _, _| {},
    ));
    let result = async {
        queue(&pool, &mark, "process_document").await?;
        tokio::time::timeout(Duration::from_secs(10), holding.recv()).await?;
        let job_id = queue(&pool, &mark, "sync_source").await?;
        tokio::time::sleep(Duration::from_secs(1)).await;
        let while_short: (String, i32) =
            sqlx::query_as("SELECT status, attempts FROM jobs WHERE id = $1")
                .bind(job_id)
                .fetch_one(&pool)
                .await?;
        anyhow::ensure!(
            while_short == ("queued".to_string(), 0),
            "claimed while a job was running and memory was short: {while_short:?}"
        );
        working_set.store(ROOMY_WORKING_SET, Ordering::Relaxed);
        let claimed = tokio::time::timeout(Duration::from_secs(10), ran.recv()).await;
        anyhow::ensure!(
            matches!(&claimed, Ok(Some(kind)) if kind == "sync_source"),
            "not claimed after memory dropped: {claimed:?}"
        );
        anyhow::Ok(())
    }
    .await;
    worker.abort();
    let _ = worker.await;
    sqlx::query("DELETE FROM jobs WHERE payload->>'lane_test' = $1")
        .bind(&mark)
        .execute(&pool)
        .await?;
    result
}
