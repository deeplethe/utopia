//! `exact = false`：规范名或现行别名的一段能找到实体，只在本库里找，别的都找不到：
//! 别的库的名字、被合并掉的实体、已失效的别名、`known_as` 以外谓词下的字面值。
//!
//! 守着子串那一支的过滤条件改写成 id 集合之后的行为。
//!
//! 没有 `UTOPIA_DATABASE_URL` 就跳过。每个用例自己建、自己清。

use sqlx::PgPool;
use std::future::Future;
use utopia_store::{graph, names, resolution};
use uuid::Uuid;

struct Bases {
    pool: PgPool,
    kb: Uuid,
    elsewhere: Uuid,
}

impl Bases {
    async fn entity(&self, kb: Uuid, name: &str) -> anyhow::Result<Uuid> {
        let id = Uuid::now_v7();
        sqlx::query("INSERT INTO entities (id, kb_id, canonical_name) VALUES ($1, $2, $3)")
            .bind(id)
            .bind(kb)
            .bind(name)
            .execute(&self.pool)
            .await?;
        Ok(id)
    }

    async fn search(&self, text: &str) -> anyhow::Result<(Vec<Uuid>, i64)> {
        let (nodes, total) =
            graph::search_entities(&self.pool, self.kb, text, 10, 0, None, false).await?;
        Ok((nodes.iter().map(|node| node.id).collect(), total))
    }
}

async fn in_two_bases<Scenario, Outcome>(scenario: Scenario) -> anyhow::Result<()>
where
    Scenario: FnOnce(Bases) -> Outcome,
    Outcome: Future<Output = anyhow::Result<()>>,
{
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let pool = PgPool::connect(&url).await?;
    let (org, workspace, kb, elsewhere) = (
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
    );
    sqlx::query("INSERT INTO organizations (id, name) VALUES ($1, 'substring-search-test')")
        .bind(org)
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO workspaces (id, org_id, name) VALUES ($1, $2, 'substring-search-test')",
    )
    .bind(workspace)
    .bind(org)
    .execute(&pool)
    .await?;
    for base in [kb, elsewhere] {
        sqlx::query(
            "INSERT INTO knowledge_bases (id, workspace_id, name) VALUES ($1, $2, 'substring-search-test')",
        )
        .bind(base)
        .bind(workspace)
        .execute(&pool)
        .await?;
    }

    let outcome = scenario(Bases {
        pool: pool.clone(),
        kb,
        elsewhere,
    })
    .await;
    sqlx::query("DELETE FROM knowledge_bases WHERE workspace_id = $1")
        .bind(workspace)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM organizations WHERE id = $1")
        .bind(org)
        .execute(&pool)
        .await?;
    outcome
}

#[tokio::test]
async fn finds_an_entity_by_a_mixed_case_fragment_of_its_name() -> anyhow::Result<()> {
    in_two_bases(|bases| async move {
        let cluster = bases.entity(bases.kb, "Kubernetes Cluster").await?;
        bases.entity(bases.kb, "Postgres Primary").await?;

        assert_eq!(bases.search("uBeRn").await?, (vec![cluster], 1));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn finds_an_entity_once_by_a_mixed_case_fragment_of_its_alias() -> anyhow::Result<()> {
    in_two_bases(|bases| async move {
        let company = bases
            .entity(bases.kb, "International Business Machines")
            .await?;
        names::record(&bases.pool, bases.kb, company, "IBM", None, None).await?;
        names::record(&bases.pool, bases.kb, company, "Big Ibm", None, None).await?;

        assert_eq!(bases.search("iB").await?, (vec![company], 1));
        assert_eq!(bases.search("zzz-no-such-name").await?, (vec![], 0));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn skips_a_name_and_an_alias_of_another_knowledge_base() -> anyhow::Result<()> {
    in_two_bases(|bases| async move {
        bases.entity(bases.elsewhere, "Kubernetes Cluster").await?;
        let company = bases
            .entity(bases.elsewhere, "International Business Machines")
            .await?;
        names::record(&bases.pool, bases.elsewhere, company, "IBM", None, None).await?;

        assert_eq!(bases.search("kubern").await?, (vec![], 0));
        assert_eq!(bases.search("ibm").await?, (vec![], 0));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn returns_the_target_after_a_merge_and_the_source_after_its_revert() -> anyhow::Result<()> {
    in_two_bases(|bases| async move {
        let source = bases.entity(bases.kb, "Initech Corporation").await?;
        let target = bases.entity(bases.kb, "Globex").await?;
        names::record(
            &bases.pool,
            bases.kb,
            source,
            "Initech Corporation",
            None,
            None,
        )
        .await?;
        let merge =
            resolution::merge_entities(&bases.pool, bases.kb, source, target, None, "test").await?;
        assert_eq!(bases.search("nitech").await?, (vec![target], 1));

        resolution::revert_merge(&bases.pool, bases.kb, merge).await?;
        assert_eq!(bases.search("nitech").await?, (vec![source], 1));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn skips_an_invalidated_alias() -> anyhow::Result<()> {
    in_two_bases(|bases| async move {
        let company = bases
            .entity(bases.kb, "International Business Machines")
            .await?;
        let alias = names::record(&bases.pool, bases.kb, company, "Big Blue", None, None)
            .await?
            .expect("alias fact");
        sqlx::query("UPDATE facts SET invalidated_at = now() WHERE id = $1")
            .bind(alias)
            .execute(&bases.pool)
            .await?;

        assert_eq!(bases.search("big blu").await?, (vec![], 0));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn skips_a_literal_under_a_predicate_other_than_known_as() -> anyhow::Result<()> {
    in_two_bases(|bases| async move {
        let company = bases
            .entity(bases.kb, "International Business Machines")
            .await?;
        let nickname: Uuid = sqlx::query_scalar(
            "INSERT INTO relation_types (id, kb_id, key, label, kind, datatype, temporal)
             VALUES ($1, $2, 'nickname', 'nickname', 'attribute', 'text', 'event') RETURNING id",
        )
        .bind(Uuid::now_v7())
        .bind(bases.kb)
        .fetch_one(&bases.pool)
        .await?;
        graph::insert_value_fact(
            &bases.pool,
            bases.kb,
            company,
            Some(nickname),
            &serde_json::json!({ "value": "Big Blue" }),
            graph::Validity::default(),
            0.9,
        )
        .await?;

        assert_eq!(bases.search("big blu").await?, (vec![], 0));
        Ok(())
    })
    .await
}
