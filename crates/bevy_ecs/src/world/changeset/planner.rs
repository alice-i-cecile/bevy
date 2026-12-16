//! Keeps both sides of every relationship touched by a [`Changeset`] consistent.

use alloc::{format, vec::Vec};
use core::ptr::NonNull;

use bevy_platform::collections::HashMap;
use bevy_ptr::Ptr;
use log::warn;
use smallvec::SmallVec;

use super::{relationship_writes::SourceWrite, targets_access, Changeset, PendingValue};
use crate::{
    archetype::ArchetypeId,
    component::ComponentId,
    entity::{Entity, EntityHashSet},
    relationship::{
        attach_sources, collect_sources, edit_inserted, plan_sources, RelationshipAccessor,
        RelationshipCollectionOps, RelationshipTargetsAccess,
    },
    world::World,
};

/// The sources a target loses and gains.
struct TargetDelta {
    target: Entity,
    relationship_target: ComponentId,
    relationship: ComponentId,
    ops: RelationshipCollectionOps,
    /// Whether the sources are kept in the world's relationship index.
    indexed: bool,
    removes: SmallVec<[Entity; 2]>,
    adds: SmallVec<[Entity; 2]>,
}

/// A target whose new value is being inserted, with the sources to relate to it and the listed sources that cannot be.
struct InsertedTarget {
    ops: RelationshipCollectionOps,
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

/// What planning found, before any change is staged.
#[derive(Default)]
pub(super) struct Plan {
    deltas: Vec<TargetDelta>,
    /// Index of each delta by target and relationship target, once there are many.
    delta_indices: HashMap<(Entity, ComponentId), usize>,
    /// The last delta looked up for removing and adding, as consecutive sources usually share targets.
    last_removed: Option<(Entity, ComponentId, usize)>,
    last_added: Option<(Entity, ComponentId, usize)>,
    /// The last target confirmed to exist.
    last_valid: Option<Entity>,
    /// Relationships that cannot be inserted: recorded ones, and compact ones.
    invalid: Vec<(Entity, ComponentId)>,
    cancelled: Vec<Entity>,
    /// Invalid targets of relationships to many entities, which are dropped instead.
    invalid_edges: Vec<(Entity, ComponentId, Entity)>,
    /// Relationships written with repeated targets, whose repeats are dropped.
    repeated: Vec<(Entity, ComponentId)>,
    /// Index-backed targets that are despawned or lose their marker, whose sources the index forgets.
    forgotten: Vec<(Entity, ComponentId)>,
    /// Sources losing their relationship because the target `.2` loses its relationship target.
    detached: Vec<(Entity, ComponentId, Entity)>,
    inserted_targets: Vec<((Entity, ComponentId), InsertedTarget)>,
    /// The inserted target each listed source and relationship ends up with: the last one listing it.
    claims: HashMap<(Entity, ComponentId), usize>,
    /// Index of each inserted target in `inserted_targets`.
    inserted_indices: HashMap<(Entity, ComponentId), usize>,
    /// The relationship components of the last spawned archetype gathered.
    spawned_relationships: Vec<ComponentId>,
}

impl Plan {
    const INDEXED_LEN: usize = 8;

    /// Empties this, keeping its capacity.
    fn clear(&mut self) {
        self.deltas.clear();
        // Clearing a hash map touches its whole capacity, even when empty.
        if !self.delta_indices.is_empty() {
            self.delta_indices.clear();
        }
        self.last_removed = None;
        self.last_added = None;
        self.last_valid = None;
        self.invalid.clear();
        self.cancelled.clear();
        self.invalid_edges.clear();
        self.repeated.clear();
        self.forgotten.clear();
        self.detached.clear();
        self.inserted_targets.clear();
        if !self.inserted_indices.is_empty() {
            self.inserted_indices.clear();
        }
        if !self.claims.is_empty() {
            self.claims.clear();
        }
    }

