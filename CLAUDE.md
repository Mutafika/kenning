# kenning (Rust, TypeScript / TSX and Swift code navigation CLI)

`cd` into the repo and ask; the index is built and refreshed automatically. Every output row is
`path:line<TAB>detail`. Qualified names in the output (`Engine::open`) can be passed straight back.

```
kenning context <name>               # signature + callers + callees + tests (5 per group)
kenning callers <name> [container] [path:S]  # direct calls + candidates including [value-ref] callbacks
kenning callers <name> --audit       # also check remaining whole-word source matches [text]
kenning impact  <name>               # transitive callers = what breaks if it changes
kenning tests   <name>               # tests that reach it (what to run after a change)
kenning tests   --since HEAD         # tests for edited Rust functions, including body-only edits
kenning read    <name> | <path>:<line> [--max-lines N]  # definition body / enclosing item
kenning def     <name>               # location + signature + doc line
kenning callees <name>               # what it calls
kenning path    <from> <to>          # call chain between two functions
kenning impls   <trait|type>         # implementations
kenning text    <term>... [-e] [path:<dir>]  # full-text search (code and docs) with enclosing fn / heading
kenning outline <path|dir>           # structure of a file / crate without reading it
kenning search  reachable:0          # unreachable (dead) definitions
kenning uncovered unsafe:1           # fn/methods no test reaches (facets: unsafe: self: reaches: reachable-from:)
kenning changes --since HEAD         # semantic diff of uncommitted work (broken calls / sig changes / dead)
```

Narrow same-named symbols with `lang:rust`, `lang:ts`, `lang:swift`, `path:` or a container (`-` for free functions).
TS and Swift resolution uses syntax only. Check candidates. Language graphs are separate.
For Rust, `bake` adds rust-analyzer precision, `changes --since HEAD` checks edits and `cargo check` verifies them.
Details in `kenning read docs/GUIDE.md#<heading>`.
