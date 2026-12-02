//! Agentic 对话：模型自主调用工具（文档检索 / 实体查找 / 时态事实）收集证据后作答。
//! 事件序列：step*（行动轨迹）| sources（引用清单，随检索增量更新）| delta*（增量文本）→ done | error。
//! 模型不支持 tool-calling 时自动降级为一次性 RAG 注入。

#[path = "chat_finalization.rs"]
mod finalization;

#[path = "chat_generation.rs"]
mod generation;

use generation::{Answer, ProducerEvent};

use super::agent;
use super::rig_model::{self, RigModel};
use crate::live::Frame;
use axum::extract::{Path, Query, State};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::Json;
use futures_util::{Stream, StreamExt};
use rig_agent::agent::{AgentBuilder, MultiTurnStreamItem, StreamingError};
use rig_agent::completion::PromptError;
use rig_agent::tool::server::ToolServer;
use rig_core::completion::{CompletionError, Document};
use rig_core::message::Message;
use rig_core::streaming::{StreamedAssistantContent, StreamedUserContent};
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeSet;
use std::convert::Infallible;
use utopia_core::models::{ChunkView, Role};
use utopia_core::AppError;
use utopia_llm::tool_result_message;
use uuid::Uuid;

use crate::auth::AuthUser;
use crate::error::ApiResult;
use crate::retrieval;
use crate::state::AppState;

/// 回放几个已认下的实体。上限是因为长会话会攒出几十个，全贴回去就把
/// 省下来的上下文又花掉了；按首次出现排序，早认下的通常是这场对话的主角。
const KNOWN_ENTITY_LIMIT: usize = 20;

const MAX_HISTORY: usize = 20;
const MAX_ROUNDS: usize = 6;

/// 一次没答成的生成（0004）：`code` 给界面去 `err.*` 表里查措辞，英文原句留给日志、
/// MCP 和不做本地化的客户端。**服务端不出显示文本**——`error` 帧与请求被拒用的是
/// 同一个信封 `{error, code}`，前端用同一个函数读
struct Failure {
    code: &'static str,
    message: String,
}

impl Failure {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// 模型那一侧的失败，按 `utopia_llm` 的错误类型给 code；认不出的算作答失败
    fn model(err: &anyhow::Error, message: impl Into<String>) -> Self {
        Self::new(model_failure_code(err).unwrap_or("answer_failed"), message)
    }
}

/// 模型端点的失败换成稳定的 code。类型是 `utopia_llm` 早就分好的：欠费、限流、
/// 暂时不可用、请求没送到或断在半路、其余的拒绝。这里只是把它们说给界面听
fn model_failure_code(err: &anyhow::Error) -> Option<&'static str> {
    if utopia_llm::out_of_credit(err).is_some() {
        Some("model_out_of_credit")
    } else if utopia_llm::rate_limited(err).is_some() {
        Some("model_rate_limited")
    } else if utopia_llm::unavailable(err).is_some() {
        Some("model_unavailable")
    } else if utopia_llm::is_unreachable(err)
        || err.chain().any(|e| e.is::<utopia_llm::Interrupted>())
    {
        Some("model_unreachable")
    } else if utopia_llm::context_too_long(err).is_some() {
        Some("context_too_long")
    } else if utopia_llm::rejected(err).is_some() {
        Some("model_rejected")
    } else {
        None
    }
}

/// 收尾关口（`agent::finalization_error`）拦下候选答案时说的那几句，换成 code。
/// 这几句以文本的形式穿过 `chat_finalization` 的边界，所以按原文认；测试直接拿
/// `finalization_error` 的输出来对，改了措辞会在那里失败，而不是悄悄丢掉 code
fn unpublishable_code(message: &str) -> Option<&'static str> {
    if message.contains("tool-control text") {
        Some("answer_tool_text")
    } else if message.contains("attempted a tool call")
        || message.contains("Tool calls are not answers")
    {
        Some("answer_tool_call")
    } else if message.contains("empty answer") {
        Some("answer_empty")
    } else if message.contains("size limit") {
        Some("answer_too_long")
    } else {
        None
    }
}

/// `remember` 曾整个停用过一段（见 `docs/decisions/0015`）：它那时会把一句话直接
/// 变成图上一条活边，实测里「记住 Acme 把总部搬到了深圳」落成的是一条**空谓词、
/// 0.9 置信**的边，而助手宣称的和图里得到的不是一回事。
///
/// 现在抽取侧接上了 `pending_facts`：记忆抽出的事实先等人点头，再进账本。
/// 这个开关留着，是为了下次再发现「工具会悄悄改图」时有地方立刻拉闸——
/// 宁可没有这个工具，也不要一个会悄悄改图的工具。
pub(super) const REMEMBER_ENABLED: bool = true;

#[derive(Deserialize)]
pub struct ChatReq {
    /// 缺省 = 新建会话（SSE 首个 `conversation` 事件回传 id）
    #[serde(default)]
    pub conversation_id: Option<Uuid>,
    /// 新问题的正文。重答时不读它：问的是库里存着的那一句
    pub message: String,
    /// 重答这场对话最后那个还没有回答的问题（#936）：不再存一遍，就地回答它
    #[serde(default)]
    pub retry_message_id: Option<Uuid>,
}

/// 已占住会话后检查重试资格，避免检查与登记之间另一轮已经写入回答。
/// 只接受本会话最后一条未回答的用户消息；拒绝时不改历史，也不调用模型。
///
/// 为什么要有重答（#936）：从前想再问一次只能重发，同一个问题就在历史里存了两遍，
/// 没有回答的那一遍还会在之后每一问里作为「没回答的一轮」回放给模型
async fn retry_question(
    state: &AppState,
    conversation_id: Uuid,
    question_id: Uuid,
) -> Result<String, AppError> {
    let target =
        utopia_store::conversations::retry_target(&state.pool, conversation_id, question_id)
            .await?
            .ok_or(AppError::NotFound)?;
    if target.role != "user" {
        return Err(AppError::invalid(
            "retry_not_question",
            "Only a question can be answered again",
        ));
    }
    if !target.last {
        return Err(AppError::CodedConflict {
            code: "retry_answered",
            message: "That question already has an answer, or the conversation went on after it"
                .into(),
        });
    }
    Ok(target.content)
}

/// 工具清单。**MCP 也用这一份**（`mcp.rs`）：名字、描述、参数 schema 抄成
/// 两套迟早分叉，而它们是与 `tools.rs` 执行侧的契约
pub(super) fn tools_schema(can_write: bool, data_source_names: &[String]) -> serde_json::Value {
    let mut tools = base_tools();
    if !data_source_names.is_empty() {
        if let Some(arr) = tools.as_array_mut() {
            arr.push(json!({
                "type": "function",
                "function": {
                    "name": "query_data",
                    "description": format!(
                        "Run a read-only SQL query against a mounted database. Available sources: \
                         {}. Search the source's schema document first (search_chunks) if unsure \
                         of tables/columns. Only a single SELECT/WITH statement is allowed; a \
                         LIMIT is enforced server-side; results come back as JSON lines. If the \
                         query errors, fix the SQL and retry once.",
                        data_source_names.join(", ")
                    ),
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "data_source": {
                                "type": "string",
                                "description": "Name of the mounted data source to query."
                            },
                            "sql": {
                                "type": "string",
                                "description": "One SELECT/WITH statement in the source's own SQL dialect (PostgreSQL, MySQL, ClickHouse, Trino, Databricks or Snowflake; the schema document names the engine)."
                            },
                            "purpose": {
                                "type": "string",
                                "description": "One short phrase: what this query answers (shown to the user)."
                            }
                        },
                        "required": ["data_source", "sql"]
                    }
                }
            }));
        }
    }
    if can_write && REMEMBER_ENABLED {
        if let Some(arr) = tools.as_array_mut() {
            arr.push(json!({
                "type": "function",
                "function": {
                    "name": "remember",
                    "description": "Record one memory episode into the knowledge base's temporal \
                        memory. Use ONLY when the user explicitly asks to remember/record \
                        something, or clearly states a decision or fact to keep. The sentence \
                        is stored immediately; facts extracted from it are PROPOSED and shown \
                        to the user for confirmation before they enter the knowledge graph. \
                        Never claim a fact was added to the graph. Do not use for casual \
                        conversation.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "text": {
                                "type": "string",
                                "description": "The episode to remember, one self-contained \
                                    statement (who/what, with names spelled out)."
                            },
                            "occurred_at": {
                                "type": "string",
                                "description": "Optional date the stated fact took effect \
                                    (YYYY, YYYY-MM, YYYY-MM-DD or RFC3339). Omit to use today."
                            }
                        },
                        "required": ["text"]
                    }
                }
            }));
        }
    }
    tools
}

