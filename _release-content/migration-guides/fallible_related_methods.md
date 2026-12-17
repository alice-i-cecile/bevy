---
title: Related entity methods are fallible
pull_requests: [TODO]
---

- `EntityWorldMut::{add_related, insert_related, replace_related, replace_related_with_difference, add_one_related}` NOW RETURN `Result<&mut Self, RelationshipError>` INSTEAD OF `&mut Self`
- SAME FOR THE HIERARCHY WRAPPERS: `add_child(ren)`, `insert_child(ren)`, `replace_children(_with_difference)`
- NEW `RelationshipError`:
  - `MissingEntity(Entity)`: A GIVEN ENTITY DOES NOT EXIST (PREVIOUSLY PANICKED)
  - `SelfReferential(Entity)`: RELATING AN ENTITY TO ITSELF WITHOUT `allow_self_referential` (PREVIOUSLY A WARNING FROM THE RELATIONSHIP HOOK, AND THE ENTITY WAS SKIPPED)
- EVERY ENTITY IS CHECKED BEFORE ANYTHING CHANGES: A CALL THAT RETURNS AN ERROR HAS CHANGED NOTHING
- UNCHANGED (STILL `&mut Self`, CANNOT FAIL): `remove_related`, `detach_child(ren)` (ENTITIES THAT DO NOT EXIST ARE TRIVIALLY NOT RELATED AND ARE IGNORED), `detach_all_related`, `detach_all_children`, `despawn_related`, `despawn_children`, `with_child(ren)`, `with_related(_entities)`
- MIGRATION: ADD `?` (CONVERTS INTO `BevyError`), OR `.unwrap()` / `.expect(...)` WHERE FAILURE IS IMPOSSIBLE; CHAINS LIKE `.add_child(a).add_child(b)` BECOME `.add_child(a)?.add_child(b)?`
- `EntityCommands` VERSIONS STILL RETURN `&mut Self`; FAILURES GO TO THE COMMAND ERROR HANDLER. WITH THE DEFAULT HANDLER THIS PANICS: E.G. `commands.entity(e).add_child(e)` WAS A WARNING AND NOW PANICS BY DEFAULT (CONFIGURE THE ERROR HANDLER TO WARN INSTEAD)
- SAME FOR SPAWNING WITH `WithRelated` / `WithOneRelated`, WHICH REPORT THROUGH THE FALLBACK ERROR HANDLER
- BRP `world.reparent_entities` IS NOW ALL-OR-NOTHING: A MISSING ENTITY RETURNS `entity_not_found` WITHOUT REPARENTING ANY OF THE OTHERS
