mod adjudication;
mod alerting;
mod api;
mod auth;
mod blob;
mod client_ctx;
mod docs_corpus;
mod errata;
mod error;
mod extraction;
mod extraction_open;
mod github_issues;
mod github_repo;
mod gitlab_issues;
mod gitlab_repo;
mod google_drive;
mod governance;
mod http_fetch;
mod implication;
mod ingest_sources;
mod jira_issues;
mod live;
mod llm_util;
mod mapping_index;
mod mappings;
mod memory_use;
#[cfg(test)]
mod namesake_scripted_cases;
mod notion;
mod object_storage;
mod ontology_agent;
mod ontology_index;
mod ontology_packs;
mod owl_import;
mod pack_alignment;
mod phrase_alignment;
mod pipeline;
mod pushed_keys;
mod query_engine;
mod rdf;
mod readers;
mod retrieval;
mod rss_full_content;
mod scenario_packs;
mod search_recovery;
mod state;
mod telemetry;
mod ticket;
#[cfg(test)]
mod ticket_golden_tests;
mod time_resolution;
mod time_text;
mod type_alignment;
mod type_resolution;
mod webdav;

use state::AppState;
use std::sync::Arc;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Layer;
use utopia_core::config::AppConfig;
use utopia_search::SearchIndex;
use uuid::Uuid;

/// Postgres 取消超过这么久的交互读（工具调用、图的读路由）
const INTERACTIVE_STATEMENT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// 记忆那条路带着「谁说的」（0015、0026）；别的任务没有这两个字段，
/// 读到默认值本就该如此
fn payload_proposer(payload: &serde_json::Value) -> utopia_core::models::Proposer {
    let uuid = |key: &str| {
        payload
            .get(key)
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse().ok())
    };
    utopia_core::models::Proposer {
        user_id: uuid("proposed_by"),
        token_id: uuid("proposed_token"),
    }
}

fn payload_document_id(payload: &serde_json::Value) -> anyhow::Result<Uuid> {
    payload
        .get("document_id")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("payload 缺少 document_id"))
}

