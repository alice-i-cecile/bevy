//! Atomic operations on relationships.

use alloc::format;
use alloc::{boxed::Box, vec::Vec};
use bevy_utils::prelude::DebugName;
use log::warn;
use thiserror::Error;

use crate::{
    change_detection::MaybeLocation,
    entity::{hash_set::EntityHashSet, Entity},
    relationship::{
        holds_many, points_to_one, Relationship, RelationshipSourceCollection, RelationshipTarget,
    },
    world::{changeset::Changeset, World},
};

/// An error returned when a relationship operation cannot be applied.
///
/// Operations validate everything before changing anything, so a failed operation leaves the world unchanged.
#[derive(Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelationshipError {
    /// An entity involved in the operation does not exist.
    #[error("Entity {0} does not exist")]
    MissingEntity(Entity),
    /// The operation would relate an entity to itself, which this relationship does not allow.
    ///
    /// See [`Relationship::ALLOW_SELF_REFERENTIAL`].
    #[error("Entity {0} cannot be related to itself by this relationship")]
    SelfReferential(Entity),
}

type Collection<R> = <<R as Relationship>::RelationshipTarget as RelationshipTarget>::Collection;

/// A change to the sources of one target, planned by [`World::edit_related`].
pub(crate) struct RelatedEdit<'a, R: Relationship> {
    /// Removes every existing source first.
    pub clear: bool,
    /// Sources to stop relating to the target.
    pub remove: &'a [Entity],
    /// Sources to relate to the target, in order.
    pub add: &'a [Entity],
    /// Rearranges the final collection of sources.
    pub arrange: Option<Box<dyn FnOnce(&mut Collection<R>) + 'a>>,
}

impl<'a, R: Relationship> Default for RelatedEdit<'a, R> {
    fn default() -> Self {
        Self {
            clear: false,
            remove: &[],
            add: &[],
            arrange: None,
        }
    }
}

impl World {
    /// Changes which sources relate to `target` through `R`, as a single atomic operation.
    ///
    /// Both sides of every affected relationship are updated before any lifecycle observer or hook runs.
    /// Sources gaining the relationship keep any extra data in an existing `R`, and leave their previous target.
    pub(crate) fn edit_related<R: Relationship>(
        &mut self,
        target: Entity,
        mut edit: RelatedEdit<R>,
        caller: MaybeLocation,
    ) -> Result<(), RelationshipError> {
        self.flush();
        if self.entities().get_spawned(target).is_err() {
            return Err(RelationshipError::MissingEntity(target));
        }
        for &entity in edit.remove.iter().chain(edit.add) {
            if self.entities().get_spawned(entity).is_err() {
                return Err(RelationshipError::MissingEntity(entity));
            }
        }
        if !R::ALLOW_SELF_REFERENTIAL && edit.add.contains(&target) {
            return Err(RelationshipError::SelfReferential(target));
        }

        let relationship = self.register_component::<R>();
        let relates = |world: &World, source: Entity| {
            world
                .get::<R>(source)
                .is_some_and(|r| r.iter_targets().any(|t| t == target))
        };

        // Common case: only adding, or only removing, sources on a target that can hold all of them.
        // Each source is checked on its own side, without looking at the target's whole collection.
        if !edit.clear
            && edit.arrange.is_none()
            && (edit.add.is_empty() || edit.remove.is_empty())
            && holds_many::<R>()
        {
            let mut changes = Changeset::new_in(self, caller);
            let mut seen = EntityHashSet::default();
            for &source in edit.add {
                if (edit.add.len() == 1 || seen.insert(source)) && !relates(self, source) {
                    changes.add_edge(self, source, relationship, target);
                }
            }
            for &source in edit.remove {
                if (edit.remove.len() == 1 || seen.insert(source)) && relates(self, source) {
                    changes.remove_edge(self, source, relationship, target);
                }
            }
            changes.plan_relationships(self);
            // Every entity was validated above, and nothing has run since.
            changes.apply(self).expect("entities were validated");
            return Ok(());
        }

        let existing: Vec<Entity> = self.target_sources::<R::RelationshipTarget>(target);
        let removed: EntityHashSet = edit.remove.iter().copied().collect();

        // Index-backed targets hold any number of sources, in order: nothing is evicted.
        if Collection::<R>::INDEXED {
            let mut order: Vec<Entity> = if edit.clear {
                Vec::new()
            } else {
                existing
                    .as_slice()
                    .iter()
                    .copied()
                    .filter(|e| !removed.contains(e))
                    .collect()
            };
            let mut present: EntityHashSet = order.as_slice().iter().copied().collect();
            for &source in edit.add {
                if present.insert(source) {
                    order.push(source);
                }
            }
            let mut changes = Changeset::new_in(self, caller);
            for &source in &existing {
                if !present.contains(&source) && relates(self, source) {
                    changes.remove_edge(self, source, relationship, target);
                }
            }
            for &source in &order {
                if !relates(self, source) {
                    changes.add_edge(self, source, relationship, target);
                }
            }
            changes.plan_relationships(self);
            // Planning appends new sources: set the requested order afterwards.
            if edit.clear && !order.is_empty() {
                let id = self.register_component::<R::RelationshipTarget>();
                changes.edit_index(target, id, super::index::edit_index, &order, &order);
            }
            // Every entity was validated above, and nothing has run since.
            changes.apply(self).expect("entities were validated");
            return Ok(());
        }

        // Simulate the edit to find the final sources, so collections with limited capacity
        // (like one-to-one relationships) evict exactly as they would if edited directly.
        let mut sources = Collection::<R>::with_capacity(existing.len() + edit.add.len());
        if !edit.clear {
            sources.extend_from_iter(
                existing
                    .as_slice()
                    .iter()
                    .copied()
                    .filter(|e| !removed.contains(e)),
            );
        }
        // Newly added sources, in order.
        let mut present: EntityHashSet = sources.iter().collect();
        let mut added = Vec::new();
        for &source in edit.add {
            if !present.insert(source) {
                continue;
            }
            sources.add(source);
            added.push(source);
        }
        let arranged = edit.arrange.is_some();
        if let Some(arrange) = edit.arrange.take() {
            arrange(&mut sources);
        }
        // Without evictions, every present source is kept.
        let kept: EntityHashSet = if sources.len() == present.len() {
            present
        } else {
            sources.iter().collect()
        };

        let mut changes = Changeset::new_in(self, caller);
        // Existing sources that are no longer related.
        // Only sources still relating to `target` lose their edge: the collection may list sources
        // that were never related to it.
        for &source in &existing {
            if !kept.contains(&source) && relates(self, source) {
                changes.remove_edge(self, source, relationship, target);
            }
        }
        // Added sources gain an edge to `target`, keeping their other data. Evicted ones gain nothing,
        // and a source pointing to at most one entity leaves its previous target.
        let single = points_to_one::<R>();
        for &source in &added {
            if relates(self, source) {
                continue;
            }
            if !kept.contains(&source) {
                if single && self.get::<R>(source).is_some() {
                    changes.remove_relationship(source, relationship);
                }
                continue;
            }
            changes.add_edge(self, source, relationship, target);
        }
        changes.plan_relationships(self);
        // Planning keeps existing sources in place and appends new ones: set the order when it differs,
        // after any edit planning made.
        if (edit.clear || arranged) && !sources.is_empty() {
            changes.edit(target, None, move |mut entity| {
                if let Some(mut relationship_target) = entity.get_mut::<R::RelationshipTarget>() {
                    *relationship_target.collection_mut_risky() = sources;
                }
            });
        }
        // Every entity was validated above, and nothing has run since.
        changes.apply(self).expect("entities were validated");
        Ok(())
    }
}

impl World {
    /// Moves every source of `from` to `to` through the relationship `R`, as a single atomic operation.
    ///
    /// Sources keep any extra data stored in `R`. If `to` already has sources, the moved sources are added after them.
    /// The [`RelationshipTarget`] component of `from` is removed.
    #[track_caller]
    pub fn retarget_related<R: Relationship>(
        &mut self,
        from: Entity,
        to: Entity,
    ) -> Result<(), RelationshipError> {
        self.retarget_related_with::<R>(from, to, None, false, MaybeLocation::caller())
    }