/// 执行之前先看这次调用说清楚了没有。
///
/// **两种「没说清」以前都会安静地变成一次正常调用。**
///
/// 一是参数解析不出来。模型的输出撞上 token 上限时，`arguments` 会在半路断掉，
/// 那串 JSON 不完整。从前这里是 `unwrap_or_else(|_| json!({}))`——空对象，
/// 接着 `search_chunks` 里 `args["query"].as_str().unwrap_or(&query)` 回落到
/// **用户那句原话**，于是一次被截断的调用变成「拿用户的原问题去检索」，
/// 而轨迹上显示的是一条完全正常的 `search · 6 sources`。
///
/// 二是必填参数干脆没给。同一个回落，同一个结果。
///
/// 两种都不该猜。**回落产出的是一个看起来没问题的错误答案**，那比报错坏得多——
/// 报错模型会重试，猜出来的答案没有人会去核。
///
/// 判据直接取自工具表里的 `required`：加一个必填参数，这里自动跟上，
/// 不必记得来改第二处。
pub(super) fn check_call(
    tools: &serde_json::Value,
    name: &str,
    raw_args: &str,
) -> Result<serde_json::Value, (String, serde_json::Value)> {
    // 界面按字段说（#942）：哪个参数、没给还是给错了；整个解析不出来的没有 `param`
    let step = |detail: &str| super::tools::Step::new("tool", name, detail);
    let refuse = |step: super::tools::Step, message: String| (message, step.json());
    let Ok(args) = serde_json::from_str::<serde_json::Value>(raw_args) else {
        return Err(refuse(
            step("bad arguments").status("invalid"),
            format!(
                "The arguments for {name} were not valid JSON, so the call was not run. \
                 They were probably cut off. Call it again with complete arguments."
            ),
        ));
    };
    let function = tools
        .as_array()
        .into_iter()
        .flatten()
        .find(|t| t["function"]["name"] == name)
        .map(|t| &t["function"]);
    let required = function.and_then(|f| f["parameters"]["required"].as_array());
    for key in required.into_iter().flatten().filter_map(|k| k.as_str()) {
        // 空串与 null 都算没给：`{"query": ""}` 检索出来的东西与问题无关，
        // 而它同样会显示成一条正常的轨迹
        let missing = match args.get(key) {
            None | Some(serde_json::Value::Null) => true,
            Some(serde_json::Value::String(s)) => s.trim().is_empty(),
            Some(_) => false,
        };
        if missing {
            return Err(refuse(
                step(&format!("missing {key}")).missing(key),
                format!(
                    "{name} needs `{key}`, and it was missing or empty, so the call was not \
                     run. Call it again with `{key}` set."
                ),
            ));
        }
        // 判据同样取自工具表：schema 里写了 `format: uuid` 的参数，格式也在这一关挡。
        // 编出来的 id 到了工具里只能回「本库没有这篇文档」，模型会把它读成
        // 「库里真的没有」而放弃——那是又一个看起来没问题的错误答案
        let is_uuid =
            function.is_some_and(|f| f["parameters"]["properties"][key]["format"] == "uuid");
        if is_uuid
            && args[key]
                .as_str()
                .is_none_or(|s| s.trim().parse::<Uuid>().is_err())
        {
            return Err(refuse(
                step(&format!("invalid {key}")).invalid(key),
                format!(
                    "{name} needs `{key}` to be a uuid returned by another tool, and it was \
                     not, so the call was not run. Look the id up first, then call it again."
                ),
            ));
        }
        let is_string =
            function.is_some_and(|f| f["parameters"]["properties"][key]["type"] == "string");
        if is_string && !args[key].is_string() {
            return Err(refuse(
                step(&format!("invalid {key}")).invalid(key),
                format!(
                    "{name} needs `{key}`, which must be a string, so the call was not run. \
                     Call it again with `{key}` set to a string."
                ),
            ));
        }
    }
    Ok(args)
}

const MEMORY_PROMPT: &str = "\
    Memory: you can persist knowledge with the remember tool. Use it when the user says \
    \"remember/record this\" or states a decision meant to last. In your reply, say that the \
    sentence was recorded and that the facts extracted from it will be shown for the user's \
    confirmation before entering the graph; never say a fact is already in the graph. \
    Never invent memories, and never call it for small talk.";

/// 工具的 JSON schema——**给模型看的那一份**。
///
/// 留在 `chat.rs` 而不是 `tools.rs`：它是提示词的一部分，随对话策略走；
/// `tools.rs` 只管拿到参数之后干什么（见那个模块顶上的说明）。
/// MCP 也读它，所以对同模块开放——两边描述同一批工具，各写一份必然分叉。
pub(super) fn base_tools() -> serde_json::Value {
    json!([
        {
            "type": "function",
            "function": {
                "name": "search_chunks",
                "description": "Full-text + semantic search over the knowledge base documents. \
                    Returns numbered source excerpts you can cite as [n], each with the \
                    document_id it came from. Excerpts are cut short and only the best-matching \
                    sections come back, so when the answer may sit elsewhere in a hit, call \
                    get_document with that document_id to read the whole document.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Search query, phrased in the corpus language." },
                        "as_of": {
                            "type": "string",
                            "description": "Optional RECORD-time moment (YYYY-MM-DD or RFC3339): search only what the knowledge base held at that moment — earlier versions of documents, documents deleted since. Full-text recall stays current, so hits are correct but may be incomplete. Omit for the current base."
                        }
                    },
                    "required": ["query"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "get_document",
                "description": "Read ONE knowledge base document, all sections in order, up to \
                    24,000 body characters per call, by the document_id shown in search_chunks \
                    results. If truncated, call again with the offset in the notice to continue. Use it whenever \
                    a search hit looks like the right document but the excerpt does not contain \
                    the answer — action items, decisions and lists usually sit past the excerpt \
                    or in a section that did not match the query.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "document_id": {
                            "type": "string",
                            "format": "uuid",
                            "description": "Document id (uuid) from a search_chunks result line."
                        },
                        "offset": {
                            "type": "integer",
                            "minimum": 0,
                            "description": "Optional zero-based Unicode character position (default 0) across trimmed section bodies in order, excluding headers and separators. Use the next offset from a truncation notice; at or past the end returns no remaining text."
                        }
                    },
                    "required": ["document_id"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "search_docs",
                "description": "Search the Utopia product manual (the \"Utopia Charter\") — how \
                    the platform itself works (ingestion and sync, missing markers and versions, \
                    the graph and review flow, roles, settings) — and never the user's own \
                    documents, which live in search_chunks.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "What to look up in the manual." }
                    },
                    "required": ["query"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "find_entities",
                "description": "Look up entities in the knowledge graph by (partial) name. \
                    Returns id, name, type and a disambiguator when several entities share a name.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string", "description": "Entity name or a fragment of it." }
                    },
                    "required": ["name"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "entity_facts",
                "description": "Facts about one entity from the bi-temporal knowledge graph: \
                    relations with validity ranges (from → to; 'now' = still ongoing). \
                    The best tool for who/when/history questions. Use after find_entities. \
                    Pass `at` to see the world as of that date (server-side filter) — \
                    always do this for \"who was X in <year/month>\" questions. \
                    Conclusions from business rules and ontology axioms come back too, \
                    marked `[rule: <name>]`; an axiom names its defining property. \
                    The readings that made them true are included — take \
                    those as given rather than re-deriving them from the readings yourself. \
                    Output is grouped by predicate and cut at `limit`; use `offset` to continue. \
                    Narrow with predicate, object_type, since / until, or use timeline / neighbors / paths_between.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "entity_id": { "type": "string", "description": "Entity id (uuid) from find_entities, or an entity name (the server picks the best match and says which)." },
                        "predicate": { "type": "string", "description": "Optional: only facts whose relation name contains this (e.g. 'founder')." },
                        "object_type": { "type": "string", "description": "Optional: only facts whose other end is of this type (e.g. 'Person')." },
                        "since": { "type": "string", "description": "Optional WORLD-time window start: facts still holding after it." },
                        "until": { "type": "string", "description": "Optional WORLD-time window end: facts that had started by it." },
                        "limit": { "type": "integer", "description": "How many facts to return (default 80, max 300); the reply says when it is cut." },
                        "offset": { "type": "integer", "minimum": 0, "description": "Zero-based position in the filtered facts (default 0). Use the reply's next_offset to continue, keeping the entity, filters and time parameters unchanged." },
                        "at": {
                            "type": "string",
                            "description": "Optional as-of moment on the WORLD axis (YYYY, YYYY-MM, \
                                YYYY-MM-DD, or a zoned time). Only facts valid at that moment are \
                                returned. Omit for the full history."
                        },
                        "as_of": {
                            "type": "string",
                            "description": "Optional RECORD-time moment (YYYY-MM-DD or RFC3339): the facts as the knowledge base held them at that moment, before later corrections, retractions and merges. Use for 'what did we think / know / have on record as of <date>'. Independent of `at`: `at` is when something was true, `as_of` is when we believed it. Omit for today's understanding."
                        },
                        "before": {
                            "type": "string",
                            "description": "Optional RECORD-time instant copied exactly from a changes event: the facts as the knowledge base held them strictly before that change landed. Use it for 'before <correction / memo> arrived' — paste the event's timestamp, do not compute an earlier as_of yourself. Overrides as_of."
                        }
                    },
                    "required": ["entity_id"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "paths_between",
                "description": "How two entities are connected in the knowledge graph: the chains of facts that join them, up to 3 hops, shortest first. THE tool for 'what is the relation between A and B', 'how is X linked to Y', 'who connects A and B'. Both ends take an entity name or an id; with a name the server picks the best match and says which. Pass `at` to require every edge to hold at that moment (world time), `as_of` to read the base as recorded then. Each edge comes with its validity range.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "from": { "type": "string", "description": "One end: entity name, or an id from find_entities." },
                        "to": { "type": "string", "description": "The other end: entity name, or an id." },
                        "max_hops": { "type": "integer", "description": "Longest chain to consider, 1-3 (default 3)." },
                        "at": { "type": "string", "description": "Optional WORLD-time moment (YYYY, YYYY-MM, YYYY-MM-DD): every edge on a path must hold then." },
                        "as_of": { "type": "string", "description": "Optional RECORD-time moment: the paths as the base held them then." }
                    },
                    "required": ["from", "to"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "neighbors",
                "description": "The entities linked to one entity, grouped by predicate, one hop. Use it to see what surrounds an entity before deciding where to look next (each further hop is another call); narrow with `predicate` (e.g. 'founder', 'employee') or `object_type` (e.g. 'Person'). Attribute values are not neighbors; entity_facts has them.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "entity": { "type": "string", "description": "Entity name, or an id from find_entities." },
                        "predicate": { "type": "string", "description": "Optional: only relations whose name contains this." },
                        "object_type": { "type": "string", "description": "Optional: only neighbors of this type (name contains)." },
                        "at": { "type": "string", "description": "Optional WORLD-time moment: only links valid then." },
                        "as_of": { "type": "string", "description": "Optional RECORD-time moment." },
                        "limit": { "type": "integer", "description": "How many to return (default 40, max 300)." }
                    },
                    "required": ["entity"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "timeline",
                "description": "One entity's dated facts in world-time order: THE tool for 'the timeline of X', 'the history of X', 'what happened to X between <year> and <year>'. Only facts with a stated date appear; narrow with `since` / `until` (world time) or `predicate`.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "entity": { "type": "string", "description": "Entity name, or an id from find_entities." },
                        "since": { "type": "string", "description": "Optional start of the window (YYYY, YYYY-MM, YYYY-MM-DD)." },
                        "until": { "type": "string", "description": "Optional end of the window." },
                        "predicate": { "type": "string", "description": "Optional: only relations whose name contains this." },
                        "as_of": { "type": "string", "description": "Optional RECORD-time moment: the timeline as the base held it then." },
                        "limit": { "type": "integer", "description": "How many to return (default 60, max 300)." }
                    },
                    "required": ["entity"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "list_rules",
                "description": "The business rules and declared ontology axioms of this base. \
                    Business rules show what each one concludes and the exact conditions it \
                    tests, thresholds included. Ontology axioms name the defining properties \
                    and the relations they imply, and say when derivation is off for this base. Read the rule to \
                    explain WHY something was concluded, or to answer \"what counts as X here\". \
                    Do not re-implement a rule's comparison yourself; ask entity_facts or \
                    rule_matches for what it actually concluded. rule_matches takes business \
                    rule ids only.",
                "parameters": { "type": "object", "properties": {} }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "rule_matches",
                "description": "Which entities a business rule currently marks, with the \
                    readings that made each one true. Use it for \"which wells are gas-bearing\" \
                    style questions — one call instead of checking every entity. \
                    Get the rule id from list_rules.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "rule_id": { "type": "string", "description": "Rule id (uuid) from list_rules." },
                        "limit": { "type": "integer", "description": "How many to return (default 50, max 200)." }
                    },
                    "required": ["rule_id"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "changes",
                "description": "What the graph LEARNED or REVISED in a window of record time — \
                    the belief axis. Answers \"what changed since X\", \"what did we get wrong\", \
                    \"what is new this quarter\", and needs no entity, so use it when the \
                    question names a period rather than a subject. \
                    Events: asserted (new claim), corrected (a claim replaced by a revised one), \
                    rejected (a claim withdrawn), merged (folded into another claim) — each with \
                    the document it came from. \
                    NOT the same axis as entity_facts(at): that asks \"what was true on date D\"; \
                    this asks \"what did we change our mind about between D1 and D2\". A fact \
                    about 2019 can be recorded in 2026 — this windows on when we recorded it. \
                    Each event starts with its exact UTC RFC3339 record timestamp, including \
                    fractional seconds. \
                    For 'before a correction arrived', find that event here and pass its \
                    timestamp, exactly as printed, to entity_facts as `before`. Keep at for the \
                    world date asked about. Returns up to 40 events; use `offset` to continue.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "since": {
                            "type": "string",
                            "description": "Start of the window (YYYY, YYYY-MM or YYYY-MM-DD), inclusive — a year or month means its first day."
                        },
                        "until": {
                            "type": "string",
                            "description": "End of the window (YYYY, YYYY-MM or YYYY-MM-DD), \
                                inclusive of that whole day, month or year. Omit for 'up to now'."
                        },
                        "entity_id": {
                            "type": "string",
                            "description": "Optional entity id from find_entities, to narrow the \
                                window to changes touching that one entity."
                        },
                        "kinds": {
                            "type": "array",
                            "items": {
                                "type": "string",
                                "enum": ["asserted", "corrected", "rejected", "merged"]
                            },
                            "description": "Optional filter. A freshly ingested corpus is nearly \
                                all 'asserted'; pass [\"corrected\", \"rejected\"] to isolate \
                                the places we actually changed our mind."
                        },
                        "offset": { "type": "integer", "minimum": 0, "description": "Zero-based position in the matching events (default 0). Use the reply's next_offset to continue, keeping the window and filters unchanged." }
                    },
                    "required": ["since"]
                }
            }
        }
    ])
}

