use alloc::{format, vec::Vec};
use core::any::TypeId;

use bevy_platform::hash::FixedHasher;
use bevy_ptr::OwningPtr;
use bumpalo::Bump;
use core::ptr::NonNull;
use indexmap::IndexMap;
use log::warn;

use crate::{
    archetype::{Archetype, ArchetypeCreated, ArchetypeId, ARCHETYPE_CREATED},
    bundle::{Bundle, BundleId, BundleInserter, BundleRemover, InsertMode, NoBundleEffect},
    change_detection::{DetectChangesMut, MaybeLocation},
    component::{ComponentId, StorageType},
    entity::{Entity, EntityHashSet},
    event::GlobalTrigger,
    relationship::RelationshipAccessor,
    world::{
        changeset::{Alongside, Changeset},
        write_dynamic_bundle, DeferredWorld, World,
    },
};

#[cfg(test)]
std::thread_local! {
    /// Forces every relationship batch through a full [`Changeset`], so tests can compare both paths.
    pub(crate) static GENERAL_PATH_ONLY: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// Whether sources may be written alongside their targets' [`Changeset`] instead of staged in it.
#[inline]
pub(crate) fn batching_allowed() -> bool {
    #[cfg(test)]
    return !GENERAL_PATH_ONLY.get();
    #[cfg(not(test))]
    return true;
}

/// The outcome of [`insert_relationship_batch`].
pub(crate) enum RelationshipBatch<B> {
    /// The batch was applied, except for the entities that do not exist, whose bundles were dropped.
    Applied { missing: Vec<Entity> },
    /// Some entities do not exist, and nothing was applied.
    Missing(Vec<Entity>),
    /// The batch needs a full [`Changeset`]; nothing was applied.
    Unsupported(Vec<(Entity, B)>),
}

/// A change to one source's relationship.
enum SourceChange {
    /// Inserts the next of [`SourceBatch::values`], moving the source from `old` to `new`.
    Insert {
        entity: Entity,
        old: ArchetypeId,
        new: ArchetypeId,
    },
    /// Removes the relationship, moving the source from `old` to `new`.
    Remove {
        entity: Entity,
        old: ArchetypeId,
        new: ArchetypeId,
    },
    /// Points the existing relationship at `target` in place, keeping its other fields.
    Retarget {
        entity: Entity,
        archetype: ArchetypeId,
        target: Entity,
    },
}

/// Changes to the relationship component `id` of many sources, applied alongside a [`Changeset`] for their targets.
///
/// Each source must be changed at most once, and not by the changeset.
/// `id` must have no required components.
pub(crate) struct SourceBatch {
    id: ComponentId,
    entity_field_offset: usize,
    storage_type: StorageType,
    drop: Option<unsafe fn(OwningPtr<'_>)>,
    insert_bundle: Option<BundleId>,
    insert_mode: InsertMode,
    remove_bundle: Option<BundleId>,
    changes: Vec<SourceChange>,
    /// The value of each [`SourceChange::Insert`], in order, owned and stored in `alloc`.
    values: Vec<NonNull<u8>>,
    alloc: Bump,
    /// Archetypes created while planning, reported before the changeset's.
    created: Vec<ArchetypeId>,
    /// The archetypes of the last insertion and removal, as consecutive sources usually share them.
    last_insert: Option<(ArchetypeId, ArchetypeId)>,
    last_remove: Option<(ArchetypeId, ArchetypeId)>,
    caller: MaybeLocation,
}

/// Inserts a batch of bundles that are each a single relationship component, without staging the sources in a [`Changeset`].
///
/// Only the targets go through a [`Changeset`]. Batches where an entity appears more than once,
/// a source is also a target, or a source would be evicted from a one-to-one target are [`RelationshipBatch::Unsupported`].
///
/// If `all_or_nothing`, nothing is applied when an entity does not exist.
pub(crate) fn insert_relationship_batch<B: Bundle<Effect: NoBundleEffect>>(
    world: &mut World,
    batch: Vec<(Entity, B)>,
    bundle_id: BundleId,
    insert_mode: InsertMode,
    all_or_nothing: bool,
    caller: MaybeLocation,
) -> RelationshipBatch<B> {
    if !batching_allowed() {
        return RelationshipBatch::Unsupported(batch);
    }
    // SAFETY: `bundle_id` is registered.
    let bundle_info = unsafe { world.bundles.get_unchecked(bundle_id) };
    let &[id] = bundle_info.contributed_components() else {
        return RelationshipBatch::Unsupported(batch);
    };
    let Some(info) = world.components().get_info(id) else {
        return RelationshipBatch::Unsupported(batch);
    };
    if info.type_id() != Some(TypeId::of::<B>()) {
        return RelationshipBatch::Unsupported(batch);
    }
    let Some(&RelationshipAccessor::Relationship {
        entity_field_offset,
        allow_self_referential,
        relationship_target,
        ..
    }) = info.relationship_accessor()
    else {
        return RelationshipBatch::Unsupported(batch);
    };
    let Some(&RelationshipAccessor::RelationshipTarget { ops, .. }) = world
        .components()
        .get_info(relationship_target)
        .and_then(|info| info.relationship_accessor())
    else {
        return RelationshipBatch::Unsupported(batch);
    };
    // SAFETY: `B` is the component `id`, whose `Entity` field is at `entity_field_offset`.
    let target_of = |value: &B| unsafe {
        *core::ptr::from_ref::<B>(value)
            .cast::<u8>()
            .add(entity_field_offset)
            .cast::<Entity>()
    };

    let mut members = EntityHashSet::with_capacity(batch.len());
    let mut missing = Vec::new();
    for &(entity, _) in &batch {
        if world.entities().get_spawned(entity).is_err() {
            missing.push(entity);
        } else if !members.insert(entity) {
            return RelationshipBatch::Unsupported(batch);
        }
    }
    if all_or_nothing && !missing.is_empty() {
        return RelationshipBatch::Missing(missing);
    }

    // Sources removed from and added to each target, as consecutive entities usually share targets.
    let mut deltas: IndexMap<Entity, (Vec<Entity>, Vec<Entity>), FixedHasher> = IndexMap::default();
    let mut last_removed: Option<(Entity, usize)> = None;
    let mut last_added: Option<(Entity, usize)> = None;
    let mut delta = |cache: &mut Option<(Entity, usize)>, target: Entity| match *cache {
        Some((cached, index)) if cached == target => index,
        _ => {
            let entry = deltas.entry(target);
            let index = entry.index();
            entry.or_default();
            *cache = Some((target, index));
            index
        }
    };
    let mut removes: Vec<(usize, Entity)> = Vec::new();
    let mut adds: Vec<(usize, Entity)> = Vec::new();
    let mut last_valid_target: Option<Entity> = None;
    // Kept sources, by index in the batch, and the invalid ones to warn about.
    let mut kept = Vec::with_capacity(batch.len());
    let mut invalid: Vec<(Entity, Entity, bool)> = Vec::new();
    for (index, (entity, value)) in batch.iter().enumerate() {
        let Ok(location) = world.entities().get_spawned(*entity) else {
            continue;
        };
        let current = world
            .archetypes()
            .get(location.archetype_id)
            .is_some_and(|archetype| archetype.contains(id))
            .then(|| {
                let ptr = world.get_by_id(*entity, id).unwrap();
                // SAFETY: `entity_field_offset` points to the `Entity` field of the component `id`.
                unsafe { *ptr.byte_add(entity_field_offset).deref::<Entity>() }
            });
        if insert_mode == InsertMode::Keep && current.is_some() {
            continue;
        }
        let target = target_of(value);
        if current != Some(target) {
            let exists =
                last_valid_target == Some(target) || world.entities().get_spawned(target).is_ok();
            if !exists || (!allow_self_referential && target == *entity) {
                invalid.push((*entity, target, exists));
                continue;
            }
            last_valid_target = Some(target);
            if members.contains(&target) {
                return RelationshipBatch::Unsupported(batch);
            }
            if let Some(previous) = current {
                if members.contains(&previous) {
                    return RelationshipBatch::Unsupported(batch);
                }
                removes.push((delta(&mut last_removed, previous), *entity));
            }
            adds.push((delta(&mut last_added, target), *entity));
        }
        kept.push(index);
    }
    for (index, source) in removes {
        deltas[index].0.push(source);
    }
    for (index, source) in adds {
        deltas[index].1.push(source);
    }

    let mut targets = Changeset::new_in(world, caller);
    for (target, (removes, adds)) in deltas {
        if world.entities().get_spawned(target).is_err() {
            continue;
        }
        let evicted = (ops.plan_sources)(
            world,
            &mut targets,
            target,
            relationship_target,
            removes,
            adds,
        );
        for source in evicted {
            if members.contains(&source) {
                return RelationshipBatch::Unsupported(batch);
            }
            targets.remove_by_id(source, id);
        }
    }

    for (entity, target, exists) in invalid {
        let name = world.components().get_name(id).unwrap();
        let location = caller
            .map(|location| format!("{location}: "))
            .unwrap_or_default();
        if exists {
            warn!("{location}The {name}({target}) relationship on entity {entity} points to itself. It has not been inserted.\nIf this is intended behavior self-referential relations can be enabled with the allow_self_referential attribute: #[relationship(allow_self_referential)]");
        } else {
            warn!("{location}The {name}({target}) relationship on entity {entity} relates to an entity that does not exist. It has not been inserted.");
        }
    }

    let mut sources = SourceBatch::new(world, id, insert_mode, kept.len(), caller);
    let mut kept = kept.into_iter().peekable();
    for (index, (entity, value)) in batch.into_iter().enumerate() {
        if kept.next_if_eq(&index).is_some() {
            // SAFETY: `B` is the component `id`.
            OwningPtr::make(value, |value| unsafe {
                sources.insert(world, entity, value);
            });
        }
    }
    // Every target exists.
    targets
        .apply_alongside(world, &mut sources)
        .expect("planned entities exist");
    RelationshipBatch::Applied { missing }
}

impl SourceBatch {
    /// Creates an empty batch for the relationship component `id`.
    pub(crate) fn new(
        world: &World,
        id: ComponentId,
        insert_mode: InsertMode,
        capacity: usize,
        caller: MaybeLocation,
    ) -> Self {
        let info = world.components().get_info(id).unwrap();
        let Some(&RelationshipAccessor::Relationship {
            entity_field_offset,
            ..
        }) = info.relationship_accessor()
        else {
            panic!("{id:?} is not a relationship");
        };
        Self {
            id,
            entity_field_offset,
            storage_type: info.storage_type(),
            drop: info.drop(),
            insert_bundle: None,
            insert_mode,
            remove_bundle: None,
            changes: Vec::with_capacity(capacity),
            values: Vec::new(),
            alloc: Bump::new(),
            created: Vec::new(),
            last_insert: None,
            last_remove: None,
            caller,
        }
    }

    /// Inserts `value` on `entity`, which must exist.
    ///
    /// # Safety
    /// `value` must be a value of the relationship component.
    pub(crate) unsafe fn insert(
        &mut self,
        world: &mut World,
        entity: Entity,
        value: OwningPtr<'_>,
    ) {
        let change_tick = world.change_tick();
        let old = world.entities().get_spawned(entity).unwrap().archetype_id;
        let new = match self.last_insert {
            Some((from, to)) if from == old => to,
            _ => {
                let bundle_id = *self.insert_bundle.get_or_insert_with(|| {
                    world.bundles.init_dynamic_info(
                        &mut world.storages,
                        &world.components,
                        &[self.id],
                    )
                });
                // SAFETY: `bundle_id` was initialized above, and `old` is a valid archetype.
                let (new, is_new) = unsafe {
                    world
                        .bundles
                        .get_unchecked(bundle_id)
                        .insert_bundle_into_archetype(
                            &mut world.archetypes,
                            &mut world.storages,
                            &world.components,
                            &world.observers,
                            old,
                            change_tick,
                        )
                };
                if is_new {
                    self.created.push(new);
                }
                self.last_insert = Some((old, new));
                new
            }
        };
        // SAFETY: `id` is registered.
        let layout = unsafe { world.components().get_info_unchecked(self.id) }.layout();
        let ptr = self.alloc.alloc_layout(layout);
        // SAFETY: `value` is valid for `layout`, and `ptr` was just allocated with it.
        unsafe { core::ptr::copy_nonoverlapping(value.as_ptr(), ptr.as_ptr(), layout.size()) };
        self.changes.push(SourceChange::Insert { entity, old, new });
        self.values.push(ptr);
    }

    /// Removes the relationship from `entity`.
    ///
    /// Does nothing if `entity` does not have it, such as a source listed by its target before it existed.
    pub(crate) fn remove(&mut self, world: &mut World, entity: Entity) {
        let change_tick = world.change_tick();
        let old = world.entities().get_spawned(entity).unwrap().archetype_id;
        if !world.archetypes()[old].contains(self.id) {
            return;
        }
        let new = match self.last_remove {
            Some((from, to)) if from == old => to,
            _ => {
                let bundle_id = *self.remove_bundle.get_or_insert_with(|| {
                    world.bundles.init_dynamic_info(
                        &mut world.storages,
                        &world.components,
                        &[self.id],
                    )
                });
                // SAFETY: `bundle_id` was initialized above, and `old` is a valid archetype.
                let (new, is_new) = unsafe {
                    world
                        .bundles
                        .get_unchecked(bundle_id)
                        .remove_bundle_from_archetype(
                            &mut world.archetypes,
                            &mut world.storages,
                            &world.components,
                            &world.observers,
                            old,
                            true,
                            change_tick,
                        )
                };
                // Removing with `intersection` always succeeds.
                let new = new.unwrap();
                if is_new {
                    self.created.push(new);
                }
                self.last_remove = Some((old, new));
                new
            }
        };
        self.changes.push(SourceChange::Remove { entity, old, new });
    }

    /// Points the relationship of `entity`, which must have it, at `target`.
    pub(crate) fn retarget(&mut self, world: &World, entity: Entity, target: Entity) {
        let archetype = world.entities().get_spawned(entity).unwrap().archetype_id;
        self.changes.push(SourceChange::Retarget {
            entity,
            archetype,
            target,
        });
    }

    /// Calls `trigger` with each change's source, and its archetypes from before and after the batch.
    fn for_each_change(
        &self,
        world: &mut World,
        mut trigger: impl FnMut(&mut DeferredWorld, &SourceChange, &Archetype, &Archetype, Entity),
    ) {
        let world = world.as_unsafe_world_cell();
        // Hooks and observers can only access archetypes immutably through `DeferredWorld`.
        let archetypes = world.archetypes();
        // SAFETY: We hold no other references into the world.
        let mut deferred = unsafe { world.into_deferred() };
        for change in &self.changes {
            let (entity, old, new) = match *change {
                SourceChange::Insert { entity, old, new }
                | SourceChange::Remove { entity, old, new } => (entity, old, new),
                SourceChange::Retarget {
                    entity, archetype, ..
                } => (entity, archetype, archetype),
            };
            trigger(
                &mut deferred,
                change,
                &archetypes[old],
                &archetypes[new],
                entity,
            );
        }
    }
}

impl Alongside for SourceBatch {
    fn trigger_created(&mut self, world: &mut World) {
        let mut deferred = DeferredWorld::from(world);
        for archetype in self.created.drain(..) {
            // SAFETY: the ARCHETYPE_CREATED event_key corresponds to the ArchetypeCreated event's type
            unsafe {
                deferred.trigger_raw(
                    ARCHETYPE_CREATED,
                    &mut ArchetypeCreated(archetype),
                    &mut GlobalTrigger,
                    self.caller,
                );
            }
        }
    }

    fn trigger_discard(&mut self, world: &mut World) {
        let (id, caller) = (self.id, self.caller);
        self.for_each_change(world, |deferred, _, old, new, entity| {
            // Replaced, retargeted and removed relationships are all discarded.
            if old.contains(id) && (old.has_discard_hook() || old.has_discard_observer()) {
                // SAFETY: `id` exists in `old`, and both archetypes are from this world.
                unsafe {
                    deferred.trigger_on_discard(
                        old,
                        Some(new),
                        entity,
                        &mut [id].as_slice(),
                        caller,
                    );
                }
            }
        });
    }

    fn trigger_remove(&mut self, world: &mut World) {
        let (id, caller) = (self.id, self.caller);
        self.for_each_change(world, |deferred, change, old, new, entity| {
            if matches!(change, SourceChange::Remove { .. })
                && old.contains(id)
                && (old.has_remove_hook() || old.has_remove_observer())
            {
                // SAFETY: `id` exists in `old`, and both archetypes are from this world.
                unsafe {
                    deferred.trigger_on_remove(
                        old,
                        Some(new),
                        entity,
                        &mut [id].as_slice(),
                        caller,
                    );
                }
            }
        });
    }

    fn write(&mut self, world: &mut World) {
        let change_tick = world.change_tick();
        // Writes trigger nothing, so their order does not matter: group them by kind and archetype.
        if let Some(bundle_id) = self.remove_bundle {
            let mut removes = self
                .changes
                .iter()
                .filter_map(|change| match *change {
                    SourceChange::Remove { entity, old, .. } => Some((entity, old)),
                    _ => None,
                })
                .peekable();
            while let Some(&(_, from)) = removes.peek() {
                // SAFETY: `bundle_id` was initialized while planning, and `from` is valid.
                // Every archetype was created while planning, so writing does not invalidate the remover.
                let mut remover = unsafe {
                    BundleRemover::new_with_id(world, from, bundle_id, change_tick, false)
                }
                .expect("removed sources have the relationship");
                while let Some((entity, _)) = removes.next_if(|&(_, old)| old == from) {
                    // Earlier writes may have moved this entity within its table.
                    let location = remover.entities().get_spawned(entity).unwrap();
                    // Planning assumed each source is changed once, from the archetype it was in.
                    assert_eq!(location.archetype_id, from);
                    // SAFETY: `location` is the entity's current location in `from`.
                    unsafe { remover.write(entity, location, BundleRemover::empty_pre_remove) };
                }
            }
        }

        // Ownership of each value moves into the world: if writing panics, the rest leak instead of being dropped twice.
        let mut values = core::mem::take(&mut self.values).into_iter();
        let mut inserts = self
            .changes
            .iter()
            .filter_map(|change| match *change {
                SourceChange::Insert { entity, old, .. } => Some((entity, old)),
                _ => None,
            })
            .peekable();
        while let Some(&(_, from)) = inserts.peek() {
            let bundle_id = self
                .insert_bundle
                .expect("initialized when planning an insertion");
            // SAFETY: `bundle_id` is registered, and `from` is valid.
            // Every archetype was created while planning, so writing does not invalidate the inserter.
            let mut inserter =
                unsafe { BundleInserter::new_with_id(world, from, bundle_id, change_tick) };
            while let Some((entity, _)) = inserts.next_if(|&(_, old)| old == from) {
                let value = values.next().unwrap();
                // Earlier writes may have moved this entity within its table.
                let location = inserter.entities().get_spawned(entity).unwrap();
                // Planning assumed each source is changed once, from the archetype it was in.
                assert_eq!(location.archetype_id, from);
                // SAFETY: `location` is the entity's current location in `from`, and `value` owns a value of
                // `id`, the bundle's only component, stored as `storage_type`.
                unsafe {
                    write_dynamic_bundle(
                        &mut inserter,
                        entity,
                        location,
                        core::iter::once(OwningPtr::new(value)),
                        core::iter::once(self.storage_type),
                        self.insert_mode,
                        self.caller,
                    );
                }
            }
        }

        for change in &self.changes {
            if let SourceChange::Retarget { entity, target, .. } = *change {
                let mut entity = world.entity_mut(entity);
                // SAFETY: Relationships are immutable so that their `Entity` field only changes through relationship
                // operations; this is one, and it is reported as replacing the relationship.
                let relationship = unsafe { entity.get_mut_assume_mutable_by_id(self.id) };
                if let Ok(mut relationship) = relationship {
                    relationship.set_changed();
                    relationship.ticks.changed_by.assign(self.caller);
                    // SAFETY: `entity_field_offset` points to the `Entity` field of the component `id`.
                    unsafe {
                        *relationship
                            .value
                            .as_ptr()
                            .add(self.entity_field_offset)
                            .cast::<Entity>() = target;
                    }
                }
            }
        }
    }

    fn trigger_add(&mut self, world: &mut World) {
        let (id, caller) = (self.id, self.caller);
        self.for_each_change(world, |deferred, change, old, new, entity| {
            if matches!(change, SourceChange::Insert { .. })
                && !old.contains(id)
                && (new.has_add_hook() || new.has_add_observer())
            {
                // SAFETY: `id` exists in `new`, and both archetypes are from this world.
                unsafe { deferred.trigger_on_add(Some(old), new, entity, &[id], caller) };
            }
        });
    }

    fn trigger_insert(&mut self, world: &mut World) {
        let (id, caller) = (self.id, self.caller);
        self.for_each_change(world, |deferred, change, old, new, entity| {
            if !matches!(change, SourceChange::Remove { .. })
                && (new.has_insert_hook() || new.has_insert_observer())
            {
                // SAFETY: `id` exists in `new`, and both archetypes are from this world.
                unsafe { deferred.trigger_on_insert(Some(old), new, entity, &[id], caller) };
            }
        });
    }
}

impl Drop for SourceBatch {
    fn drop(&mut self) {
        if let Some(drop) = self.drop {
            for value in self.values.drain(..) {
                // SAFETY: `value` owns a value of `id`, which `drop` was registered for.
                unsafe { drop(OwningPtr::new(value)) };
            }
        }
    }
}
