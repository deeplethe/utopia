# Identity comes from the person and the ledger outlives them

Records: [0014] (tokens and MCP scope), [0020] (the export and the read contract), [0026] (why on
every decision), [0025] d1 (only people write precedent), [0005] d3 and d4 (visibility), [0013]
(credentials), [0034] d5 and d6 (roles for actions), [0016] E, [0066] (exchanging an ID token).

## What it does today

**People, workspaces, bases, roles.** A person has an account; a workspace holds bases and grants of
data sources; a base has the roles Viewer, Editor and Admin (`access::kb_role`, `require_kb`), and
`users.is_admin` sees everything [0005, 0014]. Visibility of alerts reuses the role chain
(`min_role` on the row; system alerts to admins only) [0005].

**A personal token acts as the person and can only narrow.** `personal_tokens` (prefix `utp_pat_`,
SHA-256 hash, `scope` read or write, `kb_ids` or every base, `expires_at` with 90 days as the UI
default, `last_used_at`, `revoked_at` as a trace); effective permission is the person's role
intersected with the token's scope; every MCP call re-runs authentication, scope and role in SQL and
writes an audit row `mcp.tool_called`; the tokens page shows the plaintext once beside a client
snippet [0014]. A `write` token also sets up a base as its owner: creating a base and a `statements` or `api` source,
reading the source's push key, importing an ontology and deciding a kind word, with the owner's
role unchanged as the ceiling; any token lists a workspace's bases; a token limited by `kb_ids`
creates no base. These routes, document content, eight graph reads (entity search, detail,
history, fact evidence, overview, neighbourhood, ontology, a class's instances; Viewer suffices,
`kb_ids` answers 404), a document's extractions and chunk search take `SessionOrToken`; apart from MCP, every other route is session-only [0014 d6, d7]. `ingest_token` on a source is a different kind: plaintext, push-only [0014].

**A client reads a pushed document back by its `external_id`.**
`GET /kbs/{id}/sources/{sid}/documents/by-external-id?external_id=…` finds an `api` or `statements`
source's document by the id it was pushed under and returns its metadata, current text and version
list. It is document content: Viewer, a session or any token whose `kb_ids` reach the base, and not
the source's push key, so a leaked key stays push-only; a document in the trash, a tombstoned id
and one never pushed are all 404 [0014 d7, 0052].

**Another app can trade its user's fresh ID token for a session.** `POST /auth/oidc/exchange`
accepts an ID token from the configured issuer whose audience is in
`UTOPIA_OIDC_EXCHANGE_AUDIENCES` and that was issued in the last ten minutes, maps it only to an
identity the person linked themselves, spends it once (`oidc_exchanges`) and audits
`auth.oidc_exchange`; with no trusted audience the endpoint is a 404. Forced JWKS refreshes are at
most one a minute per URL [0066].

**The audit ledger.** `audit_events` records what people did, with an actor and an `actor_label`
snapshot, kept forever, never a notification: entity retypes and renames with before and after,
review decisions with both names and the `why` a person wrote, merges and reverts, nods, mapping
decisions, tool calls, `kb.exported`; a machine's decision carries no actor and keeps the machine's
own `why` [0001, 0005, 0025, 0026]. Precedents are read from this ledger and only rows with an actor
count [0025].

**Credentials.** Source keys, warehouse connection strings and model keys are sealed at rest
(`secrets::seal`), listed in `SOURCE_SECRET_KEYS`, stripped from every response, kept when a field
is blank on edit [0013, 0034]. A token's `user_id` cascades on delete; `audit_events.actor_id` does
not, so the ledger outlives the person and the keys do not [0014].

**An auditor reads the base without us.** `GET /kbs/{id}/export?format=turtle|jsonld` streams the
base as RDF: imported classes keep their IRI, everything else is minted under a stable URN namespace
(`?base=` overrides), every fact is an `rdf:Statement` with both clocks, confidence, evidence with
origin, qualifiers and PROV-O lineage to documents and rules; a fact held and valid now is also a
plain triple [0020, 0037, 0040]. The RDF mapping is the supported external read contract; a breaking
change needs a record; MCP `structuredContent` shares the ledger UUIDs, and a documented field is
removed or renamed only with a record [0020 revised].

**The export is admin-gated.** A caller whose effective role is below Admin — a viewer's or
editor's session or token — answers 403 and no `kb.exported` row is written; the row still names
the downloader and, through `via_token`, the token. Tokens narrow, never widen: an admin's read
token still exports [0014 revised 2026-11-30].

## Why

- **Neither the JWT nor the ingest token fits an agent**: one expires weekly and cannot be revoked,
  the other follows a source and never expires [0014].
- **The confused deputy**: an MCP client runs under someone else's prompt over untrusted content, so
  the default token is read-only on one base and writing is ticked [0014].
- **Different blast radius, different storage**: a personal token reaches warehouses outside Utopia,
  so it is hashed while the ingest token is not [0014].
- **Base-level machine tokens were refused** because attribution would become synthetic and a third
  authorisation model fails towards giving too much [0014].
- **Every call checks scope** because list filtering guards only what is visible [0014].
- **The calling app has its own client id** rather than Utopia's secret, and each ID token is spent
  once because the exchange has no `state` of its own [0066].
- **The ledger records what people did; alerts record what the system did**, with different
  retention and readers [0005].
- **Reification and standard terms** so the export opens in what the reader already runs, and
  `prov:invalidatedAtTime` means what the record axis means [0020].
- **A URN, not the Host header**, so two exports a year apart line up [0020].

## Proposed and not built

- OIDC SSO, backup and restore [0016 E, #712]. 0016 E also listed credentials encrypted at rest as
  pending; 0034, written later, records `secrets::seal` as already holding model keys, connection
  strings and source credentials, and the later record holds.
- A SPARQL endpoint over an in-memory projection; import of our own export; a download button
  [0020].
- Conflict and review state, chunk identity behind a quote, and historical proofs in the export
  [0020].
- Tokens across workspaces, possibly merging with `data_source_grants` [0014].
- A request queue for action grants [0034]; a theme and language that follow the account [0038].

## Open questions

- What evidence an external agent's fact carries and how its SQL runs are audited [0014].
- Whether an exchanged session should be narrower and shorter than a login's [0066].
