//! #268：删除文档是认知轴上的一个事件，不是减法。
//!
//! 此前 `documents::delete` 一句 DELETE，外键把分块与证据一并级联掉：事实留在图里、
//! 活着、却没了出处。现在文档打墓碑，分块打标，**什么内容都不清**，只作废「每条出处
//! 都已删除」的事实。这里守五件事：
//!
//! 1. **只作废没有别的出处的。** 甲乙两篇都作证的事实，删甲不动它；只有甲作证的作废。
//!    分块打了标但正文还在；文档不再出现在列表里。
//! 2. **删两次报错。**
//! 3. **撤销原路回来。** 文档、这次打标的分块、这次作废的事实复活；删之前就已作废的
//!    事实不在名单上，不会被误救。撤销一篇没删的报错。
//! 4. **同内容重传复活墓碑**：同一个 id 回来，而不是撞唯一索引报「已存在」。
//! 5. **判据看文档，不看分块。** 停在旧版分块上的证据是 stale，不是没了源——不作废。
//!
//! 没有 `UTOPIA_DATABASE_URL` 时跳过而不是失败。自建自拆，绝不碰已有的库。

use sqlx::PgPool;
use utopia_store::documents;
use uuid::Uuid;

struct Fx {
    org: Uuid,
    user: Uuid,
    kb: Uuid,
    src: Uuid,
    etype: Uuid,
    rel: Uuid,
}

async fn seed(pool: &PgPool) -> anyhow::Result<Fx> {
    let (org, ws, kb, user) = (
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
    );
    let (src, etype, rel) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    sqlx::query("INSERT INTO organizations (id, name) VALUES ($1, 'deletion-test')")
        .bind(org)
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO workspaces (id, org_id, name) VALUES ($1, $2, 'deletion-test')")
        .bind(ws)
        .bind(org)
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO users (id, org_id, email, display_name, password_hash)
         VALUES ($1, $2, $1 || '@deletion.test', 'd', 'x')",
    )
    .bind(user)
    .bind(org)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO knowledge_bases (id, workspace_id, name) VALUES ($1, $2, 'deletion-test')",
    )
    .bind(kb)
    .bind(ws)
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO sources (id, kb_id, kind, name) VALUES ($1, $2, 'folder', 'f')")
        .bind(src)
        .bind(kb)
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO entity_types (id, kb_id, key, label) VALUES ($1, $2, 'thing', 'Thing')",
    )
    .bind(etype)
    .bind(kb)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO relation_types (id, kb_id, key, label) VALUES ($1, $2, 'knows', 'knows')",
    )
    .bind(rel)
    .bind(kb)
    .execute(pool)
    .await?;
    Ok(Fx {
        org,
        user,
        kb,
        src,
        etype,
        rel,
    })
}

async fn document(pool: &PgPool, f: &Fx, name: &str, sha: &str) -> anyhow::Result<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO documents (id, kb_id, source_id, filename, sha256, status)
         VALUES ($1, $2, $3, $4, $5, 'ready')",
    )
    .bind(id)
    .bind(f.kb)
    .bind(f.src)
    .bind(name)
    .bind(sha)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn chunk(pool: &PgPool, f: &Fx, doc: Uuid, version: i32) -> anyhow::Result<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO chunks (id, kb_id, document_id, seq, text, doc_version, superseded_at)
         VALUES ($1, $2, $3, 0, 'the text stays', $4, CASE WHEN $4 = 1 THEN NULL ELSE now() END)",
    )
    .bind(id)
    .bind(f.kb)
    .bind(doc)
    .bind(version)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn entity(pool: &PgPool, f: &Fx, name: &str) -> anyhow::Result<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO entities (id, kb_id, type_id, canonical_name) VALUES ($1, $2, $3, $4)",
    )
    .bind(id)
    .bind(f.kb)
    .bind(f.etype)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

