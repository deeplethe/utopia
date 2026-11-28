//! utopia-llm: OpenAI 兼容协议的薄客户端。
//! 一套代码适配 DeepSeek / Qwen(DashScope 兼容模式) / GLM / OpenAI / Ollama / vLLM。

use futures_util::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

/// OpenAI 协议的工具调用（assistant 回合携带）。
#[derive(Debug, Clone)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// JSON 字符串参数（协议原样透传）
    pub arguments: String,
    /// 端点挂在调用上的私货，原样带回。Gemini 3 在每个 function call 上给一个
    /// `extra_content.google.thought_signature`，同一回合把结果送回去时**必须**
    /// 原样附上，否则 400「Function call is missing a thought_signature」；上一回合
    /// 的可以不带。内容不解读，不是对象就当没有。
    pub extra_content: Option<serde_json::Value>,
}

/// 工具对话的一个 assistant 回合：文本与工具调用至少其一。
#[derive(Debug)]
pub struct AssistantTurn {
    /// Preserve the provider value; absent is not an implicit `stop`.
    pub finish_reason: Option<String>,
    pub content: Option<String>,
    /// Provider reasoning, kept apart from visible text and replayed for tool continuation.
    pub reasoning_content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
}

impl AssistantTurn {
    /// 还原为 OpenAI 协议的 assistant 消息（回灌对话历史用）。
    pub fn to_message(&self) -> serde_json::Value {
        let mut msg = json!({ "role": "assistant", "content": self.content });
        if let Some(reasoning) = &self.reasoning_content {
            msg["reasoning_content"] = json!(reasoning);
        }
        if !self.tool_calls.is_empty() {
            msg["tool_calls"] = json!(self
                .tool_calls
                .iter()
                .map(|c| {
                    let mut call = json!({
                        "id": c.id,
                        "type": "function",
                        "function": { "name": c.name, "arguments": c.arguments },
                    });
                    if let Some(extra) = &c.extra_content {
                        call["extra_content"] = extra.clone();
                    }
                    call
                })
                .collect::<Vec<_>>());
        }
        msg
    }
}

/// 一段 tool_call 增量归到哪个调用。写了 `index` 的听它的；没写的，带着 `id`
/// 就是一个新调用，什么都不带就是上一个调用的续篇。
///
/// **不写 `index` 的端点把并行调用也不编号。** Gemini 的 OpenAI 兼容端点一个
/// 调用一块，块上没有 `index`、有 `id`、参数一次给全；两个并行调用都按 0 归并，
/// 名字就拼成了 `find_entitiessearch_chunks`，于是「未知工具」整轮作废。续篇的
/// 判据是没有 `id`：OpenAI 的续篇只带参数碎片，开头那块才带 `id`
fn tool_call_slot(delta: &serde_json::Value, seen: usize) -> usize {
    if let Some(index) = delta["index"].as_u64() {
        return index as usize;
    }
    let starts_a_call = delta["id"].as_str().is_some_and(|id| !id.is_empty());
    if starts_a_call || seen == 0 {
        seen
    } else {
        seen - 1
    }
}

/// 工具结果消息（role=tool）。
pub fn tool_result_message(tool_call_id: &str, content: &str) -> serde_json::Value {
    json!({ "role": "tool", "tool_call_id": tool_call_id, "content": content })
}

/// 一条工具调用上端点挂的 `extra_content`：是对象才算，别的形状不猜。
fn extra_content_of(call: &serde_json::Value) -> Option<serde_json::Value> {
    call.get("extra_content").filter(|v| v.is_object()).cloned()
}

/// 带工具的流式回合事件。
#[derive(Debug)]
pub enum ToolStreamItem {
    /// 增量正文（即时转发给前端）
    Delta(String),
    /// 流结束：完整回合（累积正文 + 归并后的工具调用）
    Turn(AssistantTurn),
}

/// **没能从端点拿到一个能解析的回答。** 两种：连不上（DNS、连接、TLS、超时），
/// 或者连上了、状态码说成功、可回来的东西解不成 JSON——根本不是这个 API。
///
/// 合成一类是有意的：从用户那边看这两种是同一件事——"你配的这个地址不是模型 API"，
/// 该做的也是同一件事：去看 URL、看代理。第一版只收传输层失败，结果最常见的那种
/// 故障（URL 配错、代理挡在中间回了 HTML）一条告警都不产生，
/// 正是"失败无声"本身。
///
/// **不含**端点回的 4xx/5xx，即使错误体不是 JSON：那说明服务器已经回答，
/// 错误体本身就是诊断——另一类问题，该找的人也不同。
///
/// 有类型而不是匹配错误文本：调用链上任何一层加一句 context 都会改文本，
/// 而 `anyhow` 的 source 链让 `downcast_ref` 一路都认得出来。
#[derive(Debug, thiserror::Error)]
#[error("LLM endpoint gave no usable answer: {0}")]
pub struct Unreachable(#[from] pub reqwest::Error);

/// anyhow 错误链里有没有 [`Unreachable`]。
pub fn is_unreachable(err: &anyhow::Error) -> bool {
    err.chain().any(|e| e.is::<Unreachable>())
}

/// 端点在限流。**跟 [`Unreachable`] 一样做成类型**，理由也一样：调用方要据此
/// 决定「等一会儿再来」而不是「这块废了」，而错误文本一路都在被 context 改写。
///
/// 限流与其他 4xx 的区别是**它会自己好**。密钥错了重试一万次还是错，配额满了
/// 等一分钟就过去——两者混在一起，重试预算就会花在永远不会好的那一类上。
#[derive(Debug, thiserror::Error)]
#[error("LLM endpoint is rate limiting ({status}): {detail}")]
pub struct RateLimited {
    pub status: u16,
    /// **常常是 `None`。** 多数厂商的 429 不带 `Retry-After`（实测 SiliconFlow
    /// 就不带），所以调用方必须自带退避，把这一项当「有则更准」的补充而不是判据。
    pub retry_after: Option<Duration>,
    pub detail: String,
}

/// anyhow 错误链里的 [`RateLimited`]，穿透 context 层。
pub fn rate_limited(err: &anyhow::Error) -> Option<&RateLimited> {
    err.chain().find_map(|e| e.downcast_ref::<RateLimited>())
}

/// 值得再试一次的那几类失败，连它们各自的「等多久」。**判据是「它会自己好」**：
/// 端点在限流、端点这会儿不可用（502/503/504）、请求根本没送到（连接被重置、响应中断）。
///
/// **读超时不在里面。** `READ_TIMEOUT` 是 300 秒没有第一个字节，重试五次就是 25 分钟；
/// 一个总是超时的调用不会因为多等而变好，它要的是更小的分块或更快的端点。
///
/// 实测一篇 32 块的文档在一小时里两类都撞上：502 四次、连接没送到两次。
pub fn transient(err: &anyhow::Error) -> Option<(&'static str, Option<Duration>)> {
    if let Some(hit) = rate_limited(err) {
        return Some(("LLM endpoint is rate limiting", hit.retry_after));
    }
    if let Some(hit) = unavailable(err) {
        return Some(("LLM endpoint is unavailable", hit.retry_after));
    }
    if err.chain().any(|e| e.is::<Interrupted>()) {
        return Some(("LLM response stream was interrupted", None));
    }
    let sending = err
        .chain()
        .find_map(|e| e.downcast_ref::<Unreachable>())
        .filter(|u| !u.0.is_timeout());
    sending.map(|_| ("LLM request could not be sent", None))
}

/// 端点开口了又半路没了：流断在一句话中间，既没有 `[DONE]` 也没有 `finish_reason`。
///
/// **做成类型是因为它长得像成功。** 拼到一半的回复是一段合法的字符串，调用方看不出
/// 它本该更长；抽取会把它当成模型给的全部答案，少掉的那些陈述无声无息。
#[derive(Debug, thiserror::Error)]
#[error("LLM stream ended in the middle of the answer ({got} chars in)")]
pub struct Interrupted {
    /// 断掉时已经拼到多少字——报障时它说明「不是一开口就断」
    pub got: usize,
}

/// 端点这会儿不可用：502 / 503 / 504，或者它自己说的 408。**跟 [`RateLimited`] 同一类，
/// 理由也同一条：它会自己好。** 网关抽风、上游重启、排队超时都是几秒到几十秒的事，
/// 而 400（提示词不合法）、401（密钥错）重试一万次还是错。
///
/// 混在 [`Rejected`] 里的代价实测过：本地代理对上游的一次 `fetch failed` 回 502，
/// 32 块的一篇文档里随机几块就此报废，整篇抽取失败重来——一次调用 5% 的失败率，
/// 一篇长文档第一遍几乎必失败（1 − 0.95³² ≈ 81%），而任务只重试三次。
#[derive(Debug, thiserror::Error)]
#[error("LLM endpoint is unavailable ({status}): {detail}")]
pub struct Unavailable {
    pub status: u16,
    /// 端点给的 `Retry-After`（有则更准，多数不给）
    pub retry_after: Option<Duration>,
    pub detail: String,
}

/// anyhow 错误链里的 [`Unavailable`]，穿透 context 层。
pub fn unavailable(err: &anyhow::Error) -> Option<&Unavailable> {
    err.chain().find_map(|e| e.downcast_ref::<Unavailable>())
}

/// 账号付不起这次请求：欠费，或者套餐配额用尽。
///
/// **跟 [`RateLimited`] 分开，因为它不会自己好。** 限流等一分钟就过去，
/// 欠费等到天亮也还是欠费——重试只是在把同一个错误说三遍，而真正该发生的事
/// （有人去充值）不会因为重试而发生。
///
/// 实测：一次跑测里 14 篇文档因为它整篇失败，而当时它跟普通失败走同一条路，
/// 唯一能知道原因的办法是去数据库里翻 `graph_error`。
#[derive(Debug, thiserror::Error)]
#[error("LLM account cannot pay for this request ({status}): {detail}")]
pub struct OutOfCredit {
    pub status: u16,
    pub detail: String,
}

/// anyhow 错误链里的 [`OutOfCredit`]，穿透 context 层。
pub fn out_of_credit(err: &anyhow::Error) -> Option<&OutOfCredit> {
    err.chain().find_map(|e| e.downcast_ref::<OutOfCredit>())
}

/// 端点回答了，而且回的是「不」：欠费与限流之外的所有非 2xx。
///
/// **做成类型是为了让状态码留下来。** 对话循环要在「这家不支持 tool calling」
/// （400，请求形状被拒）与「网断了」「密钥错了」之间做不同的事：前者退成一次性
/// RAG 还能答，后者退了也答不了。从前这一类只剩一段文本，状态码埋在字符串里，
/// 于是循环把**任何**首轮错误都当成不支持工具——一次网络抖动就退成了 RAG，
/// 然后 RAG 也死在同一个抖动上。
#[derive(Debug, thiserror::Error)]
#[error("{kind} request failed ({reason}): {detail}")]
pub struct Rejected {
    /// 哪一类请求（`LLM` / `Embedding`），只进错误文本
    pub kind: String,
    pub status: u16,
    /// 状态码带原因短语，如 `400 Bad Request`——错误文本从前就是这么写的
    pub reason: String,
    pub detail: String,
}

/// anyhow 错误链里的 [`Rejected`]，穿透 context 层。
pub fn rejected(err: &anyhow::Error) -> Option<&Rejected> {
    err.chain().find_map(|e| e.downcast_ref::<Rejected>())
}

/// 提示超过了模型的上下文窗口——既不是「不支持工具」，也不是补全上限（#964）。
///
/// 文字保持中性并带着状态码：`failure` 是抽取、治理和对话共用的，一个超长的 chunk
/// 不是「对话太长」；对话自己的那句话在界面文案里（错误码 `context_too_long`）
#[derive(Debug, thiserror::Error)]
#[error("LLM request failed ({reason}): the prompt exceeds the model's context window: {detail}")]
pub struct ContextTooLong {
    pub status: u16,
    /// 状态码带原因短语，同 `Rejected`
    pub reason: String,
    pub detail: String,
    /// 端点报出的窗口（token）。只在数字紧跟着「窗口」这个词、而且不小于
    /// `MIN_CONTEXT_WINDOW_TOKENS` 时才有
    pub window: Option<u32>,
}

/// 历史的缺省字符预算。DeepSeek 一次收下了 25 万 token 的提示（2026-09-27 实测），
/// 这个数远在任何窗口之下；它管的是别把二十轮表格原样搬回去，不是贴着窗口走
const DEFAULT_HISTORY_CHARS: usize = 32_000;
/// 历史预算的下限：学到的窗口只降不升、一直用到设置改动或重启，一条报了小数字的
/// 错误不能把历史饿死（#973 评审）
const MIN_HISTORY_CHARS: usize = 2_000;
/// 比这小的「窗口」不信，和 `stated_completion_ceiling` 一个道理：没有模型的窗口那么小，
/// 那多半是别的数字
const MIN_CONTEXT_WINDOW_TOKENS: u32 = 1024;

pub fn context_too_long(err: &anyhow::Error) -> Option<&ContextTooLong> {
    err.chain().find_map(|e| e.downcast_ref::<ContextTooLong>())
}

pub fn error_class(err: &anyhow::Error) -> &'static str {
    if out_of_credit(err).is_some() {
        return "out_of_credit";
    }
    if rate_limited(err).is_some() {
        return "rate_limited";
    }
    if unavailable(err).is_some() {
        return "unavailable";
    }
    if context_too_long(err).is_some() {
        return "context_too_long";
    }
    if rejected(err).is_some() {
        return "rejected";
    }
    if is_unreachable(err) {
        return "unreachable";
    }
    if transient(err).is_some() {
        return "transient";
    }
    "other"
}

/// `Retry-After` 的整数秒形态。
///
/// 规范还允许 HTTP-date，这里**不解析**：为一个很少有人发的头引一个日期库不划算，
/// 而解析失败当成没有正是对的——调用方本来就得有退避，多猜一个数只会更难查。
fn retry_after_of(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
}

/// 非 2xx 统一在这里成型，分成三类：欠费、限流、其他。
///
/// **503 不算限流**：它可能是端点真挂了、也可能是中间代理，把它算进来会让
/// 「等一会儿再来」用在等不回来的地方。判据窄一点，宁可退回「其他」。
fn failure(
    kind: &str,
    status: reqwest::StatusCode,
    retry_after: Option<Duration>,
    body: &serde_json::Value,
    raw: &str,
) -> anyhow::Error {
    let detail = err_detail(body, raw);
    // **欠费要先判，而且不能只看状态码。**
    //
    // 402 是标准答案（SiliconFlow 用它），但 OpenAI 的余额耗尽走的是 **429**，
    // 靠 body 里的 `insufficient_quota` 区分。只按状态码分类的话，一个没钱的
    // OpenAI 账号会被当成限流，然后无限退避重试一个永远不会好的东西——
    // 而退避越久，症状越像"端点慢"，越查不到根上。
    if status == reqwest::StatusCode::PAYMENT_REQUIRED || says_out_of_credit(body) {
        return anyhow::Error::new(OutOfCredit {
            status: status.as_u16(),
            detail,
        });
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return anyhow::Error::new(RateLimited {
            status: status.as_u16(),
            retry_after,
            detail,
        });
    }
    // 网关与排队的那几个：等一等再来。**500 不在里面**——它可以是端点自己的 bug，
    // 重试只是把同一个崩溃再触发一遍
    if matches!(
        status,
        reqwest::StatusCode::REQUEST_TIMEOUT
            | reqwest::StatusCode::BAD_GATEWAY
            | reqwest::StatusCode::SERVICE_UNAVAILABLE
            | reqwest::StatusCode::GATEWAY_TIMEOUT
    ) {
        return anyhow::Error::new(Unavailable {
            status: status.as_u16(),
            retry_after,
            detail,
        });
    }
    if kind == "LLM"
        && matches!(status.as_u16(), 400 | 413 | 422)
        && says_context_too_long(body, &detail)
    {
        return anyhow::Error::new(ContextTooLong {
            status: status.as_u16(),
            reason: status.to_string(),
            window: stated_context_window(&detail),
            detail,
        });
    }
    anyhow::Error::new(Rejected {
        kind: kind.to_string(),
        status: status.as_u16(),
        reason: status.to_string(),
        detail,
    })
}

/// 把一个非成功状态的响应变成错误（#527）。
///
/// **先看状态码，再决定怎么读 body。** 从前成功与失败都先 `resp.json()`，于是一个回了
/// 纯文本的 400——LM Studio 那句「request (105140 tokens) exceeds the available context」——
/// 解不成 JSON 就被当成 `Unreachable`，报告者只好架代理抓包才看见它。现在 body 只按
/// 原文读一次：是 JSON 就按几种常见形状取消息，不是就把原文截一段引出来。
///
/// 只有 body **读不出来**（连接半路断了）才仍是 `Unreachable`：那才是传输层的事。
async fn response_failure(
    kind: &str,
    status: reqwest::StatusCode,
    retry_after: Option<Duration>,
    response: reqwest::Response,
) -> anyhow::Result<anyhow::Error> {
    let raw = response.text().await.map_err(Unreachable)?;
    let body = serde_json::from_str(&raw).unwrap_or_default();
    Ok(failure(kind, status, retry_after, &body, &raw))
}

/// 流式问答的结果：整段答案，连端点给的收尾原因。
///
/// **为什么原因要带出来**：`finish_reason: length` 是端点说「我是被截断的」，
/// 而截断的回复长得和完整的一模一样——解析器只看得见 JSON 少了尾巴，看不见
/// 少的原因。带着它，丢弃行才能说「撞上了 token 上限」，而不只是「解析不了」。
#[derive(Debug)]
pub struct Reply {
    pub text: String,
    /// 端点给的收尾原因（`stop` / `length` / …）。流里没有这一项就是 `None`：
    /// 有的实现只发 `[DONE]`，缺席不代表答案是完整的
    pub finish_reason: Option<String>,
    /// 端点报的用量（最后一帧）。不报就是 `None`——账上不编数字
    pub usage: Option<Usage>,
    /// 回复在复读，是我们停了读（#1301），不是端点收的尾。与 `finish_reason` 分开记：
    /// 记成 `length` 的话丢弃行会说「撞上了 token 上限」，看的人就去查那个上限了
    pub repeating: bool,
}

/// 一次调用的 token 用量，端点自己报的
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

impl Reply {
    /// 端点说这段是被 token 上限截断的。
    pub fn hit_token_ceiling(&self) -> bool {
        self.finish_reason.as_deref() == Some("length")
    }
}

#[derive(Default)]
struct SseBuffer {
    bytes: Vec<u8>,
    after_cr: bool,
}

impl SseBuffer {
    fn push(&mut self, chunk: &[u8]) {
        // SSE accepts LF, CRLF and bare CR. Remember CR across HTTP chunks so its
        // following LF cannot turn one line ending into a spurious empty line.
        // Keep UTF-8 as bytes until a whole frame has arrived.
        for &byte in chunk {
            if self.after_cr && byte == b'\n' {
                self.after_cr = false;
                continue;
            }
            self.after_cr = byte == b'\r';
            self.bytes.push(if self.after_cr { b'\n' } else { byte });
        }
    }

    fn next_frame(&mut self) -> Option<String> {
        let end = self.bytes.windows(2).position(|w| w == b"\n\n")?;
        let frame = String::from_utf8_lossy(&self.bytes[..end]).into_owned();
        self.bytes.drain(..end + 2);
        Some(frame)
    }
}

/// One finished model call, as reported to the client's observer.
#[derive(Debug, Clone, PartialEq)]
pub struct CallRecord {
    pub model: String,
    pub task: String,
    pub duration: Duration,
    pub outcome: &'static str,
    pub usage: Option<Usage>,
}

pub type CallObserver = std::sync::Arc<dyn Fn(&CallRecord) + Send + Sync>;

