# Aggregation Priorities Wildcard

Use ordered allowlists for both servers and layers. Only the server list
needs a wildcard: the set of installed servers is open-ended, whereas the
layer choices are fixed.

A preference used to admit fallback servers, while a formatting pipeline
excluded everything it did not name. Reusing the same list for both made it
hard to predict who would see a document. An exclusion list would add another
setting to reconcile without saying where the remaining servers belong.

The trade-off is a change for existing preference lists. Reproducible formatting
also requires explicit ordering: a wildcard cannot tell us how to order its
members.

The [specification](../specs/aggregation-priorities-wildcard.md) defines expansion
and how each strategy reads the list. The [user guide](../README.md) covers the
bridge settings.

## Related Decisions

- [concatenated-formatting-pipeline](concatenated-formatting-pipeline.md): the
  pipeline whose allowlist this generalizes
- [cross-layer-aggregation](cross-layer-aggregation.md): the same rule over layers
- [any-language-server-wildcard](any-language-server-wildcard.md): `"*"` in
  `languages`
