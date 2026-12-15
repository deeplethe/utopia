//! Database regression for the orchestration shared by KB and admin requeue routes.
use super::requeue_failed;
use sqlx::PgPool;
use utopia_store::jobs::RequeueScope;
use uuid::Uuid;

#[tokio::test]
async fn requeue_api_combines_policies_and_preserves_scope_filters() -> anyhow::Result<()> {
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let pool = PgPool::connect(&url).await?;
    let (org, kb, source, ws) = seed_source(&pool).await?;
    let other_kb = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO knowledge_bases(id,workspace_id,name) VALUES($1,$2,'other-requeue-kb')",
    )
    .bind(other_kb)
    .bind(ws)
    .execute(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    utopia_store::rss_full_content::initialize_source(&mut tx, source).await?;
    tx.commit().await?;
    utopia_store::rss_full_content::record_baseline(&pool, source, 1, &[]).await?;
    utopia_store::rss_full_content::discover(&pool, source, 1, &[entry("retry")]).await?;
    utopia_store::rss_full_content::claim_pending_and_enqueue(&pool, source, 1, 25, 5).await?;
    let rss: i64 = sqlx::query_scalar(
        "SELECT current_job_id FROM rss_full_content_entries WHERE source_id=$1",
    )
    .bind(source)
    .fetch_one(&pool)
    .await?;
    let kind = format!("requeue-test-{org}");
    let generic =
        utopia_store::jobs::enqueue(&pool, &kind, serde_json::json!({"kb_id":kb})).await?;
    let other =
        utopia_store::jobs::enqueue(&pool, &kind, serde_json::json!({"kb_id":other_kb})).await?;
    let ids = [rss, generic, other];
    // A future window isolates the global route policy from other shared-DB tests.
    let since = chrono::DateTime::parse_from_rfc3339("2100-01-01T00:00:00Z")?.to_utc();
    for (scope_kb, scope_kind, window, expected_ids) in [
        (Some(kb), None, since, vec![rss, generic]),
        (None, None, since, vec![rss, generic, other]),
        (Some(kb), Some(kind.as_str()), since, vec![generic]),
        (None, Some(kind.as_str()), since, vec![generic, other]),
        (Some(kb), Some("hydrate_rss_entry"), since, vec![rss]),
        (None, Some("hydrate_rss_entry"), since, vec![rss]),
        (Some(kb), None, since + chrono::Duration::seconds(1), vec![]),
        (None, None, since + chrono::Duration::seconds(1), vec![]),
    ] {
        sqlx::query("UPDATE jobs SET status='failed', attempts=3, updated_at=$2 WHERE id=ANY($1)")
            .bind(ids.as_slice())
            .bind(since)
            .execute(&pool)
            .await?;
        let count = requeue_failed(
            &pool,
            RequeueScope {
                kb_id: scope_kb,
                kind: scope_kind,
                failed_since: Some(window),
            },
        )
        .await?;
        assert_eq!(count, expected_ids.len() as u64);
        let mut queued: Vec<i64> = sqlx::query_scalar(
            // `status='queued'` alone is racy against a live worker: between the
            // UPDATE above and this SELECT the worker can claim the row and
            // flip it to 'running'. 'queued' or 'running' is both correct
            // post-requeue; attempts=0 was set by requeue_failed and stays.
            "SELECT id FROM jobs WHERE id=ANY($1) AND status IN ('queued','running') AND attempts=0 ORDER BY id",
        )
        .bind(ids.as_slice())
        .fetch_all(&pool)
        .await?;
        let mut expected_ids = expected_ids;
        queued.sort_unstable();
        expected_ids.sort_unstable();
        assert_eq!(queued, expected_ids);
    }
    sqlx::query("DELETE FROM jobs WHERE id=ANY($1)")
        .bind(ids.as_slice())
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM organizations WHERE id=$1")
        .bind(org)
        .execute(&pool)
        .await?;
    Ok(())
}

