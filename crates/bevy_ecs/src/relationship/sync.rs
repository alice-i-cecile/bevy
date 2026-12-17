//! Keeps both sides of each relationship in sync when one entity changes.
//!
//! An operation on one entity first works out, without changing anything, how it affects the entities it is related to:
//! its [`RelatedChanges`]. It then triggers [`Discard`] and [`Remove`] for its own components and for every other
//! entity's, makes every change, and finally triggers [`Add`] and [`Insert`] in the same order.
//! Every lifecycle observer of the operation therefore sees both sides of each relationship in sync.
//!
//! [`Discard`]: crate::lifecycle::Discard
//! [`Remove`]: crate::lifecycle::Remove
//! [`Add`]: crate::lifecycle::Add
//! [`Insert`]: crate::lifecycle::Insert

use alloc::{format, vec::Vec};
use bevy_platform::collections::{HashMap, HashSet};
use bevy_ptr::{MovingPtr, OwningPtr, Ptr, PtrMut};
use core::{mem::ManuallyDrop, ptr::NonNull};
use log::warn;
use smallvec::SmallVec;

use crate::{
    archetype::ArchetypeId,
    bundle::{
        Bundle, BundleId, BundleInserter, BundleRemover, BundleSpawner, DynamicBundle, InsertMode,
    },
    change_detection::{DetectChangesMut, MaybeLocation},
    component::{ComponentId, StorageType},
    entity::{Entity, EntityHashSet, EntityLocation},
    relationship::{RelationshipAccessor, RelationshipCollectionOps},
    world::{DynamicInsertBundle, World},
};

