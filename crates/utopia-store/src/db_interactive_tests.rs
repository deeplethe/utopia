//! 交互读的池子：大小取主池的四分之一、至少 2；每个连接上都有服务端的 `statement_timeout`，
//! 到点的语句由 Postgres 自己取消，调用方拿到的错误认得出是读超时。没有 `UTOPIA_DATABASE_URL` 就跳过。
use super::{connect_interactive, interactive_pool_size};
use std::time::Duration;
use utopia_core::AppError;

#[test]
fn pool_size_is_a_quarter_of_the_main_pool_and_at_least_2() {
    let sizes: Vec<u32> = [100, 32, 10, 8, 4, 2]
        .into_iter()
        .map(interactive_pool_size)
        .collect();
    assert_eq!(sizes, [25, 8, 2, 2, 2, 2]);
}

#[tokio::test]
async fn postgres_cancels_a_statement_that_outlives_the_timeout() -> anyhow::Result<()> {
    let Some(url) = crate::test_db::url() else {
        return Ok(());
    };
    let pool = connect_interactive(&url, 2, Duration::from_millis(200)).await?;

    let quick: i32 = sqlx::query_scalar("SELECT 1").fetch_one(&pool).await?;
    let slow = sqlx::query("SELECT pg_sleep(5)").execute(&pool).await;

    assert_eq!(quick, 1);
    assert!(AppError::from(slow.unwrap_err()).is_timeout());
    Ok(())
}
