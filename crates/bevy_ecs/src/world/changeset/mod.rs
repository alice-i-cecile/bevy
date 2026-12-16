//! Accumulate structural changes across many entities, then apply them as one operation.

mod planner;
mod relationship_writes;

pub(crate) use relationship_writes::TargetEditFn;
#[cfg(test)]
pub(crate) use relationship_writes::GENERAL_PATH_ONLY;
use relationship_writes::{RelationshipWrites, SourceWrite, TargetEditKind};

use alloc::{boxed::Box, vec::Vec};
use bumpalo::Bump;
use core::{alloc::Layout, ptr::NonNull};

use bevy_ptr::OwningPtr;
use smallvec::SmallVec;

use crate::{
    archetype::{ArchetypeCreated, ArchetypeId, ARCHETYPE_CREATED},
    bundle::{BundleId, BundleInserter, BundleRemover, InsertMode},
    change_detection::{DetectChangesMut, MaybeLocation, Tick},
    component::{Component, ComponentId, ComponentInfo, Components},
    entity::{hash_map::EntityHashMap, Entity, EntityLocation, EntityNotSpawnedError},
    event::GlobalTrigger,
    relationship::{RelationshipAccessor, RelationshipCollectionOps, RelationshipTargetsAccess},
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
    /// Pending values and compact changes, reused across changesets. Only taken once applied.
    buffers: Option<Box<ChangesetScratch>>,
    /// Whether changes may be stored in the lane.
    compact: bool,
    caller: MaybeLocation,
}

/// Buffers a [`Changeset`] fills, which a [`World`] keeps for reuse.
#[derive(Default)]
pub(crate) struct ChangesetScratch {
    /// Backing storage for pending component values.
    alloc: Bump,
    /// Whether `alloc` holds anything to reset.
    allocated: bool,
    /// Relationship changes stored without a per-entity record. Their triggers come first in each phase.
    ///
    /// Any other change to one of their entities moves all of them into `entries`, first and in order.
    lane: RelationshipWrites,
    /// What relationship planning found, kept for its capacity.
    plan: Option<Box<planner::Plan>>,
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

impl EntityChanges {
    fn new(entity: Entity) -> Self {
        Self {
            entity,
            inserts: SmallVec::new(),
            removes: SmallVec::new(),
            edits: Vec::new(),
            despawn: false,
            spawned: false,
            take: None,
            keep_existing: false,
            suppressed: Vec::new(),
        }
    }
}

/// The targets an [`Edit`] removes, then adds.
#[derive(Clone)]
struct EdgeEdit {
    removes: SmallVec<[Entity; 1]>,
    adds: SmallVec<[Entity; 1]>,
}

/// An edit removing, then adding, targets of the relationship `id` in place.
fn edges_edit(
    id: ComponentId,
    access: RelationshipTargetsAccess,
    removes: &[Entity],
    adds: &[Entity],
    caller: MaybeLocation,
) -> Edit {
    let edges = EdgeEdit {
        removes: removes.iter().copied().collect(),
        adds: adds.iter().copied().collect(),
    };
    let written = edges.clone();
    Edit {
        replaces: Some(id),
        edges: Some(edges),
        run: Box::new(move |entity| {
            write_edges(entity, id, access, &written.removes, &written.adds, caller);
        }),
    }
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
    /// The targets the replaced relationship loses, then gains, if this edit changes them.
    edges: Option<EdgeEdit>,
    run: Box<dyn FnOnce(EntityMut<'_>)>,
}

pub(crate) struct PendingValue {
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
            buffers: Some(Box::default()),
            compact: relationship_writes::compact_writes_allowed(),
            caller,
        }
    }

    /// Reserves space for changes to `additional` more entities.
    pub(crate) fn reserve(&mut self, additional: usize) {
        self.entries.reserve(additional);
        if self.entries.len() + additional > Self::INDEXED_LEN {
            let missing = self.entries.len() + additional - self.indices.len();
            self.indices.reserve(missing);
        }
    }

    fn scratch(&self) -> &ChangesetScratch {
        self.buffers.as_deref().expect("only taken once applied")
    }

    fn scratch_mut(&mut self) -> &mut ChangesetScratch {
        self.buffers
            .as_deref_mut()
            .expect("only taken once applied")
    }

    /// Returns true if `entity` can be changed compactly: nothing else is recorded, so the lane's triggers,
    /// which come first, keep the order changes were made in.
    fn compact_for(&self, entity: Entity) -> bool {
        self.compact
            && self.entries.is_empty()
            && self.index_of(entity).is_none()
            && !self.scratch().lane.contains(entity)
    }

