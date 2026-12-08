//! worker 报给 `on_outcome` 的结果，要和它写进库里的一致：处理器 panic 写成失败就报失败，
//! 推迟窗口已过、又没有剩余重试次数的推迟任务也写成失败，不能报成重试。
//!
//! 起真实的 `run_worker`，它会认领库里任何排队任务，所以自成一个二进制（见
//! `tests/store/main.rs`）。两种情形放在同一个测试里，分开会并行跑、互相抢任务。处理器只认带本
//! 测试标记的任务，别人的任务一概报错，不替人干活。

use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::Duration;
use utopia_store::jobs;

#[tokio::test]
async fn the_worker_reports_the_outcome_it_persists() -> anyhow::Result<()> {
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let pool = sqlx::PgPool::connect(&url).await?;
    let mark = uuid::Uuid::now_v7().to_string();
    let (reported, mut outcomes) = tokio::sync::mpsc::unbounded_channel();
    let ours = mark.clone();
    let reporting_mark = mark.clone();
    let worker = tokio::spawn(jobs::run_worker(
        pool.clone(),
        Arc::new(AtomicUsize::new(1)),
        || None,
        move |job| {
            let ours = ours.clone();
            async move {
                anyhow::ensure!(
                    job.payload["outcome_test"] == ours.as_str(),
                    "not this test's job"
                );
                if job.payload["case"] == "deferred" {
                    return Err(anyhow::anyhow!("index busy")
                        .context(utopia_core::Deferred::new(Duration::from_secs(17))));
                }
                panic!("handler blew up");
            }
        },
        move |job: &jobs::Job, outcome, _| {
            if job.payload["outcome_test"] == reporting_mark.as_str() {
                let case = job.payload["case"].as_str().unwrap_or_default().to_string();
                reported.send((case, outcome)).unwrap();
            }
        },
    ));
    let result = async {
        let deferred_since = (chrono::Utc::now() - chrono::Duration::hours(2)).to_rfc3339();
        // 优先级 0 的 kind、放在一百年前，排在别的测试剩下的任务前面：那些任务报错后马上重排队，
        // 排在它们后面就等不到
        sqlx::query(
            "INSERT INTO jobs (kind, payload, max_attempts, run_at)
             SELECT 'noop', payload, 1, now() - interval '100 years' FROM unnest($1::jsonb[]) payload",
        )
        .bind(vec![
            serde_json::json!({ "outcome_test": mark, "case": "panic" }),
            serde_json::json!({ "outcome_test": mark, "case": "deferred", "deferred_since": deferred_since }),
        ])
        .execute(&pool)
        .await?;
        let mut reports = Vec::new();
        for _ in 0..2 {
            reports.push(tokio::time::timeout(Duration::from_secs(10), outcomes.recv()).await?);
        }
        reports.sort();
        anyhow::Ok(reports)
    }
    .await;
    worker.abort();
    let _ = worker.await;
    sqlx::query("DELETE FROM jobs WHERE payload->>'outcome_test' = $1")
        .bind(&mark)
        .execute(&pool)
        .await?;
    assert_eq!(
        result?,
        vec![
            Some(("deferred".to_string(), "failed")),
            Some(("panic".to_string(), "failed")),
        ]
    );
    Ok(())
}
