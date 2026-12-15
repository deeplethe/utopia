//! 来源同步任务：url（网页抓取）/ rss（订阅，pubDate → doc_time）/
//! github_issues / gitlab_issues / jira_issues（工单，更新时刻 → doc_time，正文里带状态变更史）/
//! s3（对象存储，LastModified → doc_time）。
//! 全部走 sha256 去重（重复内容静默跳过），新文档进标准摄入管道（process_document）。
//! folder 是纯容器（上传入内），api 是推送型——两者无拉取语义。

use crate::state::AppState;
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use utopia_core::models::SourceKind;
use utopia_core::models::{Role, Source};
use utopia_core::AppError;
use uuid::Uuid;

#[cfg(test)]
#[path = "source_checkpoint_tests.rs"]
mod source_checkpoint_tests;

#[cfg(test)]
#[path = "timestamp_checkpoint_tests.rs"]
mod timestamp_checkpoint_tests;

/// 单次同步的新文档上限（防超长 feed/URL 列表拖垮任务）
const MAX_NEW_PER_SYNC: usize = 200;
const MAX_FEED_BYTES: usize = 4 * 1024 * 1024;
const RSS_MAX_INFLIGHT: i64 = 25;
const RSS_HYDRATION_ATTEMPTS: i32 = 5;

/// 抓取用的 User-Agent。reqwest 默认一个都不发，而维基百科明确拒绝匿名请求
/// （403），Cloudflare 前置的站点也普遍如此——URL 与 RSS 两类来源因此对一大批
/// 真实网站直接失效。自报家门也是爬虫礼节：站方能认出我们、能联系到我们。
pub(crate) const UA: &str = concat!(
    "Utopia/",
    env!("CARGO_PKG_VERSION"),
    " (+https://utopia.bi; self-hosted knowledge platform)"
);

/// 单次同步的产出统计（Moved/Unchanged 不计）。
#[derive(Debug, Default, Clone, Copy)]
pub struct SyncStats {
    pub created: usize,
    pub updated: usize,
    pub discovered: usize,
    pub queued_for_content: usize,
    pub content_terminal: usize,
    /// 这一轮因为触顶而没走完，`since` 不能前进（#1212 / ADR 0072 的 Custom）
    ///
    /// 上一条成功那一轮的 `started_at` 是下一次的下界；本轮要是记 `ok`，下界就跨过了
    /// 这批还没读到的条目，之后每一轮都够不着它们。这里标出来，`sync_source` 据此把
    /// 游标留在原处，本轮的 created / updated 照旧记进审计。
    pub incomplete: bool,
    /// 这一轮读到的位置（GitHub / Jira 的更新时刻，ADR 0072）
    pub checkpoint: Option<DateTime<Utc>>,
}

#[derive(Debug)]
struct RssObservation {
    key: String,
    title: String,
    article_url: Option<String>,
    summary: String,
    embedded_html: Option<String>,
    doc_time: Option<DateTime<Utc>>,
    has_usable_source: bool,
}

impl SyncStats {
    fn absorb(&mut self, action: IngestAction) {
        match action {
            IngestAction::Created => self.created += 1,
            IngestAction::Updated => self.updated += 1,
            _ => {}
        }
    }
    fn total(&self) -> usize {
        self.created + self.updated
    }
}

/// 工单来源：进度是 `sources.sync_checkpoint` 里的时刻，与本轮的成功一起提交（0072）。
/// 三处要问这一句，写成一处，加第四个工单来源时不会漏掉其中一处
fn reads_by_timestamp(kind: SourceKind) -> bool {
    matches!(
        kind,
        SourceKind::GithubIssues | SourceKind::GitlabIssues | SourceKind::JiraIssues
    )
}

pub async fn sync_source(state: &AppState, source_id: Uuid) -> anyhow::Result<SyncStats> {
    let source = utopia_store::sources::get(&state.pool, source_id).await?;
    let kind = SourceKind::parse(&source.kind);
    // #1212 / ADR 0072：下界取自**这个来源自己的游标**。
    //
    // - 工单来源（GitHub / Jira）：游标是消费到的更新时刻，且那一刻的整组都读完了。
    // - custom：游标是**这一轮整条响应走完时**推进到的时刻（见下面 `round_started_at`）。
    //
    // **游标是源自己的一列，不是从跑次推出来的。** 早先的下界取自「上一条 `ok` 跑次的
    // `started_at`」——那说的是「上一轮什么时候开始」，不是「上一轮读到哪」；一轮没读完
    // 的时候，两者不是一回事，而下界一旦越过没读到的条目，之后每一轮都够不着它们。
    //
    // 游标存在源上，于是它能被**一次性清空**（ADR 0072 的 Recovery 一节）：老来源的
    // 游标是 NULL，它们从头再来一遍，靠文档、版本与处理任务的去重，未变的内容不会
    // 变成新版本。
    let since = match kind {
        Some(kind) if kind == SourceKind::Custom || reads_by_timestamp(kind) => {
            utopia_store::sources::sync_checkpoint(&state.pool, source_id).await?
        }
        _ => None,
    };
    // **这一轮开始的时刻。** custom 的游标推进到这里，而不是推进到「现在」：
    // 运行期间到达的改动必须留在下一轮的窗口里（ADR 0072 的 Custom 一节
    // 「preserving the existing protection for changes during the run」）。
    let round_started_at = Utc::now();
    utopia_store::sources::mark_running(&state.pool, source_id).await?;
    let run_id = utopia_store::sources::start_run(&state.pool, source_id).await?;
    state.emit_source(source.kb_id);

    // 按枚举穷举：加一种来源就得在这里决定它怎么同步，编译器不放过漏掉的那一支
    let outcome = match kind {
        Some(SourceKind::Url) => sync_urls(state, &source).await,
        Some(SourceKind::Rss) => sync_rss(state, &source).await,
        Some(SourceKind::Custom) => sync_custom(state, &source, since).await,
        Some(SourceKind::GithubIssues) => sync_github_issues(state, &source, since).await,
        Some(SourceKind::GithubRepo) => sync_github_repo(state, &source).await,
        Some(SourceKind::GitlabRepo) => sync_gitlab_repo(state, &source).await,
        Some(SourceKind::GitlabIssues) => sync_gitlab_issues(state, &source, since).await,
        Some(SourceKind::JiraIssues) => sync_jira_issues(state, &source, since).await,
        Some(SourceKind::S3 | SourceKind::AzureBlob | SourceKind::Gcs) => {
            sync_object_storage(state, &source).await
        }
        Some(SourceKind::Webdav) => sync_webdav(state, &source).await,
        Some(SourceKind::Notion) => sync_notion(state, &source).await,
        Some(SourceKind::GoogleDrive) => sync_google_drive(state, &source).await,
        // 被动容器：folder / api / memory / upload 没有拉取语义
        Some(
            SourceKind::Folder
            | SourceKind::Api
            | SourceKind::Statements
            | SourceKind::Memory
            | SourceKind::Upload,
        ) => Ok(SyncStats::default()),
        None => Err(anyhow::anyhow!("unknown source kind `{}`", source.kind)),
    };

    // 没走完这一轮：游标留在原处，但这一轮已经做成的部分照旧记进审计
    // （ADR 0072 的「Keep the committed counts visible for incomplete runs」）。
    // run 写 `failed` 而不是 `ok`：游标只在这一轮整条响应都走完时才前进，
    // 所以这一轮没走完，下一轮就从原处接着读。
    if let Ok(stats) = &outcome {
        if stats.incomplete {
            let err = format!(
                "changed {MAX_NEW_PER_SYNC} items and stopped with more behind; \
                 the checkpoint stays where it was, so the next sync resumes here"
            );
            utopia_store::sources::finish_run(
                &state.pool,
                run_id,
                source_id,
                Some(&err),
                stats.created as i32,
                stats.updated as i32,
            )
            .await?;
            utopia_store::sources::finish_sync_quiet(
                &state.pool,
                source_id,
                &err,
                stats.total() as i32,
            )
            .await?;
            state.emit_source(source.kb_id);
            tracing::warn!(
                %source_id,
                kind = %source.kind,
                created = stats.created,
                updated = stats.updated,
                discovered = stats.discovered,
                "来源同步未读完，游标不前进"
            );
            return Ok(*stats);
        }
    }
    let outcome = match outcome {
        // custom：这一轮把**整条响应**都走完了，游标推进到**这一轮开始的时刻**。
        // 不是推进到现在——运行期间到达的改动还在下一轮的窗口里，它们还没被走过。
        // 触顶那一轮（`incomplete`）走不到这里：游标留在原处，下一轮从那儿接着读。
        Ok(stats) if matches!(kind, Some(SourceKind::Custom)) => {
            utopia_store::sources::finish_timestamp_sync(
                &state.pool,
                run_id,
                source_id,
                since,
                Some(round_started_at),
                stats.created as i32,
                stats.updated as i32,
            )
            .await
            .map(|()| stats)
            .map_err(anyhow::Error::from)
        }
        Ok(stats) if kind.is_some_and(reads_by_timestamp) => {
            utopia_store::sources::finish_timestamp_sync(
                &state.pool,
                run_id,
                source_id,
                since,
                stats.checkpoint,
                stats.created as i32,
                stats.updated as i32,
            )
            .await
            .map(|()| stats)
            .map_err(anyhow::Error::from)
        }
        other => other,
    };
    match outcome {
        Ok(stats) => {
            if !kind.is_some_and(|k| k == SourceKind::Custom || reads_by_timestamp(k)) {
                utopia_store::sources::finish_run(
                    &state.pool,
                    run_id,
                    source_id,
                    None,
                    stats.created as i32,
                    stats.updated as i32,
                )
                .await?;
                utopia_store::sources::finish_sync(
                    &state.pool,
                    source_id,
                    None,
                    stats.total() as i32,
                )
                .await?;
            }
            state.emit_source(source.kb_id);
            tracing::info!(
                %source_id,
                kind = %source.kind,
                created = stats.created,
                updated = stats.updated,
                discovered = stats.discovered,
                queued_for_content = stats.queued_for_content,
                content_terminal = stats.content_terminal,
                "来源同步完成"
            );
            Ok(stats)
        }
        Err(e) => {
            utopia_store::sources::finish_run(
                &state.pool,
                run_id,
                source_id,
                Some(&e.to_string()),
                0,
                0,
            )
            .await?;
            utopia_store::sources::finish_sync(&state.pool, source_id, Some(&e.to_string()), 0)
                .await?;
            state.emit_source(source.kb_id);
            Err(e)
        }
    }
}

