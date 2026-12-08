# 0078 · A pushed document may say where it lives

- **Status**: Proposed · 2026-11-29 · #1470 · open: everything
- **Written**: 2026-11-29 (conventions in the [README](README.md))
- **Related**: [#1470](https://github.com/deeplethe/utopia/issues/1470) (the issue this splits, and the maintainer's reply that scoped this record); [0052](0052-document-content-is-a-read-contract.md) (a missing blob is a fault, and the reads this extends); [0054](0054-a-source-may-push-statements-in-the-open-contract.md) (the `statements` envelope and its closed set of keys); [0074](0074-a-google-drive-source-is-connected-by-a-person.md) (the one place a base holds a credential for someone else's store); [0040](0040-a-chunk-says-where-its-words-came-from.md) (the chunk field already called `origin`); [#268](https://github.com/deeplethe/utopia/issues/268) (delete is an event, purge is final); [#1279](https://github.com/deeplethe/utopia/issues/1279) (decay, on hold)

## Problem

A `statements` source can describe every source file and test of a repository: its path, its definitions, the lines a test covers, the statement a test validates. That works for the graph. When a reader then wants the twenty lines behind `LoopPaused.test.tsx:14`, the base has nothing to show. The file was never pushed, on purpose, and the pushed item does not say where the file is. The client that pushed it knows (a repository, a commit, a path, a line range), but nothing carries that out of the push and back to whoever reads the item later.

#1470 first proposed a content store behind such a locator, with the server reading GitHub or a bucket at read time. That would change 0052, where a ledger row without its bytes is an internal fault and not a normal answer. It would change the retention promise behind #268, because a commit-pinned ref can still disappear (a force-push, garbage collection, a deleted repository, a revoked token). And a token the base holds to read a repository would be a second trust surface beside 0074. So the issue was split. This record is the first half, the locator alone. The server stores it and hands it back, and the client resolves it.

## Decisions

1. **A push may carry a `locator`.** The `api` push (`POST /sources/{id}/ingest`, `IngestBody`) and the `statements` push (`POST /sources/{id}/statements`) accept one optional `locator` object in the envelope, beside `external_id` and `doc_time`. For `statements` it becomes the seventh key of `STATEMENTS_ENVELOPE`, so a payload with any other extra key is still refused (0054 decision 5). A `statements` item is one document (0054 decision 2), so "a document or an item" is the same row here. Uploads, the base-level text push and the sync connectors do not take a `locator` in this record.

   ```json
   {
     "external_id": "test:web/src/LoopPaused.test.tsx:14",
     "doc_time": "2026-11-20T09:12:00Z",
     "locator": {
       "store": "github",
       "repo": "deeplethe/utopia",
       "commit": "0123456789abcdef0123456789abcdef01234567",
       "path": "web/src/LoopPaused.test.tsx",
       "lines": [14, 33]
     },
     "e": [], "s": [], "n": []
   }
   ```

2. **The fields, and which are required.** `store` and `path` are required. `repo`, `commit` and `lines` are optional, because not every home has them (a bucket has no commit, a wiki may have no repository).
   - `store` names the kind of home, such as `github`, `gitlab` or `s3`. It tells a client which resolver to use. The server keeps no list of allowed words and gives the word no meaning. It is lowercase `[a-z0-9-]`, 1 to 32 characters.
   - `repo` is the store's name for the container, `owner/name` for a Git host or a bucket name for object storage. A repo written as a URL with a user or a password in it is refused, because the locator is returned to every reader of the base.
   - `commit` is the store's fixed version, a commit SHA for Git or an object version id. It is written as given, without whitespace, at most 128 characters. The server does not check that it looks like a SHA. A client that leaves it out has a locator that moves with the branch, and that is the client's choice.
   - `path` is the address inside the container, at most 1024 characters, with no control characters.
   - `lines` is `[start, end]`, two integers with `1 <= start <= end`, both inclusive. It marks a part of the file, such as a test node inside a test file.

   Keys other than these five are refused with 422, the same rule as the rest of the envelope. A `locator` that is not an object, or one over 2 KiB serialized, is refused with 422 too. A refused push is recorded in the run history and does not mark the source failed, like any other rejected payload (`PushError::Rejected`).

3. **The locator is stored on the version it came with.** It is a nullable `locator` column on `document_versions`, written in the same statement that records the version. A version says what its own push said. When the next push with new bytes carries no `locator`, the new version has none, and the earlier version keeps its own. It is not inherited, because the old commit and path describe the old bytes. The document's locator is the locator of its current version.

4. **The same bytes do not make a new version.** A push whose bytes equal the current version's answers `unchanged`, as it does today, and keeps the stored locator even when the pushed one differs. The same push already ignores a new `doc_time`. The old locator still points at the same bytes. Any other rule would write a version for every file of a repository at every commit, even for the files that did not change. A `statements` payload stores its `external_id` and `doc_time` in its bytes (0054 decision 2) but not its `locator`, so this holds there too.

5. **Every read of a document returns it.** `GET /documents/{id}`, `GET /kbs/{id}/documents` and `GET …/documents/by-external-id` carry `locator` on the document, null when there is none. `GET /documents/{id}/versions` carries each version's `locator`, so an older version's locator is readable beside its `sha256`. `GET /documents/{id}/content` stays a byte-exact read and adds nothing (0052, limits).

6. **Chunk and search reads return it too.** Each hit of `POST /kbs/{id}/search` (`ScoredChunk`) and each chunk in the document detail carries its document's `locator`. The name does not collide with a chunk's own `origin` field from 0040, which says how its words were read. A hit carries the locator of the version that was current at the search's `as_of`, or the current one without it.

7. **The export carries it.** `emit_document` writes the current version's locator on the document's node as `utopia:locator`, a node with one literal per field that is set. `ExportDocument` gains the column. The export does not write versions today, and this record does not change that.

8. **The server never fetches.** Nothing on the server reads `store`, builds a URL from the locator or calls the store. No token is stored for it and none can be written into it. Resolving a locator, choosing a credential and deciding what to show when the commit is gone are all the client's job. The web interface shows the locator as text and does not build a link from it.

9. **It lives and dies with the version row.** Moving a document to the trash and marking it missing keep the locator, and restore brings it back with the document. Purge deletes the document's `document_versions` rows, so the locator goes with them, as the bytes do. That is #268's promise unchanged. A locator is kept exactly as long as the content it describes.

## How this sits with 0052, #268 and 0074

The locator is beside the bytes, never instead of them. A push still requires `content`, every version still has a retained blob, and a blob missing under a ledger row is still a fault answered with `500`. A locator that no longer resolves is something a client finds out on its own, and it changes no answer the server gives.

The base holds no credential for any store a locator names, so there is no new trust surface beside 0074. A reader who can see a document sees its locator, under the same Viewer rule and the same token scoping as the other reads.

0048's invariant is about references the export can resolve inside the base. A locator is a literal that names something outside it, and the exporter does not mint an IRI from it.

## Not in this record

- A read-through content store. Serving bytes from a store at read time changes 0052 and #268 and needs a held token. It is its own record, and it waits for decay (#1279), which is still on hold.
- A locator per statement inside a `statements` payload. The contract has no slot for one (0054 decision 5), and one item per node already gives each node its own locator.
- The `github_repo` and `gitlab_repo` sources writing a locator for the files they copy. They know the commit, so it is a small follow-up, but they copy the bytes and do not need it to be readable.
- Rewriting only the locator of an unchanged version. After a force-push, decision 4 keeps the old commit, and the client falls back to the path at a newer commit. A way to rewrite it would need its own reason.

## Dead ends

- **Putting the locator in `documents`.** The column would be overwritten on each push, and an older version would lose the address of its own bytes. Keeping it on the version row is the same choice migration 0090 made for `doc_time`.
- **A new version when only the locator changes.** It keeps the newest commit, at the cost of a version row per unchanged file per commit (decision 4).
- **Checking that `commit` is a Git SHA, or that `store` is a known word.** The server never uses either, so a check would only refuse stores nobody thought of yet.
- **Calling it `origin`.** It was the issue's word, but a chunk already has an `origin` field (0040) that means something else, and chunk and search reads would have needed a second name for the same thing.

## Open questions

- **Two files with the same bytes.** An `api` push whose content another document already holds answers `duplicate` and stores nothing, so the second file's locator is lost. `statements` pushes do not hit this because their bytes carry the `external_id`.
- **Well-known store words.** The guide could suggest `github`, `gitlab` and `s3` so that clients agree on them, without the server enforcing them.
