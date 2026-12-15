//! 失败任务回队列（#216）。
//!
//! 一个失败任务原本只能通过它属的对象再跑：文档能重抽、来源能重同步；`bootstrap_ontology`、
//! `adjudicate_entities` 这些没有对象可点。余额耗尽（#201 让它第一次就 failed）一批文档
//! 全停，充值之后要逐个点。这里给两个入口：库内（Editor）与全局（管理员），范围可按
//! 种类与失败时间收窄——告警上的「再跑一遍」传的就是那次故障的时间窗。

use axum::extract::{Path, State};
use axum::Json;
use serde::Deserialize;
use serde_json::json;
use utopia_core::models::Role;
use utopia_store::jobs::RequeueScope;
use uuid::Uuid;

use super::graph_routes::require_kb;
use crate::auth::AuthUser;
use crate::error::ApiResult;
use crate::state::AppState;

// Both API scopes must apply the same retry policies and report the combined total.
async fn requeue_failed(
    pool: &sqlx::PgPool,
    scope: RequeueScope<'_>,
) -> utopia_core::AppResult<u64> {
    let generic = utopia_store::jobs::requeue_failed(pool, scope).await?;
    let rss = utopia_store::rss_full_content::requeue_failed(pool, scope).await?;
    Ok(generic + rss)
}

#[cfg(test)]
#[path = "jobs_routes_tests.rs"]
mod tests;

#[derive(Deserialize, Default)]
pub struct RequeueBody {
    #[serde(default)]
    pub kind: Option<String>,
    /// 只排这个时刻之后失败的
    #[serde(default)]
    pub failed_since: Option<chrono::DateTime<chrono::Utc>>,
}

pub async fn failed_in_kb(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(kb_id): Path<Uuid>,
) -> ApiResult<Json<serde_json::Value>> {
    require_kb(&state, &user, kb_id, Role::Viewer).await?;
    let failed = utopia_store::jobs::failed_count(&state.pool, Some(kb_id)).await?;
    Ok(Json(json!({ "failed": failed })))
}

/// 这个库此刻还在跑或排着的任务，外加两侧对齐的进度（任务18：本体页「后台在跑什么」提示）。
/// 只有 kind 与状态，不带 last_error——那是失败任务的事，这里只回答「还有没有活没干完」。
pub async fn active_in_kb(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(kb_id): Path<Uuid>,
) -> ApiResult<Json<serde_json::Value>> {
    require_kb(&state, &user, kb_id, Role::Viewer).await?;
    let active = utopia_store::jobs::active_in_kb(&state.pool, kb_id).await?;
    let kind_words = utopia_store::type_bindings::counts_by_status(&state.pool, kb_id).await?;
    let phrases = utopia_store::phrase_bindings::counts_by_status(&state.pool, kb_id).await?;
    let counts = |rows: Vec<(String, i64)>| -> serde_json::Map<String, serde_json::Value> {
        rows.into_iter()
            .map(|(status, n)| (status, json!(n)))
            .collect()
    };
    Ok(Json(json!({
        "active": active,
        "bindings": {
            "kind_words": counts(kind_words),
            "phrases": counts(phrases),
        },
    })))
}

/// 一个任务跑完了没（0051）。人定一条短语签名时拿到的是 job id 而不是结果，
/// 结果要么从 `review` / `graph` 事件里等到，要么来这里问。Viewer 就能问：
/// 任务属于这个库才答，否则 404，与库里看不见的东西一个口径
pub async fn job_in_kb(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path((kb_id, job_id)): Path<(Uuid, i64)>,
) -> ApiResult<Json<serde_json::Value>> {
    require_kb(&state, &user, kb_id, Role::Viewer).await?;
    let job = utopia_store::jobs::status_in_kb(&state.pool, kb_id, job_id)
        .await?
        .ok_or(utopia_core::AppError::NotFound)?;
    Ok(Json(json!({ "job": job })))
}

pub async fn requeue_in_kb(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(kb_id): Path<Uuid>,
    Json(body): Json<RequeueBody>,
) -> ApiResult<Json<serde_json::Value>> {
    require_kb(&state, &user, kb_id, Role::Editor).await?;
    let requeued = requeue_failed(
        &state.pool,
        RequeueScope {
            kb_id: Some(kb_id),
            kind: body.kind.as_deref(),
            failed_since: body.failed_since,
        },
    )
    .await?;
    let _ = utopia_store::audit::record(
        &state.pool,
        Some(kb_id),
        user.id,
        "jobs.requeued",
        "kb",
        Some(kb_id),
        json!({ "requeued": requeued, "kind": body.kind, "failed_since": body.failed_since }),
    )
    .await;
    Ok(Json(json!({ "requeued": requeued })))
}

/// 全局重排：系统级告警（没有库的）从这里走。只给管理员——它碰的是所有库的任务
pub async fn requeue_all(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Json(body): Json<RequeueBody>,
) -> ApiResult<Json<serde_json::Value>> {
    if !user.is_admin {
        return Err(utopia_core::AppError::Forbidden.into());
    }
    let requeued = requeue_failed(
        &state.pool,
        RequeueScope {
            kb_id: None,
            kind: body.kind.as_deref(),
            failed_since: body.failed_since,
        },
    )
    .await?;
    let _ = utopia_store::audit::record(
        &state.pool,
        None,
        user.id,
        "jobs.requeued",
        "system",
        None,
        json!({ "requeued": requeued, "kind": body.kind, "failed_since": body.failed_since }),
    )
    .await;
    Ok(Json(json!({ "requeued": requeued })))
}