    /// Like [`World::retarget_related`], inserting `value` on `to` if it has no sources yet.
    ///
    /// `value`'s collection is replaced by the moved sources.
    /// If `detach_to` is set and `to` is itself a source of `from`, it loses its relationship instead of failing.
    pub(crate) fn retarget_related_with<R: Relationship>(
        &mut self,
        from: Entity,
        to: Entity,
        value: Option<R::RelationshipTarget>,
        detach_to: bool,
        caller: MaybeLocation,
    ) -> Result<(), RelationshipError> {
        self.flush();
        for entity in [from, to] {
            if self.entities().get_spawned(entity).is_err() {
                return Err(RelationshipError::MissingEntity(entity));
            }
        }
        if from == to {
            return Ok(());
        }
        let mut moving: Vec<Entity> = self.target_sources::<R::RelationshipTarget>(from);
        let to_is_source = !R::ALLOW_SELF_REFERENTIAL && moving.contains(&to);
        if to_is_source {
            if !detach_to {
                return Err(RelationshipError::SelfReferential(to));
            }
            warn!(
                "{}Entity {to} cannot be related to itself by {}. It has lost its relationship to {from} instead.",
                caller.map(|location| format!("{location}: ")).unwrap_or_default(),
                DebugName::type_name::<R>(),
            );
            moving.retain(|&source| source != to);
        }

        // Simulate adding the moved sources, so collections with limited capacity
        // (like one-to-one relationships) evict exactly as they would if edited directly.
        let existing: Vec<Entity> = self.target_sources::<R::RelationshipTarget>(to);
        let mut sources = Collection::<R>::with_capacity(existing.len() + moving.len());
        sources.extend_from_iter(existing.as_slice().iter().copied());
        let mut present: EntityHashSet = existing.as_slice().iter().copied().collect();
        for &source in &moving {
            if present.insert(source) {
                sources.add(source);
            }
        }
        // Index-backed targets hold any number of sources: nothing is evicted.
        let kept: EntityHashSet = if Collection::<R>::INDEXED {
            present.clone()
        } else {
            sources.iter().collect()
        };

        let relationship = self.register_component::<R>();
        let relationship_target = self.register_component::<R::RelationshipTarget>();
        let mut changes = Changeset::new_in(self, caller);
        for &source in &moving {
            if kept.contains(&source) {
                changes.edit_targets(self, source, relationship, &[from], &[to]);
            } else {
                changes.remove_edge(self, source, relationship, from);
            }
        }
        for &source in existing
            .as_slice()
            .iter()
            .filter(|&source| !kept.contains(source))
        {
            changes.remove_edge(self, source, relationship, to);
        }
        if to_is_source {
            changes.remove_edge(self, to, relationship, from);
        }
        changes.remove_relationship(from, relationship_target);
        // A target without sources yet gets the moved value, keeping its other data.
        if !Collection::<R>::INDEXED
            && !self.entity(to).contains::<R::RelationshipTarget>()
            && !sources.is_empty()
        {
            let mut value = value.unwrap_or_else(|| {
                R::RelationshipTarget::from_collection_risky(Collection::<R>::new())
            });
            *value.collection_mut_risky() = sources;
            changes.insert_with_id(self, to, relationship_target, value);
        }
        changes.plan_relationships(self);
        // Both entities were validated above, and nothing has run since.
        changes.apply(self).expect("entities were validated");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::error::Result;
    use alloc::{format, string::String, sync::Arc, vec, vec::Vec};
    use std::sync::Mutex;

    use super::{RelatedEdit, RelationshipError};
    use crate::{
        archetype::{ArchetypeCreated, Archetypes},
        change_detection::MaybeLocation,
        component::Components,
        lifecycle::{Add, Despawn, Discard, Insert, Remove},
        observer::On,
        prelude::*,
    };
    use crate::{
        relationship::{Relationship, RelationshipTarget},
        world::changeset::Changeset,
    };

    type Log = Arc<Mutex<Vec<(Entity, Option<Entity>, bool)>>>;

    /// Records, for each `$event`, whether the child and its parent's `Children` agree.
    macro_rules! consistency_log {
        ($world:expr, $event:ty) => {{
            let log = Log::default();
            let l = log.clone();
            $world.add_observer(
                move |on: On<$event>, child_of: Query<&ChildOf>, children: Query<&Children>| {
                    let child = on.entity;
                    let parent = child_of.get(child).ok().map(ChildOf::parent);
                    let consistent = parent.is_some_and(|parent| {
                        children
                            .get(parent)
                            .is_ok_and(|children| children.contains(&child))
                    });
                    l.lock().unwrap().push((child, parent, consistent));
                },
            );
            log
        }};
    }

    #[test]
    fn insert_observers_see_both_sides() -> Result {
        let mut world = World::new();
        let log = consistency_log!(world, Insert<ChildOf>);
        let parent = world.spawn_empty().id();
        let other = world.spawn_empty().id();
        let a = world.spawn_empty().id();
        let b = world.spawn_empty().id();

        world.entity_mut(parent).add_related::<ChildOf>(&[a, b])?;
        // Reparenting moves `a` out of `parent` in the same operation.
        world.entity_mut(other).add_related::<ChildOf>(&[a])?;

        assert_eq!(
            *log.lock().unwrap(),
            vec![
                (a, Some(parent), true),
                (b, Some(parent), true),
                (a, Some(other), true),
            ]
        );
        assert_eq!(&**world.entity(parent).get::<Children>().unwrap(), &[b]);
        Ok(())
    }

    #[test]
    fn adding_or_removing_alone_edits_each_source() -> Result {
        let mut world = World::new();
        let [parent, other, a, b, c] = core::array::from_fn(|_| world.spawn_empty().id());
        world.entity_mut(other).add_child(c)?;
        world
            .entity_mut(parent)
            .add_related::<ChildOf>(&[a, b, a])?;
        // Already related sources stay in place, untouched; others are appended in order.
        let inserted = Arc::new(Mutex::new(Vec::new()));
        let i = inserted.clone();
        world.add_observer(move |on: On<Insert<ChildOf>>| i.lock().unwrap().push(on.entity));
        world
            .entity_mut(parent)
            .add_related::<ChildOf>(&[c, a, c])?;
        assert_eq!(&**world.get::<Children>(parent).unwrap(), &[a, b, c]);
        assert_eq!(*inserted.lock().unwrap(), vec![c]);
        assert!(!world.entity(other).contains::<Children>());

        // Sources related elsewhere, or listed twice, are left alone.
        world.entity_mut(other).add_child(b)?;
        world
            .entity_mut(parent)
            .remove_related::<ChildOf>(&[a, b, a])?;
        assert_eq!(&**world.get::<Children>(parent).unwrap(), &[c]);
        assert_eq!(world.get::<ChildOf>(b).unwrap().parent(), other);
        assert!(!world.entity(a).contains::<ChildOf>());
        Ok(())
    }

    #[test]
    fn remove_observers_see_the_old_relationship() -> Result {
        let mut world = World::new();
        let log = consistency_log!(world, Remove<ChildOf>);
        let parent = world.spawn_empty().id();
        let a = world.spawn(ChildOf(parent)).id();
        let b = world.spawn(ChildOf(parent)).id();

        world.entity_mut(parent).remove_related::<ChildOf>(&[a])?;
        world.entity_mut(parent).detach_all_related::<ChildOf>();

        assert_eq!(
            *log.lock().unwrap(),
            vec![(a, Some(parent), true), (b, Some(parent), true)]
        );
        assert!(!world.entity(parent).contains::<Children>());
        Ok(())
    }

    #[test]
    fn replace_related_is_one_operation() -> Result {
        let mut world = World::new();
        let inserted = consistency_log!(world, Insert<ChildOf>);
        let removed = consistency_log!(world, Remove<ChildOf>);
        let parent = world.spawn_empty().id();
        let a = world.spawn(ChildOf(parent)).id();
        let b = world.spawn(ChildOf(parent)).id();
        let c = world.spawn_empty().id();
        inserted.lock().unwrap().clear();

        world
            .entity_mut(parent)
            .replace_related::<ChildOf>(&[c, b])?;

        assert_eq!(*removed.lock().unwrap(), vec![(a, Some(parent), true)]);
        assert_eq!(*inserted.lock().unwrap(), vec![(c, Some(parent), true)]);
        assert_eq!(&**world.entity(parent).get::<Children>().unwrap(), &[c, b]);
        Ok(())
    }

    #[test]
    fn one_to_one_evicts_the_previous_source() -> Result {
        #[derive(Component)]
        #[relationship(relationship_target = Owner)]
        struct OwnedBy(Entity);

        #[derive(Component)]
        #[relationship_target(relationship = OwnedBy)]
        struct Owner(Entity);

        let mut world = World::new();
        let owner = world.spawn_empty().id();
        let a = world.spawn(OwnedBy(owner)).id();
        let b = world.spawn_empty().id();
        let c = world.spawn_empty().id();

        world.entity_mut(owner).add_related::<OwnedBy>(&[b, c])?;

        assert!(!world.entity(a).contains::<OwnedBy>());
        assert!(!world.entity(b).contains::<OwnedBy>());
        assert_eq!(world.entity(c).get::<OwnedBy>().unwrap().0, owner);
        assert_eq!(world.entity(owner).get::<Owner>().unwrap().0, c);
        Ok(())
    }

    #[test]
    fn failed_operations_change_nothing() {
        let mut world = World::new();
        let parent = world.spawn_empty().id();
        let a = world.spawn_empty().id();
        let dead = world.spawn_empty().id();
        world.despawn(dead);

        let result = world.edit_related::<ChildOf>(
            parent,
            RelatedEdit {
                add: &[a, dead],
                ..Default::default()
            },
            MaybeLocation::caller(),
        );
        assert_eq!(result, Err(RelationshipError::MissingEntity(dead)));

        let result = world.edit_related::<ChildOf>(
            parent,
            RelatedEdit {
                add: &[a, parent],
                ..Default::default()
            },
            MaybeLocation::caller(),
        );
        assert_eq!(result, Err(RelationshipError::SelfReferential(parent)));

        assert!(!world.entity(a).contains::<ChildOf>());
        assert!(!world.entity(parent).contains::<Children>());
    }

    #[test]
    fn spawned_relationships_are_visible_to_observers() {
        let mut world = World::new();
        let log = consistency_log!(world, Insert<ChildOf>);
        let parent = world.spawn_empty().id();
        let a = world.spawn(ChildOf(parent)).id();
        let b = world.commands().spawn(ChildOf(parent)).id();
        world.flush();

        assert_eq!(
            *log.lock().unwrap(),
            vec![(a, Some(parent), true), (b, Some(parent), true)]
        );
    }

    #[test]
    fn reparenting_by_insert_is_one_operation() {
        let mut world = World::new();
        let inserted = consistency_log!(world, Insert<ChildOf>);
        let discarded = consistency_log!(world, Discard<ChildOf>);
        let parent = world.spawn_empty().id();
        let other = world.spawn_empty().id();
        let child = world.spawn(ChildOf(parent)).id();
        inserted.lock().unwrap().clear();

        world.entity_mut(child).insert(ChildOf(other));

        assert_eq!(
            *discarded.lock().unwrap(),
            vec![(child, Some(parent), true)]
        );
        assert_eq!(*inserted.lock().unwrap(), vec![(child, Some(other), true)]);
        assert!(!world.entity(parent).contains::<Children>());
    }

    #[test]
    fn removing_either_side_is_one_operation() {
        let mut world = World::new();
        let removed = consistency_log!(world, Remove<ChildOf>);
        let parent = world.spawn_empty().id();
        let a = world.spawn(ChildOf(parent)).id();
        let b = world.spawn(ChildOf(parent)).id();
        let c = world.spawn(ChildOf(parent)).id();

        world.entity_mut(a).remove::<ChildOf>();
        assert_eq!(&**world.entity(parent).get::<Children>().unwrap(), &[b, c]);
        world.entity_mut(parent).remove::<Children>();

        assert_eq!(
            *removed.lock().unwrap(),
            vec![
                (a, Some(parent), true),
                (b, Some(parent), true),
                (c, Some(parent), true),
            ]
        );
        assert!(!world.entity(b).contains::<ChildOf>());
        assert!(!world.entity(c).contains::<ChildOf>());
    }

    #[test]
    fn invalid_relationships_are_never_inserted() {
        #[derive(Component)]
        struct Marker;

        let mut world = World::new();
        let added = consistency_log!(world, Add<ChildOf>);
        let removed = consistency_log!(world, Remove<ChildOf>);
        let parent = world.spawn_empty().id();
        let dead = world.spawn_empty().id();
        world.despawn(dead);

        let orphan = world.spawn((Marker, ChildOf(dead))).id();
        let child = world.spawn(ChildOf(parent)).id();
        world.entity_mut(child).insert((Marker, ChildOf(child)));

        assert!(world.entity(orphan).contains::<Marker>());
        assert!(!world.entity(orphan).contains::<ChildOf>());
        // The invalid relationship is dropped; the existing one is kept.
        assert!(world.entity(child).contains::<Marker>());
        assert_eq!(
            world.entity(child).get::<ChildOf>().unwrap().parent(),
            parent
        );
        assert_eq!(*added.lock().unwrap(), vec![(child, Some(parent), true)]);
        assert!(removed.lock().unwrap().is_empty());
    }

    #[test]
    fn spawn_batch_triggers_after_every_relationship() {
        let mut world = World::new();
        let parent = world.spawn_empty().id();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        world.add_observer(move |_: On<Add<ChildOf>>, children: Query<&Children>| {
            s.lock().unwrap().push(children.get(parent).unwrap().len());
        });

        let spawned: Vec<Entity> = world
            .spawn_batch(core::iter::repeat_n(ChildOf(parent), 3))
            .collect();

        assert_eq!(*seen.lock().unwrap(), vec![3, 3, 3]);
        assert_eq!(
            &**world.entity(parent).get::<Children>().unwrap(),
            &spawned[..]
        );
    }

    #[test]
    fn insert_batch_is_one_operation() {
        let mut world = World::new();
        let log = consistency_log!(world, Insert<ChildOf>);
        let parent = world.spawn_empty().id();
        let a = world.spawn_empty().id();
        let b = world.spawn_empty().id();

        world.insert_batch([(a, ChildOf(parent)), (b, ChildOf(parent))]);

        assert_eq!(
            *log.lock().unwrap(),
            vec![(a, Some(parent), true), (b, Some(parent), true)]
        );
    }

    /// Runs `scenario` once with sources batched alongside their targets' changeset, and once with
    /// everything staged in the changeset, asserting that observers and the final world agree.
    fn assert_paths_match<R: Relationship>(scenario: impl Fn(&mut World)) {
        fn related<R: Relationship>(
            relationships: &Query<(Entity, &R)>,
            targets: &Query<(Entity, &R::RelationshipTarget)>,
        ) -> String {
            let mut relationships: Vec<_> = relationships
                .iter()
                .map(|(e, r)| (e, r.iter_targets().collect::<Vec<_>>()))
                .collect();
            relationships.sort();
            let mut targets: Vec<_> = targets
                .iter()
                .map(|(e, t)| (e, t.iter().collect::<Vec<_>>()))
                .collect();
            targets.sort();
            format!("{relationships:?} {targets:?}")
        }
        fn run<R: Relationship>(general: bool, scenario: &impl Fn(&mut World)) -> Vec<String> {
            crate::world::changeset::GENERAL_PATH_ONLY.set(general);
            let mut world = World::new();
            let log = Arc::new(Mutex::new(Vec::new()));
            macro_rules! observe {
                ($event:ident, $component:ty) => {{
                    let l = log.clone();
                    world.add_observer(
                        move |on: On<$event<$component>>,
                              relationships: Query<(Entity, &R)>,
                              targets: Query<(Entity, &R::RelationshipTarget)>| {
                            l.lock().unwrap().push(format!(
                                "{} {} {} {}",
                                stringify!($event),
                                stringify!($component),
                                on.entity,
                                related::<R>(&relationships, &targets),
                            ));
                        },
                    );
                }};
            }
            observe!(Add, R);
            observe!(Insert, R);
            observe!(Discard, R);
            observe!(Remove, R);
            observe!(Add, R::RelationshipTarget);
            observe!(Insert, R::RelationshipTarget);
            observe!(Discard, R::RelationshipTarget);
            observe!(Remove, R::RelationshipTarget);
            let l = log.clone();
            world.add_observer(
                move |on: On<ArchetypeCreated>,
                      archetypes: &Archetypes,
                      components: &Components| {
                    let names: Vec<String> = archetypes[on.event().0]
                        .components()
                        .iter()
                        .map(|&id| format!("{}", components.get_name(id).unwrap()))
                        .collect();
                    l.lock()
                        .unwrap()
                        .push(format!("ArchetypeCreated {names:?}"));
                },
            );
            scenario(&mut world);
            crate::world::changeset::GENERAL_PATH_ONLY.set(false);
            let mut log = core::mem::take(&mut *log.lock().unwrap());
            let mut relationships = world.query::<(Entity, &R)>();
            let mut targets = world.query::<(Entity, &R::RelationshipTarget)>();
            let relationships = relationships.query(&world);
            let targets = targets.query(&world);
            log.push(related::<R>(&relationships, &targets));
            // Change detection agrees too.
            let mut ticks: Vec<String> = world
                .query::<(Entity, Ref<R>)>()
                .iter(&world)
                .map(|(e, r)| {
                    format!(
                        "{e} {:?} {:?} {:?}",
                        r.added(),
                        r.last_changed(),
                        r.changed_by()
                    )
                })
                .collect();
            ticks.sort();
            log.extend(ticks);
            log
        }
        assert_eq!(run::<R>(false, &scenario), run::<R>(true, &scenario));
    }

    #[test]
    fn batched_sources_match_the_general_path() {
        fn family(world: &mut World) -> (Entity, Entity, Vec<Entity>, Vec<Entity>) {
            let p1 = world.spawn_empty().id();
            let p2 = world.spawn_empty().id();
            let kids = (0..3).map(|_| world.spawn(ChildOf(p1)).id()).collect();
            let fresh = (0..2).map(|_| world.spawn_empty().id()).collect();
            (p1, p2, kids, fresh)
        }
        #[derive(Component)]
        struct Marker;

        let scenarios: [fn(&mut World); 13] = [
            |world| {
                let (_, p2, _, fresh) = family(world);
                world.entity_mut(p2).add_related::<ChildOf>(&fresh).unwrap();
            },
            |world| {
                let (_, p2, kids, fresh) = family(world);
                let sources = [kids[1], fresh[0], kids[1], kids[0]];
                world
                    .entity_mut(p2)
                    .add_related::<ChildOf>(&sources)
                    .unwrap();
            },
            |world| {
                let (_, p2, kids, _) = family(world);
                world.entity_mut(p2).add_related::<ChildOf>(&kids).unwrap();
            },
            |world| {
                let (p1, _, kids, fresh) = family(world);
                let sources = [kids[2], fresh[1], kids[0]];
                world
                    .entity_mut(p1)
                    .replace_related::<ChildOf>(&sources)
                    .unwrap();
            },
            |world| {
                let (p1, p2, kids, fresh) = family(world);
                world.entity_mut(p2).add_related::<ChildOf>(&fresh).unwrap();
                world
                    .entity_mut(p2)
                    .insert_related::<ChildOf>(1, &kids[1..])
                    .unwrap();
                world
                    .entity_mut(p1)
                    .remove_related::<ChildOf>(&kids[..1])
                    .unwrap();
            },
            |world| {
                let (p1, _, _, _) = family(world);
                world.entity_mut(p1).detach_all_related::<ChildOf>();
            },
            |world| {
                // `kids[0]` is a source and the previous target of a source.
                let (p1, p2, kids, fresh) = family(world);
                world
                    .entity_mut(kids[0])
                    .add_related::<ChildOf>(&fresh)
                    .unwrap();
                world
                    .entity_mut(p2)
                    .add_related::<ChildOf>(&[kids[0], fresh[0]])
                    .unwrap();
                world.entity_mut(p1).add_related::<ChildOf>(&[p2]).unwrap();
            },
            |world| {
                let (p1, p2, kids, fresh) = family(world);
                let gone = world.spawn_empty().id();
                world.despawn(gone);
                let batch = [
                    (kids[0], p2),
                    (kids[1], p2),
                    (fresh[0], p2),
                    (kids[2], gone),
                ];
                world.insert_batch(batch.map(|(e, p)| (e, ChildOf(p))));
                world.insert_batch_if_new([(kids[0], ChildOf(p1)), (fresh[1], ChildOf(p1))]);
            },
            |world| {
                let (p1, p2, kids, _) = family(world);
                world.insert_batch(kids.iter().map(|&kid| (kid, ChildOf(p2))));
                world.insert_batch([(kids[0], ChildOf(p1)), (p1, ChildOf(p2))]);
            },
            |world| {
                // New archetypes on both sides.
                let [p1, p2] = core::array::from_fn(|_| world.spawn_empty().id());
                let a = world.spawn(Marker).id();
                let b = world.spawn((Marker, Name::new("b"))).id();
                world.insert_batch([(a, ChildOf(p1))]);
                world.entity_mut(p2).add_related::<ChildOf>(&[b]).unwrap();
            },
            |world| {
                // A source listed before it existed, never related.
                let t = world.spawn_empty().id();
                let s = world.entity_allocator().alloc();
                world
                    .entity_mut(t)
                    .insert(Children::from_collection_risky(vec![s]));
                world.spawn_empty_at(s).unwrap();
                world.entity_mut(t).detach_all_related::<ChildOf>();
            },
            |world| {
                // A source listed before it existed, then related elsewhere.
                let [t, u] = core::array::from_fn(|_| world.spawn_empty().id());
                let kid = world.spawn(ChildOf(t)).id();
                let s = world.entity_allocator().alloc();
                world
                    .entity_mut(t)
                    .insert(Children::from_collection_risky(vec![kid, s]));
                world.spawn_empty_at(s).unwrap();
                world.entity_mut(s).insert(ChildOf(u));
                world.entity_mut(t).detach_all_related::<ChildOf>();
                assert_eq!(world.get::<ChildOf>(s).map(ChildOf::parent), Some(u));
            },
            |world| {
                let (p1, p2, kids, fresh) = family(world);
                let gone = world.spawn_empty().id();
                world.despawn(gone);
                world.insert_batch([(kids[0], ChildOf(kids[0])), (fresh[0], ChildOf(p2))]);
                let missing = world
                    .try_insert_batch([
                        (gone, ChildOf(p2)),
                        (kids[1], ChildOf(p2)),
                        (fresh[1], ChildOf(p1)),
                    ])
                    .unwrap_err();
                assert_eq!(missing.entities, vec![gone]);
            },
        ];
        for scenario in scenarios {
            assert_paths_match::<ChildOf>(scenario);
        }

        #[derive(Component)]
        #[relationship(relationship_target = Owner)]
        struct OwnedBy(Entity);

        #[derive(Component)]
        #[relationship_target(relationship = OwnedBy)]
        struct Owner(Entity);

        assert_paths_match::<OwnedBy>(|world| {
            let [o1, o2, a, b, c] = core::array::from_fn(|_| world.spawn_empty().id());
            world
                .entity_mut(o1)
                .add_related::<OwnedBy>(&[a, b])
                .unwrap();
            world.entity_mut(c).insert(OwnedBy(o2));
            world.entity_mut(o2).add_related::<OwnedBy>(&[b]).unwrap();
            world.insert_batch([(a, OwnedBy(o2)), (c, OwnedBy(o1))]);
        });
        assert_paths_match::<OwnedBy>(|world| {
            // `a` is listed again, then evicted by `b`: it must only be removed once.
            let [owner, a, b] = core::array::from_fn(|_| world.spawn_empty().id());
            let bystanders: Vec<Entity> =
                (0..4).map(|_| world.spawn(OwnedBy(owner)).id()).collect();
            world
                .entity_mut(owner)
                .add_related::<OwnedBy>(&[a])
                .unwrap();
            world
                .entity_mut(owner)
                .replace_related::<OwnedBy>(&[a, b])
                .unwrap();
            for bystander in bystanders {
                assert!(world.get_entity(bystander).is_ok());
            }
        });
    }

    #[test]
    fn insert_batch_reparenting_empties_the_old_target() {
        let mut world = World::new();
        let p1 = world.spawn_empty().id();
        let p2 = world.spawn_empty().id();
        let kids: Vec<Entity> = (0..3).map(|_| world.spawn(ChildOf(p1)).id()).collect();
        let discarded = consistency_log!(world, Discard<ChildOf>);
        let inserted = consistency_log!(world, Insert<ChildOf>);

        world.insert_batch(kids.iter().map(|&kid| (kid, ChildOf(p2))));

        assert!(!world.entity(p1).contains::<Children>());
        assert_eq!(&**world.entity(p2).get::<Children>().unwrap(), &kids[..]);
        let expected = |parent| {
            kids.iter()
                .map(|&kid| (kid, Some(parent), true))
                .collect::<Vec<_>>()
        };
        assert_eq!(*discarded.lock().unwrap(), expected(p1));
        assert_eq!(*inserted.lock().unwrap(), expected(p2));
    }

    #[test]
    fn insert_batch_falls_back_for_entangled_batches() {
        let mut world = World::new();
        let p1 = world.spawn_empty().id();
        let p2 = world.spawn_empty().id();
        let a = world.spawn_empty().id();
        let b = world.spawn_empty().id();

        // `a` twice: the last relationship wins.
        world.insert_batch([(a, ChildOf(p1)), (a, ChildOf(p2))]);
        assert_eq!(world.entity(a).get::<ChildOf>().unwrap().parent(), p2);
        assert!(!world.entity(p1).contains::<Children>());

        // A source that is also a target.
        world.insert_batch([(b, ChildOf(a)), (a, ChildOf(p1))]);
        assert_eq!(&**world.entity(a).get::<Children>().unwrap(), &[b]);
        assert_eq!(&**world.entity(p1).get::<Children>().unwrap(), &[a]);
        assert!(!world.entity(p2).contains::<Children>());
    }

    #[test]
    fn despawning_either_side_updates_the_other() {
        let mut world = World::new();
        let removed = consistency_log!(world, Remove<ChildOf>);
        let parent = world.spawn_empty().id();
        let a = world.spawn(ChildOf(parent)).id();
        let b = world.spawn(ChildOf(parent)).id();

        world.despawn(a);

        assert_eq!(*removed.lock().unwrap(), vec![(a, Some(parent), true)]);
        assert_eq!(&**world.entity(parent).get::<Children>().unwrap(), &[b]);
    }

    #[test]
    fn take_updates_the_target() {
        let mut world = World::new();
        let parent = world.spawn_empty().id();
        let child = world.spawn(ChildOf(parent)).id();

        let taken = world.entity_mut(child).take::<ChildOf>();

        assert_eq!(taken.map(|c| c.parent()), Some(parent));
        assert!(!world.entity(parent).contains::<Children>());
    }

    #[test]
    fn linked_despawn_observers_see_the_whole_tree() {
        let mut world = World::new();
        let log = consistency_log!(world, Despawn<ChildOf>);
        let before = world.entities().count_spawned();
        let root = world.spawn_empty().id();
        let parent = world.spawn(ChildOf(root)).id();
        let a = world.spawn(ChildOf(parent)).id();
        let b = world.spawn(ChildOf(parent)).id();

        world.despawn(root);

        // Parents first, and every child still sees its parent's `Children`.
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                (parent, Some(root), true),
                (a, Some(parent), true),
                (b, Some(parent), true),
            ]
        );
        for entity in [root, parent, a, b] {
            assert!(world.get_entity(entity).is_err());
        }
        assert_eq!(world.entities().count_spawned(), before);
    }

    #[test]
    fn linked_despawn_cleans_up_relationships_from_outside() {
        #[derive(Component)]
        #[relationship(relationship_target = LikedBy)]
        struct Likes(Entity);

        #[derive(Component)]
        #[relationship_target(relationship = Likes)]
        struct LikedBy(Vec<Entity>);

        let mut world = World::new();
        let root = world.spawn_empty().id();
        let child = world.spawn(ChildOf(root)).id();
        let fan = world.spawn(Likes(child)).id();
        let other_parent = world.spawn_empty().id();
        // The child also likes something outside the tree.
        world.entity_mut(child).insert(Likes(other_parent));

        world.despawn(root);

        assert!(!world.entity(fan).contains::<Likes>());
        assert!(!world.entity(other_parent).contains::<LikedBy>());
    }

    #[test]
    fn despawn_related_is_one_operation() {
        let mut world = World::new();
        let parent = world.spawn_empty().id();
        let a = world.spawn(ChildOf(parent)).id();
        let b = world.spawn(ChildOf(parent)).id();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        world.add_observer(
            move |on: On<Despawn<ChildOf>>, children: Query<&Children>| {
                s.lock()
                    .unwrap()
                    .push((on.entity, children.get(parent).unwrap().len()));
            },
        );

        world.entity_mut(parent).despawn_related::<Children>();

        assert_eq!(*seen.lock().unwrap(), vec![(a, 2), (b, 2)]);
        assert!(!world.entity(parent).contains::<Children>());
    }

    #[test]
    fn required_relationships_are_kept_in_sync() {
        #[derive(Component)]
        #[require(ChildOf(Entity::PLACEHOLDER))]
        struct Orphan;

        #[derive(Component)]
        struct Adopted;

        let mut world = World::new();
        let e = world.spawn(Orphan).id();
        // The required relationship points to a missing entity, so it is not inserted.
        assert!(!world.entity(e).contains::<ChildOf>());

        let parent = world.spawn_empty().id();
        world.register_required_components_with::<Adopted, ChildOf>(move || ChildOf(parent));
        let a = world.spawn(Adopted).id();
        assert_eq!(&**world.entity(parent).get::<Children>().unwrap(), &[a]);
    }

    #[test]
    fn take_drops_other_removed_components() {
        #[derive(Component)]
        #[relationship(relationship_target = LikedBy, allow_self_referential)]
        struct Likes(Entity);

        #[derive(Component)]
        #[relationship_target(relationship = Likes)]
        struct LikedBy(Vec<Entity>);

        let mut world = World::new();
        let e = world.spawn_empty().id();
        world.entity_mut(e).insert(Likes(e));

        // Taking the target detaches its only source, which is the entity itself.
        let taken = world.entity_mut(e).take::<LikedBy>().unwrap();
        assert_eq!(taken.0, vec![e]);
        assert!(!world.entity(e).contains::<Likes>());
    }

    #[test]
    fn one_to_one_target_evicts_within_a_batch() {
        #[derive(Component)]
        #[relationship(relationship_target = Owner)]
        struct OwnedBy(Entity);

        #[derive(Component)]
        #[relationship_target(relationship = OwnedBy)]
        struct Owner(Entity);

        let mut world = World::new();
        let owner = world.spawn_empty().id();
        let a = world.spawn_empty().id();
        let b = world.spawn_empty().id();
        world.insert_batch([(a, OwnedBy(owner)), (b, OwnedBy(owner))]);

        assert!(!world.entity(a).contains::<OwnedBy>());
        assert_eq!(world.entity(owner).get::<Owner>().unwrap().0, b);
    }

    #[test]
    fn relationships_cannot_be_modified_in_place() {
        let mut world = World::new();
        let parent = world.spawn_empty().id();
        let other = world.spawn_empty().id();
        let child = world.spawn(ChildOf(parent)).id();

        let modified = world
            .entity_mut(child)
            .modify_component(|child_of: &mut ChildOf| *child_of = ChildOf(other));

        assert!(modified.is_none());
        assert_eq!(
            world.entity(child).get::<ChildOf>().unwrap().parent(),
            parent
        );
        assert_eq!(&**world.entity(parent).get::<Children>().unwrap(), &[child]);
    }

    #[test]
    fn inserting_a_target_sets_its_sources() {
        #[derive(Component)]
        #[relationship(relationship_target = LikedBy)]
        struct Likes(Entity);

        #[derive(Component)]
        #[relationship_target(relationship = Likes)]
        struct LikedBy(Vec<Entity>);

        let mut world = World::new();
        let target = world.spawn_empty().id();
        let other = world.spawn_empty().id();
        let kept = world.spawn(Likes(target)).id();
        let dropped = world.spawn(Likes(target)).id();
        let moved = world.spawn(Likes(other)).id();
        let fresh = world.spawn_empty().id();

        world
            .entity_mut(target)
            .insert(LikedBy(vec![fresh, moved, kept]));

        assert_eq!(
            world.entity(target).get::<LikedBy>().unwrap().0,
            vec![fresh, moved, kept]
        );
        assert!(!world.entity(dropped).contains::<Likes>());
        for source in [fresh, moved, kept] {
            assert_eq!(world.entity(source).get::<Likes>().unwrap().0, target);
        }
        assert!(!world.entity(other).contains::<LikedBy>());
    }

    #[test]
    fn inserting_a_target_merges_with_inserted_relationships() {
        let mut world = World::new();
        let parent = world.spawn_empty().id();
        let a = world.spawn_empty().id();
        let b = world.spawn_empty().id();

        world.insert_batch([(b, ChildOf(parent)), (a, ChildOf(parent))]);
        // A new source and the reordered target, in one operation.
        let mut changes = Changeset::new(MaybeLocation::caller());
        let c = world.spawn_empty().id();
        changes.insert(&mut world, c, ChildOf(parent));
        changes.insert(
            &mut world,
            parent,
            Children::from_collection_risky(vec![a, b]),
        );
        changes.plan_relationships(&world);
        changes.apply(&mut world).unwrap();

        assert_eq!(
            &**world.entity(parent).get::<Children>().unwrap(),
            &[a, b, c]
        );
        assert_eq!(world.entity(b).get::<ChildOf>().unwrap().parent(), parent);
    }

    #[test]
    fn retarget_related_keeps_data_and_is_one_operation() {
        #[derive(Component)]
        #[relationship(relationship_target = Targeted)]
        struct Targets {
            #[relationship]
            target: Entity,
            data: u8,
        }

        #[derive(Component)]
        #[relationship_target(relationship = Targets)]
        struct Targeted(Vec<Entity>);

        let mut world = World::new();
        let from = world.spawn_empty().id();
        let to = world.spawn_empty().id();
        let existing = world
            .spawn(Targets {
                target: to,
                data: 0,
            })
            .id();
        let a = world
            .spawn(Targets {
                target: from,
                data: 1,
            })
            .id();
        let b = world
            .spawn(Targets {
                target: from,
                data: 2,
            })
            .id();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        world.add_observer(
            move |on: On<Insert<Targets>>, targets: Query<&Targets>, targeted: Query<&Targeted>| {
                let target = targets.get(on.entity).unwrap().target;
                let listed = targeted.get(target).is_ok_and(|t| t.0.contains(&on.entity));
                s.lock().unwrap().push((on.entity, listed));
            },
        );

        world.retarget_related::<Targets>(from, to).unwrap();

        assert_eq!(*seen.lock().unwrap(), vec![(a, true), (b, true)]);
        assert_eq!(
            world.entity(to).get::<Targeted>().unwrap().0,
            vec![existing, a, b]
        );
        assert!(!world.entity(from).contains::<Targeted>());
        assert_eq!(world.entity(a).get::<Targets>().unwrap().data, 1);
        assert_eq!(world.entity(b).get::<Targets>().unwrap().data, 2);
    }

    #[test]
    fn moving_a_linked_relationship_keeps_both_sides_in_sync() {
        let mut world = World::new();
        let parent = world.spawn_empty().id();
        let a = world.spawn(ChildOf(parent)).id();
        let b = world.spawn_empty().id();

        world.entity_mut(a).move_components::<ChildOf>(b);

        assert!(!world.entity(a).contains::<ChildOf>());
        assert_eq!(world.entity(b).get::<ChildOf>().unwrap().parent(), parent);
        assert_eq!(&**world.entity(parent).get::<Children>().unwrap(), &[b]);
    }

    // Cloneable, so the entity cloner can move them.
    #[derive(Component, Clone)]
    #[relationship(relationship_target = Owned)]
    struct OwnedBy(Entity);

    #[derive(Component, Clone)]
    #[relationship_target(relationship = OwnedBy)]
    struct Owned(Entity);

    #[test]
    fn retargeting_onto_a_one_to_one_target_evicts() {
        let mut world = World::new();
        let from = world.spawn_empty().id();
        let to = world.spawn_empty().id();
        let a = world.spawn(OwnedBy(from)).id();
        let b = world.spawn(OwnedBy(to)).id();

        world.retarget_related::<OwnedBy>(from, to).unwrap();
        assert_eq!(world.entity(to).get::<Owned>().unwrap().0, a);
        assert!(!world.entity(b).contains::<OwnedBy>());

        // The same through the cloner.
        let other = world.spawn_empty().id();
        let c = world.spawn(OwnedBy(other)).id();
        world.entity_mut(to).move_components::<Owned>(other);
        assert_eq!(world.entity(other).get::<Owned>().unwrap().0, a);
        assert!(!world.entity(c).contains::<OwnedBy>());
        assert_eq!(world.entity(a).get::<OwnedBy>().unwrap().0, other);
    }

    #[test]
    fn inserted_relationships_win_over_inserted_targets() {
        #[derive(Component)]
        #[relationship(relationship_target = LikedBy)]
        struct Likes(Entity);

        #[derive(Component)]
        #[relationship_target(relationship = Likes)]
        struct LikedBy(Vec<Entity>);

        let mut world = World::new();
        let x = world.spawn_empty().id();
        let a = world.spawn_empty().id();
        let b = world.spawn_empty().id();
        world.insert_batch([
            (a, (Likes(x), LikedBy(vec![b]))),
            (b, (Likes(x), LikedBy(vec![]))),
        ]);

        assert_eq!(world.entity(b).get::<Likes>().unwrap().0, x);
        assert!(
            !world.entity(a).contains::<LikedBy>()
                || world.entity(a).get::<LikedBy>().unwrap().0.is_empty()
        );
        assert_eq!(world.entity(x).get::<LikedBy>().unwrap().0, vec![a, b]);
    }

    /// Asserts that every [`ChildOf`] is listed by its parent's [`Children`], and every listed child points back.
    fn assert_hierarchy_consistent(world: &mut World) {
        let pairs: Vec<(Entity, Entity)> = world
            .query::<(Entity, &ChildOf)>()
            .iter(world)
            .map(|(child, child_of)| (child, child_of.parent()))
            .collect();
        for (child, parent) in pairs {
            let listed = world
                .get::<Children>(parent)
                .is_some_and(|children| children.contains(&child));
            assert!(listed, "{child} points at {parent}, which does not list it");
        }
        let lists: Vec<(Entity, Vec<Entity>)> = world
            .query::<(Entity, &Children)>()
            .iter(world)
            .map(|(parent, children)| (parent, children.to_vec()))
            .collect();
        for (parent, children) in lists {
            for child in children {
                assert_eq!(
                    world.get::<ChildOf>(child).map(ChildOf::parent),
                    Some(parent),
                    "{parent} lists {child}, which does not point at it"
                );
            }
        }
    }

    #[test]
    fn arranged_edits_keep_their_order() -> Result {
        let mut world = World::new();
        let [p, k, x, y] = core::array::from_fn(|_| world.spawn_empty().id());
        world.entity_mut(p).add_child(k)?;
        world.entity_mut(p).insert_related::<ChildOf>(0, &[x, y])?;
        assert_eq!(&**world.entity(p).get::<Children>().unwrap(), &[x, y, k]);

        let q = world.spawn_empty().id();
        world.entity_mut(q).add_child(k)?;
        world.entity_mut(q).replace_related::<ChildOf>(&[x, k, y])?;
        assert_eq!(&**world.entity(q).get::<Children>().unwrap(), &[x, k, y]);
        assert_hierarchy_consistent(&mut world);
        Ok(())
    }

    #[test]
    fn relationships_with_required_components_keep_their_order() -> Result {
        #[derive(Component, Default)]
        struct Tag;

        #[derive(Component)]
        #[relationship(relationship_target = LikedBy)]
        #[require(Tag)]
        struct Likes(Entity);

        #[derive(Component)]
        #[relationship_target(relationship = Likes)]
        struct LikedBy(Vec<Entity>);

        let mut world = World::new();
        let [t, u, a, b] = core::array::from_fn(|_| world.spawn_empty().id());
        world.entity_mut(b).insert(Likes(u));
        world.entity_mut(t).add_related::<Likes>(&[a, b])?;
        assert_eq!(world.entity(t).get::<LikedBy>().unwrap().0, vec![a, b]);
        Ok(())
    }

    #[test]
    fn the_last_inserted_target_listing_a_source_wins() {
        let mut world = World::new();
        let p = world.spawn_empty().id();
        let kids: Vec<Entity> = (0..3).map(|_| world.spawn(ChildOf(p)).id()).collect();
        let targets: Vec<Entity> = world
            .spawn_batch([
                Children::from_collection_risky(vec![kids[0]]),
                Children::from_collection_risky(vec![kids[0], kids[1]]),
            ])
            .collect();

        assert_eq!(world.get::<ChildOf>(kids[0]).unwrap().parent(), targets[1]);
        assert_eq!(&**world.entity(p).get::<Children>().unwrap(), &kids[2..]);
        assert_hierarchy_consistent(&mut world);
    }

    #[test]
    fn spawned_relationships_win_over_spawned_targets() {
        let mut world = World::new();
        let [p, q] = core::array::from_fn(|_| world.spawn_empty().id());
        // The first entity spawned is listed by the second. Nothing was despawned, so it takes the next index.
        let first = Entity::from_raw_u32(q.index_u32() + 1).unwrap();
        let spawned: Vec<Entity> = world
            .spawn_batch([
                (ChildOf(p), Children::from_collection_risky(vec![])),
                (ChildOf(q), Children::from_collection_risky(vec![first])),
            ])
            .collect();
        assert_eq!(spawned[0], first);

        assert_eq!(world.get::<ChildOf>(first).unwrap().parent(), p);
        assert_hierarchy_consistent(&mut world);
    }

    #[test]
    fn invalid_retargets_change_nothing() {
        for general in [false, true] {
            crate::world::changeset::GENERAL_PATH_ONLY.set(general);
            let mut world = World::new();
            let p = world.spawn_empty().id();
            let k = world.spawn(ChildOf(p)).id();
            let child_of = world.register_component::<ChildOf>();
            let mut changes = Changeset::new(MaybeLocation::caller());
            changes.edit_targets(&world, k, child_of, &[p], &[k]);
            changes.plan_relationships(&world);
            changes.apply(&mut world).unwrap();
            crate::world::changeset::GENERAL_PATH_ONLY.set(false);

            assert_eq!(world.get::<ChildOf>(k).unwrap().parent(), p);
            assert_hierarchy_consistent(&mut world);
        }
    }

    #[test]
    fn linked_clones_keep_their_order() {
        let mut world = World::new();
        let parent = world.spawn_empty().id();
        let children: Vec<Entity> = (0..3).map(|_| world.spawn(ChildOf(parent)).id()).collect();
        world
            .entity_mut(parent)
            .insert_related::<ChildOf>(0, &[children[2]])
            .unwrap();

        let clone = world.spawn_empty().id();
        let mut cloner = crate::entity::EntityCloner::build_opt_out(&mut world);
        cloner.linked_cloning(true);
        cloner.finish().clone_entity(&mut world, parent, clone);

        let originals = &**world.entity(parent).get::<Children>().unwrap();
        let clones = &**world.entity(clone).get::<Children>().unwrap();
        assert_eq!(clones.len(), 3);
        for (original, cloned) in originals.iter().zip(clones) {
            // Clones are spawned in order, so their order matches the originals'.
            assert!(cloned.index() > original.index());
            assert_eq!(world.get::<ChildOf>(*cloned).unwrap().parent(), clone);
        }
        assert!(clones.is_sorted_by_key(|e| e.index()));
    }

    #[test]
    fn targets_listing_missing_sources_drop_them() {
        let mut world = World::new();
        let parent = world.spawn_empty().id();
        let child = world.spawn_empty().id();
        let missing = world.spawn_empty().id();
        world.despawn(missing);

        world
            .entity_mut(parent)
            .insert(Children::from_collection_risky(vec![missing, child]));

        assert_eq!(&**world.entity(parent).get::<Children>().unwrap(), &[child]);
        assert_eq!(world.get::<ChildOf>(child).unwrap().parent(), parent);
    }

    #[test]
    fn inserted_targets_are_deduplicated() {
        let mut world = World::new();
        let parent = world.spawn_empty().id();
        let a = world.spawn_empty().id();

        world
            .entity_mut(parent)
            .insert(Children::from_collection_risky(vec![a, a]));

        assert_eq!(&**world.entity(parent).get::<Children>().unwrap(), &[a]);
        assert_eq!(world.entity(a).get::<ChildOf>().unwrap().parent(), parent);
    }

    #[test]
    fn moving_a_target_onto_its_own_source_keeps_the_others() {
        let mut world = World::new();
        let parent = world.spawn_empty().id();
        let a = world.spawn(ChildOf(parent)).id();
        let b = world.spawn(ChildOf(parent)).id();

        world.entity_mut(parent).move_components::<Children>(a);

        assert!(!world.entity(parent).contains::<Children>());
        assert!(!world.entity(a).contains::<ChildOf>());
        assert_eq!(world.entity(b).get::<ChildOf>().unwrap().parent(), a);
        assert_eq!(&**world.entity(a).get::<Children>().unwrap(), &[b]);
    }

    #[test]
    fn required_relationships_inserted_later_are_kept_in_sync() -> Result {
        #[derive(Component)]
        struct Adopted;

        let mut world = World::new();
        let parent = world.spawn_empty().id();
        world.register_required_components_with::<Adopted, ChildOf>(move || ChildOf(parent));
        let observed = Arc::new(Mutex::new(Vec::new()));
        let o = observed.clone();
        world.add_observer(move |on: On<Add<ChildOf>>, children: Query<&Children>| {
            o.lock()
                .unwrap()
                .push(children.get(parent).is_ok_and(|c| c.contains(&on.entity)));
        });

        let child = world.spawn_empty().id();
        world.entity_mut(child).insert(Adopted);

        assert_eq!(*observed.lock().unwrap(), vec![true]);
        assert_eq!(&**world.entity(parent).get::<Children>().unwrap(), &[child]);
        Ok(())
    }

    #[test]
    fn inserted_targets_without_valid_sources_are_removed() {
        let mut world = World::new();
        let parent = world.spawn_empty().id();

        world
            .entity_mut(parent)
            .insert(Children::from_collection_risky(vec![parent]));

        assert!(!world.entity(parent).contains::<Children>());
        assert!(!world.entity(parent).contains::<ChildOf>());
    }

    #[test]
    fn linked_clones_only_list_related_clones() {
        use crate::entity::EntityCloner;

        #[derive(Component, Clone)]
        struct Marker;

        let mut world = World::new();
        let parent = world.spawn(Marker).id();
        world.spawn((Marker, ChildOf(parent)));

        let mut builder = EntityCloner::build_opt_out(&mut world);
        builder.linked_cloning(true).deny::<ChildOf>();
        let mut cloner = builder.finish();
        let clone = cloner.spawn_clone(&mut world, parent);

        // As on main, the clone keeps its (empty) target.
        assert!(world.entity(clone).get::<Children>().unwrap().is_empty());
    }

    #[test]
    fn invalid_required_relationships_are_not_added() {
        #[derive(Component)]
        struct Orphaned;

        let mut world = World::new();
        let dead = world.spawn_empty().id();
        world.despawn(dead);
        world.register_required_components_with::<Orphaned, ChildOf>(move || ChildOf(dead));
        let added = consistency_log!(world, Add<ChildOf>);

        let e = world.spawn_empty().id();
        world.entity_mut(e).insert(Orphaned);

        assert!(world.entity(e).contains::<Orphaned>());
        assert!(!world.entity(e).contains::<ChildOf>());
        assert!(added.lock().unwrap().is_empty());
    }

    #[test]
    fn insert_if_new_uses_bundle_required_component_precedence() {
        #[derive(Component, Default, Debug, PartialEq)]
        struct V(u8);

        #[derive(Component)]
        #[require(V(1))]
        struct A;

        #[derive(Component)]
        #[require(V(2))]
        struct B;

        #[derive(Component)]
        struct Adopted;

        #[derive(Component)]
        struct Fostered;

        let mut world = World::new();
        let p1 = world.spawn_empty().id();
        let p2 = world.spawn_empty().id();
        world.register_required_components_with::<Adopted, ChildOf>(move || ChildOf(p1));
        world.register_required_components_with::<Fostered, ChildOf>(move || ChildOf(p2));

        // Without relationships, as a baseline.
        let e = world.spawn(A).id();
        world.entity_mut(e).remove::<V>();
        world.entity_mut(e).insert_if_new((A, B));
        assert_eq!(world.entity(e).get::<V>(), Some(&V(1)));

        let e = world.spawn(Adopted).id();
        world.entity_mut(e).remove::<ChildOf>();
        world.entity_mut(e).insert_if_new((Adopted, Fostered));
        assert_eq!(world.entity(e).get::<ChildOf>().unwrap().parent(), p1);
        assert_eq!(&**world.entity(p1).get::<Children>().unwrap(), &[e]);

        let e = world.spawn(Adopted).id();
        world.entity_mut(e).remove::<ChildOf>();
        world.entity_mut(e).insert_if_new(Adopted);
        assert_eq!(world.entity(e).get::<ChildOf>().unwrap().parent(), p1);
    }

    #[test]
    fn commands_queued_by_remove_observers_see_both_sides_updated() {
        #[derive(Component)]
        #[relationship(relationship_target = LikedBy)]
        struct Likes(Entity);

        #[derive(Component)]
        #[relationship_target(relationship = Likes)]
        struct LikedBy(Vec<Entity>);

        #[derive(Resource, Default)]
        struct Seen(Vec<usize>);

        let mut world = World::new();
        world.init_resource::<Seen>();
        let target = world.spawn_empty().id();
        let a = world.spawn(Likes(target)).id();
        world.spawn(Likes(target));
        world.add_observer(move |_: On<Remove<Likes>>, mut commands: Commands| {
            commands.queue(move |world: &mut World| {
                let len = world
                    .get::<LikedBy>(target)
                    .map_or(0, |liked| liked.0.len());
                world.resource_mut::<Seen>().0.push(len);
            });
            // Despawning the target from a command must not break the removal.
            commands.entity(target).despawn();
        });

        let likes = world.component_id::<Likes>().unwrap();
        world.entity_mut(a).remove_by_id(likes);

        // The removal's command sees the target listing only the other source. Despawning the target then
        // detaches that source too, whose own command runs after the target is gone.
        assert_eq!(world.resource::<Seen>().0, vec![1, 0]);
        assert!(world.get_entity(target).is_err());
    }

    #[test]
    fn linked_despawn_counts_removals_per_relationship() {
        #[derive(Component)]
        #[relationship(relationship_target = Followers)]
        struct Follows(Entity);

        #[derive(Component)]
        #[relationship_target(relationship = Follows)]
        struct Followers(Vec<Entity>);

        #[derive(Component)]
        #[relationship(relationship_target = Likers)]
        struct Likes(Entity);

        #[derive(Component)]
        #[relationship_target(relationship = Likes)]
        struct Likers(Vec<Entity>);

        let mut world = World::new();
        world.register_component::<Follows>();
        world.register_component::<Likes>();
        let target = world.spawn_empty().id();
        let e = world.spawn((Likes(target), Follows(target))).id();
        world.spawn(ChildOf(e));
        world.spawn(Follows(target));
        world.spawn(Follows(target));

        world.despawn(e);

        // `Likers` lost its only source, while `Followers` keeps two.
        assert!(!world.entity(target).contains::<Likers>());
        assert_eq!(world.entity(target).get::<Followers>().unwrap().0.len(), 2);
    }

    #[test]
    fn dynamic_relationships_completed_later_are_kept_in_sync() {
        use crate::{
            component::{Component, ComponentDescriptor, ComponentId},
            relationship::RelationshipAccessorInitializer,
        };
        use bevy_platform::sync::Arc;
        use core::{
            alloc::Layout,
            sync::atomic::{AtomicUsize, Ordering},
        };

        #[derive(Component)]
        #[relationship(relationship_target = LikedBy)]
        struct Likes(Entity);

        #[derive(Component)]
        #[relationship_target(relationship = Likes)]
        struct LikedBy(Vec<Entity>);

        /// Dynamic components, whose counterparts are found by id once registered.
        fn descriptor<C: Component>(
            name: &'static str,
            counterpart: Arc<AtomicUsize>,
        ) -> ComponentDescriptor {
            let lookup = Arc::new(move |_: &Components| {
                let id = counterpart.load(Ordering::Relaxed);
                (id != usize::MAX).then(|| ComponentId::new(id))
            });
            let accessor = match C::relationship_accessor().unwrap().initializer {
                RelationshipAccessorInitializer::Relationship {
                    targets,
                    linked_spawn,
                    allow_self_referential,
                    register_counterpart,
                    from,
                    ..
                } => RelationshipAccessorInitializer::Relationship {
                    targets,
                    linked_spawn,
                    allow_self_referential,
                    relationship_target_getter: lookup,
                    register_counterpart,
                    from,
                },
                RelationshipAccessorInitializer::RelationshipTarget {
                    linked_spawn,
                    allow_self_referential,
                    register_counterpart,
                    ops,
                    indexed,
                    ..
                } => RelationshipAccessorInitializer::RelationshipTarget {
                    linked_spawn,
                    allow_self_referential,
                    relationship_getter: lookup,
                    register_counterpart,
                    ops,
                    indexed,
                },
            };
            // SAFETY: the layout, drop function and accessor all describe `C`.
            unsafe {
                ComponentDescriptor::new_with_layout(
                    name,
                    C::STORAGE_TYPE,
                    Layout::new::<C>(),
                    Some(|ptr| ptr.drop_as::<C>()),
                    true,
                    false,
                    crate::component::ComponentCloneBehavior::Ignore,
                    Some(accessor),
                )
            }
        }

        let mut world = World::new();
        let likes_id = Arc::new(AtomicUsize::new(usize::MAX));
        let liked_by_id = Arc::new(AtomicUsize::new(usize::MAX));
        let likes = world
            .register_component_with_descriptor(descriptor::<Likes>("Likes", liked_by_id.clone()));
        likes_id.store(likes.index(), Ordering::Relaxed);

        // An archetype containing the relationship, created before the relationship is complete.
        let early = world.spawn_empty().id();
        let unrelated = world.spawn_empty().id();
        // SAFETY: `likes` is the component `Likes`.
        crate::ptr::OwningPtr::make(Likes(unrelated), |ptr| unsafe {
            world.entity_mut(early).insert_by_id(likes, ptr);
        });

        // Complete it through the registrator, bypassing `World::register_component_with_descriptor`.
        let liked_by = world
            .components_registrator()
            .register_component_with_descriptor(descriptor::<LikedBy>("LikedBy", likes_id));
        liked_by_id.store(liked_by.index(), Ordering::Relaxed);
        world.flush();

        let target = world.spawn_empty().id();
        let source = world.spawn_empty().id();
        // SAFETY: `likes` is the component `Likes`.
        crate::ptr::OwningPtr::make(Likes(target), |ptr| unsafe {
            world.entity_mut(source).insert_by_id(likes, ptr);
        });
        assert!(world.entity(source).archetype().has_relationships());
        assert!(world.entity(target).contains_id(liked_by));

        world.despawn(source);
        assert!(!world.entity(target).contains_id(liked_by));
    }

    #[test]
    #[should_panic(expected = "Relationship targets must be mutable")]
    fn untyped_targets_must_be_mutable() {
        use crate::{
            component::{ComponentCloneBehavior, ComponentDescriptor, StorageType},
            relationship::{RelationshipAccessorInitializer, RelationshipCollectionOps},
        };
        use bevy_platform::sync::Arc;
        use core::alloc::Layout;

        // SAFETY: the descriptor is rejected before it is used.
        _ = unsafe {
            ComponentDescriptor::new_with_layout(
                "RelatedBy",
                StorageType::Table,
                Layout::new::<Vec<Entity>>(),
                None,
                false,
                false,
                ComponentCloneBehavior::Ignore,
                Some(RelationshipAccessorInitializer::RelationshipTarget {
                    linked_spawn: false,
                    allow_self_referential: false,
                    relationship_getter: Arc::new(|_| None),
                    register_counterpart: None,
                    ops: RelationshipCollectionOps::for_target::<Children>(),
                    indexed: false,
                }),
            )
        };
    }

    #[test]
    fn untyped_relationships_are_kept_in_sync() {
        use crate::{
            component::{ComponentDescriptor, ComponentId, StorageType},
            relationship::{
                RelationshipAccessorInitializer, RelationshipCollectionOps,
                RelationshipTargetsAccess,
            },
        };
        use bevy_platform::sync::Arc;
        use bevy_ptr::{OwningPtr, Ptr};
        use core::{
            alloc::Layout,
            sync::atomic::{AtomicUsize, Ordering},
        };

        // Untyped components, as a scripting layer would describe them: relationships store one `Entity`,
        // targets either a list of entities or a single one (`Entity::PLACEHOLDER` when empty).
        // SAFETY (every operation below): the engine passes a pointer to the component the operations
        // are registered for, whose layout is the one read and written here.
        let list = RelationshipCollectionOps {
            for_each: |ptr, f| {
                // SAFETY: see above.
                let sources = unsafe { ptr.deref::<Vec<Entity>>() };
                sources.iter().copied().for_each(f);
            },
            // SAFETY: see above.
            len: |ptr| unsafe { ptr.deref::<Vec<Entity>>() }.len(),
            // SAFETY: see above.
            add: |ptr, source| unsafe { ptr.deref_mut::<Vec<Entity>>() }.push(source),
            remove: |ptr, source| {
                // SAFETY: see above.
                let sources = unsafe { ptr.deref_mut::<Vec<Entity>>() };
                if let Some(index) = sources.iter().position(|&s| s == source) {
                    sources.remove(index);
                }
            },
            // SAFETY: see above.
            clear: |ptr| unsafe { ptr.deref_mut::<Vec<Entity>>() }.clear(),
            from_entities: |sources, f| OwningPtr::make(sources.to_vec(), f),
            single: false,
        };
        let one = RelationshipCollectionOps {
            for_each: |ptr, f| {
                // SAFETY: see above.
                let source = *unsafe { ptr.deref::<Entity>() };
                if source != Entity::PLACEHOLDER {
                    f(source);
                }
            },
            // SAFETY: see above.
            len: |ptr| usize::from(*unsafe { ptr.deref::<Entity>() } != Entity::PLACEHOLDER),
            // SAFETY: see above.
            add: |ptr, source| *unsafe { ptr.deref_mut::<Entity>() } = source,
            remove: |ptr, source| {
                // SAFETY: see above.
                let current = unsafe { ptr.deref_mut::<Entity>() };
                if *current == source {
                    *current = Entity::PLACEHOLDER;
                }
            },
            // SAFETY: see above.
            clear: |ptr| *unsafe { ptr.deref_mut::<Entity>() } = Entity::PLACEHOLDER,
            from_entities: |sources, f| {
                OwningPtr::make(sources.last().copied().unwrap_or(Entity::PLACEHOLDER), f);
            },
            single: true,
        };

        /// Registers an untyped relationship and its target, each finding the other by id.
        /// The relationship stores one `Entity`, or with `many`, a `Vec<Entity>` described by `many`'s operations.
        fn register(
            world: &mut World,
            ops: RelationshipCollectionOps,
            layout: Layout,
            drop: unsafe fn(OwningPtr<'_>),
            many: Option<RelationshipCollectionOps>,
        ) -> (ComponentId, ComponentId) {
            let (targets, relationship_layout, relationship_drop, from): (
                _,
                _,
                Option<unsafe fn(OwningPtr<'_>)>,
                fn(Entity, &mut dyn FnMut(OwningPtr<'_>)),
            ) = match many {
                None => (
                    RelationshipTargetsAccess::Single { offset: 0 },
                    Layout::new::<Entity>(),
                    None,
                    |target, f| OwningPtr::make(target, f),
                ),
                Some(ops) => (
                    RelationshipTargetsAccess::Many(ops),
                    Layout::new::<Vec<Entity>>(),
                    // SAFETY: the relationship is a `Vec<Entity>`.
                    Some(|ptr| unsafe { ptr.drop_as::<Vec<Entity>>() }),
                    |target, f| OwningPtr::make(vec![target], f),
                ),
            };
            let relationship_id = Arc::new(AtomicUsize::new(usize::MAX));
            let target_id = Arc::new(AtomicUsize::new(usize::MAX));
            let lookup = |id: &Arc<AtomicUsize>| {
                let id = id.clone();
                Arc::new(move |_: &Components| {
                    let id = id.load(Ordering::Relaxed);
                    (id != usize::MAX).then(|| ComponentId::new(id))
                })
            };
            // SAFETY: the layouts, drop functions and accessors describe the values the operations read and write.
            let relationship = world.register_component_with_descriptor(unsafe {
                ComponentDescriptor::new_with_layout(
                    "Relates",
                    StorageType::Table,
                    relationship_layout,
                    relationship_drop,
                    true,
                    false,
                    crate::component::ComponentCloneBehavior::Ignore,
                    Some(RelationshipAccessorInitializer::Relationship {
                        targets,
                        linked_spawn: false,
                        allow_self_referential: false,
                        relationship_target_getter: lookup(&target_id),
                        register_counterpart: None,
                        from,
                    }),
                )
            });
            relationship_id.store(relationship.index(), Ordering::Relaxed);
            // SAFETY: as for the relationship above.
            let target = world.register_component_with_descriptor(unsafe {
                ComponentDescriptor::new_with_layout(
                    "RelatedBy",
                    StorageType::Table,
                    layout,
                    Some(drop),
                    true,
                    false,
                    crate::component::ComponentCloneBehavior::Ignore,
                    Some(RelationshipAccessorInitializer::RelationshipTarget {
                        linked_spawn: false,
                        allow_self_referential: false,
                        relationship_getter: lookup(&relationship_id),
                        register_counterpart: None,
                        ops,
                        indexed: false,
                    }),
                )
            });
            target_id.store(target.index(), Ordering::Relaxed);
            (relationship, target)
        }
        fn relate(world: &mut World, source: Entity, id: ComponentId, target: Entity) {
            // SAFETY: `id` stores an `Entity`.
            OwningPtr::make(target, |ptr| unsafe {
                world.entity_mut(source).insert_by_id(id, ptr);
            });
        }
        fn sources(
            world: &World,
            target: Entity,
            id: ComponentId,
            ops: &RelationshipCollectionOps,
        ) -> Vec<Entity> {
            world
                .get_by_id(target, id)
                .map_or_else(Vec::new, |ptr: Ptr<'_>| {
                    // SAFETY: `ptr` is the component `id`, described by `ops`.
                    unsafe { crate::relationship::collect_sources(ops, ptr) }
                })
        }
        fn target_of(world: &World, source: Entity, id: ComponentId) -> Option<Entity> {
            // SAFETY: `id` stores an `Entity`.
            world
                .get_by_id(source, id)
                .map(|ptr| *unsafe { ptr.deref::<Entity>() })
        }

        let mut world = World::new();
        let (relates, related_by) = register(
            &mut world,
            list,
            Layout::new::<Vec<Entity>>(),
            // SAFETY: the component is a `Vec<Entity>`.
            |ptr| unsafe { ptr.drop_as::<Vec<Entity>>() },
            None,
        );
        let [t, u, s1, s2, s3] = core::array::from_fn(|_| world.spawn_empty().id());

        relate(&mut world, s1, relates, t);
        relate(&mut world, s2, relates, t);
        assert_eq!(sources(&world, t, related_by, &list), [s1, s2]);
        relate(&mut world, s1, relates, u);
        assert_eq!(sources(&world, t, related_by, &list), [s2]);
        assert_eq!(sources(&world, u, related_by, &list), [s1]);

        // Inserting a target sets its sources: `s1` is detached, `s3` gains a relationship built by `from`.
        // SAFETY: `related_by` stores a `Vec<Entity>`.
        OwningPtr::make(vec![s3], |ptr| unsafe {
            world.entity_mut(u).insert_by_id(related_by, ptr);
        });
        assert_eq!(target_of(&world, s1, relates), None);
        assert_eq!(target_of(&world, s3, relates), Some(u));

        world.entity_mut(s2).remove_by_id(relates);
        assert!(!world.entity(t).contains_id(related_by));
        world.despawn(u);
        assert_eq!(target_of(&world, s3, relates), None);

        // A target holding a single source evicts the previous one.
        let (holds, held_by) = register(
            &mut world,
            one,
            Layout::new::<Entity>(),
            // SAFETY: the component is an `Entity`.
            |ptr| unsafe { ptr.drop_as::<Entity>() },
            None,
        );
        relate(&mut world, s1, holds, t);
        relate(&mut world, s2, holds, t);
        assert_eq!(sources(&world, t, held_by, &one), [s2]);
        assert_eq!(target_of(&world, s1, holds), None);

        // A relationship to many entities, using the same operations on both sides.
        let (likes, liked_by) = register(
            &mut world,
            list,
            Layout::new::<Vec<Entity>>(),
            // SAFETY: the component is a `Vec<Entity>`.
            |ptr| unsafe { ptr.drop_as::<Vec<Entity>>() },
            Some(list),
        );
        let targets_of = |world: &World, source: Entity| sources(world, source, likes, &list);
        let [a, b, c, s] = core::array::from_fn(|_| world.spawn_empty().id());
        // SAFETY: `likes` stores a `Vec<Entity>`.
        OwningPtr::make(vec![a, b, a], |ptr| unsafe {
            world.entity_mut(s).insert_by_id(likes, ptr);
        });
        assert_eq!(targets_of(&world, s), [a, b]);
        assert_eq!(sources(&world, a, liked_by, &list), [s]);
        // Listed by a new target, `s` gains an edge in place and keeps the others.
        // SAFETY: `liked_by` stores a `Vec<Entity>`.
        OwningPtr::make(vec![s], |ptr| unsafe {
            world.entity_mut(c).insert_by_id(liked_by, ptr);
        });
        assert_eq!(targets_of(&world, s), [a, b, c]);
        world.despawn(a);
        assert_eq!(targets_of(&world, s), [b, c]);
        // Removing a target drops its edge alone; replacing the relationship sets every edge.
        world.entity_mut(c).remove_by_id(liked_by);
        assert_eq!(targets_of(&world, s), [b]);
        // SAFETY: `likes` stores a `Vec<Entity>`.
        OwningPtr::make(vec![c, b], |ptr| unsafe {
            world.entity_mut(s).insert_by_id(likes, ptr);
        });
        assert_eq!(targets_of(&world, s), [c, b]);
        assert_eq!(sources(&world, c, liked_by, &list), [s]);
        world.despawn(s);
        assert!(!world.entity(b).contains_id(liked_by));
    }

    mod many_to_many {
        use super::*;
        use crate::relationship::RelationshipSourceCollection as _;

        #[derive(Component)]
        #[relationship(relationship_target = LikedBy)]
        struct Likes(Vec<Entity>);

        #[derive(Component)]
        #[relationship_target(relationship = Likes)]
        struct LikedBy(Vec<Entity>);

        /// Each source holds many targets, each target is held by at most one source.
        #[derive(Component)]
        #[relationship(relationship_target = HeldBy)]
        struct Holds(Vec<Entity>);

        #[derive(Component)]
        #[relationship_target(relationship = Holds)]
        struct HeldBy(Entity);

        /// Asserts that both sides of every `R` edge agree, and that no relationship points to nothing.
        fn assert_consistent<R: Relationship>(world: &mut World) {
            let forward: Vec<(Entity, Vec<Entity>)> = world
                .query::<(Entity, &R)>()
                .iter(world)
                .map(|(source, r)| (source, r.iter_targets().collect()))
                .collect();
            for (source, targets) in forward {
                assert!(!targets.is_empty(), "{source} relates to nothing");
                let mut unique = targets.clone();
                unique.sort();
                unique.dedup();
                assert_eq!(unique.len(), targets.len(), "{source} repeats a target");
                for target in targets {
                    let listed = world
                        .get::<R::RelationshipTarget>(target)
                        .is_some_and(|t| t.iter().any(|s| s == source));
                    assert!(listed, "{source} -> {target} is missing on the target");
                }
            }
            let backward: Vec<(Entity, Vec<Entity>)> = world
                .query::<(Entity, &R::RelationshipTarget)>()
                .iter(world)
                .map(|(target, t)| (target, t.iter().collect()))
                .collect();
            for (target, sources) in backward {
                let mut unique = sources.clone();
                unique.sort();
                unique.dedup();
                assert_eq!(unique.len(), sources.len(), "{target} repeats a source");
                for source in sources {
                    let related = world
                        .get::<R>(source)
                        .is_some_and(|r| r.iter_targets().any(|t| t == target));
                    assert!(
                        related,
                        "{target} lists {source}, which does not point to it"
                    );
                }
            }
        }

        fn liked_by(world: &World, target: Entity) -> Vec<Entity> {
            world
                .get::<LikedBy>(target)
                .map(|t| t.0.clone())
                .unwrap_or_default()
        }

        #[test]
        fn inserting_and_replacing_edges() {
            let mut world = World::new();
            let [a, b, c] = core::array::from_fn(|_| world.spawn_empty().id());
            let s = world.spawn(Likes(vec![a, b])).id();
            assert_eq!(liked_by(&world, a), vec![s]);
            assert_eq!(liked_by(&world, b), vec![s]);

            world.entity_mut(s).insert(Likes(vec![b, c]));
            assert!(!world.entity(a).contains::<LikedBy>());
            assert_eq!(liked_by(&world, c), vec![s]);
            assert_consistent::<Likes>(&mut world);
        }

        #[test]
        fn relating_and_unrelating_one_edge() -> Result {
            let mut world = World::new();
            let [a, b] = core::array::from_fn(|_| world.spawn_empty().id());
            let s = world.spawn_empty().id();
            world.entity_mut(s).relate::<Likes>(a)?.relate::<Likes>(b)?;
            assert_eq!(world.get::<Likes>(s).unwrap().0, vec![a, b]);
            // Relating twice changes nothing.
            world.entity_mut(s).relate::<Likes>(a)?;
            assert_eq!(world.get::<Likes>(s).unwrap().0, vec![a, b]);

            world.entity_mut(s).unrelate::<Likes>(a)?;
            assert_eq!(world.get::<Likes>(s).unwrap().0, vec![b]);
            assert!(!world.entity(a).contains::<LikedBy>());
            world.entity_mut(s).unrelate::<Likes>(b)?;
            assert!(!world.entity(s).contains::<Likes>());
            assert_consistent::<Likes>(&mut world);

            // The same calls reparent a relationship to at most one entity.
            let [p, q, k] = core::array::from_fn(|_| world.spawn_empty().id());
            world
                .entity_mut(k)
                .relate::<ChildOf>(p)?
                .relate::<ChildOf>(q)?;
            assert_eq!(world.get::<ChildOf>(k).unwrap().parent(), q);
            assert!(!world.entity(p).contains::<Children>());
            assert_hierarchy_consistent(&mut world);

            // And as commands.
            world
                .commands()
                .entity(s)
                .relate::<Likes>(a)
                .relate::<Likes>(b)
                .unrelate::<Likes>(a);
            world.flush();
            assert_eq!(world.get::<Likes>(s).unwrap().0, vec![b]);
            assert_consistent::<Likes>(&mut world);
            Ok(())
        }

        #[test]
        fn despawning_either_side_removes_its_edges() {
            let mut world = World::new();
            let [a, b] = core::array::from_fn(|_| world.spawn_empty().id());
            let s = world.spawn(Likes(vec![a, b])).id();
            let t = world.spawn(Likes(vec![a])).id();

            world.despawn(a);
            assert_eq!(world.get::<Likes>(s).unwrap().0, vec![b]);
            assert!(!world.entity(t).contains::<Likes>());

            world.despawn(s);
            assert!(!world.entity(b).contains::<LikedBy>());
            assert_consistent::<Likes>(&mut world);
        }

        #[test]
        fn inserting_a_target_adds_edges_and_keeps_the_others() {
            let mut world = World::new();
            let [x, t] = core::array::from_fn(|_| world.spawn_empty().id());
            let s1 = world.spawn(Likes(vec![x])).id();
            let s2 = world.spawn_empty().id();
            world.entity_mut(t).insert(LikedBy(vec![s1, s2]));
            assert_eq!(world.get::<Likes>(s1).unwrap().0, vec![x, t]);
            assert_eq!(world.get::<Likes>(s2).unwrap().0, vec![t]);

            // Replacing the target's list drops only the edges to it.
            world.entity_mut(t).insert(LikedBy(vec![s2]));
            assert_eq!(world.get::<Likes>(s1).unwrap().0, vec![x]);
            assert_consistent::<Likes>(&mut world);
        }

        #[test]
        fn related_methods_edit_edges() -> Result {
            let mut world = World::new();
            let [x, t] = core::array::from_fn(|_| world.spawn_empty().id());
            let [s1, s2, s3] = core::array::from_fn(|_| world.spawn(Likes(vec![x])).id());
            world.entity_mut(t).add_related::<Likes>(&[s1, s2])?;
            assert_eq!(world.get::<Likes>(s1).unwrap().0, vec![x, t]);
            world.entity_mut(t).replace_related::<Likes>(&[s3, s2])?;
            assert_eq!(world.get::<Likes>(s1).unwrap().0, vec![x]);
            assert_eq!(liked_by(&world, t), vec![s3, s2]);
            world.entity_mut(t).remove_related::<Likes>(&[s2])?;
            assert_eq!(world.get::<Likes>(s2).unwrap().0, vec![x]);
            world.entity_mut(t).despawn_related::<LikedBy>();
            assert!(world.get_entity(s3).is_err());
            assert_consistent::<Likes>(&mut world);
            Ok(())
        }

        #[test]
        fn moving_a_target_merges_edges() -> Result {
            let mut world = World::new();
            let [a, b] = core::array::from_fn(|_| world.spawn_empty().id());
            let s = world.spawn(Likes(vec![a, b])).id();
            let t = world.spawn(Likes(vec![a])).id();
            world.retarget_related::<Likes>(a, b)?;
            // `s` already liked `b`: its edges merge instead of duplicating.
            assert_eq!(world.get::<Likes>(s).unwrap().0, vec![b]);
            assert_eq!(world.get::<Likes>(t).unwrap().0, vec![b]);
            assert_eq!(liked_by(&world, b), vec![s, t]);
            assert_consistent::<Likes>(&mut world);
            Ok(())
        }

        #[test]
        fn invalid_targets_are_dropped_alone() {
            let mut world = World::new();
            let a = world.spawn_empty().id();
            let dead = world.spawn_empty().id();
            world.despawn(dead);
            let s = world.spawn_empty().id();
            world.entity_mut(s).insert(Likes(vec![a, dead, s]));
            assert_eq!(world.get::<Likes>(s).unwrap().0, vec![a]);

            // A relationship pointing to nothing is not inserted.
            world.entity_mut(s).insert(Likes(vec![dead]));
            assert_eq!(world.get::<Likes>(s).unwrap().0, vec![a]);
            let empty = world.spawn(Likes(vec![])).id();
            assert!(!world.entity(empty).contains::<Likes>());
            assert_consistent::<Likes>(&mut world);
        }

        #[test]
        fn repeated_targets_are_kept_once() -> Result {
            let mut world = World::new();
            let [a, b] = core::array::from_fn(|_| world.spawn_empty().id());
            let s = world.spawn(Likes(vec![a, b, a])).id();
            assert_eq!(world.get::<Likes>(s).unwrap().0, vec![a, b]);
            assert_eq!(liked_by(&world, a), vec![s]);

            world.entity_mut(s).insert(Likes(vec![a, a, a]));
            assert_eq!(world.get::<Likes>(s).unwrap().0, vec![a]);
            assert_consistent::<Likes>(&mut world);

            let batch: Vec<Entity> = world
                .spawn_batch([Likes(vec![b, b]), Likes(vec![b])])
                .collect();
            assert_eq!(liked_by(&world, b), batch);
            world.entity_mut(batch[0]).unrelate::<Likes>(b)?;
            assert!(!world.entity(batch[0]).contains::<Likes>());
            assert_eq!(liked_by(&world, b), vec![batch[1]]);

            world.despawn(s);
            assert!(!world.entity(a).contains::<LikedBy>());
            assert_consistent::<Likes>(&mut world);

            // A rejected write does not touch the value it would have replaced.
            let dead = world.spawn_empty().id();
            world.despawn(dead);
            let changes = Arc::new(Mutex::new(0));
            let c = changes.clone();
            world.add_observer(move |_: On<Insert<Likes>>| *c.lock().unwrap() += 1);
            world.entity_mut(batch[1]).insert(Likes(vec![dead, dead]));
            assert_eq!(world.get::<Likes>(batch[1]).unwrap().0, vec![b]);
            assert_eq!(*changes.lock().unwrap(), 0);

            // A repeated invalid target is dropped with every copy.
            world
                .entity_mut(batch[1])
                .insert(Likes(vec![dead, a, dead]));
            assert_eq!(world.get::<Likes>(batch[1]).unwrap().0, vec![a]);
            let batch: Vec<Entity> = world.spawn_batch([Likes(vec![b, dead, dead])]).collect();
            assert_eq!(world.get::<Likes>(batch[0]).unwrap().0, vec![b]);
            assert_consistent::<Likes>(&mut world);
            Ok(())
        }

        #[test]
        fn single_targets_behind_an_alias_keep_one_edge() {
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
            world.entity_mut(s).insert(Follows(y));
            assert_eq!(world.get::<Follows>(s).unwrap().0, y);
            assert!(!world.entity(x).contains::<Followers>());
            assert_eq!(world.get::<Followers>(y).unwrap().0, vec![s]);

            // Listed from the target's side, the source leaves its previous target.
            world.entity_mut(x).insert(Followers(vec![s]));
            assert_eq!(world.get::<Follows>(s).unwrap().0, x);
            assert!(!world.entity(y).contains::<Followers>());
            assert_consistent::<Follows>(&mut world);
        }

        #[test]
        fn one_to_one_targets_evict_a_single_edge() {
            let mut world = World::new();
            let [x, y] = core::array::from_fn(|_| world.spawn_empty().id());
            let s1 = world.spawn(Holds(vec![x, y])).id();
            let s2 = world.spawn(Holds(vec![x])).id();
            assert_eq!(world.get::<Holds>(s1).unwrap().0, vec![y]);
            assert_eq!(world.get::<HeldBy>(x).unwrap().0, s2);
            assert_consistent::<Holds>(&mut world);
        }

        #[test]
        fn observers_see_both_sides() {
            let mut world = World::new();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let s = seen.clone();
            world.add_observer(
                move |on: On<Insert<Likes>>, likes: Query<&Likes>, liked_by: Query<&LikedBy>| {
                    let consistent =
                        likes.get(on.entity).unwrap().0.iter().all(|target| {
                            liked_by.get(target).is_ok_and(|t| t.0.contains(&on.entity))
                        });
                    s.lock().unwrap().push(consistent);
                },
            );
            let [a, b] = core::array::from_fn(|_| world.spawn_empty().id());
            let s1 = world.spawn(Likes(vec![a, b])).id();
            world.entity_mut(s1).insert(Likes(vec![b]));
            world
                .spawn_batch([Likes(vec![a]), Likes(vec![a, b])])
                .for_each(drop);
            assert_eq!(*seen.lock().unwrap(), vec![true; 4]);
        }

        #[test]
        fn lane_and_records_agree() {
            let scenarios: [fn(&mut World); 6] = [
                |world| {
                    let [a, b, c] = core::array::from_fn(|_| world.spawn_empty().id());
                    let s = world.spawn(Likes(vec![a, b])).id();
                    world.entity_mut(s).insert(Likes(vec![c, a]));
                },
                |world| {
                    let [a, b] = core::array::from_fn(|_| world.spawn_empty().id());
                    let s = world.spawn_empty().id();
                    world.entity_mut(s).relate::<Likes>(a).unwrap();
                    world.entity_mut(s).relate::<Likes>(b).unwrap();
                    world.entity_mut(s).unrelate::<Likes>(a).unwrap();
                },
                |world| {
                    let [a, b] = core::array::from_fn(|_| world.spawn_empty().id());
                    let sources: Vec<Entity> = world
                        .spawn_batch((0..4).map(|_| Likes(vec![a, b])))
                        .collect();
                    world.despawn(a);
                    world.despawn(sources[1]);
                },
                |world| {
                    let [x, t] = core::array::from_fn(|_| world.spawn_empty().id());
                    let s = world.spawn(Likes(vec![x])).id();
                    world.entity_mut(t).add_related::<Likes>(&[s]).unwrap();
                    world.entity_mut(t).insert(LikedBy(vec![]));
                },
                |world| {
                    let targets: Vec<Entity> = (0..3).map(|_| world.spawn_empty().id()).collect();
                    let sources: Vec<Entity> = (0..3).map(|_| world.spawn_empty().id()).collect();
                    world.insert_batch(sources.iter().map(|s| (s, Likes(targets.clone()))));
                    world.insert_batch(sources.iter().map(|s| (s, Likes(vec![targets[0]]))));
                },
                |world| {
                    let [a, b] = core::array::from_fn(|_| world.spawn_empty().id());
                    let sources: Vec<Entity> = world
                        .spawn_batch([Likes(vec![a, a]), Likes(vec![b, a, b])])
                        .collect();
                    world.entity_mut(sources[0]).insert(Likes(vec![b, b, a]));
                },
            ];
            for scenario in scenarios {
                assert_paths_match::<Likes>(scenario);
            }
        }
    }

    mod many_to_many_indexed {
        use super::*;
        use crate::relationship::{IndexedSources, RelatedSources};

        #[derive(Component)]
        #[relationship(relationship_target = LikedBy)]
        struct Likes(Vec<Entity>);

        /// A marker: the sources live in the world's relationship index.
        #[derive(Component)]
        #[relationship_target(relationship = Likes)]
        struct LikedBy(IndexedSources);

        fn liked_by(world: &World, target: Entity) -> Vec<Entity> {
            world.related_sources::<LikedBy>(target).to_vec()
        }

        /// Asserts that both sides of every edge agree, and that markers are present exactly while there are sources.
        fn assert_consistent(world: &mut World) {
            let forward: Vec<(Entity, Vec<Entity>)> = world
                .query::<(Entity, &Likes)>()
                .iter(world)
                .map(|(source, r)| (source, r.0.clone()))
                .collect();
            for (source, targets) in forward {
                assert!(!targets.is_empty(), "{source} relates to nothing");
                for target in targets {
                    assert!(
                        liked_by(world, target).contains(&source),
                        "{source} -> {target} missing in the index"
                    );
                    assert!(
                        world.entity(target).contains::<LikedBy>(),
                        "{target} has sources but no marker"
                    );
                }
            }
            let markers: Vec<Entity> = world
                .query_filtered::<Entity, With<LikedBy>>()
                .iter(world)
                .collect();
            for target in markers {
                let sources = liked_by(world, target);
                assert!(!sources.is_empty(), "{target} has a marker but no sources");
                for source in sources {
                    let related = world
                        .get::<Likes>(source)
                        .is_some_and(|r| r.0.contains(&target));
                    assert!(
                        related,
                        "{target} lists {source}, which does not point to it"
                    );
                }
            }
        }

        #[test]
        fn edges_are_kept_in_the_index() -> Result {
            let mut world = World::new();
            let [a, b, c] = core::array::from_fn(|_| world.spawn_empty().id());
            let s = world.spawn(Likes(vec![a, b])).id();
            assert_eq!(liked_by(&world, a), vec![s]);
            assert!(world.entity(a).contains::<LikedBy>());

            world.entity_mut(s).insert(Likes(vec![b, c]));
            assert!(!world.entity(a).contains::<LikedBy>());
            assert!(liked_by(&world, a).is_empty());

            world
                .entity_mut(s)
                .relate::<Likes>(a)?
                .unrelate::<Likes>(b)?;
            assert_eq!(world.get::<Likes>(s).unwrap().0, vec![c, a]);
            assert_consistent(&mut world);
            Ok(())
        }

        #[test]
        fn despawning_either_side_cleans_the_index() {
            let mut world = World::new();
            let [a, b] = core::array::from_fn(|_| world.spawn_empty().id());
            let s = world.spawn(Likes(vec![a, b])).id();
            let t = world.spawn(Likes(vec![a])).id();
            world.despawn(a);
            assert_eq!(world.get::<Likes>(s).unwrap().0, vec![b]);
            assert!(!world.entity(t).contains::<Likes>());
            assert!(liked_by(&world, a).is_empty());
            world.despawn(s);
            assert!(liked_by(&world, b).is_empty());
            assert!(!world.entity(b).contains::<LikedBy>());
            assert_consistent(&mut world);
        }

        #[test]
        fn removing_the_marker_detaches_its_sources() {
            let mut world = World::new();
            let [a, x] = core::array::from_fn(|_| world.spawn_empty().id());
            let s = world.spawn(Likes(vec![a, x])).id();
            world.entity_mut(a).remove::<LikedBy>();
            assert_eq!(world.get::<Likes>(s).unwrap().0, vec![x]);
            assert!(liked_by(&world, a).is_empty());
            assert_consistent(&mut world);
        }

        #[test]
        fn related_methods_and_queries() -> Result {
            let mut world = World::new();
            let [x, t] = core::array::from_fn(|_| world.spawn_empty().id());
            let [s1, s2, s3] = core::array::from_fn(|_| world.spawn(Likes(vec![x])).id());
            world.entity_mut(t).add_related::<Likes>(&[s1, s2])?;
            world.entity_mut(t).replace_related::<Likes>(&[s3, s2])?;
            assert_eq!(liked_by(&world, t), vec![s3, s2]);
            assert_eq!(world.get::<Likes>(s1).unwrap().0, vec![x]);

            let counts = world.register_system(
                |targets: Query<Entity, With<LikedBy>>, sources: RelatedSources<LikedBy>| {
                    targets.iter().map(|t| sources.get(t).len()).sum::<usize>()
                },
            );
            assert_eq!(world.run_system(counts).unwrap(), 5);
            world.entity_mut(t).despawn_related::<LikedBy>();
            assert!(world.get_entity(s3).is_err());
            assert_consistent(&mut world);
            Ok(())
        }

        #[test]
        fn membership_changes_mark_the_marker_changed() {
            let mut world = World::new();
            let a = world.spawn_empty().id();
            let s1 = world.spawn(Likes(vec![a])).id();
            let mut changed = world.query_filtered::<Entity, Changed<LikedBy>>();
            assert_eq!(changed.iter(&world).collect::<Vec<_>>(), vec![a]);
            world.clear_trackers();
            world.spawn(Likes(vec![a]));
            assert_eq!(changed.iter(&world).collect::<Vec<_>>(), vec![a]);
            world.clear_trackers();
            world.entity_mut(s1).insert(Likes(vec![a]));
            assert!(changed.iter(&world).next().is_none());
        }

        #[test]
        fn lane_and_records_agree() {
            let scenarios: [fn(&mut World); 3] = [
                |world| {
                    let [a, b, c] = core::array::from_fn(|_| world.spawn_empty().id());
                    let s = world.spawn(Likes(vec![a, b])).id();
                    world.entity_mut(s).insert(Likes(vec![c, a]));
                    world.despawn(b);
                },
                |world| {
                    let [a, b] = core::array::from_fn(|_| world.spawn_empty().id());
                    let sources: Vec<Entity> = world
                        .spawn_batch((0..4).map(|_| Likes(vec![a, b])))
                        .collect();
                    world.entity_mut(a).remove::<LikedBy>();
                    world.despawn(sources[1]);
                },
                |world| {
                    let [x, t] = core::array::from_fn(|_| world.spawn_empty().id());
                    let s = world.spawn(Likes(vec![x])).id();
                    world.entity_mut(t).add_related::<Likes>(&[s]).unwrap();
                    world.entity_mut(t).replace_related::<Likes>(&[]).unwrap();
                },
            ];
            for scenario in scenarios {
                assert_paths_match::<Likes>(scenario);
            }
        }

        #[test]
        fn observers_see_both_sides() {
            let mut world = World::new();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let s = seen.clone();
            world.add_observer(
                move |on: On<Insert<Likes>>,
                      likes: Query<&Likes>,
                      sources: RelatedSources<LikedBy>| {
                    let consistent = likes
                        .get(on.entity)
                        .unwrap()
                        .0
                        .as_slice()
                        .iter()
                        .all(|&target| sources.get(target).contains(&on.entity));
                    s.lock().unwrap().push(consistent);
                },
            );
            let [a, b] = core::array::from_fn(|_| world.spawn_empty().id());
            let s1 = world.spawn(Likes(vec![a, b])).id();
            world.entity_mut(s1).insert(Likes(vec![b]));
            world
                .spawn_batch([Likes(vec![a]), Likes(vec![a, b])])
                .for_each(drop);
            assert_eq!(*seen.lock().unwrap(), vec![true; 4]);
        }

        #[test]
        fn repeated_targets_are_indexed_once() {
            let mut world = World::new();
            let a = world.spawn_empty().id();
            let s = world.spawn(Likes(vec![a, a])).id();
            world.entity_mut(s).insert(Likes(vec![a, a, a]));
            assert_eq!(liked_by(&world, a), vec![s]);
            world.entity_mut(s).remove::<Likes>();
            assert!(!world.entity(a).contains::<LikedBy>());

            let batch: Vec<Entity> = world
                .spawn_batch([Likes(vec![a, a]), Likes(vec![a])])
                .collect();
            assert_eq!(liked_by(&world, a), batch);
            assert_consistent(&mut world);
        }

        #[test]
        fn clearing_entities_clears_the_index() {
            let mut world = World::new();
            let a = world.spawn_empty().id();
            world.spawn(Likes(vec![a]));
            world.clear_entities();
            for _ in 0..4 {
                let recycled = world.spawn_empty().id();
                assert!(liked_by(&world, recycled).is_empty());
            }
        }

        #[test]
        fn cloning_a_target_follows_its_sources() {
            #[derive(Component, Clone)]
            #[relationship(relationship_target = OwnedBy)]
            struct Owns(Vec<Entity>);

            #[derive(Component, Clone)]
            #[relationship_target(relationship = Owns, linked_spawn)]
            struct OwnedBy(IndexedSources);

            let mut world = World::new();
            let t = world.spawn_empty().id();
            let sources: Vec<Entity> = world.spawn_batch([Owns(vec![t]), Owns(vec![t])]).collect();

            // A plain clone has no sources, so no marker.
            let plain = world.entity_mut(t).clone_and_spawn();
            assert!(!world.entity(plain).contains::<OwnedBy>());

            // A linked clone clones its sources, which point to it.
            let linked = world.entity_mut(t).clone_and_spawn_with_opt_out(|builder| {
                builder.linked_cloning(true);
            });
            let cloned = world.related_sources::<OwnedBy>(linked).to_vec();
            assert_eq!(cloned.len(), 2);
            for source in &cloned {
                assert!(!sources.contains(source));
                assert_eq!(world.get::<Owns>(*source).unwrap().0, vec![linked]);
            }
            assert_eq!(world.related_sources::<OwnedBy>(t), sources);
        }

        #[test]
        fn replacing_with_a_difference_reads_the_index() -> Result {
            let mut world = World::new();
            let [t, s1, s2] = core::array::from_fn(|_| world.spawn_empty().id());
            world.entity_mut(t).add_related::<Likes>(&[s1])?;
            world
                .entity_mut(t)
                .replace_related_with_difference::<Likes>(&[], &[s1, s2], &[s2])?;
            assert_eq!(liked_by(&world, t), vec![s1, s2]);
            assert_consistent(&mut world);
            Ok(())
        }
    }
}