    fn delta(
        &mut self,
        world: &World,
        target: Entity,
        relationship: ComponentId,
        relationship_target: ComponentId,
        adding: bool,
    ) -> &mut TargetDelta {
        let last = if adding {
            self.last_added
        } else {
            self.last_removed
        };
        let index = match last {
            Some((last_target, last_id, index))
                if last_target == target && last_id == relationship_target =>
            {
                index
            }
            _ => {
                let found = if self.deltas.len() <= Self::INDEXED_LEN {
                    self.deltas.iter().position(|delta| {
                        delta.target == target && delta.relationship_target == relationship_target
                    })
                } else {
                    self.delta_indices
                        .get(&(target, relationship_target))
                        .copied()
                };
                let index = found.unwrap_or_else(|| {
                    // `push` would build the delta on the stack and copy it, which slows down single operations.
                    self.deltas
                        .resize_with(self.deltas.len() + 1, || TargetDelta {
                            target,
                            relationship_target,
                            relationship,
                            ops: target_ops(world, relationship_target),
                            indexed: is_indexed(world, relationship_target),
                            removes: SmallVec::new(),
                            adds: SmallVec::new(),
                        });
                    let index = self.deltas.len() - 1;
                    if self.deltas.len() == Self::INDEXED_LEN + 1 {
                        self.delta_indices.extend(
                            self.deltas
                                .iter()
                                .enumerate()
                                .map(|(i, d)| ((d.target, d.relationship_target), i)),
                        );
                    } else if self.deltas.len() > Self::INDEXED_LEN + 1 {
                        self.delta_indices
                            .insert((target, relationship_target), index);
                    }
                    index
                });
                if adding {
                    self.last_added = Some((target, relationship_target, index));
                } else {
                    self.last_removed = Some((target, relationship_target, index));
                }
                index
            }
        };
        &mut self.deltas[index]
    }

    fn remove_source(
        &mut self,
        world: &World,
        source: Entity,
        relationship: ComponentId,
        relationship_target: ComponentId,
        previous: Entity,
    ) {
        self.delta(world, previous, relationship, relationship_target, false)
            .removes
            .push(source);
    }
}

/// The operations of the relationship target component `id`.
/// Whether the relationship target component `id` keeps its sources in the world's relationship index.
fn is_indexed(world: &World, id: ComponentId) -> bool {
    matches!(
        world
            .components()
            .get_info(id)
            .and_then(|info| info.relationship_accessor()),
        Some(RelationshipAccessor::RelationshipTarget { indexed: true, .. })
    )
}

fn target_ops(world: &World, id: ComponentId) -> RelationshipCollectionOps {
    match world
        .components()
        .get_info(id)
        .and_then(|info| info.relationship_accessor())
    {
        Some(&RelationshipAccessor::RelationshipTarget { ops, .. }) => ops,
        _ => unreachable!("relationship accessors are registered in pairs"),
    }
}

/// The entities `entity`'s relationship `id` currently points to.
pub(super) fn current_targets(
    world: &World,
    entity: Entity,
    id: ComponentId,
    access: RelationshipTargetsAccess,
) -> SmallVec<[Entity; 2]> {
    world
        .get_by_id(entity, id)
        // SAFETY: `ptr` points to the component `id`, which `access` was registered for.
        .map(|ptr| unsafe { access.collect(ptr) })
        .unwrap_or_default()
}

/// The targets left after removing `removes` from `targets`, then adding `adds`.
/// A relationship to at most one target ends up pointing to the last added target.
fn edited_targets(
    mut targets: SmallVec<[Entity; 2]>,
    removes: &[Entity],
    adds: &[Entity],
    single: bool,
) -> SmallVec<[Entity; 2]> {
    targets.retain(|target| !removes.contains(target));
    for &added in adds {
        if single {
            targets.clear();
        }
        if !targets.contains(&added) {
            targets.push(added);
        }
    }
    targets
}

/// How the relationship `id` stores its targets, its relationship target, and whether it may point to itself.
fn relationship_info(
    world: &World,
    id: ComponentId,
) -> Option<(RelationshipTargetsAccess, ComponentId, bool)> {
    match world
        .components()
        .get_info(id)
        .and_then(|info| info.relationship_accessor())
    {
        Some(&RelationshipAccessor::Relationship {
            targets,
            relationship_target,
            allow_self_referential,
            ..
        }) => Some((targets, relationship_target, allow_self_referential)),
        _ => None,
    }
}

impl Changeset {
    /// Adds the changes needed to keep every relationship touched by this changeset consistent.
    ///
    /// Inserted relationships pointing to missing entities, or to their own entity when not allowed, are dropped with a warning.
    pub(crate) fn plan_relationships(&mut self, world: &World) {
        self.stage_required_relationships(world);
        let mut plan = self.scratch_mut().plan.take().unwrap_or_default();
        self.gather(world, &mut plan);
        self.stage_plan(world, &mut plan);
        plan.clear();
        self.scratch_mut().plan = Some(plan);
    }

