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
    watch::<SelfRel>(&mut world, &log);
    (world, log)
}

/// Asserts that no observer saw an inconsistency, and that the world is consistent now.
fn assert_consistent(world: &mut World, log: &Log) {
    world.flush();
    let mut found = core::mem::take(&mut log.lock().unwrap().violations);
    found.extend(current_violations::<ChildOf>(world));
    found.extend(current_violations::<Likes>(world));
    found.extend(current_violations::<OwnedBy>(world));
    found.extend(current_violations::<SelfRel>(world));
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

#[derive(Component, Default)]
#[relationship_target(relationship = Likes)]
struct LikedBy(Vec<Entity>);

/// A one-to-one relationship.
#[derive(Component)]
#[relationship(relationship_target = Owner)]
struct OwnedBy(Entity);

#[derive(Component)]
#[relationship_target(relationship = OwnedBy)]
struct Owner(Entity);

/// A relationship that may point at its own entity.
#[derive(Component)]
#[relationship(relationship_target = SelfTargets, allow_self_referential)]
struct SelfRel(Entity);

#[derive(Component)]
#[relationship_target(relationship = SelfRel)]
struct SelfTargets(Vec<Entity>);

#[derive(Component, Clone)]
struct Marker;

#[test]
fn spawn() {
    let (mut world, log) = watched_world();
    let parent = world.spawn_empty().id();
    world.spawn(ChildOf(parent));
    world.spawn((Marker, ChildOf(parent)));
    assert_consistent(&mut world, &log);
}

#[test]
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
fn remove_target() {
    let (mut world, log) = watched_world();
    let liked = world.spawn_empty().id();
    world.spawn(Likes(liked));
    world.spawn(Likes(liked));
    world.entity_mut(liked).remove::<LikedBy>();
    assert_consistent(&mut world, &log);
}

#[test]
fn despawn_target() {
    let (mut world, log) = watched_world();
    let liked = world.spawn_empty().id();
    let a = world.spawn(Likes(liked)).id();
    world.despawn(liked);
    assert_consistent(&mut world, &log);
    assert!(!world.entity(a).contains::<Likes>());
}

#[test]
fn linked_despawn() {
    let (mut world, log) = watched_world();
    let root = world.spawn_empty().id();
    let child = world.spawn(ChildOf(root)).id();
    let grandchildren = [
        world.spawn(ChildOf(child)).id(),
        world.spawn(ChildOf(child)).id(),
    ];
    let other = world.spawn(ChildOf(root)).id();
    events(&log);
    world.despawn(root);
    assert_consistent(&mut world, &log);
    for entity in [root, child, other].into_iter().chain(grandchildren) {
        assert!(world.get_entity(entity).is_err());
    }
    // Leaves go first, and every target is despawned with its relationship target, as is.
    let despawns: Vec<String> = events(&log)
        .into_iter()
        .filter(|event| event.starts_with("Despawn"))
        .collect();
    assert_eq!(
        despawns,
        vec![
            format!("Despawn ChildOf {}", grandchildren[1]),
            format!("Despawn ChildOf {}", grandchildren[0]),
            format!("Despawn ChildOf {other}"),
            format!("Despawn ChildOf {child}"),
            format!("Despawn Children {child}"),
            format!("Despawn Children {root}"),
        ]
    );
}

#[test]
fn linked_despawn_is_one_operation() {
    let (mut world, log) = watched_world();
    let root = world.spawn_empty().id();
    let [a, b] = [
        world.spawn(ChildOf(root)).id(),
        world.spawn(ChildOf(root)).id(),
    ];
    let liked = world.spawn_empty().id();
    world.entity_mut(b).insert(Likes(liked));
    let fan = world.spawn(Likes(a)).id();
    // Every despawn trigger sees the tree intact.
    let listed = Arc::new(Mutex::new(Vec::new()));
    let seen = listed.clone();
    world.add_observer(move |_: On<Despawn<ChildOf>>, children: Query<&Children>| {
        seen.lock()
            .unwrap()
            .push(children.get(root).map_or(0, |c| c.len()));
    });
    events(&log);
    world.despawn(root);
    assert_consistent(&mut world, &log);
    assert_eq!(*listed.lock().unwrap(), vec![2, 2]);
    assert!(!world.entity(liked).contains::<LikedBy>());
    assert!(!world.entity(fan).contains::<Likes>());
    // Entities outside the operation lose what it takes from them after every despawn trigger.
    let seen = events(&log);
    let last_despawn = seen.iter().rposition(|e| e.starts_with("Despawn")).unwrap();
    for lost in [
        format!("Discard LikedBy {liked}"),
        format!("Discard Likes {fan}"),
    ] {
        assert!(seen.iter().position(|e| *e == lost).unwrap() > last_despawn);
    }

    let parent = world.spawn_empty().id();
    let [c, d] = [
        world.spawn(ChildOf(parent)).id(),
        world.spawn(ChildOf(parent)).id(),
    ];
    let parent_listed = Arc::new(Mutex::new(Vec::new()));
    let seen = parent_listed.clone();
    world.add_observer(move |_: On<Despawn<ChildOf>>, children: Query<&Children>| {
        seen.lock()
            .unwrap()
            .push(children.get(parent).map_or(0, |c| c.len()));
    });
    events(&log);
    world.entity_mut(parent).despawn_children();
    assert_consistent(&mut world, &log);
    assert!(world.get_entity(c).is_err() && world.get_entity(d).is_err());
    assert!(!world.entity(parent).contains::<Children>());
    assert_eq!(*parent_listed.lock().unwrap(), vec![2, 2]);
    let seen = events(&log);
    let last_despawn = seen.iter().rposition(|e| e.starts_with("Despawn")).unwrap();
    let discard = format!("Discard Children {parent}");
    assert!(seen.iter().position(|e| *e == discard).unwrap() > last_despawn);

    // Sources linked to other sources are still despawned before them.
    let liked = world.spawn_empty().id();
    let inner = world.spawn(Likes(liked)).id();
    let outer = world.spawn(Likes(liked)).id();
    world.entity_mut(inner).insert(ChildOf(outer));
    events(&log);
    world.entity_mut(liked).despawn_related::<LikedBy>();
    assert_consistent(&mut world, &log);
    assert!(world.get_entity(inner).is_err() && world.get_entity(outer).is_err());
    let seen = events(&log);
    let position = |event: String| seen.iter().position(|e| *e == event).unwrap();
    assert!(
        position(format!("Despawn ChildOf {inner}"))
            < position(format!("Despawn Children {outer}"))
    );
}

#[test]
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

#[test]
fn related_methods() {
    let (mut world, log) = watched_world();
    let [parent, other, a, b, c, d] = core::array::from_fn(|_| world.spawn_empty().id());
    world.entity_mut(other).add_children(&[d]);
    world.entity_mut(parent).add_children(&[a, b]);
    world.entity_mut(parent).insert_children(0, &[c, d]);
    assert_eq!(&**world.get::<Children>(parent).unwrap(), &[c, d, a, b]);
    world.entity_mut(parent).replace_children(&[b, a]);
    assert_eq!(&**world.get::<Children>(parent).unwrap(), &[b, a]);
    world
        .entity_mut(parent)
        .replace_children_with_difference(&[a], &[b, c], &[c]);
    assert_eq!(&**world.get::<Children>(parent).unwrap(), &[b, c]);
    world.entity_mut(parent).detach_children(&[b]);
    world.entity_mut(parent).detach_all_children();
    world.entity_mut(other).add_children(&[a, b]);
    world.entity_mut(other).despawn_children();
    assert_consistent(&mut world, &log);
    assert!(!world.entity(parent).contains::<Children>());
    assert!(world.get_entity(a).is_err() && world.get_entity(b).is_err());
}

#[test]
fn required_relationships() {
    #[derive(Component)]
    #[require(LikedBy)]
    struct Popular;

    let (mut world, log) = watched_world();
    let popular = world.spawn(Popular).id();
    let fan = world.spawn(Likes(popular)).id();
    assert_consistent(&mut world, &log);
    assert_eq!(world.get::<LikedBy>(popular).unwrap().0, vec![fan]);
}

#[test]
fn invalid_required_relationships_are_never_added() {
    #[derive(Component)]
    #[require(Likes(Entity::PLACEHOLDER))]
    struct Fan;

    let (mut world, log) = watched_world();
    let fan = world.spawn(Fan).id();
    let other_fan = world.spawn_empty().insert(Fan).id();
    assert_consistent(&mut world, &log);
    assert!(events(&log).is_empty());
    assert!(world.entity(fan).contains::<Fan>());
    assert!(!world.entity(fan).contains::<Likes>());
    assert!(!world.entity(other_fan).contains::<Likes>());
}

#[test]
fn linked_despawn_frees_entities() {
    let mut world = World::new();
    for _ in 0..1000 {
        let parent = world.spawn_empty().id();
        world.spawn(ChildOf(parent));
        world.despawn(parent);
    }
    // Freed entities are reused, so indices stay small.
    let last = world.spawn_empty().id();
    assert!(last.index_u32() < 100, "{last} was never reused");
}

#[test]
fn sources_leaving_and_joining_one_target() {
    let (mut world, log) = watched_world();
    let parent = world.spawn_empty().id();
    let child = world.spawn(ChildOf(parent)).id();
    // `child` leaves `parent` as `adopter` joins it, in one operation.
    let adopter = world
        .spawn((
            ChildOf(parent),
            Children::from_collection_risky(vec![child]),
        ))
        .id();
    assert_eq!(&**world.get::<Children>(parent).unwrap(), &[adopter]);

    let owner = world.spawn_empty().id();
    let owned = world.spawn(OwnedBy(owner)).id();
    // `owned` would be evicted from `owner`, but is taken over by `new_owner` instead.
    let new_owner = world.spawn((OwnedBy(owner), Owner(owned))).id();
    assert_consistent(&mut world, &log);
    assert_eq!(world.get::<OwnedBy>(owned).unwrap().0, new_owner);
    assert_eq!(world.get::<Owner>(owner).unwrap().0, new_owner);
}

#[test]
fn self_referential_relationships() {
    let (mut world, log) = watched_world();
    let other = world.spawn_empty().id();
    let entity = world.spawn_empty().id();
    world
        .entity_mut(entity)
        .insert((SelfRel(entity), SelfTargets(vec![other])));
    // An entity pointing at itself stays listed by its own target.
    assert_eq!(
        world.get::<SelfTargets>(entity).unwrap().0,
        vec![other, entity]
    );
    events(&log);
    world.entity_mut(entity).remove::<(SelfRel, SelfTargets)>();
    assert_consistent(&mut world, &log);
    let removed: Vec<String> = events(&log)
        .into_iter()
        .filter(|event| event.contains("SelfTargets"))
        .collect();
    assert_eq!(
        removed,
        vec![
            format!("Discard SelfTargets {entity}"),
            format!("Remove SelfTargets {entity}")
        ]
    );
}
