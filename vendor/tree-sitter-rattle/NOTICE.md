# Notices

## tree-sitter-rust (MIT)

This grammar is built on [tree-sitter-rust](https://github.com/tree-sitter/tree-sitter-rust)
v0.24.2 (commit `77a3747266f4d621d0757825e6b11edcbf991ca5`), Copyright (c) 2017 Maxim Sokolov,
MIT licence. These parts come from it:

- `vendor/tree-sitter-rust/grammar.js`: upstream's `grammar.js`, unmodified, with upstream's
  `LICENSE` next to it. It is read only when the parser is generated.
- `src/scanner.c`: upstream's external scanner with its functions renamed, plus the Rattle parts
  (marked `Rattle:` in the file).
- `queries/highlights.scm`, `queries/injections.scm`, `queries/tags.scm`: upstream's queries, with
  Rattle sections added.
- `test/corpus/async.txt`, `declarations.txt`, `error.txt`, `expressions.txt`, `literals.txt`,
  `macros.txt`, `patterns.txt`, `source_files.txt`, `types.txt`: upstream's 151 test cases,
  unmodified. They check that plain Rust code still parses as before.

The generated files in `src/` (`parser.c`, `grammar.json`, `node-types.json`, `tree_sitter/*.h`)
are produced by the tree-sitter CLI from the files above.

## tree-sitter CLI (MIT): the generator

The generated files in `src/` were written by the [tree-sitter](https://github.com/tree-sitter/tree-sitter)
CLI 0.27.3 (commit `a1e07467b9bcfffe154936c496450ef0f7c0e80a`), Copyright (c) 2018 Max Brunsfeld,
MIT licence. The three header files `src/tree_sitter/alloc.h`, `array.h` and `parser.h` are the
CLI's own templates, shipped here under the same MIT terms as `LICENSE`.

## Rattle's syntax specification (Apache-2.0): the source of the language rules

The rules for the Rattle forms were learned by reading the syntax specification and the
documentation of [Rattle](https://github.com/anthropics/rattle) (Apache License 2.0), at commit
`3237c1496bb7566637d2bacf51c67d8c984d4e56`. Upstream notice: Copyright 2026 Anthropic PBC.
The files read, as paths inside that repository:

| File | What was learned from it |
|---|---|
| `rattle/compiler/syntax/specs/Grammar/Items.antt` | functions with clauses, ghost blocks, ghost members and fields, `logic` and `level`, where predicates, named impls, modifiers, `struct ... where ...;` |
| `rattle/compiler/syntax/specs/Grammar/Types.antt` | level arguments on `Fn<m>(..)` and `fn<m>(..)`, generic arguments (negative literals), bounds |
| `rattle/compiler/syntax/specs/Grammar/Patterns.antt` | pinned bindings, numbered fields in struct patterns |
| `rattle/compiler/syntax/specs/Grammar/Words.antt` | when `pin` is a keyword; `&pin mut`, `&pin const` |
| `rattle/compiler/syntax/specs/Grammar/Expressions.antt` and `rattle/third_party/rust/compiler/syntax/specs/Grammar/Expressions.antt` | clauses and their words, closures and async blocks with clauses, `prove!`, `do { } finally { }`, ranges |
| `rattle/compiler/syntax/specs/Internal/Tests.antt` | which words start a clause |
| `rattle/compiler/syntax/specs/AnttText.antt` | where the proof text inside a clause ends: braces, comments, strings, escaped names, byte literals |
| `rattle/compiler/syntax/README.md` | the reserved words `requires`, `ensures`, `ghost` |
| `rattle/docs/MACROS.md` | contracts inside `macro_rules!`, `derive()` rules |
| `rattle/docs/REFERENCE.md` | clause words and their places |

Rattle's specification informed the added rules. The nine Rust corpus files listed above are
upstream's tests, unmodified. The Rattle-specific fixtures (`test/corpus/rattle.txt`,
`test/corpus/rattle-errors.txt`, `test/corpus/rattle-forms.txt`, `test/highlight/rattle.rt` and
`test/tags/rattle.rt`) were written for this grammar. The measured Rattle corpus is not bundled:
the measurements in the README were made by parsing Rattle's own files, which are not included
here.
