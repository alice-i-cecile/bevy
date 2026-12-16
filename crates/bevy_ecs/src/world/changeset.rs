//! Accumulate structural changes across many entities, then apply them as one operation.

use alloc::{boxed::Box, vec::Vec};
use bumpalo::Bump;
use core::{alloc::Layout, ptr::NonNull};

use bevy_ptr::{OwningPtr, Ptr};

use alloc::format;
use bevy_platform::hash::FixedHasher;
use indexmap::IndexMap;
use log::warn;
use smallvec::SmallVec;

use crate::{
    archetype::{ArchetypeCreated, ArchetypeId, ARCHETYPE_CREATED},
    bundle::{BundleId, BundleInserter, BundleRemover, InsertMode},
    change_detection::{MaybeLocation, Tick},
    component::{Component, ComponentId, Components},
    entity::{
        hash_map::EntityHashMap, Entity, EntityHashSet, EntityLocation, EntityNotSpawnedError,
    },
    event::GlobalTrigger,
    relationship::{RelationshipAccessor, RelationshipTargetOps},
    storage::{SparseSets, Table},
    world::{entity_access::write_dynamic_bundle, DeferredWorld, EntityMut, World},
};

/// A set of structural changes to many entities, applied by [`Changeset::apply`] as a single operation.
///
/// Changes are combined per entity: the last write to a component wins,
/// and a component inserted then removed (or removed then inserted) only produces its net effect.
///
/// Applying a changeset:
/// 1. checks that every entity exists, applying nothing if any does not,
/// 2. computes each entity's final archetype,
/// 3. triggers [`Despawn`], then [`Discard`], then [`Remove`] for every entity, while the world is unchanged,
/// 4. moves every entity to its final archetype and writes the new values, without running hooks or observers,
/// 5. triggers [`Add`], then [`Insert`] for every entity, now that every change has been made.
///
/// Within each phase, entities are visited in the order they were first changed.
/// Each lifecycle event reports the archetype from before and after the whole changeset.
///
/// [`Despawn`]: crate::lifecycle::Despawn
/// [`Discard`]: crate::lifecycle::Discard
/// [`Remove`]: crate::lifecycle::Remove
/// [`Add`]: crate::lifecycle::Add
/// [`Insert`]: crate::lifecycle::Insert
pub(crate) struct Changeset {
    entries: Vec<EntityChanges>,
    indices: EntityHashMap<usize>,
    /// Backing storage for pending component values.
    alloc: Bump,
    /// Sources listed by an inserted target before they existed.
    unresolved_sources: Vec<Entity>,
    /// Previously unresolved sources that now relate to their target.
    resolved_sources: Vec<Entity>,
    caller: MaybeLocation,
}

struct EntityChanges {
    entity: Entity,
    inserts: SmallVec<[PendingValue; 2]>,
    removes: SmallVec<[ComponentId; 2]>,
    edits: Vec<Edit>,
    despawn: bool,
    /// The entity was just spawned and written without triggering any lifecycle events.
    spawned: bool,
    /// Takes ownership of removed values instead of dropping them.
    take: Option<TakeRemoved>,
    /// Inserted values do not replace components the entity already has.
    keep_existing: bool,
    /// Components that must not be added, even when required by an inserted component.
    suppressed: Vec<ComponentId>,
}

/// Takes ownership of the removed components listed, from the given location.
/// Returns whether they still need to be dropped.
pub(crate) type TakeRemoved = Box<
    dyn FnOnce(
        &mut SparseSets,
        Option<&mut Table>,
        &Components,
        &[ComponentId],
        EntityLocation,
    ) -> bool,
>;

/// A non-structural change, run after the entity reaches its final archetype.
struct Edit {
    /// A component this edit replaces the value of, which triggers [`Discard`](crate::lifecycle::Discard)
    /// and [`Insert`](crate::lifecycle::Insert) for it.
    replaces: Option<ComponentId>,
    run: Box<dyn FnOnce(EntityMut<'_>)>,
}

struct PendingValue {
    id: ComponentId,
    ptr: NonNull<u8>,
    drop: Option<unsafe fn(OwningPtr<'_>)>,
}

impl PendingValue {
    fn drop_value(self) {
        if let Some(drop) = self.drop {
            // SAFETY: `ptr` holds a valid, owned value of the component `drop` was registered for.
            unsafe { drop(OwningPtr::new(self.ptr)) };
        }
    }
}

/// The archetypes an entity moves through when a [`Changeset`] is applied.
struct EntityPlan {
    old: ArchetypeId,
    /// The archetype after removals, and the bundle used to get there.
    removed: Option<(BundleId, ArchetypeId)>,
    /// The archetype after insertions, and the bundle used to get there.
    inserted: Option<(BundleId, ArchetypeId)>,
    /// The archetype after removing suppressed components the insertion required, and the bundle used to get there.
    suppressed: Option<(BundleId, ArchetypeId)>,
    /// Components whose value is overwritten or removed, explicitly or not.
    touched: SmallVec<[ComponentId; 4]>,
}

impl EntityPlan {
    /// The archetype the entity ends up in.
    fn last(&self) -> ArchetypeId {
        self.suppressed
            .or(self.inserted)
            .or(self.removed)
            .map_or(self.old, |(_, archetype)| archetype)
    }
}

impl Changeset {
    pub(crate) fn new(caller: MaybeLocation) -> Self {
        Self {
            entries: Vec::new(),
            indices: EntityHashMap::default(),
            alloc: Bump::new(),
            unresolved_sources: Vec::new(),
            resolved_sources: Vec::new(),
            caller,
        }
    }

    /// Records that `source`, previously listed by a target before it existed, now relates to it.
    pub(crate) fn resolve_source(&mut self, source: Entity) {
        self.resolved_sources.push(source);
    }

    /// Reserves space for changes to `additional` more entities.
    pub(crate) fn reserve(&mut self, additional: usize) {
        self.entries.reserve(additional);
        if self.entries.len() + additional > Self::INDEXED_LEN {
            let missing = self.entries.len() + additional - self.indices.len();
            self.indices.reserve(missing);
        }
    }

    /// Returns true if no changes have been recorded.
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Changesets touching more entities than this index them by entity.
    const INDEXED_LEN: usize = 8;

    /// Returns the index of `entity`'s changes, if any were recorded.
    fn index_of(&self, entity: Entity) -> Option<usize> {
        if self.entries.len() <= Self::INDEXED_LEN {
            self.entries
                .iter()
                .position(|changes| changes.entity == entity)
        } else {
            self.indices.get(&entity).copied()
        }
    }

    fn entry(&mut self, entity: Entity) -> &mut EntityChanges {
        let index = match self.index_of(entity) {
            Some(index) => index,
            None => {
                self.entries.push(EntityChanges {
                    entity,
                    inserts: SmallVec::new(),
                    removes: SmallVec::new(),
                    edits: Vec::new(),
                    despawn: false,
                    spawned: false,
                    take: None,
                    keep_existing: false,
                    suppressed: Vec::new(),
                });
                let index = self.entries.len() - 1;
                if self.entries.len() == Self::INDEXED_LEN + 1 {
                    // Keep any capacity reserved up front.
                    self.indices.clear();
                    self.indices.extend(
                        self.entries
                            .iter()
                            .enumerate()
                            .map(|(index, changes)| (changes.entity, index)),
                    );
                } else if self.entries.len() > Self::INDEXED_LEN + 1 {
                    self.indices.insert(entity, index);
                }
                index
            }
        };
        &mut self.entries[index]
    }

    /// Records inserting `component` on `entity`.
    pub(crate) fn insert<C: Component>(&mut self, world: &mut World, entity: Entity, component: C) {
        let id = world.register_component::<C>();
        OwningPtr::make(component, |ptr| {
            // SAFETY: `ptr` points to a `C`, which `id` was registered for in `world`.
            unsafe { self.insert_by_id(world, entity, id, ptr) };
        });
    }

    /// Records inserting `component`, already registered as `id`, on `entity`.
    pub(crate) fn insert_with_id<C: Component>(
        &mut self,
        world: &World,
        entity: Entity,
        id: ComponentId,
        component: C,
    ) {
        // Dynamically registered components have no type id.
        debug_assert!(world
            .component_id::<C>()
            .is_none_or(|registered| registered == id));
        OwningPtr::make(component, |ptr| {
            // SAFETY: `ptr` points to a `C`, which `id` was registered for in `world`.
            unsafe { self.insert_by_id(world, entity, id, ptr) };
        });
    }