    /// Returns true if `entity` is despawned by this changeset.
    fn despawns(&self, entity: Entity) -> bool {
        matches!(self.scratch().lane.get(entity), Some(SourceWrite::Despawn))
            || self
                .index_of(entity)
                .is_some_and(|index| self.entries[index].despawn)
    }

    /// Returns true if `entity` was just spawned.
    fn spawns(&self, entity: Entity) -> bool {
        matches!(self.scratch().lane.get(entity), Some(SourceWrite::Spawned))
            || self
                .index_of(entity)
                .is_some_and(|index| self.entries[index].spawned)
    }

    /// Returns true if `entity` loses the component `id`, or is despawned.
    fn loses(&self, entity: Entity, id: ComponentId) -> bool {
        match self.scratch().lane.get(entity) {
            Some(SourceWrite::Despawn) => return true,
            Some(SourceWrite::Remove(removed)) if *removed == id => return true,
            _ => {}
        }
        self.index_of(entity).is_some_and(|index| {
            let changes = &self.entries[index];
            changes.despawn || changes.removes.contains(&id)
        })
    }

    /// The targets `entity`'s relationship `id` is given by this changeset, if it writes them.
    pub(super) fn staged_targets(
        &self,
        world: &World,
        entity: Entity,
        id: ComponentId,
        access: RelationshipTargetsAccess,
    ) -> Option<SmallVec<[Entity; 2]>> {
        // SAFETY: the value is the component `id`, which `access` was registered for.
        let read = |value: &PendingValue| unsafe { access.collect(Ptr::new(value.ptr)) };
        let lane = &self.scratch().lane;
        match lane.get(entity) {
            Some(SourceWrite::Insert(value)) if value.id == id => return Some(read(value)),
            Some(SourceWrite::EditTargets {
                id: edited,
                removes,
                adds,
                ..
            }) if *edited == id => {
                let (removes, adds) = lane.edit_entities(removes, adds);
                return Some(edited_targets(
                    current_targets(world, entity, id, access),
                    removes,
                    adds,
                    access.is_single(),
                ));
            }
            _ => {}
        }
        let changes = &self.entries[self.index_of(entity)?];
        let inserted = changes
            .inserts
            .iter()
            .find(|value| value.id == id)
            .map(read);
        let mut edits = changes
            .edits
            .iter()
            .filter(|edit| edit.replaces == Some(id))
            .filter_map(|edit| edit.edges.as_ref())
            .peekable();
        if inserted.is_none() && edits.peek().is_none() {
            return None;
        }
        let mut targets = inserted.unwrap_or_else(|| current_targets(world, entity, id, access));
        for edges in edits {
            targets = edited_targets(targets, &edges.removes, &edges.adds, access.is_single());
        }
        Some(targets)
    }

    /// Returns true if this changeset writes a new value of `entity`'s component `id`.
    pub(super) fn replaces(&self, entity: Entity, id: ComponentId) -> bool {
        match self.scratch().lane.get(entity) {
            Some(SourceWrite::Insert(value)) if value.id == id => return true,
            Some(&SourceWrite::EditTargets { id: edited, .. }) if edited == id => return true,
            _ => {}
        }
        self.index_of(entity).is_some_and(|index| {
            let changes = &self.entries[index];
            changes.inserts.iter().any(|value| value.id == id)
                || changes.edits.iter().any(|edit| edit.replaces == Some(id))
        })
    }

