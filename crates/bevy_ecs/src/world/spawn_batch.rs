use bevy_ptr::move_as_ptr;

use crate::{
    bundle::{Bundle, BundleSpawner, NoBundleEffect},
    change_detection::MaybeLocation,
    entity::{AllocEntitiesIterator, Entity, EntitySetIterator},
    world::{changeset::Changeset, World},
};
use core::iter::FusedIterator;

/// An iterator that spawns a series of entities and returns the [ID](Entity) of
/// each spawned entity.
///
/// If this iterator is not fully exhausted, any remaining entities will be spawned when this type is dropped.
pub struct SpawnBatchIter<'w, I>
where
    I: Iterator,
    I::Item: Bundle<Effect: NoBundleEffect>,
{
    inner: I,
    spawner: BundleSpawner<'w>,
    allocator: AllocEntitiesIterator<'w>,
    caller: MaybeLocation,
    /// Collects the spawned entities when the bundle contains relationships,
    /// so that their lifecycle events are triggered once every relationship has been updated.
    relationships: Option<Changeset>,
}

impl<'w, I> SpawnBatchIter<'w, I>
where
    I: Iterator,
    I::Item: Bundle<Effect: NoBundleEffect>,
{
    #[inline]
    #[track_caller]
    pub(crate) fn new(world: &'w mut World, iter: I, caller: MaybeLocation) -> Self {
        let change_tick = world.change_tick();

        let (lower, upper) = iter.size_hint();
        let length = upper.unwrap_or(lower);

        let mut spawner = BundleSpawner::new::<I::Item>(world, change_tick);
        spawner.reserve_storage(length);
        let allocator = spawner.allocator().alloc_many(length as u32);

        let relationships = spawner.has_relationships().then(|| {
            let mut changes = Changeset::new(caller);
            changes.reserve(length);
            changes
        });
        Self {
            inner: iter,
            allocator,
            spawner,
            caller,
            relationships,
        }
    }
}

impl<I> Drop for SpawnBatchIter<'_, I>
where
    I: Iterator,
    I::Item: Bundle<Effect: NoBundleEffect>,
{
    fn drop(&mut self) {
        // Iterate through self in order to spawn remaining bundles.
        for _ in &mut *self {}
        // Free all the over allocated entities.
        for e in self.allocator.by_ref() {
            self.spawner.allocator().free(e);
        }
        if let Some(mut changes) = self.relationships.take() {
            // SAFETY: `self.spawner` is not used again.
            let world = unsafe { self.spawner.world_mut() };
            changes.reindex();
            if !changes.plan_spawned_relationships(world) {
                changes.plan_relationships(world);
            }
            // Spawned entities exist, and other entities are only planned if they exist.
            changes.apply(world).expect("planned entities exist");
            return;
        }
        // Apply any commands from those operations.
        // SAFETY: `self.spawner` will be dropped immediately after this call.
        unsafe { self.spawner.flush_commands() };
    }
}

impl<I> Iterator for SpawnBatchIter<'_, I>
where
    I: Iterator,
    I::Item: Bundle<Effect: NoBundleEffect>,
{
    type Item = Entity;

    fn next(&mut self) -> Option<Entity> {
        let bundle = self.inner.next()?;
        move_as_ptr!(bundle);
        if let Some(changes) = &mut self.relationships {
            let entity = self
                .allocator
                .next()
                .unwrap_or_else(|| self.spawner.allocator().alloc());
            // SAFETY:
            // - bundle matches spawner type and we just allocated it
            // - I::Item::Effect: NoBundleEffect
            unsafe {
                self.spawner.write(entity, bundle, self.caller);
            }
            changes.push_spawned(entity);
            return Some(entity);
        }
        Some(if let Some(bulk) = self.allocator.next() {
            // SAFETY:
            // - bundle matches spawner type and we just allocated it
            // - I::Item::Effect: NoBundleEffect
            unsafe {
                self.spawner.spawn_at(bulk, bundle, self.caller);
            }
            bulk
        } else {
            // SAFETY:
            // - bundle matches spawner type
            // - I::Item::Effect: NoBundleEffect
            unsafe { self.spawner.spawn(bundle, self.caller) }
        })
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl<I, T> ExactSizeIterator for SpawnBatchIter<'_, I>
where
    I: ExactSizeIterator<Item = T>,
    T: Bundle<Effect: NoBundleEffect>,
{
    fn len(&self) -> usize {
        self.inner.len()
    }
}

impl<I, T> FusedIterator for SpawnBatchIter<'_, I>
where
    I: FusedIterator<Item = T>,
    T: Bundle<Effect: NoBundleEffect>,
{
}

// SAFETY: Newly spawned entities are unique.
unsafe impl<I: Iterator, T> EntitySetIterator for SpawnBatchIter<'_, I>
where
    I: FusedIterator<Item = T>,
    T: Bundle<Effect: NoBundleEffect>,
{
}

#[cfg(test)]
mod tests {
    use bevy_ecs_macros::Component;

    use super::*;

    #[derive(Clone, Copy, Component)]
    struct ComponentA;

    #[test]
    fn spawn_batch_does_not_leak_entities() {
        let mut world = World::new();
        world.spawn_batch((0u32..50).filter(|&i| i & 1 > 0).map(|_| ComponentA));
        let total_allocated = world.entity_allocator().inner.total_entity_indices();
        world.entity_allocator_mut().inner.flush_freed();
        world.entity_allocator_mut().alloc();
        let reused = world.entity_allocator().inner.total_entity_indices() == total_allocated;
        assert!(reused);
    }
}