/// 连库失败里最常见的一种误会，当场说清楚（#456）：compose 部署的数据库口令
/// 只在数据卷首次初始化时生效，之后改 .env 只改了应用这一头。看日志的人
/// 应该直接拿到那句该跑的命令，而不是来开 issue。
fn explain_db_error(e: anyhow::Error) -> anyhow::Error {
    if format!("{e:#}").contains("password authentication failed") {
        e.context(
            "The database rejected the password. In a docker compose deployment the password \
             is set only when the data volume is first initialised, so changing UTOPIA_DB_PASSWORD \
             later only changes what the app sends. Either set it in the database too — \
             docker compose exec db psql -U utopia -c \"ALTER USER utopia PASSWORD '<new password>'\" \
             — or start over with `docker compose --profile app down -v` (this deletes all data).",
        )
    } else {
        e
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();
    let (telemetry, otel_layer) = telemetry::init()?.unzip();
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,utopia=debug".into()),
        ))
        .with(otel_layer.flatten().map(|layer| {
            layer.with_filter(telemetry::otel_filter(|name| std::env::var(name).ok()))
        }))
        .init();

    let cfg = AppConfig::load()?;

    // 迁移要建表建触发器，运行时不需要那些权限。两者分开，应用才能用一个
    // 只读写业务表、对台账只增不改的受限角色连库。迁移池用完立即释放，
    // 那个高权限连接不在运行期常驻。
    let migration_url = cfg.migration_url().to_string();
    let separate_migration_role = cfg.migration_url.is_some();
    {
        let mig_pool = utopia_store::db::connect(&migration_url, Some(2))
            .await
            .map_err(explain_db_error)?;
        utopia_store::db::migrate(&mig_pool).await?;
        mig_pool.close().await;
    }
    if separate_migration_role {
        tracing::info!("数据库迁移完成（迁移身份与运行身份分离）");
    } else {
        tracing::info!("数据库迁移完成");
    }

    let pool = utopia_store::db::connect(&cfg.database_url, cfg.db_max_connections)
        .await
        .map_err(explain_db_error)?;

    if let Some(telemetry) = &telemetry {
        let queue_snapshot = telemetry::QueueSnapshot::default();
        telemetry::observe_queue_size(&telemetry.meter(), &queue_snapshot);
        telemetry::observe_oldest_wait(&telemetry.meter(), &queue_snapshot, chrono::Utc::now);
        let model_calls = telemetry::ModelCallMetrics::new(&telemetry.meter());
        utopia_llm::set_call_hook(move |call| telemetry::record_model_call(&model_calls, call));
        let queue_pool = pool.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(30));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                if let Err(e) = queue_snapshot.refresh(&queue_pool).await {
                    tracing::warn!(error = %e, "queue size refresh failed");
                }
            }
        });
    }

    // 凭据封印钥匙：环境变量优先，否则数据目录下的 secret.key（首次启动生成）。
    // **钥匙不进库**——库泄漏不等于凭据泄漏，是这一层的全部意义。空串按未设置处理，
    // 理由同下面的 JWT 密钥
    let secret_key = match cfg.secret_key.clone().filter(|s| !s.trim().is_empty()) {
        Some(text) => utopia_core::secrets::parse_key(&text).ok_or_else(|| {
            anyhow::anyhow!("UTOPIA_SECRET_KEY must be 32 bytes, as 64 hex characters or base64")
        })?,
        None => secret_key_file(std::path::Path::new(&cfg.data_dir))?,
    };
    utopia_core::secrets::init(secret_key);
    // 升级前落库的明文凭据在这里补封
    let sealed = utopia_store::sealing::backfill(&pool).await?;
    if sealed > 0 {
        tracing::info!(rows = sealed, "凭据补封完成");
    }

    let index_dir = std::path::Path::new(&cfg.data_dir).join("index");
    let search = Arc::new(search_recovery::open(&index_dir)?);
    tracing::info!("全文索引就绪: {}", index_dir.display());

    // **索引落空就自己重建，不给按钮。**
    //
    // 索引是独立于数据库的一份文件：换机器、卷没挂上、目录损坏，任何一样都会让它
    // 落空。而落空之后检索只会静默回零——界面上看不出任何异样，用户会以为是
    // 「确实没有匹配」。这种失败不该靠人先意识到再去点一个按钮。
    //
    // 判据是「库里有分块而索引空着」，不是「数目对不对得上」：后者在正常运行中
    // 也会短暂不等（一篇文档正在索引），拿它当判据会让每次启动都重建一遍。
    reindex_if_empty(&pool, &search, &index_dir).await;

    // JWT 密钥：环境变量优先（轮换、多实例显式对齐走这条），否则用库里那条；
    // 库里也没有就现生成一条存进去。生成放在这里而不是 store 里，是因为
    // OsRng 已经随 argon2 在 server 的依赖里，store 不必为此多一个依赖。
    // 空串按未设置处理：compose 里写 ${UTOPIA_JWT_SECRET:-} 时环境变量是存在但为空的，
    // 照字面读会得到 Some("")——一个所有部署都相同的空密钥，比默认值更糟。
    let jwt_secret = match cfg.jwt_secret.clone().filter(|s| !s.trim().is_empty()) {
        Some(s) => s,
        None => {
            let secret =
                utopia_store::access::ensure_jwt_secret(&pool, &auth::generate_jwt_secret())
                    .await?;
            tracing::info!("JWT 密钥取自部署设置（未显式配置 UTOPIA_JWT_SECRET）");
            secret
        }
    };

    let interactive_pool = utopia_store::db::connect_interactive(
        &cfg.database_url,
        utopia_store::db::interactive_pool_size(pool.options().get_max_connections()),
        INTERACTIVE_STATEMENT_TIMEOUT,
    )
    .await
    .map_err(explain_db_error)?;
    let state = AppState::new(pool.clone(), &cfg, search, jwt_secret)
        .with_interactive_pool(interactive_pool);
    api::oidc_routes::warn_about_password_login(&state);
    api::oidc_routes::warn_about_scopes();

    // worker 并发数：系统设置持久化，启动时装载；运行中经同一 AtomicUsize 热调
    let n = utopia_store::access::worker_concurrency(&pool)
        .await
        // 与 `deployment_settings.worker_concurrency` 的列缺省保持一致（迁移 0011）。
        // access::worker_concurrency 自己已经在「行不存在」时兜底到 64；这里再加一层
        // 是因为**函数本身报错**（DB 连不上、查询超时）也会落进来——这条路径上
        // 系统正在降级，让它跑 64 而不是 32 是迁移 0011 想避免的那个并发不足。
        .unwrap_or(64);
    state.worker_concurrency.store(
        n.clamp(1, 256) as usize,
        std::sync::atomic::Ordering::Relaxed,
    );

    // 任务分发：新任务类型在这里注册
    let worker_state = state.clone();
    let outcome_state = state.clone();
    let job_metrics = telemetry
        .as_ref()
        .map(|telemetry| telemetry::JobMetrics::new(&telemetry.meter()));
    tokio::spawn(utopia_store::jobs::run_worker(
        pool,
        state.worker_concurrency.clone(),
        memory_use::read,
        move |job| {
            let st = worker_state.clone();
            async move {
                // 任务失败时看一眼是不是模型端点连不上——那是系统级故障，
                // 而现在它只会留在 jobs.last_error 里，没有任何界面看得到
                //
                // 没救的失败在这里挂上标记，队列据此不再退避重试（#195）：
                // 判据在这一侧，因为 `utopia-store` 看不见 LLM 的错误类型
                let result = dispatch(&st, &job)
                    .await
                    .map_err(|e| match alerting::hopeless(&e) {
                        true => e.context(utopia_core::Terminal),
                        false => e,
                    });
                if let Err(e) = &result {
                    alerting::observe_job_failure(&st, &job, e).await;
                }
                result
            }
        },
        move |job, outcome, duration| {
            if let Some(metrics) = &job_metrics {
                telemetry::record_job_outcome(
                    metrics,
                    &telemetry::JobOutcome {
                        kind: &job.kind,
                        outcome,
                        duration,
                    },
                );
            }
            // 抽取失败时，文档状态随任务结果一起写下（queued 还会重试，failed 不会，#1581）；
            // 写下之后才通知页面，页面重读时读到的就是这个结果
            if job.kind == "extract_document" && outcome != "ok" {
                if let Ok(id) = payload_document_id(&job.payload) {
                    let st = outcome_state.clone();
                    tokio::spawn(async move {
                        if let Ok(doc) = utopia_store::documents::get(&st.pool, id).await {
                            st.emit_document(doc.kb_id, id);
                        }
                    });
                }
            }
        },
    ));

    alerting::spawn_retention_sweep(state.clone());

    // 定时摄入调度器：每分钟扫一次到期来源，入队同步任务
    let sched_state = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            match utopia_store::sources::due_sources(&sched_state.pool).await {
                Ok(due) => {
                    for s in due {
                        if let Err(e) =
                            utopia_store::sources::enqueue_sync(&sched_state.pool, s.id).await
                        {
                            tracing::warn!(source_id = %s.id, error = %e, "同步任务入队失败");
                        }
                    }
                }
                Err(e) => tracing::warn!(error = %e, "扫描到期来源失败"),
            }
        }
    });

    // 定时推理调度器（0002 R1）。
    //
    // **必须定时，不能只靠手点**：事实是持续变的——每篇文档抽取都在加边——而
    // 派生只在跑的那一刻算。不定时的话，下一篇文档进来之后图上的派生就是缺的，
    // 而这种缺失界面上看不出来（不是错，是新链没推）。
    //
    // 与来源同步共用一个节拍：每分钟扫一遍，到期的入队。真正的推导在任务里跑，
    // 不在这个循环里——一个大库全量重推可能要几秒，卡在调度循环里会拖住别的库
    let infer_state = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            if let Err(e) = utopia_store::reasoning::queue_due_inferences(&infer_state.pool).await {
                tracing::warn!(error = %e, "扫描到期推理失败");
            }
        }
    });

    // 治理的定时扫描（0025）：开关开着、队列里还有 agent 没看过的对的库，每小时排一轮。
    // 抽取结束与人的裁决各自即时排；这一轮兜的是失败重试耗尽之后留下的积压，
    // 所以是小时不是分钟——模型挂了的时候，每分钟撞一次没有意义
    let gov_state = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(3600));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            match utopia_store::governance::due(&gov_state.pool).await {
                Ok(due) => {
                    for kb_id in due {
                        if let Err(e) = utopia_store::jobs::enqueue_unless_queued(
                            &gov_state.pool,
                            "govern",
                            serde_json::json!({ "kb_id": kb_id }),
                        )
                        .await
                        {
                            tracing::warn!(kb_id = %kb_id, error = %e, "治理任务入队失败");
                        }
                    }
                }
                Err(e) => tracing::warn!(error = %e, "扫描治理积压失败"),
            }
        }
    });

    // 被取代的分块留不留向量由部署决定：不设 `UTOPIA_SUPERSEDED_VECTOR_DAYS` 就什么都不排
    if let Some(days) = cfg.superseded_vector_days {
        let prune_state = state.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(86_400));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let bases = match utopia_store::retention::bases(&prune_state.pool).await {
                    Ok(bases) => bases,
                    Err(e) => {
                        tracing::warn!(error = %e, "列出要清理的库失败");
                        continue;
                    }
                };
                for kb_id in bases {
                    if let Err(e) = utopia_store::jobs::enqueue_unless_queued(
                        &prune_state.pool,
                        utopia_store::retention::JOB_KIND,
                        serde_json::json!({ "kb_id": kb_id, "days": days }),
                    )
                    .await
                    {
                        tracing::warn!(kb_id = %kb_id, error = %e, "清理任务入队失败");
                    }
                }
            }
        });
    }

    let app = api::router(state, &cfg);
    let listener = tokio::net::TcpListener::bind(&cfg.bind_addr).await?;
    tracing::info!("Utopia 服务启动于 http://{}", cfg.bind_addr);

    // 浏览器可能把 localhost 解析为 ::1（IPv6）——配置为 IPv4 地址时补一个同端口的
    // IPv6 回环监听，避免「找不到 localhost」。绑定失败（端口被占/无 IPv6）仅告警。
    if let Ok(addr) = cfg.bind_addr.parse::<std::net::SocketAddrV4>() {
        let v6_addr = format!("[::1]:{}", addr.port());
        match tokio::net::TcpListener::bind(&v6_addr).await {
            Ok(v6_listener) => {
                tracing::info!("同时监听 http://{v6_addr}");
                let app_v6 = app.clone();
                tokio::spawn(async move {
                    let svc = app_v6.into_make_service_with_connect_info::<std::net::SocketAddr>();
                    if let Err(e) = axum::serve(v6_listener, svc).await {
                        tracing::warn!(error = %e, "IPv6 监听退出");
                    }
                });
            }
            Err(e) => tracing::warn!(error = %e, "IPv6 回环绑定失败（不影响 IPv4）"),
        }
    }

    // with_connect_info：审计需要真实的 TCP 对端地址。直连部署时它是唯一真值——
    // X-Forwarded-For 那些头此时并不存在，且本就不可轻信。
    let svc = app.into_make_service_with_connect_info::<std::net::SocketAddr>();
    axum::serve(listener, svc).await?;
    Ok(())
}

