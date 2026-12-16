use bevy_ptr::move_as_ptr;

use crate::{
    bundle::{Bundle, BundleSpawner, NoBundleEffect},
    change_detection::MaybeLocation,
    entity::{AllocEntitiesIterator, Entity, EntitySetIterator},
    world::World,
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
    spawning: Spawning<'w>,
    caller: MaybeLocation,
}

/// How a [`SpawnBatchIter`] spawns its bundles.
enum Spawning<'w> {
    /// Bundles without relationships are spawned together, into storage reserved up front.
    Together {
        spawner: BundleSpawner<'w>,
        allocator: AllocEntitiesIterator<'w>,
    },
    /// Bundles with relationships are spawned one at a time, each keeping both sides of its relationships in sync.
    Relating(&'w mut World),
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
        let bundle_id = world.register_bundle_info::<I::Item>();
        let (lower, upper) = iter.size_hint();
        let length = upper.unwrap_or(lower);

        // SAFETY: `bundle_id` was just registered.
        if unsafe { world.bundles.get_unchecked(bundle_id) }.syncs_relationships() {
            // SAFETY: `bundle_id` was just registered.
            unsafe { BundleSpawner::new_with_id(world, bundle_id, change_tick) }
                .reserve_storage(length);
            return Self {
                inner: iter,
                spawning: Spawning::Relating(world),
                caller,
            };
        }
        // SAFETY: `bundle_id` was just registered.
        let mut spawner = unsafe { BundleSpawner::new_with_id(world, bundle_id, change_tick) };
        spawner.reserve_storage(length);
        let allocator = spawner.allocator().alloc_many(length as u32);

        Self {
            inner: iter,
            spawning: Spawning::Together { spawner, allocator },
            caller,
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
        if let Spawning::Together { spawner, allocator } = &mut self.spawning {
            // Free all the over allocated entities.
            for e in allocator.by_ref() {
                spawner.allocator().free(e);
            }
            // Apply any commands from those operations.
            // SAFETY: `spawner` will be dropped immediately after this call.
            unsafe { spawner.flush_commands() };
        }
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
        Some(match &mut self.spawning {
            Spawning::Relating(world) => world.spawn_with_caller(bundle, self.caller).id(),
            Spawning::Together { spawner, allocator } => {
                if let Some(bulk) = allocator.next() {
                    // SAFETY:
                    // - bundle matches spawner type and we just allocated it
                    // - I::Item::Effect: NoBundleEffect
                    unsafe {
                        spawner.spawn_at(bulk, bundle, self.caller);
                    }
                    bulk
                } else {
                    // SAFETY:
                    // - bundle matches spawner type
                    // - I::Item::Effect: NoBundleEffect
                    unsafe { spawner.spawn(bundle, self.caller) }
                }
            }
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