/// 三路判定的结果。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum IngestAction {
    Created,
    Updated,
    Moved,
    Unchanged,
    /// 墓碑：标记"不在来源中"（不删除文档，删不删由用户在 UI 决定）
    Tombstoned,
    /// 库里已有一篇同内容的文档（`documents_kb_sha_idx`）：这次什么也没建、没改，指向那一篇
    Duplicate(Uuid),
}

/// 身份从哪来。`Path`：来源按位置认文档，同内容出现在新位置就是移动/改名，历史跟着走；
/// `Declared`：调用方亲口给了 ID，身份就是它，绝不把另一个活着的 ID 的文档改成它；
/// 只有已被墓碑标记的那篇可以接手（改名）。`StableId`：来源的 ID 不随移动或改名改变，
/// 所以新 ID 不能凭文件名或内容接手另一篇，即使旧文件暂时不在同步范围里。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Identity {
    Path,
    Declared,
    StableId,
}

#[derive(Debug, Clone, Copy)]
pub struct IngestOutcome {
    pub action: IngestAction,
}

pub(crate) async fn write_blob(state: &AppState, sha256: &str, bytes: &[u8]) -> anyhow::Result<()> {
    state.blob.put(sha256, bytes).await
}

fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// 普通上传语义的推送（KB 级 /ingest → Uploads）：无来源、无身份键，
/// 不做三路判定——KB 内已有同内容时视为无操作，其余一律新建。
pub async fn ingest_upload(
    state: &AppState,
    kb_id: Uuid,
    filename: &str,
    mime: &str,
    bytes: &[u8],
    doc_time: Option<DateTime<Utc>>,
) -> anyhow::Result<IngestAction> {
    if bytes.is_empty() {
        return Ok(IngestAction::Unchanged);
    }
    let sha256 = sha_hex(bytes);
    write_blob(state, &sha256, bytes).await?;
    match utopia_store::documents::create(
        &state.pool,
        kb_id,
        filename,
        mime,
        bytes.len() as i64,
        &sha256,
        None,
        doc_time,
        None,
    )
    .await
    {
        Ok(doc) => {
            utopia_store::jobs::enqueue(
                &state.pool,
                "process_document",
                serde_json::json!({ "document_id": doc.id }),
            )
            .await?;
            state.emit_document(kb_id, doc.id);
            Ok(IngestAction::Created)
        }
        Err(utopia_core::AppError::Conflict(_)) => Ok(IngestAction::Unchanged),
        Err(e) => Err(e.into()),
    }
}

/// Existing callers only need the action; hydration also needs the stable document UUID.
#[allow(clippy::too_many_arguments)]
pub async fn ingest_item(
    state: &AppState,
    kb_id: Uuid,
    source_id: Uuid,
    external_key: &str,
    filename: &str,
    mime: &str,
    bytes: &[u8],
    doc_time: Option<DateTime<Utc>>,
) -> anyhow::Result<IngestAction> {
    Ok(ingest_item_with_outcome(
        state,
        kb_id,
        source_id,
        external_key,
        Identity::Path,
        filename,
        mime,
        bytes,
        doc_time,
    )
    .await?
    .action)
}

#[allow(clippy::too_many_arguments)]
pub async fn ingest_item_with_outcome(
    state: &AppState,
    kb_id: Uuid,
    source_id: Uuid,
    external_key: &str,
    identity: Identity,
    filename: &str,
    mime: &str,
    bytes: &[u8],
    doc_time: Option<DateTime<Utc>>,
) -> anyhow::Result<IngestOutcome> {
    if bytes.is_empty() {
        return Ok(IngestOutcome {
            action: IngestAction::Unchanged,
        });
    }
    let sha256 = sha_hex(bytes);

    // 主判定：逻辑身份；兜底：迁移前的历史文档（无 key）按文件名认领并补键
    let mut existing =
        utopia_store::documents::find_by_external_key(&state.pool, source_id, external_key).await?;
    if existing.is_none() && identity != Identity::StableId {
        if let Some(legacy) =
            utopia_store::documents::find_legacy_by_filename(&state.pool, source_id, filename)
                .await?
        {
            utopia_store::documents::adopt_external_key(&state.pool, legacy.id, external_key)
                .await?;
            // 认领时把旧内容记为版本 1（此前没有版本记录）
            utopia_store::documents::record_version(
                &state.pool,
                legacy.id,
                &legacy.sha256,
                legacy.size_bytes,
            )
            .await?;
            existing = Some(legacy);
        }
    }

    if let Some(doc) = existing {
        // 新内容已被库里另一篇占着：先答重复，免得下面恢复回收站、重建索引之后才发现
        if doc.sha256 != sha256 {
            if let Some(holder) =
                utopia_store::documents::find_by_kb_sha(&state.pool, kb_id, &sha256).await?
            {
                return Ok(IngestOutcome {
                    action: IngestAction::Duplicate(holder.id),
                });
            }
        }
        // Ordinary source reappearance retains upstream restore semantics,
        // including search and derivation repair, before comparing content.
        let revived = doc.deleted_at.is_some();
        if revived {
            let restored = utopia_store::documents::restore(&state.pool, kb_id, doc.id).await?;
            crate::api::documents_routes::reindex(state, &restored).await?;
            crate::api::documents_routes::settle_derivations(state, kb_id).await?;
            let _ = utopia_store::audit::record_opt(
                &state.pool,
                Some(kb_id),
                None,
                "document.restored",
                "document",
                Some(doc.id),
                serde_json::json!({"filename":restored.filename,"via":"sync"}),
            )
            .await;
        }
        if doc.sha256 == sha256 {
            if revived {
                state.emit_document(kb_id, doc.id);
                return Ok(IngestOutcome {
                    action: IngestAction::Updated,
                });
            }
            return Ok(IngestOutcome {
                action: IngestAction::Unchanged,
            });
        }
        // 变更：原地替换，旧版本入 document_versions，并与处理任务一起提交
        write_blob(state, &sha256, bytes).await?;
        match utopia_store::documents::replace_content_and_enqueue_processing(
            &state.pool,
            doc.id,
            filename,
            mime,
            bytes.len() as i64,
            &sha256,
            doc_time,
        )
        .await
        {
            Ok(()) => {}
            Err(utopia_core::AppError::Conflict(_)) => {
                return duplicate_of(state, kb_id, &sha256).await
            }
            Err(e) => return Err(e.into()),
        }
        state.emit_document(kb_id, doc.id);
        return Ok(IngestOutcome {
            action: IngestAction::Updated,
        });
    }

    // 同内容出现在新路径：识别为移动/改名，不重跑管道。声明的 ID 只接手已被墓碑标记的那篇
    // （先墓碑旧 ID、再推新 ID = 改名），活着的绝不改走
    let moved = match identity {
        Identity::StableId => None,
        Identity::Path | Identity::Declared => {
            utopia_store::documents::find_by_source_sha(&state.pool, source_id, &sha256)
                .await?
                .filter(|doc| identity == Identity::Path || doc.missing_since.is_some())
        }
    };
    if let Some(doc) = moved {
        utopia_store::documents::update_location(&state.pool, doc.id, filename, external_key)
            .await?;
        state.emit_document(kb_id, doc.id);
        return Ok(IngestOutcome {
            action: IngestAction::Moved,
        });
    }

    write_blob(state, &sha256, bytes).await?;
    match utopia_store::documents::create_with_version_and_processing(
        &state.pool,
        kb_id,
        filename,
        mime,
        bytes.len() as i64,
        &sha256,
        Some(source_id),
        doc_time,
        Some(external_key),
    )
    .await
    {
        Ok(doc) => {
            state.emit_document(kb_id, doc.id);
            Ok(IngestOutcome {
                action: IngestAction::Created,
            })
        }
        // KB 内已有同内容：不伪造新的身份，如实说重复了谁
        Err(utopia_core::AppError::Conflict(_)) => duplicate_of(state, kb_id, &sha256).await,
        Err(e) => Err(e.into()),
    }
}

