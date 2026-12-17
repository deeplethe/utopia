use axum::extract::{Path, Query, State};
use axum::Json;
use serde::Deserialize;
use serde_json::json;
use utopia_core::models::{LlmSettings, Role};
use utopia_llm::ChatMessage;
use uuid::Uuid;

use crate::auth::AuthUser;
use crate::error::ApiResult;
use crate::llm_util;
use crate::state::AppState;

/// GET：脱敏视图（密钥只回传是否已配置）。
pub async fn get(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(workspace_id): Path<Uuid>,
) -> ApiResult<Json<serde_json::Value>> {
    utopia_store::workspaces::require_role(&state.pool, user.id, workspace_id, Role::Admin).await?;
    let s = utopia_store::settings::get(&state.pool, workspace_id).await?;
    Ok(Json(match s {
        None => json!({}),
        Some(s) => json!({
            "chat_base_url": s.chat_base_url,
            "chat_model": s.chat_model,
            "chat_reasoning_effort": s.chat_reasoning_effort,
            "has_chat_key": s.chat_api_key.as_deref().is_some_and(|k| !k.is_empty()),
            "embed_base_url": s.embed_base_url,
            "embed_model": s.embed_model,
            "embed_dim": s.embed_dim,
            "has_embed_key": s.embed_api_key.as_deref().is_some_and(|k| !k.is_empty()),
            "ocr_provider": s.ocr_provider,
            "ocr_base_url": s.ocr_base_url,
            "ocr_backend": s.ocr_backend,
            "ocr_model": s.ocr_model,
            "has_ocr_key": s.ocr_api_key.as_deref().is_some_and(|k| !k.is_empty()),
            "transcribe_base_url": s.transcribe_base_url,
            "transcribe_model": s.transcribe_model,
            "has_transcribe_key": s.transcribe_api_key.as_deref().is_some_and(|k| !k.is_empty()),
        }),
    }))
}

#[derive(Deserialize)]
pub struct PutSettingsReq {
    pub chat_base_url: Option<String>,
    /// None 或空串 = 保留旧密钥
    pub chat_api_key: Option<String>,
    pub chat_model: Option<String>,
    /// minimal | low | medium | high；空 = 不带字段，端点按默认。缺席 = 不改
    pub chat_reasoning_effort: Option<String>,
    pub embed_base_url: Option<String>,
    pub embed_api_key: Option<String>,
    pub embed_model: Option<String>,
    pub embed_dim: Option<i32>,
}

