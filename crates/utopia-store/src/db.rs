use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use std::time::Duration;

/// 连接池上限的缺省。
///
/// **它不再与 worker 并发相等**（worker 缺省已是 64，见迁移 0011），这是有意的：
/// 后台任务大部分时间在等模型应答，那段时间既不占连接、也被按模型的信号量压在
/// 十来个以内。池子要覆盖的是**真在干活**的那些——每块的 epoch 检查、向量检索、
/// 未匹配统计这类短查询，它们会成串涌来。
///
/// 曾经写死 10，而 worker 默认 32——三倍超发，撞上来会先是请求变慢再是超时，
/// 而不是任何一处报错说"池子不够"。所以这个数的判据是"同时在跑的短查询有多少"，
/// 不是"有多少个任务槽位"；worker 再往上提时该重量的是前者。
const DEFAULT_MAX_CONNECTIONS: u32 = 32;

fn pool_options(max_connections: u32) -> PgPoolOptions {
    PgPoolOptions::new()
        .max_connections(max_connections)
        // 取不到连接时早点响亮地失败，而不是把请求悬在默认的 30 秒上——
        // 池子配小了要看得出来是池子的问题
        .acquire_timeout(Duration::from_secs(10))
}

/// 交互读的池子取主池的四分之一，至少 2 个
pub fn interactive_pool_size(main_max_connections: u32) -> u32 {
    (main_max_connections / 4).max(2)
}

/// 交互读（工具调用、图的读路由）用的池子：每个连接上都设了 `statement_timeout`，到点由 Postgres 自己取消。
/// 客户端超时只是不再等，查询还在库里跑，所以要服务端来管
pub async fn connect_interactive(
    database_url: &str,
    max_connections: u32,
    statement_timeout: Duration,
) -> anyhow::Result<PgPool> {
    let set_timeout = format!("SET statement_timeout = {}", statement_timeout.as_millis());
    Ok(pool_options(max_connections)
        .after_connect(move |connection, _meta| {
            let set_timeout = set_timeout.clone();
            Box::pin(async move {
                sqlx::query(&set_timeout).execute(connection).await?;
                Ok(())
            })
        })
        .connect(database_url)
        .await?)
}

pub async fn connect(database_url: &str, max_connections: Option<u32>) -> anyhow::Result<PgPool> {
    let max = max_connections.unwrap_or(DEFAULT_MAX_CONNECTIONS).max(2);
    let pool = pool_options(max).connect(database_url).await?;
    tracing::info!(max_connections = max, "数据库连接池已建立");
    Ok(pool)
}

pub async fn migrate(pool: &PgPool) -> anyhow::Result<()> {
    sqlx::migrate!("../../migrations").run(pool).await?;
    Ok(())
}

#[cfg(test)]
#[path = "db_interactive_tests.rs"]
mod interactive_tests;
