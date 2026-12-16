---
title: Relationship components can no longer be mutated in place
pull_requests: [TODO]
---

- MODIFY_COMPONENT NOW REFUSES RELATIONSHIP COMPONENTS (E.G. `CHILDOF`): WARNS, CHANGES NOTHING, RETURNS `None` / `Ok(None)`
- APPLIES TO `World::modify_component(_by_id)` AND `EntityWorldMut::modify_component(_by_id)`
- `RelationshipTarget` COMPONENTS (E.G. `CHILDREN`) ARE UNAFFECTED
- MIGRATION: INSERT A NEW RELATIONSHIP VALUE, OR USE `add_related` / `add_child` ETC., INSTEAD OF MUTATING IN PLACE
- REFLECTION: DERIVED RELATIONSHIPS WERE ALREADY IMMUTABLE, SO `ReflectComponent::reflect_mut` / `reflect_unchecked_mut` / `apply` ALREADY REFUSED THEM; THEY NOW WARN AND RETURN `None` / DO NOTHING INSTEAD OF PANICKING
- NEW `ReflectComponent::modify`: REFLECTED EQUIVALENT OF `modify_component`, WORKS ON IMMUTABLE COMPONENTS, FIRES DISCARD / INSERT HOOKS AND OBSERVERS
- `ReflectComponentFns` HAS A NEW `modify` FIELD: CUSTOM `ReflectComponentFns` BUILT WITH A STRUCT LITERAL MUST SET IT (OR START FROM `ReflectComponentFns::new`)
- BRP `world.mutate_components`: IMMUTABLE COMPONENTS NOW MUTATED VIA REINSERTION (PREVIOUSLY PANICKED); RELATIONSHIPS RETURN AN ERROR, INSERT THEM INSTEAD