    /// Records inserting the component `id` on `entity`, taking ownership of `component`.
    ///
    /// # Safety
    /// - `id` must be registered in `world`.
    /// - `component` must point to a valid value of the component `id`.
    pub(crate) unsafe fn insert_by_id(
        &mut self,
        world: &World,
        entity: Entity,
        id: ComponentId,
        component: OwningPtr<'_>,
    ) {
        // SAFETY: `id` is registered per precondition.
        let info = unsafe { world.components().get_info_unchecked(id) };
        let layout: Layout = info.layout();
        let drop = info.drop();
        let ptr = self.alloc.alloc_layout(layout);
        // SAFETY: `component` is valid for `layout`, and `ptr` was just allocated with it.
        unsafe { core::ptr::copy_nonoverlapping(component.as_ptr(), ptr.as_ptr(), layout.size()) };

        let changes = self.entry(entity);
        if changes.despawn {
            PendingValue { id, ptr, drop }.drop_value();
            return;
        }
        changes.removes.retain(|removed| *removed != id);
        if let Some(existing) = changes.inserts.iter_mut().find(|value| value.id == id) {
            core::mem::replace(existing, PendingValue { id, ptr, drop }).drop_value();
        } else {
            changes.inserts.push(PendingValue { id, ptr, drop });
        }
    }

    /// Records removing the component `id` from `entity`. Does nothing if the entity does not have it.
    pub(crate) fn remove_by_id(&mut self, entity: Entity, id: ComponentId) {
        let changes = self.entry(entity);
        if changes.despawn {
            return;
        }
        if let Some(index) = changes.inserts.iter().position(|value| value.id == id) {
            changes.inserts.remove(index).drop_value();
        }
        if !changes.removes.contains(&id) {
            changes.removes.push(id);
        }
    }