async fn duplicate_of(
    state: &AppState,
    kb_id: Uuid,
    sha256: &str,
) -> anyhow::Result<IngestOutcome> {
    let holder = utopia_store::documents::find_by_kb_sha(&state.pool, kb_id, sha256).await?;
    Ok(IngestOutcome {
        action: holder.map_or(IngestAction::Unchanged, |d| IngestAction::Duplicate(d.id)),
    })
}

async fn sync_urls(state: &AppState, source: &Source) -> anyhow::Result<SyncStats> {
    let urls: Vec<String> = source.config["urls"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    if urls.is_empty() {
        anyhow::bail!("url source is missing config.urls (a list of page URLs)");
    }

    let mut stats = SyncStats::default();
    let mut last_err: Option<String> = None;
    for url in urls.iter().take(MAX_NEW_PER_SYNC) {
        match fetch_page(url).await {
            Ok((filename, mime, bytes)) => {
                // 逻辑身份 = URL 本身：页面内容变了就原地替换（历史进版本表）
                let action = ingest_item(
                    state,
                    source.kb_id,
                    source.id,
                    url,
                    &filename,
                    &mime,
                    &bytes,
                    None,
                )
                .await?;
                stats.absorb(action);
            }
            Err(e) => {
                tracing::warn!(%url, error = %e, "抓取失败");
                last_err = Some(format!("{url}: {e}"));
            }
        }
    }
    // 部分失败：有产出则视为成功（错误进日志），全军覆没才报错
    if stats.total() == 0 {
        if let Some(err) = last_err {
            anyhow::bail!("{err}");
        }
    }
    // 配置列表即全集：不在列表里的文档标"不在来源中"（抓取失败不算——它仍被配置着）
    utopia_store::documents::reconcile_missing(&state.pool, source.id, &urls)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    Ok(stats)
}

/// 抓一个页面。地址是这个库的人自己填的，所以内网放行（`Reach::Operator`），
/// 但重定向不许把请求带进内网，响应体有上限（#330）。
async fn fetch_page(url: &str) -> anyhow::Result<(String, String, Vec<u8>)> {
    let page = crate::http_fetch::get(
        url,
        crate::http_fetch::Reach::Operator,
        crate::http_fetch::Limits::default(),
    )
    .await?;
    let mime = if page.mime == "application/octet-stream" {
        "text/html".to_string()
    } else {
        page.mime
    };
    // 身份仍然是**配置里那个 URL**（同一个页面换了地址不该变成新文档），
    // 但落到别处这件事值得留一行
    if page.final_url.as_str() != url {
        tracing::debug!(from = url, to = %page.final_url, "页面跟着重定向落在别处");
    }
    let filename = filename_from_url(url, &mime);
    Ok((filename, mime, page.bytes))
}

fn filename_from_url(url: &str, mime: &str) -> String {
    let stripped = url
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/');
    let slug: String = stripped
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let slug = truncate_utf8(&slug, 120);
    let has_ext = slug
        .rsplit('.')
        .next()
        .map(|e| e.len() <= 5)
        .unwrap_or(false)
        && slug.contains('.')
        && !slug.ends_with('.');
    if !has_ext || mime.contains("html") {
        format!("{slug}.html")
    } else {
        slug
    }
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn truncate_utf8(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_string();
    }
    let mut end = max_bytes;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}

fn rss_article_link(entry: &feed_rs::model::Entry) -> Option<String> {
    entry.links.iter().find_map(|link| {
        let rel_is_alternate = link
            .rel
            .as_deref()
            .is_none_or(|rel| rel.eq_ignore_ascii_case("alternate"));
        if !rel_is_alternate {
            return None;
        }
        if link.media_type.as_deref().is_some_and(|media| {
            !media.eq_ignore_ascii_case("text/html")
                && !media.eq_ignore_ascii_case("application/xhtml+xml")
        }) {
            return None;
        }
        let parsed = reqwest::Url::parse(link.href.trim()).ok()?;
        match parsed.scheme() {
            "http" | "https" if parsed.host().is_some() => Some(parsed.to_string()),
            _ => None,
        }
    })
}

const RSS_EXTERNAL_KEY_MAX_BYTES: usize = 4_096;

fn rss_entry_key(entry: &feed_rs::model::Entry, article_url: Option<&str>) -> Option<String> {
    let identity = if !entry.id.trim().is_empty() {
        entry.id.trim()
    } else {
        article_url?.trim()
    };
    if identity.is_empty() {
        return None;
    }
    Some(bound_rss_identity(identity))
}

fn bound_rss_identity(identity: &str) -> String {
    if identity.len() <= RSS_EXTERNAL_KEY_MAX_BYTES {
        return identity.to_owned();
    }
    // Never truncate a publisher's GUID or URL: doing so silently merges
    // distinct feed items sharing the same prefix. A bounded digest retains
    // the complete identity material without violating the database bound.
    format!("rss:v1:sha256:{}", sha_hex(identity.as_bytes()))
}

fn content_is_substantive(markdown: &str, summary: &str, linked_page: bool) -> bool {
    crate::rss_full_content::quality_check(markdown, summary, linked_page).is_ok()
}

fn has_usable_rss_content(feed_usable: bool, article_url: Option<&str>) -> bool {
    feed_usable || article_url.is_some_and(|url| !url.trim().is_empty())
}

#[cfg(test)]
#[path = "rss_sync_contract_tests.rs"]
mod rss_sync_contract_tests;

async fn sync_rss(state: &AppState, source: &Source) -> anyhow::Result<SyncStats> {
    let feed_url = source.config["feed_url"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("rss source is missing config.feed_url"))?;
    let content_mode = utopia_store::sources::rss_content_mode(&source.config)?;
    let observation = if content_mode == utopia_store::sources::RSS_FULL_CONTENT_MODE {
        Some(
            utopia_store::rss_full_content::begin_feed_observation(
                &state.pool,
                source.id,
                &source.config,
            )
            .await?,
        )
    } else {
        None
    };

    let feed_body = crate::http_fetch::get(
        feed_url,
        crate::http_fetch::Reach::Operator,
        crate::http_fetch::Limits {
            max_bytes: MAX_FEED_BYTES,
            ..Default::default()
        },
    )
    .await?;
    let bytes = feed_body.bytes;
    // feed-rs normally synthesizes missing entry IDs from link + title (or a
    // random UUID). Neither is an application-level stable identity. Leave
    // missing IDs empty so rss_entry_key can use only the stable article URL.
    let feed = feed_rs::parser::Builder::new()
        .id_generator(|_, _, _| String::new())
        .build()
        .parse(&bytes[..])
        .map_err(|e| anyhow::anyhow!("Failed to parse feed: {e}"))?;

    let observations: Vec<RssObservation> = feed
        .entries
        .iter()
        .filter_map(|entry| {
            let title = entry
                .title
                .as_ref()
                .map(|t| t.content.trim().to_string())
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| "untitled".into());
            let article_url = rss_article_link(entry);
            let key = rss_entry_key(entry, article_url.as_deref())?;
            let embedded_html = entry
                .content
                .as_ref()
                .and_then(|content| content.body.as_deref())
                .map(str::trim)
                .filter(|body| !body.is_empty())
                .map(|body| truncate_utf8(body, 2 * 1024 * 1024));
            let summary = entry
                .summary
                .as_ref()
                .map(|summary| summary.content.trim().to_string())
                .unwrap_or_default();
            let embedded_markdown = embedded_html
                .as_deref()
                .and_then(|html| crate::rss_full_content::normalize_feed_html(html).ok());
            let feed_usable = embedded_markdown
                .as_deref()
                .is_some_and(|markdown| content_is_substantive(markdown, &summary, false));
            let usable_source = has_usable_rss_content(feed_usable, article_url.as_deref());
            Some(RssObservation {
                key,
                title,
                article_url,
                summary,
                embedded_html,
                doc_time: entry.published.or(entry.updated),
                has_usable_source: usable_source,
            })
        })
        .collect();

    if let Some((activation, observed_at)) = observation {
        let entries: Vec<utopia_store::rss_full_content::NewEntry> = observations
            .iter()
            .map(|observation| utopia_store::rss_full_content::NewEntry {
                external_key: observation.key.clone(),
                title: truncate_utf8(&observation.title, 2_048),
                article_url: observation
                    .article_url
                    .as_deref()
                    .map(|url| truncate_utf8(url, 8_192)),
                summary: truncate_utf8(&observation.summary, 16_384),
                embedded_html: observation.embedded_html.clone(),
                doc_time: observation.doc_time,
                has_usable_source: observation.has_usable_source,
            })
            .collect();

        if activation.activation_state == "pending" {
            let discovered = utopia_store::rss_full_content::record_baseline(
                &state.pool,
                source.id,
                activation.activation_generation,
                &entries,
            )
            .await?;
            return Ok(SyncStats {
                discovered,
                ..SyncStats::default()
            });
        }
        if activation.activation_state != "active" {
            anyhow::bail!("RSS full-content activation is disabled");
        }

        let discovered = utopia_store::rss_full_content::discover_observed(
            &state.pool,
            source.id,
            activation.activation_generation,
            &entries,
            observed_at,
        )
        .await?;
        let queued = utopia_store::rss_full_content::claim_pending_and_enqueue(
            &state.pool,
            source.id,
            activation.activation_generation,
            RSS_MAX_INFLIGHT,
            RSS_HYDRATION_ATTEMPTS,
        )
        .await?;
        return Ok(SyncStats {
            discovered: discovered.discovered,
            queued_for_content: queued,
            content_terminal: discovered.terminal,
            ..SyncStats::default()
        });
    }

    let mut stats = SyncStats::default();
    for observation in observations.into_iter().take(MAX_NEW_PER_SYNC) {
        let RssObservation {
            key,
            title,
            article_url,
            summary,
            embedded_html,
            doc_time,
            ..
        } = observation;
        let body = embedded_html.unwrap_or(summary);
        let safe_title = escape_html(&title);
        let safe_link = article_url.as_deref().map(escape_html).unwrap_or_default();
        let html = format!(
            "<html><head><title>{safe_title}</title></head><body><h1>{safe_title}</h1>\n<p><a href=\"{safe_link}\">{safe_link}</a></p>\n{body}</body></html>",
        );
        let slug = {
            let slug = slugify(&title);
            if slug.is_empty() {
                "untitled".to_string()
            } else {
                slug
            }
        };
        let filename = format!("{slug}.html");
        let action = ingest_item(
            state,
            source.kb_id,
            source.id,
            &key,
            &filename,
            "text/html",
            html.as_bytes(),
            doc_time,
        )
        .await?;
        stats.absorb(action);
    }
    Ok(stats)
}

