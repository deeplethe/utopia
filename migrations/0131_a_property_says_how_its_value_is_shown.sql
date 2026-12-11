-- 属性的显示方式（0077）：每行一个对象，文件什么都没说就是 `{}`；只有面板读它。
ALTER TABLE relation_types ADD COLUMN IF NOT EXISTS display JSONB NOT NULL DEFAULT '{}'::jsonb;
