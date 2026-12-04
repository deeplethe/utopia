//! 名字向量：召回的第二条通道（0041 决定 3，第 2 刀）。
//!
//! 通道 1 是字面相等：mention 的名字与某条名字事实 `normalize_name` 之后一样。它找不到
//! 简称（海探1 ↔ 海洋探测器1号）、找不到另一种文字写的同一个名字（#709），而这两种
//! 恰恰是「多名」被错拆成两个实体的主因。这里给每条名字事实存名字字符串本身的向量，
//! 查询时在同一个库里取最近的几条；**只提议，不决定**——最近的名字是不是同一个东西，
//! 由消解那头按既有规矩（画像、裁决器，往后是第 3 刀的证据）去判。
//!
//! 向量随嵌入模型走，不定维（与 `chunks.embedding` 同）。查询照 0035 的两条规矩写：
//! `<=>` 两侧 cast 到字面维度、谓词里带 `vector_dims(...) = N`，HNSW 建好了就走索引，
//! 没建走精确路径，结果一样。

use pgvector::Vector;
use sqlx::PgPool;
use utopia_core::AppResult;
use uuid::Uuid;

use crate::vector_index::{self, Target};

/// 一次最多提议几条。名字向量的近邻里真正相关的很少超过前几个；再多只是给裁决器
/// 添噪音。数值待 `identity.mjs` 定，先取一个不会刷爆队列的
pub const TOP_K: usize = 8;

/// 余弦下限。名字字符串的向量比整段文本的向量「紧」——两个不相干的名字也能有
/// 0.4 上下的余弦——所以这条线比画像的 `SIM_ATTACH` 高。同样是待测量的临时值
pub const SIM_FLOOR: f32 = 0.60;

/// 名字事实 `$fact` 有身份来源的证据（0071 决定 4、5）。写下证据时由触发器记进
/// `identity_names`（0129），读的一头只认那张表；这里只在证据被收回时核对还有没有
macro_rules! has_identity_evidence {
    ($fact:literal) => {
        concat!(
            "EXISTS (SELECT 1 FROM fact_evidence fe
                       JOIN documents d ON d.id = fe.document_id
                       JOIN sources s ON s.id = d.source_id
                      WHERE fe.fact_id = ",
            $fact,
            " AND s.kind = 'statements' AND s.config->>'names' = 'identity')"
        )
    };
}

/// `known_as` 的 id 用子查询取，不要改回 JOIN：子查询先算出一个值，`predicate_id = 它` 才成了
/// `facts_live_predicate_idx`（0115）的索引条件，扫描只碰这个库的名字事实，且仍按 id 走，
/// `ORDER BY ... LIMIT` 不用排序。写成 JOIN，规划器沿 `facts_kb_id_key` 把整个库按 id 读一遍，
/// 谓词只能逐行筛（#1296：20 万条事实的库上读 20 万行，这样读 2 万行）
///
/// 有身份来源证据的名字不补向量，哪怕散文也提到它（0071 决定 4、5）：`identity_names` 里有它
/// 就跳过，主键反连接，不再逐条算证据（#1472）
const PENDING_SQL: &str = "SELECT f.id, f.subject_id, f.object_value->>'value'
       FROM facts f
       LEFT JOIN name_vectors v ON v.fact_id = f.id
      WHERE f.kb_id = $1
        AND f.predicate_id = (SELECT nr.id FROM relation_types nr
                               WHERE nr.kb_id = $1 AND nr.builtin AND nr.key = $2)
        AND f.invalidated_at IS NULL AND f.object_value IS NOT NULL
        AND v.fact_id IS NULL
        AND NOT EXISTS (SELECT 1 FROM identity_names m WHERE m.fact_id = f.id)
      ORDER BY f.id
      LIMIT $3";

