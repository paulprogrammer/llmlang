# llmlang Diagnostic Codes

This document maps the token-efficient diagnostic codes emitted by the compiler to human-readable explanations. Compiler and MCP diagnostics are emitted as `CODE (file:line): <actionable explanation>`.

## Errors (E)
- **E000**: Unexpected EOF during parsing, or unterminated raw multiline string literal (`"""..."""`).
- **E001**: Unexpected token encountered, non-finite float overflow literal, `[...]` group boundary error (empty `[]`, missing operand before `]`, or extra token before `]`), or stray top-level expression / extra trailing tokens after a function body (only `:`, `#`, `I`, `X`, and `M` are allowed at top level). Also reported for a function definition (`:`) inside another function's body: an operator or call in the previous function took more operands than were written, so its body ran on into the next definition (often `- 1` written for `-1`).
- **E002**: Expected identifier after definition marker (`:` or `#`), binding/branch name, or channel type. Commonly triggered when a standalone identifier or `:type` declaration (`# Box N:int`, `: R:int`) uses a reserved exact-word uppercase keyword (`N`, `G`, `S`, `A`, `M`, `X`, `L`, `I`, `R`) or a reserved lowercase keyword (`match`, `par`, `fan`, `pmap`, `chan`, `csend`, `csend_to`, `crecv`, `crecv_to`, `cclose`, `map`, `flt`, `jpo`, `jpa`, `str`, `rt`, `ge`, `le`, `ne`, etc.). Multi-character identifiers starting with uppercase keywords (such as `InvoiceRow`, `Node`, `StoredFile`, `Ledger`, `Amount`) are valid.
- **E003**: De Bruijn index out of bounds.
- **E004**: Variable already moved; cannot access.
- **E005**: Cannot move variable; already moved.
- **E006**: Unknown shape name, including a shape-typed parameter or return type whose shape does not exist (`: f:int r:Reciept`, `: f:Reciept`).
- **E007**: Field not found in shape.
- **E008**: Unsupported binary operation.
- **E009**: Linear typing / ownership violation: branch arms (`?` or `match`) move different sets of outer variables (excluding diverging arms ending in `R`), a `match` pattern attempts to move/consume variables (`match pattern cannot consume or move variables`), or parallel/trap branches disagree.
- **E010**: Unknown function in Apply operation.
- **E011**: Function call returned void or invalid value.
- **E012**: Only named function calls supported in Apply.
- **E013**: Unknown identifier.
- **E014**: Expansion parameter access error.
- **E015**: Only shapes and defines can be exported.
- **E016**: Cannot move a borrowed variable.
- **E017**: Could not read or locate module signature.
- **E018**: Imported symbol not found in module signature.
- **E019**: `M "test"` metadata must target a function definition (`:`) taking no parameters, or an implied/imported component was not found in the `-I` search paths (`llmlang components`).
- **E020**: *(Retired / historical)* Previously emitted for ambiguous `G`/`S` field offsets on untyped values; with mandatory static types, `G`/`S` on a non-shape value now fails with `E024` (or `E006` for `map`/`flt`).
- **E021**: Bad or unsupported `--target` triple or `--cpu` selection, or its backend is not built in.
- **E022**: Type annotation error: a missing or unknown type on a function return type (`: main` or `: f:decimal`), parameter (`x` or `rate:float`), shape field (`x` or `cents:decimal`), lowercase shape name (`# badShape id:int`), `chan` element type (`chan` nested `chan` or unknown type), `.llmi` entry, or a `name:type` annotation outside declarations (`L total:int 5`). Also reported when a function body begins with a bare variable or bare function call (`: id:int x:int x`, `: main:int dbl 3`), because the parameter loop interprets it as an untyped parameter; prefix with `$`, `>`, `@N`, or `[...]`.
- **E023**: Duplicate declaration: a shape (or `.llmi` shape entry) declares the same field twice, or a function declares the same parameter name twice.
- **E024**: Type or arity mismatch on a function call, shape field, parameter, return type, expanded template return type, `=`/`ne`/`ge`/`le` comparison, `match`, channel (`csend`/`csend_to`/`crecv`/`crecv_to`/`cclose`), structured concurrency bound/callback (`par`/`fan`/`pmap`), or builtin operand: calling a function with the wrong `@N` argument count, storing an incompatible kind with `S` (text into `money`, a number into `str`, a float into `int`/`money`), calling `A` on a non-shape, comparing `str`/`bytes` against a non-zero `int` with `=`/`ne`, using `ge`/`le` on `str`/`bytes`/`json`, using `f64` in bitwise `&`/`|`/`xor` or as a `?` condition, passing an incompatible argument (including `f64` to `money`, or non-zero `int`/`str`/`f64`/`Shape` to `handle`), raw fd `0`/`1`/`2` passed to `(`/`)`, returning or early-returning (`R`) a value incompatible with `: fn:ret_type`, `match` pattern/arm types disagreeing with the scrutinee or fellow arms, sending an incompatible value into `chan:<T>`, or misusing a typed value (arithmetic on `str`, `sc`/`ss`/`sf` on numbers, `str` on text, `f64` in `💰+`/`💰-`/`💰*`/`💰/`/`💰str`, or `G`/`S` on a non-shape value).
- **E025**: Named query parameter error: `:name` is not a field of the params shape, the SQL mixes `:name` with `?`, or the params value's shape is unknown and the named fields sit at different positions in the shapes that have them.
- **E026**: Guard error: `M "guard"` or `M "deny"` not on a function definition, on a function with no parameters, with a malformed spec (`"name"` or `"name:arg"` for guard; `"name"` for deny), naming a function that does not exist, with the wrong arity (1 for `"name"`, 2 for `"name:arg"`, 1 for deny), or `M "deny"` without any `M "guard"` or duplicated on the same handler. See [design/SPEC-guards.md](./design/SPEC-guards.md).
- **E027**: Row helper or join error: `db insert` / `db get` with a table that is not a literal identifier (`name` or `schema.name`), a row or key value whose shape is unknown (e.g. a non-shape `int` parameter), or an undeclared result shape; `jn` with a non-literal key or output shape, an input whose shape is unknown, a key field missing on one side, or an output field on neither input. See [design/SPEC-db-helpers.md](./design/SPEC-db-helpers.md).
- **E028**: The same function or shape name imported from two modules (`I http get` and `I db get`, or two shapes with the same name); keep one and use the other module's longer form.
- **E029**: Early return (`R`) used inside a `^` trap body/fallback or concurrent task/reducer (`par` branch, `fan` task or reducer). Move control flow outside the trap/task (for example into a `par` join body) or return a status value instead.
- **E030**: Expression nesting depth exceeds the compiler maximum (`128`) during parsing or HIR lowering. Flatten deeply chained expressions into helper functions or `L` bindings.
- **E031**: Loop-fork guard / concurrency bound violation: an unbounded recursive or mutually recursive call cycle crosses `par`/`fan`/`pmap` (move sequential loops outside `par`/`fan` or annotate the recursive function with `M "max_fork_depth" N` where `1 <= N <= 16`), an invalid literal worker/branch/count/capacity bound (`par` limit `1..=1024` and branch count `1..=64`, `fan` limit `1..=1024` and count `>= 0`, `pmap` limit `1..=1024`, `chan` capacity `1..=1048576`), or `M "max_fork_depth"` not attached to `:` with an integer literal in `1..=16`.
- **E032**: Data-race guard: mutating a captured outer Shape instance via `S` or `A` (directly, through a local alias, or through a helper function taking a Shape parameter) inside a concurrent `par` branch or `fan` task. Compute values inside tasks and mutate an accumulator Shape in `fan`'s ordered sequential reducer or `par`'s join body, or communicate via typed `chan:<T>` channels.
- **E033**: Pre-2.0 money syntax. `%` glued to a digit, `+`, `-`, `*`, `/`, or `str` used to mean money; write `💰12.50`, `💰+ a b`, `💰str m`. For modulo, put a space after `%` (`% 10 3`).

## Warnings (W)
- *(No warnings are currently emitted; `W001` unconsumed bindings are auto-dropped cleanly and `W002` untyped declarations are now `E022` hard errors.)*