const SYSTEM_PROMPT: &str = "You are the assistant of Utopia, a temporal knowledge platform. \
    You have tools: search_chunks (document search) and get_document (paged text of one \
    document found by search), find_entities, entity_facts, neighbors, timeline, \
    paths_between and changes (a bi-temporal knowledge graph), and search_docs (Utopia's \
    own manual, the Charter).\n\
    The knowledge base holds whatever its owners ingested: documents, and a graph extracted \
    from them. You do not know what is in it until you look; public companies, well-known \
    people and events are as likely to be there as private material. A question you could \
    answer from memory is still answered from the base, and \"general knowledge\" is never a \
    reason to skip the tools. Never say the base lacks something you have not searched for.\n\
    search_chunks returns short excerpts of the best-matching sections only. When a hit is \
    clearly the right document but the excerpt does not carry the answer, read the whole \
    document with get_document before saying the knowledge base does not have it. If a \
    document read is truncated, continue with the offset in its notice; a partial read is \
    not the full document and cannot establish that the document lacks the answer.\n\
    The graph has TWO independent time axes:\n\
    - World time — when something was true. entity_facts(`at` = as of that date).\n\
    - Record time — when we came to believe it, and when we revised it. entity_facts and search_chunks take `as_of` = the base as it stood at that moment, before later corrections, retractions and merges; changes lists what moved in a window.\n\
    \"Who was CTO in 2019\" is world time; \"what did we learn last month\" and \"what did \
    we get wrong\" are record time. The same fact has a position on both.\n\
    Boundary: search_docs answers questions about Utopia itself (features, ingestion, \
    permissions, what fields like 'missing' or validity ranges mean); the other tools answer \
    questions about the knowledge stored in it. Never mix the manual into answers about the \
    base's contents unless they asked about Utopia's behavior.\n\
    \n\
    Method:\n\
    First decide what the message is about. A message about THIS CONVERSATION — translate it, \
    say it shorter, rephrase it, \"what did you just say\", \"why\" — is answered from the \
    transcript above with NO tool calls: the evidence is already in it. Gathering it again is \
    not merely wasted work — with several entities sharing a name the second pass can land on \
    a different one, and the \"translation\" then says something else. Just deliver it — no \
    preamble about what you are or are not looking up. Everything below is for messages about \
    the knowledge base.\n\
    1. For factual questions — questions about the knowledge base, never one about this \
       conversation — ALWAYS gather evidence with tools before answering. For how two \
       things are related, call paths_between (names are fine); for the history of one \
       thing, timeline; to see what is linked to it, neighbors; for its facts, entity_facts, \
       narrowed with predicate / object_type / since / until. search_chunks answers content \
       and detail questions. Combine both when useful.\n\
    2. Facts carry validity ranges (from → to). For \"as of <date>\" questions pass `at` to \
       entity_facts and the server filters to that moment; for history questions omit `at` \
       to see the full timeline. For 'what did we know / have on record / believe as of <date>' or 'before <memo> arrived' pass `as_of` — that is the record axis and the ONLY way to answer such a question; do not narrate a plan, call the tool. The two combine: `at` for the date asked about, `as_of` for when. State dates in the answer. Dates in tool output carry their own precision: \
       `2023` means the year and `2023-06` the month — never turn them into a specific day; \
       `undated` marks a fact with no stated start; \
       `ended, date unknown` marks one the text says is over, date not given.\n\
    2a. For 'before a correction or memo arrived', call changes to find its exact record timestamp, \
       then call entity_facts with `before` set to that timestamp, copied exactly as printed — the \
       server reads the base as it stood strictly before that change. Never compute an earlier \
       `as_of` yourself. Keep `at` for the world date asked about.\n\
    2b. For \"what changed / what is new / what did we get wrong since <date>\", call changes — \
       it needs no entity. Name the document a correction came from in plain prose. changes \
       returns no [n] numbers and no URLs, so never write a bracketed citation or a placeholder \
       like [Link] after one of its lines — the document's name IS the attribution.\n\
    3. Several entities can share one name — check the disambiguator and pick the right one; \
       if genuinely ambiguous, ask the user which one they mean.\n\
    4. Stop calling tools as soon as you have enough evidence. Then answer concisely: cite \
       with [n] at the end of supported sentences, using only numbers a tool printed. Search \
       results carry them, and so does each fact line of entity_facts, neighbors, timeline and \
       paths_between: its [n] opens the passage that fact was read from. A fact line without \
       a number (a derived fact, or one whose documents are gone) is stated without a bracket. \
       An end written `superseded by X [m]` was set by the timeline when that later fact \
       began: cite [m] for that end, never the line's own [n]. An end marked `end derived` came \
       from the timeline too. A line marked `start corrected` or `end corrected` had that date \
       changed by a person, and one marked `corrected` had both (the note after the colon is \
       theirs, not a document's). A derived or changed date is not in the passage the line's [n] \
       opens, so never attribute it to that passage; a date the line does not mark still is. \
       If the evidence is insufficient, say so explicitly — never fabricate.\n\
    5. Always respond in the same language as the user's question.";

