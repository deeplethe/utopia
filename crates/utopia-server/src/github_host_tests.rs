//! A source's optional `host` points it at GitHub Enterprise: a bad host is refused
//! before any request, and a host-prefixed key keeps same-named repos apart.
use super::{sync_github_issues, sync_github_issues_with_client, sync_github_repo};
use serde_json::{json, Value};
use std::sync::Arc;
use utopia_core::models::Source;
use uuid::Uuid;
use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

struct Fixture {
    state: crate::state::AppState,
    source: Source,
    org: Uuid,
    _dir: tempfile::TempDir,
}

impl Fixture {
    async fn new(url: &str, kind: &str, config: Value) -> anyhow::Result<Self> {
        let pool = sqlx::PgPool::connect(url).await?;
        let (org, ws, kb, sid) = (
            Uuid::now_v7(),
            Uuid::now_v7(),
            Uuid::now_v7(),
            Uuid::now_v7(),
        );
        sqlx::raw_sql(&format!(
            "INSERT INTO organizations(id,name) VALUES('{org}','github-host-test');
             INSERT INTO workspaces(id,org_id,name) VALUES('{ws}','{org}','github-host-test');
             INSERT INTO knowledge_bases(id,workspace_id,name) VALUES('{kb}','{ws}','github-host-test');"
        ))
        .execute(&pool)
        .await?;
        sqlx::query("INSERT INTO sources(id,kb_id,kind,name,config) VALUES($1,$2,$3,'fixture',$4)")
            .bind(sid)
            .bind(kb)
            .bind(kind)
            .bind(config)
            .execute(&pool)
            .await?;
        let source = utopia_store::sources::get(&pool, sid).await?;
        let dir = tempfile::tempdir()?;
        let cfg = utopia_core::config::AppConfig {
            data_dir: dir.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let search = Arc::new(utopia_search::SearchIndex::open(
            &dir.path().join("search"),
        )?);
        let state = crate::state::AppState::new(pool, &cfg, search, "test-only".into());
        Ok(Self {
            state,
            source,
            org,
            _dir: dir,
        })
    }

    async fn keys(&self) -> anyhow::Result<Vec<String>> {
        Ok(
            sqlx::query_scalar("SELECT external_key FROM documents WHERE source_id=$1")
                .bind(self.source.id)
                .fetch_all(&self.state.pool)
                .await?,
        )
    }

    async fn cleanup(self) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM knowledge_bases WHERE id=$1")
            .bind(self.source.kb_id)
            .execute(&self.state.pool)
            .await?;
        sqlx::query("DELETE FROM organizations WHERE id=$1")
            .bind(self.org)
            .execute(&self.state.pool)
            .await?;
        Ok(())
    }
}

#[tokio::test]
async fn refuses_plain_http_host_before_any_request() -> anyhow::Result<()> {
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let expected = r#"github host "http://github.example.com" must use https"#;
    let config = json!({"repo":"test/repo","host":"http://github.example.com"});
    let issues = Fixture::new(&url, "github_issues", config.clone()).await?;
    let repo = Fixture::new(&url, "github_repo", config).await?;
    let results = (
        sync_github_issues(&issues.state, &issues.source, None).await,
        sync_github_repo(&repo.state, &repo.source).await,
    );
    let stored = (issues.keys().await?, repo.keys().await?);
    issues.cleanup().await?;
    repo.cleanup().await?;
    assert_eq!(results.0.unwrap_err().to_string(), expected);
    assert_eq!(results.1.unwrap_err().to_string(), expected);
    assert_eq!(stored, (vec![], vec![]));
    Ok(())
}

#[tokio::test]
async fn stores_issue_under_host_prefixed_key_for_enterprise_host() -> anyhow::Result<()> {
    let Some(url) = utopia_store::test_db::url() else {
        return Ok(());
    };
    let fixture = Fixture::new(
        &url,
        "github_issues",
        json!({"repo":"test/repo","host":"github.example.com"}),
    )
    .await?;
    let server = MockServer::start().await;
    let issue = json!([{
        "number": 18, "title": "Enterprise issue", "state": "open", "body": "text",
        "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-02T00:00:00Z",
    }]);
    Mock::given(method("GET"))
        .respond_with(move |request: &wiremock::Request| {
            let rows = if request.url.path() == "/repos/test/repo/issues" {
                issue.clone()
            } else {
                json!([])
            };
            ResponseTemplate::new(200).set_body_json(rows)
        })
        .mount(&server)
        .await;
    let http = reqwest::Client::builder().no_proxy().build()?;
    let synced =
        sync_github_issues_with_client(&fixture.state, &fixture.source, None, &http, &server.uri())
            .await;
    let keys = fixture.keys().await?;
    fixture.cleanup().await?;
    synced?;
    assert_eq!(keys, vec!["github:github.example.com/test/repo#18"]);
    Ok(())
}
