# llmlang Diagnostic Codes

This document maps the token-efficient diagnostic codes emitted by the compiler to human-readable explanations.

## Errors (E)
- **E000**: Unexpected EOF during parsing.
- **E001**: Unexpected token encountered.
- **E002**: Expected identifier after definition marker (`:` or `#`).
- **E003**: De Bruijn index out of bounds.
- **E004**: Variable already moved; cannot access.
- **E005**: Cannot move variable; already moved.
- **E006**: Unknown shape name.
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
- **E022**: Field type error: an unknown type in a shape declaration (`cents:decimal`), or a `name:type` annotation outside one (`L total:int 5`).
- **E023**: A shape declares the same field twice.
- **E025**: Named query parameter error: `:name` is not a field of the params shape, the SQL mixes `:name` with `?`, or the params value's shape is unknown and the named fields sit at different positions in the shapes that have them.
- **E026**: Guard error: `M "guard"` not on a function definition, on a function with no parameters, with a malformed spec (`"name"` or `"name:arg"`), naming a function that does not exist, or with the wrong arity (1 for `"name"`, 2 for `"name:arg"`). See SPEC-guards.md.
- **E024**: Type mismatch on a typed shape field: a value of a known, incompatible kind stored with `S` (text into `money`, a number into `str`, a float into `int`), or a typed value used where its kind cannot work (arithmetic on `str`, `sc`/`ss`/`sf` on numbers, `str` on text). Values of unknown kind (parameters, function results, untyped fields) are not checked.

## Warnings (W)
- **W001**: Variable leaked; defined but never consumed (linear typing violation).
