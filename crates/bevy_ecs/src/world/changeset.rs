//! Accumulate structural changes across many entities, then apply them as one operation.

use alloc::{boxed::Box, vec::Vec};
use bumpalo::Bump;
use core::{alloc::Layout, ptr::NonNull};

use bevy_ptr::OwningPtr;

use crate::{
    archetype::{ArchetypeCreated, ArchetypeId, ARCHETYPE_CREATED},
    bundle::{BundleId, BundleInserter, BundleRemover},
    change_detection::MaybeLocation,
    component::{Component, ComponentId},
    entity::{hash_map::EntityHashMap, Entity, EntityNotSpawnedError},
    event::GlobalTrigger,
    relationship::RelationshipHookMode,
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
    caller: MaybeLocation,
    relationship_hook_mode: RelationshipHookMode,
}

struct EntityChanges {
    entity: Entity,
    inserts: Vec<PendingValue>,
    removes: Vec<ComponentId>,
    edits: Vec<Edit>,
    despawn: bool,
}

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
    /// Components whose value is overwritten or removed, explicitly or not.
    touched: Vec<ComponentId>,
}

impl EntityPlan {
    fn new(&self) -> ArchetypeId {
        self.inserted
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
            caller,
            relationship_hook_mode: RelationshipHookMode::Run,
        }
    }

    /// Sets the [`RelationshipHookMode`] used when triggering lifecycle events.
    pub(crate) fn with_relationship_hook_mode(mut self, mode: RelationshipHookMode) -> Self {
        self.relationship_hook_mode = mode;
        self
    }

    /// Returns true if no changes have been recorded.
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn entry(&mut self, entity: Entity) -> &mut EntityChanges {
        let index = *self.indices.entry(entity).or_insert_with(|| {
            self.entries.push(EntityChanges {
                entity,
                inserts: Vec::new(),
                removes: Vec::new(),
                edits: Vec::new(),
                despawn: false,
            });
            self.entries.len() - 1
        });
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
        changes.removes.retain(|&removed| removed != id);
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

    /// Records despawning `entity`. Discards any other changes recorded for it.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "used by linked despawn in a follow-up")
    )]
    pub(crate) fn despawn(&mut self, entity: Entity) {
        let changes = self.entry(entity);
        changes.despawn = true;
        changes.removes.clear();
        changes.edits.clear();
        for value in changes.inserts.drain(..) {
            value.drop_value();
        }
    }

    /// Applies every recorded change as one operation.
    ///
    /// If any changed entity does not exist, nothing is applied and every pending value is dropped.
    pub(crate) fn apply(mut self, world: &mut World) -> Result<(), EntityNotSpawnedError> {
        world.flush();
        for changes in &self.entries {
            world.entities().get_spawned(changes.entity)?;
        }

        let plans = self.plan(world);
        self.trigger_before(world, &plans);
        let despawned = self.write(world, &plans);
        self.trigger_after(world, &plans);

        world.flush();
        for entity in despawned {
            // A command may have respawned the entity; only free it if it is still empty.
            if let Ok(None) = world.entities.get(entity) {
                world.entity_allocator.free(entity);
            }
        }
        Ok(())
    }

    /// Computes (and creates, if needed) the archetypes every entity moves through.
    fn plan(&self, world: &mut World) -> Vec<EntityPlan> {
        let change_tick = world.change_tick();
        let mut created = Vec::new();
        let mut plans = Vec::with_capacity(self.entries.len());

        for changes in &self.entries {
            // Checked in `apply`.
            let old = world
                .entities()
                .get_spawned(changes.entity)
                .unwrap()
                .archetype_id;
            let mut plan = EntityPlan {
                old,
                removed: None,
                inserted: None,
                touched: changes
                    .inserts
                    .iter()
                    .map(|value| value.id)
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
                let ids: Vec<ComponentId> = changes.inserts.iter().map(|value| value.id).collect();
                let bundle_id =
                    world
                        .bundles
                        .init_dynamic_info(&mut world.storages, &world.components, &ids);
                let from = plan.new();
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
                plan.inserted = Some((bundle_id, archetype));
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

    fn trigger_before(&self, world: &mut World, plans: &[EntityPlan]) {
        let mut discarded: Vec<Vec<ComponentId>> = Vec::with_capacity(plans.len());
        let mut removed: Vec<Vec<ComponentId>> = Vec::with_capacity(plans.len());
        for (changes, plan) in self.entries.iter().zip(plans) {
            let old = &world.archetypes[plan.old];
            if changes.despawn {
                discarded.push(old.components().to_vec());
                removed.push(old.components().to_vec());
                continue;
            }
            let new = &world.archetypes[plan.new()];
            let gone: Vec<ComponentId> = old
                .components()
                .iter()
                .copied()
                .filter(|&id| !new.contains(id))
                .collect();
            let mut replaced = gone.clone();
            replaced.extend(
                plan.touched
                    .iter()
                    .copied()
                    .filter(|&id| old.contains(id) && new.contains(id)),
            );
            discarded.push(replaced);
            removed.push(gone);
        }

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
        for ((changes, plan), ids) in self.entries.iter().zip(plans).zip(&discarded) {
            let new = (!changes.despawn).then(|| &archetypes[plan.new()]);
            // SAFETY: All components come from archetypes in world.
            unsafe {
                deferred.trigger_on_discard(
                    &archetypes[plan.old],
                    new,
                    changes.entity,
                    &mut ids.as_slice(),
                    self.caller,
                    self.relationship_hook_mode,
                );
            }
        }
        for ((changes, plan), ids) in self.entries.iter().zip(plans).zip(&removed) {
            let new = (!changes.despawn).then(|| &archetypes[plan.new()]);
            // SAFETY: All components come from archetypes in world.
            unsafe {
                deferred.trigger_on_remove(
                    &archetypes[plan.old],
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
                    // SAFETY: `location` is the entity's current location in the remover's archetype.
                    unsafe {
                        remover.write(changes.entity, location, BundleRemover::empty_pre_remove);
                    }
                }
            }

            if let Some((bundle_id, _)) = plan.inserted {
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
                // SAFETY:
                // - every pointer holds an owned value of its component, in the bundle's order
                // - ownership moves into the world here; `inserts` is cleared right after
                unsafe {
                    write_dynamic_bundle(
                        &mut inserter,
                        changes.entity,
                        location,
                        changes
                            .inserts
                            .iter()
                            .map(|value| OwningPtr::new(value.ptr)),
                        storage_types.iter().copied(),
                        self.caller,
                    );
                }
                changes.inserts.clear();
                // SAFETY: `bundle_id` was initialized in `plan`.
                *unsafe { world.bundles.get_storages_unchecked(bundle_id) } =
                    core::mem::take(&mut storage_types);
            }

            for edit in changes.edits.drain(..) {
                (edit.run)(world.entity_mut(changes.entity).into());
            }
        }
        despawned
    }

    fn trigger_after(&self, world: &mut World, plans: &[EntityPlan]) {
        let mut added: Vec<Vec<ComponentId>> = Vec::with_capacity(plans.len());
        let mut inserted: Vec<Vec<ComponentId>> = Vec::with_capacity(plans.len());
        for (changes, plan) in self.entries.iter().zip(plans) {
            if changes.despawn {
                added.push(Vec::new());
                inserted.push(Vec::new());
                continue;
            }
            let old = &world.archetypes[plan.old];
            let new = &world.archetypes[plan.new()];
            let new_ids: Vec<ComponentId> = new
                .components()
                .iter()
                .copied()
                .filter(|&id| !old.contains(id))
                .collect();
            let mut written = new_ids.clone();
            written.extend(
                plan.touched
                    .iter()
                    .copied()
                    .filter(|&id| old.contains(id) && new.contains(id)),
            );
            added.push(new_ids);
            inserted.push(written);
        }

        let world = world.as_unsafe_world_cell();
        // Hooks and observers can only access archetypes immutably through `DeferredWorld`.
        let archetypes = world.archetypes();
        // SAFETY: We hold no other references into the world.
        let mut deferred = unsafe { world.into_deferred() };

        for ((changes, plan), ids) in self.entries.iter().zip(plans).zip(&added) {
            if changes.despawn {
                continue;
            }
            // SAFETY: All components come from archetypes in world.
            unsafe {
                deferred.trigger_on_add(
                    Some(&archetypes[plan.old]),
                    &archetypes[plan.new()],
                    changes.entity,
                    ids,
                    self.caller,
                );
            }
        }
        for ((changes, plan), ids) in self.entries.iter().zip(plans).zip(&inserted) {
            if changes.despawn {
                continue;
            }
            // SAFETY: All components come from archetypes in world.
            unsafe {
                deferred.trigger_on_insert(
                    Some(&archetypes[plan.old]),
                    &archetypes[plan.new()],
                    changes.entity,
                    ids,
                    self.caller,
                    self.relationship_hook_mode,
                );
            }
        }
    }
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
                    trigger.old_archetype.map(|a| a.id()),
                    trigger.new_archetype.map(|a| a.id()),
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
}
