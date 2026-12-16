//! Relationship targets whose sources are stored in a world-level index instead of the target component.

use alloc::vec::Vec;
use core::marker::PhantomData;

use bevy_platform::collections::HashMap;

use crate::{
    change_detection::{DetectChangesMut, Tick},
    component::ComponentId,
    entity::{hash_map::EntityHashMap, Entity},
    relationship::{RelationshipCollectionOps, RelationshipSourceCollection, RelationshipTarget},
    system::{
        ReadOnlySystemParam, SystemAccess, SystemMeta, SystemParam, SystemParamAccessConflict,
        SystemParamExclusivity, SystemParamValidationError,
    },
    world::{changeset::Changeset, unsafe_world_cell::UnsafeWorldCell, World},
};

/// The collection of a [`RelationshipTarget`] whose sources are kept in the world's relationship index.
///
/// The target component is then a marker: it is present while the entity has sources,
/// and they are read with [`World::related_sources`] or [`RelatedSources`].
///
/// TODO(ALICE): PROTOTYPE OF INDEX-BACKED TARGETS. ITERATING THE MARKER ITSELF YIELDS NOTHING.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IndexedSources;

impl RelationshipSourceCollection for IndexedSources {
    type SourceIter<'a> = core::iter::Empty<Entity>;
    const INDEXED: bool = true;

    fn new() -> Self {
        Self
    }

    fn with_capacity(_capacity: usize) -> Self {
        Self
    }

    fn reserve(&mut self, _additional: usize) {}

    fn add(&mut self, _entity: Entity) -> bool {
        true
    }

    fn remove(&mut self, _entity: Entity) -> bool {
        true
    }

    fn iter(&self) -> Self::SourceIter<'_> {
        core::iter::empty()
    }

    fn len(&self) -> usize {
        0
    }

    fn clear(&mut self) {}

    fn shrink_to_fit(&mut self) {}

    fn extend_from_iter(&mut self, _entities: impl IntoIterator<Item = Entity>) {}
}

impl crate::entity::MapEntities for IndexedSources {
    fn map_entities<E: crate::entity::EntityMapper>(&mut self, _entity_mapper: &mut E) {}
}

/// The sources of every index-backed relationship target, by relationship target component and target.
#[derive(Default)]
pub(crate) struct RelationshipIndex {
    targets: HashMap<ComponentId, EntityHashMap<Vec<Entity>>>,
}

impl RelationshipIndex {
    /// The sources of `target`'s relationship target component `id`, in the order they were added.
    pub(crate) fn sources(&self, id: ComponentId, target: Entity) -> &[Entity] {
        self.targets
            .get(&id)
            .and_then(|targets| targets.get(&target))
            .map_or(&[], Vec::as_slice)
    }

    /// Forgets every source of `target`.
    fn forget(&mut self, id: ComponentId, target: Entity) {
        if let Some(targets) = self.targets.get_mut(&id) {
            targets.remove(&target);
        }
    }

    /// Removes, then adds, sources of `target`.
    fn edit(&mut self, id: ComponentId, target: Entity, removes: &[Entity], adds: &[Entity]) {
        let targets = self.targets.entry(id).or_default();
        let sources = targets.entry(target).or_default();
        if removes.len() > 4 {
            let removed: crate::entity::EntityHashSet = removes.iter().copied().collect();
            sources.retain(|source| !removed.contains(source));
        } else {
            for removed in removes {
                if let Some(index) = sources
                    .as_slice()
                    .iter()
                    .rposition(|source| source == removed)
                {
                    sources.remove(index);
                }
            }
        }
        // The planner only adds sources that are not listed yet.
        sources.extend_from_slice(adds);
        if sources.is_empty() {
            targets.remove(&target);
        }
    }
}

/// Forgets every source of `target`, which is despawned or loses its marker.
pub(crate) fn forget_target(
    world: &mut World,
    target: Entity,
    id: ComponentId,
    _removes: &[Entity],
    _adds: &[Entity],
) {
    world.relationship_index.forget(id, target);
}

impl World {
    /// Returns the sources of `target`'s relationship target `T`, wherever they are stored.
    pub(crate) fn target_sources<T: RelationshipTarget>(&self, target: Entity) -> Vec<Entity> {
        if T::Collection::INDEXED {
            self.related_sources::<T>(target).to_vec()
        } else {
            self.get::<T>(target)
                .map(|sources| sources.iter().collect())
                .unwrap_or_default()
        }
    }