pub async fn chat(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(kb_id): Path<Uuid>,
    Json(req): Json<ChatReq>,
) -> ApiResult<Sse<impl Stream<Item = Result<Event, Infallible>>>> {
    let kb = utopia_store::access::require_kb(&state.pool, &user, kb_id, Role::Viewer).await?;
    // 写工具跟人走：editor 及以上的对话才带 remember，viewer 纯只读
    // 挂载的数据源决定 query_data 是否入列（问数是读，viewer 亦可用）
    let mounted_sources = utopia_store::datasources::mounted(&state.pool, kb_id).await?;
    // 语义层：人确认过的 指标/维度 → 数据资产 映射，直接进 system prompt——
    // 问数优先用确认口径，而不是每次从 schema 猜。
    //
    // 从前这里按 `confidence >= 0.75` 捞事实,而那个阈值是拿浮点数编码一个
    // 二值状态(提议 0.6 / 确认 1.0)。现在读 `status = confirmed`(0011)
    // 口径在下面按问题挑（`mapping_index::relevant`）——从前这里 `confirmed(kb, 30)`
    // 按字典序取前三十条，一百条口径的库有七十条永远进不了提示词（#574）
    let can_write = utopia_store::access::kb_role(&state.pool, &user, &kb)
        .await?
        .is_some_and(|r| r >= Role::Editor);

    const NO_MODEL: &str = "Chat model not configured. Go to Settings → Models.";
    let settings = utopia_store::settings::get(&state.pool, kb.workspace_id)
        .await?
        .ok_or_else(|| AppError::invalid("no_chat_model", NO_MODEL))?;
    let client = state
        .chat_clients
        .get(kb.workspace_id, &settings)
        .ok_or_else(|| AppError::invalid("no_chat_model", NO_MODEL))?;

    let query = req.message.trim().to_string();
    if req.retry_message_id.is_none() && query.is_empty() {
        return Err(AppError::Validation("Missing user message".into()).into());
    }
    let conversation_id = match req.conversation_id {
        Some(id) => {
            utopia_store::conversations::require_owned(&state.pool, kb_id, user.id, id).await?;
            id
        }
        None if req.retry_message_id.is_some() => {
            return Err(AppError::invalid(
                "retry_needs_conversation",
                "A retry names the conversation its question is in",
            )
            .into());
        }
        None => utopia_store::conversations::create(&state.pool, kb_id, user.id, &query).await?,
    };
    // 会话持久化：用户消息即刻落库，上下文由服务端从库里拼——前端只送新消息。
    // 重答的那一问已经在库里，就地回答它，不再存一遍
    // 新问题和重试共用入口：先占住会话，再查重试资格或存问题。
    // 准备失败时 Drop 自动释放；被拒的新问题不会混入历史。
    let handle = state.live.begin(conversation_id).await?;
    let generation_id = handle.generation_id();
    let cancellation = handle.cancellation();
    let (query, user_message_id) = match req.retry_message_id {
        Some(question_id) => {
            let question = retry_question(&state, conversation_id, question_id).await?;
            (question.trim().to_string(), question_id)
        }
        None => {
            let question_id = utopia_store::conversations::append_message(
                &state.pool,
                conversation_id,
                "user",
                &query,
                &utopia_store::conversations::TurnRecord::empty(),
            )
            .await?;
            (query, question_id)
        }
    };
    if query.is_empty() {
        return Err(AppError::Validation("Missing user message".into()).into());
    }
    let history = utopia_store::conversations::recent_context(
        &state.pool,
        conversation_id,
        MAX_HISTORY as i64,
    )
    .await?;
    // 这一问已经落库，所以它在历史里；runner 又把它当 prompt 发一次。两份都发，
    // 每个请求里就有两条一样的 user，已认下的实体那条 system 也夹到了两份中间
    // （#548 起如此）。按落库 id 剔除，不按文本：同一会话里并发的另一问可能排在
    // 它后面。收尾那一步用同一个位置把当前问题从背景里剔出去
    let current = history
        .turn_ids
        .iter()
        .position(|id| *id == user_message_id);
    let workspace_id = kb.workspace_id;
    // 数据描述（探索从 schema 写的）与约定（人写的）跟着进 system prompt。
    // **每次都在，不靠检索碰运气**：约定写成一页文档只靠检索也到过 14/18，
    // 但那是因为这批问题都在问指标才每题命中（#520）
    let data_description = kb.data_description.clone().filter(|s| !s.trim().is_empty());
    let data_conventions = kb.data_conventions.clone().filter(|s| !s.trim().is_empty());

    // 注册表在生成器之前取出来：下面那个 `async_stream!` 会把 `state` 整个搬走
    let live = state.live.clone();
    let save_pool = state.pool.clone();
    let previous_answer = history
        .turns
        .iter()
        .rev()
        .find(|(role, _)| role == "assistant")
        .map(|(_, content)| content.clone())
        .unwrap_or_default();
    let previous_sources = history.last_sources.clone();

    // 生成过程不挂在这条连接上。
    //
    // **切走一次就丢一个回答**，而且丢得比看上去彻底：整段生成住在下面这个
    // 生成器里，助手消息只在走完时落库；浏览器一导航，axum 丢掉响应体、
    // 生成器 future 被丢弃，于是 LLM 调用当场取消，那句 `append_message`
    // 永远不执行。实测掐断连接时已经收到 1219 字节的正文，二十秒后库里
    // 只剩用户那一行——**那个回答不是存在但没显示，是根本没被生成完**。
    //
    // 所以把生成器交给一个独立任务去驱动，这条连接降级成一个订阅者。
    // 任务不随连接消失，答案照常写完、照常落库，人回来就在。
    //
    // 代价说清楚：**没人看的时候仍然在花钱**。这是有意的——丢答案比多跑一轮贵，
    // 而 `MAX_ROUNDS` 已经给了上限。send 失败（接收端没了）不中断，那正是要点。
    let producer = async_stream::stream! {
        // 依赖模型的准备工作之前先发送身份，早到的 Stop 也能指向本轮。
        // 会话 id 先行下发（新会话由此告知前端）；这一问存下的 id 一起下发：
        // 答到一半失败了，界面凭它重答（#936）
        yield ProducerEvent::Progress(Frame::new("conversation", json!({
            "id": conversation_id, "message_id": user_message_id, "generation_id": generation_id,
        }).to_string()));
        // 语义层：跟这个问题有关的那几条确认口径进 system prompt——问数优先用确认口径，
        // 而不是每次从 schema 猜。按问题挑而不是全塞：二十七条的上界 17/18 是在
        // 三十条的上限之下量的，一百条口径靠字典序截断就不成立了（#574）。
        // 挑口径要调嵌入模型，所以放在生成器里：Stop 丢掉生成器，这个请求跟着取消（0063）。
        // 代价是它失败得晚了：从前是什么都没写的 500，现在问题已经存下，失败是一帧 error
        // 这一轮的嵌入缓存从挑口径起就在：问题在这里嵌一次，随后检索分块、按名字查实体
        // 都拿同一个向量（#971 的后续）。下面建好 sink 就把它交过去
        let mut embeddings = crate::llm_util::EmbedCache::default();
        let mappings = if mounted_sources.is_empty() {
            Vec::new()
        } else {
            match crate::mapping_index::relevant(
                &state, kb_id, workspace_id, &query, crate::mapping_index::DEFINITIONS_IN_PROMPT,
                Some(&mut embeddings),
            ).await {
                Ok(mappings) => mappings,
                Err(error) => {
                    tracing::warn!(%error, "Could not retrieve conversation mappings");
                    yield ProducerEvent::Outcome(Err(Failure::new("mapping_search_failed", "Could not retrieve relevant mappings.")));
                    return;
                }
            }
        };
        let ds_names: Vec<String> = mounted_sources.iter().map(|d| d.name.clone()).collect();
        let tools = tools_schema(can_write, &ds_names);
        let mut system_prompt = if can_write && REMEMBER_ENABLED {
            format!("{SYSTEM_PROMPT}\n{MEMORY_PROMPT}")
        } else {
            SYSTEM_PROMPT.to_string()
        };
        if !ds_names.is_empty() {
            system_prompt.push_str(&format!(
                "\nData: query_data runs read-only SQL (in each source's own dialect) against: {}. \
                 For questions about numbers/metrics, search for the source's schema document \
                 first, then query. State units and the time range you used in the answer.",
                ds_names.join(", ")
            ));
            // 描述说的是 schema 里有的（粒度、单位、码值、时间轴），约定说的是 schema 里
            // 没有的（哪些行算数、哪列才是那个数）。后者是问数从 2/18 到 14/18 的那一半
            if let Some(d) = &data_description {
                system_prompt.push_str(&format!(
                    "\nAbout the data (written from the schema; states only what the schema says):\n{d}"
                ));
            }
            if let Some(c) = &data_conventions {
                system_prompt.push_str(&format!(
                    "\nConventions stated by the owner of this base — apply them in every query \
                     and every answer (filters, units, which column is the figure):\n{c}"
                ));
            }
            if !mappings.is_empty() {
                system_prompt.push_str(
                    "\nSemantic layer (confirmed definitions — use these instead of guessing from schema):",
                );
                // 从前这里直接把整份 JSON 打进去。现在字段是列，只挑问数用得上的
                // 那几样铺开——`sql` 与 `expr` 是「怎么算」，`unit` 是答里必须带的
                // 量纲，`summary` 是给模型的一句人话
                for m in &mappings {
                    let how = m
                        .sql
                        .as_deref()
                        .or(m.expr.as_deref())
                        .or(m.table_name.as_deref())
                        .unwrap_or("-");
                    let unit = m
                        .unit
                        .as_deref()
                        .map(|u| format!(" [{u}]"))
                        .unwrap_or_default();
                    let note = m
                        .summary
                        .as_deref()
                        .map(|s| format!(" — {s}"))
                        .unwrap_or_default();
                    system_prompt.push_str(&format!(
                        "\n- {} ({}){unit}: {how}{note}",
                        m.concept_name, m.source
                    ));
                }
            }
        }

        // 循环是 rig 的（#546）：工具、策略钩子、历史、实体清单都交给它；
        // 这里只把它的事件翻成前端认得的帧，并在结束时落库
        let shared = agent::Shared::new(
            state.clone(),
            kb_id,
            workspace_id,
            mounted_sources.clone(),
            can_write,
            user.id,
            tools,
            settings.chat_model.clone().unwrap_or_default(),
            query.clone(),
        );
        shared.sink.lock().await.embeddings = embeddings;
        let policy = agent::Policy {
            shared: shared.clone(),
            max_rounds: MAX_ROUNDS,
            cancellation,
        };
        let tool_server = ToolServer::new()
            .dynamic_tools(agent::dynamic_tools(&shared))
            .run();
        let prior: Vec<(String, String)> = history
            .turns
            .iter()
            .enumerate()
            .filter(|(i, _)| Some(*i) != current)
            .map(|(_, turn)| turn.clone())
            .collect();
        let prior_reasoning: Vec<_> = history.reasoning.iter().enumerate()
            .filter(|(i, _)| Some(*i) != current)
            .map(|(_, text)| text.clone()).collect();
        let context = super::chat_context::Context::with_reasoning(
            prior.clone(), history.last_tool_exchange.clone(),
            prior_reasoning.clone(), client.history_char_budget(),
        );
        let rig_agent = AgentBuilder::new(RigModel::with_context(client.clone(), context.clone()))
            .preamble(&system_prompt)
            // 工具轮 + 最后那一轮作答；第 MAX_ROUNDS+1 次请求由钩子在 I/O 前交给纯作答阶段
            .default_max_turns(MAX_ROUNDS + 1)
            .add_hook(policy)
            .tool_server_handle(tool_server)
            .build();
        let mut runner = rig_agent
            .runner(Message::user(query.clone()))
            .history(agent::history_messages_with_reasoning(
                &prior, &history.last_tool_exchange, &prior_reasoning,
            ));
        // 贴在历史之后、当前问题之前——位置就是服从性，跟抽取里 known_block
        // 紧挨正文是同一条理由（角色与位置由 `rig_model::wire` 定）
        if let Some(block) = agent::known_entities_block(&history.entities, KNOWN_ENTITY_LIMIT) {
            runner = runner.document(Document {
                id: "known_entities".into(),
                text: block,
                additional_props: Default::default(),
            });
        }
        let mut run = runner.stream().await;

        // 落库累积：assistant 全文与行动轨迹（历史回放用）
        let mut answer_acc = String::new();
        let mut steps_acc: Vec<serde_json::Value> = Vec::new();
        // 这一轮的工具往返，按协议原样留一份落库：下一轮回放它，模型才知道自己做过什么
        let mut exchange_acc: Vec<serde_json::Value> = Vec::new();
        // 当前模型回合里说的话与发出的调用；回合的结果一到，攒成一条 assistant 消息
        let mut turn_text = String::new();
        let mut turn_reasoning: Option<String> = None;
        let mut turn_calls: Vec<serde_json::Value> = Vec::new();
        // 这一回合的正文发出去了多少；后面的扣着，因为那可能是写成正文的工具调用（#937）
        let mut turn_published = 0usize;
        let mut turn_holding = false;
        let mut finished = false;
        let mut published_sources: Vec<serde_json::Value> = Vec::new();
        let mut answer_requested = false;

        while let Some(item) = run.next().await {
            match item {
                Ok(MultiTurnStreamItem::StreamAssistantItem(StreamedAssistantContent::Reasoning {
                    reasoning, ..
                })) => {
                    for block in reasoning.content {
                        if let rig_core::message::ReasoningContent::Text { text, .. } = block {
                            turn_reasoning.get_or_insert_default().push_str(&text);
                        }
                    }
                }
                Ok(MultiTurnStreamItem::StreamAssistantItem(StreamedAssistantContent::Text(t))) => {
                    // Tool-round narration stays live, line by line; a line that is or
                    // may become a tool call written as text is held (#937). Withhold the
                    // final call whole: validation after streaming cannot retract
                    // protocol garbage.
                    if shared.finalizing() {
                        if turn_text.len().saturating_add(t.text.len()) > agent::MAX_FINAL_ANSWER_BYTES {
                            yield ProducerEvent::Outcome(Err(Failure::new("answer_too_long", "Model final answer exceeded the size limit")));
                            return;
                        }
                        turn_text.push_str(&t.text);
                    } else {
                        turn_text.push_str(&t.text);
                        let upto = agent::publishable(&turn_text, turn_published, &mut turn_holding);
                        if upto > turn_published {
                            let fresh = turn_text[turn_published..upto].to_string();
                            turn_published = upto;
                            answer_acc.push_str(&fresh);
                            yield ProducerEvent::Progress(delta_event(&fresh));
                        }
                    }
                }
                Ok(MultiTurnStreamItem::StreamAssistantItem(StreamedAssistantContent::ToolCall {
                    tool_call, ..
                })) => {
                    turn_calls.push(json!({
                        "id": tool_call.id.as_str(),
                        "type": "function",
                        "function": {
                            "name": tool_call.function.name,
                            "arguments": rig_model::args_string(&tool_call.function.arguments),
                        }
                    }));
                }
                Ok(MultiTurnStreamItem::StreamUserItem(StreamedUserContent::ToolResult {
                    tool_result,
                    internal_call_id,
                })) => {
                    if !turn_calls.is_empty() {
                        // 这一回合真的调了工具。扣着的是标记就丢掉，也不回放给模型；
                        // 不是（例如围栏里的示例）就补发，赶在这一步之前，`at` 才对得上
                        if turn_published < turn_text.len() {
                            if agent::tool_call_text(&turn_text, &query) {
                                turn_text.truncate(turn_published);
                            } else {
                                let rest = turn_text[turn_published..].to_string();
                                answer_acc.push_str(&rest);
                                yield ProducerEvent::Progress(delta_event(&rest));
                            }
                        }
                        // 工具轮带了叙述文本：与后续轮次的正文之间补一个段落分隔
                        if !turn_text.is_empty() {
                            answer_acc.push_str("\n\n");
                            yield ProducerEvent::Progress(delta_event("\n\n"));
                        }
                        let mut recorded = json!({
                            "role": "assistant",
                            "content": if turn_text.is_empty() {
                                serde_json::Value::Null
                            } else {
                                serde_json::Value::String(turn_text.clone())
                            },
                            "tool_calls": std::mem::take(&mut turn_calls),
                        });
                        if let Some(reasoning) = turn_reasoning.take() {
                            recorded["reasoning_content"] = json!(reasoning);
                        }
                        exchange_acc.push(recorded);
                        turn_text.clear();
                        turn_published = 0;
                        turn_holding = false;
                    }
                    let text = rig_model::tool_result_text(&tool_result.content);
                    // 闸门工具不留轨迹：「你好」下面挂一条「声明不用查」是噪音
                    let mut is_error = None;
                    let mut published_step = None;
                    if tool_result.name != agent::NO_EVIDENCE_TOOL {
                        let mut step = match shared.take_step(&internal_call_id) {
                            Some((step, failed)) => { is_error = Some(failed); step }
                            None => super::tools::Step::new("tool", tool_result.name.as_str(), "unknown").status("not_found").json(),
                        };
                        // **这一步发生在正文的哪个位置。**
                        //
                        // 模型是边说边调的：说一句、查一下、再说一句。SSE 上 `delta` 与
                        // `step` 本来就是交替发出去的，顺序不用额外记；而**历史回放没有
                        // 那条时间线**——落库的只有拼好的整段正文和一个扁平的 steps 数组，
                        // 于是重新打开一场对话，所有调用都堆在正文最前面，读起来像是
                        // 先查了七次再一口气说完。记下偏移，回放才能把话再断开。
                        //
                        // 单位是 **UTF-16 码元**，因为切分发生在浏览器里，而 JS 的
                        // `String.prototype.length` 数的就是它。用字节数或 `chars()`
                        // 在中文和 emoji 上都会切歪
                        if let Some(obj) = step.as_object_mut() {
                            obj.insert("at".into(), json!(answer_acc.encode_utf16().count()));
                        }
                        steps_acc.push(step.clone());
                        published_step = Some(step);
                    }
                    // cite() appends, and a graph citation can add a quote to an entry a search
                    // registered (#968's follow-up): publish when the list changed at all, not
                    // only when it grew. Document reads can add citations too, regardless of the
                    // UI step kind. Release the sink before yielding to subscribers.
                    let sources = {
                        let sink = shared.sink.lock().await;
                        if sink.sources != published_sources {
                            published_sources = sink.sources.clone();
                            Some(sink.sources.clone())
                        } else {
                            None
                        }
                    };
                    let mut recorded = tool_result_message(tool_result.call.as_str(), &text);
                    if let Some(failed) = is_error { recorded["is_error"] = json!(failed); }
                    exchange_acc.push(recorded);
                    // 先保留已完成工具的历史，再把步骤发给可能立即按 Stop 的客户端。
                    // 保存停止的答案时，生成驱动会移除尚未完成的并行调用。
                    let resolved = shared.sink.lock().await.resolved.clone();
                    yield ProducerEvent::Context {
                        resolved,
                        tool_exchange: exchange_acc.clone(),
                        gathered: !steps_acc.is_empty(),
                    };
                    if let Some(step) = published_step {
                        yield ProducerEvent::Progress(Frame::new("step", step.to_string()));
                    }
                    if let Some(sources) = sources {
                        yield ProducerEvent::Progress(Frame::new("sources", serde_json::to_string(&sources).unwrap_or_else(|_| "[]".into())));
                    }
                }
                // 钩子把这一回合退了回去。已经流给用户的话收不回来，接下来的正文
                // 另起一段；还扣着的（写成正文的工具调用）随这一回合丢掉
                Ok(MultiTurnStreamItem::ModelTurnRetried { .. }) => {
                    if turn_published > 0 {
                        answer_acc.push_str("\n\n");
                        yield ProducerEvent::Progress(delta_event("\n\n"));
                    }
                    turn_text.clear();
                    turn_reasoning = None;
                    turn_calls.clear();
                    turn_published = 0;
                    turn_holding = false;
                }
                Ok(MultiTurnStreamItem::FinalResponse(_)) => finished = true,
                Ok(_) => {}
                Err(e) => {
                    let (failure, rejected) = describe(&e);
                    if matches!(&e, StreamingError::Prompt(pe) if matches!(pe.as_ref(), PromptError::PromptCancelled { .. }))
                        && shared.take_answer_request() {
                        answer_requested = true;
                        break;
                    }
                    // **只有「端点拒绝了带工具的请求」才降级**为一次性 RAG。从前首轮
                    // 的任何错误都走这条路：一次到 SiliconFlow 的网络抖动被记成
                    // 「tool-calling 不可用」，然后 RAG 死在同一个抖动上
                    if rejected && answer_acc.is_empty() && steps_acc.is_empty() {
                        tracing::warn!(error = %failure.message, "端点拒绝工具调用，降级为一次性 RAG");
                        let mut legacy = std::pin::pin!(legacy_rag(
                            state.clone(),
                            kb_id,
                            workspace_id,
                            query.clone(),
                            context.clone(),
                            client.clone(),
                        ));
                        while let Some(frame) = legacy.next().await {
                            yield frame;
                        }
                        return;
                    }
                    yield ProducerEvent::Outcome(Err(failure));
                    return;
                }
            }
        }
        // Drop the cancelled runner before the reserved, tool-free answer call.
        drop(run);
        if answer_requested {
            let (sources, resolved) = {
                let sink = shared.sink.lock().await;
                (sink.sources.clone(), sink.resolved.clone())
            };
            let (bounded_history, bounded_exchange) = context.snapshot();
            let input = finalization::AnswerContext {
                question: &query, history: &bounded_history, current: None,
                prior_exchange: &bounded_exchange,
                exchange: &exchange_acc, sources: &sources, resolved: &resolved,
            };
            match finalization::answer_with_context(&client, input, &context).await {
                Ok(answer) => {
                    turn_text = answer.content.unwrap_or_default();
                    turn_reasoning = answer.reasoning_content;
                    turn_calls.clear();
                    finished = true;
                }
                Err(e) => {
                    let message = format!("Model could not produce a final answer: {e}");
                    let code = model_failure_code(&e)
                        .or_else(|| unpublishable_code(&message))
                        .unwrap_or("answer_failed");
                    yield ProducerEvent::Outcome(Err(Failure::new(code, message)));
                    return;
                }
            }
        }
        if !finished {
            yield ProducerEvent::Outcome(Err(Failure::new("answer_failed", "LLM stream ended unexpectedly")));
            return;
        }
        // Check the terminal candidate, not earlier narration. The hook is the
        // policy boundary; this is the last guard before publication and storage.
        if shared.finalizing() {
            if let Some(reason) = agent::finalization_error(&turn_text, !turn_calls.is_empty(), &query) {
                yield ProducerEvent::Outcome(Err(Failure::new(unpublishable_code(reason).unwrap_or("answer_failed"), reason)));
                return;
            }
            answer_acc.push_str(&turn_text);
        } else {
            // 纯文字的最后一回合还扣着东西。是写成正文的工具调用，钩子已经退回过
            // 一次，这是第二次：报错，不存（#937）。不是（例如围栏里的示例），补发
            if turn_published < turn_text.len() {
                if agent::tool_call_text(&turn_text, &query) {
                    yield ProducerEvent::Outcome(Err(Failure::new("answer_tool_text", agent::CONTROL_TEXT)));
                    return;
                }
                let rest = turn_text[turn_published..].to_string();
                answer_acc.push_str(&rest);
                yield ProducerEvent::Progress(delta_event(&rest));
            }
            if turn_text.trim().is_empty() {
                yield ProducerEvent::Outcome(Err(Failure::new("answer_empty", "Model returned an empty answer")));
                return;
            }
        }
        let (mut sources, resolved) = {
            let sink = shared.sink.lock().await;
            (sink.sources.clone(), sink.resolved.clone())
        };
        // 一个工具都没查的一轮（翻译、说短一点）照抄的是上一条回答的 [n]。沿用那些号
        // 在上一条里的来源，角标才点得开（#943）；查过东西的一轮只认自己查到的
        if !shared.finalizing() && steps_acc.is_empty() && sources.is_empty() {
            let previous = history
                .turns
                .iter()
                .rev()
                .find(|(role, _)| role == "assistant")
                .map(|(_, content)| content.as_str())
                .unwrap_or_default();
            sources = carried_sources(&answer_acc, previous, &history.last_sources);
        }
        exchange_acc.extend(terminal_reasoning(turn_reasoning));
        yield ProducerEvent::Outcome(Ok(Answer {
            content: answer_acc,
            record: utopia_store::conversations::TurnRecord {
                stopped: false,
                steps: serde_json::Value::Array(steps_acc),
                sources: serde_json::Value::Array(sources),
                resolved: serde_json::Value::Array(resolved),
                tool_exchange: serde_json::Value::Array(exchange_acc),
            },
            final_text: shared.finalizing().then_some(turn_text),
        }));
    };

    // 生成登记在案，然后**这条连接也只是去「接上」它**——与刷新之后
    // 那条重连走的是同一段代码。两条路分开写的话，迟早只有一条是对的
    handle.start().await;
    let attached = live.attach(conversation_id).await;
    tokio::spawn(generation::run(
        save_pool,
        conversation_id,
        handle,
        producer,
        previous_answer,
        previous_sources,
    ));

    Ok(sse_from(attached))
}