/// `jobs/active` 只报属于这个库的任务（任务18）：别的库排着的同种任务不该漏进来。
/// 与 requeue 测试同一套「共享测试库也经得起跑」的写法——最后清掉自己建的行。
#[tokio::test]
async fn active_jobs_lists_only_this_kb_and_its_binding_counts() -> anyhow::Result<()> {
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let pool = PgPool::connect(&url).await?;
    let (org, kb, _source, ws) = seed_source(&pool).await?;
    let other_kb = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO knowledge_bases(id,workspace_id,name) VALUES($1,$2,'other-active-kb')",
    )
    .bind(other_kb)
    .bind(ws)
    .execute(&pool)
    .await?;
    let mine =
        utopia_store::jobs::enqueue(&pool, "align_phrases", serde_json::json!({"kb_id": kb}))
            .await?;
    let theirs = utopia_store::jobs::enqueue(
        &pool,
        "align_phrases",
        serde_json::json!({"kb_id": other_kb}),
    )
    .await?;
    // 两侧绑定各来几条，验证 counts 也按库隔离：别的库的 bound 不该算进这个库的进度。
    // 表约束：id 无默认值（生产路径生成），且 bound 必须有 type_id（shape 检查）——
    // 照生产的样子先建两个类，再把 bound 绑上去
    let class_a = Uuid::now_v7();
    let class_c = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO entity_types (id, kb_id, key, label)
         VALUES ($1, $2, 'class-a', 'class-a'), ($3, $4, 'class-c', 'class-c')",
    )
    .bind(class_a)
    .bind(kb)
    .bind(class_c)
    .bind(other_kb)
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO type_bindings (id, kb_id, kind_word, words, type_id, status, decided_at)
         VALUES ($2, $1, 'word-a', '{}', $3, 'bound', now()),
                ($4, $1, 'word-b', '{}', NULL, 'none', now())",
    )
    .bind(kb)
    .bind(Uuid::now_v7())
    .bind(class_a)
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO type_bindings (id, kb_id, kind_word, words, type_id, status, decided_at)
         VALUES ($2, $1, 'word-c', '{}', $3, 'bound', now())",
    )
    .bind(other_kb)
    .bind(Uuid::now_v7())
    .bind(class_c)
    .execute(&pool)
    .await?;
    let active = utopia_store::jobs::active_in_kb(&pool, kb).await?;
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].kind, "align_phrases");
    let counts = utopia_store::type_bindings::counts_by_status(&pool, kb).await?;
    let bound = counts
        .iter()
        .find(|(s, _)| s == "bound")
        .map(|(_, n)| *n)
        .unwrap_or(0);
    let none = counts
        .iter()
        .find(|(s, _)| s == "none")
        .map(|(_, n)| *n)
        .unwrap_or(0);
    assert_eq!(bound, 1, "只数本库的 bound，别的库的 word-c 不算进来");
    assert_eq!(none, 1);
    sqlx::query("DELETE FROM type_bindings WHERE kb_id = ANY($1)")
        .bind([kb, other_kb].as_slice())
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM entity_types WHERE id = ANY($1)")
        .bind([class_a, class_c].as_slice())
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM jobs WHERE id=ANY($1)")
        .bind([mine, theirs].as_slice())
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM knowledge_bases WHERE id=$1")
        .bind(other_kb)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM organizations WHERE id=$1")
        .bind(org)
        .execute(&pool)
        .await?;
    Ok(())
}

async fn seed_source(pool: &PgPool) -> anyhow::Result<(Uuid, Uuid, Uuid, Uuid)> {
    let org_id = Uuid::now_v7();
    let workspace_id = Uuid::now_v7();
    let kb_id = Uuid::now_v7();
    let source_id = Uuid::now_v7();
    sqlx::query("INSERT INTO organizations (id, name) VALUES ($1, $2)")
        .bind(org_id)
        .bind(format!("rss-full-content-test-{org_id}"))
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO workspaces (id, org_id, name) VALUES ($1, $2, $3)")
        .bind(workspace_id)
        .bind(org_id)
        .bind("rss-full-content-test")
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO knowledge_bases (id, workspace_id, name) VALUES ($1, $2, $3)")
        .bind(kb_id)
        .bind(workspace_id)
        .bind("rss-full-content-test")
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO sources (id, kb_id, kind, name, config)
         VALUES ($1, $2, 'rss', $3, '{\"feed_url\":\"https://example.com/feed\",\"content_mode\":\"full_new_items\"}'::jsonb)",
    )
    .bind(source_id)
    .bind(kb_id)
    .bind("rss-full-content-test")
    .execute(pool)
    .await?;
    Ok((org_id, kb_id, source_id, workspace_id))
}

fn entry(key: impl Into<String>) -> utopia_store::rss_full_content::NewEntry {
    utopia_store::rss_full_content::NewEntry {
        external_key: key.into(),
        title: "Test entry".into(),
        article_url: Some("https://example.com/article".into()),
        summary: "A useful summary".into(),
        embedded_html: None,
        doc_time: None,
        has_usable_source: true,
    }
}