/// GitHub 工单：一张工单一篇文档，正文里带它的状态变更史。
///
/// 工单列表按 `since` 增量筛选，评论与事件逐工单读取，不带增量窗口。
/// 文档每次整篇替换：评论也按 `since` 过滤会把未改动的旧讨论删掉。
/// 详见 [`crate::github_issues`]。
///
/// `doc_time` 取 `updated_at` 而不是 `created_at`：每次同步捕获的是"此刻这张
/// 工单是什么样"，认知时间该说这个状态是何时成立的。新增一条评论会改
/// `updated_at`，于是内容变了、记一个新版本、`doc_time` 也跟着走。
async fn sync_github_issues(
    state: &AppState,
    source: &Source,
    since: Option<DateTime<Utc>>,
) -> anyhow::Result<SyncStats> {
    let api = crate::github_issues::github_api(source.config["host"].as_str())?;
    let http = github_client(&api).await?;
    sync_github_issues_with_client(state, source, since, &http, &api.base).await
}

/// The client is built for the host's own reach: public GitHub gets content-level
/// strictness, an enterprise host whatever `github_api` decided.
async fn github_client(api: &crate::github_issues::GithubApi) -> anyhow::Result<reqwest::Client> {
    Ok(crate::http_fetch::client_for(
        &reqwest::Url::parse(&api.base)?,
        api.reach,
        crate::http_fetch::Limits::default(),
    )
    .await?)
}

// The HTTP seam lets regression tests run the same sync and storage path; production passes the base from `github_api`.
async fn sync_github_issues_with_client(
    state: &AppState,
    source: &Source,
    since: Option<DateTime<Utc>>,
    http: &reqwest::Client,
    api_base: &str,
) -> anyhow::Result<SyncStats> {
    let repo = source.config["repo"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!("github_issues source is missing config.repo (owner/name)")
        })?;
    if repo.split('/').count() != 2 {
        anyhow::bail!("config.repo should look like owner/name, got {repo:?}");
    }
    let auth = source.config["auth_header"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    // PR 在 GitHub 的模型里也是 issue。默认排除——问"工单系统"要的是工单；
    // 但有些仓库的决策记录实际写在 PR 描述里，所以留了开关
    let include_prs = source.config["include_pull_requests"]
        .as_bool()
        .unwrap_or(false);

    let key_prefix = crate::github_issues::github_api(source.config["host"].as_str())?.key_prefix;
    let base = format!("{api_base}/repos/{repo}");

    let window = crate::github_issues::fetch_window(
        http,
        &format!("{base}/issues"),
        since,
        MAX_NEW_PER_SYNC,
        include_prs,
        auth,
    )
    .await?;
    let mut stats = SyncStats {
        checkpoint: window.checkpoint,
        ..SyncStats::default()
    };
    for issue in &window.issues {
        // 只重建本轮选中的工单，但每张要读完整评论历史。仓库级评论即使
        // 去掉 since，也可能被无关工单和 PR 的评论挤出分页上限。
        let comments = crate::github_issues::fetch_all::<crate::github_issues::Comment>(
            http,
            &format!("{base}/issues/{}/comments", issue.number),
            &[],
            auth,
        )
        .await?;
        let cs = crate::github_issues::comments_for_issue(issue, &comments);
        // 逐工单取事件。N 只是本轮要写入的工单数——首次同步等于总数，
        // 之后有 since 兜着通常是个位数
        let events = crate::github_issues::sort_events(
            crate::github_issues::fetch_all(
                http,
                &format!("{base}/issues/{}/events", issue.number),
                &[],
                auth,
            )
            .await?,
        );
        let es: Vec<&crate::github_issues::Event> = events.iter().collect();
        let body = crate::github_issues::render(issue, &cs, &es);
        // 逻辑身份带上仓库：同一个知识库里接两个仓库时，#18 不会互相覆盖
        let key = format!("github:{key_prefix}{repo}#{}", issue.number);
        let filename = format!("{}-{}.md", issue.number, slugify(&issue.title));
        let action = ingest_item(
            state,
            source.kb_id,
            source.id,
            &key,
            &filename,
            "text/markdown",
            body.as_bytes(),
            Some(issue.updated_at),
        )
        .await?;
        stats.absorb(action);
    }
    Ok(stats)
}

/// GitHub 仓库文件：一次递归取默认分支的整棵树，一条路径一篇文档。
/// 树里的 blob SHA 就判得出「没变」，变了的才逐条取提交日期与原文。
async fn sync_github_repo(state: &AppState, source: &Source) -> anyhow::Result<SyncStats> {
    let api = crate::github_issues::github_api(source.config["host"].as_str())?;
    let http = github_client(&api).await?;
    sync_github_repo_with_client(state, source, &http, &api.base).await
}

