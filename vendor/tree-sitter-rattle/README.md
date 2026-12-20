# Tree-sitter Rattle

Vendored generated parser and external scanner from
[kaarneio/tree-sitter-rattle](https://github.com/kaarneio/tree-sitter-rattle/tree/8f96223b3b24729773ae17ab17fccfa969489831)
at revision `8f96223b3b24729773ae17ab17fccfa969489831` (MIT, Tree-sitter ABI 15).
See [LICENSE](LICENSE) and [NOTICE.md](NOTICE.md) for attribution.

The grammar handles Rattle's Rust-like declarations, imports and executable
bodies, with opaque AnTT text in contracts and proofs. TokenSave indexes
ordinary declarations and references in `.rt` files through its Rust syntax
walker. The indexing fixture covers functions, structs, methods, direct calls,
typed receiver calls, and simple cross-file `use` imports. Grouped, glob, and
aliased imports are subject to the Rust resolver's existing limitations.
References inside AnTT text and standalone `.antt` files are outside this scope.