fn report(
    observer: &Option<CallObserver>,
    model: &str,
    task: &str,
    started: std::time::Instant,
    outcome: &'static str,
    usage: Option<Usage>,
) {
    if let Some(observer) = observer {
        observer(&CallRecord {
            model: model.to_string(),
            task: task.to_string(),
            duration: started.elapsed(),
            outcome,
            usage,
        });
    }
}

#[derive(Clone)]
pub struct LlmClient {
    observer: Option<CallObserver>,
    http: reqwest::Client,
    base_url: String,
    api_key: Option<String>,
    pub model: String,
    /// OpenAI 兼容口的 `reasoning_effort`；设了就带进每个对话请求体
    reasoning_effort: Option<String>,
    /// 流式调用发的补全上限。起点是 [`MAX_COMPLETION_TOKENS`]；端点用 400 说出自己更低的
    /// 上限后记在这里，同一个客户端（含它的克隆）此后都按它发，一个进程只吃一次拒绝
    /// （#891，#892 评审）。只降不升
    completion_ceiling: std::sync::Arc<std::sync::atomic::AtomicU32>,
    /// 端点拒绝过的参数记在客户端上，克隆也共用；下一块不再为同一种请求吃一次 400（#1376）。
    use_max_completion_tokens: std::sync::Arc<std::sync::atomic::AtomicBool>,
    suppress_temperature: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// 端点报过的上下文窗口（token），起初是 `u32::MAX`。同一个客户端（含它的克隆）此后
    /// 都按它算历史预算，只降不升；对话客户端按工作区留着，所以下一轮也记得（#964）
    context_window: std::sync::Arc<std::sync::atomic::AtomicU32>,
    /// 端点说过带工具的请求不收推理强度之后置位（#1353）：此后带工具的请求体都写
    /// `reasoning_effort: "none"`，别的调用照旧按设置发。同一个客户端（含克隆）只吃一次拒绝
    tools_without_effort: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// 建连多久算失败。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// **多久没有新字节算这个请求死了。**
///
/// 不能用 `Client::timeout`（请求总时长）：`chat_tools_stream` 是真流式，
/// 一次长对话正当地跑几分钟，总时长封顶会把它拦腰砍断。而 `read_timeout`
/// 量的是**沉默**——流式下 token 持续到达，永远碰不到它；非流式下它兜住的
/// 正是「请求发出去就石沉大海」。
///
/// 为什么是 300 秒而不是 60：非流式调用的首字节要等模型把整段生成完，
/// 大提示词的抽取正常就要 60–120 秒，服务端排队时更久。设小了会把正常请求
/// 判死，而这条路上「误杀」比「晚 5 分钟发现」贵得多——它会让本来能成的抽取失败。
///
/// **没有它的代价实测过**：`reqwest::Client::new()` 默认不设任何超时，
/// 32 路并发打同一个账号时请求全部挂住，32 个 worker 槽被永久占满，
/// 流水线停摆而**一条错误都不报**（jobs 的孤儿回收只在进程启动时跑一次，
/// 进程活着就永远收不了尸）。7459 块的一次灌入死在第 55 块上。
const READ_TIMEOUT: Duration = Duration::from_secs(300);

/// **一次回复我们要多少 token**（#760）。
///
/// 不送这个字段，答案在哪里断由端点自己的默认值说了算：关掉推理时，一块密集
/// 正文的答案实测停在**正好 4,096** 个 completion token 上，`finish_reason`
/// 是 `length`，那段 JSON 于是解析不了。上限归我们，答案才在我们定的地方断。
///
/// 为什么是 65,536，而不是照着答案的长度定：`max_tokens` 在各家不是一个意思。
/// Anthropic 把思考算在里面，OpenAI 的 `max_completion_tokens` 也把推理 token
/// 算进去。在那样的端点上，这个数就不是答案的天花板，而是**思考的预算**——而
/// 0044 的「What a reasoning cap costs」量过把思考压到一万五六：885 条陈述掉到
/// 729，表格数字漏掉从 2% 涨到 16%。那正是被否掉的那个杆，不能让它从这里溜回来。
///
/// 这条路上量到的最大一次完成是 45,428 个 token（开着推理）。取它之上的一档，
/// 于是它永远只是「防端点那 4,096 的默认值」，永远变不成推理上限。答案本身约
/// 1,500 个 token，离这条线远得很。
///
/// **开着推理时这个端点不读它**——一次 capped 到 4,096 的调用回了 45,428 个
/// completion token 还正常收尾。送它因此是「读的地方有用，不读的地方不亏」，
/// 不是一条能指望所有端点都认的保证。
const MAX_COMPLETION_TOKENS: u32 = 65_536;

/// 推理模型的思考过程不该进下游（#690）。
///
/// DeepSeek-V4-Flash 这类推理模型把思考过程以内联 `<think>…</think>` 写进
/// `message.content`，而不是单独的 `reasoning_content` 字段——这里本来就只读
/// `content`，那个字段碰不到。后果在两处当场撞见：`settings/test` 拿回
/// `"OK</think>OK"`；抽取的 `json_block` 取"第一个 `{` 到最后一个 `}`"，
/// 思考过程里的一对大括号就能把起止位置带偏。
///
/// 切掉**最后一个** `</think>` 之前的一切：它是协议标记，不是正文词汇；
/// 取最后一个，是防着正文里引用它。没有标记就原样返回——非推理模型
/// 走这里不受影响。
///
/// 只管非流式 `chat`：抽取、裁决、连通性测试都走它。流式路径逐片向界面吐字，
/// 前半截切掉会让已吐出的字对不上号，那是另一题，不管。
fn strip_reasoning(reply: &str) -> &str {
    match reply.rfind("</think>") {
        Some(pos) => &reply[pos + "</think>".len()..],
        None => reply,
    }
}

/// 回复的尾巴是不是同一段在复读（#1301）。
///
/// 温度 0 的小模型会掉进复读：同一行陈述一遍遍写下去，直到撞上
/// [`MAX_COMPLETION_TOKENS`]。本地 qwen3-8b 上约 3% 的抽取调用如此，每次占一个槽
/// 一个多小时，吃掉六成的生成量。上限本身不能降（开推理的端点上它是思考预算），
/// 所以看尾巴：同一段（至少 30 字节）一字不差连着出现五次，就不是在答题了——
/// 真实的陈述行彼此不同。按字节比，多字节字符切在哪都不影响。
///
/// 只算**最短周期**也有 30 字节的尾巴：每条陈述以原文引文开头，一段 150 字节以上的
/// 短周期串照样能拆成 30 字节以上的段——目录行 200 个点的引导线、一排二十个空
/// `<td></td>`，不加这一条就可能被当成复读截断（看每 256 字节的检查落在哪），引文之后
/// 的全丢了。真复读是整行在重复；短于 30 字节的行复读时这里不截（一夜 57 次截断里有
/// 4 次是这种），宁可让它跑到上限，也不截断引文
fn repeats_at_tail(text: &[u8]) -> bool {
    const REPEATS: usize = 5;
    (30..=600.min(text.len() / REPEATS)).any(|span| {
        let tail = &text[text.len() - span * REPEATS..];
        tail.chunks(span).all(|piece| piece == &tail[..span])
            && !(1..30).any(|shift| tail[shift..] == tail[..tail.len() - shift])
    })
}

impl LlmClient {
    pub fn new(base_url: &str, api_key: Option<&str>, model: &str) -> Self {
        Self::with_timeouts(base_url, api_key, model, CONNECT_TIMEOUT, READ_TIMEOUT)
    }

    /// 推理强度（`reasoning_effort`）。推理模型默认边想边答，抽取一次调用出的 token 九成是
    /// 思考；minimal 把它归零而答案不变（bench README，2026-09-24）。有的端点 minimal 关不掉，
    /// 要 none（DeepSeek）。空 = 不带字段
    pub fn with_reasoning_effort(mut self, effort: Option<String>) -> Self {
        self.reasoning_effort = effort.filter(|e| !e.trim().is_empty());
        self
    }

    pub fn with_observer(mut self, observer: CallObserver) -> Self {
        self.observer = Some(observer);
        self
    }

    fn with_effort(&self, mut body: serde_json::Value) -> serde_json::Value {
        if let Some(e) = &self.reasoning_effort {
            body["reasoning_effort"] = json!(e);
        }
        body
    }

    /// 超时可注入，只为**测得动**——生产走 [`LlmClient::new`]。
    /// 拿 300 秒去测一次挂死要跑 5 分钟，那样的测试没人会留着。
    pub fn with_timeouts(
        base_url: &str,
        api_key: Option<&str>,
        model: &str,
        connect: Duration,
        read: Duration,
    ) -> Self {
        Self {
            http: reqwest::Client::builder()
                .connect_timeout(connect)
                .read_timeout(read)
                .build()
                // 只在 TLS 后端起不来时失败，那种情况下退回默认客户端也没有意义，
                // 但也不该让整个进程崩在这里
                .unwrap_or_else(|e| {
                    tracing::error!(error = %e, "HTTP 客户端建不起来，退回无超时的默认客户端");
                    reqwest::Client::new()
                }),
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: api_key.map(String::from),
            model: model.to_string(),
            observer: None,
            reasoning_effort: None,
            context_window: std::sync::Arc::new(std::sync::atomic::AtomicU32::new(u32::MAX)),
            tools_without_effort: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            completion_ceiling: std::sync::Arc::new(std::sync::atomic::AtomicU32::new(
                MAX_COMPLETION_TOKENS,
            )),
            use_max_completion_tokens: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
                false,
            )),
            suppress_temperature: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// 历史的字符预算。不是分词器估算：端点报过窗口就取窗口的**一半**当字数——中文差不多
    /// 一字一 token，按 token 数原样当字数会在小窗口上超出（#973 评审）——另一半留给提示、
    /// 工具和回答；再夹在 `MIN_HISTORY_CHARS` 与 `DEFAULT_HISTORY_CHARS` 之间。估得不准的
    /// 那一次由一轮一次的恢复兜着
    pub fn history_char_budget(&self) -> usize {
        let window = self
            .context_window
            .load(std::sync::atomic::Ordering::Relaxed);
        ((window / 2) as usize).clamp(MIN_HISTORY_CHARS, DEFAULT_HISTORY_CHARS)
    }

