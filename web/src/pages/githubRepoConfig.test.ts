import { expect, it } from "vitest";
import { githubHost, githubRepoConfig, globList } from "./githubRepoConfig";

it.each(["notes[,]2026.md", "docs/[a,b]*.md", "docs/[]a,]*.md"])(
  "keeps the comma in the glob character class of %s", (pattern) => {
    expect(globList(`${pattern}, README.md`)).toEqual([pattern, "README.md"]);
  },
);

it("keeps what the edit form does not show, and a cleared glob list falls back to the default", () => {
  const saved = { repo: "o/r", include: ["docs/**"], exclude: ["drafts/**"], max_file_bytes: 2000 };
  const sent = githubRepoConfig(saved, {
    repo: " o/r ",
    authHeader: " ",
    include: "**/*.md, , specs/**",
    exclude: " ",
  });
  expect(JSON.parse(JSON.stringify(sent))).toEqual({
    repo: "o/r",
    include: ["**/*.md", "specs/**"],
    max_file_bytes: 2000,
  });
});

it("a GitLab source keeps its project path under project", () => {
  const saved = { project: "g/p", max_file_bytes: 2000 };
  const sent = githubRepoConfig(saved, { repo: " g/sub/p ", authHeader: "Bearer t", include: "", exclude: "" }, "project");
  expect(JSON.parse(JSON.stringify(sent))).toEqual({ project: "g/sub/p", auth_header: "Bearer t", max_file_bytes: 2000 });
});

const emptyForm = { repo: "o/r", authHeader: "", include: "", exclude: "" };

it("drops a saved host when the form clears it to whitespace", () => {
  const saved = { repo: "o/r", host: "acme.ghe.com", max_file_bytes: 2000 };
  const sent = githubRepoConfig(saved, { ...emptyForm, host: " " });
  expect(JSON.parse(JSON.stringify(sent))).toEqual({ repo: "o/r", max_file_bytes: 2000 });
});

it("sends the trimmed new host when the form changes the saved one", () => {
  const saved = { repo: "o/r", host: "old.ghe.com" };
  const sent = githubRepoConfig(saved, { ...emptyForm, host: " acme.ghe.com " });
  expect(JSON.parse(JSON.stringify(sent))).toEqual({ repo: "o/r", host: "acme.ghe.com" });
});

it("a GitLab source never gets a host, even when the form carries one", () => {
  const saved = { project: "g/p" };
  const sent = githubRepoConfig(saved, { ...emptyForm, repo: "g/p", host: "acme.ghe.com" }, "project");
  expect(JSON.parse(JSON.stringify(sent))).toEqual({ project: "g/p" });
});

it.each([
  ["", {}],
  ["  ", {}],
  [" acme.ghe.com ", { host: "acme.ghe.com" }],
])("githubHost turns %j into %j", (host, expected) => {
  expect(githubHost(host)).toEqual(expected);
});
