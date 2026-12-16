---
title: Relationship methods on `EntityWorldMut` return `Result`
pull_requests: []
---

- STUB (ALICE TO WRITE): `EntityWorldMut::{add_related, add_one_related, insert_related, remove_related, replace_related, replace_related_with_difference}` AND THE HIERARCHY SHORTHANDS (`add_child(ren)`, `insert_child(ren)`, `detach_child(ren)`, `replace_children(_with_difference)`) NOW RETURN `Result<&mut Self, RelationshipError>`.
- WHY: THEY PREVIOUSLY PANICKED ON MISSING ENTITIES (OR WARNED ON SELF-REFERENCE) PART-WAY THROUGH. THEY NOW VALIDATE FIRST AND CHANGE NOTHING ON ERROR.
- MIGRATION: ADD `?` (SYSTEMS, OBSERVERS AND TESTS CAN RETURN `Result`), OR `.unwrap()`/`.expect(...)` WHERE FAILURE IS IMPOSSIBLE.
- `EntityCommands` VERSIONS ARE UNCHANGED; FAILURES GO TO THE COMMAND ERROR HANDLER.
- `WithRelated`/`WithOneRelated` (E.G. IN `children![]`) REPORT FAILURES THROUGH THE FALLBACK ERROR HANDLER.
- `WorldInstanceSpawnError` HAS A NEW `Relationship` VARIANT.

```rust
// 0.X
world.entity_mut(parent).add_child(child);

// 0.Y
world.entity_mut(parent).add_child(child)?;
```