    /// Moves every compact change into `entries`, before the other entries and in order.
    fn demote_lane(&mut self) {
        let caller = self.caller;
        let staged = self.scratch_mut().lane.take_staged();
        let lane = &self.scratch().lane;
        let mut entries: Vec<EntityChanges> = staged
            .into_iter()
            .map(|(entity, write)| {
                let mut changes = EntityChanges::new(entity);
                match write {
                    SourceWrite::Insert(value) => changes.inserts.push(value),
                    SourceWrite::Remove(id) => changes.removes.push(id),
                    SourceWrite::EditTargets {
                        id,
                        access,
                        removes,
                        adds,
                    } => {
                        let (removes, adds) = lane.edit_entities(&removes, &adds);
                        changes
                            .edits
                            .push(edges_edit(id, access, removes, adds, caller));
                    }
                    SourceWrite::Despawn => changes.despawn = true,
                    SourceWrite::Spawned => changes.spawned = true,
                    SourceWrite::Cancelled => {}
                }
                changes
            })
            .collect();
        entries.append(&mut self.entries);
        self.entries = entries;
        self.reindex();
    }

    /// Records inserting the relationship `id` on `entity`, taking ownership of `component`.
    ///
    /// # Safety
    /// - `id` must be a relationship registered in `world`.
    /// - `component` must point to a valid value of the component `id`.
    pub(crate) unsafe fn insert_relationship(
        &mut self,
        world: &World,
        entity: Entity,
        id: ComponentId,
        component: OwningPtr<'_>,
    ) {
        // SAFETY: `id` is registered per precondition.
        let info = unsafe { world.components().get_info_unchecked(id) };
        // Required components are inserted with an ordinary record.
        if !self.compact_for(entity) || !info.required_components().all.is_empty() {
            // SAFETY: Forwarded from the caller.
            unsafe { self.insert_by_id(world, entity, id, component) };
            return;
        }
        let value = self.alloc_value(id, info, component);
        self.scratch_mut()
            .lane
            .stage(entity, SourceWrite::Insert(value));
    }

    /// Records removing the relationship (or relationship target) `id` from `entity`.
    /// Does nothing if the entity does not have it.
    pub(crate) fn remove_relationship(&mut self, entity: Entity, id: ComponentId) {
        if self.compact_for(entity) {
            self.scratch_mut()
                .lane
                .stage(entity, SourceWrite::Remove(id));
        } else {
            self.remove_by_id(entity, id);
        }
    }

    /// Records removing, then adding, targets of `entity`'s existing relationship `id` in place, keeping its other fields.
    /// A relationship to at most one target ends up pointing to the last added target.
    ///
    /// Triggers [`Discard`](crate::lifecycle::Discard) and [`Insert`](crate::lifecycle::Insert) for it.
    pub(crate) fn edit_targets(
        &mut self,
        world: &World,
        entity: Entity,
        id: ComponentId,
        removes: &[Entity],
        adds: &[Entity],
    ) {
        let access = targets_access(world, id);
        if self.compact_for(entity) {
            self.scratch_mut()
                .lane
                .stage_edit(entity, id, access, removes, adds);
        } else {
            let edit = edges_edit(id, access, removes, adds, self.caller);
            let changes = self.entry(entity);
            if !changes.despawn {
                changes.edits.push(edit);
            }
        }
    }

    /// Records relating `source` to `target` through the relationship `id`, keeping its other targets
    /// unless it points to at most one entity.
    pub(crate) fn add_edge(
        &mut self,
        world: &World,
        source: Entity,
        id: ComponentId,
        target: Entity,
    ) {
        if world.get_by_id(source, id).is_some() || self.replaces(source, id) {
            self.edit_targets(world, source, id, &[], &[target]);
            return;
        }
        let Some(&RelationshipAccessor::Relationship { from, .. }) = world
            .components()
            .get_info(id)
            .and_then(|info| info.relationship_accessor())
        else {
            return;
        };
        from(target, &mut |ptr| {
            // SAFETY: `ptr` is the component `id`, built by its own accessor.
            unsafe { self.insert_relationship(world, source, id, ptr) };
        });
    }

