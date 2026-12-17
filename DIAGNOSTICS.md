# llmlang Diagnostic Codes

This document maps the token-efficient diagnostic codes emitted by the compiler to human-readable explanations.

## Errors (E)
- **E000**: Unexpected EOF during parsing.
- **E001**: Unexpected token encountered. Also reported for a function definition (`:`) inside another function's body: an operator or call in the previous function took more operands than were written, so its body ran on into the next definition (often `- 1` written for `-1`).
- **E002**: Expected identifier after definition marker (`:` or `#`).
- **E003**: De Bruijn index out of bounds.
- **E004**: Variable already moved; cannot access.
- **E005**: Cannot move variable; already moved.
- **E006**: Unknown shape name, including a shape-typed parameter whose shape does not exist (`: f r:Reciept`).
- **E007**: Field not found in shape.
- **E008**: Unsupported binary operation.
- **E009**: Branch stack state mismatch (linear typing violation).
- **E010**: Unknown function in Apply operation.
- **E011**: Function call returned void or invalid value.
- **E012**: Only named function calls supported in Apply.
- **E013**: Unknown identifier.
- **E014**: Expansion parameter access error.
- **E015**: Only shapes and defines can be exported.
- **E016**: Cannot move a borrowed variable.
- **E017**: Could not read or locate module signature.
- **E018**: Imported symbol not found in module signature.
- **E019**: `M "test"` metadata must target a function definition (`:`).
- **E020**: Ambiguous field: the instance's shape is unknown and the field sits at different positions in different shapes. Bind the value from `N`, `ju`, `db query`, or a function that returns one of them.
- **E021**: Bad or unsupported `--target` triple, or its backend is not built in.
- **E022**: Type annotation error: an unknown type in a shape declaration (`cents:decimal`) or on a parameter (`rate:float`), or a `name:type` annotation anywhere else (`L total:int 5`).
- **E023**: A shape declares the same field twice.
- **E025**: Named query parameter error: `:name` is not a field of the params shape, the SQL mixes `:name` with `?`, or the params value's shape is unknown and the named fields sit at different positions in the shapes that have them.
- **E027**: Row helper or join error: `db insert` / `db get` with a table that is not a literal identifier (`name` or `schema.name`), a row or key value whose shape is unknown (for example a function parameter), or an undeclared result shape; `jn` with a non-literal key or output shape, an input whose shape is unknown, a key field missing on one side, or an output field on neither input. See SPEC-db-helpers.md.
- **E028**: The same name imported from two modules (`I http get` and `I db get`); keep one and use the other module's longer form.
- **E026**: Guard error: `M "guard"` or `M "deny"` not on a function definition, on a function with no parameters, with a malformed spec (`"name"` or `"name:arg"` for guard; `"name"` for deny), naming a function that does not exist, with the wrong arity (1 for `"name"`, 2 for `"name:arg"`, 1 for deny), or `M "deny"` without any `M "guard"` or duplicated on the same handler. See SPEC-guards.md.
- **E024**: Type mismatch on a typed shape field: a value of a known, incompatible kind stored with `S` (text into `money`, a number into `str`, a float into `int`), or a typed value used where its kind cannot work (arithmetic on `str`, `sc`/`ss`/`sf` on numbers, `str` on text). Also an argument whose known kind or shape does not match a typed parameter (`"12.50"` to `cents:money`, a `Vendor` instance to `b:Bill`, an instance to a scalar parameter), and misuse of a typed parameter in its body. Values of unknown kind (untyped parameters, function results, untyped fields) are not checked.

## Warnings (W)
- **W001**: Variable leaked; defined but never consumed (linear typing violation).
