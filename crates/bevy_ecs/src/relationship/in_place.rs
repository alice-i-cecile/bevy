//! Single relationship changes that only edit existing target collections, made without planning a changeset.

use smallvec::SmallVec;

use crate::{
    component::ComponentId,
    entity::Entity,
    relationship::{edit_in_place, RelationshipAccessor, RelationshipCollectionOps},
    world::World,
};

/// A target, its relationship target component and operations, and whether the source is added to it.
type TargetEdit = (Entity, ComponentId, RelationshipCollectionOps, bool);

/// Relationship changes for one entity that can all be made by editing existing target collections in place.
///
/// When possible, this skips planning a [`Changeset`](crate::world::changeset::Changeset):
/// the entity's own change is made as usual, and the targets are edited after any
/// [`Discard`](crate::lifecycle::Discard) or [`Remove`](crate::lifecycle::Remove) is triggered and before any
/// [`Add`](crate::lifecycle::Add) or [`Insert`](crate::lifecycle::Insert) is, keeping both sides consistent for observers.
pub(crate) struct InPlaceEdits {
    entity: Entity,
    /// Entities usually have one relationship, changing at most two targets.
    edits: SmallVec<[TargetEdit; 2]>,
}

impl InPlaceEdits {
    /// No edits: the relationships of `entity` do not change.
    pub(crate) fn none(entity: Entity) -> Self {
        Self {
            entity,
            edits: SmallVec::new(),
        }
    }

    /// Plans relating `entity` to the targets of its relationship components among `components` (`adding`),
    /// or unrelating it from them.
    ///
    /// Returns `None` if any target needs more than an in-place edit, or if `entity` has a relationship target among `components`.
    pub(crate) fn plan(
        world: &World,
        entity: Entity,
        components: impl IntoIterator<Item = ComponentId>,
        adding: bool,
    ) -> Option<Self> {
        let mut edits = Self::none(entity);
        for id in components {
            match world.components().get_info(id)?.relationship_accessor() {
                Some(&RelationshipAccessor::Relationship {
                    entity_field_offset,
                    relationship_target,
                    ..
                }) => {
                    let ptr = world.get_by_id(entity, id)?;
                    // SAFETY: `ptr` points to the component `id`, whose `Entity` field is at `entity_field_offset`.
                    let target = unsafe { *ptr.byte_add(entity_field_offset).deref::<Entity>() };
                    edits.push(world, relationship_target, target, adding)?;
                }
                Some(RelationshipAccessor::RelationshipTarget { .. }) => return None,
                None => {}
            }
        }
        Some(edits)
    }

    /// Plans changing the target of `entity`'s relationship `id` from `previous` to `target`.
    ///
    /// Returns `None` if either target needs more than an in-place edit: `previous` would lose its last source,
    /// `target` has no relationship target yet or holds a single source, or `target` is missing or is `entity`.
    pub(crate) fn plan_change(
        world: &World,
        entity: Entity,
        id: ComponentId,
        previous: Option<Entity>,
        target: Entity,
    ) -> Option<Self> {
        let Some(&RelationshipAccessor::Relationship {
            relationship_target,
            ..
        }) = world.components().get_info(id)?.relationship_accessor()
        else {
            return None;
        };
        let mut edits = Self::none(entity);
        if let Some(previous) = previous {
            edits.push(world, relationship_target, previous, false)?;
        }
        edits.push(world, relationship_target, target, true)?;
        Some(edits)
    }

    fn push(
        &mut self,
        world: &World,
        relationship_target: ComponentId,
        target: Entity,
        adding: bool,
    ) -> Option<()> {
        // Self-referential relationships are validated by the planner.
        if target == self.entity {
            return None;
        }
        let Some(&RelationshipAccessor::RelationshipTarget { ops, .. }) = world
            .components()
            .get_info(relationship_target)
            .and_then(|info| info.relationship_accessor())
        else {
            return None;
        };
        // Missing targets, and targets without their relationship target, are left to the planner.
        let sources = world
            .get_entity(target)
            .ok()?
            .get_by_id(relationship_target)
            .ok()?;
        let in_place = if adding {
            !ops.single
        } else {
            // SAFETY: `sources` is the component `relationship_target`, which `ops` were registered for.
            unsafe { (ops.len)(sources) > 1 }
        };
        in_place.then(|| self.edits.push((target, relationship_target, ops, adding)))
    }

    /// Edits the targets, without triggering any lifecycle event.
    pub(crate) fn apply(self, world: &mut World) {
        let source = [self.entity];
        for (target, id, ops, adding) in self.edits {
            let (removes, adds): (&[Entity], &[Entity]) = if adding {
                (&[], &source)
            } else {
                (&source, &[])
            };
            edit_in_place(world.entity_mut(target).into(), id, &ops, removes, adds);
        }
    }
}