// The HTTP seam lets regression tests run the same sync and storage path; production passes the base from `github_api`.
async fn sync_github_repo_with_client(
    state: &AppState,
    source: &Source,
    http: &reqwest::Client,
    api_base: &str,
) -> anyhow::Result<SyncStats> {
    use crate::{github_issues::get_checked, github_repo as gr};
    let repo = source.config["repo"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("github_repo source is missing config.repo (owner/name)"))?;
    if repo.split('/').count() != 2 {
        anyhow::bail!("config.repo should look like owner/name, got {repo:?}");
    }
    let auth = source.config["auth_header"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let filter = gr::FileFilter::from_config(&source.config)?;
    let key_prefix = crate::github_issues::github_api(source.config["host"].as_str())?.key_prefix;
    let base = format!("{api_base}/repos/{repo}");
    let tree_url = reqwest::Url::parse(&format!("{base}/git/trees/HEAD?recursive=1"))?;
    let tree: gr::TreeResponse = get_checked(http, tree_url, auth, None)
        .await?
        .json()
        .await?;
    let (truncated, chosen) = (tree.truncated, gr::choose(tree.tree, &filter));
    let keys: Vec<String> = chosen
        .iter()
        .map(|e| format!("github:{key_prefix}{repo}:{}", e.path))
        .collect();
    let mut stats = SyncStats::default();
    for (entry, key) in chosen.iter().zip(&keys) {
        // 没变的整条跳过：已落库的字节算出同一个 git SHA，就不必再花两次请求
        // 回收站里的文档要走入库流程，即使上游内容没变也要恢复。
        let old =
            utopia_store::documents::find_by_external_key(&state.pool, source.id, key).await?;
        let unchanged = match old {
            Some(d) if d.deleted_at.is_none() && Some(d.size_bytes) == entry.size => state
                .blob
                .get(&d.sha256)
                .await
                .is_ok_and(|b| gr::git_blob_sha(&b) == entry.sha),
            _ => false,
        };
        if unchanged {
            continue;
        }
        // 文档日期取最后一次动过这条路径的提交，只在新出现或变了时问
        let mut cu = reqwest::Url::parse(&format!("{base}/commits"))?;
        cu.query_pairs_mut()
            .append_pair("path", &entry.path)
            .append_pair("per_page", "1");
        let commits: serde_json::Value = get_checked(http, cu, auth, None).await?.json().await?;
        let doc_time = commits[0]["commit"]["committer"]["date"]
            .as_str()
            .and_then(|d| d.parse().ok());
        let bu = reqwest::Url::parse(&format!("{base}/git/blobs/{}", entry.sha))?;
        let bytes = get_checked(http, bu, auth, Some("application/vnd.github.raw+json"))
            .await?
            .bytes()
            .await?;
        let action = ingest_item(
            state,
            source.kb_id,
            source.id,
            key,
            &entry.path,
            "text/markdown",
            &bytes,
            doc_time,
        )
        .await?;
        stats.absorb(action);
    }
    if truncated {
        // 树不全就不判「谁消失了」——缺席可能只是还没列到
        tracing::warn!(%repo, "GitHub 文件树被截断，本轮只摄入列出的文件，不做不在来源中对账");
    } else {
        utopia_store::documents::reconcile_missing(&state.pool, source.id, &keys)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
    }
    Ok(stats)
}

/// GitLab 项目文件（gitlab.com，#1327）：与 [`sync_github_repo`] 同一个形状，一条路径一篇文档，
/// 按 blob SHA 判「没变」。树要翻页；新出现或变了的文件多一次 `HEAD`，先拿到大小再决定取不取。
async fn sync_gitlab_repo(state: &AppState, source: &Source) -> anyhow::Result<SyncStats> {
    let url = reqwest::Url::parse("https://gitlab.com/")?;
    let http = crate::http_fetch::client_for(
        &url,
        crate::http_fetch::Reach::Content,
        crate::http_fetch::Limits::default(),
    )
    .await?;
    sync_gitlab_repo_with_client(state, source, &http, "https://gitlab.com/api/v4").await
}

/// 带令牌发一个请求并判状态。GitLab 限流回 429，说清楚是限流，正确的动作是等或配令牌
pub(crate) async fn gitlab_checked(
    http: &reqwest::Client,
    method: reqwest::Method,
    url: reqwest::Url,
    auth: Option<&str>,
) -> anyhow::Result<reqwest::Response> {
    let mut req = http.request(method, url);
    if let Some(a) = auth {
        req = req.header(reqwest::header::AUTHORIZATION, a);
    }
    let resp = req.send().await?;
    let status = resp.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        anyhow::bail!("GitLab 限流：请求太多，稍后再同步；未认证的配额更低，配一个 read_api 令牌");
    }
    if !status.is_success() {
        anyhow::bail!("HTTP {status} from GitLab");
    }
    Ok(resp)
}

/// `config.project`：gitlab_repo 与 gitlab_issues 认的是同一种项目路径
fn gitlab_project(source: &Source) -> anyhow::Result<&str> {
    let project = source.config["project"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{} source is missing config.project (group/name)",
                source.kind
            )
        })?;
    // 子组可以有好几层，但每一段都得有字
    if project.split('/').count() < 2 || project.split('/').any(str::is_empty) {
        anyhow::bail!(
            "config.project should look like group/name or group/subgroup/name, got {project:?}"
        );
    }
    Ok(project)
}

/// GitLab 工单与合并请求（gitlab.com，#1327）：一张一篇文档，正文里带状态、标签、里程碑的
/// 变更史。列表按更新时刻增量筛选，备注与事件逐工单读到末页，与 [`sync_github_issues`]
/// 同一个形状。详见 [`crate::gitlab_issues`]。
async fn sync_gitlab_issues(
    state: &AppState,
    source: &Source,
    since: Option<DateTime<Utc>>,
) -> anyhow::Result<SyncStats> {
    let http = crate::http_fetch::client_for(
        &reqwest::Url::parse("https://gitlab.com/")?,
        crate::http_fetch::Reach::Content,
        crate::http_fetch::Limits::default(),
    )
    .await?;
    sync_gitlab_issues_with_client(state, source, since, &http, "https://gitlab.com/api/v4").await
}

// HTTP 接缝让回归测试走同一条同步与落库路径，生产固定访问 gitlab.com 的 API。
async fn sync_gitlab_issues_with_client(
    state: &AppState,
    source: &Source,
    since: Option<DateTime<Utc>>,
    http: &reqwest::Client,
    api_base: &str,
) -> anyhow::Result<SyncStats> {
    use crate::gitlab_issues as gl;
    use chrono::SubsecRound as _;
    let project = gitlab_project(source)?;
    // 备注与事件没有令牌就是 401，公开项目也一样。先说清楚，不去发那个注定失败的请求，
    // 也不退而求其次只收没有历史的正文：历史是这个来源存在的理由
    let auth = source.config["auth_header"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "gitlab_issues source needs config.auth_header: GitLab answers 401 for a \
                 ticket's notes and events without a token, even on a public project"
            )
        })?;
    // 合并请求默认不收，与 GitHub 的 include_pull_requests 同一个理由
    let kinds: &[gl::Kind] = if source.config["include_merge_requests"]
        .as_bool()
        .unwrap_or(false)
    {
        &[gl::Kind::Issue, gl::Kind::MergeRequest]
    } else {
        &[gl::Kind::Issue]
    };
    let mut base = reqwest::Url::parse(api_base)?;
    // 项目路径是一段：其中的 `/` 得成 `%2F`
    base.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("API base cannot take a path"))?
        .pop_if_empty()
        .extend(["projects", project]);

    let window = gl::fetch_window(http, &base, kinds, since, MAX_NEW_PER_SYNC, Some(auth)).await?;
    let mut stats = SyncStats {
        checkpoint: window.checkpoint,
        ..SyncStats::default()
    };
    for (kind, item) in &window.tickets {
        let details = gl::fetch_details(http, &base, *kind, item.iid, Some(auth)).await?;
        let body = gl::render(*kind, item, &details);
        // 工单与合并请求的 iid 各自从 1 数起，身份和文件名都得分得开
        let key = format!("gitlab:{project}{}{}", kind.sigil(), item.iid);
        let prefix = match kind {
            gl::Kind::Issue => "",
            gl::Kind::MergeRequest => "mr-",
        };
        let filename = format!("{prefix}{}-{}.md", item.iid, slugify(&item.title));
        let action = ingest_item(
            state,
            source.kb_id,
            source.id,
            &key,
            &filename,
            "text/markdown",
            body.as_bytes(),
            // GitLab 的时刻带毫秒，落库前截到秒（0013 决定 6、7）
            Some(item.updated_at.trunc_subsecs(0)),
        )
        .await?;
        stats.absorb(action);
    }
    Ok(stats)
}

