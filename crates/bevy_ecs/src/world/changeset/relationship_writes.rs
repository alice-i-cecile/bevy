//! Relationship changes that a [`Changeset`] stores compactly, without a per-entity record.
//!
//! [`Changeset`]: crate::world::changeset::Changeset

use alloc::vec::Vec;
use core::ops::Range;

use bevy_ptr::OwningPtr;
use smallvec::SmallVec;

use crate::{
    archetype::{Archetype, ArchetypeCreated, ArchetypeId, ARCHETYPE_CREATED},
    bundle::{BundleId, BundleInserter, BundleRemover, InsertMode},
    change_detection::MaybeLocation,
    component::{ComponentId, StorageType},
    entity::{hash_map::EntityHashMap, Entity, EntityNotSpawnedError},
    event::GlobalTrigger,
    relationship::{edit_in_place, RelationshipCollectionOps},
    world::{
        entity_access::write_dynamic_bundle, unsafe_world_cell::UnsafeWorldCell, DeferredWorld,
        World, WorldId,
    },
};

use super::{write_edges, PendingValue};
use crate::relationship::RelationshipTargetsAccess;

#[cfg(test)]
std::thread_local! {
    /// Stages every change as a full per-entity record, so tests can compare both forms.
    pub(crate) static GENERAL_PATH_ONLY: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// Whether changesets may store relationship changes compactly.
#[inline]
pub(crate) fn compact_writes_allowed() -> bool {
    #[cfg(test)]
    return !GENERAL_PATH_ONLY.get();
    #[cfg(not(test))]
    return true;
}

/// A change to one entity, stored compactly.
pub(crate) enum SourceWrite {
    /// Inserts the relationship `value`, replacing any existing value.
    Insert(PendingValue),
    /// Removes the relationship `id`.
    Remove(ComponentId),
    /// Removes, then adds, targets of the existing relationship `id` in place, keeping its other fields.
    /// The entities are in [`RelationshipWrites::sources`].
    EditTargets {
        id: ComponentId,
        access: RelationshipTargetsAccess,
        removes: Range<usize>,
        adds: Range<usize>,
    },
    /// Despawns the entity.
    Despawn,
    /// The entity was just spawned and written, without triggering any lifecycle event.
    Spawned,
    /// The change was dropped while planning.
    Cancelled,
}

struct Staged {
    entity: Entity,
    write: SourceWrite,
    /// The entity's archetype before and after the write, once prepared.
    old: ArchetypeId,
    new: ArchetypeId,
}

/// An in-place edit of a relationship target's collection, without triggering any lifecycle event.
struct TargetEdit {
    target: Entity,
    id: ComponentId,
    edit: TargetEditKind,
    /// The sources to remove, then add, in [`RelationshipWrites::sources`].
    removes: Range<usize>,
    adds: Range<usize>,
}

/// Removes, then adds, sources to an index-backed relationship target component.
///
/// It must not trigger hooks or observers, nor change any entity's archetype:
/// edits run back to back while relationship writes are applied.
/// [`RelatedSources`](crate::relationship::RelatedSources) relies on the index being written only with exclusive world access.
pub(crate) type TargetEditFn = fn(&mut World, Entity, ComponentId, &[Entity], &[Entity]);

/// How a relationship target's sources are edited: in its collection, or in the world's index.
#[derive(Clone, Copy)]
pub(crate) enum TargetEditKind {
    Collection(RelationshipCollectionOps),
    Index(TargetEditFn),
}

/// Relationship changes that need no per-entity record: changes that only insert, remove or retarget
/// one relationship of an entity, despawn it, or report it as spawned, and in-place edits of relationship targets.
///
/// Each entity is changed at most once.
/// Triggers of compact changes come first in each phase, in the order they were staged.
#[derive(Default)]
pub(crate) struct RelationshipWrites {
    staged: Vec<Staged>,
    /// Index of each entity in `staged`, once there are more than [`Self::INDEXED_LEN`].
    indices: EntityHashMap<usize>,
    target_edits: Vec<TargetEdit>,
    sources: Vec<Entity>,
    /// The single-component bundle of each relationship changed, kept across changesets of the same world.
    bundles: SmallVec<[(ComponentId, BundleId); 2]>,
    /// The world `bundles` belong to.
    bundles_world: Option<WorldId>,
    created: Vec<ArchetypeId>,
}

impl RelationshipWrites {
    const INDEXED_LEN: usize = 8;

    /// Returns true if no target edit is staged.
    pub(crate) fn target_edits_empty(&self) -> bool {
        self.target_edits.is_empty()
    }

    /// Returns true if no entity change is staged.
    pub(crate) fn is_staged_empty(&self) -> bool {
        self.staged.is_empty()
    }

    /// Returns true if a change to `entity` is staged.
    pub(crate) fn contains(&self, entity: Entity) -> bool {
        if self.staged.len() <= Self::INDEXED_LEN {
            self.staged.iter().any(|staged| staged.entity == entity)
        } else {
            self.indices.contains_key(&entity)
        }
    }

    /// Returns the change staged for `entity`.
    pub(crate) fn get(&self, entity: Entity) -> Option<&SourceWrite> {
        let index = if self.staged.len() <= Self::INDEXED_LEN {
            self.staged
                .iter()
                .position(|staged| staged.entity == entity)?
        } else {
            *self.indices.get(&entity)?
        };
        Some(&self.staged[index].write)
    }

    /// Every staged change, in order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (Entity, &SourceWrite)> {
        self.staged
            .iter()
            .map(|staged| (staged.entity, &staged.write))
    }

    /// Reserves capacity for `additional` more staged changes.
    ///
    /// Leaves room for one more: planning usually stages a change to a target the reserved entities leave,
    /// and growing past an exact reservation would copy every staged change.
    pub(crate) fn reserve(&mut self, additional: usize) {
        let additional = additional + 1;
        self.staged.reserve(additional);
        if self.staged.len() + additional > Self::INDEXED_LEN {
            // `reserve` counts from the entries already indexed.
            let indexed = self.indices.len();
            self.indices
                .reserve((self.staged.len() + additional).saturating_sub(indexed));
        }
    }

    /// Stages `write` for `entity`, which must not have a staged change.
    #[inline]
    pub(crate) fn stage(&mut self, entity: Entity, write: SourceWrite) {
        debug_assert!(!self.contains(entity));
        self.staged.push(Staged {
            entity,
            write,
            old: ArchetypeId::EMPTY,
            new: ArchetypeId::EMPTY,
        });
        let len = self.staged.len();
        if len == Self::INDEXED_LEN + 1 {
            self.indices.clear();
            self.indices
                .extend(self.staged.iter().enumerate().map(|(i, s)| (s.entity, i)));
        } else if len > Self::INDEXED_LEN + 1 {
            self.indices.insert(entity, len - 1);
        }
    }

    /// Stages `write` for `entity` unless it already has a staged change. Returns true if it was staged.
    pub(crate) fn stage_new(&mut self, entity: Entity, write: SourceWrite) -> bool {
        if self.staged.len() <= Self::INDEXED_LEN {
            if self.contains(entity) {
                return false;
            }
            self.stage(entity, write);
            return true;
        }
        let index = self.staged.len();
        match self.indices.entry(entity) {
            bevy_platform::collections::hash_map::Entry::Occupied(_) => false,
            bevy_platform::collections::hash_map::Entry::Vacant(vacant) => {
                vacant.insert(index);
                self.staged.push(Staged {
                    entity,
                    write,
                    old: ArchetypeId::EMPTY,
                    new: ArchetypeId::EMPTY,
                });
                true
            }
        }
    }

    /// The entity of the `index`th staged change, if there is one.
    pub(crate) fn staged_entity(&self, index: usize) -> Option<Entity> {
        self.staged.get(index).map(|staged| staged.entity)
    }

    /// Drops the change staged for `entity`, if any.
    pub(crate) fn cancel(&mut self, entity: Entity) {
        let index = if self.staged.len() <= Self::INDEXED_LEN {
            self.staged
                .iter()
                .position(|staged| staged.entity == entity)
        } else {
            self.indices.get(&entity).copied()
        };
        if let Some(index) = index
            && let SourceWrite::Insert(value) =
                core::mem::replace(&mut self.staged[index].write, SourceWrite::Cancelled)
        {
            value.drop_value();
        }
    }

    /// Takes every staged change, in order, leaving target edits and their entities in place.
    pub(crate) fn take_staged(&mut self) -> Vec<(Entity, SourceWrite)> {
        if !self.indices.is_empty() {
            self.indices.clear();
        }
        self.staged
            .drain(..)
            .map(|staged| (staged.entity, staged.write))
            .collect()
    }

    /// Stages removing, then adding, targets of `entity`'s existing relationship `id` in place.
    /// `entity` must not have a staged change.
    pub(crate) fn stage_edit(
        &mut self,
        entity: Entity,
        id: ComponentId,
        access: RelationshipTargetsAccess,
        removes: &[Entity],
        adds: &[Entity],
    ) {
        let start = self.sources.len();
        self.sources.extend_from_slice(removes);
        let middle = self.sources.len();
        self.sources.extend_from_slice(adds);
        let end = self.sources.len();
        self.stage(
            entity,
            SourceWrite::EditTargets {
                id,
                access,
                removes: start..middle,
                adds: middle..end,
            },
        );
    }

    /// The targets removed and added by a staged [`SourceWrite::EditTargets`].
    pub(crate) fn edit_entities(
        &self,
        removes: &Range<usize>,
        adds: &Range<usize>,
    ) -> (&[Entity], &[Entity]) {
        (&self.sources[removes.clone()], &self.sources[adds.clone()])
    }

    /// Stages an in-place edit of `target`'s relationship target component `id`, which removes, then adds, sources.
    pub(crate) fn edit_target(
        &mut self,
        target: Entity,
        id: ComponentId,
        edit: TargetEditKind,
        removes: &[Entity],
        adds: &[Entity],
    ) {
        let start = self.sources.len();
        self.sources.extend_from_slice(removes);
        let middle = self.sources.len();
        self.sources.extend_from_slice(adds);
        self.target_edits.push(TargetEdit {
            target,
            id,
            edit,
            removes: start..middle,
            adds: middle..self.sources.len(),
        });
    }

    /// Empties this, keeping its capacity. Every staged value must have been written or dropped.
    pub(crate) fn clear(&mut self) {
        self.staged.clear();
        // Clearing a hash map touches its whole capacity, even when empty.
        if !self.indices.is_empty() {
            self.indices.clear();
        }
        self.target_edits.clear();
        self.sources.clear();
        self.created.clear();
    }

    /// Drops every staged value.
    pub(crate) fn drop_values(&mut self) {
        for staged in &mut self.staged {
            if let SourceWrite::Insert(value) =
                core::mem::replace(&mut staged.write, SourceWrite::Cancelled)
            {
                value.drop_value();
            }
        }
    }

    fn bundle(&mut self, world: &mut World, id: ComponentId) -> BundleId {
        if self.bundles_world != Some(world.id()) {
            self.bundles.clear();
            self.bundles_world = Some(world.id());
        }
        if let Some(&(_, bundle)) = self.bundles.iter().find(|(bundle_id, _)| *bundle_id == id) {
            return bundle;
        }
        let bundle = world
            .bundles
            .init_component_info(&mut world.storages, &world.components, id);
        self.bundles.push((id, bundle));
        bundle
    }

    /// Resolves the archetype each entity moves to, creating archetypes as needed and reporting them.
    ///
    /// Fails without changing anything if a staged entity does not exist.
    pub(crate) fn prepare(
        &mut self,
        world: &mut World,
        caller: MaybeLocation,
    ) -> Result<(), EntityNotSpawnedError> {
        for staged in &mut self.staged {
            let old = world.entities().get_spawned(staged.entity)?.archetype_id;
            staged.old = old;
            staged.new = old;
        }
        let change_tick = world.change_tick();
        // Consecutive entities usually make the same move.
        let mut last: Option<(bool, ComponentId, ArchetypeId, ArchetypeId)> = None;
        for index in 0..self.staged.len() {
            let old = self.staged[index].old;
            let (inserting, id) = match self.staged[index].write {
                SourceWrite::Insert(ref value) => (true, value.id),
                SourceWrite::Remove(id) => (false, id),
                _ => continue,
            };
            let new = match last {
                Some((was_inserting, last_id, from, to))
                    if was_inserting == inserting && last_id == id && from == old =>
                {
                    to
                }
                _ => {
                    let bundle = self.bundle(world, id);
                    // SAFETY: `bundle` was initialized above, and `old` is a valid archetype.
                    let (new, is_new) = unsafe {
                        let info = world.bundles.get_unchecked(bundle);
                        if inserting {
                            info.insert_bundle_into_archetype(
                                &mut world.archetypes,
                                &mut world.storages,
                                &world.components,
                                &world.observers,
                                old,
                                change_tick,
                            )
                        } else {
                            let (new, is_new) = info.remove_bundle_from_archetype(
                                &mut world.archetypes,
                                &mut world.storages,
                                &world.components,
                                &world.observers,
                                old,
                                true,
                                change_tick,
                            );
                            // Removing with `intersection` always succeeds.
                            (new.unwrap(), is_new)
                        }
                    };
                    if is_new {
                        self.created.push(new);
                    }
                    last = Some((inserting, id, old, new));
                    new
                }
            };
            self.staged[index].new = new;
        }
        let mut deferred = DeferredWorld::from(world);
        for archetype in self.created.drain(..) {
            // SAFETY: the ARCHETYPE_CREATED event_key corresponds to the ArchetypeCreated event's type
            unsafe {
                deferred.trigger_raw(
                    ARCHETYPE_CREATED,
                    &mut ArchetypeCreated(archetype),
                    &mut GlobalTrigger,
                    caller,
                );
            }
        }
        Ok(())
    }

    /// Calls `trigger` with each staged change, and its entity's archetypes from before and after.
    fn for_each(
        &self,
        world: &mut World,
        mut trigger: impl FnMut(&mut DeferredWorld, &SourceWrite, &Archetype, &Archetype, Entity),
    ) {
        let world: UnsafeWorldCell = world.as_unsafe_world_cell();
        // Hooks and observers can only access archetypes immutably through `DeferredWorld`.
        let archetypes = world.archetypes();
        // SAFETY: We hold no other references into the world.
        let mut deferred = unsafe { world.into_deferred() };
        for staged in &self.staged {
            trigger(
                &mut deferred,
                &staged.write,
                &archetypes[staged.old],
                &archetypes[staged.new],
                staged.entity,
            );
        }
    }

    /// Triggers [`Despawn`](crate::lifecycle::Despawn).
    pub(crate) fn trigger_despawn(&self, world: &mut World, caller: MaybeLocation) {
        self.for_each(world, |deferred, write, old, _, entity| {
            if matches!(write, SourceWrite::Despawn) {
                // SAFETY: All components in the archetype exist in the world.
                unsafe { deferred.trigger_on_despawn(old, entity, caller) };
            }
        });
    }

    /// Triggers [`Discard`](crate::lifecycle::Discard).
    pub(crate) fn trigger_discard(&self, world: &mut World, caller: MaybeLocation) {
        self.for_each(world, |deferred, write, old, new, entity| {
            if !(old.has_discard_hook() || old.has_discard_observer()) {
                return;
            }
            // SAFETY: Every component comes from an archetype in this world.
            unsafe {
                match *write {
                    SourceWrite::Despawn => {
                        deferred.trigger_on_discard(
                            old,
                            None,
                            entity,
                            &mut old.components(),
                            caller,
                        );
                    }
                    SourceWrite::Insert(PendingValue { id, .. })
                    | SourceWrite::Remove(id)
                    | SourceWrite::EditTargets { id, .. }
                        if old.contains(id) =>
                    {
                        deferred.trigger_on_discard(
                            old,
                            Some(new),
                            entity,
                            &mut [id].as_slice(),
                            caller,
                        );
                    }
                    _ => {}
                }
            }
        });
    }

    /// Triggers [`Remove`](crate::lifecycle::Remove).
    pub(crate) fn trigger_remove(&self, world: &mut World, caller: MaybeLocation) {
        self.for_each(world, |deferred, write, old, new, entity| {
            if !(old.has_remove_hook() || old.has_remove_observer()) {
                return;
            }
            // SAFETY: Every component comes from an archetype in this world.
            unsafe {
                match *write {
                    SourceWrite::Despawn => {
                        deferred.trigger_on_remove(
                            old,
                            None,
                            entity,
                            &mut old.components(),
                            caller,
                        );
                    }
                    SourceWrite::Remove(id) if old.contains(id) => {
                        deferred.trigger_on_remove(
                            old,
                            Some(new),
                            entity,
                            &mut [id].as_slice(),
                            caller,
                        );
                    }
                    _ => {}
                }
            }
        });
    }

    /// Writes every staged change, then edits the targets, without triggering any lifecycle event.
    ///
    /// Returns the despawned entities, which still need to be freed.
    pub(crate) fn write(
        &mut self,
        world: &mut World,
        caller: MaybeLocation,
    ) -> SmallVec<[Entity; 1]> {
        let change_tick = world.change_tick();
        // Writes trigger nothing, so their order does not matter: group them by kind, component and archetype.
        let mut index = 0;
        while index < self.staged.len() {
            let SourceWrite::Remove(id) = self.staged[index].write else {
                index += 1;
                continue;
            };
            let from = self.staged[index].old;
            let bundle = self.bundle(world, id);
            // SAFETY: `bundle` is initialized, and `from` is valid.
            // Every archetype was created while preparing, so writing does not invalidate the remover.
            let Some(mut remover) =
                (unsafe { BundleRemover::new_with_id(world, from, bundle, change_tick, false) })
            else {
                index += 1;
                continue;
            };
            while let Some(staged) = self.staged.get(index)
                && matches!(staged.write, SourceWrite::Remove(removed) if removed == id)
                && staged.old == from
            {
                // Earlier writes may have moved this entity within its table.
                let location = remover.entities().get_spawned(staged.entity).unwrap();
                // Each entity is changed once, from the archetype it was prepared in.
                assert_eq!(location.archetype_id, from);
                // SAFETY: `location` is the entity's current location in `from`.
                unsafe {
                    remover.write(staged.entity, location, BundleRemover::empty_pre_remove);
                }
                index += 1;
            }
        }

        let mut index = 0;
        while index < self.staged.len() {
            let SourceWrite::Insert(PendingValue { id, .. }) = self.staged[index].write else {
                index += 1;
                continue;
            };
            let from = self.staged[index].old;
            let bundle = self.bundle(world, id);
            // SAFETY: `id` is registered.
            let storage_type: StorageType =
                unsafe { world.components().get_info_unchecked(id) }.storage_type();
            // SAFETY: `bundle` is initialized, and `from` is valid.
            // Every archetype was created while preparing, so writing does not invalidate the inserter.
            let mut inserter =
                unsafe { BundleInserter::new_with_id(world, from, bundle, change_tick) };
            while let Some(staged) = self.staged.get_mut(index)
                && matches!(staged.write, SourceWrite::Insert(PendingValue { id: inserted, .. }) if inserted == id)
                && staged.old == from
            {
                // Ownership of the value moves into the world: if writing panics, it leaks instead of being dropped twice.
                let SourceWrite::Insert(value) =
                    core::mem::replace(&mut staged.write, SourceWrite::Cancelled)
                else {
                    unreachable!();
                };
                // Keep reporting the change as an insertion.
                staged.write = SourceWrite::Insert(PendingValue {
                    drop: None,
                    ..value
                });
                // Earlier writes may have moved this entity within its table.
                let location = inserter.entities().get_spawned(staged.entity).unwrap();
                // Each entity is changed once, from the archetype it was prepared in.
                assert_eq!(location.archetype_id, from);
                // SAFETY: `location` is the entity's current location in `from`, and `value` owns a value of
                // `id`, the bundle's only component, stored as `storage_type`.
                unsafe {
                    write_dynamic_bundle(
                        &mut inserter,
                        staged.entity,
                        location,
                        core::iter::once(OwningPtr::new(value.ptr)),
                        core::iter::once(storage_type),
                        InsertMode::Replace,
                        caller,
                    );
                }
                index += 1;
            }
        }

        let mut despawned = SmallVec::new();
        for staged in &self.staged {
            match staged.write {
                SourceWrite::EditTargets {
                    id,
                    access,
                    ref removes,
                    ref adds,
                } => {
                    write_edges(
                        world.entity_mut(staged.entity).into(),
                        id,
                        access,
                        &self.sources[removes.clone()],
                        &self.sources[adds.clone()],
                        caller,
                    );
                }
                SourceWrite::Despawn => {
                    let mut entity = world.entity_mut(staged.entity);
                    entity.despawn_no_free_no_flush_untriggered(caller);
                    despawned.push(entity.id());
                }
                _ => {}
            }
        }

        self.edit_targets(world);
        despawned
    }

    /// Makes every in-place target edit, without triggering any lifecycle event.
    fn edit_targets(&self, world: &mut World) {
        for edit in &self.target_edits {
            let (removes, adds) = (
                &self.sources[edit.removes.clone()],
                &self.sources[edit.adds.clone()],
            );
            match edit.edit {
                TargetEditKind::Collection(ops) => {
                    if let Ok(target) = world.get_entity_mut(edit.target) {
                        edit_in_place(target.into(), edit.id, &ops, removes, adds);
                    }
                }
                TargetEditKind::Index(edit_index) => {
                    edit_index(world, edit.target, edit.id, removes, adds);
                }
            }
        }
    }

    /// Applies a lone staged insertion, removal, despawn or spawn in one step, with the usual lifecycle events,
    /// editing the targets between its writes and its [`Add`](crate::lifecycle::Add) and
    /// [`Insert`](crate::lifecycle::Insert) events.
    ///
    /// This is equivalent to [`Self::prepare`], the trigger passes and [`Self::write`] for a single change.
    /// Returns `None`, changing nothing, for anything else.
    pub(crate) fn apply_single(
        &mut self,
        world: &mut World,
        caller: MaybeLocation,
    ) -> Option<Result<SmallVec<[Entity; 1]>, EntityNotSpawnedError>> {
        let [staged] = self.staged.as_slice() else {
            return None;
        };
        let entity = staged.entity;
        let id = match staged.write {
            SourceWrite::Insert(PendingValue { id, .. }) | SourceWrite::Remove(id) => Some(id),
            SourceWrite::Despawn | SourceWrite::Spawned => None,
            SourceWrite::EditTargets { .. } | SourceWrite::Cancelled => return None,
        };
        let location = match world.entities().get_spawned(entity) {
            Ok(location) => location,
            Err(error) => return Some(Err(error)),
        };
        let bundle = id.map(|id| self.bundle(world, id));
        let change_tick = world.change_tick();
        let mut despawned = SmallVec::new();
        match self.staged[0].write {
            SourceWrite::Remove(_) => {
                // SAFETY: `bundle` is initialized, and `location` is the entity's current location.
                if let Some(mut remover) = unsafe {
                    BundleRemover::new_with_id(
                        world,
                        location.archetype_id,
                        bundle.unwrap(),
                        change_tick,
                        false,
                    )
                } {
                    // SAFETY: `location` is the entity's location, in the remover's archetype.
                    unsafe {
                        remover.remove(entity, location, caller, BundleRemover::empty_pre_remove);
                    }
                }
                self.edit_targets(world);
            }
            SourceWrite::Insert(ref mut value) => {
                // Ownership of the value moves into the world: if writing panics, it leaks instead of being dropped twice.
                let ptr = value.ptr;
                value.drop = None;
                let id = id.unwrap();
                // SAFETY: `id` is registered.
                let storage_type =
                    unsafe { world.components().get_info_unchecked(id) }.storage_type();
                // SAFETY: `bundle` is initialized, and `location` is the entity's current location.
                let mut inserter = unsafe {
                    BundleInserter::new_with_id(
                        world,
                        location.archetype_id,
                        bundle.unwrap(),
                        change_tick,
                    )
                };
                // SAFETY:
                // - `entity` is in the inserter's archetype, at `location`.
                // - `ptr` owns a value of `id`, the bundle's only component, stored as `storage_type`.
                // - Editing targets in place makes no structural change.
                unsafe {
                    inserter.trigger_before_insert(entity, InsertMode::Replace, caller);
                    write_dynamic_bundle(
                        &mut inserter,
                        entity,
                        location,
                        core::iter::once(OwningPtr::new(ptr)),
                        core::iter::once(storage_type),
                        InsertMode::Replace,
                        caller,
                    );
                    self.edit_targets(inserter.world_mut());
                }
                inserter.trigger_after_insert(entity, InsertMode::Replace, caller);
            }
            SourceWrite::Despawn => {
                let mut despawning = world.entity_mut(entity);
                despawning.trigger_before_despawn(caller);
                despawning.despawn_no_free_no_flush_untriggered(caller);
                despawned.push(despawning.id());
                self.edit_targets(world);
            }
            SourceWrite::Spawned => {
                self.edit_targets(world);
                let world = world.as_unsafe_world_cell();
                // Hooks and observers can only access archetypes immutably through `DeferredWorld`.
                let archetype = &world.archetypes()[location.archetype_id];
                // SAFETY: We hold no other references into the world.
                let mut deferred = unsafe { world.into_deferred() };
                // SAFETY: Every component comes from an archetype in this world.
                unsafe {
                    deferred.trigger_on_add(
                        None,
                        archetype,
                        entity,
                        archetype.components(),
                        caller,
                    );
                    deferred.trigger_on_insert(
                        None,
                        archetype,
                        entity,
                        archetype.components(),
                        caller,
                    );
                }
            }
            SourceWrite::EditTargets { .. } | SourceWrite::Cancelled => unreachable!(),
        }
        Some(Ok(despawned))
    }

    /// Triggers [`Add`](crate::lifecycle::Add).
    pub(crate) fn trigger_add(&self, world: &mut World, caller: MaybeLocation) {
        self.for_each(world, |deferred, write, old, new, entity| {
            if !(new.has_add_hook() || new.has_add_observer()) {
                return;
            }
            // SAFETY: Every component comes from an archetype in this world.
            unsafe {
                match *write {
                    SourceWrite::Spawned => {
                        deferred.trigger_on_add(None, new, entity, new.components(), caller);
                    }
                    SourceWrite::Insert(PendingValue { id, .. }) if !old.contains(id) => {
                        deferred.trigger_on_add(Some(old), new, entity, &[id], caller);
                    }
                    _ => {}
                }
            }
        });
    }

    /// Triggers [`Insert`](crate::lifecycle::Insert).
    pub(crate) fn trigger_insert(&self, world: &mut World, caller: MaybeLocation) {
        self.for_each(world, |deferred, write, old, new, entity| {
            if !(new.has_insert_hook() || new.has_insert_observer()) {
                return;
            }
            // SAFETY: Every component comes from an archetype in this world.
            unsafe {
                match *write {
                    SourceWrite::Spawned => {
                        deferred.trigger_on_insert(None, new, entity, new.components(), caller);
                    }
                    SourceWrite::Insert(PendingValue { id, .. })
                    | SourceWrite::EditTargets { id, .. } => {
                        deferred.trigger_on_insert(Some(old), new, entity, &[id], caller);
                    }
                    _ => {}
                }
            }
        });
    }
}