    /// Records removing repeated targets of `entity`'s relationship `id` once written, keeping the first of each.
    pub(crate) fn dedup_targets(&mut self, world: &World, entity: Entity, id: ComponentId) {
        let RelationshipTargetsAccess::Many(ops) = targets_access(world, id) else {
            return;
        };
        let caller = self.caller;
        self.edit(entity, Some(id), move |mut entity| {
            // SAFETY: Relationships are immutable so that their targets only change through relationship
            // operations; this is one, and it is reported as replacing the relationship.
            let Ok(mut relationship) = (unsafe { entity.get_mut_assume_mutable_by_id(id) }) else {
                return;
            };
            // SAFETY: `relationship` is the component `id`, which `ops` were registered for.
            unsafe {
                let mut unique: SmallVec<[Entity; 8]> = SmallVec::new();
                (ops.for_each)(relationship.value.as_ref(), &mut |target| {
                    if !unique.contains(&target) {
                        unique.push(target);
                    }
                });
                (ops.clear)(relationship.value.reborrow());
                for target in unique {
                    (ops.add)(relationship.value.reborrow(), target);
                }
            }
            relationship.set_changed();
            relationship.ticks.changed_by.assign(caller);
        });
    }

    /// Records unrelating `source` from `target` through the relationship `id`,
    /// removing the relationship once it points to nothing else.
    pub(crate) fn remove_edge(
        &mut self,
        world: &World,
        source: Entity,
        id: ComponentId,
        target: Entity,
    ) {
        let access = targets_access(world, id);
        // A value written in this changeset may point to other targets than the current one.
        let targets = self
            .staged_targets(world, source, id, access)
            .unwrap_or_else(|| planner::current_targets(world, source, id, access));
        let others = targets.iter().any(|&other| other != target);
        if others && !access.is_single() {
            self.edit_targets(world, source, id, &[target], &[]);
        } else {
            self.remove_relationship(source, id);
        }
    }

    /// Records an in-place edit of `target`'s relationship target component `id`, made after every other write:
    /// it removes `removes`, then adds `adds`.
    pub(crate) fn edit_target(
        &mut self,
        target: Entity,
        id: ComponentId,
        ops: RelationshipCollectionOps,
        removes: &[Entity],
        adds: &[Entity],
    ) {
        self.scratch_mut().lane.edit_target(
            target,
            id,
            TargetEditKind::Collection(ops),
            removes,
            adds,
        );
    }

    /// Records an in-place edit of `target`'s index-backed relationship target component `id`,
    /// made after every other write by `edit`: it removes `removes`, then adds `adds`.
    pub(crate) fn edit_index(
        &mut self,
        target: Entity,
        id: ComponentId,
        edit: TargetEditFn,
        removes: &[Entity],
        adds: &[Entity],
    ) {
        self.scratch_mut()
            .lane
            .edit_target(target, id, TargetEditKind::Index(edit), removes, adds);
    }

