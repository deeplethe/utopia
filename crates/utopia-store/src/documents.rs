use chrono::{DateTime, Utc};
use pgvector::Vector;
use serde::Serialize;
use sqlx::{PgPool, Postgres, Transaction};
use utopia_core::models::{ChunkView, Document, DocumentPage, SourcedChunk};
use utopia_core::{AppError, AppResult};
use utopia_ingest::ChunkPiece;
use uuid::Uuid;

#[allow(clippy::too_many_arguments)]
pub async fn create(
    pool: &PgPool,
    kb_id: Uuid,
    filename: &str,
    mime: &str,
    size_bytes: i64,
    sha256: &str,
    source_id: Option<Uuid>,
    doc_time: Option<chrono::DateTime<chrono::Utc>>,
    external_key: Option<&str>,
) -> AppResult<Document> {
    create_with_time_source(
        pool,
        kb_id,
        filename,
        mime,
        size_bytes,
        sha256,
        source_id,
        doc_time,
        "source",
        external_key,
    )
    .await
}

/// 正文识别只属于文件上传；JSON ingest 和同步传来的日期仍用原来的 source 语义。
#[allow(clippy::too_many_arguments)]
pub async fn create_from_upload(
    pool: &PgPool,
    kb_id: Uuid,
    filename: &str,
    mime: &str,
    size_bytes: i64,
    sha256: &str,
    source_id: Option<Uuid>,
    content_time: Option<DateTime<Utc>>,
) -> AppResult<Document> {
    let mut tx = pool.begin().await?;
    let deleted: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM documents
          WHERE kb_id = $1 AND sha256 = $2 AND deleted_at IS NOT NULL AND purged_at IS NULL",
    )
    .bind(kb_id)
    .bind(sha256)
    .fetch_optional(&mut *tx)
    .await?;
    let document = if let Some(id) = deleted {
        let document = restore_tx(&mut tx, kb_id, id).await?;
        crate::jobs::enqueue_with_max_attempts_tx(
            &mut tx,
            "process_document",
            serde_json::json!({ "document_id": id }),
            3,
        )
        .await?;
        document
    } else {
        create_with_version_and_processing_on(
            &mut tx,
            kb_id,
            filename,
            mime,
            size_bytes,
            sha256,
            source_id,
            content_time,
            "content",
            None,
        )
        .await?
    };
    tx.commit().await?;
    Ok(document)
}

#[allow(clippy::too_many_arguments)]
async fn create_with_time_source(
    pool: &PgPool,
    kb_id: Uuid,
    filename: &str,
    mime: &str,
    size_bytes: i64,
    sha256: &str,
    source_id: Option<Uuid>,
    doc_time: Option<DateTime<Utc>>,
    time_source: &str,
    external_key: Option<&str>,
) -> AppResult<Document> {
    // 同样的内容回来了，而它只是被删过：复活那一篇，而不是撞 (kb_id, sha256) 的唯一
    // 索引报「已存在」。撤销删除的一种自然形态——重传就是「我要它回来」（#268）
    if let Some((id,)) = sqlx::query_as::<_, (Uuid,)>(
        "SELECT id FROM documents
          WHERE kb_id = $1 AND sha256 = $2 AND deleted_at IS NOT NULL AND purged_at IS NULL",
    )
    .bind(kb_id)
    .bind(sha256)
    .fetch_optional(pool)
    .await?
    {
        return restore(pool, kb_id, id).await;
    }
    // 读原文要在版本账本里找到当前摘要：文档和它的第 1 版一起落，缺一不可（#1204 修了
    // 文件上传那条路，JSON 推送走的是这里）
    let mut tx = pool.begin().await?;
    let document: Document = sqlx::query_as(
        "INSERT INTO documents (id, kb_id, filename, mime, size_bytes, sha256, source_id,
                                doc_time, doc_time_source, external_key)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) RETURNING *",
    )
    .bind(Uuid::now_v7())
    .bind(kb_id)
    .bind(filename)
    .bind(mime)
    .bind(size_bytes)
    .bind(sha256)
    .bind(source_id)
    .bind(doc_time)
    // 没有日期就是没有日期：上传的时刻是记录时间，不是文档的日期（0045 决定 3，#714）
    .bind(if doc_time.is_some() {
        time_source
    } else {
        "none"
    })
    .bind(external_key)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| match &e {
        sqlx::Error::Database(db) if db.is_unique_violation() => AppError::Conflict(format!(
            "File already exists (identical content): {filename}"
        )),
        _ => AppError::Db(e),
    })?;
    sqlx::query(
        "INSERT INTO document_versions (id, document_id, version, sha256, size_bytes, doc_time)
         VALUES ($1, $2, 1, $3, $4, $5)",
    )
    .bind(Uuid::now_v7())
    .bind(document.id)
    .bind(sha256)
    .bind(size_bytes)
    .bind(document.doc_time)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(document)
}

#[allow(clippy::too_many_arguments)]
pub async fn create_with_version_and_processing(
    pool: &PgPool,
    kb_id: Uuid,
    filename: &str,
    mime: &str,
    size_bytes: i64,
    sha256: &str,
    source_id: Option<Uuid>,
    doc_time: Option<chrono::DateTime<chrono::Utc>>,
    external_key: Option<&str>,
) -> AppResult<Document> {
    let mut tx = pool.begin().await?;
    let document = create_with_version_and_processing_on(
        &mut tx,
        kb_id,
        filename,
        mime,
        size_bytes,
        sha256,
        source_id,
        doc_time,
        "source",
        external_key,
    )
    .await?;
    tx.commit().await?;
    Ok(document)
}

// Content reads require the current digest in the version ledger. Upload used to
// commit only the document, so a successful upload could never serve its original.
#[allow(clippy::too_many_arguments)]
async fn create_with_version_and_processing_on(
    tx: &mut Transaction<'_, Postgres>,
    kb_id: Uuid,
    filename: &str,
    mime: &str,
    size_bytes: i64,
    sha256: &str,
    source_id: Option<Uuid>,
    doc_time: Option<DateTime<Utc>>,
    time_source: &str,
    external_key: Option<&str>,
) -> AppResult<Document> {
    let document: Document = sqlx::query_as(
        "INSERT INTO documents (id, kb_id, filename, mime, size_bytes, sha256, source_id,
                                doc_time, doc_time_source, external_key)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) RETURNING *",
    )
    .bind(Uuid::now_v7())
    .bind(kb_id)
    .bind(filename)
    .bind(mime)
    .bind(size_bytes)
    .bind(sha256)
    .bind(source_id)
    .bind(doc_time)
    // 没有日期就是没有日期：同步的时刻是记录时间，不是文档的日期（0045 决定 3，#714）
    .bind(if doc_time.is_some() {
        time_source
    } else {
        "none"
    })
    .bind(external_key)
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| match &e {
        sqlx::Error::Database(db) if db.is_unique_violation() => AppError::Conflict(format!(
            "File already exists (identical content): {filename}"
        )),
        _ => AppError::Db(e),
    })?;
    sqlx::query(
        "INSERT INTO document_versions (id, document_id, version, sha256, size_bytes, doc_time)
         VALUES ($1, $2, 1, $3, $4, (SELECT doc_time FROM documents WHERE id = $2))",
    )
    .bind(Uuid::now_v7())
    .bind(document.id)
    .bind(sha256)
    .bind(size_bytes)
    .execute(&mut **tx)
    .await?;
    crate::jobs::enqueue_with_max_attempts_tx(
        tx,
        "process_document",
        serde_json::json!({ "document_id": document.id }),
        3,
    )
    .await?;
    Ok(document)
}

