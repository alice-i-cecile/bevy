---
title: Relationship components can no longer be modified in place
pull_requests: [TODO]
---

As part of our efforts to improve robustness when modifying relationships,
several methods that could previously be used to update relationships in place
now correctly fail when (mis)used in this way.

Specifically, `World::modify_component(_by_id)` now fails, rather than succeeding incorrectly.

Like usual, when attempting to modify immutable components, you should be removing and then reinserting them, or for relations specifically, prefer the relationship-specific helper methods such as `add_related` or `detach_child`.

As additional cleanup during this work:

- `World::modify_component` and `modify_component_by_id` now return a `Result`, rather than a nested `Result<Option>`
- `EntityWorldMut::modify_component` and `modify_component_by_id` also return `Result<R, ModifyComponentError>` instead of `Option<R>`. The `World` versions wrap entity fetch failures as `ModifyComponentError::EntityFetch`, where they previously returned `EntityMutableFetchError` directly.