    /// Returns the sources of `target`'s index-backed relationship target `T`.
    ///
    /// TODO(ALICE): PROTOTYPE READ API FOR INDEX-BACKED TARGETS; COMPARE WITH `world.get::<Children>(e)`.
    pub fn related_sources<T: RelationshipTarget>(&self, target: Entity) -> &[Entity] {
        match self.components().component_id::<T>() {
            Some(id) => self.relationship_index.sources(id, target),
            None => &[],
        }
    }
}

/// Plans the new sources of `target`'s index-backed `T`, after removing `removes` and then adding `adds`.
///
/// The marker component is inserted with the first source and removed with the last.
pub(crate) fn plan_indexed_sources(
    world: &World,
    changes: &mut Changeset,
    target: Entity,
    id: ComponentId,
    ops: RelationshipCollectionOps,
    removes: &[Entity],
    adds: &[Entity],
) {
    if world.entities().get_spawned(target).is_err() {
        return;
    }
    // The planner only removes listed sources, and only adds sources that are not listed yet.
    let current = world.relationship_index.sources(id, target).len();
    let has_marker = world.get_by_id(target, id).is_some();
    if current + adds.len() == removes.len() {
        if has_marker {
            changes.remove_relationship(target, id);
        }
    } else if !has_marker {
        (ops.from_entities)(&[], &mut |ptr| {
            // SAFETY: `ptr` is the component `id`, built by its own operations.
            unsafe { changes.insert_relationship(world, target, id, ptr) };
        });
    }
    changes.edit_index(target, id, edit_index, removes, adds);
}

/// Removes, then adds, sources of `target` in the index, marking its marker component `id` changed.
pub(crate) fn edit_index(
    world: &mut World,
    target: Entity,
    id: ComponentId,
    removes: &[Entity],
    adds: &[Entity],
) {
    world.relationship_index.edit(id, target, removes, adds);
    if let Ok(mut entity) = world.get_entity_mut(target)
        && let Ok(mut marker) = entity.get_mut_by_id(id)
    {
        marker.set_changed();
    }
}

/// Reads the sources of index-backed relationship targets `T`.
///
/// TODO(ALICE): PROTOTYPE QUERY-SIDE API FOR INDEX-BACKED TARGETS; COMPARE WITH `Query<&Children>`.
pub struct RelatedSources<'w, T: RelationshipTarget> {
    index: &'w RelationshipIndex,
    id: Option<ComponentId>,
    marker: PhantomData<T>,
}

impl<'w, T: RelationshipTarget> RelatedSources<'w, T> {
    /// Returns the sources of `target`, in the order they were added.
    pub fn get(&self, target: Entity) -> &'w [Entity] {
        match self.id {
            Some(id) => self.index.sources(id, target),
            None => &[],
        }
    }
}

// SAFETY: Only reads the relationship index, which only changes with exclusive world access.
unsafe impl<'a, T: RelationshipTarget> ReadOnlySystemParam for RelatedSources<'a, T> {}

// SAFETY: No component value access; the index only changes with exclusive world access.
unsafe impl<'a, T: RelationshipTarget> SystemParam for RelatedSources<'a, T> {
    type State = ComponentId;
    type Item<'w, 's> = RelatedSources<'w, T>;
    const EXCLUSIVITY: SystemParamExclusivity = SystemParamExclusivity::Never;

    fn init_state(world: &mut World) -> Self::State {
        world.register_component::<T>()
    }

    fn init_access(
        _state: &Self::State,
        _system_meta: &mut SystemMeta,
        system_access: &mut SystemAccess,
    ) -> Result<(), SystemParamAccessConflict> {
        system_access
            .try_extend_metadata()
            .map_err(SystemParamAccessConflict::new::<Self>)
    }

    #[inline]
    unsafe fn get_param<'w, 's>(
        state: &'s mut Self::State,
        _system_meta: &SystemMeta,
        world: UnsafeWorldCell<'w>,
        _change_tick: Tick,
    ) -> Result<Self::Item<'w, 's>, SystemParamValidationError> {
        // SAFETY: Only the index is read, which systems running alongside this one cannot change.
        let index = unsafe { &world.world_metadata().relationship_index };
        Ok(RelatedSources {
            index,
            id: Some(*state),
            marker: PhantomData,
        })
    }
}
