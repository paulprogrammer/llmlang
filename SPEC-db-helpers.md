# Spec: Row Helpers (`db insert`, `db get`) and In-Memory Join (`jn`)

Status: built on branch `claude/guards-and-helpers`. The design discussion behind this feature was not recorded. The recorded direction was one line: "build jn and document the SQL route as an escape hatch." Everything else below, including what `jn` is, was decided during the build and is listed for review in section 9.

## 1. Problem

Three patterns recur in the service code under `tests/integration`:

1. **Insert a row from a shape.** The column list is typed twice, once in the shape and once in the SQL, and the placeholders must line up with the shape's field order:
   ```llm
   # BillIn number vendor cents note
   L n @3 exec $ db "INSERT INTO invoices (number, vendor_id, amount_cents, note) VALUES (?, ?, ?, ?)" $ p
   ```
   Adding a field to the shape without touching the SQL silently binds the wrong values. Inserting several rows needs a hand-written recursive loop, because `db exec` binds row 0 only.
2. **Fetch rows by key.** `SELECT a, b, c FROM t WHERE k = ?` repeats the shape's field list in the SQL, in order.
3. **Combine rows from two places.** A JSON payload against database rows, or a Postgres result against a DuckDB result, cannot be joined in SQL because the rows do not live in one database. Today this means nested recursive loops with `G` and index arithmetic.

## 2. Design

### 2.1 `db insert`

```llm
I db insert
# InvoiceIn number:str vendor_id:int amount_cents:int note:str
L n @3 insert $ db "invoices" $ rows
```

* Inserts every row of `rows` into `invoices`. Column names are the field names of the instance's shape; values bind by name.
* The compiler writes the statement: `INSERT INTO invoices (number, vendor_id, amount_cents, note) VALUES (?1, ?2, ?3, ?4)`. The runtime executes it once per row (binding row `r` through a one-row view; nothing is copied).
* Returns the number of rows inserted, or -1 with the error set (`I err code`) at the first failing row. Rows before it stay inserted unless the connection is a transaction (section 2.4).
* To insert a subset of a table's columns, declare a shape with just those columns.

### 2.2 `db get`

```llm
I db get
# ByVendor vendor_id
# InvoiceRow number:str amount_cents:int approved:bool
L rows @4 get $ db "invoices" "InvoiceRow" $ key
```

* Selects the fields of `InvoiceRow` (as column names) from `invoices` where every field of the key instance's shape equals its value: `SELECT number, amount_cents, approved FROM invoices WHERE vendor_id = ?1`.
* Several key fields are ANDed. Results come back as rows of the named shape, exactly like `db query` (typed fields, `jp`, `G` all apply).
* No ordering, ranges, `OR`, `IN`, aggregates or joins: those are SQL (section 2.5).

### 2.3 `jn`: in-memory equi-join

```llm
# LineIn sku qty
# PriceRow sku unit_cents
# Priced sku qty unit_cents
L priced jn $ lines $ prices "sku" "Priced"
```

* `jn left right "key" "Out"` builds a new instance of shape `Out` with one row per matching pair of rows: `left.key == right.key`.
* `"lkey=rkey"` joins on differently named fields: `jn $ bills $ vendors "vendor_id=id" "BillVendor"`.
* `Out`'s fields are filled by name, from `left` first, then `right`. The key comes from `left`.
* Inner join: unmatched rows on either side are dropped. Output order is left order; several matches for one left row appear in right order.
* Keys compare by content when both are text (strings or Bytes), otherwise as integers. 0 (NULL) never matches, as in SQL.
* Text cells in the output are shared with the inputs (reference counted), so either input may be dropped first.
* `left` and `right` are borrowed (`$`); the result is a new instance the caller owns.
* Hash join: O(n + m), right side hashed.

### 2.4 Atomicity

`db insert` executes one statement per row. On Postgres, pass the transaction handle (`L tx @1 begin $ db`) to make the batch all-or-nothing; on SQLite and DuckDB, use a connection-scoped `BEGIN`/`COMMIT` with `db exec`. The helper does not open a transaction itself, because a pooled `pg` connection may not be the one the next statement runs on.

### 2.5 Raw SQL is the escape hatch

`db query` and `db exec` stay first-class. Use them for anything the helpers do not express:

| Need | Write |
|---|---|
| Ordering, limits, ranges | `query ... "SELECT ... WHERE cents >= :min ORDER BY number LIMIT 50"` |
| `OR`, `IN`, `LIKE`, `IS NULL` | `query` with named parameters |
| Aggregates, `GROUP BY` | `query` |
| Joins between tables in one database | `query` with `JOIN`; `jn` is for rows that do not share a database |
| Outer joins | `query` with `LEFT JOIN`; `jn` is inner only |
| Upserts, `RETURNING` | `exec` / `query` with `ON CONFLICT ...` |
| Partial updates | `exec "UPDATE ... SET a = :a WHERE id = :id"` |

### 2.6 Diagnostics

**E027** (compile time):
* `insert`/`get`: the table is not a string literal, or not a plain identifier (`invoices`, `ap.invoices`).
* `insert`/`get`: the row or key value's shape cannot be determined. Bind it from `N`, `ju`, `db query`, `db get`, `jn` or a function returning one of them. Unlike `:name` parameters there is no fallback across shapes: `insert` writes every field, so the shape must be exact. A helper function that receives rows as a parameter must therefore build the call where the shape is known, or take the shape's rows from a function result.
* `get`: the result shape does not exist.
* `jn`: either input's shape is unknown; the key field is missing on one side; `Out` does not exist; a field of `Out` exists on neither side.

