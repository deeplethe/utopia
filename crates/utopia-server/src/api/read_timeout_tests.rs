//! A read that Postgres cancels on the interactive pool comes back as a clear "timed out", on the graph routes and in a tool result,
//! and not as a generic 500. Skipped without `UTOPIA_DATABASE_URL`.
//!
//! The read is held up by an exclusive lock on `entities`: only the interactive pool has a `statement_timeout`, so a read that
//! went through the main pool would wait for the lock instead of timing out.
use super::tools::{self, ToolCtx};
use crate::error::TIMED_OUT;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use sqlx::{PgPool, Postgres, Transaction};
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;
use uuid::Uuid;

const INTERACTIVE_TIMEOUT: Duration = Duration::from_millis(300);

/// `NOWAIT` and retry: queueing for the lock would stall every other test's read of `table` behind this one
async fn lock_table(pool: &PgPool, table: &str) -> anyhow::Result<Transaction<'static, Postgres>> {
    loop {
        let mut tx = pool.begin().await?;
        // Only locally fixed table names are interpolated.
        let locked = sqlx::query(&format!(
            "LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE NOWAIT"
        ))
        .execute(&mut *tx)
        .await;
        if locked.is_ok() {
            return Ok(tx);
        }
        tx.rollback().await?;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn state_with_slow_interactive_reads(
    url: &str,
    pool: &PgPool,
    dir: &std::path::Path,
) -> anyhow::Result<(crate::state::AppState, utopia_core::config::AppConfig)> {
    let config = utopia_core::config::AppConfig {
        data_dir: dir.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let search = Arc::new(utopia_search::SearchIndex::open(&dir.join("search"))?);
    let interactive = utopia_store::db::connect_interactive(url, 2, INTERACTIVE_TIMEOUT).await?;
    let state = crate::state::AppState::new(pool.clone(), &config, search, "test-only".into())
        .with_interactive_pool(interactive);
    Ok((state, config))
}

#[tokio::test]
async fn entity_search_answers_504_read_timed_out_when_the_interactive_read_hits_its_timeout(
) -> anyhow::Result<()> {
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let pool = PgPool::connect(&url).await?;
    utopia_store::db::migrate(&pool).await?;
    let [org, ws, kb, reader] = std::array::from_fn(|_| Uuid::now_v7());
    // Only locally generated UUIDs are interpolated into fixture SQL.
    sqlx::raw_sql(&format!(
        "INSERT INTO organizations(id,name) VALUES ('{org}','read-timeout');
         INSERT INTO workspaces(id,org_id,name) VALUES ('{ws}','{org}','read-timeout');
         INSERT INTO users(id,org_id,email,display_name,password_hash)
              VALUES ('{reader}','{org}','{reader}@timeout.test','reader','unused');
         INSERT INTO knowledge_bases(id,workspace_id,name) VALUES ('{kb}','{ws}','read-timeout');
         INSERT INTO kb_members(kb_id,user_id,role) VALUES ('{kb}','{reader}','viewer');"
    ))
    .execute(&pool)
    .await?;

    let outcome = async {
        let dir = tempfile::tempdir()?;
        let (state, config) = state_with_slow_interactive_reads(&url, &pool, dir.path()).await?;
        let token = crate::auth::issue_token(&state, reader)?;
        let app = crate::api::router(state, &config);
        let lock = lock_table(&pool, "entities").await?;
        let response = tokio::time::timeout(
            Duration::from_secs(10),
            app.oneshot(
                Request::builder()
                    .uri(format!("/api/v1/kbs/{kb}/entities?q=Alice"))
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())?,
            ),
        )
        .await;
        lock.rollback().await?;
        let response = response??;
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        anyhow::Ok((status, serde_json::from_slice::<Value>(&body)?))
    }
    .await;
    sqlx::query("DELETE FROM organizations WHERE id=$1")
        .bind(org)
        .execute(&pool)
        .await?;
    assert_eq!(
        outcome?,
        (
            StatusCode::GATEWAY_TIMEOUT,
            json!({ "error": TIMED_OUT, "code": "timed_out" })
        )
    );
    Ok(())
}

/// What a tool answers while `table` is locked and its reads go through the interactive pool
async fn tool_answer_while_locked(
    url: &str,
    pool: &PgPool,
    kb_id: Uuid,
    table: &str,
    tool: &str,
    args: Value,
    question: Option<&str>,
) -> anyhow::Result<(bool, String)> {
    let dir = tempfile::tempdir()?;
    let (state, _) = state_with_slow_interactive_reads(url, pool, dir.path()).await?;
    let ctx = ToolCtx {
        state: &state,
        kb_id,
        workspace_id: Uuid::now_v7(),
        mounted_sources: &[],
        can_write: false,
        actor: None,
        via_token: None,
        question,
    };
    let lock = lock_table(pool, table).await?;
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        tools::dispatch(&ctx, &mut tools::ToolSink::default(), tool, &args),
    )
    .await;
    lock.rollback().await?;
    let result = result?;
    Ok((result.is_error, result.text))
}

