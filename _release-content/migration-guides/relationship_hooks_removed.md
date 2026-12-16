---
title: Relationships are no longer maintained by component hooks
pull_requests: []
---

- STUB (ALICE TO WRITE): RELATIONSHIPS ARE NOW KEPT IN SYNC BY THE INSERT/REMOVE/SPAWN/DESPAWN PATHS THEMSELVES, NOT BY COMPONENT HOOKS. WHY: HOOKS COULD NOT UPDATE BOTH SIDES BEFORE OBSERVERS RAN.
- REMOVED: `Relationship::on_insert`, `Relationship::on_discard`, `RelationshipTarget::on_discard`, `RelationshipTarget::on_despawn`. HAND-WRITTEN `Component` IMPLS THAT REGISTERED THEM: DELETE THOSE HOOK REGISTRATIONS; THE DERIVE NO LONGER ADDS THEM.
- REMOVED: `RelationshipHookMode`, `HookContext::relationship_hook_mode`, `EntityWorldMut::insert_with_relationship_hook_mode`, `BundleWriter::write_with_relationship_hook_insert_mode`.
- CHANGED: `ReflectComponent::apply_or_insert_mapped` AND THE REFLECTED BUNDLE EQUIVALENT NO LONGER TAKE A `RelationshipHookMode` ARGUMENT. JUST DROP THE ARGUMENT.
- CHANGED: `RelationshipAccessorInitializer` HAS NEW REQUIRED FIELDS (`register_counterpart`, AND `ops` FOR TARGETS, BUILT WITH `RelationshipTargetOps::new::<T>()`). ONLY AFFECTS DYNAMIC RELATIONSHIP COMPONENTS REGISTERED BY HAND.
- CHANGED: REGISTERING A RELATIONSHIP (OR TARGET) COMPONENT NOW ALSO REGISTERS ITS COUNTERPART.
- NEW: `World::retarget_related::<R>(from, to)` MOVES ALL SOURCES FROM ONE TARGET TO ANOTHER IN ONE OPERATION, KEEPING EXTRA DATA ON THE RELATIONSHIP.
