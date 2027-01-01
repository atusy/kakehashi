# Bindings Query Specification

A `bindings.scm` query describes the scopes and names of a language, so that kakehashi
can answer name lookups from the syntax tree. This document describes the implemented
behavior. The reasons are in the
[lexical-name-resolution ADR](../architecture-decisions/lexical-name-resolution.md).

The feature is experimental and works only if kakehashi runs with
`KAKEHASHI_EXPERIMENTAL=true`.

## Query files

The query is read from `queries/<language>/bindings.scm` on the search paths and supports
the same [modelines](../README.md#query-modelines) as other queries. Queries for Bash, Go,
JavaScript, Lua, Python, Rust, and TypeScript are in
[`assets/queries/`](../../assets/queries). They are not included in the binary. Add the
absolute path to `assets/` (not `assets/queries/`) to `searchPaths`, keeping
existing parser paths. The loader appends `queries/<language>/bindings.scm`.

`locals.scm` files are not read, and `kind = "locals"` in a configuration is an error.

## Captures

| Capture | Meaning |
|---|---|
| `@scope`, `@scope.<label>` | A node that opens a scope. The root of the layer is always a scope. |
| `@definition`, `@definition.<label>` | The identifier that introduces a name, not the whole declaration. |
| `@reference`, `@reference.<label>` | An identifier that uses a name. |
| `@redirect` | An identifier whose definitions in the enclosing scope belong to an outer scope, as with Python's `global`. |

The engine gives labels no meaning of their own. They serve only as targets for the
properties below. `local`, `parent`, and `global` cannot be used as scope labels.

`(identifier) @reference` may cover every identifier, because nodes captured as definitions
are not treated as references. Other captures, such as `@_decl`, only extend the match, which
matters for `definition.visibility "after"`. If a predicate fails, the whole match is
discarded.

## Properties

`(#set! key value)` applies to all matching captures of the pattern, and
`(#set! @capture key value)` to one of them. The second form wins if both are present.

### Definitions

| `definition.scope` | The name is registered in |
|---|---|
| `local` (default) | the innermost enclosing scope |
| `parent` | the parent of that scope, or the root |
| `global` | the root of the layer |
| `<label>` | the `@scope.<label>` of the same match, even if it does not contain the definition |
| `nearest:<label>` | the closest enclosing scope with that label, or the root if there is none |

With `<label>`, a definition is not registered if the match has no scope with that label or
more than one.

| `definition.visibility` | The name is visible from |
|---|---|
| `scope` (default) | the start of the scope it is registered in |
| `after` | the end of the match, which is the largest end of any captured node |
| `declaration` | the start of the definition itself |

| `definition.rebind` | If the name is already defined |
|---|---|
| `merge` (default) | The definition joins the binding visible at its position. |
| `fresh` | It starts a new binding that shadows the earlier one. |
| `outer-or-local` | It joins the binding that a lookup from its scope finds, also in outer scopes. |

`merge` and `outer-or-local` start a new binding if they find none.

`definition.namespace` separates names such as types and variables. The default is `default`.

### References

`reference.namespace` lists the namespaces to search, separated by spaces and in order of
preference. The default is `default`. Namespaces must match exactly.

### Scopes

| Property | Value | Effect |
|---|---|---|
| `scope.inherits` | `true` (default) | Lookups continue to outer scopes. |
| | `false` | Lookups stop at this scope. |
| | namespaces separated by spaces | Only these namespaces continue. |
| `scope.visible-to-nested` | `true` (default) | Nested scopes see the names of this scope. |
| | `false` | Only code directly in this scope sees them. |

### Redirects

| `redirect.target` (required) | Definitions are registered in |
|---|---|
| `global` | the root of the layer |
| `nearest:<label>` | the closest outer scope with that label |
| `nearest-binding:<label>` | the closest outer scope with that label that already has the name |

`redirect.namespace` selects the namespace and defaults to `default`. A redirect overrides the
definitions' own `definition.scope` and `definition.rebind`. If no scope qualifies, the
definitions are not registered.

A capture with an invalid value for one of these properties, other than the free-form
namespaces and `scope.inherits`, is dropped.

## Resolution algorithm

1. Build the scope tree of the layer from the `@scope` captures.
2. Register the definitions, outer scopes first and in document order within a scope.
   Rebinds and redirects that look for an outer name therefore find it registered.
3. For a reference, search the scopes from the innermost outward. In each scope, try the
   namespaces in order and take the binding that became visible last, at or before the
   reference. If two became visible at the same place, the later definition wins.
4. Skip the names of an outer scope with `scope.visible-to-nested "false"`. Its
   `scope.inherits` still applies.
5. If nothing is found, the reference is unresolved.

A binding can have several definitions. Navigation goes to the last visible one at or before
the reference, or to the first one if all visible definitions come later, as with hoisted
functions.

## Example

In Lua, the `x` on the right of the second line refers to the first line:

```lua
local x = 1
local x = x + 1
print(x)
```

This pattern expresses it:

```scheme
((variable_declaration
   (assignment_statement
     (variable_list name: (identifier) @definition))) @_decl
 (#set! definition.visibility "after")
 (#set! definition.rebind "fresh"))
```

`@_decl` extends the match to the whole declaration, so the new `x` is visible only behind it.
`fresh` keeps the two variables apart, so renaming one does not change the other. The `x` in
`print(x)` resolves to the second line.

## LSP features

| Request | Native answer |
|---|---|
| `textDocument/definition` | The definition chosen above. On a definition, that definition itself. |
| `textDocument/references` | All references to the same binding in the layer, with its definitions if `includeDeclaration` is set. |
| `textDocument/documentHighlight` | The references and definitions, all of kind `Text`. |
| `textDocument/prepareRename` | The identifier's range, if it resolves. |
| `textDocument/rename` | Edits for all definitions and references of the binding. |

There is no native answer if the name is unresolved, the document or settings changed during
the request, or the region is adjusted by `#offset!` or `#trim!`. Rename also requires the new
name to match `[A-Za-z_][A-Za-z0-9_]*`. Declaration, type definition, and implementation
requests are never answered natively.

[Cross-layer aggregation](../architecture-decisions/cross-layer-aggregation.md) covers how
native answers combine with those of language servers.

## Known limitation

A redirect affects only where definitions are registered. References in the redirecting scope
are looked up in the usual way, so they can resolve to a binding of the same name in a scope
between them and the target. The ADR intends them to resolve at the target.
