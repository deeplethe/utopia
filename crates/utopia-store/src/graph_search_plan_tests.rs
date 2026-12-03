//! 子串搜索（`search_entities`，`exact = false`）不能把整张 `facts` 或整库的实体读一遍，生产库里别名那一半
//! 每次搜索都把所有库的名字事实走一遍，一次要几十秒。规范名与别名两边都得由三元组索引（`LIKE` 的位图扫描）
//! 按模式找出 id，而不是读完一个库再筛。
//!
//! 规划器按统计选索引，别的测试又在同时写共享的表。所以把迁移出来的表连列带索引复制成临时表，统计只来自
//! 这一个用例：被搜的库有两万个实体、两万条名字事实，另有五十个库各两千。
use super::search_count_sql;
use uuid::Uuid;

const OTHER_BASES: i32 = 50;
const OTHER_BASE_SIZE: i32 = 2000;
const SEARCHED_BASE_SIZE: i32 = 20000;

async fn build_tables(conn: &mut sqlx::PgConnection, on_commit: &str) -> anyhow::Result<Uuid> {
    for table in ["relation_types", "entities", "facts"] {
        sqlx::raw_sql(&format!(
            "CREATE TEMP TABLE {table} (LIKE public.{table} INCLUDING ALL) {on_commit}"
        ))
        .execute(&mut *conn)
        .await?;
    }
    let searched_base = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO relation_types (id, kb_id, key, label, builtin)
         SELECT gen_random_uuid(), CASE WHEN n = 0 THEN $1 ELSE gen_random_uuid() END, 'known_as', 'known as', true
           FROM generate_series(0, $2) n",
    )
    .bind(searched_base)
    .bind(OTHER_BASES)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO entities (id, kb_id, canonical_name)
         SELECT gen_random_uuid(), nr.kb_id, 'entity ' || n
           FROM relation_types nr, generate_series(1, CASE WHEN nr.kb_id = $1 THEN $2 ELSE $3 END) n",
    )
    .bind(searched_base)
    .bind(SEARCHED_BASE_SIZE)
    .bind(OTHER_BASE_SIZE)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO facts (id, kb_id, subject_id, predicate_id, object_value)
         SELECT gen_random_uuid(), nr.kb_id, gen_random_uuid(), nr.id, jsonb_build_object('value', 'alias ' || n)
           FROM relation_types nr, generate_series(1, CASE WHEN nr.kb_id = $1 THEN $2 ELSE $3 END) n",
    )
    .bind(searched_base)
    .bind(SEARCHED_BASE_SIZE)
    .bind(OTHER_BASE_SIZE)
    .execute(&mut *conn)
    .await?;
    sqlx::raw_sql(
        "ANALYZE pg_temp.relation_types; ANALYZE pg_temp.entities; ANALYZE pg_temp.facts",
    )
    .execute(&mut *conn)
    .await?;
    Ok(searched_base)
}

#[tokio::test]
async fn a_substring_search_reads_names_through_the_trigram_indexes() -> anyhow::Result<()> {
    let Some(url) = crate::test_db::url() else {
        return Ok(());
    };
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    let mut tx = pool.begin().await?;
    let searched_base = build_tables(&mut tx, "ON COMMIT DROP").await?;
    let plan: serde_json::Value = sqlx::query_scalar(&format!(
        "EXPLAIN (FORMAT JSON) {}",
        search_count_sql(false, false)
    ))
    .bind(searched_base)
    .bind("%alias 55%")
    .fetch_one(&mut *tx)
    .await?;
    tx.rollback().await?;

    let mut tables = Vec::new();
    tables_read_by_pattern_index(&plan[0]["Plan"], &mut tables);
    tables.sort();
    assert_eq!(tables, ["entities", "facts"], "{plan}");
    Ok(())
}

/// 同一条连接上连搜七次：sqlx 会缓存预备语句，第六次起 Postgres 可能改用忽略模式的通用计划，
/// 所以每次搜索都得按自己的文本重新规划（`persistent(false)`）。
#[tokio::test]
async fn a_short_search_is_planned_for_its_text_on_every_run() -> anyhow::Result<()> {
    let Some(url) = crate::test_db::url() else {
        return Ok(());
    };
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    let searched_base = {
        let mut conn = pool.acquire().await?;
        sqlx::raw_sql("SET plan_cache_mode = auto")
            .execute(&mut *conn)
            .await?;
        build_tables(&mut conn, "").await?
    };
    for _ in 0..7 {
        super::search_entities(&pool, searched_base, "zq", 50, 0, None, false).await?;
    }
    let generic_plans: Vec<i64> = sqlx::query_scalar(
        "SELECT generic_plans FROM pg_prepared_statements
          WHERE statement LIKE '%LIKE lower($2)%' AND statement NOT LIKE '%pg_prepared_statements%'",
    )
    .fetch_all(&pool)
    .await?;
    sqlx::raw_sql(
        "DROP TABLE pg_temp.facts; DROP TABLE pg_temp.entities; DROP TABLE pg_temp.relation_types",
    )
    .execute(&pool)
    .await?;

    assert_eq!(
        generic_plans.iter().sum::<i64>(),
        0,
        "generic plans per prepared search statement: {generic_plans:?}"
    );
    Ok(())
}

fn tables_read_by_pattern_index<'a>(node: &'a serde_json::Value, tables: &mut Vec<&'a str>) {
    let matches_pattern = node["Recheck Cond"]
        .as_str()
        .is_some_and(|cond| cond.contains("~~"));
    if node["Node Type"] == "Bitmap Heap Scan" && matches_pattern {
        tables.extend(node["Relation Name"].as_str());
    }
    for child in node["Plans"].as_array().into_iter().flatten() {
        tables_read_by_pattern_index(child, tables);
    }
}