    /// 端点在拒绝里说了自己的窗口就记住它，只降不升
    pub fn remember_context_window(&self, err: &anyhow::Error) {
        if let Some(window) = context_too_long(err).and_then(|e| e.window) {
            self.context_window
                .fetch_min(window, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn request(&self, path: &str) -> reqwest::RequestBuilder {
        let mut req = self.http.post(format!("{}{path}", self.base_url));
        if let Some(key) = &self.api_key {
            req = req.bearer_auth(key);
        }
        req
    }

    /// 非流式对话（连通性测试等轻量场景）。不传温度：请求体与从前一字不变，端点用它的缺省
    pub async fn chat(&self, messages: &[ChatMessage]) -> anyhow::Result<String> {
        self.chat_at(messages, None).await
    }

    /// 非流式对话，指定采样温度。抽取这类「照抄原文」的活要 0：端点缺省是 1.0，同一段
    /// 文字连问两次，一次给 6 条陈述一次给 19 条（#729 实测），密度全看运气
    pub async fn chat_at(
        &self,
        messages: &[ChatMessage],
        temperature: Option<f32>,
    ) -> anyhow::Result<String> {
        let (content, _) = self
            .observed(
                call_label(messages),
                self.chat_once(messages, temperature),
                |(_, usage)| Some(*usage),
            )
            .await?;
        Ok(content)
    }

    /// One record per call, however many retries the call made inside.
    async fn observed<T>(
        &self,
        task: String,
        call: impl std::future::Future<Output = anyhow::Result<T>>,
        usage_of: impl FnOnce(&T) -> Option<Usage>,
    ) -> anyhow::Result<T> {
        let started = std::time::Instant::now();
        let result = call.await;
        report(
            &self.observer,
            &self.model,
            &task,
            started,
            result
                .as_ref()
                .map_or_else(|err| error_class(err), |_| "ok"),
            result.as_ref().ok().and_then(usage_of),
        );
        result
    }

    async fn chat_once(
        &self,
        messages: &[ChatMessage],
        temperature: Option<f32>,
    ) -> anyhow::Result<(String, Usage)> {
        use std::sync::atomic::Ordering;
        let mut body =
            self.with_effort(json!({ "model": self.model, "messages": messages, "stream": false }));
        let mut dropped_temperature = self.suppress_temperature.load(Ordering::Relaxed);
        if let Some(t) = temperature.filter(|_| !dropped_temperature) {
            body["temperature"] = json!(t);
        }
        let resp = loop {
            let resp = self
                .request("/chat/completions")
                .json(&body)
                .send()
                .await
                .map_err(Unreachable)?;
            let status = resp.status();
            let retry_after = retry_after_of(resp.headers());
            if status.is_success() {
                break resp;
            }
            let raw = resp.text().await.map_err(Unreachable)?;
            let parsed = serde_json::from_str(&raw).unwrap_or_default();
            if status == reqwest::StatusCode::BAD_REQUEST
                && !dropped_temperature
                && temperature.is_some()
                && says_temperature_unsupported(&parsed, &raw)
            {
                self.suppress_temperature.store(true, Ordering::Relaxed);
                body.as_object_mut().unwrap().remove("temperature");
                dropped_temperature = true;
                continue;
            }
            return Err(failure("LLM", status, retry_after, &parsed, &raw));
        };
        let body: serde_json::Value = resp.json().await.map_err(Unreachable)?;
        log_usage(&self.model, &call_label(messages), &body);
        let usage = usage_in(&body).unwrap_or_default();
        body["choices"][0]["message"]["content"]
            .as_str()
            .map(|s| (strip_reasoning(s).to_string(), usage))
            .ok_or_else(|| anyhow::anyhow!("Unexpected LLM response shape: {body}"))
    }

    /// 一次问答，**走流式但整段返回**：调用方拿到的和 [`Self::chat_at`] 一样是一个
    /// 字符串，区别只在字节怎么到。
    ///
    /// **为什么长提示词的那几条路要用它**：[`READ_TIMEOUT`] 量的是「多久没有新字节」，
    /// 而非流式调用的第一个字节要等模型把整段生成完——于是模型思考的时间全部算作沉默。
    /// 开着推理，一块密集的正文实测首字节 227 秒、偶尔越过 300 秒被判死；同一块流式下
    /// 2.6 秒就有字节（思考过程在流），总时长一样是 230 秒左右。流式不会更快，它让
    /// 「沉默」回到它本来的意思，超时于是只杀真正卡住的请求。
    ///
    /// 思考过程不进返回值：只收 `delta.content`，推理的增量（`reasoning` /
    /// `reasoning_content`）读都不读；`<think>` 混在 content 里的那种照旧由
    /// [`strip_reasoning`] 切掉。
    pub async fn chat_at_streaming(
        &self,
        messages: &[ChatMessage],
        temperature: Option<f32>,
    ) -> anyhow::Result<Reply> {
        self.observed(
            call_label(messages),
            self.chat_streaming_once(messages, temperature),
            |reply| reply.usage,
        )
        .await
    }

    async fn chat_streaming_once(
        &self,
        messages: &[ChatMessage],
        temperature: Option<f32>,
    ) -> anyhow::Result<Reply> {
        use std::sync::atomic::Ordering;
        let body = json!({
            "model": self.model,
            "messages": messages,
            "stream": true,
            // 用量随最后一帧回来：比较两次运行的第一件事是看 completion token，
            // 换成流式不能把这个数弄丢
            "stream_options": { "include_usage": true },
        });
        let mut body = self.with_effort(body);
        let mut dropped_temperature = self.suppress_temperature.load(Ordering::Relaxed);
        if let Some(t) = temperature.filter(|_| !dropped_temperature) {
            body["temperature"] = json!(t);
        }
        // One retry per call, and only downwards: an endpoint that refuses our ceiling has
        // told us its own, and sending nothing instead would hand the cut-off point back
        // to the endpoint default this field exists to displace (#760). The lowered
        // ceiling is kept on the client, so the next call starts from it instead of
        // paying the 400 again (extraction calls once per chunk).
        let mut ceiling = self.completion_ceiling.load(Ordering::Relaxed);
        let mut lowered = false;
        // 每种调整每次调用只试一次：网关可能把我们已删掉的参数重新加回来（#1232）。
        let mut renamed = self.use_max_completion_tokens.load(Ordering::Relaxed);
        let resp = loop {
            let limit_key = if renamed {
                "max_completion_tokens"
            } else {
                "max_tokens"
            };
            // 上限归我们，不归端点的默认值（[`MAX_COMPLETION_TOKENS`]）；改字段名也不能丢掉它。
            body[limit_key] = json!(ceiling);
            let resp = self
                .request("/chat/completions")
                .json(&body)
                .send()
                .await
                .map_err(Unreachable)?;
            let status = resp.status();
            let retry_after = retry_after_of(resp.headers());
            if status.is_success() {
                break resp;
            }
            let raw = resp.text().await.map_err(Unreachable)?;
            let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
            if status == reqwest::StatusCode::BAD_REQUEST
                && !renamed
                && parsed["error"]["param"] == "max_tokens"
                && parsed["error"]["code"] == "unsupported_parameter"
            {
                self.use_max_completion_tokens
                    .store(true, Ordering::Relaxed);
                body.as_object_mut().unwrap().remove("max_tokens");
                renamed = true;
                continue;
            }
            if status == reqwest::StatusCode::BAD_REQUEST
                && !dropped_temperature
                && temperature.is_some()
                && says_temperature_unsupported(&parsed, &raw)
            {
                self.suppress_temperature.store(true, Ordering::Relaxed);
                body.as_object_mut().unwrap().remove("temperature");
                dropped_temperature = true;
                continue;
            }
            if status == reqwest::StatusCode::BAD_REQUEST
                && !lowered
                && !says_context_too_long(&parsed, &err_detail(&parsed, &raw))
            {
                if let Some(lower) = stated_completion_ceiling(&err_detail(&parsed, &raw), ceiling)
                {
                    tracing::info!(model = %self.model, sent = ceiling, stated = lower, "端点说了自己的补全上限，按它重试并记住");
                    self.completion_ceiling.fetch_min(lower, Ordering::Relaxed);
                    ceiling = lower;
                    lowered = true;
                    continue;
                }
            }
            return Err(failure("LLM", status, retry_after, &parsed, &raw));
        };
        let mut bytes = resp.bytes_stream();
        let (mut buf, mut answer) = (SseBuffer::default(), String::new());
        let (mut saw_frame, mut ended) = (false, false);
        let mut finish_reason: Option<String> = None;
        let mut usage: Option<Usage> = None;
        let (mut checked, mut repeating) = (0, false);
        'read: while let Some(part) = bytes.next().await {
            let part = part.map_err(Unreachable)?;
            // 网络片段可能断在 UTF-8 字符中间，等完整 SSE 帧到齐再解码。
            buf.push(&part);
            // SSE 帧以空行分隔；最后一个不完整的帧留在 buf 里等下一片
            while let Some(frame) = buf.next_frame() {
                self.take_frame(
                    &frame,
                    &mut answer,
                    &mut saw_frame,
                    &mut ended,
                    &mut finish_reason,
                    &mut usage,
                );
                // 复读了就不再读，回复记成 `repeating`：抽取当它是半截的，前面完整的陈述照收，
                // 不再等它写到 65,536 个 token。丢掉响应流，连接一关，端点那边也就停了。按帧看
                // 而不是按网络片段看：一个片段可能装着整段复读。每多 256 字节看一次
                if !ended && answer.len() >= checked + 256 {
                    checked = answer.len();
                    if repeats_at_tail(answer.as_bytes()) {
                        tracing::warn!(
                            model = %self.model,
                            call = %call_label(messages),
                            chars = answer.len(),
                            "回复在复读，按截断收下"
                        );
                        repeating = true;
                        ended = true;
                        buf = SseBuffer::default();
                        break 'read;
                    }
                }
            }
        }
        // **收尾那一帧也算**：末尾不跟空行的实现有的是，丢掉它就是丢掉答案的尾巴
        let rest = String::from_utf8_lossy(&buf.bytes);
        if !rest.trim().is_empty() {
            self.take_frame(
                &rest,
                &mut answer,
                &mut saw_frame,
                &mut ended,
                &mut finish_reason,
                &mut usage,
            );
        }
        if !saw_frame {
            anyhow::bail!("LLM stream carried no frames");
        }
        if let Some(u) = usage {
            tracing::info!(
                model = %self.model,
                prompt = u.prompt_tokens,
                completion = u.completion_tokens,
                call = %call_label(messages),
                "llm usage"
            );
        }
        // 端点开口了又半路没了：拼到一半的回复长得像成功，不做成错误就会被当成
        // 模型给的全部答案
        if !ended {
            return Err(anyhow::Error::new(Interrupted {
                got: answer.chars().count(),
            }));
        }
        Ok(Reply {
            text: strip_reasoning(&answer).to_string(),
            finish_reason,
            usage,
            repeating,
        })
    }

    /// 一个 SSE 帧：取内容增量、认终止信号、顺手记用量。推理的增量读都不读。
    fn take_frame(
        &self,
        frame: &str,
        answer: &mut String,
        saw_frame: &mut bool,
        ended: &mut bool,
        finish_reason: &mut Option<String>,
        usage: &mut Option<Usage>,
    ) {
        for line in frame.lines() {
            let Some(data) = line.strip_prefix("data:").map(str::trim) else {
                continue;
            };
            if data == "[DONE]" {
                *ended = true;
                continue;
            }
            let Ok(v) = serde_json::from_str::<serde_json::Value>(data) else {
                continue;
            };
            *saw_frame = true;
            if let Some(delta) = v["choices"][0]["delta"]["content"].as_str() {
                answer.push_str(delta);
            }
            // 模型自己说完了：正常收尾（stop）或撞上它的输出上限（length），两种都是
            // 端点把话说完了，与「流断在半路」不同。
            //
            // 是哪一种要留下来：两种都让 `ended` 为真，可 `length` 的回复是半截的，
            // 不带出去就只剩「解析不了」，说不出它为什么不全（#760）
            if let Some(reason) = v["choices"][0]["finish_reason"].as_str() {
                *ended = true;
                *finish_reason = Some(reason.to_string());
            }
            // 用量只在最后一帧（choices 为空）出现
            // 有的网关每一帧都带累计用量：这里只记下来，流结束时记一次日志，否则一次调用
            // 在日志里成了几百行「用量」，按行加总的人会把 token 高估几百倍
            if !v["usage"].is_null() {
                let u = &v["usage"];
                *usage = Some(Usage {
                    prompt_tokens: u["prompt_tokens"].as_u64().unwrap_or(0),
                    completion_tokens: u["completion_tokens"].as_u64().unwrap_or(0),
                });
            }
        }
    }

    /// 工具对话（非流式）：messages 为 OpenAI 协议原始 JSON
    /// （支持 assistant.tool_calls 与 role=tool 回合），tools 为 function 定义数组。
    pub async fn chat_tools(
        &self,
        messages: &[serde_json::Value],
        tools: &serde_json::Value,
    ) -> anyhow::Result<AssistantTurn> {
        self.chat_tools_with(messages, Some(tools), None).await
    }

    /// 带工具的请求体。`tools` 为 None 就不带工具字段——**不是空数组**：
    /// 有的端点见到 `"tools": []` 会 400。`tool_choice` 按 OpenAI 协议原样透传
    /// （`"auto"` / `"none"` / `"required"` / `{"type":"function",...}`），
    /// 也只在给了的时候才写进去。
    fn tools_body(
        &self,
        messages: &[serde_json::Value],
        tools: Option<&serde_json::Value>,
        tool_choice: Option<&serde_json::Value>,
        stream: bool,
    ) -> serde_json::Value {
        let mut body = self.with_effort(json!({
            "model": self.model,
            "messages": messages,
            "stream": stream,
        }));
        if let Some(tools) = tools {
            body["tools"] = tools.clone();
            if let Some(choice) = tool_choice {
                body["tool_choice"] = choice.clone();
            }
            if self
                .tools_without_effort
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                body["reasoning_effort"] = json!("none");
            }
        }
        body
    }

    /// 发一个带工具的请求。推理部署上，端点可能整个拒收带工具又带推理强度的请求体
    /// （Azure：`Function tools with reasoning_effort are not supported`），而部署本身的默认
    /// 强度就算数，不发这个字段也一样被拒——于是对话退回一步检索，治理的第二眼跑不了（#1353）。
    /// 吃到这句 400 就记在客户端上，改发 `none` 重试一次；只动带工具的请求，抽取与对齐照旧
    async fn post_tools(
        &self,
        messages: &[serde_json::Value],
        tools: Option<&serde_json::Value>,
        tool_choice: Option<&serde_json::Value>,
        stream: bool,
    ) -> anyhow::Result<reqwest::Response> {
        use std::sync::atomic::Ordering;
        let mut retried = false;
        loop {
            let learned = self.tools_without_effort.load(Ordering::Relaxed);
            let resp = self
                .request("/chat/completions")
                .json(&self.tools_body(messages, tools, tool_choice, stream))
                .send()
                .await
                .map_err(Unreachable)?;
            let status = resp.status();
            if status.is_success() {
                return Ok(resp);
            }
            let retry_after = retry_after_of(resp.headers());
            let raw = resp.text().await.map_err(Unreachable)?;
            let parsed = serde_json::from_str(&raw).unwrap_or_default();
            if status == reqwest::StatusCode::BAD_REQUEST
                && tools.is_some()
                && !learned
                && says_tools_refuse_effort(&err_detail(&parsed, &raw))
            {
                tracing::info!(model = %self.model, "端点不收带工具的推理强度，带工具的请求改发 none 并记住");
                self.tools_without_effort.store(true, Ordering::Relaxed);
                retried = true;
                continue;
            }
            // 改发 none 也被拒，且错误还是在说推理强度：这个端点连 none 都不收，记住它只会让以后每一问都带着一个错的值。
            // 别的 400（上下文超长、工具定义不对）跟 none 无关，记住的值留着
            if retried
                && status == reqwest::StatusCode::BAD_REQUEST
                && err_detail(&parsed, &raw)
                    .to_lowercase()
                    .contains("reasoning_effort")
            {
                self.tools_without_effort.store(false, Ordering::Relaxed);
            }
            return Err(failure("LLM", status, retry_after, &parsed, &raw));
        }
    }

    /// Exact serialized streaming request size, including model and protocol fields.
    /// Used by the bounded answer phase before any network I/O.
    pub fn tool_free_request_bytes(&self, messages: &[serde_json::Value]) -> usize {
        self.tools_body(messages, None, None, true)
            .to_string()
            .len()
    }

    /// 工具对话（非流式），工具清单与 `tool_choice` 都可选。
    pub async fn chat_tools_with(
        &self,
        messages: &[serde_json::Value],
        tools: Option<&serde_json::Value>,
        tool_choice: Option<&serde_json::Value>,
    ) -> anyhow::Result<AssistantTurn> {
        let (turn, _) = self
            .observed(
                "tools".to_string(),
                self.chat_tools_once(messages, tools, tool_choice),
                |(_, usage)| *usage,
            )
            .await?;
        Ok(turn)
    }

    async fn chat_tools_once(
        &self,
        messages: &[serde_json::Value],
        tools: Option<&serde_json::Value>,
        tool_choice: Option<&serde_json::Value>,
    ) -> anyhow::Result<(AssistantTurn, Option<Usage>)> {
        let resp = self.post_tools(messages, tools, tool_choice, false).await?;
        let body: serde_json::Value = resp.json().await.map_err(Unreachable)?;
        let msg = &body["choices"][0]["message"];
        if msg.is_null() {
            anyhow::bail!("Unexpected LLM response shape: {body}");
        }
        let content = msg["content"]
            .as_str()
            .map(String::from)
            .filter(|s| !s.is_empty());
        let tool_calls = msg["tool_calls"]
            .as_array()
            .map(|calls| {
                calls
                    .iter()
                    .filter_map(|c| {
                        Some(ToolCall {
                            id: c["id"].as_str()?.to_string(),
                            name: c["function"]["name"].as_str()?.to_string(),
                            arguments: c["function"]["arguments"]
                                .as_str()
                                .unwrap_or("{}")
                                .to_string(),
                            extra_content: extra_content_of(c),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let turn = AssistantTurn {
            content,
            reasoning_content: msg["reasoning_content"].as_str().map(String::from),
            tool_calls,
            finish_reason: body["choices"][0]["finish_reason"]
                .as_str()
                .map(String::from),
        };
        Ok((turn, usage_in(&body)))
    }

    /// 工具对话（流式）：正文增量即时产出，工具调用按 OpenAI 协议的
    /// index 分片归并（id/name 首帧到达，arguments 逐帧续传），流末给出完整回合。
    pub async fn chat_tools_stream(
        &self,
        messages: &[serde_json::Value],
        tools: &serde_json::Value,
    ) -> anyhow::Result<impl Stream<Item = anyhow::Result<ToolStreamItem>> + Send + use<>> {
        self.chat_tools_stream_with(messages, Some(tools), None)
            .await
    }

    /// 工具对话（流式），工具清单与 `tool_choice` 都可选；见 [`Self::chat_tools_stream`]。
    pub async fn chat_tools_stream_with(
        &self,
        messages: &[serde_json::Value],
        tools: Option<&serde_json::Value>,
        tool_choice: Option<&serde_json::Value>,
    ) -> anyhow::Result<impl Stream<Item = anyhow::Result<ToolStreamItem>> + Send + use<>> {
        let started = std::time::Instant::now();
        let resp = match self.post_tools(messages, tools, tool_choice, true).await {
            Ok(resp) => resp,
            Err(err) => {
                report(
                    &self.observer,
                    &self.model,
                    "tools",
                    started,
                    error_class(&err),
                    None,
                );
                return Err(err);
            }
        };

        let observer = self.observer.clone();
        let model = self.model.clone();
        let mut bytes = resp.bytes_stream();
        let final_usage = std::sync::Arc::new(std::sync::Mutex::new(None::<Usage>));
        let body_usage = final_usage.clone();
        let stream = async_stream::try_stream! {
            let mut usage: Option<Usage> = None;
            let mut buf = SseBuffer::default();
            let mut content = String::new();
            let mut reasoning_content: Option<String> = None;
            let mut calls: Vec<ToolCall> = Vec::new();
            let mut finish_reason = None;
            let mut done = false;
            'outer: while let Some(part) = bytes.next().await {
                let part = part?;
                // 网络片段可能断在 UTF-8 字符中间，等完整 SSE 帧到齐再解码。
                buf.push(&part);
                while let Some(frame) = buf.next_frame() {
                    for line in frame.lines() {
                        let Some(data) = line.strip_prefix("data:").map(str::trim) else {
                            continue;
                        };
                        if data == "[DONE]" {
                            done = true;
                            break 'outer;
                        }
                        let Ok(v) = serde_json::from_str::<serde_json::Value>(data) else {
                            continue;
                        };
                        usage = usage_in(&v).or(usage);
                        if let Some(reason) = v["choices"][0]["finish_reason"].as_str() {
                            finish_reason = Some(reason.to_string());
                            done = true;
                        }
                        let delta = &v["choices"][0]["delta"];
                        if let Some(text) = delta["reasoning_content"].as_str() {
                            reasoning_content.get_or_insert_default().push_str(text);
                        }
                        if let Some(text) = delta["content"].as_str() {
                            if !text.is_empty() {
                                content.push_str(text);
                                yield ToolStreamItem::Delta(text.to_string());
                            }
                        }
                        if let Some(tcs) = delta["tool_calls"].as_array() {
                            for tc in tcs {
                                let idx = tool_call_slot(tc, calls.len());
                                while calls.len() <= idx {
                                    calls.push(ToolCall {
                                        id: String::new(),
                                        name: String::new(),
                                        arguments: String::new(),
                                        extra_content: None,
                                    });
                                }
                                let slot = &mut calls[idx];
                                if let Some(extra) = extra_content_of(tc) {
                                    slot.extra_content = Some(extra);
                                }
                                if let Some(id) = tc["id"].as_str() {
                                    slot.id.push_str(id);
                                }
                                if let Some(n) = tc["function"]["name"].as_str() {
                                    slot.name.push_str(n);
                                }
                                if let Some(a) = tc["function"]["arguments"].as_str() {
                                    slot.arguments.push_str(a);
                                }
                            }
                        }
                    }
                }
            }
            // HTTP 正常结束也可能只送到半个模型回合，不能把没收完的工具调用
            // 当作完整回合交给 agent。
            if !done {
                Err(Interrupted { got: content.chars().count() })?;
            }
            calls.retain(|c| !c.name.is_empty());
            let content = if content.is_empty() { None } else { Some(content) };
            *body_usage.lock().unwrap() = usage;
            yield ToolStreamItem::Turn(AssistantTurn { content, reasoning_content, tool_calls: calls, finish_reason });
        };
        Ok(stream.inspect(move |item| {
            let (outcome, usage) = match item {
                Ok(ToolStreamItem::Delta(_)) => return,
                Ok(ToolStreamItem::Turn(_)) => ("ok", final_usage.lock().unwrap().take()),
                Err(error) => (error_class(error), None),
            };
            report(&observer, &model, "tools", started, outcome, usage);
        }))
    }

    /// 流式对话：产出增量文本片段。
    pub async fn chat_stream(
        &self,
        messages: &[ChatMessage],
    ) -> anyhow::Result<impl Stream<Item = anyhow::Result<String>> + Send + use<>> {
        let messages = messages
            .iter()
            .map(|m| serde_json::to_value(m).unwrap_or_default())
            .collect::<Vec<_>>();
        self.chat_stream_raw(&messages).await
    }

    /// 流式对话（原始 JSON 消息，可携带工具回合上下文）。
    pub async fn chat_stream_raw(
        &self,
        messages: &[serde_json::Value],
    ) -> anyhow::Result<impl Stream<Item = anyhow::Result<String>> + Send + use<>> {
        let resp =
            self.request("/chat/completions")
                .json(&self.with_effort(
                    json!({ "model": self.model, "messages": messages, "stream": true }),
                ))
                .send()
                .await
                .map_err(Unreachable)?;
        if !resp.status().is_success() {
            let status = resp.status();
            let retry_after = retry_after_of(resp.headers());
            return Err(response_failure("LLM", status, retry_after, resp).await?);
        }

        let mut bytes = resp.bytes_stream();
        let stream = async_stream::try_stream! {
            let mut buf = SseBuffer::default();
            let mut ended = false;
            let mut got = 0;
            while let Some(part) = bytes.next().await {
                let part = part?;
                // 网络片段可能断在 UTF-8 字符中间，等完整 SSE 帧到齐再解码。
                buf.push(&part);
                // SSE 帧以空行分隔；逐帧取出已完整到达的部分
                while let Some(frame) = buf.next_frame() {
                    for line in frame.lines() {
                        let Some(data) = line.strip_prefix("data:").map(str::trim) else {
                            continue;
                        };
                        if data == "[DONE]" {
                            return;
                        }
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(data) {
                            if v["choices"][0]["finish_reason"].is_string() {
                                ended = true;
                            }
                            if let Some(delta) = v["choices"][0]["delta"]["content"].as_str() {
                                if !delta.is_empty() {
                                    got += delta.chars().count();
                                    yield delta.to_string();
                                }
                            }
                        }
                    }
                }
            }
            if !ended {
                Err(Interrupted { got })?;
            }
        };
        Ok(stream)
    }

    /// 批量 embedding。
    pub async fn embed(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        let (vectors, _) = self
            .observed("embed".to_string(), self.embed_once(texts), |(_, usage)| {
                *usage
            })
            .await?;
        Ok(vectors)
    }

    async fn embed_once(&self, texts: &[String]) -> anyhow::Result<(Vec<Vec<f32>>, Option<Usage>)> {
        let resp = self
            .request("/embeddings")
            .json(&json!({ "model": self.model, "input": texts }))
            .send()
            .await
            .map_err(Unreachable)?;
        let status = resp.status();
        let retry_after = retry_after_of(resp.headers());
        if !status.is_success() {
            return Err(response_failure("Embedding", status, retry_after, resp).await?);
        }
        let body: serde_json::Value = resp.json().await.map_err(Unreachable)?;
        let data = body["data"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("Unexpected embedding response shape"))?;
        let items = ordered_by_index(data, texts.len())?;
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let v = item["embedding"]
                .as_array()
                .ok_or_else(|| anyhow::anyhow!("Embedding 响应缺少向量"))?
                .iter()
                .filter_map(|x| x.as_f64().map(|f| f as f32))
                .collect();
            out.push(v);
        }
        Ok((out, usage_in(&body)))
    }
}

/// 把返回的向量和输入的文本配对。响应里写了数字 `index` 的条目归到那个输入；
/// 取不出数的（没写、`null`、字符串、浮点、负数）按它到达的位置配——网关打乱了
/// 顺序也认得回来，不写索引的端点也照旧能用。
///
/// **两种形状可以混在一批里。** Gemini 的 OpenAI 兼容端点只在第一条上省掉 `index`
/// （零是它的默认值，默认值不写），三条输入回来是 `[{embedding}, {index: 1},
/// {index: 2}]`。混合不是矛盾：每条要么说了自己是谁，要么站在自己的位置上。真正的
/// 矛盾是两条认领同一个输入、索引超出这一批、或条数和输入对不上——那是端点在说谎，
/// 拒绝，不猜。
fn ordered_by_index(
    data: &[serde_json::Value],
    expected: usize,
) -> anyhow::Result<Vec<&serde_json::Value>> {
    anyhow::ensure!(
        data.len() == expected,
        "Embedding response has {} items for {expected} inputs",
        data.len()
    );
    let mut ordered = vec![None; expected];
    for (position, item) in data.iter().enumerate() {
        let index = item
            .get("index")
            .and_then(serde_json::Value::as_u64)
            .and_then(|i| usize::try_from(i).ok())
            .unwrap_or(position);
        let slot = ordered
            .get_mut(index)
            .ok_or_else(|| anyhow::anyhow!("Embedding response index {index} is out of range"))?;
        anyhow::ensure!(
            slot.is_none(),
            "Embedding response has a duplicate index {index}"
        );
        *slot = Some(item);
    }
    Ok(ordered.into_iter().flatten().collect())
}

/// 记一次调用的 token 开销。**缓存命中数是这里最重要的一列**：抽取靠
/// "system 消息在一篇文档内逐块完全相同" 吃供应商的前缀缓存，
/// 往 system 里塞逐块变化的内容会让它悄悄归零——只有这个数看得见。
///
/// 字段名各家不一：OpenAI 用 prompt_tokens_details.cached_tokens，
/// DeepSeek 用 prompt_cache_hit_tokens。两个都读，谁在读谁。
/// 这一次调用是干什么的：系统消息的头一句，截到六十个字符。
///
/// 用量日志从前只有模型和两个数，一篇文档三万 token 花在哪一种调用上（抽取、两票、提规则、
/// 读数、时间解释）从日志里分不出来，只能按时间窗口猜。系统消息是各处写死的常量，头一句
/// 各不相同，拿它当标签不必改任何一个调用方。没有系统消息的（对话）标 `-`
fn call_label(messages: &[ChatMessage]) -> String {
    let Some(system) = messages.iter().find(|m| m.role == "system") else {
        return "-".into();
    };
    let first = system
        .content
        .split(['.', '。', '\n'])
        .next()
        .unwrap_or("")
        .trim();
    // 标签里不留空格和引号：日志是 `key=value` 的一行，拆的人按空格拆
    first
        .chars()
        .take(60)
        .map(|c| {
            if c.is_whitespace() || c == '"' {
                '_'
            } else {
                c
            }
        })
        .collect()
}

fn usage_in(body: &serde_json::Value) -> Option<Usage> {
    let prompt_tokens = body["usage"]["prompt_tokens"].as_u64()?;
    Some(Usage {
        prompt_tokens,
        completion_tokens: body["usage"]["completion_tokens"]
            .as_u64()
            .unwrap_or_default(),
    })
}

fn log_usage(model: &str, call: &str, body: &serde_json::Value) {
    let u = &body["usage"];
    if u.is_null() {
        return;
    }
    let n = |k: &str| u[k].as_u64();
    let cached = u["prompt_tokens_details"]["cached_tokens"]
        .as_u64()
        .or_else(|| n("prompt_cache_hit_tokens"));
    tracing::info!(
        model,
        prompt = n("prompt_tokens"),
        completion = n("completion_tokens"),
        cached,
        // 排在后面：读日志的脚本按 `model=… prompt=… completion=…` 的次序认这一行
        call,
        "llm usage"
    );
}

/// 引用原文时最多带多少字。到目前见过的诊断没有一条超过它，而这段字会进日志、
/// 告警和文档的错误栏，一个回 HTML 页面的代理不该把整页塞进去。按字符数不按字节，
/// 中文错误信息切在字符中间就成了乱码。
const MAX_ERROR_DETAIL_CHARS: usize = 500;

/// 从错误体里取一句给人看的话。依次试 OpenAI 的 `error.message`、SiliconFlow 那种
/// 顶层 `message`、以及 `error` 直接是一个字符串的写法；都不是就引用原文本身。
/// 「unknown error」只留给 body 真的是空的那种情况——它从前是所有认不出的形状的
/// 归宿，把最有用的那句话吞掉了（#527）。
fn err_detail(body: &serde_json::Value, raw: &str) -> String {
    body["error"]["message"]
        .as_str()
        .or_else(|| body["message"].as_str())
        .or_else(|| body["error"].as_str())
        .map(String::from)
        .or_else(|| {
            let raw = raw.trim();
            (!raw.is_empty()).then(|| raw.chars().take(MAX_ERROR_DETAIL_CHARS).collect())
        })
        .unwrap_or_else(|| "unknown error".to_string())
}

/// 先认参数名和错误码；Azure 可能只给一段消息。笼统的温度无效不足以丢掉调用方的设置。
fn says_temperature_unsupported(body: &serde_json::Value, raw: &str) -> bool {
    if let Some(parameter) = body["error"]["param"].as_str() {
        if parameter != "temperature" {
            return false;
        }
        if matches!(
            body["error"]["code"].as_str(),
            Some("unsupported_parameter" | "unsupported_value")
        ) {
            return true;
        }
    }
    let detail = err_detail(body, raw).to_lowercase();
    detail.contains("temperature")
        && (detail.contains("not support") || detail.contains("unsupported"))
}

/// 端点说不说「带工具的请求不收推理强度」。只有措辞可认：Azure 给的 code 是笼统的
/// `invalid_request_error`。两样都得提到——只说工具或只说推理强度的 400 是别的毛病
fn says_tools_refuse_effort(detail: &str) -> bool {
    let d = detail.to_lowercase();
    d.contains("reasoning_effort") && (d.contains("tool") || d.contains("function"))
}

/// 响应体说不说这是余额问题。
///
/// **给 429 用的**：OpenAI 用同一个状态码表示「太快了」和「没钱了」，
/// `error.code` 或 `error.type` 里的 `insufficient_quota` 才是分界。
///
/// 只认这一个标识、不去匹配 message 的自由文本：措辞会改、会本地化，
/// 而 `code` 是接口契约的一部分。认不出来就退回按状态码判，那是安全的一侧
/// （当成限流退避几次，比当成欠费直接放弃温和）。
fn says_out_of_credit(body: &serde_json::Value) -> bool {
    ["code", "type"]
        .iter()
        .filter_map(|k| body["error"][k].as_str())
        .any(|v| v == "insufficient_quota")
}

/// 响应体说不说这是上下文超了。
///
/// **先看结构化的 code，再看措辞。** OpenAI 的 code 是 `context_length_exceeded`，措辞随
/// 版本变；DeepSeek 的 code 只是笼统的 `invalid_request_error`，认的是那句
/// 「This model's maximum context length is 1048576 tokens. However, you requested …」
/// （2026-09-27 实测）。code 在 `err_detail` 只留 message 之前读，不然就丢了
fn says_context_too_long(body: &serde_json::Value, detail: &str) -> bool {
    let says = [
        body.pointer("/error/code"),
        body.pointer("/error/type"),
        body.get("code"),
    ]
    .into_iter()
    .flatten()
    .filter_map(|v| v.as_str())
    .any(|code| code == "context_length_exceeded")
        || context_wording(detail);
    // 账目说 messages 装得下、超的是我们自己要的 completion：那不是对话太长，是上限要按
    // 窗口剩下的来（`stated_completion_ceiling`），重试就能过（#973 评审的后续）
    says && completion_overflows(detail).is_none()
}

/// 拒绝里的账目：窗口 W，我们发的 messages 占了 N、completion 要了 M。OpenAI、DeepSeek 和
/// vLLM 一家的写法："maximum context length is W tokens. However, you requested T tokens
/// (N in the messages, M in the completion)"。读不全就是 None——别的写法分不出哪部分超了
fn overflow_ledger(detail: &str) -> Option<(u32, u32, u32)> {
    let lower = detail.to_ascii_lowercase();
    let number_before = |marker: &str| -> Option<u32> {
        let (before, _) = lower.split_once(marker)?;
        let word = before
            .trim_end()
            .rsplit(|c: char| c.is_whitespace() || c == '(')
            .next()?;
        number_with_separators(word)
    };
    Some((
        stated_context_window(detail)?,
        number_before(" in the messages")?,
        number_before(" in the completion")?,
    ))
}

/// 超的是 completion 时，窗口给回答留下的余地；messages 本身就装不下（余地不到
/// `MIN_CONTEXT_WINDOW_TOKENS`，一段像样的回答都放不进）就是 None，那才是对话太长。
/// 从前这种拒绝把窗口本身当上限重试，N + W 照样超，重试必然再挨一次
fn completion_overflows(detail: &str) -> Option<u32> {
    let (window, messages, completion) = overflow_ledger(detail)?;
    let room = window.checked_sub(messages)?;
    (room >= MIN_CONTEXT_WINDOW_TOKENS && room < completion).then_some(room)
}

/// 各家说「超长」的话。只收实测过或文档写明的：OpenAI 与 DeepSeek 的 "maximum context
/// length"、Anthropic 的 "prompt is too long"、LM Studio 的 "exceeds the available context"
fn context_wording(detail: &str) -> bool {
    let detail = detail.to_ascii_lowercase();
    [
        "maximum context length",
        "context window",
        "too many tokens",
        "prompt is too long",
        "exceeds the available context",
    ]
    .iter()
    .any(|wording| detail.contains(wording))
}

/// 拒绝里报出的窗口有多大（token）。
///
/// **只认紧跟着「窗口」的那个数。** 同一句话里还有我们发了多少 token、模型的版本号、
/// 补全上限，学错一个就把历史裁没了；数字后面还得跟着 tokens 这个词
fn stated_context_window(detail: &str) -> Option<u32> {
    let lower = detail.to_ascii_lowercase();
    for marker in ["maximum context length", "context window"] {
        let Some((_, rest)) = lower.split_once(marker) else {
            continue;
        };
        let rest = rest.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '='));
        let rest = rest
            .strip_prefix("is ")
            .or_else(|| rest.strip_prefix("of "))
            .unwrap_or(rest);
        let mut words = rest.split_whitespace();
        let Some(number) = words.next().and_then(number_with_separators) else {
            continue;
        };
        if number >= MIN_CONTEXT_WINDOW_TOKENS
            && words
                .next()
                .is_some_and(|s| s.trim_end_matches(['.', ',', ';', ':']) == "tokens")
        {
            return Some(number);
        }
    }
    None
}

/// The ceiling the endpoint says it has, read out of the 400 it refused us with (#891).
///
/// `MAX_COMPLETION_TOKENS` is deliberately above the largest completion this
/// path has ever measured, so that it can never become a reasoning cap. A model
/// whose own completion limit sits below that number rejects the request
/// outright instead of clamping it, and every chunk fails: gpt-4o-mini caps at
/// 16,384 and answers `max_tokens is too large: 65536`.
///
/// Reading the number back is free-text matching, which `says_out_of_credit`
/// deliberately avoids, and the reason it is acceptable here is that there is no
/// structured carrier for the limit and the failure is one-directional: a
/// message that parses to `None` leaves the caller with exactly the error it
/// gets today, and a number can only ever lower a ceiling, never raise one.
///
/// The wording differs per vendor, so the rule is about shape, not phrase: a
/// candidate is a number the message itself calls tokens (`16384 completion
/// tokens`, `32768 tokens`), written with or without thousands separators. Numbers
/// the message does not call tokens are not limits: the `2024` in
/// `gpt-4o-mini-2024-07-18`, a status code, a request id. Of the candidates,
/// those at or above what we sent are the echo of our own request ("whereas you
/// provided 65536"); the largest of the rest is taken, and nothing below 1,024 is,
/// because no completion limit is that small and a stray small number would turn a
/// refusal into a silently cut reply. A context-window refusal belongs to history
/// recovery; treating its window as an output ceiling repeats the oversized prompt.
/// The one exception is a refusal whose own ledger says the messages fit and the
/// completion did not: the ceiling is then what the window leaves for the answer
/// (`completion_overflows`), and the retry at that number goes through.
fn stated_completion_ceiling(detail: &str, sent: u32) -> Option<u32> {
    if let Some(room) = completion_overflows(detail) {
        return (room < sent).then_some(room);
    }
    if context_wording(detail)
        || (!detail.contains("max_tokens") && !detail.contains("max_completion_tokens"))
    {
        return None;
    }
    let words: Vec<&str> = detail
        .split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '"' | '\''))
        .filter(|w| !w.is_empty())
        .collect();
    let mut best = None;
    for (i, word) in words.iter().enumerate() {
        let Some(n) = number_with_separators(word) else {
            continue;
        };
        // 数字之后可以隔一个修饰词（completion / output / new）再到 tokens
        let says_tokens = words[i + 1..].iter().take(2).any(|w| {
            w.trim_matches(|c: char| !c.is_ascii_alphabetic())
                .eq_ignore_ascii_case("tokens")
                || w.trim_matches(|c: char| !c.is_ascii_alphabetic())
                    .eq_ignore_ascii_case("token")
        });
        if says_tokens && n >= 1024 && n < sent {
            best = Some(best.map_or(n, |b: u32| b.max(n)));
        }
    }
    best
}

/// `16384`、`16,384`、`16384.`：去掉千分位逗号和收尾标点后的整数；别的不是数
fn number_with_separators(word: &str) -> Option<u32> {
    let trimmed = word.trim_end_matches(['.', ',', ';', ':']);
    if trimmed.is_empty() || !trimmed.chars().all(|c| c.is_ascii_digit() || c == ',') {
        return None;
    }
    if !trimmed.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return None;
    }
    trimmed.replace(',', "").parse().ok()
}

#[cfg(test)]
mod tests {
    /// 账目说 messages 装得下、超的是 completion：不是对话太长，按窗口剩下的余地重试；
    /// messages 本身装不下（或余地不到 1,024）才是上下文拒绝
    #[test]
    fn a_completion_overflow_is_a_ceiling_to_lower_and_not_a_context_refusal() {
        let fits = "This model's maximum context length is 8192 tokens. However, you requested 69536 tokens (4000 in the messages, 65536 in the completion). Please reduce the length of the messages or completion.";
        for body in [
            json!({"error":{"message":fits,"type":"invalid_request_error","code":"invalid_request_error"}}),
            json!({"error":{"message":fits,"code":"context_length_exceeded"}}),
        ] {
            let err = failure("LLM", reqwest::StatusCode::BAD_REQUEST, None, &body, "");
            assert!(context_too_long(&err).is_none(), "{err:#}");
            assert!(rejected(&err).is_some(), "{err:#}");
        }
        assert_eq!(
            stated_completion_ceiling(fits, MAX_COMPLETION_TOKENS),
            Some(4_192)
        );
        assert_eq!(
            stated_completion_ceiling(fits, 4_000),
            None,
            "a ceiling is only ever lowered"
        );
        for raw in [
            "This model's maximum context length is 8192 tokens. However, you requested 74536 tokens (9000 in the messages, 65536 in the completion).",
            "This model's maximum context length is 8192 tokens. However, you requested 73036 tokens (7500 in the messages, 65536 in the completion).",
        ] {
            let err = failure("LLM", reqwest::StatusCode::BAD_REQUEST, None, &json!({}), raw);
            let refusal = context_too_long(&err).expect("the messages do not fit");
            assert_eq!(refusal.window, Some(8192));
            assert_eq!(stated_completion_ceiling(raw, MAX_COMPLETION_TOKENS), None);
        }
    }