    fn alloc_value(
        &mut self,
        id: ComponentId,
        info: &ComponentInfo,
        component: OwningPtr<'_>,
    ) -> PendingValue {
        let layout: Layout = info.layout();
        self.scratch_mut().allocated = true;
        let ptr = self.scratch_mut().alloc.alloc_layout(layout);
        // SAFETY: `component` is valid for `layout`, and `ptr` was just allocated with it.
        unsafe { core::ptr::copy_nonoverlapping(component.as_ptr(), ptr.as_ptr(), layout.size()) };
        PendingValue {
            id,
            ptr,
            drop: info.drop(),
        }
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
        if self.scratch_mut().lane.contains(entity) {
            self.demote_lane();
        }
        let index = match self.index_of(entity) {
            Some(index) => index,
            None => {
                self.entries.push(EntityChanges::new(entity));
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
    #[cfg(test)]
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
        let value = self.alloc_value(id, info, component);

        let changes = self.entry(entity);
        if changes.despawn {
            value.drop_value();
            return;
        }
        changes.removes.retain(|removed| *removed != id);
        if let Some(existing) = changes.inserts.iter_mut().find(|pending| pending.id == id) {
            core::mem::replace(existing, value).drop_value();
        } else {
            changes.inserts.push(value);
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
            edges: None,
            run: Box::new(run),
        });
    }

    /// Records that `entity` was just spawned with its current components, without triggering any lifecycle events.
    ///
    /// Its [`Add`](crate::lifecycle::Add) and [`Insert`](crate::lifecycle::Insert) events are triggered with this changeset's,
    /// for all of its components.
    pub(crate) fn spawned(&mut self, entity: Entity) {
        if self.compact_for(entity) {
            self.scratch_mut().lane.stage(entity, SourceWrite::Spawned);
        } else {
            self.entry(entity).spawned = true;
        }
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

    /// Rebuilds the index of recorded entities.
    fn reindex(&mut self) {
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

    /// Records despawning `entity`. Discards any other changes recorded for it.
    pub(crate) fn despawn(&mut self, entity: Entity) {
        if self.compact_for(entity) {
            self.scratch_mut().lane.stage(entity, SourceWrite::Despawn);
            return;
        }
        let changes = self.entry(entity);
        changes.despawn = true;
        changes.removes.clear();
        changes.edits.clear();
        for value in changes.inserts.drain(..) {
            value.drop_value();
        }
    }

    /// Records despawning `roots` and every entity linked to them, as [`World::linked_subtree`] lists them:
    /// breadth-first, roots first, skipping entities that do not exist.
    pub(crate) fn despawn_linked(&mut self, world: &World, roots: &[Entity]) {
        if !(self.compact && self.entries.is_empty() && self.scratch().lane.is_staged_empty()) {
            for entity in world.linked_subtree(roots) {
                self.despawn(entity);
            }
            return;
        }
        // Nothing staged yet: the lane is both the queue and the set of entities already found.
        let spawned = |entity: Entity| world.entities().get_spawned(entity).is_ok();
        let lane = &mut self.scratch_mut().lane;
        lane.reserve(roots.len());
        for &root in roots {
            if spawned(root) {
                lane.stage_new(root, SourceWrite::Despawn);
            }
        }
        let mut next = 0;
        while let Some(entity) = lane.staged_entity(next) {
            next += 1;
            world.for_each_linked(entity, |len, sources| {
                lane.reserve(len);
                sources(&mut |source| {
                    if spawned(source) {
                        lane.stage_new(source, SourceWrite::Despawn);
                    }
                });
            });
        }
    }

    /// Creates an empty changeset, reusing the world's scratch space for pending values.
    pub(crate) fn new_in(world: &mut World, caller: MaybeLocation) -> Self {
        Self {
            entries: Vec::new(),
            indices: EntityHashMap::default(),
            buffers: Some(world.changeset_scratch.get().take().unwrap_or_default()),
            compact: relationship_writes::compact_writes_allowed(),
            caller,
        }
    }

    /// Returns this changeset's scratch space to `world` for reuse.
    ///
    /// Every pending value must have been moved out or dropped.
    fn recycle(&mut self, world: &mut World) {
        debug_assert!(self
            .entries
            .iter()
            .all(|changes| changes.inserts.is_empty()));
        if let Some(mut buffers) = self.buffers.take() {
            if buffers.allocated {
                buffers.alloc.reset();
                buffers.allocated = false;
            }
            buffers.lane.clear();
            *world.changeset_scratch.get() = Some(buffers);
        }
    }

    /// Applies every recorded change as one operation.
    ///
    /// If any changed entity does not exist, nothing is applied and every pending value is dropped.
    pub(crate) fn apply(self, world: &mut World) -> Result<(), EntityNotSpawnedError> {
        let despawned = self.apply_without_cleanup(world)?;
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
    /// Returns the despawned entities, in the order they were recorded, which must be freed once commands have been applied.
    pub(crate) fn apply_without_cleanup(
        mut self,
        world: &mut World,
    ) -> Result<SmallVec<[Entity; 1]>, EntityNotSpawnedError> {
        for changes in &self.entries {
            world.entities().get_spawned(changes.entity)?;
        }
        let caller = self.caller;
        if self.entries.is_empty()
            && let Some(result) = self.scratch_mut().lane.apply_single(world, caller)
        {
            let despawned = result?;
            self.recycle(world);
            return Ok(despawned);
        }
        // Compact changes come first in each phase; either kind may be absent.
        let lane = !self.scratch_mut().lane.is_staged_empty();
        let entries = !self.entries.is_empty();
        if lane {
            self.scratch_mut().lane.prepare(world, caller)?;
        }
        let plans = if entries {
            self.plan(world)
        } else {
            Vec::new()
        };
        if lane {
            self.scratch_mut().lane.trigger_despawn(world, caller);
        }
        if entries {
            self.trigger_despawned(world, &plans);
        }
        if lane {
            self.scratch_mut().lane.trigger_discard(world, caller);
        }
        if entries {
            self.trigger_discarded(world, &plans);
        }
        if lane {
            self.scratch_mut().lane.trigger_remove(world, caller);
        }
        if entries {
            self.trigger_removed(world, &plans);
        }
        let mut despawned = if lane || !self.scratch().lane.target_edits_empty() {
            self.scratch_mut().lane.write(world, caller)
        } else {
            SmallVec::new()
        };
        if entries {
            despawned.extend(self.write(world, &plans));
        }
        if lane {
            self.scratch_mut().lane.trigger_add(world, caller);
        }
        if entries {
            self.trigger_added(world, &plans);
        }
        if lane {
            self.scratch_mut().lane.trigger_insert(world, caller);
        }
        if entries {
            self.trigger_inserted(world, &plans);
        }
        self.recycle(world);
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

impl Drop for Changeset {
    fn drop(&mut self) {
        if let Some(buffers) = &mut self.buffers {
            buffers.lane.drop_values();
        }
        for changes in &mut self.entries {
            for value in changes.inserts.drain(..) {
                value.drop_value();
            }
        }
    }
}

/// How the relationship `id` stores its targets.
pub(super) fn targets_access(world: &World, id: ComponentId) -> RelationshipTargetsAccess {
    match world
        .components()
        .get_info(id)
        .and_then(|info| info.relationship_accessor())
    {
        Some(&RelationshipAccessor::Relationship { targets, .. }) => targets,
        _ => panic!("{id:?} is not a relationship"),
    }
}

/// Removes, then adds, targets of `entity`'s relationship `id` in place, reported as replacing it at `caller`.
/// A relationship to at most one target ends up pointing to the last added target.
pub(super) fn write_edges(
    mut entity: EntityMut<'_>,
    id: ComponentId,
    access: RelationshipTargetsAccess,
    removes: &[Entity],
    mut adds: &[Entity],
    caller: MaybeLocation,
) {
    match access {
        RelationshipTargetsAccess::Single { offset } => {
            // SAFETY: Relationships are immutable so that their targets only change through relationship
            // operations; this is one, and it is reported as replacing the relationship.
            let Ok(mut relationship) = (unsafe { entity.get_mut_assume_mutable_by_id(id) }) else {
                return;
            };
            // SAFETY: `offset` points to the `Entity` field of the component `id`.
            let field = unsafe { relationship.value.as_ptr().add(offset).cast::<Entity>() };
            // SAFETY: `field` points to an `Entity` in the component, which we have exclusive access to.
            let mut target = unsafe { *field };
            if removes.contains(&target) {
                target = Entity::PLACEHOLDER;
            }
            if let Some(&added) = adds.last() {
                target = added;
            }
            relationship.set_changed();
            relationship.ticks.changed_by.assign(caller);
            // SAFETY: As above.
            unsafe { *field = target };
        }
        RelationshipTargetsAccess::Many(ops) => {
            // SAFETY: As above.
            let Ok(mut relationship) = (unsafe { entity.get_mut_assume_mutable_by_id(id) }) else {
                return;
            };
            // SAFETY: `relationship` is the component `id`, which `ops` were registered for.
            unsafe {
                for &target in removes {
                    (ops.remove)(relationship.value.reborrow(), target);
                }
                // A collection holding one target keeps the last one added.
                if ops.single {
                    if let Some(&target) = adds.last() {
                        (ops.add)(relationship.value.reborrow(), target);
                    }
                    adds = &[];
                }
                // Collections that allow duplicates must not list a target twice.
                let mut present: SmallVec<[Entity; 8]> = SmallVec::new();
                (ops.for_each)(relationship.value.as_ref(), &mut |target| {
                    present.push(target);
                });
                for &target in adds {
                    if !present.contains(&target) {
                        present.push(target);
                        (ops.add)(relationship.value.reborrow(), target);
                    }
                }
            }
            relationship.set_changed();
            relationship.ticks.changed_by.assign(caller);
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
    fn single_targets_keep_the_last_target_added() {
        // An alias hides `Entity` from the derive: the relationship holds one target through collection operations.
        type Leader = Entity;

        #[derive(Component)]
        #[relationship(relationship_target = Followers)]
        struct Follows(Leader);

        #[derive(Component)]
        #[relationship_target(relationship = Follows)]
        struct Followers(Vec<Entity>);

        let mut world = World::new();
        let [x, y] = core::array::from_fn(|_| world.spawn_empty().id());
        let s = world.spawn(Follows(x)).id();
        let id = world.component_id::<Follows>().unwrap();
        let access = super::targets_access(&world, id);
        assert!(matches!(access, super::RelationshipTargetsAccess::Many(_)));
        super::write_edges(
            world.entity_mut(s).into(),
            id,
            access,
            &[],
            &[y, x],
            MaybeLocation::caller(),
        );
        assert_eq!(world.get::<Follows>(s).unwrap().0, x);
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