    /// Records a non-structural edit to `entity`, run once it has reached its final archetype.
    ///
    /// If `replaces` is set, the edit counts as replacing that component's value,
    /// and triggers [`Discard`](crate::lifecycle::Discard) and [`Insert`](crate::lifecycle::Insert) for it.
    /// Use this to modify immutable components.
    pub(crate) fn edit(
        &mut self,
        entity: Entity,
        replaces: Option<ComponentId>,
        run: impl FnOnce(EntityMut<'_>) + 'static,
    ) {
        let changes = self.entry(entity);
        if changes.despawn {
            return;
        }
        changes.edits.push(Edit {
            replaces,
            run: Box::new(run),
        });
    }

    /// Records that `entity` was just spawned with its current components, without triggering any lifecycle events.
    ///
    /// Its [`Add`](crate::lifecycle::Add) and [`Insert`](crate::lifecycle::Insert) events are triggered with this changeset's,
    /// for all of its components.
    pub(crate) fn spawned(&mut self, entity: Entity) {
        self.entry(entity).spawned = true;
    }

    /// Makes values inserted on `entity` keep any component it already has, like [`InsertMode::Keep`](crate::bundle::InsertMode::Keep).
    pub(crate) fn keep_existing(&mut self, entity: Entity) {
        self.entry(entity).keep_existing = true;
    }

    /// Takes ownership of the components removed from `entity` instead of dropping them.
    ///
    /// `take` receives every removed component of `entity`, in the order their removal was recorded.
    pub(crate) fn take_removed(&mut self, entity: Entity, take: TakeRemoved) {
        self.entry(entity).take = Some(take);
    }

    /// Records that `entity`, distinct from every entity already recorded, was just spawned like [`Self::spawned`].
    ///
    /// [`Self::reindex`] must be called before looking up any entity.
    pub(crate) fn push_spawned(&mut self, entity: Entity) {
        self.entries.push(EntityChanges {
            entity,
            inserts: SmallVec::new(),
            removes: SmallVec::new(),
            edits: Vec::new(),
            despawn: false,
            spawned: true,
            take: None,
            keep_existing: false,
            suppressed: Vec::new(),
        });
    }

    /// Rebuilds the index of recorded entities, after [`Self::push_spawned`].
    pub(crate) fn reindex(&mut self) {
        if self.entries.len() > Self::INDEXED_LEN {
            self.indices.clear();
            self.indices.reserve(self.entries.len());
            self.indices.extend(
                self.entries
                    .iter()
                    .enumerate()
                    .map(|(index, changes)| (changes.entity, index)),
            );
        }
    }

    /// Plans the relationships of entities that were all just spawned, by grouping them by target.
    ///
    /// Returns `false`, planning nothing, if the general planner is needed:
    /// when a target is itself spawned here, does not exist, or a relationship points to its own entity.
    pub(crate) fn plan_spawned_relationships(&mut self, world: &World) -> bool {
        struct Group {
            relationship: ComponentId,
            ops: RelationshipTargetOps,
            sources: Vec<Entity>,
        }
        if !self.entries.iter().all(|changes| changes.spawned) {
            return false;
        }
        let components = world.components();
        let mut groups: IndexMap<(Entity, ComponentId), Group, FixedHasher> = IndexMap::default();
        // The relationships of the last archetype seen: spawned entities usually share one.
        let mut cached: Option<(ArchetypeId, Vec<(ComponentId, usize, ComponentId)>)> = None;
        for changes in &self.entries {
            let source = changes.entity;
            let Ok(location) = world.entities().get_spawned(source) else {
                return false;
            };
            if cached
                .as_ref()
                .is_none_or(|(id, _)| *id != location.archetype_id)
            {
                let relationships = world.archetypes[location.archetype_id]
                    .components()
                    .iter()
                    .filter_map(
                        |&id| match components.get_info(id)?.relationship_accessor()? {
                            &RelationshipAccessor::Relationship {
                                entity_field_offset,
                                relationship_target,
                                ..
                            } => Some(Ok((id, entity_field_offset, relationship_target))),
                            RelationshipAccessor::RelationshipTarget { .. } => Some(Err(())),
                        },
                    )
                    .collect::<Result<Vec<_>, ()>>();
                // Spawned targets need the general planner.
                let Ok(relationships) = relationships else {
                    return false;
                };
                cached = Some((location.archetype_id, relationships));
            }
            for &(id, offset, relationship_target) in &cached.as_ref().unwrap().1 {
                let Some(ptr) = world.get_by_id(source, id) else {
                    return false;
                };
                // SAFETY: `offset` points to the `Entity` field of the component `id`.
                let target = unsafe { *ptr.byte_add(offset).deref::<Entity>() };
                if target == source
                    || world.entities().get_spawned(target).is_err()
                    || self.index_of(target).is_some()
                {
                    return false;
                }
                let group = match groups.entry((target, relationship_target)) {
                    indexmap::map::Entry::Occupied(entry) => entry.into_mut(),
                    indexmap::map::Entry::Vacant(entry) => {
                        let Some(&RelationshipAccessor::RelationshipTarget { ops, .. }) =
                            components
                                .get_info(relationship_target)
                                .and_then(|info| info.relationship_accessor())
                        else {
                            return false;
                        };
                        entry.insert(Group {
                            relationship: id,
                            ops,
                            sources: Vec::new(),
                        })
                    }
                };
                group.sources.push(source);
            }
        }
        for ((target, relationship_target), group) in groups {
            let evicted = (group.ops.plan_sources)(
                world,
                self,
                target,
                relationship_target,
                Vec::new(),
                group.sources,
            );
            for source in evicted {
                self.remove_by_id(source, group.relationship);
            }
        }
        true
    }

    /// Records despawning `entity`. Discards any other changes recorded for it.
    pub(crate) fn despawn(&mut self, entity: Entity) {
        let changes = self.entry(entity);
        changes.despawn = true;
        changes.removes.clear();
        changes.edits.clear();
        for value in changes.inserts.drain(..) {
            value.drop_value();
        }
    }

    /// Adds the changes needed to keep every relationship touched by this changeset consistent.
    ///
    /// Inserted relationships pointing to missing entities, or to their own entity when not allowed, are dropped with a warning.
    pub(crate) fn plan_relationships(&mut self, world: &World) {
        self.stage_required_relationships(world);
        if !self.plan_relationships_in_place(world) {
            self.plan_staged_relationships(world);
        }
    }

    /// Plans the common case of changing the relationships of a single existing entity,
    /// when every target can be edited in place.
    ///
    /// Returns `false`, planning nothing, if the general planner is needed.
    fn plan_relationships_in_place(&mut self, world: &World) -> bool {
        let [changes] = self.entries.as_slice() else {
            return false;
        };
        if changes.despawn || changes.spawned || !changes.suppressed.is_empty() {
            return false;
        }
        let entity = changes.entity;
        let components = world.components();
        let accessor = |id| {
            components
                .get_info(id)
                .and_then(|info| info.relationship_accessor())
        };
        if changes.removes.iter().any(|&id| accessor(id).is_some()) {
            return false;
        }
        let target_ops = |relationship_target| match accessor(relationship_target) {
            Some(&RelationshipAccessor::RelationshipTarget { ops, .. }) => Some(ops),
            _ => None,
        };

        let mut edits: SmallVec<[(Entity, ComponentId, RelationshipTargetOps, bool); 4]> =
            SmallVec::new();
        for value in &changes.inserts {
            match accessor(value.id) {
                Some(&RelationshipAccessor::Relationship {
                    entity_field_offset,
                    relationship_target,
                    ..
                }) => {
                    let current = world.get_by_id(entity, value.id).map(|ptr| {
                        // SAFETY: `offset` points to the `Entity` field of the component.
                        unsafe { *ptr.byte_add(entity_field_offset).deref::<Entity>() }
                    });
                    if changes.keep_existing && current.is_some() {
                        continue;
                    }
                    // SAFETY: `value` holds the component, whose `Entity` field is at `entity_field_offset`.
                    let target =
                        unsafe { *value.ptr.as_ptr().add(entity_field_offset).cast::<Entity>() };
                    if current == Some(target) {
                        continue;
                    }
                    let Some(ops) = target_ops(relationship_target) else {
                        return false;
                    };
                    if target == entity
                        || world.entities().get_spawned(target).is_err()
                        || !world
                            .get_by_id(target, relationship_target)
                            .is_some_and(|sources| (ops.can_add_in_place)(sources, world, entity))
                    {
                        return false;
                    }
                    if let Some(previous) = current {
                        if !world
                            .get_by_id(previous, relationship_target)
                            .is_some_and(ops.can_remove_in_place)
                        {
                            return false;
                        }
                        edits.push((previous, relationship_target, ops, false));
                    }
                    edits.push((target, relationship_target, ops, true));
                }
                Some(RelationshipAccessor::RelationshipTarget { .. }) => return false,
                None => {}
            }
        }
        for (target, id, ops, adding) in edits {
            self.edit(target, None, move |target| {
                if adding {
                    (ops.add_in_place)(target, id, entity);
                } else {
                    (ops.remove_in_place)(target, id, entity);
                }
            });
        }
        true
    }

    /// Stages relationships that inserted components require and the entity lacks,
    /// so that they are planned like any other relationship instead of being constructed during the write.
    fn stage_required_relationships(&mut self, world: &World) {
        let components = world.components();
        let mut required = Vec::new();
        for changes in &self.entries {
            if changes.despawn || changes.spawned {
                continue;
            }
            let Ok(entity) = world.get_entity(changes.entity) else {
                continue;
            };
            let mut seen: Vec<ComponentId> = changes.inserts.iter().map(|value| value.id).collect();
            for value in &changes.inserts {
                // SAFETY: staged components are registered.
                let info = unsafe { components.get_info_unchecked(value.id) };
                for (&id, component) in &info.required_components().all {
                    if seen.contains(&id) || entity.contains_id(id) {
                        continue;
                    }
                    seen.push(id);
                    let is_relationship = matches!(
                        components
                            .get_info(id)
                            .and_then(|info| info.relationship_accessor()),
                        Some(RelationshipAccessor::Relationship { .. })
                    );
                    if is_relationship {
                        required.push((changes.entity, id, component.constructor.clone()));
                    }
                }
            }
        }
        for (entity, id, constructor) in required {
            constructor.make(&mut |ptr| {
                // SAFETY: the constructor makes a value of the component `id`, which is registered.
                unsafe { self.insert_by_id(world, entity, id, ptr) };
            });
        }
    }

    fn plan_staged_relationships(&mut self, world: &World) {
        struct TargetDelta {
            relationship: ComponentId,
            ops: RelationshipTargetOps,
            removes: Vec<Entity>,
            adds: Vec<Entity>,
        }

        let mut deltas: IndexMap<(Entity, ComponentId), TargetDelta, FixedHasher> =
            IndexMap::default();
        let mut unresolved = Vec::new();
        let mut invalid: Vec<(Entity, ComponentId)> = Vec::new();
        // Sources losing their relationship because the target `.2` loses its relationship target.
        let mut detached: Vec<(Entity, ComponentId, Entity)> = Vec::new();
        // Targets whose new value is being inserted, with the sources to relate to them
        // and the listed sources that cannot be related.
        struct InsertedTarget {
            ops: RelationshipTargetOps,
            /// The relationship's component id.
            relationship: ComponentId,
            /// The listed sources, without duplicates.
            listed: Vec<Entity>,
            attach: Vec<Entity>,
            /// Listed sources that cannot be related.
            reject: Vec<Entity>,
            /// Extra entries of sources listed more than once.
            duplicates: Vec<Entity>,
        }
        let mut inserted_targets: IndexMap<(Entity, ComponentId), InsertedTarget, FixedHasher> =
            IndexMap::default();

        let components = world.components();
        let current_target = |entity: Entity, id: ComponentId, offset: usize| {
            world.get_by_id(entity, id).map(|ptr| {
                // SAFETY: `offset` points to the `Entity` field of the component `id`.
                unsafe { *ptr.byte_add(offset).deref::<Entity>() }
            })
        };
        let target_ops = |relationship_target: ComponentId| match components
            .get_info(relationship_target)
            .and_then(|info| info.relationship_accessor())
        {
            Some(&RelationshipAccessor::RelationshipTarget { ops, .. }) => ops,
            _ => unreachable!("relationship accessors are registered in pairs"),
        };
        /// The index of the last delta looked up, as consecutive entities usually share targets.
        type DeltaCache = Option<((Entity, ComponentId), usize)>;
        fn delta<'a>(
            deltas: &'a mut IndexMap<(Entity, ComponentId), TargetDelta, FixedHasher>,
            cache: &mut DeltaCache,
            target_ops: impl FnOnce(ComponentId) -> RelationshipTargetOps,
            target: Entity,
            relationship: ComponentId,
            relationship_target: ComponentId,
        ) -> &'a mut TargetDelta {
            let key = (target, relationship_target);
            let index = match *cache {
                Some((cached, index)) if cached == key => index,
                _ => {
                    let entry = deltas.entry(key);
                    let index = entry.index();
                    entry.or_insert_with(|| TargetDelta {
                        relationship,
                        ops: target_ops(relationship_target),
                        removes: Vec::new(),
                        adds: Vec::new(),
                    });
                    *cache = Some((key, index));
                    index
                }
            };
            &mut deltas[index]
        }
        let mut removes_cache: DeltaCache = None;
        let mut adds_cache: DeltaCache = None;
        // The last relationship target confirmed to exist.
        let mut last_spawned_target: Option<Entity> = None;

        let despawned = |entity: Entity| {
            self.index_of(entity)
                .is_some_and(|index| self.entries[index].despawn)
        };
        for changes in self.entries.iter().filter(|changes| changes.despawn) {
            let source = changes.entity;
            let location = world.entities().get_spawned(source).unwrap();
            for &id in world.archetypes[location.archetype_id].components() {
                match components
                    .get_info(id)
                    .and_then(|info| info.relationship_accessor())
                {
                    Some(&RelationshipAccessor::Relationship {
                        entity_field_offset,
                        relationship_target,
                        ..
                    }) => {
                        if let Some(previous) = current_target(source, id, entity_field_offset)
                            && !despawned(previous)
                        {
                            delta(
                                &mut deltas,
                                &mut removes_cache,
                                target_ops,
                                previous,
                                id,
                                relationship_target,
                            )
                            .removes
                            .push(source);
                        }
                    }
                    Some(&RelationshipAccessor::RelationshipTarget {
                        iter, relationship, ..
                    }) => {
                        let ptr = world.get_by_id(source, id).unwrap();
                        // SAFETY: `ptr` points to the component `id`, which `iter` was registered for.
                        detached.extend(
                            unsafe { iter(ptr) }
                                .filter(|&s| !despawned(s))
                                .map(|s| (s, relationship, source)),
                        );
                    }
                    _ => {}
                }
            }
        }

