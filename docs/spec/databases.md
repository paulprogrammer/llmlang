# llmlang Spec: Databases, Row Helpers, and Joins
[OPTIONAL PART — Core spec: `LLM_SPEC.md`]

Load this part when using SQL databases (`I db`), named `:param` queries, row helpers (`insert`, `get`), or in-memory joins (`jn`).

## 1. Named Parameters and Batch Execution
* **Named parameters:** in a literal SQL string (`"..."` or raw `"""..."""`) passed to `db query`/`db exec`, `:name` binds the params shape's field `name` (repeatable, any order). Checked at compile time (`E025`). Details: `docs/databases.md`.
* **Batch:** `db exec` binds row 0 of its params instance; one statement per row.
* **Driver auto-linking:** passing literal `"sqlite"`, `"postgresql"`/`"postgres"`, `"duckdb"`, `"redis"`/`"valkey"`, or `"mongodb"`/`"mongo"` to `connect`/`connect_binding` links the corresponding driver automatically. Dynamic driver names require `I <driver> enabled` (`sqlite`, `pg`, `duckdb`, `redis`, `mongodb`, or `I db load_driver` for 3rd-party drivers).

## 2. Row Helpers and In-Memory Joins (`jn`)
* **Insert:** `insert db "table" rows` (`I db insert`) inserts every row; columns are the shape's field names. Returns rows inserted, or `-1` with the error set (`"row N: ..."`). Not atomic: wrap in `pg begin`/`commit` (or `exec "BEGIN"`/`"COMMIT"`).
* **Get:** `get db "table" "Out" key` (`I db get`) selects `Out`'s fields where every field of the key's shape equals its value (ANDed). Same result as `db query`.
* **Join (`jn`):** `jn left right "key" "Out"` (or `"lkey=rkey"`): in-memory inner equi-join, one `Out` row per matching pair; fields filled by name, left first. Text keys compare by content; `0`/NULL never matches. Left order, then right order.
* Inputs to `insert`, `get`, and `jn` must have a known shape (from `N`, `ju`, `db query`/`get`, `jn`, a function result, or a shape-typed parameter). Non-shape parameters fail with `E027`. Table names are literal identifiers.
* **Escape hatch:** ordering, ranges, `OR`/`IN`, aggregates, outer joins, upserts, `RETURNING`: use `db query`/`db exec` with `:name` parameters.
* **Errors:** `E027`, `E028` (see `docs/diagnostics.md`). Full design: `docs/design/SPEC-db-helpers.md`.

## 3. Built-in Module (`db`)
| Module | Signatures (`: sym arity -> ret params...`) |
| :--- | :--- |
| `db` | `connect 2 -> handle driver:str conn:str`, `connect_binding 2 -> handle driver:str binding:str`, `query 4 -> any_shape db:handle sql:str shape:str params:any_shape`, `exec 3 -> int db:handle sql:str params:any_shape`, `insert 3 -> int db:handle table:str rows:any_shape`, `get 4 -> any_shape db:handle table:str shape:str key:any_shape`, `error 1 -> str db:handle`, `load_driver 1 -> int path:str`, `null 0 -> str`, `is_null 1 -> bool v:str` |
