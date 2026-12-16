---
title: Relationships are no longer maintained by component hooks
pull_requests: []
---

- STUB (ALICE TO WRITE): RELATIONSHIPS ARE NOW KEPT IN SYNC BY THE INSERT/REMOVE/SPAWN/DESPAWN PATHS THEMSELVES, NOT BY COMPONENT HOOKS. WHY: HOOKS COULD NOT UPDATE BOTH SIDES BEFORE OBSERVERS RAN.
- REMOVED: `Relationship::on_insert`, `Relationship::on_discard`, `RelationshipTarget::on_discard`, `RelationshipTarget::on_despawn`. HAND-WRITTEN `Component` IMPLS THAT REGISTERED THEM: DELETE THOSE HOOK REGISTRATIONS; THE DERIVE NO LONGER ADDS THEM.
- REMOVED: `RelationshipHookMode`, `HookContext::relationship_hook_mode`, `EntityWorldMut::insert_with_relationship_hook_mode`, `BundleWriter::write_with_relationship_hook_insert_mode`.
- CHANGED: `ReflectComponent::apply_or_insert_mapped` AND THE REFLECTED BUNDLE EQUIVALENT NO LONGER TAKE A `RelationshipHookMode` ARGUMENT. JUST DROP THE ARGUMENT.
- CHANGED: `RelationshipAccessorInitializer` (ONLY AFFECTS DYNAMIC RELATIONSHIP COMPONENTS REGISTERED BY HAND):
  - NEW `register_counterpart: Option<fn>` ON BOTH VARIANTS; `None` IF YOU REGISTER BOTH SIDES YOURSELF.
  - `Relationship` GAINS `from`: BUILDS A VALUE POINTING TO AN ENTITY (DYNAMIC `Relationship::from`). NEEDED BECAUSE INSERTING A TARGET NOW GIVES ITS LISTED SOURCES A RELATIONSHIP.
  - `RelationshipTarget`: `iter` REPLACED BY `ops: RelationshipCollectionOps`, A PUBLIC STRUCT OF TYPE-ERASED COLLECTION FUNCTIONS (`for_each`, `len`, `add`, `remove`, `clear`, `from_entities`, `single`). TYPED: `RelationshipCollectionOps::for_target::<T>()`. UNTYPED: FILL IN THE FUNCTIONS; SAME SAFETY CONTRACT AS THE REST OF `ComponentDescriptor::new_with_layout`.
  - SAME CHANGES ON `RelationshipAccessor` (READ SIDE).
- DYNAMIC (SCRIPTING) RELATIONSHIPS ARE KEPT IN SYNC EXACTLY LIKE TYPED ONES: THE ENGINE ONLY USES THESE ERASED FUNCTIONS.
- CHANGED: REGISTERING A RELATIONSHIP (OR TARGET) COMPONENT NOW ALSO REGISTERS ITS COUNTERPART.
- NEW: `World::retarget_related::<R>(from, to)` MOVES ALL SOURCES FROM ONE TARGET TO ANOTHER IN ONE OPERATION, KEEPING EXTRA DATA ON THE RELATIONSHIP.
