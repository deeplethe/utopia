//! Whether pgvector can scan iteratively is asked on the search's own transaction: a read pool of one
//! connection still completes it. A failed probe is not remembered, so the next search asks again. It
//! touches the process-wide answer, so it is a binary of its own (see `tests/store/main.rs`).
use std::time::Duration;
use utopia_store::vector_index;

#[tokio::test]
async fn a_pool_of_one_probes_after_a_failed_probe_and_sets_relaxed_order() -> anyhow::Result<()> {
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(5))
        .connect(&url)
        .await?;
    utopia_store::db::migrate(&pool).await?;
    let searches = async {
        let mut aborted = pool.begin().await?;
        let _ = sqlx::query("SELECT 1/0").execute(&mut *aborted).await;
        let failed = vector_index::relaxed_order(&mut aborted).await;
        aborted.rollback().await?;
        let mut tx = pool.begin().await?;
        vector_index::relaxed_order(&mut tx).await?;
        let scan: String = sqlx::query_scalar("SELECT current_setting('hnsw.iterative_scan')")
            .fetch_one(&mut *tx)
            .await?;
        tx.rollback().await?;
        anyhow::Ok((failed.is_err(), scan))
    };
    let outcome = tokio::time::timeout(Duration::from_secs(3), searches).await;
    pool.close().await;
    assert_eq!(outcome??, (true, "relaxed_order".to_string()));
    Ok(())
}
