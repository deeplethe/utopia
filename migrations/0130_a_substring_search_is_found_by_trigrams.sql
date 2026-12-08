-- 子串搜索（`search_entities`）的名字条件写成两个 id 集合，各要一个三元组索引才不用扫表。
-- `pg_trgm` 是受信任的扩展，库的属主就能建，不用超级用户。
-- 两个索引都不是 CONCURRENTLY 建的（迁移在事务里跑），建索引期间 `entities` 与 `facts` 的写入会被挡住。
-- 大库上要花一段时间，升级时预留停写窗口。
CREATE EXTENSION IF NOT EXISTS pg_trgm;

-- 规范名：与 `entities_kb_name_idx` 一样只收没被合并的实体，查询里带 `merged_into IS NULL`。
CREATE INDEX IF NOT EXISTS entities_name_trgm_idx
  ON entities USING gin (lower(canonical_name) gin_trgm_ops) WHERE merged_into IS NULL;

-- 别名：现行名字事实的小写值，与 `facts_value_text_idx` 同一个谓词和表达式。那个 b-tree 只答等值，
-- `LIKE '%…%'` 用不上，别名这一半就会成为下一个慢的一半。名字事实的谓词是各库自己的 id，
-- 索引里分不出来，所以现行的值事实都收；查询带库 id 与谓词，再由位图把关。
CREATE INDEX IF NOT EXISTS facts_value_trgm_idx
  ON facts USING gin (lower(object_value->>'value') gin_trgm_ops)
  WHERE invalidated_at IS NULL AND object_value IS NOT NULL;
