import { ExternalLink } from "lucide-react";
import { Link } from "@tanstack/react-router";
import type { Evidence } from "../api";
import { S } from "../i18n";
import { originHint, originLabel } from "../origin";

/** 一条证据卡：quote + 跳原文 + 版本/来源角标 + 置信与修正说明。
 *
 *  自图谱页 EvidenceList 抽出（Graph.tsx），本体页实例溯源复用同一副壳。
 *  卡本身不是链接：想读原文，跳转收进末尾那个小角标，点它才走。
 *  会响应的只有那个角标，它自己有 `u-hover-ink` */
export function EvidenceCard({
  kbId,
  fact,
  evidence,
}: {
  kbId: string;
  fact: { id: string; corrected: boolean; confidence: number; predicate_key: string | null };
  evidence: Evidence;
}) {
  const ev = evidence;
  return (
    <div className="rounded-cell bg-surface px-2 py-2 text-small text-ink-2">
      {/* 原文说的谓词，只在它与事实行上显示的不同时才写出来 */}
      {ev.proposed_predicate && ev.proposed_predicate !== fact.predicate_key && (
        <div className="mb-1 text-fine text-ink-2">
          {S.graph.proposedPredicate(ev.proposed_predicate)}
        </div>
      )}
      {/* 不截断：想看全的唯一办法不是跳去文档页——展开这一档就是为了读 */}
      <div className="whitespace-pre-wrap italic text-ink">
        {ev.quote ? `“${ev.quote}”` : S.graph.noQuote}
      </div>
      <div className="mt-2 flex items-center gap-2">
        <Link
          to="/kb/$kbId/doc/$docId"
          params={{ kbId, docId: ev.document_id }}
          search={{ chunk: ev.chunk_id }}
          className="u-hover-ink inline-flex min-w-0 items-center gap-1 text-fine text-ink-2"
          title={S.graph.openInDoc}
        >
          <span className="truncate">{S.graph.sectionRef(ev.filename, ev.seq + 1)}</span>
          <ExternalLink size={11} className="shrink-0" />
        </Link>
        {originLabel(ev.origin, ev.anchor) && (
          <span
            className="shrink-0 text-fine text-ink-2"
            title={originHint(ev.origin, ev.origin_model)}
          >
            {originLabel(ev.origin, ev.anchor)}
          </span>
        )}
        {ev.stale && (
          <span
            className="u-num shrink-0 text-fine text-ink-2"
            title={S.graph.staleEvidenceHint}
          >
            {S.graph.fromVersion(ev.doc_version)}
          </span>
        )}
        {ev.document_deleted && (
          <span
            className="shrink-0 text-fine text-contest"
            title={S.graph.sourceDeletedHint}
          >
            {S.graph.sourceDeleted}
          </span>
        )}
      </div>
      {fact.corrected && <p className="text-fine text-ink-2">{S.graph.correctedHint}</p>}
      {fact.confidence < 0.75 && (
        <p className="text-fine text-warn">
          {Math.round(fact.confidence * 100)}% {S.graph.confidence}
        </p>
      )}
    </div>
  );
}