    /// Records, in `plan`, how every relationship this changeset touches changes.
    fn gather(&self, world: &World, plan: &mut Plan) {
        let components = world.components();

        // Despawned entities leave their targets, and their sources lose their relationship.
        let lane_despawns = self
            .scratch()
            .lane
            .iter()
            .filter(|(_, write)| matches!(write, SourceWrite::Despawn))
            .map(|(entity, _)| entity);
        let entry_despawns = self
            .entries
            .iter()
            .filter(|changes| changes.despawn)
            .map(|changes| changes.entity);
        // The last target known to be kept, as despawned entities usually share one.
        let mut kept: Option<Entity> = None;
        for source in lane_despawns.chain(entry_despawns) {
            let location = world.entities().get_spawned(source).unwrap();
            let archetype = &world.archetypes[location.archetype_id];
            if !archetype.has_relationships() {
                continue;
            }
            for &id in archetype.components() {
                match components
                    .get_info(id)
                    .and_then(|info| info.relationship_accessor())
                {
                    Some(&RelationshipAccessor::Relationship {
                        targets,
                        relationship_target,
                        ..
                    }) => {
                        for previous in current_targets(world, source, id, targets) {
                            if kept == Some(previous) || !self.despawns(previous) {
                                kept = Some(previous);
                                plan.remove_source(
                                    world,
                                    source,
                                    id,
                                    relationship_target,
                                    previous,
                                );
                            }
                        }
                    }
                    Some(&RelationshipAccessor::RelationshipTarget {
                        relationship,
                        indexed,
                        ..
                    }) => {
                        world.for_each_source(source, id, &mut |s| {
                            if !self.despawns(s) {
                                plan.detached.push((s, relationship, source));
                            }
                        });
                        if indexed {
                            plan.forgotten.push((source, id));
                        }
                    }
                    None => {}
                }
            }
        }

        // Spawned entities usually share an archetype: find its relationship components once.
        let mut spawned_archetype = None;
        for (source, write) in self.scratch().lane.iter() {
            match *write {
                SourceWrite::Insert(ref value) => {
                    self.gather_written(world, plan, source, value.id, value.ptr, false);
                }
                SourceWrite::EditTargets { id, .. } => {
                    let access = targets_access(world, id);
                    if let Some(targets) = self.staged_targets(world, source, id, access) {
                        self.gather_relationship(world, plan, source, id, &targets, false);
                    }
                }
                SourceWrite::Remove(id) => self.gather_removed(world, plan, source, id),
                SourceWrite::Spawned => {
                    self.gather_spawned(world, plan, source, &mut spawned_archetype);
                }
                SourceWrite::Despawn | SourceWrite::Cancelled => {}
            }
        }

        for changes in self.entries.iter().filter(|changes| !changes.despawn) {
            let source = changes.entity;
            // Relationships and targets being written, and their values.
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
            // Relationships whose targets are edited are gathered once, with their staged targets.
            let edited: SmallVec<[ComponentId; 1]> = changes
                .edits
                .iter()
                .filter(|edit| edit.edges.is_some())
                .filter_map(|edit| edit.replaces)
                .collect();
            for (id, ptr) in written {
                if !edited.contains(&id) {
                    self.gather_written(world, plan, source, id, ptr, changes.spawned);
                }
            }
            for (index, &id) in edited.iter().enumerate() {
                if edited[..index].contains(&id) {
                    continue;
                }
                let access = targets_access(world, id);
                if let Some(targets) = self.staged_targets(world, source, id, access) {
                    self.gather_relationship(world, plan, source, id, &targets, changes.spawned);
                }
            }
            for &id in &changes.removes {
                self.gather_removed(world, plan, source, id);
            }
        }
    }

    /// Gathers the relationships of the spawned entity `source`.
    ///
    /// `spawned_archetype` is the archetype whose relationship components `plan` holds, if any.
    fn gather_spawned(
        &self,
        world: &World,
        plan: &mut Plan,
        source: Entity,
        spawned_archetype: &mut Option<ArchetypeId>,
    ) {
        let components = world.components();
        let archetype = world.entities().get_spawned(source).unwrap().archetype_id;
        if *spawned_archetype != Some(archetype) {
            *spawned_archetype = Some(archetype);
            plan.spawned_relationships.clear();
            plan.spawned_relationships.extend(
                world.archetypes[archetype]
                    .components()
                    .iter()
                    .copied()
                    .filter(|&id| {
                        components
                            .get_info(id)
                            .is_some_and(|info| info.relationship_accessor().is_some())
                    }),
            );
        }
        for index in 0..plan.spawned_relationships.len() {
            let id = plan.spawned_relationships[index];
            let ptr = world.get_by_id(source, id).unwrap();
            let ptr = NonNull::new(ptr.as_ptr().cast_mut()).unwrap();
            self.gather_written(world, plan, source, id, ptr, true);
        }
    }