/// 一条事实，出处是给定的几个分块
async fn fact(pool: &PgPool, f: &Fx, s: Uuid, o: Uuid, evidence: &[Uuid]) -> anyhow::Result<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO facts (id, kb_id, subject_id, predicate_id, object_id, confidence)
         VALUES ($1, $2, $3, $4, $5, 0.9)",
    )
    .bind(id)
    .bind(f.kb)
    .bind(s)
    .bind(f.rel)
    .bind(o)
    .execute(pool)
    .await?;
    for c in evidence {
        sqlx::query(
            "INSERT INTO fact_evidence (fact_id, chunk_id, quote, document_id)
         SELECT $1, id, 'q', document_id FROM chunks WHERE id = $2",
        )
        .bind(id)
        .bind(c)
        .execute(pool)
        .await?;
    }
    Ok(id)
}

async fn invalidated_at(
    pool: &PgPool,
    id: Uuid,
) -> anyhow::Result<Option<chrono::DateTime<chrono::Utc>>> {
    Ok(
        sqlx::query_scalar("SELECT invalidated_at FROM facts WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await?,
    )
}

async fn live(pool: &PgPool, id: Uuid) -> anyhow::Result<bool> {
    Ok(invalidated_at(pool, id).await?.is_none())
}

async fn chunk_live(pool: &PgPool, id: Uuid) -> anyhow::Result<(bool, String)> {
    Ok(
        sqlx::query_as("SELECT superseded_at IS NULL, text FROM chunks WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await?,
    )
}

async fn listed(pool: &PgPool, f: &Fx, id: Uuid) -> anyhow::Result<bool> {
    Ok(documents::page(pool, f.kb, None, None, None, false, 200, 0)
        .await?
        .docs
        .iter()
        .any(|d| d.id == id))
}

#[tokio::test]
async fn a_deletion_is_an_event() -> anyhow::Result<()> {
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let pool = PgPool::connect(&url).await?;
    let f = seed(&pool).await?;

    let run = async {
        let a = document(&pool, &f, "a.md", "sha-a").await?;
        let b = document(&pool, &f, "b.md", "sha-b").await?;
        let a1 = chunk(&pool, &f, a, 1).await?;
        let b1 = chunk(&pool, &f, b, 1).await?;
        let (x, y, z, w) = (
            entity(&pool, &f, "X").await?,
            entity(&pool, &f, "Y").await?,
            entity(&pool, &f, "Z").await?,
            entity(&pool, &f, "W").await?,
        );
        // 只有甲作证；甲乙都作证；甲作证但删之前就作废了
        let only_a = fact(&pool, &f, x, y, &[a1]).await?;
        let both = fact(&pool, &f, x, z, &[a1, b1]).await?;
        let already_gone = fact(&pool, &f, x, w, &[a1]).await?;
        sqlx::query("UPDATE facts SET invalidated_at = now() WHERE id = $1")
            .bind(already_gone)
            .execute(&pool)
            .await?;

        // 1. 删甲
        let report = documents::delete(&pool, f.kb, a, Some(f.user)).await?;
        assert_eq!(
            report.invalidated_facts, 1,
            "only the fact with no other source"
        );
        assert_eq!(report.superseded_chunks, 1);
        assert!(!live(&pool, only_a).await?);
        assert!(live(&pool, both).await?, "b still vouches for it");
        assert!(!listed(&pool, &f, a).await?, "gone from the library");
        assert!(listed(&pool, &f, b).await?);
        let (a1_live, text) = chunk_live(&pool, a1).await?;
        assert!(!a1_live);
        assert_eq!(text, "the text stays", "nothing is cleared");
        assert!(
            documents::get(&pool, a).await?.deleted_at.is_some(),
            "a tombstone, not a hole"
        );
        let (facts, chunks, reverted): (
            Vec<Uuid>,
            Vec<Uuid>,
            Option<chrono::DateTime<chrono::Utc>>,
        ) = sqlx::query_as(
            "SELECT invalidated_facts, superseded_chunks, reverted_at
                   FROM document_deletions WHERE document_id = $1",
        )
        .bind(a)
        .fetch_one(&pool)
        .await?;
        assert_eq!(facts, vec![only_a]);
        assert_eq!(chunks, vec![a1]);
        assert!(reverted.is_none());

        // 2. 删两次
        assert!(documents::delete(&pool, f.kb, a, Some(f.user))
            .await
            .is_err());

        // 3. 撤销原路回来；删之前就作废的不被误救
        let doc = documents::restore(&pool, f.kb, a).await?;
        assert!(doc.deleted_at.is_none());
        assert!(live(&pool, only_a).await?);
        assert!(live(&pool, both).await?);
        assert!(
            !live(&pool, already_gone).await?,
            "retired before the deletion, so not on the list"
        );
        assert!(chunk_live(&pool, a1).await?.0);
        assert!(listed(&pool, &f, a).await?);
        let reverted: Option<chrono::DateTime<chrono::Utc>> =
            sqlx::query_scalar("SELECT reverted_at FROM document_deletions WHERE document_id = $1")
                .bind(a)
                .fetch_one(&pool)
                .await?;
        assert!(reverted.is_some());
        assert!(documents::restore(&pool, f.kb, a).await.is_err());

        // 4. 删掉再传同一份内容：同一个 id 回来
        documents::delete(&pool, f.kb, a, Some(f.user)).await?;
        assert!(!live(&pool, only_a).await?);
        let back = documents::create(
            &pool,
            f.kb,
            "a-again.md",
            "text/markdown",
            14,
            "sha-a",
            Some(f.src),
            None,
            None,
        )
        .await?;
        assert_eq!(back.id, a, "the same document, revived");
        assert!(back.deleted_at.is_none());
        assert!(live(&pool, only_a).await?);
        assert!(chunk_live(&pool, a1).await?.0);

        // 5. 判据看文档：乙的证据停在旧版分块上，删甲时乙还活着，事实不作废
        let b0 = chunk(&pool, &f, b, 0).await?;
        let stale_but_sourced = fact(&pool, &f, y, z, &[a1, b0]).await?;
        let report = documents::delete(&pool, f.kb, a, Some(f.user)).await?;
        assert_eq!(
            report.invalidated_facts, 1,
            "only_a again; the stale one keeps its source"
        );
        assert!(
            live(&pool, stale_but_sourced).await?,
            "an old version of b is still b, not a missing source"
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;

    // 组织删除不级联到库：库自己删，别在共用的测试库里留墓碑
    let _ = sqlx::query("DELETE FROM knowledge_bases WHERE id = $1")
        .bind(f.kb)
        .execute(&pool)
        .await;
    let _ = sqlx::query("DELETE FROM organizations WHERE id = $1")
        .bind(f.org)
        .execute(&pool)
        .await;
    run
}

async fn shared_source_restore(purge_last: bool) -> anyhow::Result<()> {
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let pool = PgPool::connect(&url).await?;
    let f = seed(&pool).await?;
    let result = async {
        let a = document(&pool, &f, "a.md", "restore-a").await?;
        let b = document(&pool, &f, "b.md", "restore-b").await?;
        let a1 = chunk(&pool, &f, a, 1).await?;
        let b1 = chunk(&pool, &f, b, 1).await?;
        let x = entity(&pool, &f, "X").await?;
        let y = entity(&pool, &f, "Y").await?;
        let shared = fact(&pool, &f, x, y, &[a1, b1]).await?;
        let z = entity(&pool, &f, "Z").await?;
        let only_b = fact(&pool, &f, x, z, &[b1]).await?;
        let already_gone = fact(&pool, &f, y, x, &[a1, b1]).await?;
        sqlx::query("UPDATE facts SET invalidated_at = now() WHERE id = $1")
            .bind(already_gone).execute(&pool).await?;
        assert_eq!(documents::delete(&pool, f.kb, a, None).await?.invalidated_facts, 0);
        assert_eq!(documents::delete(&pool, f.kb, b, None).await?.invalidated_facts, 2);
        assert!(!live(&pool, shared).await?);
        if purge_last {
            documents::purge(&pool, f.kb, b).await?;
        }
        documents::restore(&pool, f.kb, a).await?;
        let restored_shared = live(&pool, shared).await?;
        let restored_old = live(&pool, already_gone).await?;
        assert!(!live(&pool, only_b).await?, "b's exclusive fact stays retired");
        assert!(listed(&pool, &f, a).await?);
        assert!(!listed(&pool, &f, b).await?);
        assert!(chunk_live(&pool, a1).await?.0);
        assert!(!restored_old, "a fact retired before either deletion stays retired");
        anyhow::ensure!(restored_shared, "restoring the first source must recover the shared fact retired by deleting the second source");
        Ok::<_, anyhow::Error>(())
    }.await;
    sqlx::query("DELETE FROM knowledge_bases WHERE id = $1")
        .bind(f.kb)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM organizations WHERE id = $1")
        .bind(f.org)
        .execute(&pool)
        .await?;
    result
}

#[tokio::test]
async fn restoring_either_source_recovers_a_shared_fact() -> anyhow::Result<()> {
    shared_source_restore(false).await
}

#[tokio::test]
async fn restoring_a_source_recovers_a_fact_after_the_last_source_was_purged() -> anyhow::Result<()>
{
    shared_source_restore(true).await
}

#[tokio::test]
async fn restoring_the_last_deleted_source_preserves_a_later_rejection() -> anyhow::Result<()> {
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let pool = PgPool::connect(&url).await?;
    let f = seed(&pool).await?;
    let result = async {
        let a = document(&pool, &f, "a.md", "restore-a").await?;
        let b = document(&pool, &f, "b.md", "restore-b").await?;
        let a1 = chunk(&pool, &f, a, 1).await?;
        let b1 = chunk(&pool, &f, b, 1).await?;
        let x = entity(&pool, &f, "X").await?;
        let y = entity(&pool, &f, "Y").await?;
        let z = entity(&pool, &f, "Z").await?;
        let shared = fact(&pool, &f, x, y, &[a1, b1]).await?;
        let only_b = fact(&pool, &f, x, z, &[b1]).await?;

        documents::delete(&pool, f.kb, a, None).await?;
        let deletion = documents::delete(&pool, f.kb, b, None).await?;
        assert_eq!(deletion.invalidated_facts, 2);
        documents::restore(&pool, f.kb, a).await?;
        utopia_store::graph::reject_fact(&pool, f.kb, shared).await?;
        let rejected_at = invalidated_at(&pool, shared).await?.expect("fact rejected");

        let restored = documents::restore(&pool, f.kb, b).await?;
        assert!(restored.deleted_at.is_none());
        assert!(chunk_live(&pool, b1).await?.0);
        assert!(live(&pool, only_b).await?, "B's fact should be restored");
        anyhow::ensure!(
            invalidated_at(&pool, shared).await? == Some(rejected_at),
            "restoring B must preserve the later human rejection"
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;
    sqlx::query("DELETE FROM knowledge_bases WHERE id = $1")
        .bind(f.kb)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM organizations WHERE id = $1")
        .bind(f.org)
        .execute(&pool)
        .await?;
    result
}

/// Deleting a document stops its queued extraction job: a queued job would be
/// claimed, walk every chunk, find the document gone, and idle to the end,
/// holding a worker slot and gateway quota. Failing it here hands the slot back
/// to live documents. A running job is left alone — the worker holding it finds
/// the document gone at its next chunk and ends on its own.
#[tokio::test]
async fn deleting_a_document_stops_its_queued_extraction_job() -> anyhow::Result<()> {
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let pool = PgPool::connect(&url).await?;
    let f = seed(&pool).await?;
    let run = async {
        let a = document(&pool, &f, "a.md", "sha-a").await?;
        // one queued, one running — only the queued one can be stopped
        let queued: i64 = sqlx::query_scalar(
            "INSERT INTO jobs (kind, payload, status)
             VALUES ('extract_document', jsonb_build_object('document_id', $1::text), 'queued')
             RETURNING id",
        )
        .bind(a)
        .fetch_one(&pool)
        .await?;
        let running: i64 = sqlx::query_scalar(
            "INSERT INTO jobs (kind, payload, status)
             VALUES ('extract_document', jsonb_build_object('document_id', $1::text), 'running')
             RETURNING id",
        )
        .bind(a)
        .fetch_one(&pool)
        .await?;
        // another document's jobs stay untouched
        let other: i64 = sqlx::query_scalar(
            "INSERT INTO jobs (kind, payload, status)
             VALUES ('extract_document', jsonb_build_object('document_id', '00000000-0000-0000-0000-000000000000'), 'queued')
             RETURNING id",
        )
        .fetch_one(&pool)
        .await?;

        documents::delete(&pool, f.kb, a, Some(f.user)).await?;

        let (status, err): (String, Option<String>) =
            sqlx::query_as("SELECT status, last_error FROM jobs WHERE id = $1")
                .bind(queued)
                .fetch_one(&pool)
                .await?;
        assert_eq!(status, "failed", "the queued job for the document stops");
        assert_eq!(err.as_deref(), Some("document deleted"));
        let held: String = sqlx::query_scalar("SELECT status FROM jobs WHERE id = $1")
            .bind(running)
            .fetch_one(&pool)
            .await?;
        assert_eq!(held, "running", "the held job is left to the worker");
        let untouched: String = sqlx::query_scalar("SELECT status FROM jobs WHERE id = $1")
            .bind(other)
            .fetch_one(&pool)
            .await?;
        assert_eq!(untouched, "queued", "another document's job is left alone");
        anyhow::Ok(())
    };
    let result = run.await;
    sqlx::query("DELETE FROM knowledge_bases WHERE id = $1")
        .bind(f.kb)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM organizations WHERE id = $1")
        .bind(f.org)
        .execute(&pool)
        .await?;
    result
}

/// Restoring a document re-queues the extraction its deletion stopped: without
/// it the document sits at queued/extracting with its job failed, and nobody
/// ever extracts it again. A document that was not being extracted gains
/// nothing, so the restore leaves it alone.
#[tokio::test]
async fn restoring_a_document_requeues_its_stopped_extraction() -> anyhow::Result<()> {
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let pool = PgPool::connect(&url).await?;
    let f = seed(&pool).await?;
    let run = async {
        let a = document(&pool, &f, "a.md", "sha-a").await?;
        // mid-extraction when deleted: the status says queued and one job waits
        sqlx::query("UPDATE documents SET graph_status = 'queued' WHERE id = $1")
            .bind(a)
            .execute(&pool)
            .await?;
        sqlx::query(
            "INSERT INTO jobs (kind, payload, status)
             VALUES ('extract_document', jsonb_build_object('document_id', $1::text), 'queued')",
        )
        .bind(a)
        .execute(&pool)
        .await?;

        documents::delete(&pool, f.kb, a, Some(f.user)).await?;
        let failed: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM jobs
              WHERE kind = 'extract_document' AND payload->>'document_id' = $1::text
                AND status = 'failed'",
        )
        .bind(a)
        .fetch_one(&pool)
        .await?;
        assert_eq!(failed, 1, "the deletion stops the queued job");

        documents::restore(&pool, f.kb, a).await?;
        let (status,): (Option<String>,) =
            sqlx::query_as("SELECT graph_status FROM documents WHERE id = $1")
                .bind(a)
                .fetch_one(&pool)
                .await?;
        assert_eq!(
            status.as_deref(),
            Some("queued"),
            "the restore puts the document back in line"
        );
        // 一份新的抽取任务排上了。不限 attempts、也认 running：连着测试库的
        // worker 可能在事务一提交就把任务领走，被领过不是没排
        let queued: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM jobs
              WHERE kind = 'extract_document' AND payload->>'document_id' = $1::text
                AND status IN ('queued', 'running')",
        )
        .bind(a)
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            queued, 1,
            "a fresh extraction is queued for the restored document"
        );
        anyhow::Ok(())
    };
    let result = run.await;
    sqlx::query("DELETE FROM knowledge_bases WHERE id = $1")
        .bind(f.kb)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM organizations WHERE id = $1")
        .bind(f.org)
        .execute(&pool)
        .await?;
    result
}
