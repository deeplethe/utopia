import { expect, it } from "vitest";
import { normalizeLabel } from "./normalizeLabel";

it("strips spaces so 含水饱和度 and 含水饱和度 判同名", () => {
  expect(normalizeLabel("含水饱和度")).toBe("含水饱和度");
  expect(normalizeLabel("含水饱和度 ")).toBe("含水饱和度");
  expect(normalizeLabel("含水 饱和度")).toBe("含水饱和度");
});

it("converts full-width parentheses so （计算） matches (计算)", () => {
  expect(normalizeLabel("含水饱和度（计算）")).toBe(normalizeLabel("含水饱和度(计算)"));
});

it("keeps meaningful parentheses so 含水饱和度 and 含水饱和度(计算) stay apart", () => {
  expect(normalizeLabel("含水饱和度")).not.toBe(normalizeLabel("含水饱和度(计算)"));
});

it("treats English labels the same way", () => {
  expect(normalizeLabel("Bottom Depth (m)")).toBe(normalizeLabel("BottomDepth(m)"));
});