    /// Gathers a written value of the component `id` on `source`, if it is part of a relationship.
    fn gather_written(
        &self,
        world: &World,
        plan: &mut Plan,
        source: Entity,
        id: ComponentId,
        ptr: NonNull<u8>,
        spawned: bool,
    ) {
        match world
            .components()
            .get_info(id)
            .and_then(|info| info.relationship_accessor())
        {
            Some(&RelationshipAccessor::Relationship { targets, .. }) => {
                // SAFETY: `ptr` holds the component `id`, which `targets` was registered for.
                let targets = unsafe { targets.collect(Ptr::new(ptr)) };
                self.gather_relationship(world, plan, source, id, &targets, spawned);
            }
            // Index-backed targets are markers: inserting one lists no sources.
            Some(&RelationshipAccessor::RelationshipTarget {
                relationship,
                allow_self_referential,
                ops,
                indexed: false,
                ..
            }) => {
                self.gather_inserted_target(
                    world,
                    plan,
                    source,
                    id,
                    // SAFETY: `ptr` holds the component `id`, which `ops` were registered for.
                    unsafe { collect_sources(&ops, Ptr::new(ptr)) },
                    relationship,
                    allow_self_referential,
                    ops,
                    spawned,
                );
            }
            Some(RelationshipAccessor::RelationshipTarget { .. }) | None => {}
        }
    }

    /// Gathers `source`'s relationship `id` now pointing to `targets`: the edges it loses and gains.
    ///
    /// Invalid targets (missing, or `source` itself when not allowed) are dropped with a warning.
    /// A relationship to at most one target is then not changed at all.
    fn gather_relationship(
        &self,
        world: &World,
        plan: &mut Plan,
        source: Entity,
        id: ComponentId,
        targets: &[Entity],
        spawned: bool,
    ) {
        let Some((access, relationship_target, allow_self_referential)) =
            relationship_info(world, id)
        else {
            return;
        };
        // A target listed more than once is kept once.
        let mut unique: SmallVec<[Entity; 2]> = SmallVec::with_capacity(targets.len());
        for &target in targets {
            if !unique.contains(&target) {
                unique.push(target);
            }
        }
        let repeated = unique.len() != targets.len();
        let targets = unique.as_slice();
        let previous = if spawned {
            SmallVec::new()
        } else {
            current_targets(world, source, id, access)
        };
        let mut added: SmallVec<[Entity; 2]> = SmallVec::new();
        let mut valid = targets.len();
        for &target in targets.iter().filter(|target| !previous.contains(target)) {
            let exists =
                plan.last_valid == Some(target) || world.entities().get_spawned(target).is_ok();
            if exists && (allow_self_referential || target != source) {
                plan.last_valid = Some(target);
                added.push(target);
                continue;
            }
            let location = self
                .caller
                .map(|location| format!("{location}: "))
                .unwrap_or_default();
            let name = world.components().get_name(id).unwrap();
            if exists {
                warn!("{location}The {name}({target}) relationship on entity {source} points to itself. It has not been inserted.\nIf this is intended behavior self-referential relations can be enabled with the allow_self_referential attribute: #[relationship(allow_self_referential)]");
            } else {
                warn!("{location}The {name}({target}) relationship on entity {source} relates to an entity that does not exist. It has not been inserted.");
            }
            valid -= 1;
            if !access.is_single() {
                plan.invalid_edges.push((source, id, target));
                continue;
            }
            self.gather_invalid(plan, source, id);
            return;
        }
        // A relationship pointing to nothing is not written.
        if valid == 0 {
            if targets.is_empty() {
                warn!(
                    "{}The {} relationship on entity {source} points to no entity. It has not been inserted.",
                    self.caller.map(|location| format!("{location}: ")).unwrap_or_default(),
                    world.components().get_name(id).unwrap(),
                );
            }
            plan.invalid_edges
                .retain(|&(e, i, _)| !(e == source && i == id));
            self.gather_invalid(plan, source, id);
            return;
        }
        if repeated {
            plan.repeated.push((source, id));
        }
        for &previous in previous
            .iter()
            .filter(|previous| !targets.contains(previous))
        {
            plan.remove_source(world, source, id, relationship_target, previous);
        }
        for target in added {
            plan.delta(world, target, id, relationship_target, true)
                .adds
                .push(source);
        }
    }

    /// Gathers the relationship `id` written to `source` as invalid: it is not written.
    fn gather_invalid(&self, plan: &mut Plan, source: Entity, id: ComponentId) {
        if self.index_of(source).is_none()
            && matches!(
                self.scratch().lane.get(source),
                Some(SourceWrite::Insert(_) | SourceWrite::EditTargets { .. })
            )
        {
            plan.cancelled.push(source);
        } else {
            plan.invalid.push((source, id));
        }
    }