        for changes in self.entries.iter().filter(|changes| !changes.despawn) {
            let source = changes.entity;
            // Relationships being written, and the target each points to.
            let written: SmallVec<[(ComponentId, NonNull<u8>); 2]> = if changes.spawned {
                let location = world.entities().get_spawned(source).unwrap();
                if !world.archetypes[location.archetype_id].has_relationships() {
                    continue;
                }
                world.archetypes[location.archetype_id]
                    .components()
                    .iter()
                    .filter(|&&id| {
                        components
                            .get_info(id)
                            .is_some_and(|info| info.relationship_accessor().is_some())
                    })
                    .filter_map(|&id| Some((id, world.get_by_id(source, id)?.as_ptr())))
                    .map(|(id, ptr)| (id, NonNull::new(ptr.cast_mut()).unwrap()))
                    .collect()
            } else {
                changes
                    .inserts
                    .iter()
                    .filter(|value| {
                        !(changes.keep_existing && world.entity(source).contains_id(value.id))
                    })
                    .map(|value| (value.id, value.ptr))
                    .collect()
            };
            for (id, ptr) in written {
                let accessor = components
                    .get_info(id)
                    .and_then(|info| info.relationship_accessor());
                // An inserted target sets its sources.
                if let Some(&RelationshipAccessor::RelationshipTarget {
                    iter,
                    relationship,
                    allow_self_referential,
                    ops,
                    ..
                }) = accessor
                {
                    let Some(&RelationshipAccessor::Relationship {
                        entity_field_offset,
                        ..
                    }) = components
                        .get_info(relationship)
                        .and_then(|info| info.relationship_accessor())
                    else {
                        unreachable!("relationship accessors are registered in pairs");
                    };
                    // SAFETY: `ptr` holds the component `id`, which `iter` was registered for.
                    let mut listed: Vec<Entity> = unsafe { iter(Ptr::new(ptr)) }.collect();
                    // Each source is listed once; extra entries are rejected below.
                    let mut seen = EntityHashSet::default();
                    let mut duplicates = Vec::new();
                    listed.retain(|&listed_source| {
                        seen.insert(listed_source) || {
                            duplicates.push(listed_source);
                            false
                        }
                    });
                    let existing: Vec<Entity> = match world.get_by_id(source, id) {
                        // SAFETY: `ptr` points to the component `id`, which `iter` was registered for.
                        Some(ptr) if !changes.spawned => unsafe { iter(ptr) }.collect(),
                        _ => Vec::new(),
                    };
                    detached.extend(
                        existing
                            .iter()
                            .filter(|s| !listed.contains(s))
                            .map(|&s| (s, relationship, source)),
                    );
                    let mut attach = Vec::new();
                    let mut reject = Vec::new();
                    for &listed_source in listed.iter().filter(|s| !existing.contains(s)) {
                        // Sources that do not exist yet, such as clones spawned later, relate themselves.
                        if world.entities().get_spawned(listed_source).is_err() {
                            unresolved.push(listed_source);
                            continue;
                        }
                        if !allow_self_referential && listed_source == source {
                            reject.push(listed_source);
                            continue;
                        }
                        let staged = self.index_of(listed_source).and_then(|index| {
                            self.entries[index]
                                .inserts
                                .iter()
                                .find(|value| value.id == relationship)
                                // SAFETY: the value is the relationship, with its `Entity` at `entity_field_offset`.
                                .map(|value| unsafe {
                                    *value.ptr.as_ptr().add(entity_field_offset).cast::<Entity>()
                                })
                        });
                        let previous =
                            current_target(listed_source, relationship, entity_field_offset);
                        if staged == Some(source) || (staged.is_none() && previous == Some(source))
                        {
                            continue;
                        }
                        // A relationship inserted in the same operation wins over the target's list.
                        if staged.is_some() {
                            reject.push(listed_source);
                            continue;
                        }
                        if let Some(previous) = previous
                            && previous != source
                        {
                            delta(
                                &mut deltas,
                                &mut removes_cache,
                                target_ops,
                                previous,
                                relationship,
                                id,
                            )
                            .removes
                            .push(listed_source);
                        }
                        attach.push(listed_source);
                    }
                    inserted_targets.insert(
                        (source, id),
                        InsertedTarget {
                            ops,
                            relationship,
                            listed,
                            attach,
                            reject,
                            duplicates,
                        },
                    );
                    continue;
                }
                let Some(&RelationshipAccessor::Relationship {
                    entity_field_offset,
                    allow_self_referential,
                    relationship_target,
                    ..
                }) = accessor
                else {
                    continue;
                };
                // SAFETY: `ptr` holds the component `id`, whose `Entity` field is at `entity_field_offset`.
                let target = unsafe { *ptr.as_ptr().add(entity_field_offset).cast::<Entity>() };
                let previous = if changes.spawned {
                    None
                } else {
                    current_target(source, id, entity_field_offset)
                };
                if previous == Some(target) {
                    continue;
                }
                if last_spawned_target != Some(target)
                    && world.entities().get_spawned(target).is_err()
                {
                    warn!(
                        "{}The {}({target}) relationship on entity {source} relates to an entity that does not exist. It has not been inserted.",
                        self.caller.map(|location| format!("{location}: ")).unwrap_or_default(),
                        components.get_name(id).unwrap(),
                    );
                    invalid.push((source, id));
                    continue;
                }
                last_spawned_target = Some(target);
                if !allow_self_referential && target == source {
                    warn!(
                        "{}The {}({target}) relationship on entity {source} points to itself. It has not been inserted.\nIf this is intended behavior self-referential relations can be enabled with the allow_self_referential attribute: #[relationship(allow_self_referential)]",
                        self.caller.map(|location| format!("{location}: ")).unwrap_or_default(),
                        components.get_name(id).unwrap(),
                    );
                    invalid.push((source, id));
                    continue;
                }
                if let Some(previous) = previous {
                    delta(
                        &mut deltas,
                        &mut removes_cache,
                        target_ops,
                        previous,
                        id,
                        relationship_target,
                    )
                    .removes
                    .push(source);
                }
                delta(
                    &mut deltas,
                    &mut adds_cache,
                    target_ops,
                    target,
                    id,
                    relationship_target,
                )
                .adds
                .push(source);
            }

            for &id in &changes.removes {
                match components
                    .get_info(id)
                    .and_then(|info| info.relationship_accessor())
                {
                    Some(&RelationshipAccessor::Relationship {
                        entity_field_offset,
                        relationship_target,
                        ..
                    }) => {
                        if let Some(previous) = current_target(source, id, entity_field_offset) {
                            delta(
                                &mut deltas,
                                &mut removes_cache,
                                target_ops,
                                previous,
                                id,
                                relationship_target,
                            )
                            .removes
                            .push(source);
                        }
                    }
                    Some(&RelationshipAccessor::RelationshipTarget {
                        iter, relationship, ..
                    }) => {
                        if let Some(ptr) = world.get_by_id(source, id) {
                            // SAFETY: `ptr` points to the component `id`, which `iter` was registered for.
                            detached
                                .extend(unsafe { iter(ptr) }.map(|s| (s, relationship, source)));
                        }
                    }
                    _ => {}
                }
            }
        }

