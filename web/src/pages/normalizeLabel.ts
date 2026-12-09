/** 任务18：提案同名判断用的 label 轻归一化。只做"写法不同但语义一字不差"的收敛——
 *  去空白、全角括号转半角。刻意不做语义近似（"孔隙度" vs "孔度"），那是短语对齐
 *  向量归并的职责，这里只挡一字不差的重复。 */
export function normalizeLabel(s: string): string {
  return s.replace(/\s+/g, "").replace(/（/g, "(").replace(/）/g, ")");
}
