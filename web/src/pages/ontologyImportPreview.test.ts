import { describe, expect, it } from "vitest";
import type { PlannedItem } from "../api";
import { attributeDetails } from "./ontologyImportPreview";

function item(
  key: string,
  attr?: PlannedItem["attr"],
): PlannedItem {
  return {
    iri: `https://example.org/mes#${key}`,
    key,
    label: key,
    has_description: false,
    disposition: "create",
    attr,
  };
}

describe("the import preview says why an attribute does not land as the file says", () => {
  it("names the attributes that will not be built and why", () => {
    const details = attributeDetails([
      item("cost", { outcome: "no_domain" }),
      item("blob", { outcome: "unusable_range", detail: "xsd:base64Binary" }),
      item("report", { outcome: "unknown_domain", detail: "https://example.org/mes#org" }),
    ]);
    expect(details.map((d) => d.key)).toEqual(["cost", "blob", "report"]);
    expect(details[0].reason).toContain("no domain");
    // 用不上的值域要报出它本来的样子：人得看得见是哪一条声明坏了
    expect(details[1].reason).toContain("xsd:base64Binary");
  });

  it("says nothing about the attributes that land as the file says", () => {
    expect(
      attributeDetails([
        item("cost", { outcome: "datatype", detail: "number" }),
        item("note", { outcome: "no_range" }),
      ]),
    ).toEqual([]);
  });

  it("reports a degraded value type, because it lands as text instead", () => {
    const details = attributeDetails([
      item("shift", { outcome: "degraded_to_text", detail: "xsd:time" }),
    ]);
    expect(details).toHaveLength(1);
    expect(details[0].reason).toContain("xsd:time");
  });

  it("leaves an item without a note alone", () => {
    expect(attributeDetails([item("cost")])).toEqual([]);
  });
});