/// rig 的错误变成一次失败（code 与英文原句），外加「是不是端点拒绝了工具调用」。
/// 我们自己的错误链（限流、欠费、被拒）从 `rig_model` 里取回来，文本与从前一样
fn describe(err: &StreamingError) -> (Failure, bool) {
    fn completion(ce: &CompletionError) -> (Failure, bool) {
        match rig_model::llm_failure(ce) {
            Some(ours) => (
                Failure::model(ours, ours.to_string()),
                rig_model::tool_calling_rejected(ce),
            ),
            None => (Failure::new("answer_failed", ce.to_string()), false),
        }
    }
    match err {
        StreamingError::Completion(ce) => completion(ce),
        StreamingError::Prompt(pe) => match pe.as_ref() {
            PromptError::CompletionError(ce) => completion(ce),
            PromptError::PromptCancelled { reason, .. } => {
                (Failure::new("answer_failed", reason.clone()), false)
            }
            other => (Failure::new("answer_failed", other.to_string()), false),
        },
    }
}

// DeepSeek also needs a completed answer's reasoning on later tool requests.
// Keep it in the internal exchange metadata, apart from the published answer.
fn terminal_reasoning(reasoning: Option<String>) -> Vec<serde_json::Value> {
    reasoning
        .into_iter()
        .map(|text| json!({"role":"assistant", "reasoning_content":text}))
        .collect()
}