/// 索引空着而库里有东西 → 从库里重建一遍。
///
/// 失败只告警不阻断启动：检索退化成「暂时搜不到」，而整个服务起不来是更坏的
/// 结果。日志里那一行说清了发生什么，下次重启还会再试。
async fn reindex_if_empty(pool: &sqlx::PgPool, search: &SearchIndex, index_dir: &std::path::Path) {
    if !search.is_empty() {
        return;
    }
    let rows = match utopia_store::documents::all_chunks_for_index(pool).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "读分块失败，索引未重建");
            return;
        }
    };
    let total = rows.len();
    if total > 0 {
        tracing::info!(chunks = total, "全文索引是空的，从库里重建");
    }
    // Even an empty database completes an interrupted rebuild: otherwise the
    // marker would make every subsequent startup discard an empty generation.
    match search_recovery::rebuild(index_dir, search, rows) {
        Ok(()) if total > 0 => tracing::info!(chunks = total, "全文索引重建完成"),
        Ok(()) => {}
        Err(e) => tracing::warn!(error = %e, "全文索引未重建完，下次启动重试"),
    }
}
///
/// 任务分发：新任务类型在这里注册。
///
/// 单拎成函数而不是内联在闭包里，是为了让失败**有一个统一的出口**——
/// 上面那层要在每次失败时看一眼错误链，内联的话每个分支都得自己记得。
async fn dispatch(st: &state::AppState, job: &utopia_store::jobs::Job) -> anyhow::Result<()> {
    match job.kind.as_str() {
        "noop" => {
            tracing::info!(job_id = job.id, "noop 任务执行成功");
            Ok(())
        }
        "process_document" => {
            let id = payload_document_id(&job.payload)?;
            pipeline::process_document(st, id).await
        }
        "memory_ingest" => {
            let id = payload_document_id(&job.payload)?;
            pipeline::memory_ingest(st, id, payload_proposer(&job.payload)).await
        }
        "explore_mappings" => {
            let kb_id: Uuid = job
                .payload
                .get("kb_id")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("payload 缺少 kb_id"))?;
            mappings::explore_mappings(st, kb_id).await
        }
        // 定时重推（0002 R1）。**先记时间再推**——推导抛错时也不该让这个库
        // 在下一分钟被重新扫起来，那会变成一个每分钟失败一次的循环
        "materialize_inferences" => {
            let kb_id: Uuid = job
                .payload
                .get("kb_id")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("payload 缺少 kb_id"))?;
            utopia_store::reasoning::mark_inference_ran(&st.pool, kb_id).await?;
            let report = utopia_store::reasoning::materialize(&st.pool, kb_id).await?;
            // **到点对比**：`materialize` 本来就在拿这一轮算出来的对上库里现有的，
            // 所以「对比」不是新机制。这里只把那次对比的结果留下来给人看——
            // 没有变化时不写，免得台账被每小时一条「什么都没变」淹掉
            if report.inserted > 0 || report.invalidated > 0 {
                let _ = utopia_store::audit::record(
                    &st.pool,
                    Some(kb_id),
                    Uuid::nil(),
                    "inference.materialized",
                    "knowledge_base",
                    Some(kb_id),
                    serde_json::json!({
                        "scheduled": true,
                        "inserted": report.inserted,
                        "invalidated": report.invalidated,
                        "rules": report.rules,
                    }),
                )
                .await;
                st.emit_graph(kb_id);
            }
            Ok(())
        }
        "extract_document" => {
            let id = payload_document_id(&job.payload)?;
            extraction::extract_document(st, id, payload_proposer(&job.payload)).await
        }
        // 本体向量索引：**后台建，不卡请求**。
        // 一份 965 类的本体首次要嵌 2600 行，六到八分钟；放在
        // 交互请求里就是导入完之后第一个用到检索的人干等
        "embed_ontology" => {
            let kb_id: Uuid = job
                .payload
                .get("kb_id")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("payload 缺少 kb_id"))?;
            ontology_index::refresh(st, kb_id).await.map(|_| ())
        }
        // 向量索引（0035 / #512）：第一次写下某个维度的向量时排的，事务外
        // CONCURRENTLY 建。维度超过 HNSW 上限的到此为止，重试也建不出来
        "build_vector_index" => {
            let target = job
                .payload
                .get("table")
                .and_then(|v| v.as_str())
                .and_then(utopia_store::vector_index::Target::parse)
                .ok_or_else(|| anyhow::anyhow!("payload 缺少 table"))?;
            let dims =
                job.payload
                    .get("dims")
                    .and_then(|v| v.as_u64())
                    .ok_or_else(|| anyhow::anyhow!("payload 缺少 dims"))? as usize;
            let built = utopia_store::vector_index::build_as_owner(
                &st.pool,
                st.owner_database_url.as_deref(),
                target,
                dims,
            )
            .await
            .map_err(|e| match e {
                utopia_core::AppError::Validation(_) => {
                    anyhow::Error::from(e).context(utopia_core::Terminal)
                }
                other => anyhow::Error::from(other),
            })?;
            tracing::info!(
                index = %built.name,
                created = built.created,
                seconds = format!("{:.1}", built.seconds),
                "向量索引就绪"
            );
            Ok(())
        }
        // 时间提及按文档解析（0045）：抽完一篇排一个，重排一次就是重新解析
        // 类别词绑到类（0044 对齐的第一片）：库级任务，抽完一篇排一个，本体改了再排
        // 人定了一条短语签名，随判定同事务排下的重算（0051）。试锁不等：拿不到就
        // 挂 `Deferred` 十秒后再来，占着连接排队的是别人的池子；拿到了就是一次完整
        // 的按绑定重算，读的是当前绑定而不是判定时的载荷
        utopia_store::phrase_bindings::MATERIALIZE_KIND => {
            let kb_id: Uuid = job
                .payload
                .get("kb_id")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("payload 缺少 kb_id"))?;
            match utopia_store::materialize::try_materialize(&st.pool, kb_id).await? {
                Some(typed) => {
                    if typed.added > 0 || typed.merged > 0 || typed.retired > 0 {
                        let _ = utopia_store::audit::record(
                            &st.pool,
                            Some(kb_id),
                            Uuid::nil(),
                            "alignment.materialized",
                            "knowledge_base",
                            Some(kb_id),
                            serde_json::json!({
                                "job_id": job.id,
                                "added": typed.added,
                                "merged": typed.merged,
                                "retired": typed.retired,
                            }),
                        )
                        .await;
                        st.emit_graph(kb_id);
                    }
                    // 有新行才值得勘误看一眼；没新行的重算不排
                    if typed.added > 0 {
                        utopia_store::jobs::enqueue_unless_queued(
                            &st.pool,
                            utopia_store::errata::JOB_KIND,
                            serde_json::json!({ "kb_id": kb_id }),
                        )
                        .await?;
                    }
                    // 队列卡片按绑定的状态显示，重算完了才算这条判定「落地」
                    st.emit_review(kb_id);
                    Ok(())
                }
                None => Err(anyhow::anyhow!("typed projection busy").context(
                    utopia_core::Deferred::new(std::time::Duration::from_secs(10)),
                )),
            }
        }
        // 已批准的蕴含规则要的读数（0044 决定 3 第五片）：问模型、填缓存、排物化
        utopia_store::implication_rules::READ_KIND => {
            let kb_id: Uuid = job
                .payload
                .get("kb_id")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("payload 缺少 kb_id"))?;
            implication::read_phrases(st, kb_id).await
        }
        // 勘误 agent（0044 决定 7）：物化出了新行的文档，按文档复审类型化图谱
        utopia_store::errata::JOB_KIND => {
            let kb_id: Uuid = job
                .payload
                .get("kb_id")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("payload 缺少 kb_id"))?;
            errata::review(st, kb_id).await
        }
        "align_types" => {
            let kb_id: Uuid = job
                .payload
                .get("kb_id")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("payload 缺少 kb_id"))?;
            // 自己再排的那份带着第几次；文档、建类排的没有这一项
            let reask = job
                .payload
                .get("reask")
                .and_then(|v| v.as_u64())
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(0);
            type_alignment::align_types_reasking(st, kb_id, reask).await
        }
        // 关系短语按签名绑到属性（0044 对齐的第二片）：类别词绑完排一个，属性改了再排
        "align_phrases" => {
            let kb_id: Uuid = job
                .payload
                .get("kb_id")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("payload 缺少 kb_id"))?;
            // 自己再排的那份带着第几次；文档、本体、类别词对齐排的没有这一项
            let reask = job
                .payload
                .get("reask")
                .and_then(|v| v.as_u64())
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(0);
            phrase_alignment::align_phrases_reasking(st, kb_id, reask).await
        }
        "resolve_time" => {
            let id = payload_document_id(&job.payload)?;
            time_resolution::resolve_document(st, id).await
        }
        "resolve_types" => {
            let kb_id: Uuid = job
                .payload
                .get("kb_id")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("payload 缺少 kb_id"))?;
            type_resolution::resolve_types_job(st, kb_id).await
        }
        "adjudicate_entities" => {
            let kb_id: Uuid = job
                .payload
                .get("kb_id")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("payload 缺少 kb_id"))?;
            adjudication::adjudicate_entities(st, kb_id).await
        }
        utopia_store::retention::JOB_KIND => {
            let kb_id: Uuid = job
                .payload
                .get("kb_id")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("payload 缺少 kb_id"))?;
            let days = job
                .payload
                .get("days")
                .and_then(|v| v.as_i64())
                .ok_or_else(|| anyhow::anyhow!("payload 缺少 days"))?;
            let vectors_cleared =
                utopia_store::retention::prune_superseded(&st.pool, kb_id, days).await?;
            tracing::info!(
                %kb_id,
                days,
                vectors_cleared,
                "被取代的分块清理完成"
            );
            Ok(())
        }
        "govern" => {
            let kb_id: Uuid = job
                .payload
                .get("kb_id")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("payload 缺少 kb_id"))?;
            governance::govern(st, kb_id).await
        }
        "propose_ontology" => {
            let kb_id: Uuid = job
                .payload
                .get("kb_id")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("payload 缺少 kb_id"))?;
            // 测量用：payload 里 glossary = full 时每批送全词表（bench/agent.mjs）
            let full = job.payload.get("glossary").and_then(|v| v.as_str()) == Some("full");
            ontology_agent::propose_with(st, kb_id, full).await
        }
        "propose_questions" => {
            let kb_id: Uuid = job
                .payload
                .get("kb_id")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("payload 缺少 kb_id"))?;
            ontology_agent::propose_questions(st, kb_id)
                .await
                .map(|_| ())
        }
        "sync_source" => {
            let source_id: Uuid = job
                .payload
                .get("source_id")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("payload 缺少 source_id"))?;
            ingest_sources::sync_source(st, source_id).await.map(|_| ())
        }
        "hydrate_rss_entry" => {
            let source_id: Uuid = job
                .payload
                .get("source_id")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("payload 缺少 source_id"))?;
            let entry_id: Uuid = job
                .payload
                .get("rss_entry_id")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("payload 缺少 rss_entry_id"))?;
            rss_full_content::hydrate_entry(st, job.id, source_id, entry_id).await
        }
        other => anyhow::bail!("未知任务类型: {other}"),
    }
}

/// 数据目录下的封印钥匙：有就读，没有就生成一把写进去（unix 下 0600）。
/// 读出来解析不了就报错停下——静默生成一把新的会让库里已封的凭据全部打不开
fn secret_key_file(data_dir: &std::path::Path) -> anyhow::Result<[u8; 32]> {
    let path = data_dir.join("secret.key");
    if path.exists() {
        let text = std::fs::read_to_string(&path)?;
        return utopia_core::secrets::parse_key(&text).ok_or_else(|| {
            anyhow::anyhow!(
                "{} does not hold a 32-byte key (64 hex characters or base64)",
                path.display()
            )
        });
    }
    std::fs::create_dir_all(data_dir)?;
    let key = utopia_core::secrets::generate_key();
    std::fs::write(&path, utopia_core::secrets::key_to_hex(&key))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    tracing::info!(
        "生成了凭据封印钥匙: {}（备份数据目录时一起带走；UTOPIA_SECRET_KEY 可覆盖）",
        path.display()
    );
    Ok(key)
}