/// An edit of a target's collection of sources, made in place.
struct Edit {
    target: Entity,
    /// The relationship target component.
    id: ComponentId,
    source: Entity,
    /// [`RelationshipCollectionOps::add`] or [`RelationshipCollectionOps::remove`].
    edit: unsafe fn(PtrMut<'_>, Entity),
}

/// A source pointing its existing relationship at another target in place, keeping its other data.
struct Retarget {
    source: Entity,
    /// The relationship component.
    id: ComponentId,
    /// The offset of the relationship's `Entity` field.
    offset: usize,
    target: Entity,
}

/// How a component that an entity gains is made.
#[derive(Clone, Copy)]
enum Make {
    /// A relationship target listing one source, with [`RelationshipCollectionOps::from_entities`].
    Target(fn(&[Entity], &mut dyn FnMut(OwningPtr<'_>)), Entity),
    /// A relationship pointing at a target, with the relationship's `from`.
    Relationship(fn(Entity, &mut dyn FnMut(OwningPtr<'_>)), Entity),
}

/// An entity gaining a component: a target its first source, or a source a relationship.
struct Gain {
    entity: Entity,
    id: ComponentId,
    make: Make,
}

/// A change [`RelatedChanges::write`] made that still needs [`Add`](crate::lifecycle::Add) or
/// [`Insert`](crate::lifecycle::Insert) triggered: the entity, its archetype before, and the bundle written.
pub(crate) type Written = SmallVec<[(Entity, ArchetypeId, BundleId); 1]>;

/// The sources leaving and joining one target's relationship target component in the same operation.
struct Count {
    target: Entity,
    id: ComponentId,
    leaving: usize,
    joining: usize,
    /// Whether every source it lists is despawned by the same operation, which removes it as it is.
    despawned: bool,
}

/// How a change to one entity affects the entities it is related to.
#[derive(Default)]
pub(crate) struct RelatedChanges<'a> {
    /// Entities despawned by the same operation, whose components are left as they are.
    despawning: Option<&'a EntityHashSet>,
    edits: SmallVec<[Edit; 2]>,
    /// How many sources leave and join each target, by target and relationship target component.
    counts: SmallVec<[Count; 1]>,
    /// The position of each target in `counts`, once there are too many to search.
    count_index: HashMap<(Entity, ComponentId), usize>,
    /// Components other entities lose: targets losing their last source, and sources losing their relationship.
    removes: SmallVec<[(Entity, ComponentId); 1]>,
    retargets: SmallVec<[Retarget; 1]>,
    gains: SmallVec<[Gain; 1]>,
}

impl<'a> RelatedChanges<'a> {
    /// No changes yet, as part of an operation that despawns `despawning` as well.
    ///
    /// Such an operation must not relate anything: targets whose sources are all despawned are removed as they are.
    pub(crate) fn despawning(despawning: &'a EntityHashSet) -> Self {
        Self {
            despawning: Some(despawning),
            ..Self::default()
        }
    }

    /// The sources leaving and joining `target`'s relationship target `id`, and whether this is the first time it is
    /// counted.
    fn count(&mut self, target: Entity, id: ComponentId) -> (&mut Count, bool) {
        const SEARCHED: usize = 16;
        let found = if self.counts.len() < SEARCHED {
            self.counts
                .iter()
                .position(|count| count.target == target && count.id == id)
        } else {
            if self.count_index.is_empty() {
                self.count_index = (self.counts.iter().enumerate())
                    .map(|(index, count)| ((count.target, count.id), index))
                    .collect();
            }
            self.count_index.get(&(target, id)).copied()
        };
        let index = found.unwrap_or_else(|| {
            self.counts.push(Count {
                target,
                id,
                leaving: 0,
                joining: 0,
                despawned: false,
            });
            let index = self.counts.len() - 1;
            if index >= SEARCHED {
                self.count_index.insert((target, id), index);
            }
            index
        });
        (&mut self.counts[index], found.is_none())
    }

    /// Forgets the changes to `entity`'s components for which `excluded` returns true,
    /// as the operation on `entity` makes those itself.
    pub(crate) fn exclude(&mut self, entity: Entity, excluded: impl Fn(ComponentId) -> bool) {
        let kept = |other: Entity, id: ComponentId| other != entity || !excluded(id);
        self.edits.retain(|edit| kept(edit.target, edit.id));
        self.removes.retain(|&mut (other, id)| kept(other, id));
        self.retargets
            .retain(|retarget| kept(retarget.source, retarget.id));
        self.gains.retain(|gain| kept(gain.entity, gain.id));
    }

    /// Returns true if the changes only edit existing collections in place, without any structural change or trigger.
    pub(crate) fn is_in_place(&self) -> bool {
        self.removes.is_empty() && self.retargets.is_empty() && self.gains.is_empty()
    }

    /// Records `source`'s relationship `id` changing from `previous` to `target`, either of which may be absent.
    ///
    /// `target` must be valid: see [`invalid_target`].
    #[inline]
    pub(crate) fn relate(
        &mut self,
        world: &World,
        source: Entity,
        id: ComponentId,
        previous: Option<Entity>,
        target: Option<Entity>,
    ) {
        if previous == target {
            return;
        }
        let Some(&RelationshipAccessor::Relationship {
            relationship_target,
            ..
        }) = world
            .components()
            .get_info(id)
            .and_then(|info| info.relationship_accessor())
        else {
            return;
        };
        self.relate_with(world, source, id, relationship_target, previous, target);
    }

    /// As [`Self::relate`], for the relationship `id` whose relationship target is `relationship_target`.
    fn relate_with(
        &mut self,
        world: &World,
        source: Entity,
        id: ComponentId,
        relationship_target: ComponentId,
        previous: Option<Entity>,
        target: Option<Entity>,
    ) {
        let ops = target_ops(world, relationship_target);
        if let Some(previous) = previous {
            self.leave(world, source, relationship_target, ops, previous);
        }
        let Some(target) = target else {
            return;
        };
        match world
            .get_entity(target)
            .ok()
            .and_then(|target| target.get_by_id(relationship_target).ok())
        {
            Some(listed) => {
                if ops.single {
                    // SAFETY: `listed` is the component `relationship_target`, which `ops` were registered for.
                    unsafe {
                        (ops.for_each)(listed, &mut |evicted| {
                            // An evicted source pointed elsewhere by the same operation keeps its relationship.
                            if evicted != source
                                && !self
                                    .retargets
                                    .iter()
                                    .any(|retarget| retarget.source == evicted && retarget.id == id)
                            {
                                self.removes.push((evicted, id));
                            }
                        });
                    }
                }
                self.count(target, relationship_target).0.joining += 1;
                // The target does not end up empty after all.
                self.removes
                    .retain(|&mut removed| removed != (target, relationship_target));
                self.edits.push(Edit {
                    target,
                    id: relationship_target,
                    source,
                    edit: ops.add,
                });
            }
            None => self.gains.push(Gain {
                entity: target,
                id: relationship_target,
                make: Make::Target(ops.from_entities, source),
            }),
        }
    }

    /// Records `source` leaving `target`'s relationship target `id`, which `ops` operate on.
    fn leave(
        &mut self,
        world: &World,
        source: Entity,
        id: ComponentId,
        ops: &RelationshipCollectionOps,
        target: Entity,
    ) {
        if self
            .despawning
            .is_some_and(|despawning| despawning.contains(&target))
        {
            return;
        }
        let despawning = self.despawning;
        let (count, first) = self.count(target, id);
        if count.despawned {
            return;
        }
        let Some(listed) = world
            .get_entity(target)
            .ok()
            .and_then(|target| target.get_by_id(id).ok())
        else {
            return;
        };
        if first && let Some(despawning) = despawning {
            let mut despawned = true;
            // SAFETY: `listed` is the component `id`, which `ops` were registered for.
            unsafe {
                (ops.for_each)(listed, &mut |source| {
                    despawned &= despawning.contains(&source);
                });
            };
            count.despawned = despawned;
        }
        if count.despawned {
            debug_assert_eq!(count.joining, 0, "despawning operations relate nothing");
            self.removes.push((target, id));
            return;
        }
        count.leaving += 1;
        // Sources leaving and joining this target in the same operation, this one included.
        let (leaving, joining) = (count.leaving, count.joining);
        self.edits.push(Edit {
            target,
            id,
            source,
            edit: ops.remove,
        });
        // SAFETY: `listed` is the component `id`, which `ops` were registered for.
        let len = unsafe { (ops.len)(listed) };
        // The last source to leave empties the target, unless another joins after all.
        if len + joining == leaving {
            self.removes.push((target, id));
        }
    }

    /// Records `source` pointing its relationship `id` at `target` in place, keeping its other data.
    ///
    /// Does nothing if `source` has no such relationship, or it already points at `target`.
    /// `target` must be valid: see [`invalid_target`].
    pub(crate) fn retarget(
        &mut self,
        world: &World,
        source: Entity,
        id: ComponentId,
        target: Entity,
    ) {
        let Some(&RelationshipAccessor::Relationship {
            entity_field_offset,
            relationship_target,
            ..
        }) = world
            .components()
            .get_info(id)
            .and_then(|info| info.relationship_accessor())
        else {
            return;
        };
        let Some(value) = world.get_by_id(source, id) else {
            return;
        };
        // SAFETY: `value` is the relationship, whose `Entity` field is at `entity_field_offset`.
        let previous = unsafe { *value.byte_add(entity_field_offset).deref::<Entity>() };
        if previous == target {
            return;
        }
        self.retargets.push(Retarget {
            source,
            id,
            offset: entity_field_offset,
            target,
        });
        self.relate_with(
            world,
            source,
            id,
            relationship_target,
            Some(previous),
            Some(target),
        );
    }

    /// Records `entity` losing its component `id`, if it is part of a relationship:
    /// a relationship's target stops listing `entity`, and a relationship target's sources lose their relationship.
    pub(crate) fn unrelate(&mut self, world: &World, entity: Entity, id: ComponentId) {
        match world
            .components()
            .get_info(id)
            .and_then(|info| info.relationship_accessor())
        {
            Some(&RelationshipAccessor::Relationship {
                entity_field_offset,
                relationship_target,
                ..
            }) => {
                let Some(value) = world.get_by_id(entity, id) else {
                    return;
                };
                // SAFETY: `value` is the relationship, whose `Entity` field is at `entity_field_offset`.
                let target = unsafe { *value.byte_add(entity_field_offset).deref::<Entity>() };
                self.relate_with(world, entity, id, relationship_target, Some(target), None);
            }
            Some(RelationshipAccessor::RelationshipTarget { .. }) => {
                self.unrelate_sources(world, entity, id);
            }
            None => {}
        }
    }

    /// Records every source listed by `target`'s relationship target `id`, other than `target` itself, losing its relationship.
    fn unrelate_sources(&mut self, world: &World, target: Entity, id: ComponentId) {
        let Some(&RelationshipAccessor::RelationshipTarget {
            relationship, ops, ..
        }) = world
            .components()
            .get_info(id)
            .and_then(|info| info.relationship_accessor())
        else {
            return;
        };
        let Some(listed) = world.get_by_id(target, id) else {
            return;
        };
        // SAFETY: `listed` is the component `id`, which `ops` were registered for.
        unsafe {
            (ops.for_each)(listed, &mut |source| {
                if source != target
                    && !self
                        .despawning
                        .is_some_and(|despawning| despawning.contains(&source))
                {
                    self.removes.push((source, relationship));
                }
            });
        }
    }

    /// Records `target`'s relationship target `id` changing from listing `previous` to listing `sources`:
    /// sources it no longer lists lose their relationship, and the others point at `target`.
    ///
    /// `sources` must be distinct and valid, `kept` must hold the same entities, and `target`'s new value is written
    /// separately.
    pub(crate) fn set_sources(
        &mut self,
        world: &World,
        target: Entity,
        id: ComponentId,
        previous: &[Entity],
        sources: &[Entity],
        kept: &EntityHashSet,
    ) {
        let Some(&RelationshipAccessor::RelationshipTarget { relationship, .. }) = world
            .components()
            .get_info(id)
            .and_then(|info| info.relationship_accessor())
        else {
            return;
        };
        let Some(&RelationshipAccessor::Relationship {
            entity_field_offset,
            from,
            ..
        }) = world
            .components()
            .get_info(relationship)
            .and_then(|info| info.relationship_accessor())
        else {
            return;
        };
        let ops = target_ops(world, id);
        // A source listed by the same operation is not evicted.
        if !self.removes.is_empty() {
            self.removes.retain(|&mut (removed, removed_id)| {
                removed_id != relationship || !kept.contains(&removed)
            });
        }
        for &source in previous {
            if !kept.contains(&source) && source != target {
                self.removes.push((source, relationship));
            }
        }
        for &source in sources {
            match world.get_by_id(source, relationship) {
                Some(value) => {
                    // SAFETY: `value` is the relationship, whose `Entity` field is at `entity_field_offset`.
                    let current = unsafe { *value.byte_add(entity_field_offset).deref::<Entity>() };
                    if current == target {
                        continue;
                    }
                    self.leave(world, source, id, ops, current);
                    self.retargets.push(Retarget {
                        source,
                        id: relationship,
                        offset: entity_field_offset,
                        target,
                    });
                }
                None => self.gains.push(Gain {
                    entity: source,
                    id: relationship,
                    make: Make::Relationship(from, target),
                }),
            }
        }
    }

    /// Makes the in-place edits, without triggering anything.
    pub(crate) fn edit_in_place(&self, world: &mut World) {
        self.edit(world, |_| true);
    }

    /// Edits collections in place, as [`Self::edit_in_place`], for the edits `f` returns true for.
    fn edit(&self, world: &mut World, mut f: impl FnMut(&Edit) -> bool) {
        for edit in self.edits.iter().filter(|edit| f(edit)) {
            let Ok(mut target) = world.get_entity_mut(edit.target) else {
                continue;
            };
            let Ok(mut listed) = target.get_mut_by_id(edit.id) else {
                continue;
            };
            // SAFETY: `listed` is the component `edit.id`, which `edit.edit` was registered for.
            unsafe { (edit.edit)(listed.as_mut(), edit.source) };
        }
    }

    /// Triggers [`Discard`](crate::lifecycle::Discard) and [`Remove`](crate::lifecycle::Remove)
    /// for the components other entities lose or replace.
    pub(crate) fn trigger_before(&self, world: &mut World, caller: MaybeLocation) {
        for retarget in &self.retargets {
            if let Some((inserter, ..)) = inserter(world, retarget.source, retarget.id) {
                inserter.trigger_before_insert(retarget.source, InsertMode::Replace, caller);
            }
        }
        for &(entity, id) in &self.removes {
            if let Some(remover) = remover(world, entity, id) {
                remover.trigger_before_remove(entity, caller);
            }
        }
    }

    /// Makes every change, without triggering anything.
    ///
    /// Returns what [`Self::trigger_after`] must trigger.
    pub(crate) fn write(&self, world: &mut World, caller: MaybeLocation) -> Written {
        if self.removes.is_empty() {
            self.edit_in_place(world);
        } else {
            // Collections removed anyway are left as they are.
            let removed: HashSet<(Entity, ComponentId)> = self.removes.iter().copied().collect();
            self.edit(world, |edit| !removed.contains(&(edit.target, edit.id)));
        }
        for &(entity, id) in &self.removes {
            let Ok(location) = world.entities().get_spawned(entity) else {
                continue;
            };
            if let Some(mut remover) = remover(world, entity, id) {
                // SAFETY: `location` is the entity's current location, in the remover's archetype.
                unsafe { remover.write(entity, location, BundleRemover::empty_pre_remove) };
            }
        }
        let mut written = Written::new();
        for retarget in &self.retargets {
            let Ok(mut source) = world.get_entity_mut(retarget.source) else {
                continue;
            };
            let location = source.location();
            // SAFETY: Relationships are immutable so that their `Entity` field only changes as part of keeping both sides
            // in sync; this does, and triggers the change as replacing the relationship.
            let relationship = unsafe { source.get_mut_assume_mutable_by_id(retarget.id) };
            if let Ok(mut relationship) = relationship {
                relationship.set_changed();
                relationship.ticks.changed_by.assign(caller);
                // SAFETY: `offset` points to the relationship's `Entity` field.
                unsafe {
                    *relationship
                        .value
                        .as_ptr()
                        .add(retarget.offset)
                        .cast::<Entity>() = retarget.target;
                }
                let bundle = world.bundles.init_component_info(
                    &mut world.storages,
                    &world.components,
                    retarget.id,
                );
                written.push((retarget.source, location.archetype_id, bundle));
            }
        }
        for gain in &self.gains {
            let Some((mut inserter, location, bundle, storage_type)) =
                inserter(world, gain.entity, gain.id)
            else {
                continue;
            };
            let mut write = |value: OwningPtr<'_>| {
                let values = DynamicInsertBundle::new(core::iter::once((storage_type, value)));
                bevy_ptr::move_as_ptr!(values);
                // SAFETY:
                // - `location` is the entity's location, in the inserter's archetype.
                // - `value` owns a value of the bundle's only component, stored as `storage_type`.
                unsafe {
                    inserter.write(gain.entity, location, values, InsertMode::Replace, caller)
                };
            };
            match gain.make {
                Make::Target(from_entities, source) => from_entities(&[source], &mut write),
                Make::Relationship(from, target) => from(target, &mut write),
            }
            written.push((gain.entity, location.archetype_id, bundle));
        }
        written
    }

    /// Triggers [`Add`](crate::lifecycle::Add) and [`Insert`](crate::lifecycle::Insert) for what [`Self::write`]
    /// retargeted and added.
    pub(crate) fn trigger_after(world: &mut World, written: &Written, caller: MaybeLocation) {
        for &(entity, old_archetype, bundle) in written {
            let change_tick = world.change_tick();
            // SAFETY: `bundle` and `old_archetype` were used for the write, so are valid.
            let inserter =
                unsafe { BundleInserter::new_with_id(world, old_archetype, bundle, change_tick) };
            inserter.trigger_after_insert(entity, InsertMode::Replace, caller);
        }
    }
}

/// Values of the explicit components of a bundle, in order, each with its storage type.
pub(crate) type BundleValues = SmallVec<[(StorageType, NonNull<u8>); 8]>;

/// Appends the explicit components of `bundle` to `values`, in order, and returns the bundle itself if it can still be
/// written as is.
///
/// Bundles that keep their values in place are only read, and returned: they are written as is, unless planning changes
/// what is written, in which case they must be released with [`release_bundle`] instead.
/// The values of other bundles are moved into `world`'s scratch space, and stay valid until it is reset with [`reset_bundle_values`].
///
/// # Safety
/// - `bundle_id` must be the bundle of `T`, registered in `world`.
/// - If `bundle` is not returned, it must not be used afterwards, other than to apply its effect.
pub(crate) unsafe fn bundle_values<'a, T: Bundle>(
    world: &mut World,
    bundle_id: BundleId,
    mut bundle: MovingPtr<'a, T>,
    values: &mut BundleValues,
) -> Option<MovingPtr<'a, T>> {
    let World {
        bundles,
        components,
        bundle_values: scratch,
        ..
    } = world;
    // SAFETY: The caller ensures `bundle_id` is registered.
    let ids = unsafe { bundles.get_unchecked(bundle_id) }.explicit_components();
    values.reserve(ids.len());
    if T::VALUES_IN_PLACE {
        // SAFETY: Visiting a bundle that keeps its values in place only finds where they are,
        // so `bundle` can still be visited again to write it. The values may be changed in place before then.
        unsafe {
            let read = MovingPtr::new(NonNull::from(&mut *bundle));
            T::get_components(read, &mut |storage_type, value| {
                values.push((storage_type, NonNull::new_unchecked(value.as_ptr())));
            });
        }
        return Some(bundle);
    }
    let scratch = scratch.get();
    let mut ids = ids.iter();
    // SAFETY:
    // - Values are yielded in the order of the bundle's explicit components.
    // - Each is taken ownership of, by moving it into the scratch space.
    unsafe {
        T::get_components(bundle, &mut |storage_type, value| {
            let id = *ids.next().unwrap();
            let layout = components.get_info_unchecked(id).layout();
            let moved = scratch.alloc_layout(layout);
            core::ptr::copy_nonoverlapping(value.as_ptr(), moved.as_ptr(), layout.size());
            values.push((storage_type, moved));
        });
    }
    None
}

/// Gives up `bundle`, a bundle that keeps its values in place, after its values were taken from where they are.
///
/// # Safety
/// `T::VALUES_IN_PLACE` must be true, and every value of `bundle` must have been moved out or dropped.
unsafe fn release_bundle<T: Bundle>(bundle: MovingPtr<'_, T>) {
    // SAFETY: Visiting the bundle passes `func` its values, which are not used, and does nothing else.
    unsafe { T::get_components(bundle, &mut |_, _| {}) };
}

/// A bundle about to be written: the typed bundle itself, or its values, in the order of its explicit components.
pub(crate) enum PendingBundle<'a, 'v, T> {
    Typed(MovingPtr<'a, T>),
    Values(&'v mut BundleValues),
}

impl<T: DynamicBundle> PendingBundle<'_, '_, T> {
    /// Writes the bundle to `entity` with `inserter`, without triggering anything.
    ///
    /// # Safety
    /// As [`BundleInserter::write`], for the bundle the inserter was made for.
    pub(crate) unsafe fn insert(
        self,
        inserter: &mut BundleInserter,
        entity: Entity,
        location: EntityLocation,
        mode: InsertMode,
        caller: MaybeLocation,
    ) -> EntityLocation {
        match self {
            // SAFETY: Forwarded from the caller.
            Self::Typed(bundle) => unsafe {
                inserter.write(entity, location, bundle, mode, caller)
            },
            Self::Values(values) => {
                let bundle =
                    DynamicInsertBundle::new(values.drain(..).map(|(storage_type, value)| {
                        // SAFETY: The values are owned, per the caller.
                        (storage_type, unsafe { OwningPtr::new(value) })
                    }));
                bevy_ptr::move_as_ptr!(bundle);
                // SAFETY: Forwarded from the caller.
                unsafe { inserter.write(entity, location, bundle, mode, caller) }
            }
        }
    }

    /// Spawns `entity` with the bundle with `spawner`, without triggering anything.
    ///
    /// # Safety
    /// As [`BundleSpawner::write`], for the bundle the spawner was made for.
    pub(crate) unsafe fn spawn(
        self,
        spawner: &mut BundleSpawner,
        entity: Entity,
        caller: MaybeLocation,
    ) -> EntityLocation {
        match self {
            // SAFETY: Forwarded from the caller.
            Self::Typed(bundle) => unsafe { spawner.write(entity, bundle, caller) },
            Self::Values(values) => {
                let bundle =
                    DynamicInsertBundle::new(values.drain(..).map(|(storage_type, value)| {
                        // SAFETY: The values are owned, per the caller.
                        (storage_type, unsafe { OwningPtr::new(value) })
                    }));
                bevy_ptr::move_as_ptr!(bundle);
                // SAFETY: Forwarded from the caller.
                unsafe { spawner.write(entity, bundle, caller) }
            }
        }
    }
}

/// Frees `world`'s scratch space for bundle values, whose values must all have been moved out or dropped.
pub(crate) fn reset_bundle_values(world: &mut World) {
    world.bundle_values.get().reset();
}

/// Constructs the required relationship components that inserting the bundle `bundle_id` on `entity` would add,
/// appending them to `values`, so that they are kept in sync like the bundle's own.
///
/// Returns the bundle of `values`.
///
/// # Safety
/// - `bundle_id` must be registered.
/// - `values` must hold the explicit components of `bundle_id`, in order.
unsafe fn construct_required_relationships(
    world: &mut World,
    entity: Entity,
    bundle_id: BundleId,
    values: &mut BundleValues,
) -> BundleId {
    let World {
        bundles,
        components,
        bundle_values: scratch,
        entities,
        archetypes,
        storages,
        ..
    } = world;
    // SAFETY: The caller ensures `bundle_id` is registered.
    let bundle_info = unsafe { bundles.get_unchecked(bundle_id) };
    if !bundle_info.requires_relationships {
        return bundle_id;
    }
    let archetype = entities
        .get_spawned(entity)
        .ok()
        .map(|location| &archetypes[location.archetype_id]);
    let mut ids = SmallVec::<[ComponentId; 8]>::from(bundle_info.explicit_components());
    let scratch = scratch.get();
    for (&id, constructor) in bundle_info
        .required_components()
        .iter()
        .zip(&bundle_info.required_component_constructors)
    {
        // SAFETY: Required components are registered.
        let info = unsafe { components.get_info_unchecked(id) };
        if info.relationship_accessor().is_none()
            || archetype.is_some_and(|archetype| archetype.contains(id))
        {
            continue;
        }
        let layout = info.layout();
        constructor.make(&mut |value| {
            let moved = scratch.alloc_layout(layout);
            // SAFETY: `value` is a value of the component `id`, moved into space allocated for its layout.
            unsafe {
                core::ptr::copy_nonoverlapping(value.as_ptr(), moved.as_ptr(), layout.size());
            }
            values.push((info.storage_type(), moved));
        });
        ids.push(id);
    }
    bundles.init_dynamic_info(storages, components, &ids)
}

/// Works out how inserting `values`, the explicit components of the bundle `bundle_id`, on `entity` changes the entities
/// it is related to.
///
/// Relationships pointing to an entity that does not exist, or to `entity` when not allowed, are dropped from `values`
/// with a warning. Relationship targets list each source once, dropping sources that cannot be related with a warning.
/// Values from `first_required` on are required components, which the returned bundle does not construct if they are dropped.
/// Returns the bundle of the remaining values, recording the changes in `changes`.
///
/// If `keep_existing` is true, components `entity` already has are not replaced.
///
/// # Safety
/// - `bundle_id` must be registered.
/// - Each value must point to a value of its component, which `values` owns.
unsafe fn relate_inserted(
    world: &mut World,
    entity: Entity,
    bundle_id: BundleId,
    values: &mut BundleValues,
    first_required: usize,
    keep_existing: bool,
    caller: MaybeLocation,
    changes: &mut RelatedChanges<'static>,
) -> BundleId {
    let mut invalid = SmallVec::<[usize; 1]>::new();
    // SAFETY: The caller ensures `bundle_id` is registered.
    let bundle_info = unsafe { world.bundles.get_unchecked(bundle_id) };
    let ids = bundle_info.explicit_components();
    for &index in &bundle_info.relationships {
        let id = ids[index];
        // SAFETY: The caller ensures the value points to a value of the component `id`.
        let Some(target) = (unsafe { target_of(world, id, Ptr::new(values[index].1)) }) else {
            continue;
        };
        let previous = world.get_by_id(entity, id);
        if keep_existing && previous.is_some() {
            continue;
        }
        if invalid_target(world, entity, id, target, caller) {
            invalid.push(index);
            continue;
        }
        // SAFETY: `previous` is the component `id`.
        let previous = previous.and_then(|value| unsafe { target_of(world, id, value) });
        changes.relate(world, entity, id, previous, Some(target));
    }
    for &index in &bundle_info.relationship_targets {
        let id = ids[index];
        let previous = world.get_by_id(entity, id);
        if keep_existing && previous.is_some() {
            continue;
        }
        let ops = target_ops(world, id);
        let mut listed = Vec::new();
        // SAFETY: The caller ensures the value points to a value of the component `id`, which `ops` were registered for.
        unsafe { (ops.for_each)(Ptr::new(values[index].1), &mut |source| listed.push(source)) };
        let (mut sources, mut kept) = valid_sources(world, entity, id, &listed, caller);
        // An entity pointing at itself in the same bundle stays listed.
        if let Some(&RelationshipAccessor::RelationshipTarget { relationship, .. }) = world
            .components()
            .get_info(id)
            .and_then(|info| info.relationship_accessor())
            && let Some(&own) = bundle_info
                .relationships
                .iter()
                .find(|&&own| ids[own] == relationship && !invalid.contains(&own))
            // SAFETY: The caller ensures the value points to a value of the component `relationship`.
            && unsafe { target_of(world, relationship, Ptr::new(values[own].1)) } == Some(entity)
            && kept.insert(entity)
        {
            sources.push(entity);
        }
        if sources != listed {
            // SAFETY: `values` owns the value, of the component `id`, which `ops` were registered for.
            unsafe {
                let mut value = PtrMut::new(values[index].1);
                (ops.clear)(value.reborrow());
                for &source in &sources {
                    (ops.add)(value.reborrow(), source);
                }
            }
        }
        let mut previous_sources = Vec::new();
        if let Some(previous) = previous {
            // SAFETY: `previous` is the component `id`, which `ops` were registered for.
            unsafe { (ops.for_each)(previous, &mut |source| previous_sources.push(source)) };
        }
        changes.set_sources(world, entity, id, &previous_sources, &sources, &kept);
    }
    if invalid.is_empty() {
        changes.exclude(entity, |id| ids.contains(&id));
        return bundle_id;
    }
    invalid.sort_unstable();
    let remaining: SmallVec<[ComponentId; 8]> = ids
        .iter()
        .enumerate()
        .filter(|(index, _)| !invalid.contains(index))
        .map(|(_, &id)| id)
        .collect();
    for &index in invalid.iter().rev() {
        let (_, value) = values.remove(index);
        if let Some(drop) = world.components().get_info(ids[index]).unwrap().drop() {
            // SAFETY: `values` owned this value of the component `ids[index]`, which is never used again.
            unsafe { drop(OwningPtr::new(value)) };
        }
    }
    let excluded: SmallVec<[ComponentId; 1]> = invalid
        .iter()
        .filter(|&&index| index >= first_required)
        .map(|&index| ids[index])
        .collect();
    let bundle_id = world.bundles.init_dynamic_info_excluding(
        &mut world.storages,
        &world.components,
        &remaining,
        &excluded,
    );
    changes.exclude(entity, |id| remaining.contains(&id));
    bundle_id
}

/// Works out how inserting `values`, the explicit components of the bundle `bundle_id`, on `entity` changes the entities
/// it is related to, as [`relate_inserted`] does after constructing the required relationships, recording the changes
/// in `changes`.
///
/// `typed` is the bundle the values were taken from, if [`bundle_values`] returned it. Returns the bundle to write,
/// and its id.
///
/// # Safety
/// - `bundle_id` must be registered.
/// - Each value must point to a value of its component, which `values` owns.
pub(crate) unsafe fn plan_inserted<'a, 'v, T: Bundle>(
    world: &mut World,
    entity: Entity,
    bundle_id: BundleId,
    values: &'v mut BundleValues,
    typed: Option<MovingPtr<'a, T>>,
    keep_existing: bool,
    caller: MaybeLocation,
    changes: &mut RelatedChanges<'static>,
) -> (BundleId, PendingBundle<'a, 'v, T>) {
    let first_required = values.len();
    // Planning may drop values in place: if it panics, the bundle must be leaked rather than dropped again.
    let typed = typed.map(ManuallyDrop::new);
    // SAFETY: Forwarded from the caller.
    let planned = unsafe {
        let required = construct_required_relationships(world, entity, bundle_id, values);
        relate_inserted(
            world,
            entity,
            required,
            values,
            first_required,
            keep_existing,
            caller,
            changes,
        )
    };
    let bundle = match typed.map(ManuallyDrop::into_inner) {
        Some(typed) if planned == bundle_id => PendingBundle::Typed(typed),
        typed => {
            if let Some(typed) = typed {
                // SAFETY: The values were taken from where they are, and are written or were dropped.
                unsafe { release_bundle(typed) };
            }
            PendingBundle::Values(values)
        }
    };
    (planned, bundle)
}

/// The entities in `listed` that `target`'s relationship target `id` can list as sources, each once, in order,
/// and the same entities as a set.
///
/// Entities that do not exist, or `target` itself when the relationship does not allow that, are dropped with a warning.
pub(crate) fn valid_sources(
    world: &World,
    target: Entity,
    id: ComponentId,
    listed: &[Entity],
    caller: MaybeLocation,
) -> (Vec<Entity>, EntityHashSet) {
    let allow_self_referential = world
        .components()
        .get_info(id)
        .and_then(|info| info.relationship_accessor())
        .is_some_and(RelationshipAccessor::allow_self_referential);
    let mut seen = EntityHashSet::with_capacity(listed.len());
    let mut sources = Vec::with_capacity(listed.len());
    let mut dropped = Vec::new();
    for &source in listed {
        if !seen.insert(source) {
            continue;
        }
        let valid = if source == target {
            allow_self_referential
        } else {
            world.entities().get_spawned(source).is_ok()
        };
        if valid {
            sources.push(source);
            continue;
        }
        dropped.push(source);
        let location = caller
            .map(|location| format!("{location}: "))
            .unwrap_or_default();
        let name = world.components().get_name(id).unwrap();
        if source == target {
            warn!("{location}The {name} on entity {target} lists itself. It has been dropped.");
        } else {
            warn!("{location}The {name} on entity {target} lists entity {source}, which does not exist. It has been dropped.");
        }
    }
    for source in dropped {
        seen.remove(&source);
    }
    (sources, seen)
}

/// The target of `entity`'s only relationship among `ids`, and that target's relationship target component,
/// if that is the only other entity removing the components `ids` from `entity` affects.
///
/// Returns `None` if `ids` include a relationship target `entity` has that lists any source, more than one relationship
/// `entity` has, or a relationship of `entity` to itself.
#[inline(always)]
pub(crate) fn single_target(
    world: &World,
    entity: Entity,
    ids: impl IntoIterator<Item = ComponentId>,
) -> Option<(Entity, ComponentId)> {
    let mut single = None;
    for id in ids {
        match world
            .components()
            .get_info(id)
            .and_then(|info| info.relationship_accessor())
        {
            Some(&RelationshipAccessor::Relationship {
                entity_field_offset,
                relationship_target,
                ..
            }) => {
                let Some(value) = world.get_by_id(entity, id) else {
                    continue;
                };
                // SAFETY: `value` is the relationship, whose `Entity` field is at `entity_field_offset`.
                let target = unsafe { *value.byte_add(entity_field_offset).deref::<Entity>() };
                if single.is_some() || target == entity {
                    return None;
                }
                single = Some((target, relationship_target));
            }
            Some(RelationshipAccessor::RelationshipTarget { ops, .. }) => {
                if let Some(listed) = world.get_by_id(entity, id)
                    // SAFETY: `listed` is the component `id`, which `ops` were registered for.
                    && unsafe { (ops.len)(listed) } > 0
                {
                    return None;
                }
            }
            None => {}
        }
    }
    single
}

/// Stops `target`'s relationship target `id` listing `source`, in place, unless that would leave it empty,
/// in which case this changes nothing and returns false.
///
/// Makes no structural change, and registers nothing.
#[inline]
pub(crate) fn leave_in_place(
    world: &mut World,
    source: Entity,
    target: Entity,
    id: ComponentId,
) -> bool {
    let ops = *target_ops(world, id);
    let Ok(mut target_mut) = world.get_entity_mut(target) else {
        return false;
    };
    let Ok(mut listed) = target_mut.get_mut_by_id(id) else {
        return false;
    };
    // SAFETY: `listed` is the component `id`, which `ops` were registered for.
    let len = unsafe { (ops.len)(listed.as_ref()) };
    if len <= 1 {
        return false;
    }
    // SAFETY: As above.
    unsafe { (ops.remove)(listed.as_mut(), source) };
    true
}

/// `roots` and every entity linked to them through linked relationship targets, transitively.
pub(crate) struct LinkedSubtree {
    /// The roots, then the entities linked to them breadth-first, with their locations, so that reversing the order
    /// puts every entity before those it is linked to. Roots linked to another root are listed among the linked entities.
    pub(crate) visited: Vec<(Entity, EntityLocation)>,
    /// How many of `visited` are roots.
    pub(crate) roots: usize,
    /// Every entity in `visited`.
    pub(crate) set: EntityHashSet,
}

/// Finds the [`LinkedSubtree`] of `roots`, skipping those that are not spawned.
pub(crate) fn linked_subtree(world: &World, roots: &[Entity]) -> LinkedSubtree {
    let (subtree, nested) = walk_linked(world, roots);
    if nested.is_empty() {
        return subtree;
    }
    let outer: Vec<Entity> = roots
        .iter()
        .filter(|&root| !nested.contains(root))
        .copied()
        .collect();
    if outer.is_empty() {
        return subtree;
    }
    walk_linked(world, &outer).0
}

/// Walks the [`LinkedSubtree`] of `roots`, also returning the roots found linked to another root.
fn walk_linked(world: &World, roots: &[Entity]) -> (LinkedSubtree, EntityHashSet) {
    let mut visited: Vec<(Entity, EntityLocation)> = roots
        .iter()
        .filter_map(|&root| Some((root, world.entities().get_spawned(root).ok()?)))
        .collect();
    let root_count = visited.len();
    let mut set: EntityHashSet = roots.iter().copied().collect();
    let mut nested = EntityHashSet::default();
    let mut index = 0;
    while let Some(&(entity, location)) = visited.get(index) {
        index += 1;
        if !world.archetypes()[location.archetype_id].has_linked_relationship_targets() {
            continue;
        }
        let Ok(entity_ref) = world.get_entity(entity) else {
            continue;
        };
        for &id in entity_ref.archetype().components() {
            if let Some(&RelationshipAccessor::RelationshipTarget {
                linked_spawn: true,
                ops,
                ..
            }) = world
                .components()
                .get_info(id)
                .and_then(|info| info.relationship_accessor())
                && let Ok(listed) = entity_ref.get_by_id(id)
            {
                // SAFETY: `listed` is the component `id`, which `ops` were registered for.
                unsafe {
                    set.reserve((ops.len)(listed));
                    (ops.for_each)(listed, &mut |source| {
                        if set.insert(source) {
                            if let Ok(location) = world.entities().get_spawned(source) {
                                visited.push((source, location));
                            }
                        } else if roots.len() > 1 && source != entity && roots.contains(&source) {
                            nested.insert(source);
                        }
                    });
                }
            }
        }
    }
    let subtree = LinkedSubtree {
        visited,
        roots: root_count,
        set,
    };
    (subtree, nested)
}

/// A remover of `entity`'s component `id`, which does not run relationship hooks.
#[inline(always)]
fn remover(world: &mut World, entity: Entity, id: ComponentId) -> Option<BundleRemover<'_>> {
    let location = world.entities().get_spawned(entity).ok()?;
    let bundle = world
        .bundles
        .init_component_info(&mut world.storages, &world.components, id);
    let change_tick = world.change_tick();
    // SAFETY: `bundle` was just initialized, and `location` is the entity's current location.
    let remover = unsafe {
        BundleRemover::new_with_id(world, location.archetype_id, bundle, change_tick, false)
    }?;
    Some(remover)
}

/// An inserter of the component `id` on `entity`, with `entity`'s location, the bundle of `id` and its storage type.
#[inline(always)]
fn inserter(
    world: &mut World,
    entity: Entity,
    id: ComponentId,
) -> Option<(BundleInserter<'_>, EntityLocation, BundleId, StorageType)> {
    let location = world.entities().get_spawned(entity).ok()?;
    let bundle = world
        .bundles
        .init_component_info(&mut world.storages, &world.components, id);
    // SAFETY: `bundle` was just initialized.
    let storage_type = unsafe { world.bundles.get_storage_unchecked(bundle) };
    let change_tick = world.change_tick();
    // SAFETY: `bundle` was just initialized, and `location` is the entity's current location.
    let inserter =
        unsafe { BundleInserter::new_with_id(world, location.archetype_id, bundle, change_tick) };
    Some((inserter, location, bundle, storage_type))
}

/// The operations of the relationship target component `id`.
fn target_ops(world: &World, id: ComponentId) -> &RelationshipCollectionOps {
    match world
        .components()
        .get_info(id)
        .and_then(|info| info.relationship_accessor())
    {
        Some(RelationshipAccessor::RelationshipTarget { ops, .. }) => ops,
        _ => unreachable!("relationship accessors are registered in pairs"),
    }
}

/// The target a value of the relationship component `id` points at, if `id` is a relationship.
///
/// # Safety
/// `value` must point to a value of the component `id`.
pub(crate) unsafe fn target_of(world: &World, id: ComponentId, value: Ptr<'_>) -> Option<Entity> {
    match world
        .components()
        .get_info(id)
        .and_then(|info| info.relationship_accessor())
    {
        Some(&RelationshipAccessor::Relationship {
            entity_field_offset,
            ..
        }) => {
            // SAFETY: `value` is the component `id`, whose `Entity` field is at `entity_field_offset`.
            Some(unsafe { *value.byte_add(entity_field_offset).deref::<Entity>() })
        }
        _ => None,
    }
}

/// Returns true, warning, if `source` cannot point its relationship `id` at `target`:
/// `target` does not exist, or is `source` and the relationship does not allow that.
pub(crate) fn invalid_target(
    world: &World,
    source: Entity,
    id: ComponentId,
    target: Entity,
    caller: MaybeLocation,
) -> bool {
    let allow_self_referential = world
        .components()
        .get_info(id)
        .and_then(|info| info.relationship_accessor())
        .is_some_and(RelationshipAccessor::allow_self_referential);
    // A spawning source does not exist yet, but may point at itself.
    let exists = target == source || world.entities().get_spawned(target).is_ok();
    if exists && (allow_self_referential || target != source) {
        return false;
    }
    let location = caller
        .map(|location| format!("{location}: "))
        .unwrap_or_default();
    let name = world.components().get_name(id).unwrap();
    if exists {
        warn!("{location}The {name}({target}) relationship on entity {source} points to itself. It has not been inserted.\nIf this is intended behavior self-referential relations can be enabled with the allow_self_referential attribute: #[relationship(allow_self_referential)]");
    } else {
        warn!("{location}The {name}({target}) relationship on entity {source} relates to an entity that does not exist. It has not been inserted.");
    }
    true
}