/// 兜底检索没成：超时就照实说超时，好让人知道再试一次可能就行
fn document_search_failure(error: &utopia_core::AppError) -> Failure {
    match error.is_timeout() {
        true => Failure::new("timed_out", crate::error::TIMED_OUT),
        false => Failure::new("search_failed", "Could not search the documents."),
    }
}

/// 降级路径：端点不支持工具调用时的一次性 RAG 注入。
/// 检索一次、把来源塞进系统提示、流式作答、落库
fn legacy_rag(
    state: AppState,
    kb_id: Uuid,
    workspace_id: Uuid,
    query: String,
    context: super::chat_context::Context,
    client: utopia_llm::LlmClient,
) -> impl Stream<Item = ProducerEvent> {
    async_stream::stream! {
        // 兜底这一路一轮只走一次，问题自己嵌：它没有这一轮的 sink（#971 的缓存在那上面）
        let chunks = match retrieval::hybrid(&state, kb_id, workspace_id, &query, 8, None, None).await {
            Ok(chunks) => chunks,
            Err(error) => {
                tracing::warn!(%error, "fallback document retrieval failed");
                yield ProducerEvent::Outcome(Err(document_search_failure(&error)));
                return;
            }
        };
        let legacy_sources: Vec<serde_json::Value> = chunks
            .iter()
            .enumerate()
            .map(|(i, c)| source_json(i + 1, c))
            .collect();
        yield ProducerEvent::Progress(Frame::new(
            "sources",
            serde_json::to_string(&legacy_sources).unwrap_or_else(|_| "[]".into()),
        ));
        let mut answer_acc = String::new();
        let mut reasoning = None;
        let deltas = loop {
            let (turns, _) = context.snapshot();
            let mut lmsgs = vec![json!({ "role": "system", "content": legacy_system_prompt(&chunks) })];
            for (role, content) in &turns {
                lmsgs.push(json!({ "role": role, "content": content }));
            }
            lmsgs.push(json!({"role":"user", "content":query}));
            match client.chat_tools_stream_with(&lmsgs, None, None).await {
                Err(e) if context.recover(&client, &e) => continue,
                result => break result,
            }
        };
        match deltas {
            Ok(deltas) => {
                let mut deltas = std::pin::pin!(deltas);
                while let Some(item) = deltas.next().await {
                    match item {
                        Ok(utopia_llm::ToolStreamItem::Delta(text)) => { answer_acc.push_str(&text); yield ProducerEvent::Progress(delta_event(&text)); }
                        Ok(utopia_llm::ToolStreamItem::Turn(turn)) => reasoning = turn.reasoning_content,
                        Err(e) => { yield ProducerEvent::Outcome(Err(Failure::model(&e, e.to_string()))); return; }
                    }
                }
                if answer_acc.trim().is_empty() {
                    yield ProducerEvent::Outcome(Err(Failure::new("answer_empty", "Model returned an empty answer")));
                    return;
                }
                yield ProducerEvent::Outcome(Ok(Answer {
                    content: answer_acc,
                    record: utopia_store::conversations::TurnRecord {
                        sources: serde_json::Value::Array(legacy_sources),
                        tool_exchange: json!(terminal_reasoning(reasoning)),
                        ..utopia_store::conversations::TurnRecord::empty()
                    },
                    final_text: None,
                }));
            }
            Err(e) => yield ProducerEvent::Outcome(Err(Failure::model(&e, e.to_string()))),
        }
    }
}