// HTTP 接缝让回归测试走同一条同步与落库路径，生产固定访问 gitlab.com 的 API。
async fn sync_gitlab_repo_with_client(
    state: &AppState,
    source: &Source,
    http: &reqwest::Client,
    api_base: &str,
) -> anyhow::Result<SyncStats> {
    use crate::{github_repo as gr, gitlab_repo as gl};
    let project = gitlab_project(source)?;
    let auth = source.config["auth_header"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let filter = gr::FileFilter::from_config(&source.config)?;
    let base = reqwest::Url::parse(api_base)?;
    // 每一段各自编码：项目路径里的 `/` 与文件路径里的 `/` 都得成 `%2F`
    let at = |segments: &[&str]| -> anyhow::Result<reqwest::Url> {
        let mut u = base.clone();
        u.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("API base cannot take a path"))?
            .pop_if_empty()
            .extend(["projects", project, "repository"])
            .extend(segments);
        Ok(u)
    };

    let mut tree_url = at(&["tree"])?;
    tree_url
        .query_pairs_mut()
        .append_pair("recursive", "true")
        .append_pair("per_page", "100")
        .append_pair("pagination", "keyset");
    let (mut entries, mut next, mut pages) = (Vec::<gl::TreeEntry>::new(), Some(tree_url), 0);
    while let Some(url) = next.take() {
        if pages == gl::MAX_TREE_PAGES {
            next = Some(url);
            break;
        }
        let resp = gitlab_checked(http, reqwest::Method::GET, url, auth).await?;
        let link = resp
            .headers()
            .get(reqwest::header::LINK)
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        entries.extend(resp.json::<Vec<gl::TreeEntry>>().await?);
        next = gl::next_page(link.as_deref(), &base);
        pages += 1;
    }
    let (truncated, chosen) = (next.is_some(), gl::choose(entries, &filter));
    let keys: Vec<String> = chosen
        .iter()
        .map(|e| format!("gitlab:{project}:{}", e.path))
        .collect();
    let mut stats = SyncStats::default();
    for (entry, key) in chosen.iter().zip(&keys) {
        // 没变的整条跳过：树里没有大小，但已落库的字节算出同一个 git SHA 就够了
        // 回收站里的文档要走入库流程，即使上游内容没变也要恢复。
        let old =
            utopia_store::documents::find_by_external_key(&state.pool, source.id, key).await?;
        let unchanged = match old {
            Some(d) if d.deleted_at.is_none() => state
                .blob
                .get(&d.sha256)
                .await
                .is_ok_and(|b| gr::git_blob_sha(&b) == entry.id),
            _ => false,
        };
        if unchanged {
            continue;
        }
        // 先问大小，大小上限得在下载之前判。超限的文件不落库，于是每一轮都会为它再问一次：
        // 一次 HEAD，不下载正文。真撞上限流时，再把挡掉的 blob SHA 记下来
        let mut fu = at(&["files", &entry.path])?;
        fu.query_pairs_mut().append_pair("ref", "HEAD");
        let head = gitlab_checked(http, reqwest::Method::HEAD, fu, auth).await?;
        let size = head
            .headers()
            .get("x-gitlab-size")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<i64>().ok());
        let Some(size) = size else {
            tracing::warn!(%project, path = %entry.path, "GitLab 没有给出文件大小，跳过这个文件");
            continue;
        };
        if !filter.size_ok(size) {
            continue;
        }
        // 文档日期取最后一次动过这条路径的提交，只在新出现或变了时问
        let mut cu = at(&["commits"])?;
        cu.query_pairs_mut()
            .append_pair("path", &entry.path)
            .append_pair("per_page", "1");
        let commits: serde_json::Value = gitlab_checked(http, reqwest::Method::GET, cu, auth)
            .await?
            .json()
            .await?;
        let doc_time = commits[0]["committed_date"]
            .as_str()
            .and_then(gl::commit_time);
        let bytes = gitlab_checked(
            http,
            reqwest::Method::GET,
            at(&["blobs", &entry.id, "raw"])?,
            auth,
        )
        .await?
        .bytes()
        .await?;
        let action = ingest_item(
            state,
            source.kb_id,
            source.id,
            key,
            &entry.path,
            "text/markdown",
            &bytes,
            doc_time,
        )
        .await?;
        stats.absorb(action);
    }
    if truncated {
        tracing::warn!(%project, pages = gl::MAX_TREE_PAGES, "GitLab 文件树没翻完，本轮只摄入列出的文件，不做不在来源中对账");
    } else {
        utopia_store::documents::reconcile_missing(&state.pool, source.id, &keys)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
    }
    Ok(stats)
}

