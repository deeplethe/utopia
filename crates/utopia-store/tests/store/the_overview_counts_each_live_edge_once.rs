//! `graph::overview` 在「现在」：每个实体的度数是碰着它的现行、非名字事实的条数，每条只数一次，只数本库的；
//! 被合并掉的实体不列出，它的事实记在合并目标上。
//!
//! 守着现在这条路的取节点语句从逐个实体数改成全库一趟数完之后的行为。
//!
//! 没有 `UTOPIA_DATABASE_URL` 就跳过。每个用例自己建、自己清。

use sqlx::PgPool;
use std::future::Future;
use utopia_store::{graph, names, resolution, temporal};
use uuid::Uuid;

struct Base {
    pool: PgPool,
    kb: Uuid,
    works_with: Uuid,
}

impl Base {
    async fn entity(&self, name: &str) -> anyhow::Result<Uuid> {
        entity_in(&self.pool, self.kb, name).await
    }

    async fn link(&self, subject: Uuid, object: Uuid) -> anyhow::Result<Uuid> {
        let (fact, _) = graph::insert_fact(
            &self.pool,
            self.kb,
            subject,
            Some(self.works_with),
            object,
            graph::Validity::default(),
            0.9,
        )
        .await?;
        Ok(fact)
    }

    async fn overview(&self) -> anyhow::Result<(Vec<(Uuid, i64)>, i64)> {
        let (nodes, _, total_nodes, _) =
            graph::overview(&self.pool, self.kb, 10, None, None).await?;
        Ok((
            nodes.iter().map(|node| (node.id, node.degree)).collect(),
            total_nodes,
        ))
    }
}

async fn entity_in(pool: &PgPool, kb: Uuid, name: &str) -> anyhow::Result<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO entities (id, kb_id, canonical_name) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(kb)
        .bind(name)
        .execute(pool)
        .await?;
    Ok(id)
}

async fn base_with_relation(pool: &PgPool, workspace: Uuid) -> anyhow::Result<(Uuid, Uuid)> {
    let kb = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO knowledge_bases (id, workspace_id, name) VALUES ($1, $2, 'overview-degree-test')",
    )
    .bind(kb)
    .bind(workspace)
    .execute(pool)
    .await?;
    let works_with = sqlx::query_scalar(
        "INSERT INTO relation_types (id, kb_id, key, label) VALUES ($1, $2, 'works_with', 'works with') RETURNING id",
    )
    .bind(Uuid::now_v7())
    .bind(kb)
    .fetch_one(pool)
    .await?;
    Ok((kb, works_with))
}

async fn in_base<Scenario, Outcome>(scenario: Scenario) -> anyhow::Result<()>
where
    Scenario: FnOnce(Base, PgPool, Uuid) -> Outcome,
    Outcome: Future<Output = anyhow::Result<()>>,
{
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let pool = PgPool::connect(&url).await?;
    let (org, workspace) = (Uuid::now_v7(), Uuid::now_v7());
    sqlx::query("INSERT INTO organizations (id, name) VALUES ($1, 'overview-degree-test')")
        .bind(org)
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO workspaces (id, org_id, name) VALUES ($1, $2, 'overview-degree-test')",
    )
    .bind(workspace)
    .bind(org)
    .execute(&pool)
    .await?;
    let (kb, works_with) = base_with_relation(&pool, workspace).await?;

    let base = Base {
        pool: pool.clone(),
        kb,
        works_with,
    };
    let outcome = scenario(base, pool.clone(), workspace).await;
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
async fn lists_entities_by_degree_highest_first_counting_each_end_once() -> anyhow::Result<()> {
    in_base(|base, _, _| async move {
        let leaf = base.entity("Leaf").await?;
        let hub = base.entity("Hub").await?;
        let middle = base.entity("Middle").await?;
        let ouroboros = base.entity("Ouroboros").await?;
        base.link(hub, leaf).await?;
        base.link(hub, middle).await?;
        base.link(hub, ouroboros).await?;
        base.link(middle, ouroboros).await?;
        base.link(ouroboros, ouroboros).await?;

        assert_eq!(
            base.overview().await?,
            (vec![(hub, 3), (ouroboros, 3), (middle, 2), (leaf, 1)], 4)
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn does_not_count_names_invalidated_facts_or_the_object_of_a_literal() -> anyhow::Result<()> {
    in_base(|base, _, _| async move {
        let company = base.entity("International Business Machines").await?;
        let partner = base.entity("Globex").await?;
        let city = base.entity("Lisbon").await?;
        let country = base.entity("Portugal").await?;
        names::record(&base.pool, base.kb, company, "IBM", None, None).await?;
        let retired = base.link(company, partner).await?;
        temporal::retract(&base.pool, base.kb, retired).await?;
        graph::insert_value_fact(
            &base.pool,
            base.kb,
            city,
            Some(base.works_with),
            &serde_json::json!({ "value": "545000" }),
            graph::Validity::default(),
            0.9,
        )
        .await?;

        assert_eq!(
            base.overview().await?,
            (vec![(city, 1), (company, 0), (partner, 0), (country, 0)], 4)
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn ignores_another_knowledge_base_and_moves_a_merged_entitys_facts_to_its_target(
) -> anyhow::Result<()> {
    in_base(|base, pool, workspace| async move {
        let (elsewhere, elsewhere_relation) = base_with_relation(&pool, workspace).await?;
        let stranger = entity_in(&pool, elsewhere, "Stranger").await?;
        let neighbour = entity_in(&pool, elsewhere, "Neighbour").await?;
        graph::insert_fact(
            &pool,
            elsewhere,
            stranger,
            Some(elsewhere_relation),
            neighbour,
            graph::Validity::default(),
            0.9,
        )
        .await?;
        let source = base.entity("Initech Corporation").await?;
        let target = base.entity("Globex").await?;
        let partner = base.entity("Hooli").await?;
        base.link(source, partner).await?;
        resolution::merge_entities(&pool, base.kb, source, target, None, "test").await?;

        assert_eq!(base.overview().await?, (vec![(target, 1), (partner, 1)], 2));
        Ok(())
    })
    .await
}