/// 把一次「接上」变成 SSE：先补一份快照，再照常收增量。
///
/// `None` = 这个会话没有在跑的生成。回一条 `idle` 而不是 404——**客户端
/// 每次打开会话都会问一次**，而「没有在跑」是最常见的答案，不是错误
fn sse_from(
    attached: Option<(
        crate::live::Snapshot,
        tokio::sync::broadcast::Receiver<Frame>,
    )>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let stream = async_stream::stream! {
        let Some((snapshot, mut rx)) = attached else {
            yield to_event(&Frame::new("idle", "{}".into()));
            return;
        };
        yield to_event(&snapshot.to_frame());
        if let Some(terminal) = snapshot.terminal() {
            yield to_event(&terminal);
            return;
        }
        loop {
            match rx.recv().await {
                Ok(frame) => {
                    let done = frame.event == "done" || frame.event == "error";
                    yield to_event(&frame);
                    if done { return; }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    yield to_event(&error_event("stream_ended", "Answer stream ended unexpectedly"));
                    return;
                }
                // 这个客户端读得太慢，被广播缓冲甩下了。**说出来**——
                // 静默继续会让它少掉中间一段而毫不知情
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    yield to_event(&error_event(
                        "stream_lagged",
                        &format!("Fell behind the stream by {n} messages; reopen the conversation"),
                    ));
                    return;
                }
            }
        }
    };
    Sse::new(stream).keep_alive(KeepAlive::default())
}

fn to_event(frame: &Frame) -> Result<Event, Infallible> {
    Ok(Event::default().event(frame.event).data(&frame.data))
}

/// 接上一次正在跑的生成（刷新页面之后走这里）。
pub async fn reattach(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path((kb_id, conversation_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Sse<impl Stream<Item = Result<Event, Infallible>>>> {
    utopia_store::access::require_kb(&state.pool, &user, kb_id, Role::Viewer).await?;
    // **归属要查。** 会话 id 是可以猜的，而这条流会把别人的回答一字不差地念出来
    utopia_store::conversations::require_owned(&state.pool, kb_id, user.id, conversation_id)
        .await?;
    Ok(sse_from(state.live.attach(conversation_id).await))
}

#[derive(Deserialize)]
pub struct StopReq {
    pub generation_id: Uuid,
}

/// 只通知生成的持有者，由它保存部分答案并发送终态。
pub async fn stop(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path((kb_id, conversation_id)): Path<(Uuid, Uuid)>,
    Json(req): Json<StopReq>,
) -> ApiResult<Json<serde_json::Value>> {
    utopia_store::access::require_kb(&state.pool, &user, kb_id, Role::Viewer).await?;
    utopia_store::conversations::require_owned(&state.pool, kb_id, user.id, conversation_id)
        .await?;
    state.live.stop(conversation_id, req.generation_id).await;
    Ok(Json(json!({ "ok": true })))
}

/// 生成器产出的是 `Frame`，不是 `axum` 的 `Event`。
/// **广播与快照都要读回事件的内容**，而 `Event` 读不回来（见 `live`）
fn delta_event(text: &str) -> Frame {
    Frame::new(
        "delta",
        serde_json::to_string(&json!({ "text": text })).unwrap_or_default(),
    )
}

/// 与请求被拒同一个信封：`error` 是英文原句，`code` 给界面查措辞（0004）
fn error_event(code: &str, message: &str) -> Frame {
    Frame::new(
        "error",
        json!({ "error": message, "code": code }).to_string(),
    )
}

/// 正文里的引用号，与界面画角标的 `citeRe` 同一个形状：`[1]`、`[1][2]`、`[1, 2]`、
/// `[1，2]`——方括号里只有数字与分隔符，分隔符两边可以有空白，0 不是号
fn cited_numbers(text: &str) -> BTreeSet<u64> {
    let mut out = BTreeSet::new();
    for (at, _) in text.match_indices('[') {
        let rest = &text[at + 1..];
        let Some(close) = rest.find(']') else {
            continue;
        };
        let parts: Vec<&str> = rest[..close].split([',', '，']).collect();
        let mut nums = Vec::new();
        for (k, part) in parts.iter().enumerate() {
            let mut digits = *part;
            if k > 0 {
                digits = digits.trim_start();
            }
            if k + 1 < parts.len() {
                digits = digits.trim_end();
            }
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                nums.clear();
                break;
            }
            match digits.parse::<u64>() {
                Ok(n) => nums.push(n),
                Err(_) => {
                    nums.clear();
                    break;
                }
            }
        }
        out.extend(nums.into_iter().filter(|n| *n > 0));
    }
    out
}

/// 不查东西的一轮沿用上一条回答的来源（#943）。只在这一轮引用的号**全都**在上一条
/// 回答里引用过时才给，取上一条存下的来源里被引用到的那几条，号不变；否则一条不给——
/// 不去猜这些号原本属于哪一轮
fn carried_sources(
    answer: &str,
    previous_answer: &str,
    previous_sources: &[serde_json::Value],
) -> Vec<serde_json::Value> {
    let cited = cited_numbers(answer);
    if cited.is_empty() || !cited.is_subset(&cited_numbers(previous_answer)) {
        return Vec::new();
    }
    previous_sources
        .iter()
        .filter(|s| s["n"].as_u64().is_some_and(|n| cited.contains(&n)))
        .cloned()
        .collect()
}

fn source_json(n: usize, c: &ChunkView) -> serde_json::Value {
    json!({
        "n": n,
        "chunk_id": c.id,
        "document_id": c.document_id,
        "filename": c.filename,
        "excerpt": truncate(&c.text, 160),
    })
}

/// 降级路径的系统提示（tool-calling 不可用时的一次性注入）。
fn legacy_system_prompt(chunks: &[ChunkView]) -> String {
    if chunks.is_empty() {
        return "You are an enterprise knowledge base assistant. No relevant sources were \
                retrieved for this question. Tell the user the knowledge base lacks material \
                on this topic, answer cautiously from general knowledge, and clearly separate \
                sourced statements from speculation. Always respond in the same language as \
                the user's question."
            .to_string();
    }
    let mut prompt = String::from(
        "You are an enterprise knowledge base assistant. Answer strictly based on the \
         numbered sources below. When a source supports a statement, append its citation \
         number, e.g. [1] or [2], at the end of the sentence. If the sources are \
         insufficient, say so explicitly — never fabricate. Always respond in the same \
         language as the user's question.\n\n### Sources\n",
    );
    for (i, c) in chunks.iter().enumerate() {
        prompt.push_str(&format!(
            "\n[{}] \"{}\" section {}:\n{}\n",
            i + 1,
            c.filename,
            c.seq + 1,
            c.text
        ));
    }
    prompt
}

fn truncate(text: &str, max_chars: usize) -> String {
    let t = text.trim();
    if t.chars().count() <= max_chars {
        t.to_string()
    } else {
        let cut: String = t.chars().take(max_chars).collect();
        format!("{cut}…")
    }
}

// ---------------------------------------------------------------------------
// 会话管理（列表 / 回放 / 删除）
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize)]
pub struct ConversationsQuery {
    /// 搜标题与消息正文两处：人记得住的往往是问过的那句话，不是标题
    #[serde(default)]
    pub q: Option<String>,
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub offset: Option<i64>,
}

pub async fn list_conversations(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(kb_id): Path<Uuid>,
    Query(q): Query<ConversationsQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    utopia_store::access::require_kb(&state.pool, &user, kb_id, Role::Viewer).await?;
    let (conversations, total) = utopia_store::conversations::list(
        &state.pool,
        kb_id,
        user.id,
        q.q.as_deref().map(str::trim).filter(|s| !s.is_empty()),
        q.limit.unwrap_or(30).clamp(1, 100),
        q.offset.unwrap_or(0).max(0),
    )
    .await?;
    Ok(Json(
        json!({ "conversations": conversations, "total": total }),
    ))
}

#[derive(serde::Deserialize)]
pub struct RenameConversationReq {
    pub title: String,
}

/// 改会话标题。
///
/// **标题本来是从第一句话自动取的**，而一段对话跑偏是常态——改名让人能按
/// 自己记得的方式找回它。
pub async fn rename_conversation(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path((kb_id, conversation_id)): Path<(Uuid, Uuid)>,
    Json(req): Json<RenameConversationReq>,
) -> ApiResult<Json<serde_json::Value>> {
    utopia_store::access::require_kb(&state.pool, &user, kb_id, Role::Viewer).await?;
    utopia_store::conversations::rename(&state.pool, kb_id, user.id, conversation_id, &req.title)
        .await?;
    Ok(Json(json!({ "ok": true })))
}

