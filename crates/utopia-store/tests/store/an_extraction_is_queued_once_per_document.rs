//! #1514: 一篇文档排着一份抽取时，同一个提议人再变一次不再多排一份。
//!
//! 抽取跑的时候才读文档当下的块，所以排着的第二份读到的和第一份一样。跑过一次失败、带着
//! 退避和用掉的重试次数回到队里的那份不算：新版本不该继承它的处境。

use sqlx::PgPool;
use utopia_store::jobs;
use uuid::Uuid;

async fn extractions_of(pool: &PgPool, document: Uuid) -> anyhow::Result<Vec<i32>> {
    Ok(sqlx::query_scalar(
        "SELECT attempts FROM jobs
          WHERE kind = 'extract_document' AND payload->>'document_id' = $1 ORDER BY id",
    )
    .bind(document.to_string())
    .fetch_all(pool)
    .await?)
}

async fn clean(pool: &PgPool, document: Uuid) -> anyhow::Result<()> {
    sqlx::query(
        "DELETE FROM jobs WHERE kind = 'extract_document' AND payload->>'document_id' = $1",
    )
    .bind(document.to_string())
    .execute(pool)
    .await?;
    Ok(())
}

#[tokio::test]
async fn a_second_push_while_its_extraction_waits_folds_into_it() -> anyhow::Result<()> {
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let pool = PgPool::connect(&url).await?;
    let document = Uuid::now_v7();

    let first =
        jobs::enqueue_extraction(&pool, serde_json::json!({ "document_id": document })).await?;
    let second = jobs::enqueue_extraction(
        &pool,
        serde_json::json!({ "document_id": document, "proposed_by": null, "proposed_token": null }),
    )
    .await?;
    let attempts = extractions_of(&pool, document).await?;

    clean(&pool, document).await?;
    pool.close().await;
    assert_eq!((second, attempts), (first, vec![0]));
    Ok(())
}

#[tokio::test]
async fn a_push_while_its_extraction_has_failed_once_queues_a_fresh_one() -> anyhow::Result<()> {
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let pool = PgPool::connect(&url).await?;
    let document = Uuid::now_v7();
    sqlx::query("INSERT INTO jobs (kind, payload, attempts) VALUES ('extract_document', $1, 1)")
        .bind(serde_json::json!({ "document_id": document }))
        .execute(&pool)
        .await?;

    jobs::enqueue_extraction(&pool, serde_json::json!({ "document_id": document })).await?;
    let attempts = extractions_of(&pool, document).await?;

    clean(&pool, document).await?;
    pool.close().await;
    assert_eq!(attempts, vec![1, 0]);
    Ok(())
}

#[tokio::test]
async fn a_push_by_another_proposer_queues_its_own_extraction() -> anyhow::Result<()> {
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let pool = PgPool::connect(&url).await?;
    let (document, alice, bob) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    let push = |user: Uuid| {
        serde_json::json!({
            "document_id": document, "proposed_by": user, "proposed_token": null,
        })
    };

    jobs::enqueue_extraction(&pool, push(alice)).await?;
    let by_bob = jobs::enqueue_extraction(&pool, push(bob)).await?;
    let again_by_bob = jobs::enqueue_extraction(&pool, push(bob)).await?;
    let attempts = extractions_of(&pool, document).await?;

    clean(&pool, document).await?;
    pool.close().await;
    assert_eq!((again_by_bob, attempts), (by_bob, vec![0, 0]));
    Ok(())
}

/// A ready document in a fresh kb; deleting the organization removes it.
async fn a_ready_document(pool: &PgPool) -> anyhow::Result<(Uuid, Uuid, Uuid)> {
    let [org, ws, kb, document] = std::array::from_fn(|_| Uuid::now_v7());
    sqlx::raw_sql(&format!(
        "INSERT INTO organizations(id,name) VALUES ('{org}','one-extraction');
         INSERT INTO workspaces(id,org_id,name) VALUES ('{ws}','{org}','one-extraction');
         INSERT INTO knowledge_bases(id,workspace_id,name) VALUES ('{kb}','{ws}','one-extraction');
         INSERT INTO documents(id,kb_id,filename,sha256,status) VALUES ('{document}','{kb}','a.md','sha-a','ready');"
    ))
    .execute(pool)
    .await?;
    Ok((org, kb, document))
}