pub async fn replace_content_and_enqueue_processing(
    pool: &PgPool,
    id: Uuid,
    filename: &str,
    mime: &str,
    size_bytes: i64,
    sha256: &str,
    doc_time: Option<chrono::DateTime<chrono::Utc>>,
) -> AppResult<()> {
    let mut tx = pool.begin().await?;
    let exists: Option<(Uuid,)> =
        sqlx::query_as("SELECT id FROM documents WHERE id = $1 AND deleted_at IS NULL FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    if exists.is_none() {
        return Err(AppError::NotFound);
    }
    sqlx::query(
        "UPDATE documents SET filename = $2, mime = $3, size_bytes = $4, sha256 = $5,
                doc_time = COALESCE($6, doc_time),
                doc_time_source = CASE WHEN $6 IS NULL THEN doc_time_source ELSE 'source' END,
                status = 'pending', graph_status = 'none', error = NULL,
                missing_since = NULL, updated_at = now()
         WHERE id = $1",
    )
    .bind(id)
    .bind(filename)
    .bind(mime)
    .bind(size_bytes)
    .bind(sha256)
    .bind(doc_time)
    .execute(&mut *tx)
    .await
    .map_err(|e| match &e {
        sqlx::Error::Database(db) if db.is_unique_violation() => AppError::Conflict(format!(
            "File already exists (identical content): {filename}"
        )),
        _ => AppError::Db(e),
    })?;
    sqlx::query(
        "INSERT INTO document_versions (id, document_id, version, sha256, size_bytes, doc_time)
         VALUES ($1, $2,
                 (SELECT coalesce(max(version), 0) + 1 FROM document_versions WHERE document_id = $2),
                 $3, $4, (SELECT doc_time FROM documents WHERE id = $2))",
    )
    .bind(Uuid::now_v7())
    .bind(id)
    .bind(sha256)
    .bind(size_bytes)
    .execute(&mut *tx)
    .await?;
    crate::jobs::enqueue_with_max_attempts_tx(
        &mut tx,
        "process_document",
        serde_json::json!({ "document_id": id }),
        3,
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn upsert_source_document_tx(
    tx: &mut Transaction<'_, Postgres>,
    kb_id: Uuid,
    source_id: Uuid,
    external_key: &str,
    filename: &str,
    mime: &str,
    size_bytes: i64,
    sha256: &str,
    doc_time: Option<chrono::DateTime<chrono::Utc>>,
) -> AppResult<Document> {
    // Reuse the ordinary restoration transaction (including facts/chunks), not
    // a second RSS-specific tombstone update. The caller owns source fencing.
    let deleted: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM documents WHERE source_id = $1 AND external_key = $2
           AND deleted_at IS NOT NULL AND purged_at IS NULL",
    )
    .bind(source_id)
    .bind(external_key)
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(id) = deleted {
        restore_tx(tx, kb_id, id).await?;
    }
    let existing: Option<Document> = sqlx::query_as(
        "SELECT * FROM documents
          WHERE source_id = $1 AND external_key = $2 AND deleted_at IS NULL
          FOR UPDATE",
    )
    .bind(source_id)
    .bind(external_key)
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(document) = existing {
        if document.sha256 == sha256 {
            return Ok(document);
        }
        sqlx::query(
            "UPDATE documents SET filename = $2, mime = $3, size_bytes = $4, sha256 = $5,
                    doc_time = COALESCE($6, doc_time), status = 'pending', graph_status = 'none',
                    error = NULL, missing_since = NULL, updated_at = now()
             WHERE id = $1",
        )
        .bind(document.id)
        .bind(filename)
        .bind(mime)
        .bind(size_bytes)
        .bind(sha256)
        .bind(doc_time)
        .execute(&mut **tx)
        .await?;
        sqlx::query(
            "INSERT INTO document_versions (id, document_id, version, sha256, size_bytes, doc_time)
             VALUES ($1, $2,
                     (SELECT coalesce(max(version), 0) + 1 FROM document_versions WHERE document_id = $2),
                     $3, $4, (SELECT doc_time FROM documents WHERE id = $2))",
        )
        .bind(Uuid::now_v7())
        .bind(document.id)
        .bind(sha256)
        .bind(size_bytes)
        .execute(&mut **tx)
        .await?;
        crate::jobs::enqueue_with_max_attempts_tx(
            tx,
            "process_document",
            serde_json::json!({ "document_id": document.id }),
            3,
        )
        .await?;
        return Ok(sqlx::query_as("SELECT * FROM documents WHERE id = $1")
            .bind(document.id)
            .fetch_one(&mut **tx)
            .await?);
    }

    if let Some(document) = sqlx::query_as::<_, Document>(
        "SELECT * FROM documents
          WHERE source_id = $1 AND external_key IS NULL AND filename = $2
            AND deleted_at IS NULL LIMIT 1 FOR UPDATE",
    )
    .bind(source_id)
    .bind(filename)
    .fetch_optional(&mut **tx)
    .await?
    {
        sqlx::query("UPDATE documents SET external_key = $2, updated_at = now() WHERE id = $1")
            .bind(document.id)
            .bind(external_key)
            .execute(&mut **tx)
            .await?;
        if document.sha256 != sha256 {
            sqlx::query(
                "UPDATE documents SET filename = $2, mime = $3, size_bytes = $4, sha256 = $5,
                        doc_time = COALESCE($6, doc_time), status = 'pending', graph_status = 'none',
                        error = NULL, missing_since = NULL, updated_at = now()
                 WHERE id = $1",
            )
            .bind(document.id)
            .bind(filename)
            .bind(mime)
            .bind(size_bytes)
            .bind(sha256)
            .bind(doc_time)
            .execute(&mut **tx)
            .await?;
            sqlx::query(
                "INSERT INTO document_versions (id, document_id, version, sha256, size_bytes, doc_time)
                 VALUES ($1, $2,
                         (SELECT coalesce(max(version), 0) + 1 FROM document_versions WHERE document_id = $2),
                         $3, $4, (SELECT doc_time FROM documents WHERE id = $2))",
            )
            .bind(Uuid::now_v7())
            .bind(document.id)
            .bind(sha256)
            .bind(size_bytes)
            .execute(&mut **tx)
            .await?;
            crate::jobs::enqueue_with_max_attempts_tx(
                tx,
                "process_document",
                serde_json::json!({ "document_id": document.id }),
                3,
            )
            .await?;
        }
        return Ok(sqlx::query_as("SELECT * FROM documents WHERE id = $1")
            .bind(document.id)
            .fetch_one(&mut **tx)
            .await?);
    }

    let document: Document = sqlx::query_as(
        "INSERT INTO documents (id, kb_id, filename, mime, size_bytes, sha256, source_id,
                                doc_time, doc_time_source, external_key)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) RETURNING *",
    )
    .bind(Uuid::now_v7())
    .bind(kb_id)
    .bind(filename)
    .bind(mime)
    .bind(size_bytes)
    .bind(sha256)
    .bind(source_id)
    .bind(doc_time)
    // 没有日期就是没有日期：同步的时刻是记录时间，不是文档的日期（0045 决定 3，#714）
    .bind(if doc_time.is_some() { "source" } else { "none" })
    .bind(external_key)
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| match &e {
        sqlx::Error::Database(db) if db.is_unique_violation() => AppError::Conflict(format!(
            "File already exists (identical content): {filename}"
        )),
        _ => AppError::Db(e),
    })?;
    sqlx::query(
        "INSERT INTO document_versions (id, document_id, version, sha256, size_bytes, doc_time)
         VALUES ($1, $2, 1, $3, $4, (SELECT doc_time FROM documents WHERE id = $2))",
    )
    .bind(Uuid::now_v7())
    .bind(document.id)
    .bind(sha256)
    .bind(size_bytes)
    .execute(&mut **tx)
    .await?;
    crate::jobs::enqueue_with_max_attempts_tx(
        tx,
        "process_document",
        serde_json::json!({ "document_id": document.id }),
        3,
    )
    .await?;
    Ok(document)
}

/// 文库一页，**带筛选与统计**。
///
/// 从前是 `SELECT * FROM documents WHERE kb_id = $1` 不带上限、前端客户端分页。
/// 27 篇没事，两万篇会把整张表打进浏览器；而客户端筛选还有个更隐蔽的毛病——
/// 它只筛得到已经拿下来的那些。
///
/// 统计单独算，而且**只按来源作用域算，不受名字/状态筛选影响**：
/// 「这个来源里有几篇可抽」是那两个批量按钮的作用范围，跟你此刻在搜什么无关。
#[allow(clippy::too_many_arguments)]
pub async fn page(
    pool: &PgPool,
    kb_id: Uuid,
    // None = 全部；Some(None) = 只看没有来源的；Some(Some(id)) = 某个来源
    source: Option<Option<Uuid>>,
    q: Option<&str>,
    graph_status: Option<&str>,
    // true = 「已删除」视图：只列墓碑（删了、没清的）；false = 活着的
    deleted: bool,
    limit: i64,
    offset: i64,
) -> AppResult<DocumentPage> {
    // 三个筛选都写成「参数为空就不生效」，一条 SQL 覆盖全部组合。
    // `$2 = 'any'` 那一支是「不按来源筛」，`'none'` 是「只看没有来源的」——
    // 用两个哨兵字符串而不是两个可空参数，因为 NULL 在这里有歧义：
    // 它既可能是「不筛」，也可能是「筛出 source_id IS NULL 的」
    const WHERE: &str = "WHERE kb_id = $1
           AND (($5::bool AND deleted_at IS NOT NULL AND purged_at IS NULL)
                OR (NOT $5::bool AND deleted_at IS NULL))
           AND ($2 = 'any'
                OR ($2 = 'none' AND source_id IS NULL)
                OR source_id::text = $2)
           AND ($3::text IS NULL OR filename ILIKE '%' || $3 || '%')
           AND ($4::text IS NULL OR graph_status = $4)";
    let scope = match source {
        None => "any".to_string(),
        Some(None) => "none".to_string(),
        Some(Some(id)) => id.to_string(),
    };

    let docs: Vec<Document> = sqlx::query_as(&format!(
        "SELECT * FROM documents {WHERE}
         ORDER BY (CASE WHEN $5::bool THEN deleted_at ELSE created_at END) DESC, id DESC
         LIMIT $6 OFFSET $7"
    ))
    .bind(kb_id)
    .bind(&scope)
    .bind(q)
    .bind(graph_status)
    .bind(deleted)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;

    let (total,): (i64,) = sqlx::query_as(&format!("SELECT count(*) FROM documents {WHERE}"))
        .bind(kb_id)
        .bind(&scope)
        .bind(q)
        .bind(graph_status)
        .bind(deleted)
        .fetch_one(pool)
        .await?;

    // 统计只按来源作用域算：那两个批量按钮作用于整个来源，不是你搜出来的那几条。
    // 四个数各对应一列：`ready` 是摄入（`status`），后三个是抽取（`graph_status`）。
    // 两个维度不能相加——一篇「摄入已完成、图谱还在抽」的文档两边都占，进度条若拿
    // `ready + extracting` 当分母，两篇文档会显示成 2 / 4
    let stats: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT
           count(*) FILTER (WHERE status = 'ready'),
           count(*) FILTER (WHERE graph_status = 'done'),
           count(*) FILTER (WHERE graph_status IN ('queued', 'extracting')),
           count(*) FILTER (WHERE graph_status = 'failed')
         FROM documents
         WHERE kb_id = $1 AND deleted_at IS NULL
           AND ($2 = 'any'
                OR ($2 = 'none' AND source_id IS NULL)
                OR source_id::text = $2)",
    )
    .bind(kb_id)
    .bind(&scope)
    .fetch_one(pool)
    .await?;

    // 墓碑数是整库的：左栏那一行不随作用域变
    let (deleted_total,): (i64,) = sqlx::query_as(
        "SELECT count(*) FROM documents
          WHERE kb_id = $1 AND deleted_at IS NOT NULL AND purged_at IS NULL",
    )
    .bind(kb_id)
    .fetch_one(pool)
    .await?;

    Ok(DocumentPage {
        docs,
        total,
        ready: stats.0,
        done: stats.1,
        extracting: stats.2,
        failed: stats.3,
        deleted: deleted_total,
    })
}

/// 这个来源（或整库）里抽取失败的文档 id。**一键重试要的就是这份名单**。
pub async fn failed_ids(
    pool: &PgPool,
    kb_id: Uuid,
    source: Option<Option<Uuid>>,
) -> AppResult<Vec<Uuid>> {
    let scope = match source {
        None => "any".to_string(),
        Some(None) => "none".to_string(),
        Some(Some(id)) => id.to_string(),
    };
    Ok(sqlx::query_scalar(
        "SELECT id FROM documents
          WHERE kb_id = $1 AND deleted_at IS NULL AND graph_status = 'failed'
            AND ($2 = 'any'
                 OR ($2 = 'none' AND source_id IS NULL)
                 OR source_id::text = $2)",
    )
    .bind(kb_id)
    .bind(&scope)
    .fetch_all(pool)
    .await?)
}