        for (entity, id) in invalid {
            self.remove_by_id(entity, id);
            // An invalid insert must leave the entity's existing components untouched,
            // but spawned entities already hold the invalid value, which must be removed.
            let had_component = world.entity(entity).contains_id(id);
            let changes = self.entry(entity);
            if !changes.spawned {
                changes.removes.retain(|removed| *removed != id);
                // A component requiring the relationship must not bring it back.
                if !had_component {
                    changes.suppressed.push(id);
                }
            }
        }
        for (source, relationship, target) in detached {
            let replaced = self.index_of(source).is_some_and(|index| {
                let changes = &self.entries[index];
                changes.inserts.iter().any(|value| value.id == relationship)
                    || changes
                        .edits
                        .iter()
                        .any(|edit| edit.replaces == Some(relationship))
            });
            let Some(&RelationshipAccessor::Relationship {
                entity_field_offset,
                ..
            }) = components
                .get_info(relationship)
                .and_then(|info| info.relationship_accessor())
            else {
                unreachable!("relationship accessors are registered in pairs");
            };
            let still_related =
                current_target(source, relationship, entity_field_offset) == Some(target);
            if still_related && !replaced {
                self.remove_by_id(source, relationship);
            }
        }
        self.unresolved_sources.append(&mut unresolved);
        for ((target, relationship_target), mut delta) in deltas {
            let target_removed = self.index_of(target).is_some_and(|index| {
                let changes = &self.entries[index];
                changes.despawn || changes.removes.contains(&relationship_target)
            });
            if target_removed || world.entities().get_spawned(target).is_err() {
                continue;
            }
            // A target whose value is being inserted already lists its sources; merge into it instead.
            if let Some(inserted) = inserted_targets.get_mut(&(target, relationship_target)) {
                delta.removes.append(&mut inserted.reject);
                let remaining = inserted
                    .listed
                    .iter()
                    .filter(|listed| !delta.removes.contains(listed))
                    .count()
                    + delta
                        .adds
                        .iter()
                        .filter(|added| !inserted.listed.contains(added))
                        .count();
                if remaining == 0 {
                    self.remove_by_id(target, relationship_target);
                } else {
                    delta.removes.append(&mut inserted.duplicates);
                    (delta.ops.edit_inserted)(
                        self,
                        target,
                        relationship_target,
                        delta.removes,
                        delta.adds,
                    );
                }
                continue;
            }
            let evicted = (delta.ops.plan_sources)(
                world,
                self,
                target,
                relationship_target,
                delta.removes,
                delta.adds,
            );
            for source in evicted {
                self.remove_by_id(source, delta.relationship);
            }
        }
        for ((target, relationship_target), inserted) in inserted_targets {
            (inserted.ops.attach_sources)(
                world,
                self,
                target,
                inserted.relationship,
                &inserted.attach,
            );
            let remaining = inserted
                .listed
                .iter()
                .filter(|listed| !inserted.reject.contains(listed))
                .count();
            if remaining == 0 && !inserted.listed.is_empty() {
                self.remove_by_id(target, relationship_target);
            } else if !inserted.reject.is_empty() || !inserted.duplicates.is_empty() {
                let mut removes = inserted.reject;
                removes.extend(inserted.duplicates);
                (inserted.ops.edit_inserted)(
                    self,
                    target,
                    relationship_target,
                    removes,
                    Vec::new(),
                );
            }
        }
    }

    /// Creates an empty changeset, reusing the world's scratch space for pending values.
    pub(crate) fn new_in(world: &mut World, caller: MaybeLocation) -> Self {
        let mut changes = Self::new(caller);
        changes.alloc = core::mem::take(world.changeset_scratch.get());
        changes
    }

    /// Returns this changeset's scratch space to `world` for reuse.
    ///
    /// Every pending value must have been moved out or dropped.
    fn recycle(&mut self, world: &mut World) {
        debug_assert!(self
            .entries
            .iter()
            .all(|changes| changes.inserts.is_empty()));
        let mut alloc = core::mem::take(&mut self.alloc);
        alloc.reset();
        *world.changeset_scratch.get() = alloc;
    }

    /// Applies every recorded change as one operation.
    ///
    /// If any changed entity does not exist, nothing is applied and every pending value is dropped.
    pub(crate) fn apply(self, world: &mut World) -> Result<(), EntityNotSpawnedError> {
        self.apply_alongside(world, &mut ())
    }

    /// Applies every recorded change as one operation, together with the `alongside` changes.
    ///
    /// In each phase, the triggers of `alongside` come before the changeset's.
    pub(crate) fn apply_alongside(
        self,
        world: &mut World,
        alongside: &mut dyn Alongside,
    ) -> Result<(), EntityNotSpawnedError> {
        let despawned = self.apply_without_cleanup_alongside(world, alongside)?;
        world.flush();
        for entity in despawned {
            // A command may have respawned the entity; only free it if it is still empty.
            if let Ok(None) = world.entities.get(entity) {
                world.entity_allocator.free(entity);
            }
        }
        Ok(())
    }

    /// Applies every recorded change as one operation, without flushing commands or freeing despawned entities.
    ///
    /// Returns the despawned entities, which must be freed once commands have been applied.
    pub(crate) fn apply_without_cleanup(
        self,
        world: &mut World,
    ) -> Result<Vec<Entity>, EntityNotSpawnedError> {
        self.apply_without_cleanup_alongside(world, &mut ())
    }

    fn apply_without_cleanup_alongside(
        mut self,
        world: &mut World,
        alongside: &mut dyn Alongside,
    ) -> Result<Vec<Entity>, EntityNotSpawnedError> {
        for changes in &self.entries {
            world.entities().get_spawned(changes.entity)?;
        }
        for source in self.resolved_sources.drain(..) {
            world.unresolved_relationship_sources.remove(&source);
        }
        world
            .unresolved_relationship_sources
            .extend(self.unresolved_sources.drain(..));
        alongside.trigger_created(world);
        let plans = self.plan(world);
        self.trigger_despawned(world, &plans);
        alongside.trigger_discard(world);
        self.trigger_discarded(world, &plans);
        alongside.trigger_remove(world);
        self.trigger_removed(world, &plans);
        alongside.write(world);
        let despawned = self.write(world, &plans);
        self.recycle(world);
        alongside.trigger_add(world);
        self.trigger_added(world, &plans);
        alongside.trigger_insert(world);
        self.trigger_inserted(world, &plans);
        Ok(despawned)
    }

