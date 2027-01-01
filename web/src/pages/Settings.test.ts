import { describe, expect, it } from "vitest";
import { S } from "../i18n";
import { cardsOf, chatTestMessage, modelCardStatus } from "./Settings";

describe("model card status", () => {
  it("prefers a fresh test result over a stale save confirmation", () => {
    // #698：测完显示的一直是 "Saved"，分不清这一句说的是保存还是测试
    expect(
      modelCardStatus(
        { ok: true, message: "Reachable and authenticated (OK)" },
        null,
        { error: null, saved: true, dirty: false },
      ),
    ).toEqual({
      kind: "note",
      tone: "text-ok",
      text: "Reachable and authenticated (OK)",
    });
  });

  it("surfaces a failed test instead of the previous save state", () => {
    expect(
      modelCardStatus(
        { ok: false, message: "Not configured" },
        null,
        { error: null, saved: true, dirty: false },
      ),
    ).toEqual({ kind: "note", tone: "text-danger", text: "Not configured" });
  });

  it("reports a transport-level test failure rather than going quiet", () => {
    // 从前请求本身没通时卡上什么都不说，旧的 "Saved" 还贴着
    expect(
      modelCardStatus(null, "Network Error", { error: null, saved: true, dirty: false }),
    ).toEqual({ kind: "note", tone: "text-danger", text: "Network Error" });
  });

  it("keeps save errors and confirmations when nothing was tested", () => {
    expect(
      modelCardStatus(null, null, { error: "401 Unauthorized", saved: false, dirty: false }),
    ).toEqual({
      kind: "note",
      tone: "text-danger",
      text: "401 Unauthorized",
    });
    expect(
      modelCardStatus(null, null, { error: null, saved: true, dirty: false }),
    ).toEqual({ kind: "saved" });
  });

  it("shows a test of the unsaved draft and still says it is unsaved", () => {
    // #1509：测试带上了没存的修改，结论说的就是表单里这一份；测通了也还没生效
    expect(
      modelCardStatus(
        { ok: true, message: "Reachable and authenticated (OK)" },
        null,
        { error: null, saved: false, dirty: true },
      ),
    ).toEqual({
      kind: "note",
      tone: "text-ok",
      text: "Reachable and authenticated (OK)",
      unsaved: true,
    });
    expect(
      modelCardStatus(null, null, { error: null, saved: false, dirty: true }),
    ).toEqual({ kind: "unsaved" });
    // 保存失败的报错仍然先说
    expect(
      modelCardStatus(null, null, { error: "401 Unauthorized", saved: false, dirty: true }),
    ).toEqual({ kind: "note", tone: "text-danger", text: "401 Unauthorized" });
  });

  it("stays silent when nothing happened yet", () => {
    expect(
      modelCardStatus(null, null, { error: null, saved: false, dirty: false }),
    ).toEqual({ kind: "idle" });
  });
});

describe("chat test message", () => {
  it("gives each request shape its own line and names what refused it", () => {
    const text = chatTestMessage({
      ok: false,
      reply: "OK",
      error: "plain ok; tools: HTTP 400",
      checks: { plain: { ok: true }, streaming: { ok: true }, tools: { ok: false, error: "tools are not supported" } },
    });
    const lines = text.split("\n");
    expect(lines).toHaveLength(3);
    expect(lines[2]).toContain("tools are not supported");
    expect(lines[0]).not.toContain("refused");
  });

  it("says a shape timed out rather than that it was refused", () => {
    const text = chatTestMessage({
      ok: false,
      checks: {
        plain: { ok: true },
        streaming: { ok: false, timed_out: true, error: "no answer within 45 s" },
        tools: { ok: false, error: "HTTP 400" },
      },
    });
    const [, streaming, tools] = text.split("\n");
    expect(streaming).toContain(S.settings.chatShapeTimedOut("no answer within 45 s"));
    expect(tools).toContain(S.settings.chatShapeRefused("HTTP 400"));
  });

  it("falls back to one sentence when the server sends no checks", () => {
    expect(chatTestMessage({ ok: false, error: "Not configured" })).toBe("Not configured");
  });
});

describe("cards an edit touches", () => {
  it("is only the card whose field changed", () => {
    // #1424：改读扫描件那张卡，对话卡刚测出的结论还作数
    expect(cardsOf(["ocr_base_url"])).toEqual(["ocr"]);
    expect(cardsOf(["transcribe_api_key"])).toEqual(["transcribe"]);
  });

  it("is chat and embed for a preset", () => {
    expect(cardsOf(["chat_base_url", "chat_model", "embed_base_url", "embed_model"])).toEqual([
      "chat",
      "embed",
    ]);
  });
});