pub async fn get(pool: &PgPool, id: Uuid) -> AppResult<Document> {
    sqlx::query_as("SELECT * FROM documents WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or(AppError::NotFound)
}

/// 一次处理的输入；版本号区分内容 A → B → A，不能只比较 SHA。
pub struct ProcessingInput {
    pub document: Document,
    pub version: i32,
}

pub async fn processing_input(pool: &PgPool, id: Uuid) -> AppResult<ProcessingInput> {
    let mut tx = pool.begin().await?;
    let document = sqlx::query_as("SELECT * FROM documents WHERE id = $1 FOR NO KEY UPDATE")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(AppError::NotFound)?;
    let version = processing_version_tx(&mut tx, id).await?;
    tx.commit().await?;
    Ok(ProcessingInput { document, version })
}

async fn processing_version_tx(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> AppResult<i32> {
    Ok(sqlx::query_scalar(
        "SELECT coalesce(max(version), 0) FROM document_versions WHERE document_id = $1",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await?)
}

/// 锁后再读版本：等待内容更新的事务提交后，要看到它刚追加的版本。
async fn lock_processing_input_tx(
    tx: &mut Transaction<'_, Postgres>,
    input: &ProcessingInput,
) -> AppResult<bool> {
    let current: Option<(String, bool)> = sqlx::query_as(
        "SELECT sha256, deleted_at IS NOT NULL FROM documents WHERE id = $1 FOR NO KEY UPDATE",
    )
    .bind(input.document.id)
    .fetch_optional(&mut **tx)
    .await?;
    if !matches!(current, Some((ref sha, false)) if sha == &input.document.sha256) {
        return Ok(false);
    }
    Ok(processing_version_tx(tx, input.document.id).await? == input.version)
}

pub async fn processing_is_current(pool: &PgPool, input: &ProcessingInput) -> AppResult<bool> {
    let mut tx = pool.begin().await?;
    let current = lock_processing_input_tx(&mut tx, input).await?;
    tx.commit().await?;
    Ok(current)
}

/// A recorded original, with only the facts the ingestion ledger guarantees.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct DocumentVersion {
    pub version: i32,
    pub sha256: String,
    pub size_bytes: i64,
    pub ingested_at: DateTime<Utc>,
}

/// Every retained original version, oldest first.
///
/// This deliberately includes soft-deleted documents: their bytes remain part
/// of the auditable record until the separate purge action removes them.
pub async fn versions(pool: &PgPool, id: Uuid) -> AppResult<Vec<DocumentVersion>> {
    Ok(sqlx::query_as(
        "SELECT version, sha256, size_bytes, ingested_at
           FROM document_versions WHERE document_id = $1 ORDER BY version",
    )
    .bind(id)
    .fetch_all(pool)
    .await?)
}

/// 按 kb 收窄的取文档。**id 由模型给出时只能走这一支**：`get` 只按 id 查，
/// 一个别的库的 id 照样查得到。
pub async fn find_in_kb(pool: &PgPool, kb_id: Uuid, id: Uuid) -> AppResult<Option<Document>> {
    Ok(sqlx::query_as(
        "SELECT * FROM documents WHERE id = $1 AND kb_id = $2 AND deleted_at IS NULL",
    )
    .bind(id)
    .bind(kb_id)
    .fetch_optional(pool)
    .await?)
}

/// 按来源内逻辑身份查文档（同步三路判定用）。
pub async fn find_by_external_key(
    pool: &PgPool,
    source_id: Uuid,
    external_key: &str,
) -> AppResult<Option<Document>> {
    Ok(
        sqlx::query_as("SELECT * FROM documents WHERE source_id = $1 AND external_key = $2")
            .bind(source_id)
            .bind(external_key)
            .fetch_optional(pool)
            .await?,
    )
}

/// 按来源 + 内容哈希查文档（改名/移动识别用）。
pub async fn find_by_source_sha(
    pool: &PgPool,
    source_id: Uuid,
    sha256: &str,
) -> AppResult<Option<Document>> {
    Ok(sqlx::query_as(
        "SELECT * FROM documents
              WHERE source_id = $1 AND sha256 = $2 AND deleted_at IS NULL LIMIT 1",
    )
    .bind(source_id)
    .bind(sha256)
    .fetch_optional(pool)
    .await?)
}

/// 库里占着这份内容的那篇文档（`documents_kb_sha_idx` 管的范围：未清除的，含回收站里的）。
pub async fn find_by_kb_sha(
    pool: &PgPool,
    kb_id: Uuid,
    sha256: &str,
) -> AppResult<Option<Document>> {
    Ok(sqlx::query_as(
        "SELECT * FROM documents WHERE kb_id = $1 AND sha256 = $2 AND purged_at IS NULL",
    )
    .bind(kb_id)
    .bind(sha256)
    .fetch_optional(pool)
    .await?)
}

/// 迁移前的历史文档（无 external_key）按文件名认领——0008 之前建的行的一次性兜底。
pub async fn find_legacy_by_filename(
    pool: &PgPool,
    source_id: Uuid,
    filename: &str,
) -> AppResult<Option<Document>> {
    Ok(sqlx::query_as(
        "SELECT * FROM documents
         WHERE source_id = $1 AND external_key IS NULL AND filename = $2
           AND deleted_at IS NULL LIMIT 1",
    )
    .bind(source_id)
    .bind(filename)
    .fetch_optional(pool)
    .await?)
}

/// 给历史文档补上逻辑身份。
pub async fn adopt_external_key(pool: &PgPool, id: Uuid, external_key: &str) -> AppResult<()> {
    sqlx::query("UPDATE documents SET external_key = $2, updated_at = now() WHERE id = $1")
        .bind(id)
        .bind(external_key)
        .execute(pool)
        .await?;
    Ok(())
}

/// 文档的时间语境（0045 决定 3）：它自己的日期、它定义的期间与历法、叙述设下的锚点。
/// 服务端边抽取边填、整份覆盖；`time_context_at` 记最近一次写下它的时刻，后来的重新解算
/// 拿它当输入
pub async fn set_time_context(
    pool: &PgPool,
    id: Uuid,
    context: &serde_json::Value,
) -> AppResult<()> {
    sqlx::query(
        "UPDATE documents SET time_context = $2, time_context_at = now(), updated_at = now()
          WHERE id = $1",
    )
    .bind(id)
    .bind(context)
    .execute(pool)
    .await?;
    Ok(())
}

/// 文档自己的日期，从正文里读出来的（0045 决定 3）：`doc_time_source = 'content'`。
/// 只有正文或来源系统给的日期算文档的日期（[`Document::dated_at`]）；上传时刻不进这里
pub async fn set_content_date(pool: &PgPool, id: Uuid, date: DateTime<Utc>) -> AppResult<()> {
    sqlx::query(
        "UPDATE documents SET doc_time = $2, doc_time_source = 'content', updated_at = now()
          WHERE id = $1",
    )
    .bind(id)
    .bind(date)
    .execute(pool)
    .await?;
    Ok(())
}

/// 移动/改名：同内容换了路径，只更新身份，不重跑管道。
pub async fn update_location(
    pool: &PgPool,
    id: Uuid,
    filename: &str,
    external_key: &str,
) -> AppResult<()> {
    sqlx::query(
        "UPDATE documents SET filename = $2, external_key = $3, missing_since = NULL,
                updated_at = now() WHERE id = $1",
    )
    .bind(id)
    .bind(filename)
    .bind(external_key)
    .execute(pool)
    .await?;
    Ok(())
}

/// 记录一个内容版本（版本号自增）。
pub async fn record_version(
    pool: &PgPool,
    document_id: Uuid,
    sha256: &str,
    size_bytes: i64,
) -> AppResult<()> {
    let mut tx = pool.begin().await?;
    // 版本追加也要和处理回写互斥，外键的 KEY SHARE 锁不会挡住它。
    sqlx::query("SELECT id FROM documents WHERE id = $1 FOR NO KEY UPDATE")
        .bind(document_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO document_versions (id, document_id, version, sha256, size_bytes, doc_time)
         VALUES ($1, $2,
                 (SELECT coalesce(max(version), 0) + 1 FROM document_versions WHERE document_id = $2),
                 $3, $4, (SELECT doc_time FROM documents WHERE id = $2))",
    )
    .bind(Uuid::now_v7())
    .bind(document_id)
    .bind(sha256)
    .bind(size_bytes)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// 全集对账（仅适用于能看到来源完整现状的类型，如 url 的配置列表）：
/// 本轮见到的 key 清除 missing 标记，没见到的打上标记。
/// rss（滑动窗口）与 custom 的增量响应（?since=）不可用此函数——缺席≠删除。
pub async fn reconcile_missing(
    pool: &PgPool,
    source_id: Uuid,
    seen_keys: &[String],
) -> AppResult<()> {
    clear_missing_keys(pool, source_id, seen_keys).await?;
    sqlx::query(
        "UPDATE documents SET missing_since = now(), updated_at = now()
         WHERE source_id = $1 AND missing_since IS NULL
           AND external_key IS NOT NULL AND NOT (external_key = ANY($2))",
    )
    .bind(source_id)
    .bind(seen_keys)
    .execute(pool)
    .await?;
    Ok(())
}

/// 本轮出现的条目清除 missing 标记（条目失而复得）。
pub async fn clear_missing_keys(pool: &PgPool, source_id: Uuid, keys: &[String]) -> AppResult<()> {
    sqlx::query(
        "UPDATE documents SET missing_since = NULL, updated_at = now()
         WHERE source_id = $1 AND missing_since IS NOT NULL AND external_key = ANY($2)",
    )
    .bind(source_id)
    .bind(keys)
    .execute(pool)
    .await?;
    Ok(())
}

/// 显式墓碑（custom 响应的 deleted[]）：来源声明删除才打标，绝不因缺席推断。
pub async fn mark_missing_keys(pool: &PgPool, source_id: Uuid, keys: &[String]) -> AppResult<u64> {
    let res = sqlx::query(
        "UPDATE documents SET missing_since = now(), updated_at = now()
         WHERE source_id = $1 AND missing_since IS NULL AND external_key = ANY($2)",
    )
    .bind(source_id)
    .bind(keys)
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

/// 该来源下所有已标记 missing 的文档 id（批量清理用）。
pub async fn list_missing(pool: &PgPool, source_id: Uuid) -> AppResult<Vec<Uuid>> {
    let rows: Vec<(Uuid,)> = sqlx::query_as(
        "SELECT id FROM documents
          WHERE source_id = $1 AND missing_since IS NOT NULL AND deleted_at IS NULL",
    )
    .bind(source_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

pub async fn set_status(pool: &PgPool, id: Uuid, status: &str) -> AppResult<()> {
    // 重新开始处理：上一次缺的读取模型不再算数，读不出来会再记一次
    sqlx::query(
        "UPDATE documents SET status = $2, error = NULL, reader_needed = NULL, updated_at = now()
          WHERE id = $1",
    )
    .bind(id)
    .bind(status)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_status_if_current(
    pool: &PgPool,
    input: &ProcessingInput,
    status: &str,
) -> AppResult<bool> {
    let mut tx = pool.begin().await?;
    if !lock_processing_input_tx(&mut tx, input).await? {
        return Ok(false);
    }
    sqlx::query(
        "UPDATE documents SET status = $2, error = NULL, reader_needed = NULL, updated_at = now()
          WHERE id = $1",
    )
    .bind(input.document.id)
    .bind(status)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// 当前输入失败才记下原因；缺读取模型时仍按原语义等待配上后重排。
pub async fn set_failed_if_current(
    pool: &PgPool,
    input: &ProcessingInput,
    error: &str,
    reader: Option<&str>,
) -> AppResult<bool> {
    let mut tx = pool.begin().await?;
    if !lock_processing_input_tx(&mut tx, input).await? {
        return Ok(false);
    }
    sqlx::query(
        "UPDATE documents SET status = 'failed', error = $2,
                reader_needed = coalesce($3, reader_needed), reader_task = NULL,
                updated_at = now()
          WHERE id = $1",
    )
    .bind(input.document.id)
    .bind(error)
    .bind(reader)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// 配上了 `reader` 那一种模型：这个工作区里等着它的文档（活着的）重新排进处理队列。
///
/// 一个事务里改状态、排任务，于是不会有「状态改回 pending、任务却没排上」的半截。
/// 返回 (文档, 库)，给调用方逐个推送列表更新
pub async fn requeue_waiting_for_reader(
    pool: &PgPool,
    workspace_id: Uuid,
    reader: &str,
) -> AppResult<Vec<(Uuid, Uuid)>> {
    let mut tx = pool.begin().await?;
    let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "UPDATE documents d SET status = 'pending', error = NULL, reader_needed = NULL,
                reader_task = NULL, updated_at = now()
           FROM knowledge_bases k
          WHERE k.id = d.kb_id AND k.workspace_id = $1
            AND d.reader_needed = $2 AND d.deleted_at IS NULL
         RETURNING d.id, d.kb_id",
    )
    .bind(workspace_id)
    .bind(reader)
    .fetch_all(&mut *tx)
    .await?;
    for (id, _) in &rows {
        crate::jobs::enqueue_with_max_attempts_tx(
            &mut tx,
            "process_document",
            serde_json::json!({ "document_id": id }),
            3,
        )
        .await?;
    }
    tx.commit().await?;
    Ok(rows)
}

/// 正在读这份文件的远端任务（0040 第二刀，形状见迁移 0059）
pub async fn reader_task(pool: &PgPool, id: Uuid) -> AppResult<Option<serde_json::Value>> {
    Ok(
        sqlx::query_scalar("SELECT reader_task FROM documents WHERE id = $1")
            .bind(id)
            .fetch_optional(pool)
            .await?
            .flatten(),
    )
}

/// 记下刚提交的远端任务。**只在没有任务时记得上**：同一份文档被重复排队、两个处理任务
/// 同时交了一份，只有先记上的那个算数，另一个挂回去问它——返回 false
pub async fn claim_reader_task(
    pool: &PgPool,
    id: Uuid,
    task: &serde_json::Value,
) -> AppResult<bool> {
    let done =
        sqlx::query("UPDATE documents SET reader_task = $2 WHERE id = $1 AND reader_task IS NULL")
            .bind(id)
            .bind(task)
            .execute(pool)
            .await?;
    Ok(done.rows_affected() == 1)
}

/// 作废远端任务（读完、换了文件、服务把它忘了）
pub async fn clear_reader_task(pool: &PgPool, id: Uuid) -> AppResult<()> {
    sqlx::query("UPDATE documents SET reader_task = NULL WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn set_ready(pool: &PgPool, id: Uuid, text_len: i32, chunk_count: i32) -> AppResult<()> {
    sqlx::query(
        "UPDATE documents SET status = 'ready', error = NULL, reader_needed = NULL, reader_task = NULL,
                text_len = $2,
                chunk_count = $3, updated_at = now() WHERE id = $1",
    )
    .bind(id)
    .bind(text_len)
    .bind(chunk_count)
    .execute(pool)
    .await?;
    Ok(())
}

/// 就绪、抽取状态和入队一起提交，过期任务不能留下新版的后续工作。
pub async fn finish_processing_if_current(
    pool: &PgPool,
    input: &ProcessingInput,
    text_len: i32,
    chunk_count: i32,
    graph_status: Option<&str>,
) -> AppResult<bool> {
    let mut tx = pool.begin().await?;
    if !lock_processing_input_tx(&mut tx, input).await? {
        return Ok(false);
    }
    sqlx::query(
        "UPDATE documents SET status = 'ready', error = NULL, reader_needed = NULL, reader_task = NULL,
                text_len = $2, chunk_count = $3,
                graph_status = coalesce($4, graph_status),
                graph_error = CASE WHEN $4 IS NULL THEN graph_error ELSE NULL END,
                updated_at = now() WHERE id = $1",
    )
    .bind(input.document.id)
    .bind(text_len)
    .bind(chunk_count)
    .bind(graph_status)
    .execute(&mut *tx)
    .await?;
    if graph_status == Some("queued") {
        crate::jobs::enqueue_extraction_tx(
            &mut tx,
            serde_json::json!({ "document_id": input.document.id }),
        )
        .await?;
    }
    tx.commit().await?;
    Ok(true)
}

/// 一次删除的产出，给审计与界面提示用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeletionReport {
    pub deletion_id: Uuid,
    /// 随之作废的事实：只有「每条出处都已删除」的那些
    pub invalidated_facts: usize,
    pub superseded_chunks: usize,
}

/// 删除一篇文档——**认知轴上的一个事件，不是减法**（#268）。
///
/// 从前这里一句 `DELETE`，外键把分块与证据一并级联掉：事实留在图里、活着、却没了
/// 出处，而隐私政策写着「事实连同其出处保留」。现在文档打墓碑，分块走 `replace_chunks`
/// 用了很久的 `superseded_at`，**什么内容都不清**——原始文件本来也没删过；只作废
/// 「每条出处都已删除」的事实。判据看 `documents.deleted_at` 而不是分块的
/// `superseded_at`：证据停在文档**旧版本**上的事实是 stale，按 `stale_facts` 的规矩
/// 「没再提 ≠ 不成立」，交给人、不作废；只有源本身没了才作废。
///
/// 作废的事实与打标的分块记进 `document_deletions`，[`restore`] 原路读回。
/// `actor` 为 None = 引擎（来源对账的批量清理）
pub async fn delete(
    pool: &PgPool,
    kb_id: Uuid,
    id: Uuid,
    actor: Option<Uuid>,
) -> AppResult<DeletionReport> {
    let mut tx = pool.begin().await?;
    lock_document_source_tx(&mut tx, id).await?;
    let hit = sqlx::query(
        "UPDATE documents SET deleted_at = now(), updated_at = now()
          WHERE id = $1 AND kb_id = $2 AND deleted_at IS NULL",
    )
    .bind(id)
    .bind(kb_id)
    .execute(&mut *tx)
    .await?;
    if hit.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }
    // 排着的抽取任务直接停下：文档已删，认领后也只会空转到结束，白占 worker 名额。
    // 跑着的不动——worker 手里那份到下一个 chunk 才发现文档没了，自己会结束，
    // 这里改了行也停不住它。用 failed 而不是 DELETE：失败任务留痕、看得见停因
    sqlx::query(
        "UPDATE jobs SET status = 'failed', last_error = 'document deleted', updated_at = now()
          WHERE kind = 'extract_document' AND payload->>'document_id' = $1
            AND status = 'queued'",
    )
    .bind(id.to_string())
    .execute(&mut *tx)
    .await?;
    let chunks: Vec<(Uuid,)> = sqlx::query_as(
        "UPDATE chunks SET superseded_at = now()
          WHERE document_id = $1 AND superseded_at IS NULL RETURNING id",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    // 作废的事实可能是别的值的后任：它走了，关在它开始时的前任要重新接上；没作废、只是
    // 少了这份证据的，排序用的日期也可能变。牵连的时间线先按固定顺序锁上，再作废任何一行
    // （与撤回合并同一个顺序，见 temporal 模块头）
    let (cited, timelines) = lock_cited_timelines(&mut tx, kb_id, id, &[]).await?;
    // 先打了墓碑再算：这篇文档此刻已经算「已删除」，所以只剩它作出处的事实才落网；
    // 另一篇活着的文档里也有证据的一条不动——删一份重复上传不该掀掉半张图
    let facts: Vec<(Uuid,)> = sqlx::query_as(
        "UPDATE facts f SET invalidated_at = now()
          WHERE f.kb_id = $1 AND f.invalidated_at IS NULL AND f.id = ANY($3)
            AND EXISTS (SELECT 1 FROM fact_evidence fe
                        WHERE fe.fact_id = f.id AND fe.document_id = $2)
            AND NOT EXISTS (SELECT 1 FROM fact_evidence fe
                            JOIN documents d ON d.id = fe.document_id
                            WHERE fe.fact_id = f.id AND d.deleted_at IS NULL)
            -- 实体的本名不随文档走（0041）：建实体时就记下了这条名字事实，这篇文档只是
            -- 给它补过出处。删掉出处，实体还叫这个名字，名字栏里不能少了它
            AND NOT EXISTS (SELECT 1 FROM relation_types nr
                             JOIN entities ne ON ne.id = f.subject_id
                            WHERE nr.id = f.predicate_id AND nr.builtin AND nr.key = 'known_as'
                              AND lower(f.object_value->>'value') = lower(ne.canonical_name))
          RETURNING f.id",
    )
    .bind(kb_id)
    .bind(id)
    .bind(&cited)
    .fetch_all(&mut *tx)
    .await?;
    let chunk_ids: Vec<Uuid> = chunks.into_iter().map(|(c,)| c).collect();
    let fact_ids: Vec<Uuid> = facts.into_iter().map(|(f,)| f).collect();
    reattest_tx(&mut tx, kb_id, &cited).await?;
    crate::temporal::tidy_timelines_tx(&mut tx, kb_id, &timelines).await?;
    let deletion_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO document_deletions
            (id, kb_id, document_id, deleted_by, invalidated_facts, superseded_chunks,
             external_key, created_at)
         VALUES ($1, $2, $3, $4, $5, $6,
                 (SELECT external_key FROM documents WHERE id = $3), clock_timestamp())",
    )
    .bind(deletion_id)
    .bind(kb_id)
    .bind(id)
    .bind(actor)
    .bind(&fact_ids)
    .bind(&chunk_ids)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(DeletionReport {
        deletion_id,
        invalidated_facts: fact_ids.len(),
        superseded_chunks: chunk_ids.len(),
    })
}

/// 证据文档变了（删了一篇、撤销了删除），把这些事实的见证按还在的证据重算。
///
/// 读路径拿见证当没起点的事实从哪天起成立（`facts_holds_from`），引擎排时间线用的是同一个
/// 日期（`temporal::DATED_AT`）。删掉最早那份文档之后，见证不跟着挪到还在的证据上的话，
/// 前任读到新锚点为止、它却还从旧日期读起，两段叠了一年（#679 第四轮评审）。
///
/// 三种行，三个来处（0064 决定 3、5；0022 修订 2026-10-03）：
///
/// - **开放陈述**：还在的证据里最早的那一条，连同那条日期的名字。每条证据记着它那段原文
///   说话的那一刻（`fact_evidence.attested_at`，时间解析写下的章节日期）；没记的（这一列
///   之前写下的、那篇文档还没再解析过的）按文档自己的日期读，口径同从前的 `DATED_AT`。
///   还在的证据一条带日期的都没有，见证就是空——删掉的那篇文档的日期不再给它作证；
/// - **跟着陈述走的类型化行**（物化出来的、规则算出来的）：来源陈述里最早的那个见证，
///   和物化时同一句（`materialize::sync_typed_attestation`）。它们抄了陈述的证据，所以也在
///   这批里，时间线已经由调用方锁上；
/// - **其余**（人写的、这套分层之前写下的）：还在的文档里最早的文档日期；一份带日期的
///   文档都不剩的保留原值——那是别的来源（人写的）给的日期
async fn reattest_tx(
    tx: &mut Transaction<'_, Postgres>,
    kb_id: Uuid,
    fact_ids: &[Uuid],
) -> AppResult<()> {
    if fact_ids.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "UPDATE facts f SET attested_from = w.at, attested_by = w.by
           FROM (SELECT DISTINCT ON (fe.fact_id) fe.fact_id,
                        COALESCE(fe.attested_at, own.at) AS at,
                        CASE WHEN fe.attested_at IS NOT NULL THEN fe.attested_by END AS by
                   FROM fact_evidence fe
                   JOIN documents d ON d.id = fe.document_id
              LEFT JOIN document_versions v ON v.document_id = fe.document_id
                                           AND v.version = fe.doc_version
                  CROSS JOIN LATERAL (
                        SELECT CASE WHEN d.doc_time_source IN ('content', 'source')
                                    THEN COALESCE(v.doc_time, d.doc_time) END AS at) own
                  WHERE fe.fact_id = ANY($1) AND d.deleted_at IS NULL
                  ORDER BY fe.fact_id, COALESCE(fe.attested_at, own.at) NULLS LAST, fe.chunk_id) w
          WHERE f.id = w.fact_id AND f.layer = 'open' AND f.invalidated_at IS NULL
            AND (f.attested_from IS DISTINCT FROM w.at OR f.attested_by IS DISTINCT FROM w.by)",
    )
    .bind(fact_ids)
    .execute(&mut **tx)
    .await?;
    crate::materialize::sync_typed_attestation(&mut **tx, kb_id, Some(fact_ids)).await?;
    sqlx::query(
        "UPDATE facts f SET attested_from = e.first
           FROM (SELECT fe.fact_id, min(d.doc_time) AS first
                   FROM fact_evidence fe
                   JOIN documents d ON d.id = fe.document_id
                  WHERE fe.fact_id = ANY($1) AND d.deleted_at IS NULL AND d.doc_time IS NOT NULL
                  GROUP BY fe.fact_id) e
          WHERE f.id = e.fact_id AND f.invalidated_at IS NULL AND f.layer <> 'open'
            AND NOT (f.implied
                     OR EXISTS (SELECT 1 FROM typed_fact_sources ts WHERE ts.fact_id = f.id))
            AND f.attested_from IS DISTINCT FROM e.first",
    )
    .bind(fact_ids)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// 引用这篇文档的现存事实，连同它们所在的唯一性时间线，锁上之后返回。
///
/// **锁上之后再读一遍**（#679 第三轮评审）：等锁的时候，时间线重算可能把其中一行改写成了
/// 新的一行，头一遍读到的是旧 id——拿旧名单去作废，新的那一行就活下来，出处却已经删了。
/// 改写只在时间线的锁里发生，锁上之后名单不会再变；再读出来的行若落在没锁上的时间线上
/// （撤回合并把它送回了源实体），把那几条也锁上
///
/// `also`：一并要锁的别的事实（撤销删除时要复活的那些）。**一次锁齐**：先锁引用的、
/// 再锁复活的，分两轮拿锁的话，另一个按顺序拿同样两把锁的事务会和它互相等死
async fn lock_cited_timelines(
    tx: &mut Transaction<'_, Postgres>,
    kb_id: Uuid,
    document_id: Uuid,
    also: &[Uuid],
) -> AppResult<(Vec<Uuid>, Vec<crate::temporal::Timeline>)> {
    let cited_sql = "SELECT DISTINCT f.id FROM facts f
                       JOIN fact_evidence fe ON fe.fact_id = f.id
                      WHERE f.kb_id = $1 AND f.invalidated_at IS NULL AND fe.document_id = $2";
    let cited: Vec<Uuid> = sqlx::query_scalar(cited_sql)
        .bind(kb_id)
        .bind(document_id)
        .fetch_all(&mut **tx)
        .await?;
    let first: Vec<Uuid> = cited.iter().chain(also).copied().collect();
    let mut timelines = crate::temporal::timelines_of(&mut **tx, kb_id, &first, None).await?;
    crate::temporal::lock_timelines(tx, kb_id, &timelines).await?;
    let cited: Vec<Uuid> = sqlx::query_scalar(cited_sql)
        .bind(kb_id)
        .bind(document_id)
        .fetch_all(&mut **tx)
        .await?;
    let late: Vec<_> = crate::temporal::timelines_of(&mut **tx, kb_id, &cited, None)
        .await?
        .into_iter()
        .filter(|t| !timelines.contains(t))
        .collect();
    if !late.is_empty() {
        crate::temporal::lock_timelines(tx, kb_id, &late).await?;
        timelines.extend(late);
    }
    Ok((cited, timelines))
}

/// 撤销一次删除：文档、这次打标的分块、这次作废的事实原路复活，形状照 `revert_merge`。
///
/// 只救 `document_deletions` 名单上的（包括最后一个共同出处删除时的名单）——
/// 更早版本的旧分块、删除之前就作废的事实
/// 都不在名单里。三条路都从这里走：人点撤销、同步撞见墓碑、同内容重传
pub async fn restore(pool: &PgPool, kb_id: Uuid, id: Uuid) -> AppResult<Document> {
    let mut tx = pool.begin().await?;
    let document = restore_tx(&mut tx, kb_id, id).await?;
    tx.commit().await?;
    Ok(document)
}

async fn restore_tx(
    tx: &mut Transaction<'_, Postgres>,
    kb_id: Uuid,
    id: Uuid,
) -> AppResult<Document> {
    lock_document_source_tx(tx, id).await?;
    // 文档和这次删除作废的事实共用同一个事务时间，清墓碑前先记住它。
    let deleted_at = sqlx::query_scalar::<_, Option<DateTime<Utc>>>(
        "SELECT deleted_at FROM documents WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .flatten();
    let row: Option<(Uuid, Vec<Uuid>, Vec<Uuid>)> = sqlx::query_as(
        "SELECT id, invalidated_facts, superseded_chunks FROM document_deletions
          WHERE document_id = $1 AND kb_id = $2 AND reverted_at IS NULL
          ORDER BY created_at DESC LIMIT 1",
    )
    .bind(id)
    .bind(kb_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((deletion_id, fact_ids, chunk_ids)) = row else {
        return Err(AppError::Conflict("Document is not deleted".into()));
    };
    // 清过的没东西可复活：分块、原文都不在了
    let purged: bool =
        sqlx::query_scalar("SELECT purged_at IS NOT NULL FROM documents WHERE id = $1")
            .bind(id)
            .fetch_one(&mut **tx)
            .await?;
    if purged {
        return Err(AppError::Conflict(
            "The document's content was purged; there is nothing to restore".into(),
        ));
    }
    let hit = sqlx::query(
        "UPDATE documents SET deleted_at = NULL, updated_at = now()
          WHERE id = $1 AND kb_id = $2 AND deleted_at IS NOT NULL",
    )
    .bind(id)
    .bind(kb_id)
    .execute(&mut **tx)
    .await?;
    if hit.rows_affected() == 0 {
        return Err(AppError::Conflict("Document is not deleted".into()));
    }
    // 删除时被停下的抽取，恢复后要重新排上：不然文档停在 queued/extracting、
    // 任务却已 failed，再也没有人抽它。别的状态（没有抽取、抽完了）不凭空排一份
    let graph_status: Option<String> =
        sqlx::query_scalar("SELECT graph_status FROM documents WHERE id = $1")
            .bind(id)
            .fetch_one(&mut **tx)
            .await?;
    if matches!(graph_status.as_deref(), Some("queued" | "extracting")) {
        sqlx::query(
            "UPDATE documents SET graph_status = 'queued', graph_error = NULL, updated_at = now()
              WHERE id = $1",
        )
        .bind(id)
        .execute(&mut **tx)
        .await?;
        crate::jobs::enqueue_extraction_tx(
            tx,
            serde_json::json!({ "document_id": id, "proposed_by": null, "proposed_token": null }),
        )
        .await?;
    }
    sqlx::query("UPDATE chunks SET superseded_at = NULL WHERE id = ANY($1)")
        .bind(&chunk_ids)
        .execute(&mut **tx)
        .await?;
    // 甲乙共同作证时，只有最后删除的乙会把事实记进作废名单。恢复甲也应救回它，
    // 但只认删除事务留下的作废时间；后来另行撤回的事实不能借旧名单复活。
    let shared: Vec<(Uuid, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
        "SELECT DISTINCT f.id, f.invalidated_at FROM facts f
           JOIN fact_evidence fe ON fe.fact_id = f.id
          WHERE f.kb_id = $1 AND fe.document_id = $2 AND f.invalidated_at IS NOT NULL
            AND EXISTS (SELECT 1 FROM document_deletions dd
                         JOIN documents d ON d.id = dd.document_id
                        WHERE dd.kb_id = $1 AND dd.reverted_at IS NULL
                          AND f.id = ANY(dd.invalidated_facts)
                          AND f.invalidated_at = d.deleted_at)",
    )
    .bind(kb_id)
    .bind(id)
    .fetch_all(&mut **tx)
    .await?;
    let (shared_ids, shared_stamps): (Vec<_>, Vec<_>) = shared.into_iter().unzip();
    let restored: Vec<Uuid> = fact_ids.iter().chain(&shared_ids).copied().collect();
    // 复活的事实回到各自的时间线上；一直引用着这篇文档的事实，排序用的日期也回来了。
    // 先锁、再复活、再重算（同删除）；等锁期间若又作废，不覆盖新的决定。
    let (cited, timelines) = lock_cited_timelines(tx, kb_id, id, &restored).await?;
    sqlx::query(
        "UPDATE facts SET invalidated_at = NULL
          WHERE invalidated_at IS NOT NULL
            AND ((id = ANY($1) AND invalidated_at = $4) OR (id, invalidated_at) IN
                 (SELECT * FROM unnest($2::uuid[], $3::timestamptz[])))",
    )
    .bind(&fact_ids)
    .bind(&shared_ids)
    .bind(&shared_stamps)
    .bind(deleted_at)
    .execute(&mut **tx)
    .await?;
    let touched: Vec<Uuid> = cited.iter().chain(&restored).copied().collect();
    reattest_tx(tx, kb_id, &touched).await?;
    crate::temporal::tidy_timelines_tx(tx, kb_id, &timelines).await?;
    sqlx::query("UPDATE document_deletions SET reverted_at = now() WHERE id = $1")
        .bind(deletion_id)
        .execute(&mut **tx)
        .await?;
    Ok(sqlx::query_as("SELECT * FROM documents WHERE id = $1")
        .bind(id)
        .fetch_one(&mut **tx)
        .await?)
}

/// 一次真删的产出。`blobs` 是这篇（连同历史版本）独占的原文指纹——别处还引用的
/// 不在名单上。BlobStore 归服务端，删文件由调用方做
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurgeReport {
    pub blobs: Vec<String>,
    pub chunks: u64,
}

async fn lock_document_source_tx(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> AppResult<()> {
    // Match RSS ordering: source, then activation/entry/document, never reverse it.
    sqlx::query("SELECT id FROM sources WHERE id = (SELECT source_id FROM documents WHERE id = $1) FOR UPDATE")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// 真删（#268 下半）：把内容真的抹掉，**只对已删除的文档开放，不可撤销**。
///
/// 删除是事件、可撤销（[`delete`] / [`restore`]）；这里是另一个动作：分块行删掉
/// （证据引文随外键级联）、版本行删掉、文档行留作墓碑打 `purged_at`。`external_key`
/// 清空——身份让出来，同步源里若还有这篇，下次同步当新文档重新摄入；同一份内容也
/// 可以再传（唯一索引只管没清的行）。事实保持作废，`document_deletions` 那条账留着：
/// 「曾经有过这么一篇，某时被删、某时被清」
pub async fn purge(pool: &PgPool, kb_id: Uuid, id: Uuid) -> AppResult<PurgeReport> {
    let mut tx = pool.begin().await?;
    lock_document_source_tx(&mut tx, id).await?;
    type Stamp = Option<chrono::DateTime<chrono::Utc>>;
    let row: Option<(String, Stamp, Stamp)> = sqlx::query_as(
        "SELECT sha256, deleted_at, purged_at FROM documents
          WHERE id = $1 AND kb_id = $2 FOR UPDATE",
    )
    .bind(id)
    .bind(kb_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((sha, deleted_at, purged_at)) = row else {
        return Err(AppError::NotFound);
    };
    if purged_at.is_some() {
        return Err(AppError::Conflict("The document was already purged".into()));
    }
    if deleted_at.is_none() {
        return Err(AppError::Conflict(
            "Delete the document before purging it".into(),
        ));
    }
    let mut shas: Vec<String> =
        sqlx::query_scalar("SELECT DISTINCT sha256 FROM document_versions WHERE document_id = $1")
            .bind(id)
            .fetch_all(&mut *tx)
            .await?;
    if !shas.contains(&sha) {
        shas.push(sha);
    }
    let chunks = sqlx::query("DELETE FROM chunks WHERE document_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    sqlx::query("DELETE FROM document_versions WHERE document_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE documents
            SET purged_at = clock_timestamp(), external_key = NULL, text_len = 0, chunk_count = 0,
                updated_at = now()
          WHERE id = $1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    // 原文按内容寻址，别的文档（任何库）可能共用同一份：只交出没人再引用的。
    //
    // **一句话判完所有指纹，而且必须站在这个位置。** 判断看的是版本行删掉之后的
    // 状态：这篇文档的旧版本不再算引用，它独占的原文才收得回来。把这一问挪到
    // 删除之前，每份原文都显得有人引用、永远交不出去，而且不报任何错（#516）。
    // 从前每个指纹各问一次，一篇重解析过三十次的文档就是三十个往返，全在已握着
    // 来源锁与文档行锁的事务里；现在是一个往返，两问各走 0043 的 sha 索引。
    // 名单顺序照 shas：现行指纹排在历史之后，与从前一样。
    let blobs: Vec<String> = sqlx::query_scalar(
        "SELECT s FROM unnest($1::text[]) WITH ORDINALITY AS u(s, n)
          WHERE NOT EXISTS (SELECT 1 FROM documents WHERE sha256 = s AND purged_at IS NULL)
            AND NOT EXISTS (SELECT 1 FROM document_versions WHERE sha256 = s)
          ORDER BY n",
    )
    .bind(&shas)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(PurgeReport { blobs, chunks })
}

/// 重建文档分块（事务内，幂等）。返回 (chunk_id, text) 供全文索引。
///
/// 认领式增量：新块先按文本内容在现行块里找同款——找到即"认领"（原行只更新
/// 序号/偏移/版本，身份延续：embedding、extracted_at、证据链接全部原地保鲜，
/// 未变段落不重抽也不会被误标"证据过期"）；没同款的才新建。落选的旧块软删除
/// （superseded_at 打标）而非物理删除——fact_evidence 引用不断链、旧版可回放，
/// embedding 清空（旧版不参与检索，向量是存储大头不留）。
pub async fn replace_chunks(
    pool: &PgPool,
    kb_id: Uuid,
    document_id: Uuid,
    pieces: &[ChunkPiece],
) -> AppResult<Vec<(String, String)>> {
    Ok(
        replace_chunks_for_snapshot(pool, kb_id, document_id, pieces, None)
            .await?
            .unwrap_or_default(),
    )
}

/// 慢读取不能覆盖新版本分块，也不能重新填入已删除文档。
/// 返回 None 表示输入已过期，调用方应结束本次处理。
pub async fn replace_chunks_if_current(
    pool: &PgPool,
    input: &ProcessingInput,
    pieces: &[ChunkPiece],
) -> AppResult<Option<Vec<(String, String)>>> {
    replace_chunks_for_snapshot(
        pool,
        input.document.kb_id,
        input.document.id,
        pieces,
        Some(input),
    )
    .await
}

async fn replace_chunks_for_snapshot(
    pool: &PgPool,
    kb_id: Uuid,
    document_id: Uuid,
    pieces: &[ChunkPiece],
    input: Option<&ProcessingInput>,
) -> AppResult<Option<Vec<(String, String)>>> {
    let mut tx = pool.begin().await?;
    // 两个任务可能同时处理同一文档。先锁父记录，即使还没有分块，
    // 后一个任务也能认领前一个任务写入的行，避免重复插入。
    //
    // **`FOR NO KEY UPDATE`，不是 `FOR UPDATE`**：后者与外键检查要的 `FOR KEY SHARE`
    // 冲突，于是这个事务活着的时候，这份文档所有子表的插入都被挡住（chunks、
    // document_versions、memory::append），而这个事务是每个分块一个来回——四千块的
    // 文档要锁四秒。两者对另一个 `replace_chunks` 的互斥是一样的
    if let Some(input) = input {
        if !lock_processing_input_tx(&mut tx, input).await? {
            return Ok(None);
        }
    } else {
        sqlx::query("SELECT id FROM documents WHERE id = $1 FOR NO KEY UPDATE")
            .bind(document_id)
            .execute(&mut *tx)
            .await?;
    }
    let (version,): (i32,) = sqlx::query_as(
        "SELECT COALESCE(MAX(version), 1) FROM document_versions WHERE document_id = $1",
    )
    .bind(document_id)
    .fetch_one(&mut *tx)
    .await?;

    // 认领池：现行块按文本分组（同文重复块按多重集配对，各认领各的）
    // 认领按「文本 + 出处」：同一句话从原文里读到和从扫描页上认出来，不是同一块（0040）
    type Stored = (
        Uuid,
        String,
        String,
        Option<String>,
        Option<serde_json::Value>,
    );
    let old: Vec<Stored> = sqlx::query_as(
        "SELECT id, text, origin, origin_model, anchor FROM chunks
              WHERE document_id = $1 AND superseded_at IS NULL",
    )
    .bind(document_id)
    .fetch_all(&mut *tx)
    .await?;
    type ClaimKey = (String, String, Option<String>, Option<String>);
    let key_of = |text: &str,
                  origin: &str,
                  model: Option<&str>,
                  anchor: Option<&serde_json::Value>|
     -> ClaimKey {
        (
            text.to_string(),
            origin.to_string(),
            model.map(str::to_string),
            anchor.map(|a| a.to_string()),
        )
    };
    let mut claim_pool: std::collections::HashMap<ClaimKey, Vec<Uuid>> =
        std::collections::HashMap::new();
    for (id, text, origin, model, anchor) in old {
        claim_pool
            .entry(key_of(&text, &origin, model.as_deref(), anchor.as_ref()))
            .or_default()
            .push(id);
    }

    // 第一阶段：认领（原行更新）与待插清单——新块必须等软删跑完再插，
    // 否则"落选"判定会把本轮刚插入的新块一并软删
    let mut adopted: Vec<Uuid> = Vec::new();
    let mut to_insert: Vec<(Uuid, &ChunkPiece)> = Vec::new();
    let mut out = Vec::with_capacity(pieces.len());
    for piece in pieces {
        let p = &piece.provenance;
        let claimed = claim_pool
            .get_mut(&key_of(
                &piece.text,
                p.origin.as_str(),
                p.model.as_deref(),
                p.anchor.as_ref(),
            ))
            .and_then(|ids| ids.pop());
        if let Some(id) = claimed {
            sqlx::query(
                "UPDATE chunks SET seq = $2, char_start = $3, char_end = $4, doc_version = $5,
                        heading = $6
                 WHERE id = $1",
            )
            .bind(id)
            .bind(piece.seq)
            .bind(piece.char_start)
            .bind(piece.char_end)
            .bind(version)
            .bind(&piece.heading)
            .execute(&mut *tx)
            .await?;
            adopted.push(id);
            out.push((id.to_string(), piece.text.clone()));
        } else {
            let id = Uuid::now_v7();
            to_insert.push((id, piece));
            out.push((id.to_string(), piece.text.clone()));
        }
    }

    // 第二阶段：落选旧块（新版里没有同款文本）→ 软删。
    //
    // **向量留着**（0019 开放问题②）。从前这里顺手 `embedding = NULL` 省存储，
    // 而省掉的是两者里更小的那一半：块的**正文**本来就留着（版本回放要它），
    // 一条 1024 维向量不过几 KB。代价却是历史整段搜不出来——记录轴倒得回去，
    // 检索却只认现在，as-of 检索一开口就是空的。
    //
    // 缺省如此。每次同步都整批重推的大库里，3072 维的向量才是大的那一半，部署可以设
    // `UTOPIA_SUPERSEDED_VECTOR_DAYS`，让 `retention::prune_superseded` 每天清掉被取代
    // 超过那么多天的向量；行与正文照旧留着（0019 的修订）。
    sqlx::query(
        "UPDATE chunks SET superseded_at = now()
         WHERE document_id = $1 AND superseded_at IS NULL AND NOT (id = ANY($2))",
    )
    .bind(document_id)
    .bind(&adopted)
    .execute(&mut *tx)
    .await?;

    // 第三阶段：插入新块
    for (id, piece) in to_insert {
        sqlx::query(
            "INSERT INTO chunks
                (id, kb_id, document_id, seq, text, char_start, char_end, doc_version, heading,
                 origin, origin_model, anchor)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        )
        .bind(id)
        .bind(kb_id)
        .bind(document_id)
        .bind(piece.seq)
        .bind(&piece.text)
        .bind(piece.char_start)
        .bind(piece.char_end)
        .bind(version)
        .bind(&piece.heading)
        .bind(piece.provenance.origin.as_str())
        .bind(&piece.provenance.model)
        .bind(&piece.provenance.anchor)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(Some(out))
}

/// 抽取完成一个分块即打标（认领的块携带标记跳过重抽；也让中断的抽取可续跑）。
pub async fn mark_chunk_extracted(pool: &PgPool, chunk_id: Uuid) -> AppResult<()> {
    sqlx::query("UPDATE chunks SET extracted_at = now() WHERE id = $1")
        .bind(chunk_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// 单篇排队重抽（手动 Extract = 强制全量）：清增量标记、解雇在跑的任务、置
/// queued、建抽取任务——与 `queue_extraction` 同一套语义，只是作用于一篇。返回 job id。
///
/// 整体一个事务。分开做时任一步失败都会留下半截状态：清了标记却没换 epoch，
/// 旧任务察觉不到自己已被顶替；或者置了 queued 却没建成任务，文档就此无人接手。
pub async fn queue_extraction_one(pool: &PgPool, document_id: Uuid) -> AppResult<i64> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "UPDATE chunks SET extracted_at = NULL
         WHERE document_id = $1 AND superseded_at IS NULL",
    )
    .bind(document_id)
    .execute(&mut *tx)
    .await?;
    // 未开跑的旧任务顺手删掉：连点两次 Extract 不该攒出两个任务同抽一篇
    sqlx::query(
        "DELETE FROM jobs WHERE kind = 'extract_document' AND status = 'queued'
           AND payload->>'document_id' = $1",
    )
    .bind(document_id.to_string())
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE documents SET graph_status = 'queued', graph_error = NULL,
                extract_epoch = extract_epoch + 1
         WHERE id = $1",
    )
    .bind(document_id)
    .execute(&mut *tx)
    .await?;
    let payload = serde_json::json!({ "document_id": document_id });
    let job_id = crate::jobs::enqueue_extraction_tx(&mut tx, payload).await?;
    tx.commit().await?;
    Ok(job_id)
}

/// 文档查看器：全部分块（按顺序）。
pub async fn chunks_full(
    pool: &PgPool,
    document_id: Uuid,
) -> AppResult<Vec<utopia_core::models::ChunkFull>> {
    let rows = sqlx::query_as(
        "SELECT id, seq, text, origin, origin_model, anchor FROM chunks
         WHERE document_id = $1 AND superseded_at IS NULL ORDER BY seq",
    )
    .bind(document_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// 抽取用分块：文本 + 摄入阶段已算好的 embedding（消解 v2 复用，零额外 embed 调用）。
#[derive(Debug, sqlx::FromRow)]
pub struct ChunkForExtract {
    pub id: Uuid,
    pub seq: i32,
    pub text: String,
    pub embedding: Option<Vector>,
    /// 这块文字从哪来（0040）：看图描述出来的事实不能单独改写账本
    pub origin: String,
}

pub async fn chunks_for_extraction(
    pool: &PgPool,
    document_id: Uuid,
) -> AppResult<Vec<ChunkForExtract>> {
    // 只取未抽取的分块：认领的未变段落携带 extracted_at 跳过（增量抽取 + 断点续抽）
    let rows = sqlx::query_as(
        "SELECT id, seq, text, embedding, origin FROM chunks
         WHERE document_id = $1 AND superseded_at IS NULL AND extracted_at IS NULL
         ORDER BY seq",
    )
    .bind(document_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// 文件的**开头**：序号最小的现存分块，不论抽没抽过。
///
/// 不能拿 [`chunks_for_extraction`] 的第一条代替：那只是还没抽的第一块——改过的文件
/// 重抽时第 7 块会拿到第 3 块，失败重试时后面的块会拿到失败的那块
pub async fn opening_chunk(pool: &PgPool, document_id: Uuid) -> AppResult<Option<(Uuid, String)>> {
    let row = sqlx::query_as(
        "SELECT id, text FROM chunks
         WHERE document_id = $1 AND superseded_at IS NULL
         ORDER BY seq LIMIT 1",
    )
    .bind(document_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// 推进抽取状态（顺带清空上一轮的失败原因——重跑即翻篇）。
pub async fn set_graph_status(pool: &PgPool, id: Uuid, status: &str) -> AppResult<()> {
    sqlx::query(
        "UPDATE documents SET graph_status = $2, graph_error = NULL, updated_at = now()
         WHERE id = $1",
    )
    .bind(id)
    .bind(status)
    .execute(pool)
    .await?;
    Ok(())
}

/// 该文档尚未 embedding 的分块（id + 文本）。
pub async fn chunks_pending_embedding(
    pool: &PgPool,
    document_id: Uuid,
) -> AppResult<Vec<(Uuid, String)>> {
    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id, text FROM chunks
         WHERE document_id = $1 AND embedding IS NULL AND superseded_at IS NULL ORDER BY seq",
    )
    .bind(document_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn set_embeddings(pool: &PgPool, items: &[(Uuid, Vec<f32>)]) -> AppResult<()> {
    set_embeddings_for_input(pool, items, None).await?;
    Ok(())
}

pub async fn set_embeddings_if_current(
    pool: &PgPool,
    input: &ProcessingInput,
    items: &[(Uuid, Vec<f32>)],
) -> AppResult<bool> {
    set_embeddings_for_input(pool, items, Some(input)).await
}

async fn set_embeddings_for_input(
    pool: &PgPool,
    items: &[(Uuid, Vec<f32>)],
    input: Option<&ProcessingInput>,
) -> AppResult<bool> {
    let mut tx = pool.begin().await?;
    if let Some(input) = input {
        if !lock_processing_input_tx(&mut tx, input).await? {
            return Ok(false);
        }
    }
    for (id, emb) in items {
        sqlx::query("UPDATE chunks SET embedding = $2 WHERE id = $1")
            .bind(id)
            .bind(Vector::from(emb.clone()))
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    // 第一次写下这个维度的向量，索引就该排上了（0035）。在了的话这一句是一次查找
    if let Some((_, first)) = items.first() {
        crate::vector_index::request(pool, crate::vector_index::Target::Chunks, first.len())
            .await?;
    }
    Ok(true)
}

/// 向量近邻检索（余弦距离）。维度写成字面量、两侧 cast、`relaxed_order`——三条
/// 规矩见 `vector_index`；走不走索引由规划器定。
///
/// 次序在外层再排一遍（`vector_index::RESORT`）：`relaxed_order` 下索引给的次序
/// 只是大致按距离，而距离并列时精确路径和 HNSW 各排各的——同一问两种计划回的
/// 居首不同（#652）。并列由 id 定
///
/// `documents`：只在这些文档的块里找。条件在近邻 CTE 里面，`LIMIT` 数的就只是
/// 允许的块；放到外层，库里别的块会先占满名额
pub async fn vector_search(
    pool: &PgPool,
    kb_id: Uuid,
    embedding: &[f32],
    limit: i64,
    as_of: Option<DateTime<Utc>>,
    documents: Option<&[Uuid]>,
) -> AppResult<Vec<Uuid>> {
    let dims = embedding.len();
    if dims == 0 {
        return Ok(Vec::new());
    }
    let query_vec = Vector::from(embedding.to_vec());
    let mut tx = pool.begin().await?;
    crate::vector_index::relaxed_order(pool, &mut tx).await?;
    let rows: Vec<(Uuid,)> = sqlx::query_as(&format!(
        "WITH nearest AS MATERIALIZED (
             SELECT id, {distance} AS distance FROM chunks c
             WHERE c.kb_id = $1 AND c.embedding IS NOT NULL AND {live}
               AND {same_dims}{only}
             ORDER BY {distance}
             LIMIT $3
         )
         SELECT id FROM nearest ORDER BY {resort}",
        live = crate::record_axis::chunk_live_at("c", as_of.map(|_| 4)),
        only = if documents.is_some() {
            " AND c.document_id = ANY($5)"
        } else {
            ""
        },
        same_dims = crate::vector_index::same_dims("c.embedding", dims),
        distance = crate::vector_index::distance("c.embedding", 2, dims),
        resort = crate::vector_index::RESORT,
    ))
    .bind(kb_id)
    .bind(&query_vec)
    .bind(limit)
    .bind(as_of)
    .bind(documents)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// 检索按来源过滤时允许的文档：库里这个来源当时活着的文档，给了 `key_prefix` 就只要
/// `external_key` 以它开头的。比较用 `starts_with`：路径里的 `_` 和 `%` 进了 LIKE 就是通配符
pub async fn ids_in_source(
    pool: &PgPool,
    kb_id: Uuid,
    source_id: Uuid,
    key_prefix: Option<&str>,
    as_of: Option<DateTime<Utc>>,
) -> AppResult<Vec<Uuid>> {
    let rows: Vec<(Uuid,)> = sqlx::query_as(&format!(
        "SELECT d.id FROM documents d
         WHERE d.kb_id = $1 AND d.source_id = $2 AND {doc_live}
           AND ($3::text IS NULL OR starts_with(d.external_key, $3))",
        doc_live = crate::record_axis::document_live_at("d", as_of.map(|_| 4)),
    ))
    .bind(kb_id)
    .bind(source_id)
    .bind(key_prefix)
    .bind(as_of)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// 按 id 集合取分块（带文档名与来源），保持传入顺序。
///
/// `as_of`：记录轴（0019）——那一刻还活着的块、还没被删的文档。文档的删除
/// 同样是记录轴上的事件（#268 留了墓碑），所以两个条件一起倒。
pub async fn chunks_by_ids(
    pool: &PgPool,
    kb_id: Uuid,
    ids: &[Uuid],
    as_of: Option<DateTime<Utc>>,
) -> AppResult<Vec<SourcedChunk>> {
    let rows: Vec<SourcedChunk> = sqlx::query_as(&format!(
        "SELECT c.id, c.document_id, c.seq, c.text, d.filename, d.source_id,
                s.kind AS source_kind, d.external_key
         FROM chunks c JOIN documents d ON d.id = c.document_id
         LEFT JOIN sources s ON s.id = d.source_id
         WHERE c.kb_id = $1 AND c.id = ANY($2)
           AND {live} AND {doc_live}",
        live = crate::record_axis::chunk_live_at("c", as_of.map(|_| 3)),
        doc_live = crate::record_axis::document_live_at("d", as_of.map(|_| 3)),
    ))
    .bind(kb_id)
    .bind(ids)
    .bind(as_of)
    .fetch_all(pool)
    .await?;
    // 恢复 RRF 排名顺序
    let mut by_id: std::collections::HashMap<Uuid, SourcedChunk> =
        rows.into_iter().map(|c| (c.chunk.id, c)).collect();
    Ok(ids.iter().filter_map(|id| by_id.remove(id)).collect())
}

/// 一篇文档的现行分块（带文档名），按 seq 排。kb_id 进 WHERE 而不是查回来再比。
pub async fn chunks_in_document(
    pool: &PgPool,
    kb_id: Uuid,
    document_id: Uuid,
) -> AppResult<Vec<ChunkView>> {
    Ok(sqlx::query_as(
        "SELECT c.id, c.document_id, c.seq, c.text, d.filename
         FROM chunks c JOIN documents d ON d.id = c.document_id
         WHERE c.kb_id = $1 AND c.document_id = $2 AND c.superseded_at IS NULL
         ORDER BY c.seq",
    )
    .bind(kb_id)
    .bind(document_id)
    .fetch_all(pool)
    .await?)
}

/// 批量排队全量重抽：ready 文档清增量标记 → graph_status=queued → 建抽取任务，
/// 返回待抽文档 id。`source_id` 给定则限定该来源，否则整库。
///
/// 正在抽取的文档一并重排——epoch 自增即"解雇"在跑的那个任务（见
/// `extract_epoch`），不必跳过、也不会两个 worker 同抽一篇。
/// 尚未开跑的 extract 任务顺手删掉（payload 用文本比较：历史脏 payload 无法转 uuid）。
///
/// 建任务与置状态同事务：分开做时，中途出错会留下一批 graph_status=queued
/// 却没有任务的文档——不会有 worker 来接，界面上永远停在"排队中"。
pub async fn queue_extraction(
    pool: &PgPool,
    kb_id: Uuid,
    source_id: Option<Uuid>,
) -> AppResult<Vec<Uuid>> {
    let mut tx = pool.begin().await?;
    // 来源说了不抽取的文档不排（`Source::extracts` 的 SQL 版，两处判的是同一个键）。
    // 这条在库里挡而不是在各个入口挡：全库重建（`rebuild`）、按来源重抽、以后
    // 任何新入口都走这里，schema 文档一律不进图（0035 决定 7，#553）
    let ids: Vec<(Uuid,)> = sqlx::query_as(
        "SELECT d.id FROM documents d
         LEFT JOIN sources s ON s.id = d.source_id
         WHERE d.kb_id = $1 AND d.deleted_at IS NULL AND d.status = 'ready'
           AND ($2::uuid IS NULL OR d.source_id = $2)
           AND NOT coalesce(s.config -> 'extract' = 'false'::jsonb, false)
         ORDER BY d.created_at",
    )
    .bind(kb_id)
    .bind(source_id)
    .fetch_all(&mut *tx)
    .await?;
    let ids: Vec<Uuid> = ids.into_iter().map(|(id,)| id).collect();
    if ids.is_empty() {
        tx.commit().await?;
        return Ok(ids);
    }

    sqlx::query(
        "DELETE FROM jobs WHERE kind = 'extract_document' AND status = 'queued'
           AND payload->>'document_id' = ANY($1)",
    )
    .bind(ids.iter().map(|i| i.to_string()).collect::<Vec<_>>())
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE chunks SET extracted_at = NULL
         WHERE document_id = ANY($1) AND superseded_at IS NULL",
    )
    .bind(&ids)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE documents SET graph_status = 'queued', graph_error = NULL,
                extract_epoch = extract_epoch + 1
         WHERE id = ANY($1)",
    )
    .bind(&ids)
    .execute(&mut *tx)
    .await?;
    let payloads: Vec<_> = ids
        .iter()
        .map(|id| serde_json::json!({ "document_id": id }))
        .collect();
    crate::jobs::enqueue_extractions_tx(&mut tx, &payloads).await?;
    tx.commit().await?;
    Ok(ids)
}

/// 抽取失败：状态与原因一起落库，界面才有东西可展示。
pub async fn set_graph_failed(pool: &PgPool, id: Uuid, error: &str) -> AppResult<()> {
    sqlx::query(
        "UPDATE documents SET graph_status = 'failed', graph_error = $2, updated_at = now()
         WHERE id = $1",
    )
    .bind(id)
    .bind(error)
    .execute(pool)
    .await?;
    Ok(())
}

/// 抽取任务的所有权凭证：每次"开始新一轮抽取"自增。
///
/// 单靠 graph_status 认领无效——旧任务回读时，接手的新任务可能已把状态写回
/// extracting，旧任务会误判自己仍在岗。epoch 单调递增，旧任务一比即知已被接管。
pub async fn extract_epoch(pool: &PgPool, id: Uuid) -> AppResult<i32> {
    let (epoch,): (i32,) = sqlx::query_as("SELECT extract_epoch FROM documents WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await?;
    Ok(epoch)
}

/// 全库分块，按文档分组，供检索索引重建用。
///
/// **一次全取**：这条只在启动发现索引落空时跑，那时候要的正是全部；
/// 而它跑完之后就再也不跑了。
pub async fn all_chunks_for_index(pool: &PgPool) -> AppResult<Vec<(Uuid, Uuid, Uuid, String)>> {
    Ok(sqlx::query_as(
        "SELECT kb_id, document_id, id, text FROM chunks
          WHERE superseded_at IS NULL
          ORDER BY document_id, seq",
    )
    .fetch_all(pool)
    .await?)
}

/// 库里一共有多少条在用的分块。启动时拿它跟索引对账。
pub async fn live_chunk_count(pool: &PgPool) -> AppResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM chunks WHERE superseded_at IS NULL")
            .fetch_one(pool)
            .await?,
    )
}
