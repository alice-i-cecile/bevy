use bevy_ecs::prelude::*;
use criterion::{criterion_group, BatchSize, Criterion};

use crate::world_builder::WorldBuilder;

criterion_group!(
    benches,
    spawn_children,
    insert_batch_children,
    remove_child_of,
    despawn_children_one_by_one,
    despawn_linked_wide,
    despawn_linked_deep,
    despawn_children,
    add_children,
    replace_children,
);

const COUNTS: [u32; 2] = [100, 10_000];

/// Benchmarks `routine` on a world prepared by `setup`, for each of [`COUNTS`].
fn bench<T>(
    criterion: &mut Criterion,
    name: &str,
    mut setup: impl FnMut(&mut World, u32) -> T,
    mut routine: impl FnMut(&mut World, &mut T),
) {
    let mut group = criterion.benchmark_group(format!("relationships_{name}"));
    group.warm_up_time(core::time::Duration::from_millis(500));
    group.measurement_time(core::time::Duration::from_secs(4));
    for count in COUNTS {
        group.bench_function(format!("{count}_children"), |bencher| {
            bencher.iter_batched_ref(
                || {
                    let mut world = WorldBuilder::new()
                        .with_max_expected_entities(count * 2 + 1)
                        .warm_up_entity_allocator()
                        .build();
                    let state = setup(&mut world, count);
                    (world, state)
                },
                |(world, state)| routine(world, state),
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

/// A parent and `count` children, in spawn order.
fn family(world: &mut World, count: u32) -> (Entity, Vec<Entity>) {
    let parent = world.spawn_empty().id();
    let children = (0..count)
        .map(|_| world.spawn(ChildOf(parent)).id())
        .collect();
    (parent, children)
}

fn spawn_children(criterion: &mut Criterion) {
    bench(
        criterion,
        "spawn_children",
        |world, count| (world.spawn_empty().id(), count),
        |world, &mut (parent, count)| {
            for _ in 0..count {
                world.spawn(ChildOf(parent));
            }
        },
    );
}

fn insert_batch_children(criterion: &mut Criterion) {
    bench(
        criterion,
        "insert_batch_children",
        |world, count| {
            let parent = world.spawn_empty().id();
            let children: Vec<Entity> = (0..count).map(|_| world.spawn_empty().id()).collect();
            (parent, children)
        },
        |world, (parent, children)| {
            world.insert_batch(children.iter().map(|&child| (child, ChildOf(*parent))));
            // Includes the work hooks and observers queue as commands.
            world.flush();
        },
    );
}

fn remove_child_of(criterion: &mut Criterion) {
    bench(
        criterion,
        "remove_child_of",
        family,
        |world, (_, children)| {
            for &child in children.iter().rev() {
                world.entity_mut(child).remove::<ChildOf>();
            }
        },
    );
}

fn despawn_children_one_by_one(criterion: &mut Criterion) {
    bench(
        criterion,
        "despawn_children_one_by_one",
        family,
        |world, (_, children)| {
            for &child in children.iter().rev() {
                world.despawn(child);
            }
        },
    );
}

fn despawn_linked_wide(criterion: &mut Criterion) {
    bench(
        criterion,
        "despawn_linked_wide",
        family,
        |world, (parent, _)| {
            world.despawn(*parent);
        },
    );
}

fn despawn_linked_deep(criterion: &mut Criterion) {
    bench(
        criterion,
        "despawn_linked_deep",
        |world, count| {
            let root = world.spawn_empty().id();
            let mut last = root;
            for _ in 0..count {
                last = world.spawn(ChildOf(last)).id();
            }
            root
        },
        |world, root| {
            world.despawn(*root);
        },
    );
}

fn despawn_children(criterion: &mut Criterion) {
    bench(
        criterion,
        "despawn_children",
        family,
        |world, (parent, _)| {
            world.entity_mut(*parent).despawn_children();
        },
    );
}

fn add_children(criterion: &mut Criterion) {
    bench(
        criterion,
        "add_children",
        |world, count| {
            let parent = world.spawn_empty().id();
            let children: Vec<Entity> = (0..count).map(|_| world.spawn_empty().id()).collect();
            (parent, children)
        },
        |world, (parent, children)| {
            world.entity_mut(*parent).add_children(children);
        },
    );
}

fn replace_children(criterion: &mut Criterion) {
    bench(
        criterion,
        "replace_children",
        |world, count| {
            let (parent, old) = family(world, count);
            let new = (0..count).map(|_| world.spawn_empty().id());
            // Keeps every other old child, and adds as many new ones.
            let kept: Vec<Entity> = old.iter().step_by(2).copied().chain(new).collect();
            (parent, kept)
        },
        |world, (parent, kept)| {
            world.entity_mut(*parent).replace_children(kept);
        },
    );
}