pub async fn put(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(workspace_id): Path<Uuid>,
    Json(req): Json<PutSettingsReq>,
) -> ApiResult<Json<serde_json::Value>> {
    utopia_store::workspaces::require_role(&state.pool, user.id, workspace_id, Role::Admin).await?;
    let nonempty = |v: &Option<String>| -> Option<String> {
        v.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    utopia_store::settings::upsert(
        &state.pool,
        workspace_id,
        nonempty(&req.chat_base_url).as_deref(),
        nonempty(&req.chat_api_key).as_deref(),
        nonempty(&req.chat_model).as_deref(),
        nonempty(&req.embed_base_url).as_deref(),
        nonempty(&req.embed_api_key).as_deref(),
        nonempty(&req.embed_model).as_deref(),
        req.embed_dim,
    )
    .await?;
    if let Some(effort) = &req.chat_reasoning_effort {
        let effort = nonempty(&Some(effort.clone()));
        if let Some(e) = effort.as_deref() {
            if !matches!(e, "none" | "minimal" | "low" | "medium" | "high") {
                return Err(utopia_core::AppError::invalid(
                    "bad_reasoning_effort",
                    "reasoning effort is one of none, minimal, low, medium, high, or empty",
                )
                .into());
            }
        }
        utopia_store::settings::set_chat_reasoning_effort(
            &state.pool,
            workspace_id,
            effort.as_deref(),
        )
        .await?;
    }
    // **配好嵌入模型的这一刻，就是本体索引能开工的最早时刻。**
    //
    // 注册时自动建的默认库会装上本体包，而那一刻还没有模型：`embed_ontology`
    // 空转即报 done，此后没有任何东西会再排一次——库里躺着一份没有向量的本体，
    // 直到有人去编辑本体或跑一次类型消解。于是默认库的第一批文档必然走
    // 「全量铺本体」那条又贵又差的路。
    //
    // 在这里补一次，索引在用户还在想上传什么的时候就建起来了。抽取那边也各自
    // 兜底（见 extraction.rs），这里只是把它提前，不是唯一的保障。
    if nonempty(&req.embed_model).is_some() {
        for kb in utopia_store::kbs::list(&state.pool, workspace_id).await? {
            let _ = utopia_store::jobs::enqueue_unless_queued(
                &state.pool,
                "embed_ontology",
                serde_json::json!({ "kb_id": kb.id }),
            )
            .await;
        }
    }
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct PutOcrReq {
    /// `mineru` 或 `ark`（0065）；老客户端不传时保留已有供应商，新设置默认 MinerU
    pub provider: Option<String>,
    /// 空 = 关掉：扫描件、图片照第一刀降级
    pub base_url: Option<String>,
    /// None 或空串 = 保留旧密钥；换供应商时不保留
    pub api_key: Option<String>,
    pub backend: Option<String>,
    /// 方舟的视觉模型名；MinerU 忽略
    pub model: Option<String>,
}

/// 版面识别服务（0040 第二刀）。单独一个接口：管理页上它是自己的一张卡片，存它不该把
/// 对话、嵌入那几列按表单里的空值抹掉。
///
/// 配上的这一刻，这个工作区里因为没有它而停在 failed 的扫描件、图片重新排进处理队列——
/// 告警里说的「配上会自己重新处理」就是这里
pub async fn put_ocr(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(workspace_id): Path<Uuid>,
    Json(req): Json<PutOcrReq>,
) -> ApiResult<Json<serde_json::Value>> {
    utopia_store::workspaces::require_role(&state.pool, user.id, workspace_id, Role::Admin).await?;
    let nonempty = |v: &Option<String>| -> Option<String> {
        v.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    let provider = nonempty(&req.provider);
    if provider
        .as_deref()
        .is_some_and(|p| !matches!(p, "mineru" | "ark"))
    {
        return Err(utopia_core::AppError::invalid(
            "unsupported_reader_provider",
            "The OCR provider must be mineru or ark",
        )
        .into());
    }
    let base_url = nonempty(&req.base_url);
    let saved = utopia_store::settings::upsert_ocr(
        &state.pool,
        workspace_id,
        provider.as_deref(),
        base_url.as_deref(),
        nonempty(&req.api_key).as_deref(),
        nonempty(&req.backend).as_deref(),
        nonempty(&req.model).as_deref(),
    )
    .await?;
    let mut requeued = 0usize;
    if saved.ocr_ready() {
        let docs =
            utopia_store::documents::requeue_waiting_for_reader(&state.pool, workspace_id, "ocr")
                .await?;
        requeued = docs.len();
        for (document_id, kb_id) in docs {
            state.emit_document(kb_id, document_id);
        }
    }
    Ok(Json(json!({ "ok": true, "requeued": requeued })))
}

#[derive(Deserialize)]
pub struct PutTranscribeReq {
    /// 地址或模型空 = 关掉：录音照第一刀降级
    pub base_url: Option<String>,
    /// None 或空串 = 保留旧密钥
    pub api_key: Option<String>,
    pub model: Option<String>,
}

/// 转写模型（0040 第三刀）。跟版面识别服务一样单独一个接口；配上的这一刀，这个工作区里
/// 等着转写的录音重新排队——包括上一个模型分不出说话人、被拒收的那些
pub async fn put_transcribe(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(workspace_id): Path<Uuid>,
    Json(req): Json<PutTranscribeReq>,
) -> ApiResult<Json<serde_json::Value>> {
    utopia_store::workspaces::require_role(&state.pool, user.id, workspace_id, Role::Admin).await?;
    let nonempty = |v: &Option<String>| -> Option<String> {
        v.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    let (base_url, model) = (nonempty(&req.base_url), nonempty(&req.model));
    utopia_store::settings::upsert_transcribe(
        &state.pool,
        workspace_id,
        base_url.as_deref(),
        nonempty(&req.api_key).as_deref(),
        model.as_deref(),
    )
    .await?;
    let mut requeued = 0usize;
    if base_url.is_some() && model.is_some() {
        let docs = utopia_store::documents::requeue_waiting_for_reader(
            &state.pool,
            workspace_id,
            "transcribe",
        )
        .await?;
        requeued = docs.len();
        for (document_id, kb_id) in docs {
            state.emit_document(kb_id, document_id);
        }
    }
    Ok(Json(json!({ "ok": true, "requeued": requeued })))
}

/// 对话模型按任务真正发出的三种请求各试一次（#1354）：普通一问；抽取那种流式、带完成上限、
/// 温度 0 的一问；带一个工具的一问。只发普通一问的话，拒收 `max_tokens`、`temperature` 或工具的
/// 端点照样「测试通过」，毛病要等到抽取任务成片失败、对话悄悄退回一步检索时才露出来。
/// 普通一问就失败的，端点本身不通，后两问不再发，免得同一个错报三遍。每问只要一个词，
/// 托管模型上花不了几个 token。后两问同时发，每一问都有 [`PROBE_LIMIT`] 的上限：接了连接却
/// 不说话的端点，最多让人等两个上限，而不是三次五分钟的沉默超时
async fn chat_checks(client: &utopia_llm::LlmClient) -> serde_json::Value {
    let msg = [ChatMessage {
        role: "user".into(),
        content: "Reply with exactly one word: OK".into(),
    }];
    let reply = match limited(client.chat(&msg)).await {
        Ok(reply) => reply.chars().take(50).collect::<String>(),
        Err(e) => return json!({ "ok": false, "error": e.to_string() }),
    };
    let tool = json!([{ "type": "function", "function": {
        "name": "ping", "description": "Answers pong.",
        "parameters": { "type": "object", "properties": {} } } }]);
    let ask = [json!({ "role": "user", "content": "Call the ping tool." })];
    let (streaming, tools) = tokio::join!(
        limited(async { client.chat_at_streaming(&msg, Some(0.0)).await.map(|_| ()) }),
        limited(async { client.chat_tools(&ask, &tool).await.map(|_| ()) }),
    );
    let failed: Vec<String> = [("streaming", &streaming), ("tools", &tools)]
        .into_iter()
        .filter_map(|(name, r)| r.as_ref().err().map(|e| format!("{name}: {e}")))
        .collect();
    let mut out = json!({
        "ok": failed.is_empty(),
        "reply": reply,
        "checks": { "plain": { "ok": true }, "streaming": check(&streaming), "tools": check(&tools) },
    });
    if !failed.is_empty() {
        out["error"] = json!(format!("plain ok; {}", failed.join("; ")));
    }
    out
}

/// 设置页测试里每一问的上限
const PROBE_LIMIT: std::time::Duration = std::time::Duration::from_secs(45);

async fn limited<T>(f: impl std::future::Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
    limited_for(PROBE_LIMIT, f).await
}

async fn limited_for<T>(
    limit: std::time::Duration,
    f: impl std::future::Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    tokio::time::timeout(limit, f)
        .await
        .unwrap_or_else(|_| Err(TimedOut(limit).into()))
}

/// 一问没在上限里答完。与被拒分开报（#1363 评审）：被拒说的是端点不收这个形状，超时说的是
/// 它没说话，读的人该去查的东西不一样
#[derive(Debug)]
struct TimedOut(std::time::Duration);

impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no answer within {} s", self.0.as_secs())
    }
}

impl std::error::Error for TimedOut {}

/// 没答完：撞上探测上限，或者更早撞上探测客户端自己的读超时（`chat_probe_client` 是 30 s，比上限短）
fn timed_out(e: &anyhow::Error) -> bool {
    e.downcast_ref::<TimedOut>().is_some()
        || e.chain().any(|c| {
            c.downcast_ref::<utopia_llm::Unreachable>()
                .is_some_and(|u| u.0.is_timeout())
        })
}

fn check(r: &anyhow::Result<()>) -> serde_json::Value {
    match r {
        Ok(()) => json!({ "ok": true }),
        Err(e) if timed_out(e) => {
            json!({ "ok": false, "timed_out": true, "error": e.to_string() })
        }
        Err(e) => json!({ "ok": false, "error": e.to_string() }),
    }
}

/// 设置页的四张模型卡，各有一个「测试」
#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ModelCard {
    Chat,
    Embed,
    Ocr,
    Transcribe,
}

#[derive(Deserialize)]
pub struct TestQuery {
    /// 只测这一张卡。缺席 = 四张都测
    pub card: Option<ModelCard>,
}

/// 测试时带来的、还没保存的那张卡（#1509）。字段名同 GET 的视图；缺席的字段用已保存的值，
/// 空的密钥也用已保存的——页面从来拿不到存着的密钥，只知道 `has_*_key`
#[derive(Deserialize)]
pub struct DraftSettings {
    pub chat_base_url: Option<String>,
    pub chat_api_key: Option<String>,
    pub chat_model: Option<String>,
    pub chat_reasoning_effort: Option<String>,
    pub embed_base_url: Option<String>,
    pub embed_api_key: Option<String>,
    pub embed_model: Option<String>,
    pub ocr_provider: Option<String>,
    pub ocr_base_url: Option<String>,
    pub ocr_api_key: Option<String>,
    pub ocr_backend: Option<String>,
    pub ocr_model: Option<String>,
    pub transcribe_base_url: Option<String>,
    pub transcribe_api_key: Option<String>,
    pub transcribe_model: Option<String>,
}

impl DraftSettings {
    /// 按保存时的规矩把草稿盖在已保存的那行上，只在内存里：空串 = 清掉，空密钥 = 留旧的，
    /// 换了读扫描件的供应商旧密钥不跟过去（同 `upsert_ocr`）
    fn over(self, saved: Option<LlmSettings>, workspace_id: Uuid) -> LlmSettings {
        fn nonempty(v: String) -> Option<String> {
            Some(v.trim().to_string()).filter(|v| !v.is_empty())
        }
        fn value(to: &mut Option<String>, v: Option<String>) {
            if let Some(v) = v {
                *to = nonempty(v);
            }
        }
        fn key(to: &mut Option<String>, v: Option<String>) {
            if let Some(k) = v.and_then(nonempty) {
                *to = Some(k);
            }
        }
        let mut s = saved.unwrap_or_else(|| LlmSettings {
            workspace_id,
            chat_base_url: None,
            chat_api_key: None,
            chat_model: None,
            embed_base_url: None,
            embed_api_key: None,
            embed_model: None,
            embed_dim: None,
            updated_at: chrono::Utc::now(),
            ocr_base_url: None,
            ocr_api_key: None,
            ocr_backend: None,
            ocr_provider: "mineru".into(),
            ocr_model: None,
            transcribe_base_url: None,
            transcribe_api_key: None,
            transcribe_model: None,
            chat_reasoning_effort: None,
        });
        value(&mut s.chat_base_url, self.chat_base_url);
        key(&mut s.chat_api_key, self.chat_api_key);
        value(&mut s.chat_model, self.chat_model);
        value(&mut s.chat_reasoning_effort, self.chat_reasoning_effort);
        value(&mut s.embed_base_url, self.embed_base_url);
        key(&mut s.embed_api_key, self.embed_api_key);
        value(&mut s.embed_model, self.embed_model);
        if let Some(p) = self.ocr_provider.and_then(nonempty) {
            if p != s.ocr_provider {
                s.ocr_api_key = None;
                s.ocr_provider = p;
            }
        }
        value(&mut s.ocr_base_url, self.ocr_base_url);
        key(&mut s.ocr_api_key, self.ocr_api_key);
        value(&mut s.ocr_backend, self.ocr_backend);
        value(&mut s.ocr_model, self.ocr_model);
        value(&mut s.transcribe_base_url, self.transcribe_base_url);
        key(&mut s.transcribe_api_key, self.transcribe_api_key);
        value(&mut s.transcribe_model, self.transcribe_model);
        s
    }
}

/// 连通性测试：对话按任务的三种请求形状各试一次（见 [`chat_checks`]）；embedding 试算一条并
/// 返回维度；版面识别服务问一声健康。带 `?card=`（[`ModelCard`]）只测那一张卡，回来的也只有
/// 那一项；不带就四张都测（#1424）。
///
/// 带了 [`DraftSettings`] 就测草稿盖在已保存值上的那一份（#1509）：先试再存，试的这份不进库，
/// 正在跑的任务也不会换到一份还没验证的配置上。两条路都不写库
pub async fn test(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(workspace_id): Path<Uuid>,
    Query(q): Query<TestQuery>,
    draft: Option<Json<DraftSettings>>,
) -> ApiResult<Json<serde_json::Value>> {
    utopia_store::workspaces::require_role(&state.pool, user.id, workspace_id, Role::Admin).await?;
    let s = utopia_store::settings::get(&state.pool, workspace_id).await?;
    let s = match draft {
        Some(Json(d)) => Some(d.over(s, workspace_id)),
        None => s,
    };
    Ok(Json(probe(s.as_ref(), q.card).await))
}

/// 只测点了的那张卡（#1424）。从前四张卡共用一次测试，按任意一张四套一起测；自 #1363 起
/// 对话一测要发三问，测嵌入、读扫描件的卡也跟着白花这几问的 token。回来的只有测了的那几项
async fn probe(s: Option<&LlmSettings>, only: Option<ModelCard>) -> serde_json::Value {
    let wants = |card| only.is_none_or(|c| c == card);
    let not_configured = || json!({ "ok": false, "error": "Not configured" });
    let mut out = serde_json::Map::new();

    if wants(ModelCard::Chat) {
        let chat_result = match s.and_then(llm_util::chat_probe_client) {
            None => not_configured(),
            Some(client) => chat_checks(&client).await,
        };
        out.insert("chat".into(), chat_result);
    }

    if wants(ModelCard::Embed) {
        let embed_result = match s.and_then(llm_util::embed_client) {
            None => not_configured(),
            Some(client) => match client.embed(&["connectivity test".to_string()]).await {
                Ok(v) if !v.is_empty() => json!({ "ok": true, "dim": v[0].len() }),
                Ok(_) => json!({ "ok": false, "error": "Empty response" }),
                Err(e) => json!({ "ok": false, "error": e.to_string() }),
            },
        };
        out.insert("embed".into(), embed_result);
    }

    if wants(ModelCard::Ocr) {
        let ocr_result = match s.and_then(crate::readers::Ocr::from_settings) {
            None => not_configured(),
            Some(ocr) => match ocr.health().await {
                Ok(h) => json!({ "ok": true, "version": h["version"] }),
                Err(e) => json!({ "ok": false, "error": format!("{e:#}") }),
            },
        };
        out.insert("ocr".into(), ocr_result);
    }

    if wants(ModelCard::Transcribe) {
        let transcribe_result = match s.and_then(crate::readers::Transcriber::from_settings) {
            None => not_configured(),
            Some(t) => match t.check().await {
                Ok(()) => json!({ "ok": true }),
                Err(e) => json!({ "ok": false, "error": format!("{e:#}") }),
            },
        };
        out.insert("transcribe".into(), transcribe_result);
    }

    out.into()
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    /// 只认普通与流式、见到工具就 400 的端点；`down` 时什么都 500。收到的请求体由测试逐个查
    async fn endpoint(down: bool) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(move |r: &Request| {
                let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
                if down {
                    return ResponseTemplate::new(500).set_body_string("down");
                }
                if body.get("tools").is_some() {
                    return ResponseTemplate::new(400).set_body_json(serde_json::json!({
                        "error": { "message": "tools are not supported by this deployment" } }));
                }
                if body["stream"] == true {
                    let frame = serde_json::json!({ "choices": [{ "index": 0, "delta": { "content": "OK" }, "finish_reason": "stop" }] });
                    return ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(format!("data: {frame}\n\ndata: [DONE]\n\n"));
                }
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "choices": [{ "message": { "role": "assistant", "content": "OK" }, "finish_reason": "stop" }] }))
            })
            .mount(&server)
            .await;
        server
    }

    async fn bodies(server: &MockServer) -> Vec<serde_json::Value> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn each_job_shape_is_sent_and_a_refused_one_is_named() {
        let server = endpoint(false).await;
        let out =
            super::chat_checks(&utopia_llm::LlmClient::new(&server.uri(), None, "scripted")).await;
        assert_eq!(out["ok"], false, "{out}");
        assert_eq!(out["checks"]["plain"]["ok"], true);
        assert_eq!(out["checks"]["streaming"]["ok"], true, "{out}");
        assert_eq!(out["checks"]["tools"]["ok"], false);
        let error = out["error"].as_str().unwrap();
        assert!(error.starts_with("plain ok; tools: "), "{error}");
        assert!(!error.contains("streaming:"), "{error}");

        let sent = bodies(&server).await;
        assert_eq!(sent.len(), 3, "{sent:?}");
        let plain = &sent[0];
        assert!(
            plain["stream"] == false
                && plain.get("tools").is_none()
                && plain.get("max_tokens").is_none(),
            "{plain}"
        );
        // 后两问同时发，到达的先后不定
        let streamed = sent
            .iter()
            .find(|b| b["stream"] == true)
            .expect("a streamed request");
        assert_eq!(streamed["temperature"], 0.0, "{streamed}");
        assert!(
            streamed["max_tokens"].as_u64().is_some_and(|n| n > 0),
            "the job's completion ceiling rides along: {streamed}"
        );
        let tooled = sent
            .iter()
            .find(|b| b.get("tools").is_some())
            .expect("a request with a tool");
        assert_eq!(tooled["tools"][0]["function"]["name"], "ping");
    }

    #[tokio::test]
    async fn a_probe_that_runs_out_of_time_reads_as_timed_out_not_refused() {
        let slow = async {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            anyhow::Ok(())
        };
        let r = super::limited_for(std::time::Duration::from_millis(20), slow).await;
        let c = super::check(&r);
        assert_eq!(c["timed_out"], true, "{c}");
        assert!(
            c["error"].as_str().unwrap().starts_with("no answer within"),
            "{c}"
        );
        let refused = super::check(&Err(anyhow::anyhow!("HTTP 400")));
        assert!(refused.get("timed_out").is_none(), "{refused}");
    }

    #[tokio::test]
    async fn a_read_timeout_before_the_limit_reads_as_timed_out() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(2)))
            .mount(&server)
            .await;
        let client = utopia_llm::LlmClient::with_timeouts(
            &server.uri(),
            None,
            "m",
            std::time::Duration::from_secs(1),
            std::time::Duration::from_millis(100),
        );
        let msg = [utopia_llm::ChatMessage {
            role: "user".into(),
            content: "x".into(),
        }];
        let r = super::limited_for(std::time::Duration::from_secs(10), async {
            client.chat(&msg).await.map(|_| ())
        })
        .await;
        let c = super::check(&r);
        assert_eq!(c["timed_out"], true, "{c}");
    }

    #[tokio::test]
    async fn an_endpoint_that_is_down_is_reported_once() {
        let server = endpoint(true).await;
        let out =
            super::chat_checks(&utopia_llm::LlmClient::new(&server.uri(), None, "scripted")).await;
        assert_eq!(out["ok"], false);
        assert!(out.get("checks").is_none(), "{out}");
        assert_eq!(
            bodies(&server).await.len(),
            1,
            "the streamed and tool shapes are not sent when the plain one fails"
        );
    }

    /// #1424：按嵌入卡的「测试」，对话模型一问都收不到；不指定卡的旧调用照旧四项都回
    #[tokio::test]
    async fn testing_one_card_sends_nothing_to_the_others() {
        let chat = endpoint(false).await;
        let s = utopia_core::models::LlmSettings {
            workspace_id: uuid::Uuid::nil(),
            chat_base_url: Some(chat.uri()),
            chat_api_key: None,
            chat_model: Some("scripted".into()),
            embed_base_url: None,
            embed_api_key: None,
            embed_model: None,
            embed_dim: None,
            updated_at: chrono::Utc::now(),
            ocr_base_url: None,
            ocr_api_key: None,
            ocr_backend: None,
            ocr_provider: "mineru".into(),
            ocr_model: None,
            transcribe_base_url: None,
            transcribe_api_key: None,
            transcribe_model: None,
            chat_reasoning_effort: None,
        };

        let out = super::probe(Some(&s), Some(super::ModelCard::Embed)).await;
        assert_eq!(
            out,
            serde_json::json!({ "embed": { "ok": false, "error": "Not configured" } })
        );
        assert!(bodies(&chat).await.is_empty());

        let all = super::probe(Some(&s), None).await;
        let cards: Vec<_> = all.as_object().unwrap().keys().collect();
        assert_eq!(cards, ["chat", "embed", "ocr", "transcribe"], "{all}");
        assert_eq!(bodies(&chat).await.len(), 3);
    }

    /// #1509：测试带着没存的对话卡，问的是草稿里的端点，空密钥用存着的那把，库里那行一字不动
    #[tokio::test]
    async fn a_draft_is_tested_without_being_saved() -> anyhow::Result<()> {
        use tower::ServiceExt;
        let Some(url) = utopia_store::test_db::url() else {
            return Ok(());
        };
        let pool = sqlx::PgPool::connect(&url).await?;
        utopia_store::db::migrate(&pool).await?;
        let [org, ws, admin] = [(); 3].map(|_| uuid::Uuid::now_v7());
        sqlx::raw_sql(&format!(
            "INSERT INTO organizations(id,name) VALUES ('{org}','draft-test');
             INSERT INTO workspaces(id,org_id,name) VALUES ('{ws}','{org}','draft-test');
             INSERT INTO users(id,org_id,email,display_name,password_hash)
                 VALUES ('{admin}','{org}','{admin}@draft.test','Admin','unused');
             INSERT INTO memberships(user_id,workspace_id,role) VALUES ('{admin}','{ws}','admin');"
        ))
        .execute(&pool)
        .await?;
        let (saved, draft) = (endpoint(false).await, endpoint(false).await);
        utopia_store::settings::upsert(
            &pool,
            ws,
            Some(&saved.uri()),
            Some("stored-key"),
            Some("saved-model"),
            None,
            None,
            None,
            None,
        )
        .await?;
        let row = || {
            sqlx::query_scalar::<_, String>(
                "SELECT to_jsonb(s)::text FROM llm_settings s WHERE workspace_id = $1",
            )
            .bind(ws)
            .fetch_one(&pool)
        };
        let before = row().await?;

        let dir = tempfile::tempdir()?;
        let cfg = utopia_core::config::AppConfig {
            data_dir: dir.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let search = std::sync::Arc::new(utopia_search::SearchIndex::open(
            &dir.path().join("search"),
        )?);
        let state = crate::state::AppState::new(pool.clone(), &cfg, search, "test-only".into());
        let token = crate::auth::issue_token(&state, admin)?;
        let body = serde_json::json!({
            "chat_base_url": draft.uri(), "chat_model": "draft-model", "chat_api_key": "" });
        let request =
            axum::http::Request::post(format!("/api/v1/workspaces/{ws}/settings/test?card=chat"))
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_string()))?;
        let response = crate::api::router(state, &cfg).oneshot(request).await?;
        assert_eq!(response.status(), 200);
        let out: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 1024 * 1024).await?,
        )?;
        assert_eq!(out["chat"]["checks"]["plain"]["ok"], true, "{out}");

        assert!(bodies(&saved).await.is_empty());
        let sent = draft.received_requests().await.unwrap();
        assert_eq!(sent.len(), 3);
        assert_eq!(bodies(&draft).await[0]["model"], "draft-model");
        assert_eq!(sent[0].headers["authorization"], "Bearer stored-key");
        assert_eq!(row().await?, before, "a draft test writes nothing");
        Ok(())
    }
}
