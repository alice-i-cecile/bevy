//! Checks that every lifecycle observer of a relationship sees both of its sides in sync.

use alloc::{format, string::String, sync::Arc, vec, vec::Vec};
use bevy_platform::sync::Mutex;

use crate::{
    entity::{Entity, EntityCloner},
    hierarchy::{ChildOf, Children},
    lifecycle::{Add, Despawn, Discard, Insert, Remove},
    observer::On,
    prelude::Component,
    relationship::{Relationship, RelationshipTarget},
    system::Query,
    world::World,
};

/// Lifecycle events seen by [`watch`], and any inconsistency seen while handling them.
#[derive(Default)]
struct Watched {
    events: Vec<String>,
    violations: Vec<String>,
}

type Log = Arc<Mutex<Watched>>;

/// Describes every way the relationship `R` is out of sync, or an empty list if it is not.
fn violations<R: Relationship>(
    sources: &Query<(Entity, &R)>,
    targets: &Query<(Entity, &R::RelationshipTarget)>,
) -> Vec<String> {
    let name = core::any::type_name::<R>();
    let mut found = Vec::new();
    for (source, relationship) in sources {
        let target = relationship.get();
        let listed = targets
            .get(target)
            .is_ok_and(|(_, listed)| listed.iter().any(|e| e == source));
        if !listed {
            found.push(format!(
                "{name}: {source} points at {target}, which does not list it"
            ));
        }
    }
    for (target, listed) in targets {
        if listed.is_empty() {
            found.push(format!("{name}: {target} lists no sources"));
        }
        for source in listed.iter() {
            if sources.get(source).map(|(_, r)| r.get()) != Ok(target) {
                found.push(format!(
                    "{name}: {target} lists {source}, which does not point at it"
                ));
            }
        }
    }
    found
}

/// Records every lifecycle event of either side of the relationship `R`, checking the whole relationship as each is observed.
fn watch<R: Relationship>(world: &mut World, log: &Log) {
    macro_rules! observe {
        ($event:ident, $component:ty) => {{
            let log = log.clone();
            world.add_observer(
                move |on: On<$event<$component>>,
                      sources: Query<(Entity, &R)>,
                      targets: Query<(Entity, &R::RelationshipTarget)>| {
                    let mut log = log.lock().unwrap();
                    let name = core::any::type_name::<$component>()
                        .rsplit("::")
                        .next()
                        .unwrap();
                    log.events
                        .push(format!("{} {name} {}", stringify!($event), on.entity));
                    for violation in violations::<R>(&sources, &targets) {
                        log.violations
                            .push(format!("during {} {name}: {violation}", stringify!($event)));
                    }
                },
            );
        }};
    }
    observe!(Add, R);
    observe!(Insert, R);
    observe!(Discard, R);
    observe!(Remove, R);
    observe!(Despawn, R);
    observe!(Add, R::RelationshipTarget);
    observe!(Insert, R::RelationshipTarget);
    observe!(Discard, R::RelationshipTarget);
    observe!(Remove, R::RelationshipTarget);
    observe!(Despawn, R::RelationshipTarget);
}

/// A world watching [`ChildOf`], [`Likes`] and [`OwnedBy`].
fn watched_world() -> (World, Log) {
    let mut world = World::new();
    let log = Log::default();
    watch::<ChildOf>(&mut world, &log);
    watch::<Likes>(&mut world, &log);
    watch::<OwnedBy>(&mut world, &log);
    (world, log)
}

/// Asserts that no observer saw an inconsistency, and that the world is consistent now.
fn assert_consistent(world: &mut World, log: &Log) {
    world.flush();
    let mut found = core::mem::take(&mut log.lock().unwrap().violations);
    found.extend(current_violations::<ChildOf>(world));
    found.extend(current_violations::<Likes>(world));
    found.extend(current_violations::<OwnedBy>(world));
    assert!(found.is_empty(), "{found:#?}");
}

fn current_violations<R: Relationship>(world: &mut World) -> Vec<String> {
    let mut sources = world.query::<(Entity, &R)>();
    let mut targets = world.query::<(Entity, &R::RelationshipTarget)>();
    violations::<R>(&sources.query(world), &targets.query(world))
}

