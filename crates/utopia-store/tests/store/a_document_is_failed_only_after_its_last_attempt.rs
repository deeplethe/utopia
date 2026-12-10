//! #1581：抽取失败、任务还会重试的时候，文档留在 queued，带着这次的错误；最后一次也失败了
//! 才是 failed。从前处理器一失败就写 failed，任务却照样排回队列，轮询文档或 readiness 的
//! 客户端看见 failed 也分不出还有没有下一次，readiness 还把它数进失败里。
//!
//! 没有 `UTOPIA_DATABASE_URL` 时跳过而不是失败。自建自拆，绝不碰已有的库。

use sqlx::PgPool;
use utopia_store::jobs;
use uuid::Uuid;

#[tokio::test]
async fn a_document_is_failed_only_after_its_last_attempt() -> anyhow::Result<()> {
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let pool = PgPool::connect(&url).await?;
    let (org, ws, kb, doc) = (
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
    );
    // 文档停在处理器开跑时写下的 extracting
    sqlx::query(
        "WITH o AS (INSERT INTO organizations (id, name) VALUES ($1, 'retry-test')),
              w AS (INSERT INTO workspaces (id, org_id, name) VALUES ($2, $1, 'retry-test')),
              k AS (INSERT INTO knowledge_bases (id, workspace_id, name) VALUES ($3, $2, 'retry-test'))
         INSERT INTO documents (id, kb_id, filename, sha256, status, graph_status)
         VALUES ($4, $3, 'a.txt', 'retry-test', 'ready', 'extracting')",
    )
    .bind(org)
    .bind(ws)
    .bind(kb)
    .bind(doc)
    .execute(&pool)
    .await?;
    let (job_id,): (i64,) = sqlx::query_as(
        "INSERT INTO jobs (kind, payload, max_attempts) VALUES ('extract_document', $1, 3)
         RETURNING id",
    )
    .bind(serde_json::json!({ "document_id": doc.to_string() }))
    .fetch_one(&pool)
    .await?;

    let run = async {
        // 第一次失败还剩两次，第三次失败就没有了
        for (attempt, error, status, processing_failed) in [
            (1, "model endpoint returned 503", "queued", (1, 0)),
            (3, "model endpoint still returns 503", "failed", (0, 1)),
        ] {
            let job: jobs::Job = sqlx::query_as(
                "UPDATE jobs SET status = 'running', attempts = $2, locked_at = now() WHERE id = $1
                 RETURNING id, kind, payload, attempts, max_attempts, locked_at",
            )
            .bind(job_id)
            .bind(attempt)
            .fetch_one(&pool)
            .await?;
            jobs::mark_failed(&pool, &job, &anyhow::Error::msg(error)).await?;
            let graph: (String, Option<String>) =
                sqlx::query_as("SELECT graph_status, graph_error FROM documents WHERE id = $1")
                    .bind(doc)
                    .fetch_one(&pool)
                    .await?;
            assert_eq!(
                graph,
                (status.into(), Some(error.into())),
                "attempt {attempt}"
            );
            let r = utopia_store::kbs::readiness(&pool, kb).await?;
            assert_eq!(
                (r.processing, r.failed),
                processing_failed,
                "attempt {attempt}"
            );
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;

    let _ = sqlx::query("DELETE FROM jobs WHERE id = $1")
        .bind(job_id)
        .execute(&pool)
        .await;
    let _ = sqlx::query("DELETE FROM organizations WHERE id = $1")
        .bind(org)
        .execute(&pool)
        .await;
    run
}
