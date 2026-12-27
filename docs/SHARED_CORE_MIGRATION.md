# The search engine this server depends on

Full-text search reads the index that the Otzaria application builds, with the
application's own engine:
[Otzaria/SeforimSearchEngine](https://github.com/Otzaria/SeforimSearchEngine). It is the
only search engine in the server. The server keeps its own protocol, admission and
response formatting, and never builds, repairs or merges an index.

The engine the server used before (`Otzaria/otzaria_search_engine`, with its Tantivy fork
and FST patch) is archived. The records of that period stay as they were written:
[MIGRATION_VALIDATION.md](MIGRATION_VALIDATION.md), `validation/` and `benchmarks/`.

## The dependency

`mcp/Cargo.toml` pins the package `seforim-engine` to an exact commit of a released
engine version, without its default features: neither ONNX nor FAISS is compiled, and CI
checks that no ONNX runtime enters the dependency graph. The engine carries its own copy
of Tantivy, so the workspace needs no `[patch.crates-io]`.

To move to a newer engine:

1. Take the commit that the application pins, so both read and write the same index
   format (`seforim_engine::INDEX_FORMAT`).
2. Update `rev` in `mcp/Cargo.toml`, `ENGINE_VERSION` in `mcp/src/seforim/mod.rs` and
   `Cargo.lock`.
3. Run the commands below. `mcp/tests/fixtures/search_contract.json` holds the complete
   answers of 16 searches: explain every difference in it before accepting it.
   `cargo run -p otzaria-mcp --example search_contract` prints the new one.

## Index and identifier contract

- `<index>/library` holds one document per line of `seforim.db`, and `<index>/user` the
  personal books, attached databases and PDFs. The index has no titles, categories or
  text of official books: the server reads them from `seforim.db`.
- Official book IDs come only from `file_path = id:<bookId>`. Personal, attached and PDF
  results keep their own source and never get a `book_id`.
- An index in another format, one that is still being built, or a missing one disables
  the search tools with an explanation, also in `library_info`. The tools that read only
  SQLite stay available.

### An index of an older application

Applications from before SeforimSearchEngine wrote a Tantivy index directly in `<index>`
(`<index>/meta.json`). The server does not read it: the search tools and `library_info`
answer that the Otzaria application must be updated and build its new index. Path
detection takes such a folder only when no candidate holds a current index. Once the
application builds `<index>/library` there, the watcher opens it without a restart.

A server without the previous engine must therefore be released together with, or after,
the application that builds the new index.

## Concurrency and refresh

Search and maintenance use one admission lane; see
[admission-control.md](admission-control.md). The watcher debounces changes of the
database, a non-empty WAL and the `meta.json` of both indexes, and opens and publishes
new handles on an admitted worker, checking the file fingerprint before and after.

A snapshot swap is not a transaction across the database and the index. A line in which
the match is no longer found is marked `stale` and not highlighted, and a line that moved
to another book is returned without text. `data_version` is a file-generation hint, not a
transaction identifier.

The index is closed after a few idle seconds and while the application updates the
library, because the engine holds a shared lock that keeps the application from replacing
it.

## Footnotes

From schema 7 of `seforim.db` the bodies of footnotes are in `line_note`.
`mcp/src/inline_notes.rs` puts them back into the line by the application's rules, for
`get_text`, commentaries, link snippets and search snippets. Link offsets keep addressing
the stored text, without the inserted bodies.

## Validation commands

```sh
cargo fmt -p otzaria-mcp --check
cargo clippy --locked -p otzaria-mcp --all-targets --no-deps -- -D warnings
cargo test --locked -p otzaria-mcp
cargo tree --locked -p otzaria-mcp --edges normal --prefix none
cargo run --locked -p otzaria-mcp --example search_benchmark
```

CI runs the quality gates and builds release binaries for Linux and macOS (both
architectures) and Windows x86-64. Real-data tests need a library (`OTZARIA_TEST_DB`);
the synthetic fixtures always run. The synthetic benchmark compares revisions of the
server and does not predict the speed over a full library.