    /// Computes (and creates, if needed) the archetypes every entity moves through.
    fn plan(&self, world: &mut World) -> Vec<EntityPlan> {
        let change_tick = world.change_tick();
        let mut created = Vec::new();
        let mut plans = Vec::with_capacity(self.entries.len());
        let mut last_insert: Option<(SmallVec<[ComponentId; 4]>, BundleId)> = None;
        // The last insertion's bundle, and the archetypes it moved between.
        let mut last_edge: Option<(BundleId, ArchetypeId, ArchetypeId)> = None;

        for changes in &self.entries {
            // Checked in `apply`.
            let old = world
                .entities()
                .get_spawned(changes.entity)
                .unwrap()
                .archetype_id;
            let old_archetype = &world.archetypes[old];
            let mut plan = EntityPlan {
                old,
                removed: None,
                inserted: None,
                suppressed: None,
                touched: changes
                    .inserts
                    .iter()
                    .map(|value| value.id)
                    .filter(|&id| !(changes.keep_existing && old_archetype.contains(id)))
                    .chain(changes.removes.iter().copied())
                    .chain(changes.edits.iter().filter_map(|edit| edit.replaces))
                    .collect(),
            };
            if changes.despawn {
                plans.push(plan);
                continue;
            }

            if !changes.removes.is_empty() {
                let bundle_id = world.bundles.init_dynamic_info(
                    &mut world.storages,
                    &world.components,
                    &changes.removes,
                );
                // SAFETY: `bundle_id` was just initialized, and `old` is a valid archetype.
                let (archetype, is_new) = unsafe {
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
                let archetype = archetype.unwrap();
                if is_new {
                    created.push(archetype);
                }
                plan.removed = Some((bundle_id, archetype));
            }

            if !changes.inserts.is_empty() {
                let ids = changes.inserts.iter().map(|value| value.id);
                // Entities changed together usually insert the same components: reuse the previous lookup.
                let bundle_id = match &last_insert {
                    Some((last_ids, bundle_id)) if last_ids.iter().copied().eq(ids.clone()) => {
                        *bundle_id
                    }
                    _ => {
                        let ids: SmallVec<[ComponentId; 4]> = ids.collect();
                        let bundle_id = world.bundles.init_dynamic_info(
                            &mut world.storages,
                            &world.components,
                            &ids,
                        );
                        last_insert = Some((ids, bundle_id));
                        bundle_id
                    }
                };
                let from = plan.last();
                let archetype = match last_edge {
                    Some((last_bundle, last_from, to))
                        if last_bundle == bundle_id && last_from == from =>
                    {
                        to
                    }
                    _ => {
                        // SAFETY: `bundle_id` was just initialized, and `from` is a valid archetype.
                        let (archetype, is_new) = unsafe {
                            world
                                .bundles
                                .get_unchecked(bundle_id)
                                .insert_bundle_into_archetype(
                                    &mut world.archetypes,
                                    &mut world.storages,
                                    &world.components,
                                    &world.observers,
                                    from,
                                    change_tick,
                                )
                        };
                        if is_new {
                            created.push(archetype);
                        }
                        last_edge = Some((bundle_id, from, archetype));
                        archetype
                    }
                };
                plan.inserted = Some((bundle_id, archetype));

                // Required components must not bring back components that were suppressed.
                let added_suppressed: Vec<ComponentId> = changes
                    .suppressed
                    .iter()
                    .copied()
                    .filter(|&id| {
                        world.archetypes[archetype].contains(id)
                            && !world.archetypes[old].contains(id)
                    })
                    .collect();
                if !added_suppressed.is_empty() {
                    let bundle_id = world.bundles.init_dynamic_info(
                        &mut world.storages,
                        &world.components,
                        &added_suppressed,
                    );
                    // SAFETY: `bundle_id` was just initialized, and `archetype` is valid.
                    let (without, is_new) = unsafe {
                        world
                            .bundles
                            .get_unchecked(bundle_id)
                            .remove_bundle_from_archetype(
                                &mut world.archetypes,
                                &mut world.storages,
                                &world.components,
                                &world.observers,
                                archetype,
                                true,
                                change_tick,
                            )
                    };
                    // Removing with `intersection` always succeeds.
                    let without = without.unwrap();
                    if is_new {
                        created.push(without);
                    }
                    plan.suppressed = Some((bundle_id, without));
                }
            }
            plans.push(plan);
        }

        let mut deferred = DeferredWorld::from(world);
        for archetype in created {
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
        plans
    }

    /// Triggers [`Despawn`](crate::lifecycle::Despawn) for each despawned entity.
    fn trigger_despawned(&self, world: &mut World, plans: &[EntityPlan]) {
        let world = world.as_unsafe_world_cell();
        // Hooks and observers can only access archetypes immutably through `DeferredWorld`.
        let archetypes = world.archetypes();
        // SAFETY: We hold no other references into the world.
        let mut deferred = unsafe { world.into_deferred() };
        for (changes, plan) in self.entries.iter().zip(plans) {
            if changes.despawn {
                // SAFETY: All components in the archetype exist in world
                unsafe {
                    deferred.trigger_on_despawn(&archetypes[plan.old], changes.entity, self.caller);
                }
            }
        }
    }

    /// Triggers [`Discard`](crate::lifecycle::Discard) for the components each entity loses, and those whose value is replaced.
    fn trigger_discarded(&self, world: &mut World, plans: &[EntityPlan]) {
        let world = world.as_unsafe_world_cell();
        // Hooks and observers can only access archetypes immutably through `DeferredWorld`.
        let archetypes = world.archetypes();
        // SAFETY: We hold no other references into the world.
        let mut deferred = unsafe { world.into_deferred() };
        let mut ids: Vec<ComponentId> = Vec::new();
        for (changes, plan) in self.entries.iter().zip(plans) {
            if changes.spawned {
                continue;
            }
            let old = &archetypes[plan.old];
            if !(old.has_discard_hook() || old.has_discard_observer()) {
                continue;
            }
            let new = (!changes.despawn).then(|| &archetypes[plan.last()]);
            ids.clear();
            match new {
                None => ids.extend_from_slice(old.components()),
                Some(new) => {
                    ids.extend(old.components().iter().filter(|&&id| !new.contains(id)));
                    ids.extend(
                        plan.touched
                            .iter()
                            .filter(|&&id| old.contains(id) && new.contains(id)),
                    );
                }
            }
            if ids.is_empty() {
                continue;
            }
            // SAFETY: All components come from archetypes in world.
            unsafe {
                deferred.trigger_on_discard(
                    old,
                    new,
                    changes.entity,
                    &mut ids.as_slice(),
                    self.caller,
                );
            }
        }
    }

    /// Triggers [`Remove`](crate::lifecycle::Remove) for the components each entity no longer has.
    fn trigger_removed(&self, world: &mut World, plans: &[EntityPlan]) {
        let world = world.as_unsafe_world_cell();
        // Hooks and observers can only access archetypes immutably through `DeferredWorld`.
        let archetypes = world.archetypes();
        // SAFETY: We hold no other references into the world.
        let mut deferred = unsafe { world.into_deferred() };
        let mut ids: Vec<ComponentId> = Vec::new();
        for (changes, plan) in self.entries.iter().zip(plans) {
            if changes.spawned {
                continue;
            }
            let old = &archetypes[plan.old];
            if !(old.has_remove_hook() || old.has_remove_observer()) {
                continue;
            }
            let new = (!changes.despawn).then(|| &archetypes[plan.last()]);
            ids.clear();
            match new {
                None => ids.extend_from_slice(old.components()),
                Some(new) => {
                    ids.extend(old.components().iter().filter(|&&id| !new.contains(id)));
                }
            }
            if ids.is_empty() {
                continue;
            }
            // SAFETY: All components come from archetypes in world.
            unsafe {
                deferred.trigger_on_remove(
                    old,
                    new,
                    changes.entity,
                    &mut ids.as_slice(),
                    self.caller,
                );
            }
        }
    }

    /// Returns the despawned entities, which still need to be freed.
    fn write(&mut self, world: &mut World, plans: &[EntityPlan]) -> Vec<Entity> {
        let change_tick = world.change_tick();
        let mut despawned = Vec::new();
        // Consecutive entities only inserting the same bundle from the same archetype share one inserter.
        let simple_insert = |changes: &EntityChanges, plan: &EntityPlan| {
            plan.inserted.is_some()
                && plan.removed.is_none()
                && plan.suppressed.is_none()
                && !changes.despawn
                && changes.edits.is_empty()
                && changes.take.is_none()
        };
        let mut index = 0;
        while index < self.entries.len() {
            let (changes, plan) = (&self.entries[index], &plans[index]);
            if !simple_insert(changes, plan) {
                index += 1;
                continue;
            }
            let (bundle_id, _) = plan.inserted.unwrap();
            let keep_existing = changes.keep_existing;
            let from = plan.old;
            let mut end = index + 1;
            while end < self.entries.len()
                && simple_insert(&self.entries[end], &plans[end])
                && plans[end].inserted.map(|(id, _)| id) == Some(bundle_id)
                && plans[end].old == from
                && self.entries[end].keep_existing == keep_existing
            {
                end += 1;
            }
            if end - index > 1 {
                self.write_insert_run(
                    world,
                    index..end,
                    bundle_id,
                    from,
                    keep_existing,
                    change_tick,
                );
            }
            index = end;
        }

        for (changes, plan) in self.entries.iter_mut().zip(plans) {
            if changes.despawn {
                let mut entity = world.entity_mut(changes.entity);
                entity.despawn_no_free_no_flush_untriggered(self.caller);
                despawned.push(entity.id());
                continue;
            }

            if let Some((bundle_id, _)) = plan.removed {
                // Earlier writes may have moved this entity within its table.
                let location = world.entities().get_spawned(changes.entity).unwrap();
                // SAFETY: `bundle_id` was initialized in `plan`, and `location` is current.
                let remover = unsafe {
                    BundleRemover::new_with_id(
                        world,
                        location.archetype_id,
                        bundle_id,
                        change_tick,
                        false,
                    )
                };
                if let Some(mut remover) = remover {
                    let take = changes.take.take();
                    // SAFETY: `location` is the entity's current location in the remover's archetype.
                    unsafe {
                        remover.write(changes.entity, location, |sets, table, components, ids| {
                            match take {
                                Some(take) => (take(sets, table, components, ids, location), ()),
                                None => (true, ()),
                            }
                        });
                    }
                }
            }

            // Entities written by `write_insert_run` have no pending values left.
            if let Some((bundle_id, _)) = plan.inserted.filter(|_| !changes.inserts.is_empty()) {
                let location = world.entities().get_spawned(changes.entity).unwrap();
                // SAFETY: `bundle_id` was initialized in `plan`.
                let mut storage_types =
                    core::mem::take(unsafe { world.bundles.get_storages_unchecked(bundle_id) });
                // SAFETY: `bundle_id` was initialized in `plan`, and `location` is current.
                let mut inserter = unsafe {
                    BundleInserter::new_with_id(
                        world,
                        location.archetype_id,
                        bundle_id,
                        change_tick,
                    )
                };
                // Ownership of the values moves into the world: if writing panics, they leak instead of being dropped twice.
                let values = core::mem::take(&mut changes.inserts);
                let insert_mode = if changes.keep_existing {
                    InsertMode::Keep
                } else {
                    InsertMode::Replace
                };
                // SAFETY: every pointer holds an owned value of its component, in the bundle's order.
                unsafe {
                    write_dynamic_bundle(
                        &mut inserter,
                        changes.entity,
                        location,
                        values.iter().map(|value| OwningPtr::new(value.ptr)),
                        storage_types.iter().copied(),
                        insert_mode,
                        self.caller,
                    );
                }
                // SAFETY: `bundle_id` was initialized in `plan`.
                *unsafe { world.bundles.get_storages_unchecked(bundle_id) } =
                    core::mem::take(&mut storage_types);
            }

            if let Some((bundle_id, _)) = plan.suppressed {
                let location = world.entities().get_spawned(changes.entity).unwrap();
                // SAFETY: `bundle_id` was initialized in `plan`, and `location` is current.
                let remover = unsafe {
                    BundleRemover::new_with_id(
                        world,
                        location.archetype_id,
                        bundle_id,
                        change_tick,
                        false,
                    )
                };
                if let Some(mut remover) = remover {
                    // SAFETY: `location` is the entity's current location in the remover's archetype.
                    unsafe {
                        remover.write(changes.entity, location, BundleRemover::empty_pre_remove)
                    };
                }
            }

            for edit in changes.edits.drain(..) {
                (edit.run)(world.entity_mut(changes.entity).into());
            }
        }
        despawned
    }

    /// Writes the inserted values of the entities in `range`, which only insert the bundle `bundle_id`
    /// and are all in the archetype `from`, with one inserter.
    fn write_insert_run(
        &mut self,
        world: &mut World,
        range: core::ops::Range<usize>,
        bundle_id: BundleId,
        from: ArchetypeId,
        keep_existing: bool,
        change_tick: Tick,
    ) {
        let insert_mode = if keep_existing {
            InsertMode::Keep
        } else {
            InsertMode::Replace
        };
        // SAFETY: `bundle_id` was initialized in `plan`.
        let storage_types =
            core::mem::take(unsafe { world.bundles.get_storages_unchecked(bundle_id) });
        {
            // SAFETY: `bundle_id` was initialized in `plan`, and `from` is valid.
            // Every archetype was created in `plan`, so writing does not invalidate the inserter.
            let mut inserter =
                unsafe { BundleInserter::new_with_id(world, from, bundle_id, change_tick) };
            for changes in &mut self.entries[range] {
                // Earlier writes may have moved this entity within its table.
                let location = inserter.entities().get_spawned(changes.entity).unwrap();
                debug_assert_eq!(location.archetype_id, from);
                // Ownership of the values moves into the world: if writing panics, they leak instead of being dropped twice.
                let values = core::mem::take(&mut changes.inserts);
                // SAFETY: every pointer holds an owned value of its component, in the bundle's order.
                unsafe {
                    write_dynamic_bundle(
                        &mut inserter,
                        changes.entity,
                        location,
                        values.iter().map(|value| OwningPtr::new(value.ptr)),
                        storage_types.iter().copied(),
                        insert_mode,
                        self.caller,
                    );
                }
            }
        }
        // SAFETY: `bundle_id` was initialized in `plan`.
        *unsafe { world.bundles.get_storages_unchecked(bundle_id) } = storage_types;
    }

    /// Triggers [`Add`](crate::lifecycle::Add) for the components each entity did not have before.
    fn trigger_added(&self, world: &mut World, plans: &[EntityPlan]) {
        let world = world.as_unsafe_world_cell();
        // Hooks and observers can only access archetypes immutably through `DeferredWorld`.
        let archetypes = world.archetypes();
        // SAFETY: We hold no other references into the world.
        let mut deferred = unsafe { world.into_deferred() };
        let mut ids: Vec<ComponentId> = Vec::new();

        for (changes, plan) in self.entries.iter().zip(plans) {
            if changes.despawn {
                continue;
            }
            let new = &archetypes[plan.last()];
            if !(new.has_add_hook() || new.has_add_observer()) {
                continue;
            }
            let old = (!changes.spawned).then(|| &archetypes[plan.old]);
            ids.clear();
            match old {
                None => ids.extend_from_slice(new.components()),
                Some(old) => ids.extend(new.components().iter().filter(|&&id| !old.contains(id))),
            }
            if ids.is_empty() {
                continue;
            }
            // SAFETY: All components come from archetypes in world.
            unsafe {
                deferred.trigger_on_add(old, new, changes.entity, &ids, self.caller);
            }
        }
    }

    /// Triggers [`Insert`](crate::lifecycle::Insert) for the components each entity gained, and those whose value was replaced.
    fn trigger_inserted(&self, world: &mut World, plans: &[EntityPlan]) {
        let world = world.as_unsafe_world_cell();
        // Hooks and observers can only access archetypes immutably through `DeferredWorld`.
        let archetypes = world.archetypes();
        // SAFETY: We hold no other references into the world.
        let mut deferred = unsafe { world.into_deferred() };
        let mut ids: Vec<ComponentId> = Vec::new();

        for (changes, plan) in self.entries.iter().zip(plans) {
            if changes.despawn {
                continue;
            }
            let new = &archetypes[plan.last()];
            if !(new.has_insert_hook() || new.has_insert_observer()) {
                continue;
            }
            let old = (!changes.spawned).then(|| &archetypes[plan.old]);
            ids.clear();
            match old {
                None => ids.extend_from_slice(new.components()),
                Some(old) => {
                    ids.extend(new.components().iter().filter(|&&id| !old.contains(id)));
                    ids.extend(
                        plan.touched
                            .iter()
                            .filter(|&&id| old.contains(id) && new.contains(id)),
                    );
                }
            }
            if ids.is_empty() {
                continue;
            }
            // SAFETY: All components come from archetypes in world.
            unsafe {
                deferred.trigger_on_insert(old, new, changes.entity, &ids, self.caller);
            }
        }
    }
}

/// Changes applied together with a [`Changeset`], outside of it.
///
/// They must not despawn entities, and must not touch any entity the changeset changes.
pub(crate) trait Alongside {
    /// Reports the archetypes created while planning these changes with [`ArchetypeCreated`], before the changeset's.
    fn trigger_created(&mut self, world: &mut World);
    /// Triggers [`Discard`](crate::lifecycle::Discard), before the changeset's.
    fn trigger_discard(&mut self, world: &mut World);
    /// Triggers [`Remove`](crate::lifecycle::Remove), before the changeset's.
    fn trigger_remove(&mut self, world: &mut World);
    /// Writes the changes, without triggering any lifecycle event, before the changeset's.
    fn write(&mut self, world: &mut World);
    /// Triggers [`Add`](crate::lifecycle::Add), before the changeset's.
    fn trigger_add(&mut self, world: &mut World);
    /// Triggers [`Insert`](crate::lifecycle::Insert), before the changeset's.
    fn trigger_insert(&mut self, world: &mut World);
}

impl Alongside for () {
    fn trigger_created(&mut self, _: &mut World) {}
    fn trigger_discard(&mut self, _: &mut World) {}
    fn trigger_remove(&mut self, _: &mut World) {}
    fn write(&mut self, _: &mut World) {}
    fn trigger_add(&mut self, _: &mut World) {}
    fn trigger_insert(&mut self, _: &mut World) {}
}

impl Drop for Changeset {
    fn drop(&mut self) {
        for changes in &mut self.entries {
            for value in changes.inserts.drain(..) {
                value.drop_value();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::{format, string::String, sync::Arc, vec, vec::Vec};
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use super::Changeset;
    use crate::archetype::Archetype;
    use crate::{
        change_detection::MaybeLocation,
        component::{Component, ComponentIdFor},
        lifecycle::{Add, Despawn, Discard, Insert, Remove},
        observer::On,
        prelude::*,
    };

    #[derive(Component)]
    struct A;

    #[derive(Component)]
    struct B;

    #[derive(Component, Default)]
    struct Required;

    #[derive(Component)]
    #[require(Required)]
    struct NeedsRequired;

    #[derive(Resource, Default)]
    struct Log(Vec<String>);

    fn log(world: &mut World) -> Vec<String> {
        core::mem::take(&mut world.resource_mut::<Log>().0)
    }

    fn world_with_lifecycle_log<C: Component>(name: &'static str) -> World {
        let mut world = World::new();
        world.init_resource::<Log>();
        add_lifecycle_log::<C>(&mut world, name);
        world
    }

    fn add_lifecycle_log<C: Component>(world: &mut World, name: &'static str) {
        world.add_observer(move |on: On<Add<C>>, mut log: ResMut<Log>| {
            log.0.push(format!("add {name} {}", on.entity));
        });
        world.add_observer(move |on: On<Insert<C>>, mut log: ResMut<Log>| {
            log.0.push(format!("insert {name} {}", on.entity));
        });
        world.add_observer(move |on: On<Discard<C>>, mut log: ResMut<Log>| {
            log.0.push(format!("discard {name} {}", on.entity));
        });
        world.add_observer(move |on: On<Remove<C>>, mut log: ResMut<Log>| {
            log.0.push(format!("remove {name} {}", on.entity));
        });
    }

    #[test]
    fn observers_see_every_change() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        world.add_observer(move |on: On<Add<A>>, b: Query<Has<B>>| {
            s.lock().unwrap().push((on.entity, b.get(e2).unwrap()));
        });

        let mut changes = Changeset::new(MaybeLocation::caller());
        changes.insert(&mut world, e1, A);
        changes.insert(&mut world, e2, B);
        changes.apply(&mut world).unwrap();

        assert_eq!(*seen.lock().unwrap(), vec![(e1, true)]);
    }

    #[test]
    fn triggers_are_phase_major_in_plan_order() {
        let mut world = world_with_lifecycle_log::<A>("A");
        let e1 = world.spawn(A).id();
        let e2 = world.spawn_empty().id();
        let e3 = world.spawn_empty().id();
        log(&mut world);

        let mut changes = Changeset::new(MaybeLocation::caller());
        changes.insert(&mut world, e2, A);
        changes.remove_by_id(e1, world.component_id::<A>().unwrap());
        changes.insert(&mut world, e3, A);
        changes.apply(&mut world).unwrap();

        assert_eq!(
            log(&mut world),
            vec![
                format!("discard A {e1}"),
                format!("remove A {e1}"),
                format!("add A {e2}"),
                format!("add A {e3}"),
                format!("insert A {e2}"),
                format!("insert A {e3}"),
            ]
        );
    }

    #[test]
    fn changes_to_one_entity_are_combined() {
        let mut world = world_with_lifecycle_log::<A>("A");
        add_lifecycle_log::<B>(&mut world, "B");
        let e = world.spawn(A).id();
        log(&mut world);
        let a = world.component_id::<A>().unwrap();
        let b = world.register_component::<B>();

        // Removed then reinserted: the value is replaced.
        let mut changes = Changeset::new(MaybeLocation::caller());
        changes.remove_by_id(e, a);
        changes.insert(&mut world, e, A);
        changes.apply(&mut world).unwrap();
        assert_eq!(
            log(&mut world),
            vec![format!("discard A {e}"), format!("insert A {e}")]
        );

        // Inserted then removed: nothing happens.
        let mut changes = Changeset::new(MaybeLocation::caller());
        changes.insert(&mut world, e, B);
        changes.remove_by_id(e, b);
        changes.apply(&mut world).unwrap();
        assert_eq!(log(&mut world), Vec::<String>::new());
        assert!(!world.entity(e).contains::<B>());
    }

    #[test]
    fn triggers_report_archetypes_from_before_and_after() {
        let mut world = World::new();
        let e = world.spawn(A).id();
        let original = world.entity(e).archetype().id();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        world.add_observer(
            move |on: On<Insert<NeedsRequired>>, entities: &crate::entity::Entities| {
                let trigger = on.trigger();
                s.lock().unwrap().push((
                    trigger.old_archetype.map(Archetype::id),
                    trigger.new_archetype.map(Archetype::id),
                    entities.get_spawned(on.entity).unwrap().archetype_id,
                ));
            },
        );

        let mut changes = Changeset::new(MaybeLocation::caller());
        changes.remove_by_id(e, world.component_id::<A>().unwrap());
        changes.insert(&mut world, e, NeedsRequired);
        changes.insert(&mut world, e, B);
        changes.apply(&mut world).unwrap();

        let current = world.entity(e).archetype().id();
        assert_eq!(
            *seen.lock().unwrap(),
            vec![(Some(original), Some(current), current)]
        );
        assert!(world.entity(e).contains::<Required>());
    }

    #[test]
    fn required_components_are_added() {
        let mut world = World::new();
        let e = world.spawn_empty().id();
        let added = Arc::new(Mutex::new(Vec::new()));
        let a = added.clone();
        world.add_observer(
            move |on: On<Add<Required>>, required: ComponentIdFor<Required>| {
                a.lock().unwrap().push((on.entity, *required));
            },
        );

        let mut changes = Changeset::new(MaybeLocation::caller());
        changes.insert(&mut world, e, NeedsRequired);
        changes.apply(&mut world).unwrap();

        assert_eq!(added.lock().unwrap().len(), 1);
        assert!(world.entity(e).contains::<Required>());
    }

    #[test]
    fn despawn_observers_see_the_unchanged_world() {
        let mut world = World::new();
        let e1 = world.spawn(A).id();
        let e2 = world.spawn_empty().id();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        world.add_observer(move |on: On<Despawn<A>>, b: Query<Has<B>>| {
            s.lock().unwrap().push((on.entity, b.get(e2).unwrap()));
        });

        let mut changes = Changeset::new(MaybeLocation::caller());
        changes.insert(&mut world, e2, B);
        changes.despawn(e1);
        changes.apply(&mut world).unwrap();

        assert_eq!(*seen.lock().unwrap(), vec![(e1, false)]);
        assert!(world.get_entity(e1).is_err());
        assert!(world.entity(e2).contains::<B>());
    }

    #[test]
    fn despawned_entities_are_freed() {
        let mut baseline = World::new();
        let e = baseline.spawn_empty().id();
        baseline.despawn(e);
        let reused_by_despawn = baseline.spawn_empty().id();

        let mut world = World::new();
        let e = world.spawn_empty().id();
        let mut changes = Changeset::new(MaybeLocation::caller());
        changes.despawn(e);
        changes.apply(&mut world).unwrap();
        let reused_by_changeset = world.spawn_empty().id();

        assert_eq!(reused_by_changeset, reused_by_despawn);
    }

    #[test]
    fn missing_entity_applies_nothing() {
        #[derive(Component)]
        struct Counted(Arc<AtomicUsize>);

        impl Drop for Counted {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let mut world = World::new();
        let drops = Arc::new(AtomicUsize::new(0));
        let alive = world.spawn_empty().id();
        let dead = world.spawn_empty().id();
        world.despawn(dead);

        let mut changes = Changeset::new(MaybeLocation::caller());
        changes.insert(&mut world, alive, Counted(drops.clone()));
        changes.insert(&mut world, dead, A);
        assert!(changes.apply(&mut world).is_err());

        assert!(!world.entity(alive).contains::<Counted>());
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn replaced_and_discarded_values_are_dropped() {
        #[derive(Component)]
        struct Counted(Arc<AtomicUsize>);

        impl Drop for Counted {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let mut world = World::new();
        let drops = Arc::new(AtomicUsize::new(0));
        let e = world.spawn(Counted(drops.clone())).id();
        let other = world.spawn_empty().id();

        let mut changes = Changeset::new(MaybeLocation::caller());
        // Replaces the pending value, dropping it.
        changes.insert(&mut world, other, Counted(drops.clone()));
        changes.insert(&mut world, other, Counted(drops.clone()));
        // Overwrites the existing value, dropping it on apply.
        changes.insert(&mut world, e, Counted(drops.clone()));
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        changes.apply(&mut world).unwrap();
        assert_eq!(drops.load(Ordering::Relaxed), 2);

        // Never applied: pending values are dropped with the changeset.
        let mut changes = Changeset::new(MaybeLocation::caller());
        changes.insert(&mut world, other, Counted(drops.clone()));
        drop(changes);
        assert_eq!(drops.load(Ordering::Relaxed), 3);

        world.clear_entities();
        assert_eq!(drops.load(Ordering::Relaxed), 5);
    }

    #[test]
    fn panicking_writes_never_drop_twice() {
        use std::panic::{catch_unwind, AssertUnwindSafe};

        static DROPS: AtomicUsize = AtomicUsize::new(0);

        #[derive(Component)]
        struct Bomb(bool);

        impl Drop for Bomb {
            fn drop(&mut self) {
                if self.0 {
                    panic!("boom");
                }
                DROPS.fetch_add(1, Ordering::Relaxed);
            }
        }

        let mut world = World::new();
        let e = world.spawn(Bomb(true)).id();
        let mut changes = Changeset::new(MaybeLocation::caller());
        changes.insert(&mut world, e, Bomb(false));
        let _ = catch_unwind(AssertUnwindSafe(|| changes.apply(&mut world)));
        core::mem::forget(world);

        assert!(DROPS.load(Ordering::Relaxed) <= 1);
    }
}
