-- 身份来源的名字在写证据时就记下来（#1472，0071 决定 4、5）。
--
-- 补向量的 `pending` 原先对每条名字事实现算一遍「有没有身份来源的证据」：
-- fact_evidence、documents、sources 三表连接。身份名占大头的库上，一次补向量要读完所有
-- 身份名才凑够一批散文名，每篇文档抽完都来一遍。名字是不是身份名写下证据时就定了，
-- 来源开关变了才会变，所以在那一刻记下，`pending` 只剩一次主键反连接。
--
-- 存法：`name_vectors` 旁边一张从表，一条身份名一行，随事实删（ON DELETE CASCADE）。
-- 不放进 `facts` 加列——热表不为这个多一列；也不放进 `name_vectors` 做空向量——
-- 那张表的每一行都得是能被 `nearest` 与向量索引读的向量。
--
-- 触发器管「证据写下」这一头：抽取写、改写时抄证据（时间修正、精化）、合并抄证据，
-- 走的都是对 fact_evidence 的 INSERT，一处接住，漏不了哪条路。「证据没了」这一头
-- 在代码里：来源关掉身份名、撤回合并（0071 决定 6、7）。
--
-- 只有 `known_as` 事实才看来源，别的证据不碰锁。看来源配置前先取这个来源的 advisory 锁
-- （共享）；改身份名开关的事务取同一把锁（排他，`name_vectors::lock_source_marks`），两边于是排队。
-- 证据先写，改开关的事务等它提交，再 `drop_for_source` / `clear_for_source` 时看得到它；
-- 改开关先动，触发器等它提交，读到的是新配置。不加锁的话，开关翻转时写下的证据会漏记，
-- 或在关掉之后仍记上。不锁来源行：删文档先锁来源再锁事实，证据写入方向相反，会死锁；
-- 改名、轮换令牌这些只写来源行的事务也不该等一整轮物化提交。
CREATE TABLE public.identity_names (
    fact_id UUID PRIMARY KEY REFERENCES public.facts (id) ON DELETE CASCADE
);

CREATE FUNCTION public.mark_identity_name() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
DECLARE
    evidence_source UUID;
BEGIN
    SELECT d.source_id INTO evidence_source
      FROM public.facts f
      JOIN public.relation_types r ON r.id = f.predicate_id AND r.builtin AND r.key = 'known_as'
      JOIN public.documents d ON d.id = NEW.document_id
      JOIN public.sources s ON s.id = d.source_id AND s.kind = 'statements'
     WHERE f.id = NEW.fact_id;
    IF evidence_source IS NULL THEN
        RETURN NULL;
    END IF;
    PERFORM pg_advisory_xact_lock_shared(hashtextextended('identity_names:' || evidence_source::text, 0));
    INSERT INTO public.identity_names (fact_id)
    SELECT NEW.fact_id FROM public.sources s
     WHERE s.id = evidence_source AND s.config->>'names' = 'identity'
    ON CONFLICT DO NOTHING;
    RETURN NULL;
END;
$$;

CREATE TRIGGER fact_evidence_marks_identity_names
    AFTER INSERT ON public.fact_evidence
    FOR EACH ROW WHEN (NEW.document_id IS NOT NULL)
    EXECUTE FUNCTION public.mark_identity_name();

INSERT INTO public.identity_names (fact_id)
SELECT DISTINCT f.id
  FROM public.facts f
  JOIN public.relation_types r ON r.id = f.predicate_id AND r.builtin AND r.key = 'known_as'
  JOIN public.fact_evidence fe ON fe.fact_id = f.id
  JOIN public.documents d ON d.id = fe.document_id
  JOIN public.sources s ON s.id = d.source_id
 WHERE s.kind = 'statements' AND s.config->>'names' = 'identity';
