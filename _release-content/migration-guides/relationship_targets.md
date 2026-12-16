---
title: Relationships may point to many entities
pull_requests: []
---

- STUB (ALICE TO WRITE): `Relationship` NOW HAS `type Targets: RelationshipSourceCollection`; `Entity` MEANS ONE TARGET (AS BEFORE), A COLLECTION MEANS MANY. THE DERIVE SETS IT FROM THE FIELD TYPE.
- REMOVED: `Relationship::get`. READ `targets()` INSTEAD; CONCRETE TYPES KEEP THEIR OWN READERS (`ChildOf::parent()`). GENERIC CODE THAT NEEDS ONE TARGET: BOUND `R: Relationship<Targets = Entity>` AND USE `*r.targets()`.
- REMOVED: `Relationship::set_risky`. USE `targets_mut_risky()`.
- CHANGED: `Query::related`, `Query::root_ancestor`, `Query::iter_ancestors`, `Query::iter_siblings`, `AncestorIter`, EVENT PROPAGATION THROUGH `&'static R` (`Traversal`) AND `HierarchyPropagatePlugin` NOW REQUIRE `R: Relationship<Targets = Entity>`: "THE PARENT" ONLY EXISTS FOR SINGLE-TARGET RELATIONSHIPS. NO CHANGE FOR `ChildOf`.
- CHANGED: `RelationshipAccessor(Initializer)::Relationship`: `entity_field_offset` REPLACED BY `targets: RelationshipTargetsAccess` (`Single { offset }` FOR THE OLD BEHAVIOUR, `Many(RelationshipCollectionOps)` FOR MANY TARGETS; UNTYPED COMPONENTS FILL IN THE OPERATIONS THEMSELVES).
- NEW: `Relationship::iter_targets()` ITERATES THE TARGETS WITHOUT IMPORTING `RelationshipSourceCollection`. `Relationship` IS NOW IN THE PRELUDE (LIKE `RelationshipTarget`).
