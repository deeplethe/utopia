-- 一篇文档、一个提议人，只排一份没动过的 extract_document。抽取跑的时候才读文档当下的块，
-- 排着的第二份读到的和第一份一样。失败过的那份（attempts > 0）不算：新版本不继承它的退避。
-- 提议人进索引：记忆路径的载荷多带 proposed_by / proposed_token，审核要记到对的人头上；
-- 另一条路径没有这两个字段，coalesce 让「没有」和 null 算同一个，否则唯一索引当它们互不相同。
DELETE FROM jobs later
 USING jobs earlier
 WHERE later.kind = 'extract_document' AND later.status = 'queued' AND later.attempts = 0
   AND earlier.kind = 'extract_document' AND earlier.status = 'queued' AND earlier.attempts = 0
   AND earlier.payload->>'document_id' = later.payload->>'document_id'
   AND coalesce(earlier.payload->>'proposed_by', '') = coalesce(later.payload->>'proposed_by', '')
   AND coalesce(earlier.payload->>'proposed_token', '') = coalesce(later.payload->>'proposed_token', '')
   AND earlier.id < later.id;

CREATE UNIQUE INDEX IF NOT EXISTS jobs_one_queued_extraction_per_proposal
    ON jobs ((payload->>'document_id'),
             (coalesce(payload->>'proposed_by', '')),
             (coalesce(payload->>'proposed_token', '')))
 WHERE kind = 'extract_document' AND status = 'queued' AND attempts = 0;