/// Jira 工单：一张工单一篇文档，正文里带**字段级**的变更史。
///
/// 比 GitHub 那条路省：`search?expand=changelog` 一次调用就带回工单本体、
/// 完整变更史与评论，**没有 N+1**。增量靠 JQL 的 `updated >= …` 表达，
/// 因为 Jira 没有 `since` 参数。详见 [`crate::jira_issues`]。
///
/// `doc_time` 取 `updated`，与 github_issues 同一口径：每次同步捕获的是
/// "此刻这张工单是什么样"，认知时间该说这个状态何时成立。
async fn sync_jira_issues(
    state: &AppState,
    source: &Source,
    since: Option<DateTime<Utc>>,
) -> anyhow::Result<SyncStats> {
    let base_url = source.config["base_url"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("jira_issues source is missing config.base_url"))?;
    let project = source.config["project"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("jira_issues source is missing config.project"))?;
    // 项目 key 直接拼进 JQL，所以不能是任意字符串。Jira 的 key 本身就限定
    // 字母数字加下划线——挡住它顺带挡住了 JQL 注入
    if !project.chars().all(|c| c.is_alphanumeric() || c == '_') {
        anyhow::bail!("config.project should be a Jira project key, got {project:?}");
    }
    let auth = source.config["auth_header"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let http = crate::http_fetch::client_for(
        &reqwest::Url::parse(base_url).map_err(|e| anyhow::anyhow!("Invalid base_url: {e}"))?,
        crate::http_fetch::Reach::Operator,
        crate::http_fetch::Limits::default().with_overall(std::time::Duration::from_secs(45)),
    )
    .await?;

    let cloud = crate::jira_issues::is_jira_cloud(base_url);
    let window = crate::jira_issues::fetch_window(
        &http,
        base_url,
        cloud,
        project,
        since,
        MAX_NEW_PER_SYNC,
        auth,
    )
    .await?;
    let mut stats = SyncStats {
        checkpoint: window.checkpoint,
        ..SyncStats::default()
    };
    for issue in &window.issues {
        let body = crate::jira_issues::render(issue);
        // 逻辑身份带上站点：一个知识库接两个 Jira 时，PROJ-1 不会互相覆盖
        let host = reqwest::Url::parse(base_url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .unwrap_or_else(|| "jira".into());
        let key = format!("jira:{host}/{}", issue.key);
        let filename = format!(
            "{}-{}.md",
            issue.key,
            slugify(issue.fields.summary.as_deref().unwrap_or(""))
        );
        let action = ingest_item(
            state,
            source.kb_id,
            source.id,
            &key,
            &filename,
            "text/markdown",
            body.as_bytes(),
            issue.fields.updated.map(|t| t.0),
        )
        .await?;
        stats.absorb(action);
    }
    Ok(stats)
}

/// 标题 → 文件名安全的片段。与 RSS 那条路同一个口径（非字母数字换成 -，截断）。
fn slugify(title: &str) -> String {
    let s: String = title
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect();
    let s = truncate_utf8(&s, 60);
    s.trim_matches('-').to_string()
}

/// 自定义拉取器 —— Utopia Ingest Interface：
/// `GET {endpoint}?since=<上次成功同步开始时间 RFC3339>`（首次同步不带 since；可配 Authorization 头），
/// 响应 `{"items":[{"id":"稳定唯一ID","title":"文档名","content":"正文(纯文本/Markdown/HTML)",
///                  "doc_time":"RFC3339 可选","mime":"text/markdown 可选"}]}`。
/// id → external_key（custom:{id}），三路判定生效：同 id 同内容跳过、新内容原地更新。
async fn sync_custom(
    state: &AppState,
    source: &Source,
    since: Option<DateTime<Utc>>,
) -> anyhow::Result<SyncStats> {
    let endpoint = source.config["endpoint"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("custom source is missing config.endpoint"))?;
    let mut url =
        reqwest::Url::parse(endpoint).map_err(|e| anyhow::anyhow!("Invalid endpoint URL: {e}"))?;
    if let Some(t) = since {
        url.query_pairs_mut().append_pair("since", &t.to_rfc3339());
    }

    // 端点是操作者自己填的，内网与回环都是正当目标；代理的取舍（回环走代理
    // 只会 502）和地址校验一起收进 `client_for`（#330）
    let http = crate::http_fetch::client_for(
        &url,
        crate::http_fetch::Reach::Operator,
        crate::http_fetch::Limits::default(),
    )
    .await?;
    let mut req = http.get(url);
    if let Some(auth) = source.config["auth_header"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
    {
        req = req.header(reqwest::header::AUTHORIZATION, auth.trim());
    }
    let resp = req.send().await?;
    if !resp.status().is_success() {
        anyhow::bail!("HTTP {} from endpoint", resp.status());
    }
    let body: serde_json::Value = resp.json().await?;
    let items = body["items"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("Response is missing the items[] array"))?;

    // `discovered` 记响应里的条数，不是跑进来的条数——否则日志与警告会读成 `(0 > 200)`
    let mut stats = SyncStats {
        discovered: items.len(),
        ..Default::default()
    };
    let mut seen_keys: Vec<String> = Vec::new();
    // **走完整个响应，只把有变的条目记在预算上**（ADR 0072 的 Custom 一节）。
    // `take(MAX_NEW_PER_SYNC)` 是 ADR 明写在 Rejected 里的那条：它取走的永远是同样的
    // 前 200 条，重试一万次也够不到第 201 条。这里每条都先问 `ingest_item`，只有
    // `Created` / `Updated` 才计入 `changed`；`Unchanged` / `Moved` / `Duplicate`
    // 让预算不被消耗，于是重试能把没变的前缀让过去、走到剩下的那几条。
    let mut changed = 0usize;
    for item in items.iter() {
        // 预算满了就不再往下走——剩下的留在下一轮，且本轮 `incomplete` 让游标留在原处
        if changed >= MAX_NEW_PER_SYNC {
            stats.incomplete = true;
            tracing::warn!(
                source_id = %source.id,
                imported = changed,
                remaining = items.len().saturating_sub(seen_keys.len()),
                "custom 本轮用满 {MAX_NEW_PER_SYNC} 条预算，还有条目没读到；游标不前进，下一轮接着走"
            );
            break;
        }
        let Some(id) = item["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            tracing::warn!(source_id = %source.id, "custom item 缺少 id，跳过");
            continue;
        };
        let Some(content) = item["content"].as_str().filter(|s| !s.trim().is_empty()) else {
            tracing::warn!(source_id = %source.id, %id, "custom item 缺少 content，跳过");
            continue;
        };
        let title = item["title"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id);
        let mime = item["mime"].as_str().unwrap_or("text/markdown");
        let doc_time = item["doc_time"]
            .as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.with_timezone(&Utc));
        let filename = ensure_extension(title, mime);
        let key = format!("custom:{id}");
        let action = ingest_item(
            state,
            source.kb_id,
            source.id,
            &key,
            &filename,
            mime,
            content.as_bytes(),
            doc_time,
        )
        .await?;
        match action {
            IngestAction::Created | IngestAction::Updated => changed += 1,
            _ => {}
        }
        stats.absorb(action);
        seen_keys.push(key);
    }
    // 增量响应（?since=）里缺席≠删除，不做全集对账；但：
    // 1) 再次出现的条目摘掉 missing 标记（失而复得）
    // 2) 显式墓碑 deleted[] 才标"不在来源中"——删不删文档由用户在 UI 决定
    if !seen_keys.is_empty() {
        utopia_store::documents::clear_missing_keys(&state.pool, source.id, &seen_keys)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
    }
    let tombstones: Vec<String> = body["deleted"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(|id| format!("custom:{}", id.trim()))
                .collect()
        })
        .unwrap_or_default();
    if !tombstones.is_empty() {
        let n = utopia_store::documents::mark_missing_keys(&state.pool, source.id, &tombstones)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        tracing::info!(source_id = %source.id, count = n, "custom 墓碑：标记不在来源中");
    }
    Ok(stats)
}

/// 对象存储同步：列前缀下的对象，逐个摄入。
///
/// `external_key` 用 `s3://bucket/key`，跟 `file:///` 与页面 URL 同一个约定：
/// 出处自描述。换了前缀但内容没变时，`ingest_item` 会认成「搬家」而不是新增，
/// 不会重跑一遍抽取。
///
/// **`doc_time` 取 `LastModified`，而它是写入时刻不是文档自身的时间。**
/// 一份 2019 年的合同今天传上去，时间线上会落在今天。对象存储没有更好的
/// 来源——除非文件名或正文里带日期，而那是抽取器的活。这一条与 `url` 源
/// 同病：`0013` 的第一条判据在这里只满足一半。
async fn sync_object_storage(state: &AppState, source: &Source) -> anyhow::Result<SyncStats> {
    let bucket = source.config["bucket"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("{} source is missing config.bucket", source.kind))?;
    let prefix = source.config["prefix"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let store = crate::object_storage::client(&source.kind, &source.config)?;
    let (objects, truncated) =
        crate::object_storage::fetch(&source.kind, store.as_ref(), bucket, prefix).await?;

    // 到顶不是错误，但必须说出来——否则「同步成功」下面藏着没进来的东西，
    // 而那正是 0005 说的失败无声
    if truncated {
        tracing::warn!(
            %bucket, prefix = prefix.unwrap_or(""),
            "对象数到达单次上限，其余留给下一次同步"
        );
    }

    let mut stats = SyncStats::default();
    for obj in objects {
        // **不猜 mime。** `utopia_ingest::parse` 先看魔数、再看扩展名，
        // 注释写着「扩展名可能撒谎」——在这里按文件名猜一个，只是多一个
        // 会撒谎的来源，而且要为此多一个依赖。`octet-stream` 是诚实的：
        // 我们拿到的就是一串字节，没看过里面是什么。
        let action = ingest_item(
            state,
            source.kb_id,
            source.id,
            &obj.external_key,
            &obj.filename,
            "application/octet-stream",
            &obj.bytes,
            obj.last_modified,
        )
        .await?;
        stats.absorb(action);
    }
    Ok(stats)
}

/// WebDAV 同步：逐层走目录，把文件摄进来。
///
/// `external_key` 用 `webdav://host/path`——同一台网盘换了挂载点仍是同一份
/// 文件，而不同网盘上的同名路径是两份。
async fn sync_webdav(state: &AppState, source: &Source) -> anyhow::Result<SyncStats> {
    let base = source.config["base_url"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("webdav source is missing config.base_url"))?;
    let root = source.config["path"].as_str().map(str::trim).unwrap_or("/");
    let user = source.config["username"].as_str().map(str::trim);
    let pass = source.config["password"].as_str().map(str::trim);
    let auth = match (user, pass) {
        (Some(u), Some(p)) if !u.is_empty() => Some((u, p)),
        _ => None,
    };

    let http = crate::http_fetch::client_for(
        &reqwest::Url::parse(base).map_err(|e| anyhow::anyhow!("Invalid base_url: {e}"))?,
        crate::http_fetch::Reach::Operator,
        crate::http_fetch::Limits::default().with_overall(std::time::Duration::from_secs(60)),
    )
    .await?;
    let (files, truncated) = crate::webdav::fetch(&http, base, root, auth).await?;
    if truncated {
        tracing::warn!(base, root, "文件数到达单次上限，其余留给下一次同步");
    }

    let mut stats = SyncStats::default();
    for f in files {
        // 不猜 mime，理由同对象存储：解析先看魔数
        let action = ingest_item(
            state,
            source.kb_id,
            source.id,
            &f.external_key,
            &f.filename,
            "application/octet-stream",
            &f.bytes,
            f.last_modified,
        )
        .await?;
        stats.absorb(action);
    }
    Ok(stats)
}

/// Notion 同步：把 integration 能看见的页面摄进来。
///
/// `doc_time` 取 `last_edited_time`——**这是页面自己的编辑时刻**，比对象存储
/// 那边的写入时刻实在：一份 2019 年的合同今天传进 S3 会落在今天，而 Notion
/// 页面的编辑时刻就是它内容变化的时刻。
async fn sync_notion(state: &AppState, source: &Source) -> anyhow::Result<SyncStats> {
    let token = source.config["token"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("notion source is missing config.token"))?;
    let query = source.config["query"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let (pages, truncated, unread) = crate::notion::fetch(token, query).await?;
    if truncated {
        tracing::warn!("页面数到达单次上限，其余留给下一次同步");
    }

    let mut stats = SyncStats::default();
    for p in pages {
        let action = ingest_item(
            state,
            source.kb_id,
            source.id,
            &p.external_key,
            &p.filename,
            "text/markdown",
            p.text.as_bytes(),
            p.last_edited,
        )
        .await?;
        stats.absorb(action);
    }
    // 读得出来的页已经进库了；读不出来的那几页让这一轮记成失败并点名，
    // 不然它们停在旧版本上没有人知道
    if !unread.is_empty() {
        anyhow::bail!(
            "{} Notion page(s) synced; {} could not be read and keep their stored content: {}",
            stats.total(),
            unread.len(),
            unread
                .iter()
                .take(3)
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join("; ")
        );
    }
    Ok(stats)
}

/// Google Drive 同步：走遍选中的文件夹，把读得出来的文件摄进来（0074）。
///
/// `doc_time` 取 `modifiedTime`，理由同 Notion：那是内容最后一次改动的时刻。
/// 标记没变、文档还在的文件连下载都省了，见 `google_drive` 的模块注释。
///
/// **对账只在遍历完整时做**：列表到了上限、或有选中的文件夹打不开时，没看见的东西
/// 不等于没了，只把这一轮看见的摘掉 missing 标记。下载到了上限不影响对账：列表是全的。
///
/// 没走完的这一轮（列表到顶、下载到顶、有打不开或读不出的）都报失败并说明缘由，
/// 不报成功——「同步成功」下面不能藏着没进来的东西
async fn sync_google_drive(state: &AppState, source: &Source) -> anyhow::Result<SyncStats> {
    use crate::google_drive;

    let refresh = source.config["refresh_token"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "google_drive source is not connected: connect a Google account in its settings"
            )
        })?;
    // 读的是连上的那个人的 Drive：他离开了这个库、被降成只读、或账号停用了，
    // 这份授权就不再替库读东西，等库里的人重连
    let connector = match google_drive::connected_by(&source.config) {
        Some(id) => utopia_store::accounts::find_user_by_id(&state.pool, id).await?,
        None => None,
    };
    let access = match connector {
        Some(user) => {
            utopia_store::access::require_kb(&state.pool, &user, source.kb_id, Role::Editor).await
        }
        None => Err(AppError::NotFound),
    };
    let still_editor = match access {
        Ok(_) => true,
        Err(AppError::NotFound | AppError::Forbidden) => false,
        Err(e) => return Err(e.into()),
    };
    anyhow::ensure!(
        still_editor,
        "the person who connected this Google Drive is no longer an editor of this knowledge base: reconnect it in the source settings"
    );
    let cfg = google_drive::oauth_config().ok_or_else(|| {
        anyhow::anyhow!(
            "Google Drive is not configured on this server (UTOPIA_GOOGLE_DRIVE_CLIENT_ID)"
        )
    })?;
    let folders = google_drive::selected_folders(&source.config);
    if folders.is_empty() {
        anyhow::bail!("google_drive source has no folders selected");
    }

    let drive = google_drive::Drive::connect(&cfg, refresh).await?;
    sync_google_drive_with_client(state, source, &drive, &folders).await
}

pub(crate) async fn sync_google_drive_with_client(
    state: &AppState,
    source: &Source,
    drive: &crate::google_drive::Drive,
    folders: &[String],
) -> anyhow::Result<SyncStats> {
    use crate::google_drive;

    let listing = drive.walk(folders).await?;
    let known = google_drive::markers(&state.pool, source.id).await?;
    let mut stats = SyncStats::default();
    let mut seen_keys = Vec::with_capacity(listing.files.len());
    let mut seen_ids = Vec::with_capacity(listing.files.len());
    let mut unread: Vec<String> = Vec::new();
    let mut downloads = 0usize;
    let mut deferred = 0usize;
    for f in &listing.files {
        let key = f.external_key();
        seen_keys.push(key.clone());
        seen_ids.push(f.id.clone());
        let marker = f.marker();
        if known.get(&f.id) == Some(&marker) {
            let live = utopia_store::documents::find_by_external_key(&state.pool, source.id, &key)
                .await?
                .is_some_and(|d| d.deleted_at.is_none());
            if live {
                continue;
            }
        }
        if downloads == google_drive::MAX_DOWNLOADS_PER_SYNC {
            deferred += 1;
            continue;
        }
        downloads += 1;
        // 读不出来的文件跳过，库里已有的原样留着，其余照常同步——同 Notion
        let content = match drive.content(f).await {
            Ok(c) => c,
            Err(error) => {
                tracing::warn!(id = %f.id, error = %format!("{error:#}"), "google drive file could not be read, leaving the stored document as it is");
                unread.push(format!("{}: {error:#}", f.name));
                continue;
            }
        };
        let outcome = ingest_item_with_outcome(
            state,
            source.kb_id,
            source.id,
            &key,
            Identity::StableId,
            &content.filename,
            content.mime,
            &content.bytes,
            f.modified,
        )
        .await?;
        google_drive::remember(&state.pool, source.id, &f.id, &marker).await?;
        stats.absorb(outcome.action);
    }

    if listing.truncated || !listing.unreachable.is_empty() {
        utopia_store::documents::clear_missing_keys(&state.pool, source.id, &seen_keys).await?;
    } else {
        utopia_store::documents::reconcile_missing(&state.pool, source.id, &seen_keys).await?;
        google_drive::forget_others(&state.pool, source.id, &seen_ids).await?;
    }

    let mut gaps: Vec<String> = Vec::new();
    if !listing.unreachable.is_empty() {
        gaps.push(format!(
            "{} selected folder(s) could not be opened (deleted, or no longer shared with the connected account): {}",
            listing.unreachable.len(),
            listing.unreachable.join(", ")
        ));
    }
    if !unread.is_empty() {
        gaps.push(format!(
            "{} could not be read and keep their stored content: {}",
            unread.len(),
            unread
                .iter()
                .take(3)
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    if !listing.broken_shortcuts.is_empty() {
        gaps.push(format!(
            "{} shortcut(s) point to files the connected account cannot open: {}",
            listing.broken_shortcuts.len(),
            listing
                .broken_shortcuts
                .iter()
                .take(3)
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    if listing.truncated {
        gaps.push(
            "the folders go deeper or hold more files than one walk lists, so the rest were not looked at"
                .into(),
        );
    }
    if deferred > 0 {
        gaps.push(format!(
            "{deferred} more file(s) wait for the next sync (at most {} downloads per run)",
            google_drive::MAX_DOWNLOADS_PER_SYNC
        ));
    }
    anyhow::ensure!(
        gaps.is_empty(),
        "{} file(s) synced; {}",
        stats.total(),
        gaps.join("; ")
    );
    Ok(stats)
}

/// 标题无扩展名时按 mime 补一个，接入解析矩阵的分派。
fn ensure_extension(title: &str, mime: &str) -> String {
    let has_ext = title
        .rsplit('.')
        .next()
        .map(|e| e.len() <= 5 && e.len() >= 2 && !e.contains(' '))
        .unwrap_or(false)
        && title.contains('.');
    if has_ext {
        return title.to_string();
    }
    let ext = if mime.contains("html") {
        "html"
    } else if mime.contains("plain") {
        "txt"
    } else {
        "md"
    };
    format!("{title}.{ext}")
}

#[cfg(test)]
mod tests {
    use super::{
        bound_rss_identity, has_usable_rss_content, rss_entry_key, RSS_EXTERNAL_KEY_MAX_BYTES,
    };

    #[test]
    fn summary_only_does_not_make_an_rss_entry_hydratable_without_an_article_link() {
        assert!(!has_usable_rss_content(false, None));
        assert!(has_usable_rss_content(false, Some("https://example.com/a")));
        assert!(has_usable_rss_content(true, None));
    }

    #[test]
    fn overlong_rss_identity_is_hashed_without_prefix_collisions_from_truncation() {
        let first = "a".repeat(RSS_EXTERNAL_KEY_MAX_BYTES) + "-one";
        let second = "a".repeat(RSS_EXTERNAL_KEY_MAX_BYTES) + "-two";
        let first = bound_rss_identity(&first);
        let second = bound_rss_identity(&second);
        assert_ne!(first, second);
        assert!(first.len() < RSS_EXTERNAL_KEY_MAX_BYTES);
    }

    #[test]
    fn parser_leaves_missing_entry_ids_empty_for_application_fallback() {
        let feed = feed_rs::parser::Builder::new()
            .id_generator(|_, _, _| String::new())
            .build()
            .parse(
                &br#"<?xml version="1.0"?><rss version="2.0"><channel><title>Test</title><link>https://example.com/</link><description>Test</description><item><title>Original</title><description>Summary</description></item></channel></rss>"#[..],
            )
            .expect("test feed should parse");
        let entry = &feed.entries[0];
        assert!(entry.id.is_empty());
        assert!(rss_entry_key(entry, None).is_none());
        assert!(rss_entry_key(entry, Some("https://example.com/article")).is_some());
    }
}

#[cfg(test)]
#[path = "source_filename_tests.rs"]
mod source_filename_tests;

#[cfg(test)]
#[path = "github_sync_tests.rs"]
mod github_sync_tests;

#[cfg(test)]
#[path = "github_host_tests.rs"]
mod github_host_tests;
#[cfg(test)]
#[path = "github_repo_sync_tests.rs"]
mod github_repo_sync_tests;
#[cfg(test)]
#[path = "gitlab_issues_sync_tests.rs"]
mod gitlab_issues_sync_tests;
#[cfg(test)]
#[path = "gitlab_repo_sync_tests.rs"]
mod gitlab_repo_sync_tests;