    /// 整条路：小窗口模型拒了我们 65,536 的 max_tokens，重试按窗口剩下的余地要，过了
    #[tokio::test]
    async fn a_completion_overflow_is_retried_at_what_the_window_leaves() {
        let refusal = r#"{"error":{"message":"This model's maximum context length is 8192 tokens. However, you requested 65736 tokens (200 in the messages, 65536 in the completion). Please reduce the length of the messages or completion.","type":"invalid_request_error","param":null,"code":"invalid_request_error"}}"#;
        let answer = [
            r#"data: {"choices":[{"delta":{"content":"{\"e\":[]}"}}]}"#,
            r#"data: {"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            "data: [DONE]",
            "",
        ]
        .join("\n\n");
        let (addr, server, requests) = two_http_responses(
            ("400 Bad Request", "application/json", refusal),
            ("200 OK", "text/event-stream", &answer),
        )
        .await;
        let reply = client_at(addr)
            .chat_at_streaming(
                &[ChatMessage {
                    role: "user".into(),
                    content: "hi".into(),
                }],
                Some(0.0),
            )
            .await
            .unwrap();
        server.await.unwrap();
        let sent = requests.await.unwrap();
        assert_eq!(sent.len(), 2, "the refusal is retried, not surfaced");
        assert_eq!(sent_max_tokens(&sent[0]), json!(MAX_COMPLETION_TOKENS));
        assert_eq!(
            sent_max_tokens(&sent[1]),
            json!(7_992),
            "8192 minus the 200 the messages take"
        );
        assert_eq!(reply.text, r#"{"e":[]}"#);
    }

    #[test]
    fn context_refusals_keep_the_code_and_only_learn_a_stated_window() {
        // DeepSeek 的原话（2026-09-27 实测，deepseek-chat）：code 只是 invalid_request_error
        let deepseek = json!({"error":{"message":"This model's maximum context length is 1048576 tokens. However, you requested 1200006 tokens (1200005 in the messages, 1 in the completion). Please reduce the length of the messages or completion. (request_id: 3c27dcba)","type":"invalid_request_error","param":null,"code":"invalid_request_error"}});
        for (body, raw, window, budget) in [
            (json!({"error":{"code":"context_length_exceeded","message":"Request rejected"}}), "", None, 32_000),
            (deepseek, "", Some(1_048_576), 32_000),
            (json!({}), "Maximum context length is 16,384 tokens. You requested 24000 tokens for model v2026.", Some(16_384), 8_192),
            (json!({}), "The context window is 8192 tokens", Some(8192), 4_096),
            (json!({}), "The context window is 3000 tokens", Some(3000), 2_000),
            (json!({}), "maximum context length is 512 tokens", None, 32_000),
            (json!({}), "too many tokens: 123456", None, 32_000),
            (json!({}), "Prompt is too long", None, 32_000),
            (json!({}), "request (105140 tokens) exceeds the available context", None, 32_000),
        ] {
            let err = failure("LLM", reqwest::StatusCode::BAD_REQUEST, None, &body, raw).context("wrapped");
            assert_eq!(context_too_long(&err).expect("context refusal").window, window);
            assert!(rejected(&err).is_none());
            assert!(transient(&err).is_none());
            assert!(
                err.root_cause().to_string().starts_with("LLM request failed (400 Bad Request): the prompt exceeds the model's context window: "),
                "{err:#}"
            );
            let client = LlmClient::new("http://unused", None, "m");
            client.remember_context_window(&err);
            assert_eq!(client.clone().history_char_budget(), budget, "{raw}");
        }
        for raw in [
            "tools are unsupported",
            "max_tokens is too large: 16384 completion tokens",
            "Invalid temperature",
        ] {
            let err = failure(
                "LLM",
                reqwest::StatusCode::BAD_REQUEST,
                None,
                &json!({}),
                raw,
            );
            assert!(context_too_long(&err).is_none());
            assert!(rejected(&err).is_some());
        }
    }

    #[test]
    fn a_400_about_tools_and_reasoning_effort_is_recognised_and_others_are_not() {
        assert!(super::says_tools_refuse_effort(
            "Function tools with reasoning_effort are not supported for gpt-x in /v1/chat/completions. Please use /v1/responses instead."
        ));
        assert!(!super::says_tools_refuse_effort(
            "Unsupported value: 'reasoning_effort' does not support 'minimal'"
        ));
        assert!(!super::says_tools_refuse_effort(
            "Invalid 'tools[0].function.name'"
        ));
    }

    #[tokio::test]
    async fn a_tool_request_refused_for_its_reasoning_effort_retries_with_none_and_remembers() {
        use wiremock::matchers::{body_partial_json, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let ok = serde_json::json!({ "choices": [{ "message": { "role": "assistant", "content": "pong" }, "finish_reason": "stop" }] });
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({ "reasoning_effort": "none" }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(ok.clone()))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::body_string_contains("\"tools\""))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({ "error": {
                "message": "Function tools with reasoning_effort are not supported for gpt-x in /v1/chat/completions.",
                "type": "invalid_request_error" } })))
            .with_priority(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(ok))
            .with_priority(3)
            .mount(&server)
            .await;
        let client =
            LlmClient::new(&server.uri(), None, "m").with_reasoning_effort(Some("low".into()));
        let tool = serde_json::json!([{ "type": "function", "function": { "name": "ping", "parameters": { "type": "object", "properties": {} } } }]);
        let ask = [serde_json::json!({ "role": "user", "content": "ping" })];
        assert_eq!(
            client
                .chat_tools(&ask, &tool)
                .await
                .unwrap()
                .content
                .as_deref(),
            Some("pong")
        );
        assert_eq!(
            client
                .clone()
                .chat_tools(&ask, &tool)
                .await
                .unwrap()
                .content
                .as_deref(),
            Some("pong")
        );
        let plain = [ChatMessage {
            role: "user".into(),
            content: "hi".into(),
        }];
        client.chat(&plain).await.unwrap();
        let sent: Vec<serde_json::Value> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect();
        let efforts: Vec<_> = sent
            .iter()
            .map(|b| (b.get("tools").is_some(), b["reasoning_effort"].clone()))
            .collect();
        assert_eq!(
            efforts,
            [
                (true, serde_json::json!("low")),  // refused once
                (true, serde_json::json!("none")), // retried
                (true, serde_json::json!("none")), // remembered, also by a clone
                (false, serde_json::json!("low")), // a call without tools keeps the setting
            ]
        );
    }