    /// Gathers `source` losing the component `id`, if it is part of a relationship.
    fn gather_removed(&self, world: &World, plan: &mut Plan, source: Entity, id: ComponentId) {
        match world
            .components()
            .get_info(id)
            .and_then(|info| info.relationship_accessor())
        {
            Some(&RelationshipAccessor::Relationship {
                targets,
                relationship_target,
                ..
            }) => {
                for previous in current_targets(world, source, id, targets) {
                    plan.remove_source(world, source, id, relationship_target, previous);
                }
            }
            Some(&RelationshipAccessor::RelationshipTarget {
                relationship,
                indexed,
                ..
            }) => {
                world.for_each_source(source, id, &mut |s| {
                    plan.detached.push((s, relationship, source));
                });
                if indexed {
                    plan.forgotten.push((source, id));
                }
            }
            None => {}
        }
    }

    /// Gathers `target`'s relationship target `id` being inserted, listing `listed`: it sets its sources.
    fn gather_inserted_target(
        &self,
        world: &World,
        plan: &mut Plan,
        target: Entity,
        id: ComponentId,
        mut listed: Vec<Entity>,
        relationship: ComponentId,
        allow_self_referential: bool,
        ops: RelationshipCollectionOps,
        spawned: bool,
    ) {
        let access = targets_access(world, relationship);
        // Each source is listed once; extra entries are rejected below.
        let mut seen = EntityHashSet::default();
        let mut duplicates = Vec::new();
        listed.retain(|&source| {
            seen.insert(source) || {
                duplicates.push(source);
                false
            }
        });
        let existing: Vec<Entity> = match world.get_by_id(target, id) {
            // SAFETY: `ptr` points to the component `id`, which `ops` were registered for.
            Some(ptr) if !spawned => unsafe { collect_sources(&ops, ptr) },
            _ => Vec::new(),
        };
        plan.detached.extend(
            existing
                .iter()
                .filter(|s| !listed.contains(s))
                .map(|&s| (s, relationship, target)),
        );
        let mut attach = Vec::new();
        let mut reject = Vec::new();
        let index = plan.inserted_targets.len();
        for &source in &listed {
            if !existing.contains(&source)
                && !self.gather_listed_source(
                    world,
                    plan,
                    target,
                    id,
                    source,
                    relationship,
                    access,
                    allow_self_referential,
                    &mut attach,
                )
            {
                reject.push(source);
                continue;
            }
            // The source ends up listed here: a target listing it earlier in this operation loses it.
            if let Some(earlier) = plan.claims.insert((source, relationship), index)
                && earlier != index
            {
                let earlier = &mut plan.inserted_targets[earlier].1;
                earlier.attach.retain(|&attached| attached != source);
                earlier.reject.push(source);
            }
        }
        plan.inserted_indices
            .insert((target, id), plan.inserted_targets.len());
        plan.inserted_targets.push((
            (target, id),
            InsertedTarget {
                ops,
                relationship,
                listed,
                attach,
                reject,
                duplicates,
            },
        ));
    }

    /// Gathers `source`, listed by `target`'s inserted relationship target `id` without being one of its sources yet.
    ///
    /// Returns false if it cannot be related.
    fn gather_listed_source(
        &self,
        world: &World,
        plan: &mut Plan,
        target: Entity,
        id: ComponentId,
        source: Entity,
        relationship: ComponentId,
        access: RelationshipTargetsAccess,
        allow_self_referential: bool,
        attach: &mut Vec<Entity>,
    ) -> bool {
        if world.entities().get_spawned(source).is_err() {
            warn!(
                "{}The {} on entity {target} lists entity {source}, which does not exist. It has been dropped.",
                self.caller.map(|location| format!("{location}: ")).unwrap_or_default(),
                world.components().get_name(id).unwrap(),
            );
            return false;
        }
        if !allow_self_referential && source == target {
            return false;
        }
        // A spawned source's relationship was written with it: it is staged, and it had none before.
        let spawned = self.spawns(source);
        let current = current_targets(world, source, relationship, access);
        let (staged, previous) = if spawned {
            (Some(current), SmallVec::new())
        } else {
            (
                self.staged_targets(world, source, relationship, access),
                current,
            )
        };
        let related = match &staged {
            Some(staged) => staged.contains(&target),
            None => previous.contains(&target),
        };
        if related {
            return true;
        }
        // A relationship written in the same operation wins over the target's list.
        if staged.is_some() {
            return false;
        }
        // A relationship to at most one target leaves its previous one.
        if access.is_single() {
            for &previous in &previous {
                plan.remove_source(world, source, relationship, id, previous);
            }
        }
        attach.push(source);
        true
    }