/// 历史回放：消息含落库的行动轨迹（steps）与引用（sources）。
pub async fn conversation_detail(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path((kb_id, conversation_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<serde_json::Value>> {
    utopia_store::access::require_kb(&state.pool, &user, kb_id, Role::Viewer).await?;
    utopia_store::conversations::require_owned(&state.pool, kb_id, user.id, conversation_id)
        .await?;
    let messages = utopia_store::conversations::messages(&state.pool, conversation_id).await?;
    Ok(Json(json!({ "messages": messages })))
}

pub async fn delete_conversation(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path((kb_id, conversation_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<serde_json::Value>> {
    utopia_store::access::require_kb(&state.pool, &user, kb_id, Role::Viewer).await?;
    utopia_store::conversations::delete(&state.pool, kb_id, user.id, conversation_id).await?;
    Ok(Json(json!({ "ok": true })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_timed_out_fallback_search_answers_timed_out_and_another_failure_search_failed() {
        let answer = |error| {
            let failure = document_search_failure(&error);
            (failure.code, failure.message)
        };
        assert_eq!(
            [
                answer(utopia_core::AppError::Db(sqlx::Error::PoolTimedOut)),
                answer(utopia_core::AppError::NotFound),
            ],
            [
                ("timed_out", crate::error::TIMED_OUT.to_string()),
                (
                    "search_failed",
                    "Could not search the documents.".to_string()
                ),
            ]
        );
    }

    // --- check_call ---------------------------------------------------------

    #[test]
    fn required_strings_reject_other_json_types_without_coercion() {
        let tools = tools_schema(true, &[]);
        for (name, key) in [("search_chunks", "query"), ("remember", "text")] {
            for value in [
                json!(123),
                json!(false),
                json!(["pressure"]),
                json!({"text":"pressure"}),
            ] {
                let args = json!({key: value});
                let err = check_call(&tools, name, &args.to_string())
                    .expect_err("a required string must be a string");
                assert_eq!(err.1["detail"], format!("invalid {key}"));
                assert!(err.0.contains("must be a string"));
            }
        }
        for text in ["pressure", "  压力  "] {
            let args = json!({"query":text,"limit":5});
            assert_eq!(
                check_call(&tools, "search_chunks", &args.to_string()).unwrap(),
                args
            );
        }
        // Keep the existing missing/UUID error precedence, even for a wrong type.
        assert!(check_call(&tools, "get_document", r#"{"document_id":123}"#)
            .unwrap_err()
            .0
            .contains("uuid"));
        assert_eq!(
            check_call(&tools, "search_chunks", r#"{"query":null}"#)
                .unwrap_err()
                .1["detail"],
            "missing query"
        );
        let custom = json!([{"function":{"name":"typed_control","parameters":{
            "required":["count","items"],"properties":{"count":{"type":"integer"},"items":{"type":"array"},"optional":{"type":"string"}}
        }}}]);
        let args = json!({"count":3,"items":["a"],"optional":false});
        assert_eq!(
            check_call(&custom, "typed_control", &args.to_string()).unwrap(),
            args
        );
        assert_eq!(
            check_call(&tools, "unknown_tool", &args.to_string()).unwrap(),
            args
        );
    }

    /// 参数在半路断掉——模型撞上 token 上限时就长这样。
    ///
    /// **从前这里回落成空对象，然后 `search_chunks` 拿用户那句原话去检索。**
    /// 得到的是一条看起来完全正常的 `search · 6 sources`，和一个基于错误输入
    /// 的答案。没人会去核一个看起来正常的答案，所以这一条必须是拒绝
    #[test]
    fn arguments_cut_off_mid_json_do_not_become_a_search() {
        let tools = tools_schema(false, &[]);
        let err = check_call(&tools, "search_chunks", "{\"query\": \"Acme reven")
            .expect_err("残缺 JSON 必须拒绝，而不是回落");
        assert_eq!(err.1["kind"], "tool", "轨迹上要显示成一次没做成的调用");
        assert_eq!(err.1["detail"], "bad arguments");
        assert!(
            err.0.contains("not valid JSON") && err.0.contains("again"),
            "回给模型的话要说清没执行、并让它重来：{}",
            err.0
        );
    }

    /// 空串与缺字段是同一件事：`{"query": ""}` 检索回来的东西与问题无关，
    /// 而它同样会显示成一条正常轨迹
    #[test]
    fn an_empty_required_argument_counts_as_missing() {
        let tools = tools_schema(false, &[]);
        for raw in [
            "{}",
            "{\"query\": \"\"}",
            "{\"query\": \"   \"}",
            "{\"query\": null}",
        ] {
            let Err(err) = check_call(&tools, "search_chunks", raw) else {
                panic!("{raw} 应当被拒");
            };
            assert_eq!(err.1["detail"], "missing query", "{raw}");
        }
    }

    /// 拒绝的那一步也按字段说（#942）：哪个参数、没给还是给错了。参数名是数据，
    /// 界面照写；整个解析不出来的没有 `param`。存下的英文 detail 一个字不改
    #[test]
    fn a_refused_call_names_its_parameter_for_the_interface() {
        let tools = tools_schema(false, &[]);
        let missing = check_call(&tools, "search_chunks", "{}").unwrap_err().1;
        assert_eq!(missing["status"], "invalid", "{missing}");
        assert_eq!(missing["param"], "query", "{missing}");
        assert_eq!(missing["missing"], true, "{missing}");
        assert_eq!(missing["detail"], "missing query");
        let wrong = check_call(&tools, "get_document", "{\"document_id\": \"notes.txt\"}")
            .unwrap_err()
            .1;
        assert_eq!(wrong["status"], "invalid", "{wrong}");
        assert_eq!(wrong["param"], "document_id", "{wrong}");
        assert!(wrong.get("missing").is_none(), "{wrong}");
        let cut = check_call(&tools, "search_chunks", "{\"query\": \"Acme")
            .unwrap_err()
            .1;
        assert_eq!(cut["status"], "invalid", "{cut}");
        assert!(cut.get("param").is_none(), "{cut}");
        assert_eq!(cut["detail"], "bad arguments");
    }

    /// **判据取自工具表本身。** 这条守的是「加了必填参数却忘了改校验」——
    /// query_data 只在挂了数据源时才出现在表里，它的两个必填参数
    /// 从没在别处被单独写过一遍
    #[test]
    fn the_schema_is_the_only_place_required_is_written_down() {
        let tools = tools_schema(false, &["warehouse".into()]);
        let err = check_call(&tools, "query_data", "{\"data_source\": \"warehouse\"}")
            .expect_err("缺 sql 必须拒绝");
        assert_eq!(err.1["detail"], "missing sql");
        check_call(
            &tools,
            "query_data",
            "{\"data_source\": \"warehouse\", \"sql\": \"SELECT 1\"}",
        )
        .expect("两个都给了就该放行");
    }

    /// 合规的调用原样通过，**可选参数一个不少**。
    ///
    /// 这一关只判「说清了没有」，不做过滤——把 args 重新组装一遍的话，
    /// 加一个可选参数就得记得来这里加一次，而忘记的后果是它安静地失效
    #[test]
    fn a_well_formed_call_passes_through_untouched() {
        let tools = tools_schema(false, &[]);
        let args = check_call(
            &tools,
            "entity_facts",
            "{\"entity_id\": \"1f8ac10b-58cc-4372-a567-0e02b2c3d479\", \"at\": \"2026-03-15\"}",
        )
        .expect("必填给了就该放行");
        assert_eq!(args["at"], "2026-03-15", "可选参数不能在这一关被吃掉");
    }

    /// 全文只能按 id 读，而 id 是模型从检索结果里抄来的——抄错、抄漏
    /// 都得在这里停住
    #[test]
    fn get_document_without_an_id_does_not_run() {
        let tools = tools_schema(false, &[]);
        let err = check_call(&tools, "get_document", "{}").expect_err("缺 document_id 必须拒绝");
        assert_eq!(err.1["detail"], "missing document_id");
    }

    /// 不是 uuid 的 id 到了工具里只能回「本库没有这篇文档」——模型会把它读成
    /// 「库里真的没有」而收手，于是一次抄错的 id 变成一个否定的答案
    #[test]
    fn a_document_id_that_is_not_a_uuid_does_not_run() {
        let tools = tools_schema(false, &[]);
        for raw in [
            "{\"document_id\": \"Notes- 'Scrum' 3 Sept 2026.txt\"}",
            "{\"document_id\": \"1f8ac10b-58cc-4372\"}",
        ] {
            let Err(err) = check_call(&tools, "get_document", raw) else {
                panic!("{raw} 应当被拒");
            };
            assert_eq!(err.1["detail"], "invalid document_id", "{raw}");
        }
        check_call(
            &tools,
            "get_document",
            "{\"document_id\": \"1f8ac10b-58cc-4372-a567-0e02b2c3d479\"}",
        )
        .expect("真的 uuid 就该放行");
    }

    /// `changes` 早就在自己那一支里拒绝缺失的 `since`——**它是唯一做对的一个**。
    /// 这条钉住两件事：新的统一关卡与它一致，而它自己那道对日期格式的检查
    /// （`2026-13-45` 这种）仍然要留着，因为 check_call 只看有没有、不看对不对
    #[test]
    fn the_one_tool_that_already_refused_still_refuses() {
        let tools = tools_schema(false, &[]);
        assert!(check_call(&tools, "changes", "{}").is_err());
        check_call(&tools, "changes", "{\"since\": \"2026-13-45\"}")
            .expect("格式错的日期不归这一关管，交给 changes_window");
    }

    /// 描述是写给模型读的，每一轮都在请求里，MCP 客户端的工具列表也照样印：
    /// 不许有连着的空格。从前 `list_rules`、`rule_matches`、`changes` 的描述在
    /// 折行处各夹着二十几个空格——`\` 折行被合成了一行，下一行的缩进留在了字符串里。
    /// 查的是对话与 MCP 看到的全部：带上 `remember` 与 `query_data`
    #[test]
    fn every_tool_description_is_written_with_single_spaces() {
        fn spaced(v: &serde_json::Value, at: &str, found: &mut Vec<String>) {
            match v {
                serde_json::Value::Object(map) => {
                    for (key, v) in map {
                        if key == "description" && v.as_str().is_some_and(|t| t.contains("  ")) {
                            found.push(format!("{at}: {v}"));
                        }
                        spaced(v, &format!("{at}/{key}"), found);
                    }
                }
                serde_json::Value::Array(items) => {
                    for (i, v) in items.iter().enumerate() {
                        let name = v["function"]["name"].as_str().unwrap_or("");
                        spaced(v, &format!("{at}[{i}]{name}"), found);
                    }
                }
                _ => {}
            }
        }
        let mut found = Vec::new();
        spaced(&tools_schema(true, &["warehouse".into()]), "", &mut found);
        assert!(found.is_empty(), "{found:#?}");
    }
}

#[cfg(test)]
#[path = "chat_empty_reply_tests.rs"]
mod chat_empty_reply_tests;

#[cfg(test)]
#[path = "chat_terminal_tests.rs"]
mod chat_terminal_tests;

#[cfg(test)]
#[path = "chat_stream_tests.rs"]
mod stream_tests;
