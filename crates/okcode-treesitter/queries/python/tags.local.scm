; Local override, used IN ADDITION to upstream's tags.scm. Upstream captures
; classes, functions and module-level assignments but no docstrings — the
; single highest-signal piece of documentation a Python symbol carries.
;
; `@doc` here is NOT tied to the same match as `@definition.class` /
; `@definition.function` above (tree-sitter queries match independently);
; treesitter.rs links a standalone `@doc` capture to a definition by range
; containment — the innermost definition whose body's first statement this
; string is. That containment rule is also why this only needs "first
; statement of the block", not "first statement AND not already documented
; by a capture in the same match": nothing else captures `@doc` for Python.
(class_definition
  body: (block . (expression_statement (string) @doc)))

(function_definition
  body: (block . (expression_statement (string) @doc)))

; Call receivers, for the caller index: the same `call` node as upstream's pattern (merged by
; treesitter.rs), with the receiver when it is a plain name (`self`, a module alias, a local).
(call
  function: (attribute
    object: (identifier) @recv
    attribute: (identifier) @name)) @reference.call

; A local whose class is known: `x = Foo(...)` → bind x of Foo.
(assignment
  left: (identifier) @name
  right: (call function: (identifier) @of)) @reference.bind

; Type relationships: `class X(Base, mod.Mixin)` → `extends` references (of = X; a dotted base keeps
; its module as the receiver). Keyword arguments (`metaclass=`) are not bases.
(class_definition
  name: (identifier) @of
  superclasses: (argument_list (identifier) @reference.extends))
(class_definition
  name: (identifier) @of
  superclasses: (argument_list
    (attribute object: (identifier) @recv attribute: (identifier) @name) @reference.extends))