**E028**: the same name imported from two modules (`I http get` and `I db get`). Before this change the second import silently replaced the first.

## 3. Alternatives considered

| Option | Why not |
|---|---|
| ORM-style query builder (`where`, `order_by` chains) | Rebuilds SQL one operator at a time and still needs the escape hatch. Two helpers cover the repetitive cases; SQL covers the rest. |
| `jn` as a SQL `JOIN` generator | Joins in one database are already one `query`. The gap is rows from different sources. |
| `jn` with left/outer modes | Doubles the surface for a case SQL handles; can be added as `"key"` modifiers later. |
| `insert` as a multi-row `VALUES (...), (...)` statement | Hits parameter limits (SQLite 32766, Postgres 65535) on large batches and needs per-driver chunking. Per-row execution is predictable. |
| `insert` returning generated ids | Drivers differ (`RETURNING` vs `last_insert_rowid`). Use `query "INSERT ... RETURNING id"`. |

## 4. Commands

```
cargo build --release
./llm-test
LLM_SUITES=pg tests/integration/run_integration.sh
```

## 5. Project structure

| Path | Change |
|---|---|
| `src/compiler/analysis/db_helpers.rs` | SQL generation for `insert`/`get`, identifier checks, `jn` field mapping. |
| `src/compiler/lexer`, `parser`, `ast` | `jn` token and `Expr::Join`. |
| `src/compiler/analysis/verify.rs`, `codegen/expr.rs`, `codegen/shape.rs`, `analysis/mod.rs` | Shape inference, E027, code generation. |
| `src/compiler/parser/mod.rs` | `db insert`/`db get` signatures; E028 for one name from two modules. |
| `src/runtime/db.c` | `db_insert` (per-row execution through a one-row view), `db_get`. |
| `src/runtime/join.c` | `llm_shape_join` (hash join; `llm_join` was taken by the thread pool). |
| `tests/lang/db_helpers_test.llm` | SQLite purchase-order receiving (six scenarios, valgrind-clean). |
| `tests/lang/leak/join_shared_cells.llm` | Join output outliving both inputs, under valgrind. |
| `tests/lang/negative/helpers_*.llm`, `jn_*.llm` | Eight E027 cases and the E028 collision. |
| `tests/integration/pg/ap_ledger.llm`, `test_pg.py` (`RowHelperTests`, 7) | Remittance advice: JSON lines joined to the vendor's invoices, inserted in one `pg begin` transaction; rollback on CHECK and duplicate failures; two-field `get`. |

## 6. Testing strategy

* SQLite language test: purchase-order receiving. Batch insert lines, fetch by key, join received quantities (a JSON payload) against ordered lines (DB rows), a duplicate-key failure mid-batch reporting the first failing row.
* Postgres integration: batch insert inside `pg begin` rolls back entirely on a CHECK violation; `get` by a two-field key; `jn` with `"a=b"` keys and text keys; typed output through `jp`.
* Negative compile tests for each E027 condition and the E018 collision.
* valgrind on the join output's shared text cells (inputs dropped before and after the output).

## 7. Boundaries

* Always: identifiers in generated SQL come from shape declarations and a validated table name; values only ever bind as parameters.
* Ask first: outer joins, multi-row `VALUES`, generated-id return.
* Never: interpolate a runtime value into SQL text.

## 8. Success criteria

* No hand-written column list is needed for single-table inserts and key lookups.
* `jn` replaces nested-loop joins with one expression and handles text and integer keys.
* Every unsupported case points at raw SQL in the docs.
* `./llm-test` passes.

## 9. Assumptions to review

1. **`jn` means join**, specifically an in-memory inner equi-join of two shape instances. If `jn` meant something else in the original discussion (a JSON helper alongside `jp`/`ju`, for instance), this section is the part to revisit.
2. **Output field resolution** is by name, left before right; the key is taken from the left. A field present on both sides (other than the key) takes the left value, silently.
3. **Inner join only**; output order is left order, then right order within a key.
4. **Key equality**: text by content, otherwise integer equality; NULL (0) never matches. Integer 7 and text "7" do not match.
5. **`insert` is per-row and not atomic by itself**; it stops at the first failing row and reports it. Atomicity is the caller's transaction.
6. **`insert` writes every field of the shape**; there is no per-call column selection.
7. **`get` is equality-only, ANDed, unordered**; a key instance with several rows uses row 0 (as `db exec` does).
8. **Table names** may be `name` or `schema.name`, letters, digits and `_` only; quoted identifiers are not supported (use SQL).
9. **Column names are not quoted** in the generated SQL, so they follow the database's case rules (Postgres folds to lower case). Shapes use lower-case field names.
10. **`get` shares its name with `http get`.** Importing both in one module is E028; the alternative was a different name (`fetch_by`, `lookup`). Kept `get` as the request named it.
11. **Rows passed as a function parameter have no shape**, so `insert` and `jn` on a parameter are E027 (found while writing the Postgres handler: the `ju` had to move into the function that joins). Shape inference covers locals and function results only. The natural follow-up is a parameter annotation (`: save db rows:Payment`, reusing the `name:type` token from typed shape fields); not built here because it is a language change of its own.