#[tokio::test]
async fn find_entities_says_the_read_timed_out_when_the_interactive_read_hits_its_timeout(
) -> anyhow::Result<()> {
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let pool = PgPool::connect(&url).await?;
    utopia_store::db::migrate(&pool).await?;
    let answer = tool_answer_while_locked(
        &url,
        &pool,
        Uuid::now_v7(),
        "entities",
        "find_entities",
        json!({ "name": "Alice" }),
        None,
    )
    .await?;
    assert_eq!(answer, (true, TIMED_OUT.into()));
    Ok(())
}

#[tokio::test]
async fn list_rules_says_the_read_timed_out_when_the_interactive_read_hits_its_timeout(
) -> anyhow::Result<()> {
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let pool = PgPool::connect(&url).await?;
    utopia_store::db::migrate(&pool).await?;
    let answer = tool_answer_while_locked(
        &url,
        &pool,
        Uuid::now_v7(),
        "attribute_rules",
        "list_rules",
        json!({}),
        None,
    )
    .await?;
    assert_eq!(answer, (true, TIMED_OUT.into()));
    Ok(())
}

#[tokio::test]
async fn search_chunks_says_the_read_timed_out_when_the_interactive_read_hits_its_timeout(
) -> anyhow::Result<()> {
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let pool = PgPool::connect(&url).await?;
    utopia_store::db::migrate(&pool).await?;
    let answer = tool_answer_while_locked(
        &url,
        &pool,
        Uuid::now_v7(),
        "chunks",
        "search_chunks",
        json!({ "query": "Alice" }),
        None,
    )
    .await?;
    assert_eq!(answer, (true, TIMED_OUT.into()));
    Ok(())
}

/// Citations, names, ranking and predicate matching are optional lookups: a failed one leaves the answer without
/// that part, but a timed-out one fails the call instead of thinning the answer unnoticed
#[test]
fn an_optional_read_is_skipped_when_it_fails_and_fails_the_call_when_it_times_out() {
    let lookup = |error| tools::optional_read::<Vec<u32>>(Err(error), "Optional lookup");
    assert_eq!(
        (
            tools::optional_read(Ok(vec![7]), "Optional lookup"),
            lookup(utopia_core::AppError::NotFound),
            lookup(utopia_core::AppError::Db(sqlx::Error::PoolTimedOut)),
        ),
        (Ok(Some(vec![7])), Ok(None), Err(TIMED_OUT.to_string()))
    );
}

/// Ranking same-named entities by the question reads the embedding settings: a timeout there fails the call
#[tokio::test]
async fn find_entities_says_the_read_timed_out_when_the_embedding_settings_read_hits_its_timeout(
) -> anyhow::Result<()> {
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let pool = PgPool::connect(&url).await?;
    utopia_store::db::migrate(&pool).await?;
    let [org, ws, kb, ty] = std::array::from_fn(|_| Uuid::now_v7());
    // Only locally generated UUIDs are interpolated into fixture SQL.
    sqlx::raw_sql(&format!(
        "INSERT INTO organizations(id,name) VALUES ('{org}','read-timeout');
         INSERT INTO workspaces(id,org_id,name) VALUES ('{ws}','{org}','read-timeout');
         INSERT INTO knowledge_bases(id,workspace_id,name) VALUES ('{kb}','{ws}','read-timeout');
         INSERT INTO entity_types(id,kb_id,key,label) VALUES ('{ty}','{kb}','person','Person');
         INSERT INTO entities(id,kb_id,type_id,canonical_name)
              VALUES ('{}','{kb}','{ty}','Alice Smith'), ('{}','{kb}','{ty}','Alice Jones');",
        Uuid::now_v7(),
        Uuid::now_v7()
    ))
    .execute(&pool)
    .await?;
    let answer = tool_answer_while_locked(
        &url,
        &pool,
        kb,
        "llm_settings",
        "find_entities",
        json!({ "name": "Alice" }),
        Some("Which Alice runs the lab?"),
    )
    .await;
    sqlx::query("DELETE FROM organizations WHERE id=$1")
        .bind(org)
        .execute(&pool)
        .await?;
    assert_eq!(answer?, (true, TIMED_OUT.into()));
    Ok(())
}