/// 还没有向量的名字事实：现行的、`known_as` 上的、`name_vectors` 里没有它的、
/// 不是身份名的。
/// 按写入先后取（`facts.id` 是 uuid v7，按它排即按写入排；这张表没有 created_at——
/// 端到端跑出来的：按一个不存在的列排，补向量每篇都静默失败），一次取一批
pub async fn pending(
    pool: &PgPool,
    kb_id: Uuid,
    limit: i64,
) -> AppResult<Vec<(Uuid, Uuid, String)>> {
    let rows: Vec<(Uuid, Uuid, String)> = sqlx::query_as(PENDING_SQL)
        .bind(kb_id)
        .bind(crate::names::KNOWN_AS)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

const DROP_FOR_SOURCE_SQL: &str = "DELETE FROM name_vectors v
          USING fact_evidence fe JOIN documents d ON d.id = fe.document_id
          WHERE fe.fact_id = v.fact_id AND d.source_id = $1";

const MARK_FOR_SOURCE_SQL: &str = "INSERT INTO identity_names (fact_id)
          SELECT DISTINCT fe.fact_id FROM fact_evidence fe
            JOIN documents d ON d.id = fe.document_id
            JOIN facts f ON f.id = fe.fact_id
            JOIN relation_types r ON r.id = f.predicate_id AND r.builtin AND r.key = $2
           WHERE d.source_id = $1
          ON CONFLICT DO NOTHING";

const CLEAR_FOR_SOURCE_SQL: &str = concat!(
    "DELETE FROM identity_names m USING fact_evidence fe JOIN documents d ON d.id = fe.document_id
      WHERE fe.fact_id = m.fact_id AND d.source_id = $1 AND NOT ",
    has_identity_evidence!("m.fact_id")
);

const DROP_FOR_DOCUMENT_SQL: &str = "DELETE FROM name_vectors v USING fact_evidence fe
          WHERE fe.fact_id = v.fact_id AND fe.document_id = $1";

/// 等这个来源上正在写身份名证据的事务提交，并挡住之后的，直到改开关的事务提交：与 0129 触发器
/// 取的共享锁是同一把。只有翻转身份名开关时取，改名、改别的配置不等物化
async fn lock_source_marks(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    source_id: Uuid,
) -> AppResult<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('identity_names:' || $1::text, 0))")
        .bind(source_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// 来源刚开了身份名（0071 决定 6）：有它文档证据的名字记为身份名，向量删掉，与改配置同一个事务
pub async fn drop_for_source(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    source_id: Uuid,
) -> AppResult<()> {
    lock_source_marks(tx, source_id).await?;
    sqlx::query(MARK_FOR_SOURCE_SQL)
        .bind(source_id)
        .bind(crate::names::KNOWN_AS)
        .execute(&mut **tx)
        .await?;
    sqlx::query(DROP_FOR_SOURCE_SQL)
        .bind(source_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// 来源刚关了身份名（0071 决定 6）：有它文档证据、别的身份来源也没有证据的名字不再是身份名，
/// 重新等着补向量。在改了配置的那个事务里调
pub async fn clear_for_source(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    source_id: Uuid,
) -> AppResult<()> {
    lock_source_marks(tx, source_id).await?;
    sqlx::query(CLEAR_FOR_SOURCE_SQL)
        .bind(source_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// 证据被收回（撤回合并，#1426）：这些名字要是没有身份证据了，就不再是身份名
pub async fn clear_without_identity_evidence(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    facts: &[Uuid],
) -> AppResult<()> {
    sqlx::query(concat!(
        "DELETE FROM identity_names m WHERE m.fact_id = ANY($1) AND NOT ",
        has_identity_evidence!("m.fact_id")
    ))
    .bind(facts)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// 身份来源的文档抽完（0071 决定 5）：散文先写下的名字向量，这篇给了它身份证据就删
pub async fn drop_for_document(pool: &PgPool, document_id: Uuid) -> AppResult<()> {
    sqlx::query(DROP_FOR_DOCUMENT_SQL)
        .bind(document_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// 合并把重复名字的证据抄到了存活的名字上（#1426）：抄过去的证据若是身份证据，触发器已记下
/// 这个名字，这里删它的向量
pub async fn drop_with_identity_evidence(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    facts: &[Uuid],
) -> AppResult<()> {
    if facts.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "DELETE FROM name_vectors v USING identity_names m
          WHERE v.fact_id = ANY($1) AND m.fact_id = v.fact_id",
    )
    .bind(facts)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// 写一批名字向量：`(fact_id, entity_id, embedding)`。同一条事实重写就覆盖（换了模型
/// 重算）。第一次写下这个维度的向量，索引就该排上了（0035）。
/// 写的时候再查一次：补向量算到一半，来源开了身份名或身份文档抽完删过一轮，
/// 这里不能把它写回去
pub async fn set(pool: &PgPool, kb_id: Uuid, items: &[(Uuid, Uuid, Vec<f32>)]) -> AppResult<()> {
    if items.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    for (fact_id, entity_id, emb) in items {
        sqlx::query(
            "INSERT INTO name_vectors (fact_id, kb_id, entity_id, embedding)
                 SELECT $1::uuid, $2::uuid, $3::uuid, $4::vector
                  WHERE NOT EXISTS (SELECT 1 FROM identity_names m WHERE m.fact_id = $1)
                 ON CONFLICT (fact_id) DO UPDATE SET embedding = EXCLUDED.embedding",
        )
        .bind(fact_id)
        .bind(kb_id)
        .bind(entity_id)
        .bind(Vector::from(emb.clone()))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    if let Some((_, _, first)) = items.first() {
        vector_index::request(pool, Target::NameVectors, first.len()).await?;
    }
    Ok(())
}

/// 一条被召回的名字：它挂在哪个实体上、那个实体是什么类、名字本身、与查询的余弦
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Near {
    pub entity_id: Uuid,
    pub fact_id: Uuid,
    pub name: String,
    pub type_id: Option<Uuid>,
    pub type_label: Option<String>,
    pub similarity: f32,
}

/// 同库里与查询向量最近的 `k` 条名字，按相似度降序。只看现行的名字事实、没被合并掉
/// 的实体。不按 `description` 过滤：被描述的东西没有名字事实（0044），JOIN facts 已经
/// 把它排除了；万一将来一个有名字的东西也带上描述，它的名字照样该被召回（#877 评审）。
///
/// 里层按索引能接住的形状取 `k * 4` 条最近的，外层再用事实与实体的状态过滤——过滤
/// 放在里层会让索引用不上（0035）；取四倍是给过滤留余量，名字事实作废和实体合并
/// 都不常见，通常一条都不会被滤掉
pub async fn nearest(pool: &PgPool, kb_id: Uuid, query: &[f32], k: usize) -> AppResult<Vec<Near>> {
    let dims = query.len();
    if dims == 0 || k == 0 {
        return Ok(Vec::new());
    }
    let distance = vector_index::distance("v.embedding", 2, dims);
    let same_dims = vector_index::same_dims("v.embedding", dims);
    let sql = format!(
        // 外层次序照 `vector_index::RESORT` 的规矩（`distance + 0, id`），列名限定到 CTE：
        // 外层还联着 facts / entities / entity_types，裸写 `id` 会二义
        "WITH near AS MATERIALIZED (
             SELECT v.fact_id AS id, v.entity_id, ({distance}) AS distance
               FROM name_vectors v
              WHERE v.kb_id = $1 AND {same_dims}
              ORDER BY {distance}
              LIMIT $3
         )
         SELECT n.entity_id, n.id AS fact_id,
                f.object_value->>'value' AS name,
                e.type_id,
                et.label AS type_label,
                (1 - n.distance)::real AS similarity
           FROM near n
           JOIN facts f ON f.id = n.id AND f.invalidated_at IS NULL
           JOIN entities e ON e.id = n.entity_id AND e.merged_into IS NULL
           LEFT JOIN entity_types et ON et.id = e.type_id
          ORDER BY n.distance + 0, n.id
          LIMIT $4",
    );
    let rows: Vec<Near> = sqlx::query_as(&sql)
        .bind(kb_id)
        .bind(Vector::from(query.to_vec()))
        .bind((k * 4) as i64)
        .bind(k as i64)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

#[cfg(test)]
#[path = "name_vectors_plan_tests.rs"]
mod plan_tests;