    /// Stages the changes `plan` calls for.
    fn stage_plan(&mut self, world: &World, plan: &mut Plan) {
        // Before anything demotes the lane.
        for entity in plan.cancelled.drain(..) {
            self.scratch_mut().lane.cancel(entity);
        }
        for (entity, id) in plan.invalid.drain(..) {
            self.remove_by_id(entity, id);
            // An invalid insert must leave the entity's existing components untouched,
            // but spawned entities already hold the invalid value, which must be removed.
            let had_component = world.entity(entity).contains_id(id);
            let changes = self.entry(entity);
            changes
                .edits
                .retain(|edit| !(edit.replaces == Some(id) && edit.edges.is_some()));
            if !changes.spawned {
                changes.removes.retain(|removed| *removed != id);
                // A component requiring the relationship must not bring it back.
                if !had_component {
                    changes.suppressed.push(id);
                }
            }
        }
        // Repeats go first, so that dropping an invalid target drops every copy of it.
        for (entity, id) in plan.repeated.drain(..) {
            self.dedup_targets(world, entity, id);
        }
        // Invalid targets of relationships to many entities are dropped once written.
        for (index, &(entity, id, _)) in plan.invalid_edges.iter().enumerate() {
            if plan.invalid_edges[..index]
                .iter()
                .any(|&(e, i, _)| e == entity && i == id)
            {
                continue;
            }
            let invalid: SmallVec<[Entity; 2]> = plan.invalid_edges[index..]
                .iter()
                .filter(|&&(e, i, _)| e == entity && i == id)
                .map(|&(_, _, target)| target)
                .collect();
            self.edit_targets(world, entity, id, &invalid, &[]);
        }
        for (target, id) in plan.forgotten.drain(..) {
            self.edit_index(target, id, crate::relationship::forget_target, &[], &[]);
        }
        for (source, relationship, target) in plan.detached.drain(..) {
            let access = targets_access(world, relationship);
            let still_related =
                current_targets(world, source, relationship, access).contains(&target);
            if still_related
                && !self.replaces(source, relationship)
                && !self.loses(source, relationship)
            {
                self.remove_edge(world, source, relationship, target);
            }
        }
        let mut evicted = Vec::new();
        for delta in &plan.deltas {
            let (target, relationship_target) = (delta.target, delta.relationship_target);
            // Targets that do not exist are skipped by `plan_sources`.
            if self.loses(target, relationship_target) {
                continue;
            }
            // A target whose value is being inserted already lists its sources; merge into it instead.
            if let Some(&index) = (!plan.inserted_indices.is_empty())
                .then(|| plan.inserted_indices.get(&(target, relationship_target)))
                .flatten()
            {
                let inserted = &mut plan.inserted_targets[index].1;
                let mut removes: Vec<Entity> = delta.removes.to_vec();
                removes.append(&mut inserted.reject);
                let remaining = inserted
                    .listed
                    .iter()
                    .filter(|listed| !removes.contains(listed))
                    .count()
                    + delta
                        .adds
                        .iter()
                        .filter(|added| !inserted.listed.contains(added))
                        .count();
                if remaining == 0 {
                    self.remove_by_id(target, relationship_target);
                } else {
                    removes.append(&mut inserted.duplicates);
                    edit_inserted(
                        self,
                        target,
                        relationship_target,
                        delta.ops,
                        removes,
                        delta.adds.to_vec(),
                    );
                }
                continue;
            }
            if delta.indexed {
                crate::relationship::plan_indexed_sources(
                    world,
                    self,
                    target,
                    relationship_target,
                    delta.ops,
                    &delta.removes,
                    &delta.adds,
                );
                continue;
            }
            plan_sources(
                world,
                self,
                target,
                relationship_target,
                delta.ops,
                &delta.removes,
                &delta.adds,
                &mut evicted,
            );
            for source in evicted.drain(..) {
                self.remove_edge(world, source, delta.relationship, target);
            }
        }
        for ((target, relationship_target), inserted) in plan.inserted_targets.drain(..) {
            attach_sources(world, self, target, inserted.relationship, &inserted.attach);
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
                edit_inserted(
                    self,
                    target,
                    relationship_target,
                    inserted.ops,
                    removes,
                    Vec::new(),
                );
            }
        }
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
}