fn events(log: &Log) -> Vec<String> {
    core::mem::take(&mut log.lock().unwrap().events)
}

/// A many-to-one relationship that does not despawn its sources with their target.
#[derive(Component)]
#[relationship(relationship_target = LikedBy)]
struct Likes(Entity);

#[derive(Component)]
#[relationship_target(relationship = Likes)]
struct LikedBy(Vec<Entity>);

/// A one-to-one relationship.
#[derive(Component)]
#[relationship(relationship_target = Owner)]
struct OwnedBy(Entity);

#[derive(Component)]
#[relationship_target(relationship = OwnedBy)]
struct Owner(Entity);

#[derive(Component, Clone)]
struct Marker;

#[test]
#[ignore = "hooks add the source to its target through commands, after observers run"]
fn spawn() {
    let (mut world, log) = watched_world();
    let parent = world.spawn_empty().id();
    world.spawn(ChildOf(parent));
    world.spawn((Marker, ChildOf(parent)));
    assert_consistent(&mut world, &log);
}

#[test]
#[ignore = "hooks add the source to its target through commands, after observers run"]
fn insert_and_reparent() {
    let (mut world, log) = watched_world();
    let [a, b] = core::array::from_fn(|_| world.spawn_empty().id());
    let child = world.spawn_empty().id();
    let sibling = world.spawn(ChildOf(a)).id();
    world.entity_mut(child).insert(ChildOf(a));
    world.entity_mut(child).insert(ChildOf(b));
    // `b` loses its last child.
    world.entity_mut(child).insert((Marker, ChildOf(a)));
    world.entity_mut(sibling).insert(ChildOf(b));
    assert_consistent(&mut world, &log);
}

#[test]
#[ignore = "hooks remove the emptied target through commands, then add it back"]
fn reinserting_the_same_target_changes_nothing_else() {
    let (mut world, log) = watched_world();
    let parent = world.spawn_empty().id();
    let child = world.spawn(ChildOf(parent)).id();
    events(&log);
    world.entity_mut(child).insert(ChildOf(parent));
    assert_consistent(&mut world, &log);
    assert_eq!(
        events(&log),
        vec![
            format!("Discard ChildOf {child}"),
            format!("Insert ChildOf {child}")
        ]
    );
}

#[test]
#[ignore = "hooks remove the emptied target through commands, after observers run"]
fn remove() {
    let (mut world, log) = watched_world();
    let parent = world.spawn_empty().id();
    let a = world.spawn(ChildOf(parent)).id();
    let b = world.spawn(ChildOf(parent)).id();
    world.entity_mut(a).remove::<ChildOf>();
    world
        .entity_mut(b)
        .insert(Marker)
        .remove::<(Marker, ChildOf)>();
    assert_consistent(&mut world, &log);
    assert!(!world.entity(parent).contains::<Children>());
}

#[test]
#[ignore = "hooks remove the emptied target through commands, after observers run"]
fn despawn_source() {
    let (mut world, log) = watched_world();
    let parent = world.spawn_empty().id();
    let a = world.spawn(ChildOf(parent)).id();
    let b = world.spawn(ChildOf(parent)).id();
    world.despawn(a);
    world.despawn(b);
    assert_consistent(&mut world, &log);
}

#[test]
#[ignore = "hooks remove the sources' relationships through commands, after observers run"]
fn remove_target() {
    let (mut world, log) = watched_world();
    let liked = world.spawn_empty().id();
    world.spawn(Likes(liked));
    world.spawn(Likes(liked));
    world.entity_mut(liked).remove::<LikedBy>();
    assert_consistent(&mut world, &log);
}

#[test]
#[ignore = "hooks remove the sources' relationships through commands, after observers run"]
fn despawn_target() {
    let (mut world, log) = watched_world();
    let liked = world.spawn_empty().id();
    let a = world.spawn(Likes(liked)).id();
    world.despawn(liked);
    assert_consistent(&mut world, &log);
    assert!(!world.entity(a).contains::<Likes>());
}

