//! #1514: 迁移 0128 删掉同一篇文档、同一个提议人排着的重复抽取，留最早那份。
//!
//! 这条 DELETE 不按 kb 过滤、看全库排着的抽取，所以自成一个二进制（为什么见 `store/main.rs`）。

use sqlx::PgPool;
use uuid::Uuid;

const MIGRATION: &str =
    include_str!("../../../migrations/0128_a_document_waits_for_one_queued_extraction.sql");

async fn queue(
    pool: &PgPool,
    document: Uuid,
    proposer: Option<Uuid>,
    status: &str,
    attempts: i32,
) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "INSERT INTO jobs (kind, payload, status, attempts)
         VALUES ('extract_document', $1, $2, $3) RETURNING id",
    )
    .bind(serde_json::json!({ "document_id": document, "proposed_by": proposer }))
    .bind(status)
    .bind(attempts)
    .fetch_one(pool)
    .await?)
}

#[tokio::test]
async fn the_repeats_queued_for_one_proposal_are_removed_keeping_the_oldest() -> anyhow::Result<()>
{
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let pool = PgPool::connect(&url).await?;
    let (document, alice, bob) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    sqlx::query("DROP INDEX IF EXISTS jobs_one_queued_extraction_per_proposal")
        .execute(&pool)
        .await?;
    let oldest = queue(&pool, document, Some(alice), "queued", 0).await?;
    let failed_before = queue(&pool, document, Some(alice), "queued", 1).await?;
    let running = queue(&pool, document, Some(alice), "running", 0).await?;
    queue(&pool, document, Some(alice), "queued", 0).await?;
    queue(&pool, document, Some(alice), "queued", 0).await?;
    let by_bob = queue(&pool, document, Some(bob), "queued", 0).await?;
    let by_nobody = queue(&pool, document, None, "queued", 0).await?;

    sqlx::raw_sql(MIGRATION).execute(&pool).await?;
    sqlx::raw_sql(MIGRATION).execute(&pool).await?;
    let kept: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM jobs
          WHERE kind = 'extract_document' AND payload->>'document_id' = $1 ORDER BY id",
    )
    .bind(document.to_string())
    .fetch_all(&pool)
    .await?;

    sqlx::query(
        "DELETE FROM jobs WHERE kind = 'extract_document' AND payload->>'document_id' = $1",
    )
    .bind(document.to_string())
    .execute(&pool)
    .await?;
    pool.close().await;
    assert_eq!(
        kept,
        vec![oldest, failed_before, running, by_bob, by_nobody]
    );
    Ok(())
}