/// Runs `extract` against a push of `document` that has queued its extraction and not committed
/// yet, so the extract's DELETE cannot see it; the push commits once `extract` has had time to
/// reach its INSERT. Returns the push's job id and what `extract` returned.
async fn extract_beside_an_uncommitted_push<T: Send + 'static>(
    pool: &PgPool,
    document: Uuid,
    extract: impl std::future::Future<Output = T> + Send + 'static,
) -> anyhow::Result<(i64, T)> {
    let mut push = pool.begin().await?;
    let queued =
        jobs::enqueue_extraction_tx(&mut push, serde_json::json!({ "document_id": document }))
            .await?;
    let extraction = tokio::spawn(extract);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    push.commit().await?;
    Ok((queued, extraction.await?))
}

#[tokio::test]
async fn a_manual_extract_beside_a_push_folds_into_the_pushs_job() -> anyhow::Result<()> {
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let pool = PgPool::connect(&url).await?;
    let (org, _, document) = a_ready_document(&pool).await?;

    let raced = extract_beside_an_uncommitted_push(&pool, document, {
        let pool = pool.clone();
        async move { utopia_store::documents::queue_extraction_one(&pool, document).await }
    })
    .await;
    let attempts = extractions_of(&pool, document).await;

    clean(&pool, document).await?;
    sqlx::query("DELETE FROM organizations WHERE id = $1")
        .bind(org)
        .execute(&pool)
        .await?;
    pool.close().await;
    let (pushed, extracted) = raced?;
    assert_eq!((extracted?, attempts?), (pushed, vec![0]));
    Ok(())
}

#[tokio::test]
async fn a_bulk_extract_beside_a_push_folds_into_the_pushs_job() -> anyhow::Result<()> {
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let pool = PgPool::connect(&url).await?;
    let (org, kb, document) = a_ready_document(&pool).await?;

    let raced = extract_beside_an_uncommitted_push(&pool, document, {
        let pool = pool.clone();
        async move { utopia_store::documents::queue_extraction(&pool, kb, None).await }
    })
    .await;
    let attempts = extractions_of(&pool, document).await;

    clean(&pool, document).await?;
    sqlx::query("DELETE FROM organizations WHERE id = $1")
        .bind(org)
        .execute(&pool)
        .await?;
    pool.close().await;
    let (_, extracted) = raced?;
    assert_eq!((extracted?, attempts?), (vec![document], vec![0]));
    Ok(())
}

/// The worker's claim narrowed to `job`, so it leaves other tests' jobs alone.
async fn claim(pool: &PgPool, job: i64) -> anyhow::Result<Option<i64>> {
    Ok(sqlx::query_scalar(
        "UPDATE jobs SET status = 'running', locked_at = now(), attempts = attempts + 1
          WHERE id = (SELECT id FROM jobs WHERE id = $1 AND status = 'queued'
                      FOR UPDATE SKIP LOCKED)
         RETURNING id",
    )
    .bind(job)
    .fetch_optional(pool)
    .await?)
}

#[tokio::test]
async fn a_worker_cannot_claim_the_job_an_extract_folds_into_until_the_extract_commits(
) -> anyhow::Result<()> {
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let pool = PgPool::connect(&url).await?;
    let document = Uuid::now_v7();
    let pushed =
        jobs::enqueue_extraction(&pool, serde_json::json!({ "document_id": document })).await?;

    let mut extract = pool.begin().await?;
    let folded =
        jobs::enqueue_extraction_tx(&mut extract, serde_json::json!({ "document_id": document }))
            .await;
    let claimed_meanwhile = claim(&pool, pushed).await;
    extract.commit().await?;
    let claimed_after = claim(&pool, pushed).await;

    clean(&pool, document).await?;
    pool.close().await;
    assert_eq!(
        (folded?, claimed_meanwhile?, claimed_after?),
        (pushed, None, Some(pushed))
    );
    Ok(())
}