#[test]
#[ignore = "linked sources are despawned through commands, after their target"]
fn linked_despawn() {
    let (mut world, log) = watched_world();
    let root = world.spawn_empty().id();
    let child = world.spawn(ChildOf(root)).id();
    world.spawn(ChildOf(child));
    world.spawn(ChildOf(child));
    world.spawn(ChildOf(root));
    world.despawn(root);
    assert_consistent(&mut world, &log);
    assert_eq!(world.query::<Entity>().iter(&world).count(), 0);
}

#[test]
#[ignore = "inserting a relationship target does not relate the sources it lists"]
fn inserting_a_target_sets_its_sources() {
    let (mut world, log) = watched_world();
    let [liked, other, a, b, c] = core::array::from_fn(|_| world.spawn_empty().id());
    world.entity_mut(a).insert(Likes(liked));
    world.entity_mut(b).insert(Likes(other));
    world.entity_mut(liked).insert(LikedBy(vec![c, b]));
    assert_consistent(&mut world, &log);
    assert_eq!(world.get::<LikedBy>(liked).unwrap().0, vec![c, b]);
    assert!(!world.entity(a).contains::<Likes>());
    assert!(!world.entity(other).contains::<LikedBy>());
}

#[test]
#[ignore = "invalid relationships are added, then removed through commands"]
fn invalid_relationships_are_never_added() {
    let (mut world, log) = watched_world();
    let dead = world.spawn_empty().id();
    world.despawn(dead);
    let a = world.spawn((Marker, ChildOf(dead))).id();
    let b = world.spawn_empty().id();
    world.entity_mut(b).insert(ChildOf(b));
    assert_consistent(&mut world, &log);
    assert!(events(&log).is_empty());
    assert!(world.entity(a).contains::<Marker>());
    assert!(!world.entity(a).contains::<ChildOf>());
    assert!(!world.entity(b).contains::<ChildOf>());
}

#[test]
#[ignore = "hooks evict the previous source through commands, after observers run"]
fn one_to_one_evicts() {
    let (mut world, log) = watched_world();
    let owner = world.spawn_empty().id();
    let a = world.spawn(OwnedBy(owner)).id();
    let b = world.spawn(OwnedBy(owner)).id();
    assert_consistent(&mut world, &log);
    assert!(!world.entity(a).contains::<OwnedBy>());
    assert_eq!(world.get::<Owner>(owner).unwrap().0, b);
}

#[test]
#[ignore = "batches add sources to their targets through commands, after observers run"]
fn batches() {
    let (mut world, log) = watched_world();
    let parent = world.spawn_empty().id();
    world
        .spawn_batch((0..3).map(|_| ChildOf(parent)))
        .for_each(drop);
    let kids: Vec<Entity> = (0..3).map(|_| world.spawn_empty().id()).collect();
    world.insert_batch(kids.iter().map(|&k| (k, ChildOf(parent))));
    assert_consistent(&mut world, &log);
    assert_eq!(world.get::<Children>(parent).unwrap().len(), 6);
}

#[test]
#[ignore = "linked clones are related through hooks, after observers run"]
fn linked_clone() {
    let (mut world, log) = watched_world();
    let root = world.spawn(Marker).id();
    let child = world.spawn((Marker, ChildOf(root))).id();
    world.spawn((Marker, ChildOf(child)));
    let clone = world
        .entity_mut(root)
        .clone_and_spawn_with_opt_out(|builder| {
            builder.linked_cloning(true);
        });
    assert_consistent(&mut world, &log);
    assert_eq!(world.get::<Children>(clone).unwrap().len(), 1);
}

#[test]
#[ignore = "moving a relationship leaves its target listing the original"]
fn move_relationship() {
    let (mut world, log) = watched_world();
    let parent = world.spawn_empty().id();
    let a = world.spawn(ChildOf(parent)).id();
    let b = world.spawn_empty().id();
    EntityCloner::build_opt_out(&mut world)
        .move_components(true)
        .clone_entity(a, b);
    assert_consistent(&mut world, &log);
    assert_eq!(&**world.get::<Children>(parent).unwrap(), &[b]);
}