    #[tokio::test]
    async fn a_deployment_that_refuses_none_too_is_not_sent_none_again() {
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({ "error": {
                "message": "Function tools with reasoning_effort are not supported for gpt-x." } })))
            .mount(&server)
            .await;
        let client =
            LlmClient::new(&server.uri(), None, "m").with_reasoning_effort(Some("low".into()));
        let tool = serde_json::json!([{ "type": "function", "function": { "name": "ping" } }]);
        let ask = [serde_json::json!({ "role": "user", "content": "x" })];
        assert!(client.chat_tools(&ask, &tool).await.is_err());
        let sent: Vec<serde_json::Value> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect();
        assert_eq!(
            sent.iter()
                .map(|b| b["reasoning_effort"].clone())
                .collect::<Vec<_>>(),
            ["low", "none"]
        );
        assert_eq!(
            client.tools_body(&ask, Some(&tool), None, false)["reasoning_effort"],
            "low",
            "the flag is cleared"
        );
    }

    #[tokio::test]
    async fn an_unrelated_400_on_the_retry_keeps_none() {
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({ "error": {
                "message": "Function tools with reasoning_effort are not supported for gpt-x." } })))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(400).set_body_json(serde_json::json!({ "error": {
                "message": "This model's maximum context length is 8192 tokens." } })),
            )
            .mount(&server)
            .await;
        let client =
            LlmClient::new(&server.uri(), None, "m").with_reasoning_effort(Some("low".into()));
        let tool = serde_json::json!([{ "type": "function", "function": { "name": "ping" } }]);
        let ask = [serde_json::json!({ "role": "user", "content": "x" })];
        assert!(client.chat_tools(&ask, &tool).await.is_err());
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
        assert_eq!(
            client.tools_body(&ask, Some(&tool), None, false)["reasoning_effort"],
            "none",
            "the flag is kept"
        );
    }

    #[tokio::test]
    async fn another_400_on_a_tool_request_is_not_retried() {
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_json(
                serde_json::json!({ "error": { "message": "Invalid 'tools[0].function.name'" } }),
            ))
            .mount(&server)
            .await;
        let client = LlmClient::new(&server.uri(), None, "m");
        let tool = serde_json::json!([{ "type": "function", "function": { "name": "bad name" } }]);
        assert!(client
            .chat_tools(
                &[serde_json::json!({ "role": "user", "content": "x" })],
                &tool
            )
            .await
            .is_err());
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[test]
    fn reasoning_effort_rides_in_every_chat_body_only_when_set() {
        let plain = LlmClient::new("http://x", None, "m");
        let body = plain.tools_body(&[], None, None, false);
        assert!(body.get("reasoning_effort").is_none());
        let eager =
            LlmClient::new("http://x", None, "m").with_reasoning_effort(Some("minimal".into()));
        let body = eager.tools_body(&[], None, None, true);
        assert_eq!(body["reasoning_effort"], "minimal");
        let blank = LlmClient::new("http://x", None, "m").with_reasoning_effort(Some("  ".into()));
        assert!(blank
            .tools_body(&[], None, None, false)
            .get("reasoning_effort")
            .is_none());
    }

    use super::*;

    #[test]
    fn a_call_is_labelled_by_the_first_sentence_of_its_system_message() {
        let m = |role: &str, content: &str| ChatMessage {
            role: role.into(),
            content: content.into(),
        };
        assert_eq!(
            call_label(&[
                m(
                    "system",
                    "You read one passage of a document and write down what it states, in the passage's own words. Output one JSON object."
                ),
                m("user", "Passage: ..."),
            ]),
            "You_read_one_passage_of_a_document_and_write_down_what_it_st"
        );
        assert_eq!(call_label(&[m("user", "hello")]), "-");
        assert!(!call_label(&[m("system", "Say \"ok\" now")]).contains('"'));
    }
    use tokio::io::AsyncWriteExt;

    fn client_at(addr: std::net::SocketAddr) -> LlmClient {
        LlmClient::new(&format!("http://{addr}"), None, "m")
    }

    fn no_tools() -> serde_json::Value {
        serde_json::json!([])
    }

    /// 把请求整个读完：头读到空行，正文按 Content-Length。
    ///
    /// **必须先读再答。** 收到的数据还没读就关连接，Windows 会发 RST，客户端那边
    /// 已经到手的响应连同错误一起变成「连接被中止」（os error 10053）——这组测试
    /// 在 Linux 上绿、在 Windows 上红，就是这个原因
    async fn read_request(socket: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let header_end = loop {
            let n = socket.read(&mut chunk).await.unwrap();
            if n == 0 {
                return String::from_utf8_lossy(&buf).into_owned();
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
        let want: usize = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0);
        while buf.len() - header_end < want {
            let n = socket.read(&mut chunk).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    /// 一个只答一次的 HTTP 服务：读完请求，把这份响应原样写回去，关掉。
    /// 用裸 socket 而不是 mock 库，是因为要造的正是「不像模型 API 的回答」——
    /// 纯文本、不完整、什么都行。返回的句柄要 await：它跑完才说明响应真的发出去了
    async fn an_http_response(
        status: &str,
        content_type: &str,
        body: &str,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let status = status.to_string();
        let content_type = content_type.to_string();
        let body = body.to_string();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_request(&mut socket).await;
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        });
        (addr, server)
    }

    /// 同上，另外把**请求**原样交回来：要断言的是我们发出去了什么
    /// （`max_tokens` 有没有真的写进请求体），不是端点答了什么。
    async fn an_http_response_capturing(
        status: &str,
        content_type: &str,
        body: &str,
    ) -> (
        std::net::SocketAddr,
        tokio::task::JoinHandle<()>,
        tokio::sync::oneshot::Receiver<String>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let status = status.to_string();
        let content_type = content_type.to_string();
        let body = body.to_string();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            let _ = tx.send(request);
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        });
        (addr, server, rx)
    }

    // Two answers in order, both requests captured: the retry is only observable
    // as a second request, so one-shot servers cannot see it.
    async fn two_http_responses(
        first: (&str, &str, &str),
        second: (&str, &str, &str),
    ) -> (
        std::net::SocketAddr,
        tokio::task::JoinHandle<()>,
        tokio::sync::oneshot::Receiver<Vec<String>>,
    ) {
        http_responses(&[first, second]).await
    }

    // As many answers in order as given, every request captured
    async fn http_responses(
        answers: &[(&str, &str, &str)],
    ) -> (
        std::net::SocketAddr,
        tokio::task::JoinHandle<()>,
        tokio::sync::oneshot::Receiver<Vec<String>>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let answers: Vec<(String, String, String)> = answers
            .iter()
            .map(|(status, content_type, body)| {
                (
                    status.to_string(),
                    content_type.to_string(),
                    body.to_string(),
                )
            })
            .collect();
        let server = tokio::spawn(async move {
            let mut seen = Vec::new();
            for (status, content_type, body) in answers {
                let (mut socket, _) = listener.accept().await.unwrap();
                seen.push(read_request(&mut socket).await);
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.shutdown().await.unwrap();
            }
            let _ = tx.send(seen);
        });
        (addr, server, rx)
    }

    fn sent_max_tokens(request: &str) -> serde_json::Value {
        let body: serde_json::Value =
            serde_json::from_str(request.split_once("\r\n\r\n").expect("请求该有 body").1)
                .expect("请求体是 JSON");
        body["max_tokens"].clone()
    }

    // HTTP 分块可以断在 UTF-8 字符中间，与 SSE 帧边界无关。
    async fn bytewise_sse(body: &str) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body = body.as_bytes().to_vec();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket).await;
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").await.unwrap();
            for byte in body {
                socket
                    .write_all(&[b'1', b'\r', b'\n', byte, b'\r', b'\n'])
                    .await
                    .unwrap();
            }
            socket.write_all(b"0\r\n\r\n").await.unwrap();
            socket.shutdown().await.unwrap();
        });
        (addr, server)
    }

    fn unicode_sse() -> String {
        format!(
            ": keep-alive\ndata: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({
                "choices": [{"delta": {"content": "你好🦀", "tool_calls": [{
                    "index": 0, "id": "call_1", "function": {
                        "name": "search", "arguments": "{\"city\":\"杭州\"}"
                    }
                }]}}]
            }),
            json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
            json!({"choices": [], "usage": {"prompt_tokens": 7, "completion_tokens": 3}}),
        )
    }

    fn sse_with_line_endings(body: &str, endings: &[&str]) -> String {
        body.split_inclusive('\n')
            .enumerate()
            .map(|(i, line)| match line.strip_suffix('\n') {
                Some(line) => format!("{line}{}", endings[i % endings.len()]),
                None => line.to_string(),
            })
            .collect()
    }

    const SSE_LINE_ENDINGS: &[&[&str]] = &[&["\n"], &["\r\n"], &["\r"], &["\r\n", "\n", "\r"]];

    #[test]
    fn sse_line_endings_preserve_frames_at_every_chunk_boundary() {
        for endings in SSE_LINE_ENDINGS {
            let body = sse_with_line_endings(": 心跳\ndata: first\n\ndata: second\n\n", endings);
            for split in 0..=body.len() {
                let mut buffer = SseBuffer::default();
                let mut frames = Vec::new();
                for chunk in [&body.as_bytes()[..split], &body.as_bytes()[split..]] {
                    buffer.push(chunk);
                    while let Some(frame) = buffer.next_frame() {
                        frames.push(frame);
                    }
                }
                assert_eq!(
                    frames,
                    [": 心跳\ndata: first", "data: second"],
                    "line endings {endings:?}, split at byte {split}"
                );
            }
        }
    }

    #[tokio::test]
    async fn bytewise_utf8_and_sse_line_endings_survive_collected_streaming() {
        for endings in SSE_LINE_ENDINGS {
            let (addr, server) =
                bytewise_sse(&sse_with_line_endings(&unicode_sse(), endings)).await;
            let answer = client_at(addr)
                .chat_at_streaming(&[], None)
                .await
                .unwrap_or_else(|error| panic!("line endings {endings:?}: {error}"));
            server.await.unwrap();
            assert_eq!(answer.text, "你好🦀", "{endings:?}");
            assert_eq!(answer.finish_reason.as_deref(), Some("tool_calls"));
            assert_eq!(
                answer.usage,
                Some(Usage {
                    prompt_tokens: 7,
                    completion_tokens: 3
                })
            );
        }
    }

    #[tokio::test]
    async fn bytewise_utf8_and_sse_line_endings_survive_raw_streaming() {
        use futures_util::TryStreamExt;
        for endings in SSE_LINE_ENDINGS {
            let (addr, server) =
                bytewise_sse(&sse_with_line_endings(&unicode_sse(), endings)).await;
            let stream = client_at(addr).chat_stream_raw(&[]).await.unwrap();
            let answer: Vec<String> = stream
                .try_collect()
                .await
                .unwrap_or_else(|error| panic!("line endings {endings:?}: {error}"));
            server.await.unwrap();
            assert_eq!(answer.concat(), "你好🦀", "{endings:?}");
        }
    }

    #[tokio::test]
    async fn bytewise_utf8_and_sse_line_endings_survive_tool_streaming() {
        use futures_util::TryStreamExt;
        for endings in SSE_LINE_ENDINGS {
            let (addr, server) =
                bytewise_sse(&sse_with_line_endings(&unicode_sse(), endings)).await;
            let stream = client_at(addr)
                .chat_tools_stream_with(&[], None, None)
                .await
                .unwrap();
            let items: Vec<ToolStreamItem> = stream
                .try_collect()
                .await
                .unwrap_or_else(|error| panic!("line endings {endings:?}: {error}"));
            server.await.unwrap();
            let [ToolStreamItem::Delta(delta), ToolStreamItem::Turn(turn)] = items.as_slice()
            else {
                panic!("expected a delta and completed turn: {items:?}");
            };
            assert_eq!(delta, "你好🦀", "{endings:?}");
            assert_eq!(turn.content.as_deref(), Some("你好🦀"));
            assert_eq!(turn.finish_reason.as_deref(), Some("tool_calls"));
            let [call] = turn.tool_calls.as_slice() else {
                panic!("expected one tool call: {:?}", turn.tool_calls);
            };
            assert_eq!(call.id, "call_1");
            assert_eq!(call.name, "search");
            assert_eq!(call.arguments, r#"{"city":"杭州"}"#);
        }
    }

    #[tokio::test]
    async fn raw_and_tool_streams_deliver_deltas_before_eof_with_cr_line_endings() {
        use futures_util::TryStreamExt;
        for ending in ["\r\n", "\r"] {
            for reader in ["raw", "tools"] {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let (release, wait) = tokio::sync::oneshot::channel();
                let server = tokio::spawn(async move {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    read_request(&mut socket).await;
                    let delta = format!(
                        "data: {}{ending}{ending}",
                        json!({"choices": [{"delta": {"content": "hello"}}]})
                    );
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{delta}\r\n",
                        delta.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    // The peer cannot close until the client observes the delta.
                    let _ = wait.await;
                    let done = format!("data: [DONE]{ending}{ending}");
                    let tail = format!("{:x}\r\n{done}\r\n0\r\n\r\n", done.len());
                    socket.write_all(tail.as_bytes()).await.unwrap();
                    socket.shutdown().await.unwrap();
                });
                let client = client_at(addr);
                match reader {
                    "raw" => {
                        let stream = client.chat_stream_raw(&[]).await.unwrap();
                        futures_util::pin_mut!(stream);
                        let first = tokio::time::timeout(Duration::from_secs(2), stream.try_next())
                            .await
                            .expect("raw delta must arrive before EOF")
                            .unwrap();
                        assert_eq!(first.as_deref(), Some("hello"));
                        release.send(()).unwrap();
                        assert!(stream.try_next().await.unwrap().is_none());
                    }
                    _ => {
                        let stream = client
                            .chat_tools_stream_with(&[], None, None)
                            .await
                            .unwrap();
                        futures_util::pin_mut!(stream);
                        let first = tokio::time::timeout(Duration::from_secs(2), stream.try_next())
                            .await
                            .expect("tool delta must arrive before EOF")
                            .unwrap();
                        assert!(
                            matches!(first, Some(ToolStreamItem::Delta(text)) if text == "hello")
                        );
                        release.send(()).unwrap();
                        assert!(matches!(
                            stream.try_next().await.unwrap(),
                            Some(ToolStreamItem::Turn(_))
                        ));
                        assert!(stream.try_next().await.unwrap().is_none());
                    }
                }
                server.await.unwrap();
            }
        }
    }

    async fn an_http_error(body: &str) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        an_http_response("502 Bad Gateway", "text/plain", body).await
    }

    /// 声称 body 有 100 字节、只发 1 个就挂断：读 body 会半路失败
    async fn an_incomplete_http_error() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_request(&mut socket).await;
            socket
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 100\r\nConnection: close\r\n\r\nx")
                .await
                .unwrap();
            socket.shutdown().await.unwrap();
        });
        (addr, server)
    }

    /// 错误里带着端点那句话，且没被判成 Unreachable
    async fn assert_diagnosis<T>(
        result: anyhow::Result<T>,
        diagnosis: &str,
        server: tokio::task::JoinHandle<()>,
    ) {
        server.await.unwrap();
        let error = match result {
            Ok(_) => panic!("the endpoint returned an error response"),
            Err(error) => error,
        };
        assert!(!is_unreachable(&error));
        assert!(error.to_string().contains(diagnosis), "{error:#}");
    }

    #[tokio::test]
    async fn an_interruption_counts_characters_in_all_three_readers() {
        use futures_util::TryStreamExt;
        let sse = format!(
            "data: {}\n\n",
            json!({ "choices": [{"delta": {"content": "你好🦀"}}] })
        );
        for endings in SSE_LINE_ENDINGS {
            let sse = sse_with_line_endings(&sse, endings);
            for reader in ["collected", "raw", "tools"] {
                let (addr, server) = an_http_response("200 OK", "text/event-stream", &sse).await;
                let client = client_at(addr);
                let error = match reader {
                    "collected" => client.chat_at_streaming(&[], None).await.unwrap_err(),
                    "raw" => client
                        .chat_stream_raw(&[])
                        .await
                        .unwrap()
                        .try_collect::<Vec<_>>()
                        .await
                        .unwrap_err(),
                    _ => client
                        .chat_tools_stream_with(&[], None, None)
                        .await
                        .unwrap()
                        .try_collect::<Vec<_>>()
                        .await
                        .unwrap_err(),
                };
                server.await.unwrap();
                assert_eq!(
                    error.downcast_ref::<Interrupted>().unwrap().got,
                    3,
                    "{reader}, line endings {endings:?}"
                );
            }
        }
    }

    fn content_frame(text: &str) -> String {
        format!(
            "data: {}\n\n",
            json!({"choices": [{"delta": {"content": text}}]})
        )
    }

    async fn streamed_reply(sse: &str) -> Reply {
        let (addr, server) = an_http_response("200 OK", "text/event-stream", sse).await;
        let user = ChatMessage {
            role: "user".into(),
            content: "hi".into(),
        };
        let reply = client_at(addr)
            .chat_at_streaming(&[user], Some(0.0))
            .await
            .unwrap();
        server.await.unwrap();
        reply
    }

    /// 复读的回复按截断收下（#1301）：这条流没有收尾，没有护栏就是「流断在半路」
    #[tokio::test]
    async fn a_reply_that_keeps_repeating_comes_back_cut() {
        let row = r#"[null,"a","is on","b",null,{},null,null],"#;
        let sse =
            content_frame(r#"{"e":[["a","thing",true]],"s":["#) + &content_frame(row).repeat(200);
        let reply = streamed_reply(&sse).await;
        assert!(reply.repeating);
        assert!(!reply.hit_token_ceiling(), "the endpoint never said length");
        assert!(
            reply.text.len() < row.len() * 20,
            "read {} bytes past the loop",
            reply.text.len()
        );
    }

    /// 引文里一条 200 个点的目录引导线不是复读：周期是一个点，不是一整行
    #[tokio::test]
    async fn a_quoted_dot_leader_comes_back_whole() {
        let sse = content_frame(r#"{"e":[["Introduction","section",true]],"s":[["Introduction "#)
            + &content_frame(&".".repeat(200))
            + &content_frame(r#" 3","Introduction","is on page",null,"3",{},null,null]],"n":[]}"#)
            + "data: [DONE]\n\n";
        let reply = streamed_reply(&sse).await;
        assert!(!reply.repeating);
        assert!(reply.text.ends_with(r#""n":[]}"#), "{}", reply.text);
    }

    #[tokio::test]
    async fn a_raw_stream_cut_before_its_finish_is_an_error() {
        use futures_util::TryStreamExt;
        let sse = format!(
            "data: {}\n\n",
            json!({
                "choices": [{"delta": {"content": "partial answer"}}]
            })
        );
        let (addr, server) = an_http_response("200 OK", "text/event-stream", &sse).await;
        let stream = client_at(addr).chat_stream_raw(&[]).await.unwrap();
        let error = stream.try_collect::<Vec<_>>().await.unwrap_err();
        server.await.unwrap();
        assert!(error.downcast_ref::<Interrupted>().is_some(), "{error:#}");
    }

    #[tokio::test]
    async fn a_tool_stream_cut_before_its_finish_is_an_error() {
        use futures_util::TryStreamExt;
        let sse = format!(
            "data: {}\n\n",
            json!({
                "choices": [{"delta": {"tool_calls": [{
                    "index": 0, "id": "call_1", "function": {
                        "name": "lookup", "arguments": "{\"name\":"
                    }
                }]}}]
            })
        );
        let (addr, server) = an_http_response("200 OK", "text/event-stream", &sse).await;
        let stream = client_at(addr)
            .chat_tools_stream_with(&[], None, None)
            .await
            .unwrap();
        let error = stream.try_collect::<Vec<_>>().await.unwrap_err();
        server.await.unwrap();
        assert!(error.downcast_ref::<Interrupted>().is_some(), "{error:#}");
    }

    #[tokio::test]
    async fn tool_turns_preserve_finish_reasons_in_both_transports() {
        use futures_util::TryStreamExt;
        for reason in [
            None,
            Some("stop"),
            Some("length"),
            Some("tool_calls"),
            Some("content_filter"),
            Some("vendor_specific"),
        ] {
            let body = json!({"choices":[{"message":{"content":"answer"},"finish_reason":reason}]})
                .to_string();
            let (addr, server) = an_http_response("200 OK", "application/json", &body).await;
            let turn = client_at(addr)
                .chat_tools_with(&[], None, None)
                .await
                .unwrap();
            server.await.unwrap();
            assert_eq!(turn.finish_reason.as_deref(), reason);
            let frame = json!({"choices":[{"delta":{"content":"answer"},"finish_reason":reason}]});
            let sse = format!("data: {frame}\n\ndata: [DONE]\n\n");
            let (addr, server) = an_http_response("200 OK", "text/event-stream", &sse).await;
            let stream = client_at(addr)
                .chat_tools_stream_with(&[], None, None)
                .await
                .unwrap();
            let items: Vec<ToolStreamItem> = stream.try_collect().await.unwrap();
            server.await.unwrap();
            let Some(ToolStreamItem::Turn(turn)) = items.last() else {
                panic!("missing turn")
            };
            assert_eq!(turn.finish_reason.as_deref(), reason);
        }
    }

    #[tokio::test]
    async fn tool_turns_preserve_reasoning_for_continuation_without_showing_it() {
        for reasoning in [Some("先查找🦀"), Some(""), None] {
            let body = json!({"choices":[{"message":{
                "content":"Searching now",
                "reasoning_content":reasoning,
                "tool_calls":[{"id":"call_1","type":"function","function":{"name":"search","arguments":"{}"}}]
            },"finish_reason":"tool_calls"}]}).to_string();
            let (addr, server) = an_http_response("200 OK", "application/json", &body).await;
            let turn = client_at(addr)
                .chat_tools_with(&[], None, None)
                .await
                .unwrap();
            server.await.unwrap();
            let message = turn.to_message();
            assert_eq!(turn.content.as_deref(), Some("Searching now"));
            assert_eq!(message["content"], "Searching now");
            assert_eq!(
                message.get("reasoning_content"),
                reasoning.map(|s| json!(s)).as_ref()
            );
            assert_eq!(message["tool_calls"][0]["id"], "call_1");
        }
    }

    #[tokio::test]
    async fn streamed_tool_turns_join_reasoning_across_frames_and_utf8_chunks() {
        use futures_util::TryStreamExt;
        let frames = [
            json!({"choices":[{"delta":{"reasoning_content":"先查找"}}]}),
            json!({"choices":[{"delta":{"reasoning_content":"🦀"}}]}),
            json!({"choices":[{"delta":{
                "content":"Searching now",
                "tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"search","arguments":"{}"}}]
            },"finish_reason":"tool_calls"}]}),
        ];
        let sse = frames
            .iter()
            .map(|frame| format!("data: {frame}\n\n"))
            .collect::<String>()
            + "data: [DONE]\n\n";
        let (addr, server) = bytewise_sse(&sse).await;
        let items: Vec<ToolStreamItem> = client_at(addr)
            .chat_tools_stream_with(&[], None, None)
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        server.await.unwrap();
        let [ToolStreamItem::Delta(delta), ToolStreamItem::Turn(turn)] = items.as_slice() else {
            panic!("expected only the visible content delta and completed turn: {items:?}");
        };
        assert_eq!(delta, "Searching now");
        assert_eq!(turn.content.as_deref(), Some("Searching now"));
        let message = turn.to_message();
        assert_eq!(message["reasoning_content"], "先查找🦀");
        assert_eq!(message["tool_calls"][0]["id"], "call_1");
    }

    #[tokio::test]
    async fn either_finish_signal_completes_raw_and_tool_streams() {
        use futures_util::TryStreamExt;
        for ending in [
            "data: [DONE]\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        ] {
            let sse = format!(
                "data: {}\n\n{ending}",
                json!({
                    "choices": [{"delta": {"content": "whole answer"}}]
                })
            );
            let (addr, server) = an_http_response("200 OK", "text/event-stream", &sse).await;
            let stream = client_at(addr).chat_stream_raw(&[]).await.unwrap();
            let chunks: Vec<String> = stream.try_collect().await.unwrap();
            server.await.unwrap();
            assert_eq!(chunks.concat(), "whole answer");
            let (addr, server) = an_http_response("200 OK", "text/event-stream", &sse).await;
            let stream = client_at(addr)
                .chat_tools_stream_with(&[], None, None)
                .await
                .unwrap();
            let items: Vec<ToolStreamItem> = stream.try_collect().await.unwrap();
            server.await.unwrap();
            let Some(ToolStreamItem::Turn(turn)) = items.last() else {
                panic!("missing completed turn")
            };
            assert_eq!(turn.content.as_deref(), Some("whole answer"));
        }
    }

    /// 流式的一次问答收成整段：只要 `delta.content`，推理的增量不进返回值，
    /// 用量那一帧不当内容，没有一帧是错（端点开了流却什么都没发）
    #[tokio::test]
    async fn a_streamed_answer_arrives_whole_without_its_reasoning() {
        let sse = [
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking hard\"}}]}",
            "data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"e\\\":[\"}}]}",
            "data: {\"choices\":[{\"delta\":{\"content\":\"]}\"}}]}",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":9000}}",
            "data: [DONE]",
            "",
        ]
        .join(
            "

",
        );
        let (addr, server) = an_http_response("200 OK", "text/event-stream", &sse).await;
        let answer = client_at(addr)
            .chat_at_streaming(
                &[ChatMessage {
                    role: "user".into(),
                    content: "hi".into(),
                }],
                Some(0.0),
            )
            .await
            .unwrap();
        server.await.unwrap();
        assert_eq!(answer.text, "{\"e\":[]}", "只收 content 的增量，拼成整段");

        // 开了流却一帧都没发：那不是空答案，那是没答
        // 末帧不跟空行：尾巴不能丢
        let tail = "data: {\"choices\":[{\"delta\":{\"content\":\"head\"}}]}

data: {\"choices\":[{\"delta\":{\"content\":\"tail\"},\"finish_reason\":\"stop\"}]}";
        let (addr, server) = an_http_response("200 OK", "text/event-stream", tail).await;
        let answer = client_at(addr)
            .chat_at_streaming(
                &[ChatMessage {
                    role: "user".into(),
                    content: "hi".into(),
                }],
                None,
            )
            .await
            .unwrap();
        server.await.unwrap();
        assert_eq!(answer.text, "headtail", "最后一帧没有空行收尾，也要算进去");
        assert_eq!(
            answer.finish_reason.as_deref(),
            Some("stop"),
            "端点给的收尾原因要带出来"
        );

        // 开口了又半路没了：那不是一个短答案，那是没答完，值得再试一次
        let cut = "data: {\"choices\":[{\"delta\":{\"content\":\"half an ans\"}}]}

";
        let (addr, server) = an_http_response("200 OK", "text/event-stream", cut).await;
        let err = client_at(addr)
            .chat_at_streaming(
                &[ChatMessage {
                    role: "user".into(),
                    content: "hi".into(),
                }],
                None,
            )
            .await
            .expect_err("断在半路该是错误");
        server.await.unwrap();
        assert_eq!(
            crate::transient(&err).map(|(w, _)| w),
            Some("LLM response stream was interrupted"),
            "{err:#}"
        );

        let (addr, server) = an_http_response("200 OK", "text/event-stream", "").await;
        let err = client_at(addr)
            .chat_at_streaming(
                &[ChatMessage {
                    role: "user".into(),
                    content: "hi".into(),
                }],
                None,
            )
            .await
            .expect_err("没有帧该是错误");
        server.await.unwrap();
        assert!(format!("{err:#}").contains("no frames"), "{err:#}");
    }

    /// A model whose ceiling is below ours is retried at its own, not failed (#891).
    ///
    /// The old behaviour was one 400 per chunk and an extraction that produced
    /// nothing, because `MAX_COMPLETION_TOKENS` sits above what gpt-4o-mini will
    /// accept and the endpoint refuses rather than clamps.
    #[tokio::test]
    async fn a_ceiling_the_endpoint_refuses_is_retried_at_the_one_it_states() {
        let refusal = r#"{"error":{"message":"max_tokens is too large: 65536. This model supports at most 16384 completion tokens, whereas you provided 65536.","type":"invalid_request_error","param":"max_tokens"}}"#;
        let answer = [
            r#"data: {"choices":[{"delta":{"content":"{\"e\":[]}"}}]}"#,
            r#"data: {"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            "data: [DONE]",
            "",
        ]
        .join("\n\n");
        let (addr, server, requests) = two_http_responses(
            ("400 Bad Request", "application/json", refusal),
            ("200 OK", "text/event-stream", &answer),
        )
        .await;

        let reply = client_at(addr)
            .chat_at_streaming(
                &[ChatMessage {
                    role: "user".into(),
                    content: "hi".into(),
                }],
                Some(0.0),
            )
            .await
            .unwrap();
        server.await.unwrap();

        let sent = requests.await.unwrap();
        assert_eq!(sent.len(), 2, "the refusal must be retried, not surfaced");
        assert_eq!(
            sent_max_tokens(&sent[0]),
            json!(MAX_COMPLETION_TOKENS),
            "the first attempt still asks for the ceiling that is ours"
        );
        assert_eq!(
            sent_max_tokens(&sent[1]),
            json!(16_384),
            "the retry asks for the ceiling the endpoint stated, not a guess"
        );
        assert_eq!(reply.text, r#"{"e":[]}"#);
    }

    /// The stated ceiling is remembered on the client: the next call, and a clone's
    /// call, start from it, so a process pays the refusal once and not once per chunk.
    #[tokio::test]
    async fn a_stated_ceiling_is_kept_for_the_next_call_and_for_clones() {
        let refusal = r#"{"error":{"message":"max_tokens is too large: 65536. This model supports at most 16,384 completion tokens, whereas you provided 65536.","type":"invalid_request_error","param":"max_tokens"}}"#;
        let answer = [
            r#"data: {"choices":[{"delta":{"content":"ok"}}]}"#,
            r#"data: {"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            "data: [DONE]",
            "",
        ]
        .join("\n\n");
        let (addr, server, requests) = http_responses(&[
            ("400 Bad Request", "application/json", refusal),
            ("200 OK", "text/event-stream", &answer),
            ("200 OK", "text/event-stream", &answer),
            ("200 OK", "text/event-stream", &answer),
        ])
        .await;
        let client = client_at(addr);
        let msgs = [ChatMessage {
            role: "user".into(),
            content: "hi".into(),
        }];
        client.chat_at_streaming(&msgs, None).await.unwrap();
        client.chat_at_streaming(&msgs, None).await.unwrap();
        client
            .clone()
            .with_reasoning_effort(Some("low".into()))
            .chat_at_streaming(&msgs, None)
            .await
            .unwrap();
        server.await.unwrap();
        let sent = requests.await.unwrap();
        assert_eq!(sent.len(), 4);
        assert_eq!(sent_max_tokens(&sent[0]), json!(MAX_COMPLETION_TOKENS));
        assert_eq!(
            sent_max_tokens(&sent[1]),
            json!(16_384),
            "retried at the stated ceiling"
        );
        assert_eq!(
            sent_max_tokens(&sent[2]),
            json!(16_384),
            "the next call starts there"
        );
        assert_eq!(sent_max_tokens(&sent[3]), json!(16_384), "so does a clone");
    }

    fn complete_chat_response(streaming: bool) -> wiremock::ResponseTemplate {
        let response = wiremock::ResponseTemplate::new(200);
        if streaming {
            response.set_body_raw(
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                "text/event-stream",
            )
        } else {
            response.set_body_json(json!({"choices": [{"message": {"content": "ok"}}]}))
        }
    }

    async fn ask_at_zero(client: &LlmClient, streaming: bool) -> anyhow::Result<String> {
        let messages = [ChatMessage {
            role: "user".into(),
            content: "hi".into(),
        }];
        if streaming {
            Ok(client.chat_at_streaming(&messages, Some(0.0)).await?.text)
        } else {
            client.chat_at(&messages, Some(0.0)).await
        }
    }

    #[tokio::test]
    async fn refused_parameters_and_a_lower_ceiling_are_learned_and_shared_with_clones() {
        use wiremock::{matchers::method, Mock, MockServer, Request, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(|request: &Request| {
                let body: serde_json::Value = request.body_json().unwrap();
                if body.get("max_tokens").is_some() {
                    ResponseTemplate::new(400).set_body_json(json!({"error": {
                        "param": "max_tokens", "code": "unsupported_parameter",
                        "message": "Use max_completion_tokens instead."
                    }}))
                } else if body["max_completion_tokens"] != 16_384 {
                    ResponseTemplate::new(400).set_body_json(json!({"error": {
                        "message": "max_completion_tokens must be at most 16384 tokens"
                    }}))
                } else if body.get("temperature").is_some() {
                    ResponseTemplate::new(400).set_body_json(json!({"error": {
                        "param": "temperature", "code": "unsupported_value",
                        "message": "Use the default sampling settings."
                    }}))
                } else {
                    complete_chat_response(true)
                }
            })
            .expect(6)
            .mount(&server)
            .await;
        let client = LlmClient::new(&server.uri(), None, "m");
        let cloned = client.clone();
        for caller in [&client, &client, &cloned] {
            assert_eq!(ask_at_zero(caller, true).await.unwrap(), "ok");
        }
        let sent: Vec<serde_json::Value> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.body_json().unwrap())
            .collect();
        assert_eq!(sent[0]["max_tokens"], MAX_COMPLETION_TOKENS);
        assert_eq!(sent[1]["max_completion_tokens"], MAX_COMPLETION_TOKENS);
        for body in &sent[1..] {
            assert!(body.get("max_tokens").is_none());
        }
        for body in &sent[2..] {
            assert_eq!(body["max_completion_tokens"], 16_384);
        }
        assert_eq!(
            sent.iter()
                .map(|b| b.get("temperature").is_some())
                .collect::<Vec<_>>(),
            [true, true, true, false, false, false]
        );
    }

    #[tokio::test]
    async fn a_refused_temperature_is_learned_across_streaming_calls_and_clones() {
        use wiremock::{matchers::method, Mock, MockServer, Request, ResponseTemplate};
        for refusal in [
            json!({"error": {"param": "temperature", "code": "unsupported_value",
                "message": "Only the default sampling settings are supported."}}),
            json!({"error": {"param": "temperature", "code": "unsupported_parameter",
                "message": "Use the default sampling settings."}}),
            json!({"message": "Unsupported value: 'temperature' does not support 0 with this model. Only the default (1) value is supported."}),
        ] {
            for streaming in [false, true] {
                let server = MockServer::start().await;
                let refusal = refusal.clone();
                Mock::given(method("POST"))
                    .respond_with(move |request: &Request| {
                        let body: serde_json::Value = request.body_json().unwrap();
                        if body.get("temperature").is_some() {
                            ResponseTemplate::new(400).set_body_json(&refusal)
                        } else {
                            complete_chat_response(body["stream"] == true)
                        }
                    })
                    .expect(4)
                    .mount(&server)
                    .await;
                let client = LlmClient::new(&server.uri(), None, "m");
                let cloned = client.clone();
                assert_eq!(ask_at_zero(&client, streaming).await.unwrap(), "ok");
                assert_eq!(ask_at_zero(&cloned, !streaming).await.unwrap(), "ok");
                assert_eq!(ask_at_zero(&client, streaming).await.unwrap(), "ok");
                let temperatures: Vec<bool> = server
                    .received_requests()
                    .await
                    .unwrap()
                    .iter()
                    .map(|r| {
                        r.body_json::<serde_json::Value>()
                            .unwrap()
                            .get("temperature")
                            .is_some()
                    })
                    .collect();
                assert_eq!(temperatures, [true, false, false, false]);
            }
        }
    }

    #[tokio::test]
    async fn each_compatibility_adjustment_is_tried_only_once_per_call() {
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        for (streaming, parameter) in [
            (true, "max_tokens"),
            (true, "temperature"),
            (false, "temperature"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": {
                    "param": parameter, "code": "unsupported_parameter",
                    "message": "Repeated refusal"
                }})))
                // 第三次会拿到 404，让没有次数上限的重试立即暴露。
                .up_to_n_times(2)
                .expect(2)
                .mount(&server)
                .await;
            let client = LlmClient::new(&server.uri(), None, "m");
            let err = ask_at_zero(&client, streaming).await.unwrap_err();
            let refusal = rejected(&err).unwrap();
            assert_eq!(refusal.status, 400);
            assert_eq!(refusal.detail, "Repeated refusal");
            assert_eq!(server.received_requests().await.unwrap().len(), 2);
        }
    }

    /// Only a number the message calls tokens is a ceiling; the rest of the digits in a
    /// refusal are a model name, a status code, or our own request echoed back.
    #[test]
    fn a_stated_ceiling_is_a_number_the_message_calls_tokens() {
        let sent = MAX_COMPLETION_TOKENS;
        assert_eq!(
            stated_completion_ceiling("max_tokens is too large: 65536. This model supports at most 16384 completion tokens, whereas you provided 65536.", sent),
            Some(16_384)
        );
        assert_eq!(
            stated_completion_ceiling("max_tokens is too large: 65,536. This model supports at most 16,384 completion tokens.", sent),
            Some(16_384),
            "thousands separators are part of the number, not a split"
        );
        assert_eq!(
            stated_completion_ceiling(
                "max_tokens is too large for model gpt-4o-mini-2024-07-18",
                sent
            ),
            None,
            "a model name's digits are not a limit"
        );
        assert_eq!(
            stated_completion_ceiling("This model's maximum context length is 32768 tokens. However, you requested 65636 tokens (100 in the messages, 65536 in the completion). Please reduce the length of the messages or max_tokens.", sent),
            Some(32_668),
            "the messages fit, so the ceiling is what the window leaves for the completion"
        );
        assert_eq!(
            stated_completion_ceiling("This model's maximum context length is 32768 tokens. However, you requested 98304 tokens (32768 in the messages, 65536 in the completion).", sent),
            None,
            "the messages alone fill the window: nothing to lower to"
        );
        assert_eq!(
            stated_completion_ceiling(
                "maximum context length is 4096 tokens; request has 12000 tokens",
                sent
            ),
            None,
            "no ledger, so a context window is not a completion ceiling"
        );
        assert_eq!(
            stated_completion_ceiling("max_completion_tokens must be at most 8 tokens", sent),
            None,
            "nothing below 1,024 is a completion limit"
        );
        assert_eq!(
            stated_completion_ceiling("Invalid value for 'temperature': must be <= 2 tokens", sent),
            None,
            "a message that is not about max_tokens is left alone"
        );
    }

    /// A 400 about anything else is still a 400, and is not retried.
    #[tokio::test]
    async fn a_refusal_that_names_no_ceiling_is_not_retried() {
        let refusal = r#"{"error":{"message":"Invalid value for 'temperature': must be <= 2","type":"invalid_request_error","param":"temperature"}}"#;
        let (addr, server, request) =
            an_http_response_capturing("400 Bad Request", "application/json", refusal).await;

        let failed = client_at(addr)
            .chat_at_streaming(
                &[ChatMessage {
                    role: "user".into(),
                    content: "hi".into(),
                }],
                Some(0.0),
            )
            .await;
        server.await.unwrap();
        request.await.unwrap();

        let err = failed.expect_err("an unrelated 400 must reach the caller");
        assert!(err.to_string().contains("temperature"), "{err}");
    }

    /// 上限归我们，被截断这件事说得出来（#760）。
    ///
    /// 两件事一起测，因为它们是同一个毛病的两半：不送 `max_tokens`，答案在哪里
    /// 断由端点的默认值说了算；送了却把 `finish_reason` 丢掉，断了也没人知道为什么。
    #[tokio::test]
    async fn a_token_ceiling_is_ours_and_a_cut_reply_says_so() {
        // `length` = 端点说「我是撞上上限停的」。这样的回复长得和正常收尾一模一样
        let cut = [
            r#"data: {"choices":[{"delta":{"content":"{\"e\":[{\"n\":\"half"}}]}"#,
            r#"data: {"choices":[{"delta":{},"finish_reason":"length"}]}"#,
            "data: [DONE]",
            "",
        ]
        .join(
            "

",
        );
        let (addr, server, request) =
            an_http_response_capturing("200 OK", "text/event-stream", &cut).await;
        let reply = client_at(addr)
            .chat_at_streaming(
                &[ChatMessage {
                    role: "user".into(),
                    content: "hi".into(),
                }],
                Some(0.0),
            )
            .await
            .unwrap();
        server.await.unwrap();

        // 一、请求里真的带了上限，而且是我们那个数
        let sent = request.await.unwrap();
        let body: serde_json::Value =
            serde_json::from_str(sent.split_once("\r\n\r\n").expect("请求该有 body").1)
                .expect("请求体是 JSON");
        assert_eq!(
            body["max_tokens"],
            json!(MAX_COMPLETION_TOKENS),
            "不送这个字段，答案断在哪里就是端点的默认值说了算：{body}"
        );

        // 二、被截断这件事到得了调用方。答案照旧是完整的那半段——半截的回复
        // 仍然有价值，丢的是尾巴不是全部
        assert!(reply.hit_token_ceiling(), "{:?}", reply.finish_reason);
        assert_eq!(reply.finish_reason.as_deref(), Some("length"));
        assert!(reply.text.starts_with(r#"{"e":["#), "{}", reply.text);

        // 正常收尾不是截断：两者都让流正常结束，只有原因分得开
        let whole =
            "data: {\"choices\":[{\"delta\":{\"content\":\"{}\"},\"finish_reason\":\"stop\"}]}

data: [DONE]

";
        let (addr, server) = an_http_response("200 OK", "text/event-stream", whole).await;
        let reply = client_at(addr)
            .chat_at_streaming(
                &[ChatMessage {
                    role: "user".into(),
                    content: "hi".into(),
                }],
                None,
            )
            .await
            .unwrap();
        server.await.unwrap();
        assert!(!reply.hit_token_ceiling(), "stop 不是截断");
    }

    /// 会自己好的与不会自己好的分开：网关那几个是 [`Unavailable`]，密钥错那类照旧
    /// 是 [`Rejected`]，欠费与限流各归各位。调用方据此决定「等一会儿再来」还是「这块废了」
    #[tokio::test]
    async fn a_gateway_failure_is_transient_and_a_bad_key_is_not() {
        for status in [
            "502 Bad Gateway",
            "503 Service Unavailable",
            "504 Gateway Timeout",
            "408 Request Timeout",
        ] {
            let (addr, server) = an_http_response(status, "text/plain", "upstream hiccup").await;
            let err = client_at(addr)
                .chat(&[ChatMessage {
                    role: "user".into(),
                    content: "hi".into(),
                }])
                .await
                .expect_err("非成功状态该是错误");
            server.await.unwrap();
            let hit = crate::unavailable(&err)
                .unwrap_or_else(|| panic!("{status} 该是会自己好的那一类：{err:#}"));
            assert_eq!(hit.status, status[..3].parse::<u16>().unwrap());
            assert!(
                format!("{err:#}").contains("upstream hiccup"),
                "原话要带出来：{err:#}"
            );
        }

        // 请求根本没送到（连不上）：也是会自己好的一类
        let nowhere = ChatMessage {
            role: "user".into(),
            content: "hi".into(),
        };
        let dead = LlmClient::new("http://127.0.0.1:1", None, "m");
        let err = dead.chat(&[nowhere]).await.expect_err("连不上该是错误");
        assert!(crate::is_unreachable(&err), "{err:#}");
        assert_eq!(
            crate::transient(&err).map(|(w, _)| w),
            Some("LLM request could not be sent"),
            "{err:#}"
        );

        // 密钥错、请求不合法：重试一万次还是错，不能混进去
        for status in [
            "401 Unauthorized",
            "400 Bad Request",
            "500 Internal Server Error",
        ] {
            let (addr, server) = an_http_response(status, "text/plain", "no").await;
            let err = client_at(addr)
                .chat(&[ChatMessage {
                    role: "user".into(),
                    content: "hi".into(),
                }])
                .await
                .expect_err("非成功状态该是错误");
            server.await.unwrap();
            assert!(
                crate::unavailable(&err).is_none(),
                "{status} 不该被当成会自己好的：{err:#}"
            );
            assert!(
                crate::rate_limited(&err).is_none(),
                "{status} 不是限流：{err:#}"
            );
        }
    }

    /// #527 的正题：一个回纯文本的 502，五条请求路径（对话、工具对话、两种流式、嵌入）
    /// 都要把那句话原样带出来，而不是报「unknown error」或「连不上」。
    #[tokio::test]
    async fn a_body_that_is_not_json_is_quoted_and_not_called_unreachable() {
        let diagnosis = "proxy says the model context is too long";
        let (addr, server) = an_http_error(diagnosis).await;
        let client = client_at(addr);
        assert_diagnosis(
            client
                .chat(&[ChatMessage {
                    role: "user".into(),
                    content: "hi".into(),
                }])
                .await,
            diagnosis,
            server,
        )
        .await;

        let (addr, server) = an_http_error(diagnosis).await;
        let client = client_at(addr);
        assert_diagnosis(client.chat_tools(&[], &no_tools()).await, diagnosis, server).await;

        let (addr, server) = an_http_error(diagnosis).await;
        let client = client_at(addr);
        assert_diagnosis(
            client.chat_tools_stream(&[], &no_tools()).await,
            diagnosis,
            server,
        )
        .await;

        let (addr, server) = an_http_error(diagnosis).await;
        let client = client_at(addr);
        assert_diagnosis(
            client
                .chat_stream(&[ChatMessage {
                    role: "user".into(),
                    content: "hi".into(),
                }])
                .await,
            diagnosis,
            server,
        )
        .await;

        let (addr, server) = an_http_error(diagnosis).await;
        let client = client_at(addr);
        assert_diagnosis(client.embed(&["hi".to_string()]).await, diagnosis, server).await;
    }

    /// 反面：body 读到一半连接断了，这是传输层的事，仍归 Unreachable——
    /// 别把「引用原文」做过头，把真的连接故障也说成端点的诊断
    #[tokio::test]
    async fn a_body_that_cannot_be_read_stays_unreachable() {
        let (addr, server) = an_incomplete_http_error().await;
        let client = client_at(addr);
        let result = client.chat(&[]).await;
        server.await.unwrap();
        let error = result.expect_err("the body is incomplete");
        assert!(
            is_unreachable(&error),
            "body read error lost its source: {error:#}"
        );
    }

    /// 成功路径原样：状态码先行没有改变成功响应的解析
    #[tokio::test]
    async fn successful_responses_still_parse() {
        let (addr, server) = an_http_response(
            "200 OK",
            "application/json",
            r#"{"choices":[{"message":{"content":"ok"}}]}"#,
        )
        .await;
        let client = client_at(addr);
        let result = client.chat(&[]).await;
        server.await.unwrap();
        assert_eq!(result.unwrap(), "ok");

        let (addr, server) = an_http_response(
            "200 OK",
            "application/json",
            r#"{"choices":[{"message":{"content":"ok"}}]}"#,
        )
        .await;
        let client = client_at(addr);
        let result = client.chat_tools(&[], &no_tools()).await;
        server.await.unwrap();
        assert_eq!(result.unwrap().content.as_deref(), Some("ok"));

        let (addr, server) = an_http_response(
            "200 OK",
            "application/json",
            r#"{"data":[{"embedding":[1.0]}]}"#,
        )
        .await;
        let client = client_at(addr);
        let result = client.embed(&["hi".to_string()]).await;
        server.await.unwrap();
        assert_eq!(result.unwrap(), vec![vec![1.0]]);
    }

    /// #690 的正题：推理模型把思考过程以内联 `<think>` 写进回复正文，
    /// `chat` 只返回标记之后的那半——抽取、裁决、连通性测试都读它。
    /// 思考过程里特意放一对大括号：`json_block` 取"第一个 `{` 到最后一个 `}`"，
    /// 不切掉这里，下游就会卡在思考过程里取错起止。
    #[tokio::test]
    async fn a_reasoning_reply_keeps_only_what_follows_think() {
        let (addr, server) = an_http_response(
            "200 OK",
            "application/json",
            r#"{"choices":[{"message":{"content":"让我想想 {\"a\": 1}。\n</think>{\"facts\": []}"}}]}"#,
        )
        .await;
        let client = client_at(addr);
        let result = client.chat(&[]).await;
        server.await.unwrap();
        assert_eq!(result.unwrap(), r#"{"facts": []}"#);
    }

    /// 反面：没有标记的回复原样返回——非推理模型走这里不受影响
    #[tokio::test]
    async fn a_reply_without_a_think_marker_is_untouched() {
        let (addr, server) = an_http_response(
            "200 OK",
            "application/json",
            r#"{"choices":[{"message":{"content":"{\"facts\": []}"}}]}"#,
        )
        .await;
        let client = client_at(addr);
        let result = client.chat(&[]).await;
        server.await.unwrap();
        assert_eq!(result.unwrap(), r#"{"facts": []}"#);
    }

    /// 取最后一个标记：防着正文里引用它
    #[test]
    fn strip_reasoning_cuts_before_the_last_marker() {
        assert_eq!(
            strip_reasoning("a</think>b</think>c"),
            "c",
            "earlier markers are part of the text, not the split point"
        );
    }

    /// `settings/test` 当场撞见的形状（#690）：`"OK</think>OK"`
    #[test]
    fn strip_reasoning_fixes_the_settings_test_echo() {
        assert_eq!(strip_reasoning("OK</think>OK"), "OK");
    }

    /// `{"error": "…"}` 这种把错误直接写成字符串的端点（LM Studio 就是），从前认不出
    #[test]
    fn an_error_given_as_a_string_is_forwarded() {
        let body = serde_json::json!({ "error": "model is unavailable" });
        assert_eq!(
            err_detail(&body, ""),
            "model is unavailable",
            "a valid error field must not become unknown"
        );
    }

    /// OpenAI 形状照旧
    #[test]
    fn a_body_with_error_message_still_reads_it() {
        let body = serde_json::json!({ "error": { "message": "bad request" } });
        assert_eq!(err_detail(&body, ""), "bad request");
    }

    /// 截断按字符数：501 个「界」截成 500 个，而不是在某个字的字节中间切开
    #[test]
    fn a_long_body_is_truncated() {
        let raw = "界".repeat(MAX_ERROR_DETAIL_CHARS + 1);
        let detail = err_detail(&serde_json::Value::Null, &raw);
        assert_eq!(detail.chars().count(), MAX_ERROR_DETAIL_CHARS);
    }

    /// 真发一次注定失败的请求，拿一个货真价实的 `reqwest::Error`。
    /// 端口 1 上不会有东西监听，而 127.0.0.1 不走代理。
    async fn a_real_transport_error() -> reqwest::Error {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get("http://127.0.0.1:1/")
            .send()
            .await
            .expect_err("端口 1 不该连得上")
    }

    /// **接了连接却一个字节都不回**的服务端。
    ///
    /// 这是生产上真正发生的形态，也是最难发现的一种：TCP 连得上、TLS 握得成、
    /// 请求发得出去，然后没了。连接错误会立刻报，这种不会——没有超时的话
    /// `send().await` 就永远停在那里，而调用它的 worker 槽再也不释放。
    async fn a_server_that_never_answers() -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            // 收下连接就攥着不放。**必须持有 socket**：一 drop 就是 FIN，
            // 那样测的又变成了连接被关闭，不是沉默
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });
        addr
    }

    /// 请求挂住时必须**报错返回**，而不是永远等下去。
    ///
    /// 没有这条守着，回归的样子是：一次灌入死在第 55 块，32 个 worker 槽被
    /// 永久占满，jobs 表里全是 running，而日志和界面上一个字都没有。
    #[tokio::test]
    async fn a_silent_server_ends_in_an_error_not_a_hang() {
        let addr = a_server_that_never_answers().await;
        let client = LlmClient::with_timeouts(
            &format!("http://{addr}"),
            None,
            "m",
            Duration::from_secs(5),
            Duration::from_millis(300),
        );
        let started = tokio::time::Instant::now();
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            client.chat(&[ChatMessage {
                role: "user".into(),
                content: "hi".into(),
            }]),
        )
        .await;

        // 外层 timeout 触发 = 客户端自己没有把它掐掉，正是要修的那个 bug
        let inner = out.expect("客户端没有超时，请求一直挂着");
        assert!(inner.is_err(), "沉默的服务端不该被当成成功");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "read_timeout 没生效：等了 {:?}",
            started.elapsed()
        );
    }

    /// **判定必须穿透 context 层。**
    ///
    /// 这是整条链上最容易悄悄坏掉的一环：调用方每加一句 `.context("抽取失败")`
    /// 就换掉一次错误文本，靠文本匹配的判定当天就废——而症状是告警再也不出现，
    /// 没有任何测试会红，用户也不会来报"我没收到告警"。
    #[tokio::test]
    async fn unreachable_survives_context_layers() {
        let raw = a_real_transport_error().await;
        let err = anyhow::Error::new(Unreachable(raw))
            .context("embedding 失败")
            .context("process_document 失败");
        assert!(is_unreachable(&err));
        // 顺带钉住"文本会变"这件事本身：最外层已经不含端点的任何字样
        assert!(!err.to_string().contains("endpoint"));
    }

    /// 反面：普通错误不该被认成端点问题，否则告警会对任何失败都亮。
    #[tokio::test]
    async fn an_ordinary_failure_is_not_the_endpoint() {
        let e = anyhow::anyhow!("Embedding 响应缺少向量").context("抽取失败");
        assert!(!is_unreachable(&e));
    }

    /// **限流要穿透 context 层被认出来。**
    ///
    /// 与 [`unreachable_survives_context_layers`] 同一个理由，后果更重：认不出来
    /// 就退回「这块废了」，而限流本来一分钟后就过去了。实测一次 1884 块的灌入里
    /// 55/60 篇文档因此整篇失败。
    #[tokio::test]
    async fn a_rate_limit_survives_context_layers() {
        let err = anyhow::Error::new(RateLimited {
            status: 429,
            retry_after: None,
            detail: "TPM limit reached".into(),
        })
        .context("抽取失败")
        .context("process_document 失败");
        let hit = rate_limited(&err).expect("限流没被认出来");
        assert_eq!(hit.status, 429);
        assert!(!err.to_string().contains("rate limiting"));
    }

    /// **没有 `Retry-After` 是常规情况，不是异常。**
    ///
    /// 多数厂商的 429 不带这个头。判定必须只看类型，退避由调用方自己出——
    /// 把 `retry_after.is_some()` 当判据的话，这些厂商一个都识别不了。
    #[tokio::test]
    async fn a_rate_limit_without_retry_after_is_still_a_rate_limit() {
        let err = anyhow::Error::new(RateLimited {
            status: 429,
            retry_after: None,
            detail: "TPM limit reached".into(),
        });
        assert!(rate_limited(&err).is_some());
        assert!(rate_limited(&err).unwrap().retry_after.is_none());
    }

    /// 反面：限流不该被当成端点不可达，两者的处置完全不同。
    #[tokio::test]
    async fn a_rate_limit_is_not_an_unreachable_endpoint() {
        let err = anyhow::Error::new(RateLimited {
            status: 429,
            retry_after: Some(Duration::from_secs(7)),
            detail: "slow down".into(),
        });
        assert!(!is_unreachable(&err));
        assert_eq!(
            rate_limited(&err).unwrap().retry_after,
            Some(Duration::from_secs(7))
        );
    }

    /// **429 不一定是限流。** OpenAI 用同一个状态码表示「太快了」和「没钱了」，
    /// 分界在 `error.code`。只按状态码分类的话，一个没钱的账号会被无限退避
    /// 重试——而重试越久，症状越像「端点慢」，越查不到根上。
    #[test]
    fn a_429_that_says_insufficient_quota_is_a_billing_problem() {
        let body = serde_json::json!({
            "error": { "message": "You exceeded your current quota", "code": "insufficient_quota" }
        });
        let e = failure(
            "LLM",
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            None,
            &body,
            "",
        );
        assert!(out_of_credit(&e).is_some(), "该判成欠费");
        assert!(rate_limited(&e).is_none(), "不该判成限流");
    }

    /// 402 是标准答案，SiliconFlow 用的就是它。
    #[test]
    fn a_402_is_a_billing_problem() {
        let body = serde_json::json!({ "message": "Sorry, your account balance is insufficient" });
        let e = failure(
            "LLM",
            reqwest::StatusCode::PAYMENT_REQUIRED,
            None,
            &body,
            "",
        );
        assert!(out_of_credit(&e).is_some());
    }

    /// 反面：不带那个标识的 429 还是限流，别把会自己好的事判成要人动手。
    #[test]
    fn a_plain_429_is_still_a_rate_limit() {
        let body = serde_json::json!({ "error": { "message": "TPM limit reached" } });
        let e = failure(
            "LLM",
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            None,
            &body,
            "",
        );
        assert!(rate_limited(&e).is_some());
        assert!(out_of_credit(&e).is_none());
    }

    /// 反面：别的 4xx 不是限流。密钥错了重试一万次还是错。
    #[tokio::test]
    async fn an_auth_failure_is_not_a_rate_limit() {
        let e = anyhow::anyhow!("LLM request failed (401 Unauthorized): bad key");
        assert!(rate_limited(&e).is_none());
    }

    /// 端点干干净净地回了 4xx 不算——那说明它就是模型 API，
    /// 只是密钥或模型名不对，该找的人和该做的事都不一样。
    #[tokio::test]
    async fn a_clean_api_error_is_a_different_problem() {
        let e = anyhow::anyhow!("LLM request failed (401 Unauthorized): bad key");
        assert!(!is_unreachable(&e));
    }
    async fn embeddings_from(data: serde_json::Value) -> anyhow::Result<Vec<Vec<f32>>> {
        let body = json!({ "data": data }).to_string();
        let (addr, server) = an_http_response("200 OK", "application/json", &body).await;
        let result = client_at(addr)
            .embed(&["first".into(), "second".into()])
            .await;
        server.await.unwrap();
        result
    }

    /// 写了 index 却取不出数的（`null`、字符串、浮点）按没有索引算。这些形状今天能用，
    /// 按键判断会把它们送进索引分支再报错，于是整批失败
    #[tokio::test]
    async fn an_index_that_is_not_a_number_falls_back_to_position() {
        for data in [
            json!([{"index": null, "embedding": [1.0]}, {"index": null, "embedding": [2.0]}]),
            json!([{"index": "0", "embedding": [1.0]}, {"index": "1", "embedding": [2.0]}]),
            json!([{"index": 0.5, "embedding": [1.0]}, {"index": 1.5, "embedding": [2.0]}]),
        ] {
            let out = embeddings_from(data.clone())
                .await
                .unwrap_or_else(|e| panic!("{data} 该按位置配对，却报错：{e}"));
            assert_eq!(out, vec![vec![1.0], vec![2.0]], "{data}");
        }
    }

    #[tokio::test]
    async fn indexed_embeddings_follow_the_input_order() {
        let out = embeddings_from(json!([
            {"index": 1, "embedding": [2.0, 20.0]},
            {"index": 0, "embedding": [1.0, 10.0]}
        ]))
        .await
        .unwrap();
        assert_eq!(out, vec![vec![1.0, 10.0], vec![2.0, 20.0]]);
    }

    /// Gemini 的兼容端点只省掉第一条的 `index`（零是默认值）：三条输入回来是
    /// `[{embedding}, {index: 1}, {index: 2}]`。没写索引的那条站在自己的位置上
    #[tokio::test]
    async fn an_item_without_an_index_takes_its_position_beside_indexed_ones() {
        let body = json!({ "data": [
            {"embedding": [1.0]},
            {"index": 1, "embedding": [2.0]},
            {"index": 2, "embedding": [3.0]}
        ]})
        .to_string();
        let (addr, server) = an_http_response("200 OK", "application/json", &body).await;
        let out = client_at(addr)
            .embed(&["one".into(), "two".into(), "three".into()])
            .await
            .unwrap();
        server.await.unwrap();
        assert_eq!(out, vec![vec![1.0], vec![2.0], vec![3.0]]);
    }

    /// 负数取不出 `u64`，和 `null`、字符串一样按位置算——哪怕同一批里别的条目写了索引
    #[tokio::test]
    async fn a_negative_index_falls_back_to_position_beside_indexed_ones() {
        let out = embeddings_from(json!([
            {"index": 0, "embedding": [1.0]}, {"index": -1, "embedding": [2.0]}
        ]))
        .await
        .unwrap();
        assert_eq!(out, vec![vec![1.0], vec![2.0]]);
    }

    #[tokio::test]
    async fn ambiguous_embedding_indices_are_rejected() {
        for data in [
            json!([{"index": 0, "embedding": [1.0]}, {"index": 0, "embedding": [2.0]}]),
            json!([{"index": 0, "embedding": [1.0]}, {"index": 2, "embedding": [2.0]}]),
            json!([{"index": 1, "embedding": [1.0]}, {"embedding": [2.0]}]),
            json!([{"index": 0, "embedding": [1.0]}]),
            json!([{"embedding": [1.0]}, {"embedding": [2.0]}, {"embedding": [3.0]}]),
        ] {
            assert!(
                embeddings_from(data.clone()).await.is_err(),
                "accepted {data}"
            );
        }
    }

    #[tokio::test]
    async fn embeddings_without_indices_keep_positional_compatibility() {
        let out = embeddings_from(json!([
            {"embedding": [1.0, 10.0]}, {"embedding": [2.0, 20.0]}
        ]))
        .await
        .unwrap();
        assert_eq!(out, vec![vec![1.0, 10.0], vec![2.0, 20.0]]);
    }

    /// Gemini 3 的形状：tool_call 不带 `index`，带 `extra_content.google.thought_signature`，
    /// finish_reason 说 `stop`。两种传输都要把 `extra_content` 留住，回灌时原样带回
    #[tokio::test]
    async fn a_tool_call_keeps_its_extra_content_in_both_transports() {
        use futures_util::TryStreamExt;
        let extra = json!({"google": {"thought_signature": "Eq0CCqoC"}});
        let call = json!({
            "id": "call_170866", "type": "function",
            "function": {"name": "search_kb", "arguments": "{\"query\":\"lore\"}"},
            "extra_content": extra
        });
        let body = json!({"choices":[{"message":{"role":"assistant","tool_calls":[call]},"finish_reason":"stop"}]})
            .to_string();
        let (addr, server) = an_http_response("200 OK", "application/json", &body).await;
        let turn = client_at(addr)
            .chat_tools_with(&[], None, None)
            .await
            .unwrap();
        server.await.unwrap();
        assert_eq!(turn.tool_calls[0].extra_content, Some(extra.clone()));
        assert_eq!(turn.to_message()["tool_calls"][0]["extra_content"], extra);

        let frame =
            json!({"choices":[{"delta":{"role":"assistant","tool_calls":[call]},"index":0}]});
        let done =
            json!({"choices":[{"delta":{"role":"assistant"},"finish_reason":"stop","index":0}]});
        let sse = format!("data: {frame}\n\ndata: {done}\n\ndata: [DONE]\n\n");
        let (addr, server) = an_http_response("200 OK", "text/event-stream", &sse).await;
        let stream = client_at(addr)
            .chat_tools_stream_with(&[], None, None)
            .await
            .unwrap();
        let items: Vec<ToolStreamItem> = stream.try_collect().await.unwrap();
        server.await.unwrap();
        let [ToolStreamItem::Turn(turn)] = items.as_slice() else {
            panic!("expected one completed turn: {items:?}");
        };
        assert_eq!(turn.tool_calls[0].extra_content, Some(extra.clone()));
        assert_eq!(turn.to_message()["tool_calls"][0]["extra_content"], extra);
    }

    /// 没有 `extra_content`、或它不是对象的调用，回灌时也不长出这个键
    #[tokio::test]
    async fn a_tool_call_without_extra_content_echoes_none() {
        for call in [
            json!({"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{}"}}),
            json!({"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{}"}, "extra_content": null}),
            json!({"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{}"}, "extra_content": "sig"}),
        ] {
            let body = json!({"choices":[{"message":{"role":"assistant","tool_calls":[call]},"finish_reason":"tool_calls"}]})
                .to_string();
            let (addr, server) = an_http_response("200 OK", "application/json", &body).await;
            let turn = client_at(addr)
                .chat_tools_with(&[], None, None)
                .await
                .unwrap();
            server.await.unwrap();
            assert_eq!(turn.tool_calls[0].extra_content, None, "{call}");
            assert!(
                turn.to_message()["tool_calls"][0]
                    .get("extra_content")
                    .is_none(),
                "{call}"
            );
        }
    }

    /// Gemini 的并行调用：一块一个，块上没有 `index`，各带自己的 `id`。两个调用，
    /// 名字和参数各归各
    #[tokio::test]
    async fn parallel_tool_calls_without_an_index_stay_separate() {
        use futures_util::TryStreamExt;
        let first = json!({"choices":[{"delta":{"role":"assistant","tool_calls":[{
            "function":{"arguments":"{\"name\":\"lore\"}","name":"find_entities"},
            "id":"call_266956","type":"function"}]},"index":0}]});
        let second = json!({"choices":[{"delta":{"role":"assistant","tool_calls":[{
            "function":{"arguments":"{\"query\":\"what's next\"}","name":"search_chunks"},
            "id":"call_266959","type":"function"}]},"index":0}]});
        let done =
            json!({"choices":[{"delta":{"role":"assistant"},"finish_reason":"stop","index":0}]});
        let sse = format!("data: {first}\n\ndata: {second}\n\ndata: {done}\n\ndata: [DONE]\n\n");
        let (addr, server) = an_http_response("200 OK", "text/event-stream", &sse).await;
        let stream = client_at(addr)
            .chat_tools_stream_with(&[], None, None)
            .await
            .unwrap();
        let items: Vec<ToolStreamItem> = stream.try_collect().await.unwrap();
        server.await.unwrap();
        let [ToolStreamItem::Turn(turn)] = items.as_slice() else {
            panic!("expected one completed turn: {items:?}");
        };
        let calls: Vec<(&str, &str, &str)> = turn
            .tool_calls
            .iter()
            .map(|c| (c.id.as_str(), c.name.as_str(), c.arguments.as_str()))
            .collect();
        assert_eq!(
            calls,
            vec![
                ("call_266956", "find_entities", "{\"name\":\"lore\"}"),
                (
                    "call_266959",
                    "search_chunks",
                    "{\"query\":\"what's next\"}"
                ),
            ]
        );
    }

    /// 没有 `index` 也没有 `id` 的增量是上一个调用的续篇：参数碎片接在后面
    #[tokio::test]
    async fn an_unindexed_delta_without_an_id_continues_the_last_call() {
        use futures_util::TryStreamExt;
        let head = json!({"choices":[{"delta":{"tool_calls":[{
            "id":"call_1","function":{"name":"lookup","arguments":"{\"name\":"}}]}}]});
        let tail = json!({"choices":[{"delta":{"tool_calls":[{
            "function":{"arguments":"\"Acme\"}"}}]}}]});
        let done = json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]});
        let sse = format!("data: {head}\n\ndata: {tail}\n\ndata: {done}\n\ndata: [DONE]\n\n");
        let (addr, server) = an_http_response("200 OK", "text/event-stream", &sse).await;
        let stream = client_at(addr)
            .chat_tools_stream_with(&[], None, None)
            .await
            .unwrap();
        let items: Vec<ToolStreamItem> = stream.try_collect().await.unwrap();
        server.await.unwrap();
        let [ToolStreamItem::Turn(turn)] = items.as_slice() else {
            panic!("expected one completed turn: {items:?}");
        };
        assert_eq!(turn.tool_calls.len(), 1);
        assert_eq!(turn.tool_calls[0].arguments, "{\"name\":\"Acme\"}");
    }

    /// 每一类模型调用失败各有一个固定的标签，指标按它分桶；其余落到 `other`。
    #[tokio::test]
    async fn each_model_failure_maps_to_its_class_label() {
        let failures = [
            anyhow::Error::new(RateLimited {
                status: 429,
                retry_after: None,
                detail: "slow down".into(),
            }),
            anyhow::Error::new(OutOfCredit {
                status: 402,
                detail: "balance is empty".into(),
            }),
            anyhow::Error::new(Unavailable {
                status: 503,
                retry_after: None,
                detail: "bad gateway".into(),
            }),
            anyhow::Error::new(Unreachable(a_real_transport_error().await)),
            anyhow::Error::new(ContextTooLong {
                status: 400,
                reason: "400 Bad Request".into(),
                detail: "too many tokens".into(),
                window: None,
            }),
            anyhow::Error::new(Rejected {
                kind: "LLM".into(),
                status: 401,
                reason: "401 Unauthorized".into(),
                detail: "bad key".into(),
            }),
            anyhow::Error::new(Interrupted { got: 12 }),
            anyhow::anyhow!("boom"),
        ];

        let labels: Vec<&str> = failures.iter().map(error_class).collect();

        assert_eq!(
            labels,
            vec![
                "rate_limited",
                "out_of_credit",
                "unavailable",
                "unreachable",
                "context_too_long",
                "rejected",
                "transient",
                "other",
            ]
        );
    }

    #[tokio::test]
    async fn a_successful_chat_reports_ok_and_its_token_counts_to_the_observer() {
        let reply = r#"{"choices":[{"message":{"content":"hello"}}],"usage":{"prompt_tokens":11,"completion_tokens":7}}"#;
        let (addr, _server) = an_http_response("200 OK", "application/json", reply).await;
        let records = std::sync::Arc::new(std::sync::Mutex::new(Vec::<CallRecord>::new()));
        let sink = records.clone();
        let client = client_at(addr).with_observer(std::sync::Arc::new(move |record| {
            sink.lock().unwrap().push(record.clone())
        }));
        let messages = [ChatMessage {
            role: "user".into(),
            content: "hi".into(),
        }];

        client.chat_at(&messages, None).await.unwrap();

        let reported: Vec<CallRecord> = records
            .lock()
            .unwrap()
            .iter()
            .map(|record| CallRecord {
                duration: Duration::ZERO,
                ..record.clone()
            })
            .collect();
        assert_eq!(
            reported,
            [CallRecord {
                model: client.model.clone(),
                task: call_label(&messages),
                duration: Duration::ZERO,
                outcome: "ok",
                usage: Some(Usage {
                    prompt_tokens: 11,
                    completion_tokens: 7
                }),
            }]
        );
    }

    #[tokio::test]
    async fn a_successful_tool_call_reports_ok_and_its_token_counts_to_the_observer() {
        let reply = r#"{"choices":[{"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":7}}"#;
        let (addr, _server) = an_http_response("200 OK", "application/json", reply).await;
        let records = std::sync::Arc::new(std::sync::Mutex::new(Vec::<CallRecord>::new()));
        let sink = records.clone();
        let client = client_at(addr).with_observer(std::sync::Arc::new(move |record| {
            sink.lock().unwrap().push(record.clone())
        }));

        client.chat_tools_with(&[], None, None).await.unwrap();

        let reported: Vec<CallRecord> = records
            .lock()
            .unwrap()
            .iter()
            .map(|record| CallRecord {
                duration: Duration::ZERO,
                ..record.clone()
            })
            .collect();
        assert_eq!(
            reported,
            [CallRecord {
                model: client.model.clone(),
                task: "tools".to_string(),
                duration: Duration::ZERO,
                outcome: "ok",
                usage: Some(Usage {
                    prompt_tokens: 11,
                    completion_tokens: 7
                }),
            }]
        );
    }

    #[tokio::test]
    async fn a_successful_embed_reports_ok_and_its_prompt_tokens_to_the_observer() {
        let reply = r#"{"data":[{"index":0,"embedding":[0.5,0.25]}],"usage":{"prompt_tokens":5,"total_tokens":5}}"#;
        let (addr, _server) = an_http_response("200 OK", "application/json", reply).await;
        let records = std::sync::Arc::new(std::sync::Mutex::new(Vec::<CallRecord>::new()));
        let sink = records.clone();
        let client = client_at(addr).with_observer(std::sync::Arc::new(move |record| {
            sink.lock().unwrap().push(record.clone())
        }));

        client.embed(&["hi".to_string()]).await.unwrap();

        let reported: Vec<CallRecord> = records
            .lock()
            .unwrap()
            .iter()
            .map(|record| CallRecord {
                duration: Duration::ZERO,
                ..record.clone()
            })
            .collect();
        assert_eq!(
            reported,
            [CallRecord {
                model: client.model.clone(),
                task: "embed".to_string(),
                duration: Duration::ZERO,
                outcome: "ok",
                usage: Some(Usage {
                    prompt_tokens: 5,
                    completion_tokens: 0
                }),
            }]
        );
    }

    #[tokio::test]
    async fn a_rate_limited_chat_reports_rate_limited_and_no_tokens_to_the_observer() {
        let (addr, _server) =
            an_http_response("429 Too Many Requests", "text/plain", "slow down").await;
        let records = std::sync::Arc::new(std::sync::Mutex::new(Vec::<CallRecord>::new()));
        let sink = records.clone();
        let client = client_at(addr).with_observer(std::sync::Arc::new(move |record| {
            sink.lock().unwrap().push(record.clone())
        }));
        let messages = [ChatMessage {
            role: "user".into(),
            content: "hi".into(),
        }];

        let outcome = client.chat_at(&messages, None).await;

        assert!(outcome.is_err());
        let reported: Vec<CallRecord> = records
            .lock()
            .unwrap()
            .iter()
            .map(|record| CallRecord {
                duration: Duration::ZERO,
                ..record.clone()
            })
            .collect();
        assert_eq!(
            reported,
            [CallRecord {
                model: client.model.clone(),
                task: call_label(&messages),
                duration: Duration::ZERO,
                outcome: "rate_limited",
                usage: None,
            }]
        );
    }

    #[tokio::test]
    async fn a_successful_streamed_chat_reports_ok_and_its_token_counts_to_the_observer() {
        let sse = content_frame("hello")
            + "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7}}\n\ndata: [DONE]\n\n";
        let (addr, _server) = an_http_response("200 OK", "text/event-stream", &sse).await;
        let records = std::sync::Arc::new(std::sync::Mutex::new(Vec::<CallRecord>::new()));
        let sink = records.clone();
        let client = client_at(addr).with_observer(std::sync::Arc::new(move |record| {
            sink.lock().unwrap().push(record.clone())
        }));
        let messages = [ChatMessage {
            role: "user".into(),
            content: "hi".into(),
        }];

        client.chat_at_streaming(&messages, None).await.unwrap();

        let reported: Vec<CallRecord> = records
            .lock()
            .unwrap()
            .iter()
            .map(|record| CallRecord {
                duration: Duration::ZERO,
                ..record.clone()
            })
            .collect();
        assert_eq!(
            reported,
            [CallRecord {
                model: client.model.clone(),
                task: call_label(&messages),
                duration: Duration::ZERO,
                outcome: "ok",
                usage: Some(Usage {
                    prompt_tokens: 11,
                    completion_tokens: 7
                }),
            }]
        );
    }

    #[tokio::test]
    async fn a_drained_tool_stream_reports_ok_and_its_token_counts_once_it_ends() {
        let sse = content_frame("hello")
            + "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7}}\n\ndata: [DONE]\n\n";
        let (addr, _server) = an_http_response("200 OK", "text/event-stream", &sse).await;
        let records = std::sync::Arc::new(std::sync::Mutex::new(Vec::<CallRecord>::new()));
        let sink = records.clone();
        let client = client_at(addr).with_observer(std::sync::Arc::new(move |record| {
            sink.lock().unwrap().push(record.clone())
        }));

        let stream = client
            .chat_tools_stream_with(&[], None, None)
            .await
            .unwrap();
        assert_eq!(records.lock().unwrap().len(), 0);
        futures_util::pin_mut!(stream);
        while let Some(item) = stream.next().await {
            item.unwrap();
        }

        let reported: Vec<CallRecord> = records
            .lock()
            .unwrap()
            .iter()
            .map(|record| CallRecord {
                duration: Duration::ZERO,
                ..record.clone()
            })
            .collect();
        assert_eq!(
            reported,
            [CallRecord {
                model: client.model.clone(),
                task: "tools".to_string(),
                duration: Duration::ZERO,
                outcome: "ok",
                usage: Some(Usage {
                    prompt_tokens: 11,
                    completion_tokens: 7
                }),
            }]
        );
    }

    #[tokio::test]
    async fn a_tool_stream_cut_short_reports_its_error_class_and_no_tokens() {
        let sse = content_frame("partial");
        let (addr, _server) = an_http_response("200 OK", "text/event-stream", &sse).await;
        let records = std::sync::Arc::new(std::sync::Mutex::new(Vec::<CallRecord>::new()));
        let sink = records.clone();
        let client = client_at(addr).with_observer(std::sync::Arc::new(move |record| {
            sink.lock().unwrap().push(record.clone())
        }));

        let stream = client
            .chat_tools_stream_with(&[], None, None)
            .await
            .unwrap();
        futures_util::pin_mut!(stream);
        let mut failure = None;
        while let Some(item) = stream.next().await {
            if let Err(error) = item {
                failure = Some(error);
            }
        }

        let failure = failure.expect("the cut stream yields an error");
        let reported: Vec<CallRecord> = records
            .lock()
            .unwrap()
            .iter()
            .map(|record| CallRecord {
                duration: Duration::ZERO,
                ..record.clone()
            })
            .collect();
        assert_eq!(
            reported,
            [CallRecord {
                model: client.model.clone(),
                task: "tools".to_string(),
                duration: Duration::ZERO,
                outcome: error_class(&failure),
                usage: None,
            }]
        );
    }

    #[tokio::test]
    async fn a_rate_limited_tool_stream_reports_rate_limited_before_any_stream() {
        let (addr, _server) =
            an_http_response("429 Too Many Requests", "text/plain", "slow down").await;
        let records = std::sync::Arc::new(std::sync::Mutex::new(Vec::<CallRecord>::new()));
        let sink = records.clone();
        let client = client_at(addr).with_observer(std::sync::Arc::new(move |record| {
            sink.lock().unwrap().push(record.clone())
        }));

        let outcome = client.chat_tools_stream_with(&[], None, None).await;

        assert!(outcome.is_err());
        let reported: Vec<CallRecord> = records
            .lock()
            .unwrap()
            .iter()
            .map(|record| CallRecord {
                duration: Duration::ZERO,
                ..record.clone()
            })
            .collect();
        assert_eq!(
            reported,
            [CallRecord {
                model: client.model.clone(),
                task: "tools".to_string(),
                duration: Duration::ZERO,
                outcome: "rate_limited",
                usage: None,
            }]
        );
    }
}
