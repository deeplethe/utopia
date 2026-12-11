# 0077 · A property may say how its value is shown

- **Status**: In progress · 2026-12-10 · the parse, store, serve and export cut built (migration 0131) · open: the panel
- **Written**: 2026-11-29 (conventions in the [README](README.md))
- **Related**: [0031](0031-an-event-holds-at-the-moment-it-names.md) reads `utopia:temporal` from the file and writes it back on export, and this record uses the same door. [0001](0001-ontology-import-and-governance.md) makes an annotation the import does not consume a report, not an error. [0073](0073-a-scenario-pack-is-a-vocabulary-with-its-questions.md) is where the navigation half may belong. From [#1482](https://github.com/deeplethe/utopia/issues/1482).

## Context

The entity panel shows every fact as a row with a predicate and an object. That is right for any base and reads poorly for a base whose values have a shape. A status reads better as a dot and a word, a start and an end as one span, a URL as a link. The panel should not learn any one domain, so the question in #1482 was whether the ontology could tell it the little it needs.

The file already carries a word Utopia defines. `utopia:temporal` is read in `ontology_rdf::project`, stored on `relation_types.temporal`, served by `GET /kbs/{id}/ontology` and written back by `rdf::emit_relation`. A `utopia:*` predicate the parser does not know, or a `utopia:temporal` with a fourth value, lands in `OwlProjection.unprojected` and shows in the import preview under its predicate.

## Decision

1. A datatype property may carry `utopia:role` with one of six values. `title` is the text that heads the entity. `status` is shown as a tone and the value. `span_start` and `span_end` are shown together as one span. `link` is shown as a link. `key` is shown in monospace as an identifier.

   *Revised 2026-12-09 (review of #1549):* the annotation is `utopia:display`, not `utopia:role`. A role word in [0070](0070-a-role-word-speaks-while-its-chunk-is-live.md) is a qualifier on a statement, and one word for two things would send a reader to the wrong record. The six values keep their names. Where this record says role, it means the value of `utopia:display`, and the stored object of decision 3 follows the file, `{"display":"status","tones":"passed=ok,failed=danger"}`.

2. A datatype property with the role `status` may carry `utopia:tones`, a literal such as `"passed=ok,failed=danger"`. Each pair maps a value the property takes to a tone. The tones are a short fixed list (`ok`, `warn`, `danger` to start), so the panel draws a tone and never a colour the file chose. A value with no pair is shown with no tone.

3. A property holds one display value. It is stored as one object per row, `{"role":"status","tones":"passed=ok,failed=danger"}`, `{}` when the file says nothing. Both annotations sit on properties, so the value lives on `relation_types` and `entity_types` gets nothing yet.

4. The value comes from the file. The import writes what the file says, and a re-import of a file that no longer says it clears it. This differs from `temporal`, which a person may change on the ontology page, so an unannotated file leaves it alone. Nothing edits the display value on the page, so a re-import cannot lose a person's work. The editor's create and update bodies do not take it in this cut.

   *Revised 2026-12-09 (review of #1549):* a re-import follows `temporal`. As written, a file that no longer said the value cleared it, because nothing edits it on the page. That reason does not hold for long. A base may take its vocabulary from one file and its display annotations from another, and a re-import of the first would clear what the second said. The editor will also take the value one day, and the rule would have to change then. So the rule is the one `update_relation_from_import` keeps for `temporal` (`COALESCE($5::text, temporal)`, held by the test `an_imported_property_keeps_the_temporal_it_declares`). A property the file annotates with `utopia:display` or `utopia:tones` takes its whole display value from the file, so a stale `tones` does not outlive its `status`. A property the file annotates with neither is left alone.

   One thing differs. `temporal` always has a value, so a file can always say it back. A display value can be absent, so a file clears it by saying `utopia:display "none"`. `none` is read and never stored or exported: a property with no display value exports no annotation, a re-import leaves it alone, and an export still re-imports to the same value.

   The import does not update a datatype property that already exists today. The attribute loop in `owl_import` ends in `create_relation_types_bulk`, which is `ON CONFLICT DO NOTHING`, so the cut adds this one write for it.

5. `GET /kbs/{id}/ontology` serves it on each relation type, and the export writes it back beside `utopia:temporal`, one literal per annotation, so an export re-imports to the same value.

6. The engine never reads it. Extraction, alignment, rules, the world axis and the prompt do not look at the value. Only the panel does, and a base whose file says nothing sees the panel it sees today.

7. A value that is not valid is reported and not stored. That covers a role outside the six, `utopia:role` on an object property or a class, `utopia:tones` on a property whose role is not `status`, and a tones literal with a pair that does not parse or names a tone outside the list. Each lands in `unprojected` under its predicate, as a bad `utopia:temporal` does, and the property keeps no display value from that triple. A key given twice keeps the first value.

## Out of scope

Nesting (`children` and `membership` on object properties), `utopia:panel` on classes, the `range` role on qualifiers, and the chain annotations (`chain_first`, `chain_next`) are left out. A chain page is navigation, not display, and may belong with the questions a scenario pack carries ([0073](0073-a-scenario-pack-is-a-vocabulary-with-its-questions.md)). A `quote` role was in the issue's table and is left out with them until it is asked for again.

## Dead ends

- A settings table keyed by type, outside the ontology. It would keep the display value out of the export, and a base moved by export and import would lose it.
- Display settings kept in the web app per base. A second place to describe a base's shape drifts from the file.
- Free-form `utopia:*` keys stored as they come. A typo would be stored silently, where the fixed list reports it in the preview.

## Open questions

- The names. `utopia:role` sits close to the role words of [0070](0070-a-role-word-speaks-while-its-chunk-is-live.md), which are a different thing. `utopia:display` or `utopia:shows` may read better. The six values, `tones` and the tone words are open too. Settled 2026-12-09 (review of #1549): the annotation is `utopia:display`, see the note on decision 1. The six values, `tones` and the tone words stay as written, and `none` joins them only to clear a value (decision 4).
- Whether `tones` should be its own annotation or part of the role value.
- Whether `entity_types` should get the same column now, so a class annotation later needs no migration.
- What the panel does when two properties on one class carry `title`, or a `span_start` has no `span_end`.
