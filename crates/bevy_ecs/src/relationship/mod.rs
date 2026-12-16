//! This module provides functionality to link entities to each other using specialized components called "relationships". See the [`Relationship`] trait for more info.

mod batch;
mod operations;
mod related_methods;
mod relationship_query;
mod relationship_source_collection;

use alloc::boxed::Box;
use bevy_platform::sync::Arc;
use bevy_ptr::Ptr;
use core::{any::TypeId, marker::PhantomData};

pub(crate) use batch::{insert_relationship_batch, RelationshipBatch};
pub(crate) use operations::RelatedEdit;
pub use operations::RelationshipError;
pub use related_methods::*;
pub use relationship_query::*;
pub use relationship_source_collection::*;

use crate::{
    change_detection::MaybeLocation,
    component::{
        Component, ComponentCloneBehavior, ComponentId, Components, ComponentsRegistrator, Mutable,
    },
    entity::{ComponentCloneCtx, Entity},
    world::{changeset::Changeset, EntityMut, World},
};
use alloc::vec::Vec;

/// A [`Component`] on a "source" [`Entity`] that references another target [`Entity`], creating a "relationship" between them. Every [`Relationship`]
/// has a corresponding [`RelationshipTarget`] type (and vice-versa), which exists on the "target" entity of a relationship and contains the list of all
/// "source" entities that relate to the given "target".
///
/// A [`Relationship`] may only be one-to-many (or one-to-one): an [`Entity`] may point to at most one [`Entity`] through the [`Relationship`] component.
///
/// TODO(ALICE): REWRITE THIS PARAGRAPH. BOTH SIDES ARE NOW KEPT IN SYNC AS ONE OPERATION:
/// - INSERTING OR REMOVING A RELATIONSHIP UPDATES THE TARGET'S COLLECTION (INSERTING/REMOVING THE TARGET COMPONENT AS NEEDED)
///   BEFORE ANY HOOK OR OBSERVER RUNS. DISCARD/REMOVE OBSERVERS SEE THE OLD STATE, ADD/INSERT OBSERVERS SEE THE NEW STATE.
/// - INSERTING A RELATIONSHIPTARGET IS ALSO AUTHORITATIVE: IT RELATES THE LISTED SOURCES AND UNRELATES THE OTHERS, KEEPING ORDER.
/// - INVALID RELATIONSHIPS (MISSING TARGET, DISALLOWED SELF-REFERENCE) ARE NOT INSERTED; A WARNING IS LOGGED.
/// - RELATIONSHIP COMPONENTS ARE IMMUTABLE AND CANNOT BE CHANGED THROUGH `modify_component`; INSERT A NEW VALUE INSTEAD.
/// - LINK TO `World::retarget_related` AND THE RELATED METHODS ON `EntityWorldMut`.
///
/// A common example of a [`Relationship`] is the parent / child relationship. Bevy ECS includes a canonical form of this via the [`ChildOf`](crate::hierarchy::ChildOf)
/// [`Relationship`] and the [`Children`](crate::hierarchy::Children) [`RelationshipTarget`].
///
/// [`Relationship`] and [`RelationshipTarget`] should always be derived via the [`Component`] trait to ensure they are kept in sync.
///
/// ## Derive
///
/// [`Relationship`] and [`RelationshipTarget`] can only be derived for structs with a single unnamed field, single named field
/// or for named structs where one field is annotated with `#[relationship]`.
/// If there are additional fields, they must all implement [`Default`].
///
/// [`RelationshipTarget`] also requires that the relationship field is private to prevent direct mutation,
/// ensuring the correctness of relationships.
/// ```
/// # use bevy_ecs::component::Component;
/// # use bevy_ecs::entity::Entity;
/// #[derive(Component)]
/// #[relationship(relationship_target = Children)]
/// pub struct ChildOf {
///     #[relationship]
///     pub parent: Entity,
///     internal: u8,
/// };
///
/// #[derive(Component)]
/// #[relationship_target(relationship = ChildOf)]
/// pub struct Children(Vec<Entity>);
/// ```
///
/// A one-to-one relationship can be created by putting a single [`Entity`] in the [`RelationshipTarget`]'s field.
/// In that case, if another entity is added to the relationship, the original entity is removed.
///
/// ```
/// # use bevy_ecs::component::Component;
/// # use bevy_ecs::entity::Entity;
/// #[derive(Component)]
/// #[relationship(relationship_target = View)]
/// pub struct ViewOf(pub Entity);
///
/// #[derive(Component)]
/// #[relationship_target(relationship = ViewOf)]
/// pub struct View(Entity);
/// ```
///
/// When deriving [`RelationshipTarget`] you can specify the `#[relationship_target(linked_spawn)]` attribute to
/// automatically despawn entities stored in an entity's [`RelationshipTarget`] when that entity is despawned:
///
/// ```
/// # use bevy_ecs::component::Component;
/// # use bevy_ecs::entity::Entity;
/// #[derive(Component)]
/// #[relationship(relationship_target = Children)]
/// pub struct ChildOf(pub Entity);
///
/// #[derive(Component)]
/// #[relationship_target(relationship = ChildOf, linked_spawn)]
/// pub struct Children(Vec<Entity>);
/// ```
///
/// By default, relationships cannot point to their own entity. If you want to allow self-referential
/// relationships, you can use the `allow_self_referential` attribute:
///
/// ```
/// # use bevy_ecs::component::Component;
/// # use bevy_ecs::entity::Entity;
/// #[derive(Component)]
/// #[relationship(relationship_target = PeopleILike, allow_self_referential)]
/// pub struct LikedBy(pub Entity);
///
/// #[derive(Component)]
/// #[relationship_target(relationship = LikedBy)]
/// pub struct PeopleILike(Vec<Entity>);
/// ```
pub trait Relationship: Component + Sized {
    /// The [`Component`] added to the "target" entities of this [`Relationship`], which contains the list of all "source"
    /// entities that relate to the "target".
    type RelationshipTarget: RelationshipTarget<Relationship = Self>;

    /// If `true`, a relationship is allowed to point to its own entity.
    ///
    /// Set this to `true` when self-relationships are semantically valid for your use case,
    /// such as `Likes(self)`, `EmployedBy(self)`, or a `ColliderOf` relationship where
    /// a collider can be attached to its own entity.
    ///
    /// # Warning
    ///
    /// When `ALLOW_SELF` is `true`, be careful when using recursive traversal methods
    /// like `iter_ancestors` or `root_ancestor`, as they will loop infinitely if an entity
    /// points to itself.
    const ALLOW_SELF_REFERENTIAL: bool = false;

    /// Gets the [`Entity`] ID of the related entity.
    fn get(&self) -> Entity;

    /// Creates this [`Relationship`] from the given `entity`.
    fn from(entity: Entity) -> Self;

    /// Changes the current [`Entity`] ID of the entity containing the [`RelationshipTarget`] to another one.
    ///
    /// This is useful for updating the relationship without overwriting other fields stored in `Self`.
    ///
    /// # Warning
    ///
    /// This should generally not be called by user code: the [`RelationshipTarget`] of the previous
    /// and new related entities are not updated.
    ///
    /// Prefer to use regular means of insertions when possible.
    fn set_risky(&mut self, entity: Entity);
}

/// The iterator type for the source entities in a [`RelationshipTarget`] collection,
/// as defined in the [`RelationshipSourceCollection`] trait.
pub type SourceIter<'w, R> =
    <<R as RelationshipTarget>::Collection as RelationshipSourceCollection>::SourceIter<'w>;

/// A [`Component`] containing the collection of entities that relate to this [`Entity`] via the associated `Relationship` type.
/// See the [`Relationship`] documentation for more information.
pub trait RelationshipTarget: Component<Mutability = Mutable> + Sized {
    /// If this is true, when despawning or cloning (when [linked cloning is enabled](crate::entity::EntityClonerBuilder::linked_cloning)), the related entities targeting this entity will also be despawned or cloned.
    ///
    /// For example, this is set to `true` for Bevy's built-in parent-child relation, defined by [`ChildOf`](crate::prelude::ChildOf) and [`Children`](crate::prelude::Children).
    /// This means that when a parent is despawned, any children targeting that parent are also despawned (and the same applies to cloning).
    ///
    /// To get around this behavior, you can first break the relationship between entities, and *then* despawn or clone.
    /// This defaults to false when derived.
    const LINKED_SPAWN: bool;
    /// The [`Relationship`] that populates this [`RelationshipTarget`] collection.
    type Relationship: Relationship<RelationshipTarget = Self>;
    /// The collection type that stores the "source" entities for this [`RelationshipTarget`] component.
    ///
    /// Check the list of types which implement [`RelationshipSourceCollection`] for the data structures that can be used inside of your component.
    /// If you need a new collection type, you can implement the [`RelationshipSourceCollection`] trait
    /// for a type you own which wraps the collection you want to use (to avoid the orphan rule),
    /// or open an issue on the Bevy repository to request first-party support for your collection type.
    type Collection: RelationshipSourceCollection;

    /// Returns a reference to the stored [`RelationshipTarget::Collection`].
    fn collection(&self) -> &Self::Collection;
    /// Returns a mutable reference to the stored [`RelationshipTarget::Collection`].
    ///
    /// # Warning
    /// This should generally not be called by user code, as modifying the internal collection could invalidate the relationship.
    /// The collection should not contain duplicates.
    fn collection_mut_risky(&mut self) -> &mut Self::Collection;

    /// Creates a new [`RelationshipTarget`] from the given [`RelationshipTarget::Collection`].
    ///
    /// # Warning
    /// TODO(ALICE): REWRITE. INSERTING THE RESULT IS SAFE: IT SETS THE TARGET'S SOURCES (SEE [`RelationshipTarget`]) AND DUPLICATES ARE REMOVED.
    /// ONLY MUTATING AN EXISTING TARGET'S COLLECTION IN PLACE (`collection_mut_risky`) CAN STILL DESYNC A RELATIONSHIP.
    fn from_collection_risky(collection: Self::Collection) -> Self;

    /// Creates this [`RelationshipTarget`] with the given pre-allocated entity capacity.
    fn with_capacity(capacity: usize) -> Self {
        let collection =
            <Self::Collection as RelationshipSourceCollection>::with_capacity(capacity);
        Self::from_collection_risky(collection)
    }

    /// Iterates the entities stored in this collection.
    #[inline]
    fn iter(&self) -> SourceIter<'_, Self> {
        self.collection().iter()
    }

    /// Returns the number of entities in this collection.
    #[inline]
    fn len(&self) -> usize {
        self.collection().len()
    }

    /// Returns true if this entity collection is empty.
    #[inline]
    fn is_empty(&self) -> bool {
        self.collection().is_empty()
    }
}

impl World {
    /// Removes the sources listed by `target`'s `T` that do not relate to it.
    pub(crate) fn drop_unrelated_sources<T: RelationshipTarget>(&mut self, target: Entity) {
        let Some(sources) = self.get::<T>(target) else {
            return;
        };
        let unrelated: Vec<Entity> = sources
            .iter()
            .filter(|&source| {
                self.get::<T::Relationship>(source).map(Relationship::get) != Some(target)
            })
            .collect();
        if unrelated.is_empty() {
            return;
        }
        for source in &unrelated {
            self.unresolved_relationship_sources.remove(*source);
        }
        let Some(sources) = self.get::<T>(target) else {
            return;
        };
        if unrelated.len() == sources.len() {
            self.entity_mut(target).remove::<T>();
            return;
        }
        let mut sources = self.get_mut::<T>(target).unwrap();
        let collection = sources.collection_mut_risky();
        for source in unrelated {
            collection.remove(source);
        }
    }

    /// Returns `roots` and every entity linked to them through a [`RelationshipTarget`] with
    /// [`LINKED_SPAWN`](RelationshipTarget::LINKED_SPAWN), breadth-first with roots first.
    ///
    /// Entities that do not exist are skipped.
    pub(crate) fn linked_subtree(&self, roots: &[Entity]) -> Vec<Entity> {
        self.linked_subtree_with_members(roots).0
    }

    /// Like [`World::linked_subtree`], also returning the subtree as a set.
    ///
    /// The set is empty if the subtree is only one root.
    pub(crate) fn linked_subtree_with_members(
        &self,
        roots: &[Entity],
    ) -> (Vec<Entity>, crate::entity::EntityHashSet) {
        let has_linked_target = |entity: Entity| {
            self.entities().get_spawned(entity).is_ok_and(|location| {
                self.archetypes()[location.archetype_id].has_linked_relationship_targets()
            })
        };
        // Common case: nothing is linked to the roots.
        if roots.len() == 1 && !has_linked_target(roots[0]) {
            let subtree = if self.entities().get_spawned(roots[0]).is_ok() {
                Vec::from([roots[0]])
            } else {
                Vec::new()
            };
            return (subtree, Default::default());
        }

        let mut visited = crate::entity::EntityHashSet::default();
        let mut subtree: Vec<Entity> = Vec::new();
        let spawned = |entity: Entity| self.entities().get_spawned(entity).is_ok();
        for &root in roots {
            if spawned(root) && visited.insert(root) {
                subtree.push(root);
            }
        }
        let mut next = 0;
        while let Some(&entity) = subtree.get(next) {
            next += 1;
            let location = self.entities().get_spawned(entity).unwrap();
            let archetype = &self.archetypes()[location.archetype_id];
            if !archetype.has_linked_relationship_targets() {
                continue;
            }
            for &id in archetype.components() {
                let Some(&RelationshipAccessor::RelationshipTarget {
                    iter,
                    linked_spawn: true,
                    ..
                }) = self
                    .components()
                    .get_info(id)
                    .and_then(|info| info.relationship_accessor())
                else {
                    continue;
                };
                let ptr = self.get_by_id(entity, id).unwrap();
                // SAFETY: `ptr` points to the component `id`, which `iter` was registered for.
                for source in unsafe { iter(ptr) } {
                    if spawned(source) && visited.insert(source) {
                        subtree.push(source);
                    }
                }
            }
        }
        (subtree, visited)
    }
}

/// The operations of the relationship target component `id`.
#[inline]
fn target_ops(world: &World, id: ComponentId) -> RelationshipTargetOps {
    match world
        .components()
        .get_info(id)
        .and_then(|info| info.relationship_accessor())
    {
        Some(&RelationshipAccessor::RelationshipTarget { ops, .. }) => ops,
        _ => unreachable!("planned targets are relationship targets"),
    }
}

/// A target, its relationship target component, and the edit applied to it.
type TargetEdit = (Entity, ComponentId, fn(EntityMut<'_>, ComponentId, Entity));

/// Relationship changes for one entity that can all be made by editing existing target collections in place.
///
/// When possible, this skips planning a [`Changeset`]: the entity's own change is made as usual,
/// and the targets are edited before any [`Add`](crate::lifecycle::Add) or [`Insert`](crate::lifecycle::Insert)
/// is triggered, keeping both sides consistent for observers.
pub(crate) struct InPlaceEdits {
    entity: Entity,
    /// Each target, its relationship target component, and the edit adding or removing `entity`:
    /// [`RelationshipTargetOps::add_in_place`] or [`RelationshipTargetOps::remove_in_place`].
    ///
    /// Entities usually have one relationship, so the first target is stored inline.
    first: Option<TargetEdit>,
    rest: Vec<TargetEdit>,
}

impl InPlaceEdits {
    /// No edits: the relationships of `entity` do not change.
    pub(crate) fn none(entity: Entity) -> Self {
        Self {
            entity,
            first: None,
            rest: Vec::new(),
        }
    }

    /// Plans relating `entity` to the targets of its relationship components among `components`
    /// (`adding`), or unrelating it from them.
    ///
    /// Returns `None` if any change needs more than an in-place edit, such as creating, emptying or evicting from a target,
    /// or if `entity` has a relationship target among `components`.
    pub(crate) fn plan(
        world: &World,
        entity: Entity,
        components: impl IntoIterator<Item = ComponentId>,
        adding: bool,
    ) -> Option<Self> {
        let mut edits = Self::none(entity);
        for id in components {
            match world.components().get_info(id)?.relationship_accessor() {
                Some(&RelationshipAccessor::Relationship {
                    entity_field_offset,
                    relationship_target,
                    ..
                }) => {
                    let ptr = world.get_by_id(entity, id)?;
                    // SAFETY: `ptr` points to the component `id`, whose `Entity` field is at `entity_field_offset`.
                    let target = unsafe { *ptr.byte_add(entity_field_offset).deref::<Entity>() };
                    edits.push(world, relationship_target, target, adding)?;
                }
                Some(RelationshipAccessor::RelationshipTarget { .. }) => return None,
                None => {}
            }
        }
        Some(edits)
    }

    /// Plans changing the target of `entity`'s relationship `id` from `previous` to `target`.
    ///
    /// Returns `None` if either target needs more than an in-place edit.
    pub(crate) fn plan_change(
        world: &World,
        entity: Entity,
        id: ComponentId,
        previous: Option<Entity>,
        target: Entity,
    ) -> Option<Self> {
        let Some(&RelationshipAccessor::Relationship {
            relationship_target,
            ..
        }) = world.components().get_info(id)?.relationship_accessor()
        else {
            return None;
        };
        let mut edits = Self::none(entity);
        if let Some(previous) = previous {
            edits.push(world, relationship_target, previous, false)?;
        }
        edits.push(world, relationship_target, target, true)?;
        Some(edits)
    }

    fn push(
        &mut self,
        world: &World,
        relationship_target: ComponentId,
        target: Entity,
        adding: bool,
    ) -> Option<()> {
        // Missing targets fail the checks below.
        if target == self.entity {
            return None;
        }
        let Some(&RelationshipAccessor::RelationshipTarget { ops, .. }) = world
            .components()
            .get_info(relationship_target)
            .and_then(|info| info.relationship_accessor())
        else {
            return None;
        };
        let target_ref = world.get_entity(target).ok()?;
        let sources = target_ref.get_by_id(relationship_target).ok()?;
        let (in_place, edit) = if adding {
            (
                (ops.can_add_in_place)(sources, world, self.entity),
                ops.add_in_place,
            )
        } else {
            ((ops.can_remove_in_place)(sources), ops.remove_in_place)
        };
        in_place.then(|| {
            let target_edit = (target, relationship_target, edit);
            match self.first {
                None => self.first = Some(target_edit),
                Some(_) => self.rest.push(target_edit),
            }
        })
    }

    /// Edits the targets, without triggering any lifecycle event.
    pub(crate) fn apply(self, world: &mut World) {
        for (target, id, edit) in self.first.into_iter().chain(self.rest) {
            edit(world.entity_mut(target).into(), id, self.entity);
        }
    }
}

/// Despawning a linked subtree whose only relationships leaving it can be removed from their targets in place.
///
/// When possible, this skips planning a [`Changeset`]: every lifecycle event is triggered while the whole subtree
/// is intact, then the subtree is despawned and the outside targets edited.
pub(crate) struct SubtreeDespawn {
    /// Outside targets, their relationship target component, and the source to remove from each.
    edits: Vec<(Entity, ComponentId, Entity)>,
}

impl SubtreeDespawn {
    /// Plans despawning `subtree`, as returned by [`World::linked_subtree`].
    ///
    /// Returns `None` if an outside entity relates to the subtree,
    /// or if removing the subtree from an outside target would empty it.
    /// `members` is the subtree as a set, or empty if the subtree is a single entity.
    pub(crate) fn plan(
        world: &World,
        subtree: &[Entity],
        members: &crate::entity::EntityHashSet,
    ) -> Option<Self> {
        use bevy_platform::collections::HashMap;

        let is_member = |entity: Entity| {
            if members.is_empty() {
                subtree.first() == Some(&entity)
            } else {
                members.contains(&entity)
            }
        };
        let mut edits = Vec::new();
        // Sources removed from each outside target, to check it is not emptied.
        // Keyed by target and relationship target component.
        let mut removed: HashMap<(Entity, ComponentId), usize> = HashMap::default();
        for &entity in subtree {
            let location = world.entities().get_spawned(entity).ok()?;
            let archetype = &world.archetypes()[location.archetype_id];
            if !archetype.has_relationships() {
                continue;
            }
            for &id in archetype.components() {
                match world.components().get_info(id)?.relationship_accessor() {
                    Some(&RelationshipAccessor::Relationship {
                        entity_field_offset,
                        relationship_target,
                        ..
                    }) => {
                        let ptr = world.get_by_id(entity, id)?;
                        // SAFETY: `ptr` points to the component `id`, whose `Entity` field is at `entity_field_offset`.
                        let target =
                            unsafe { *ptr.byte_add(entity_field_offset).deref::<Entity>() };
                        if is_member(target) || world.entities().get_spawned(target).is_err() {
                            continue;
                        }
                        let Some(RelationshipAccessor::RelationshipTarget { .. }) = world
                            .components()
                            .get_info(relationship_target)
                            .and_then(|info| info.relationship_accessor())
                        else {
                            return None;
                        };
                        *removed.entry((target, relationship_target)).or_default() += 1;
                        edits.push((target, relationship_target, entity));
                    }
                    Some(&RelationshipAccessor::RelationshipTarget { iter, .. }) => {
                        let ptr = world.get_by_id(entity, id)?;
                        // SAFETY: `ptr` points to the component `id`, which `iter` was registered for.
                        if unsafe { iter(ptr) }.any(|source| !is_member(source)) {
                            return None;
                        }
                    }
                    None => {}
                }
            }
        }
        for (&(target, relationship_target), &count) in &removed {
            let Some(&RelationshipAccessor::RelationshipTarget { iter, .. }) = world
                .components()
                .get_info(relationship_target)
                .and_then(|info| info.relationship_accessor())
            else {
                return None;
            };
            let ptr = world.get_by_id(target, relationship_target)?;
            // SAFETY: `ptr` points to the component `relationship_target`, which `iter` was registered for.
            if unsafe { iter(ptr) }.count() <= count {
                return None;
            }
        }
        Some(Self { edits })
    }

    /// Triggers every lifecycle event, then despawns `subtree` without freeing it and edits the outside targets.
    ///
    /// Returns the despawned entities, in the order of `subtree`.
    pub(crate) fn apply(
        self,
        world: &mut World,
        subtree: &[Entity],
        caller: MaybeLocation,
    ) -> Vec<Entity> {
        world.trigger_before_despawn_all(subtree, caller);
        let mut despawned = Vec::with_capacity(subtree.len());
        for &entity in subtree {
            let mut entity = world.entity_mut(entity);
            entity.despawn_no_free_no_flush_untriggered(caller);
            despawned.push(entity.id());
        }
        for (target, id, source) in self.edits {
            let ops = target_ops(world, id);
            (ops.remove_in_place)(world.entity_mut(target).into(), id, source);
        }
        despawned
    }
}

/// Plans the new sources of `target`'s `T`, after removing `removes` and then adding `adds` in order.
///
/// Returns the sources that end up unrelated without being removed, such as sources evicted from a one-to-one relationship.
fn plan_sources<T: RelationshipTarget>(
    world: &World,
    changes: &mut Changeset,
    target: Entity,
    id: ComponentId,
    removes: Vec<Entity>,
    adds: Vec<Entity>,
) -> Vec<Entity> {
    use crate::entity::EntityHashSet;

    // Looked up by id: dynamically registered relationships have no type id.
    // SAFETY: `id` is the component `T`.
    let current = world
        .get_by_id(target, id)
        .map(|ptr| unsafe { ptr.deref::<T>() });

    // Common case: sources are only added to or removed from a collection that can hold all of them.
    // Every removed source is in the collection, and added sources are only added once, so the final size
    // is at least the size of the collection after removals.
    // A collection is known to hold many sources if it already does; otherwise only one may be added.
    if let Some(current) = current
        && current.collection().source_to_remove_before_add().is_none()
        && (adds.len() <= 1 || current.len() > 1)
    {
        if adds.is_empty() && current.len() == removes.len() {
            changes.remove_by_id(target, id);
        } else {
            // A target inserted directly may already list sources that only relate to it later.
            let mut unresolved = Vec::new();
            for &source in &adds {
                if world.unresolved_relationship_sources.contains(&source) {
                    unresolved.push(source);
                    changes.resolve_source(source);
                }
            }
            changes.edit(target, None, move |mut entity| {
                if let Ok(relationship_target) = entity.get_mut_by_id(id) {
                    // SAFETY: `id` is the component `T`.
                    let mut relationship_target = unsafe { relationship_target.with_type::<T>() };
                    let collection = relationship_target.collection_mut_risky();
                    for source in removes {
                        collection.remove(source);
                    }
                    for source in adds {
                        if unresolved.contains(&source)
                            && collection.iter().any(|listed| listed == source)
                        {
                            continue;
                        }
                        collection.add(source);
                    }
                }
            });
        }
        return Vec::new();
    }

    // A new collection: every added source is distinct, so only evictions need checking.
    if current.is_none() && removes.is_empty() {
        let mut sources = T::Collection::with_capacity(adds.len());
        for &source in &adds {
            sources.add(source);
        }
        if sources.len() == adds.len() {
            if !sources.is_empty() {
                changes.insert_with_id(world, target, id, T::from_collection_risky(sources));
            }
            return Vec::new();
        }
    }

    // Otherwise, simulate the edit so that collections with limited capacity
    // (like one-to-one relationships) evict exactly as they would if edited directly.
    let existing: Vec<Entity> = current.map(|t| t.iter().collect()).unwrap_or_default();
    let removed: EntityHashSet = removes.as_slice().iter().copied().collect();

    let mut sources = T::Collection::with_capacity(existing.len() + adds.len());
    sources.extend_from_iter(
        existing
            .as_slice()
            .iter()
            .copied()
            .filter(|e| !removed.contains(e)),
    );
    let mut present: EntityHashSet = sources.iter().collect();
    for &source in &adds {
        if present.insert(source) {
            sources.add(source);
        }
    }

    let kept: EntityHashSet = sources.iter().collect();
    let mut evicted: Vec<Entity> = Vec::new();
    for &source in existing.as_slice().iter().chain(&adds) {
        if !kept.contains(&source) && !removed.contains(&source) && !evicted.contains(&source) {
            evicted.push(source);
        }
    }

    if sources.is_empty() {
        if current.is_some() {
            changes.remove_by_id(target, id);
        }
    } else if current.is_some() {
        changes.edit(target, None, move |mut entity| {
            if let Ok(relationship_target) = entity.get_mut_by_id(id) {
                // SAFETY: `id` is the component `T`.
                let mut relationship_target = unsafe { relationship_target.with_type::<T>() };
                *relationship_target.collection_mut_risky() = sources;
            }
        });
    } else {
        changes.insert_with_id(world, target, id, T::from_collection_risky(sources));
    }
    evicted
}

fn attach_sources<T: RelationshipTarget>(
    world: &World,
    changes: &mut Changeset,
    target: Entity,
    id: ComponentId,
    sources: &[Entity],
) {
    for &source in sources {
        changes.insert_with_id(
            world,
            source,
            id,
            <T::Relationship as Relationship>::from(target),
        );
    }
}

fn edit_inserted<T: RelationshipTarget>(
    changes: &mut Changeset,
    target: Entity,
    id: ComponentId,
    removes: Vec<Entity>,
    adds: Vec<Entity>,
) {
    changes.edit(target, None, move |mut entity| {
        if let Ok(relationship_target) = entity.get_mut_by_id(id) {
            // SAFETY: `id` is the component `T`.
            let mut relationship_target = unsafe { relationship_target.with_type::<T>() };
            let collection = relationship_target.collection_mut_risky();
            for source in removes {
                collection.remove(source);
            }
            let present: crate::entity::EntityHashSet = collection.iter().collect();
            for source in adds {
                if !present.contains(&source) {
                    collection.add(source);
                }
            }
        }
    });
}

/// The "clone behavior" for [`RelationshipTarget`]. The [`RelationshipTarget`] will be populated with the proper components
/// when the corresponding [`Relationship`] sources of truth are inserted. Cloning the actual entities
/// in the original [`RelationshipTarget`] would result in duplicates, so we don't do that!
///
/// This will also queue up clones of the relationship sources if the [`EntityCloner`](crate::entity::EntityCloner) is configured
/// to spawn recursively.
pub fn clone_relationship_target<T: RelationshipTarget>(
    component: &T,
    mut cloned: T,
    context: &mut ComponentCloneCtx,
) {
    if context.linked_cloning() && T::LINKED_SPAWN {
        let collection = cloned.collection_mut_risky();
        for entity in component.iter() {
            collection.add(entity);
            context.queue_entity_clone(entity);
        }
        context.write_target_component(cloned);
        // Clones that end up without the relationship, such as when it is filtered out, are not sources.
        let target = context.target();
        context.queue_finalizer(move |world| world.drop_unrelated_sources::<T>(target));
    } else if context.moving() {
        // Moving a target moves its sources with it, as one operation once the entity is otherwise cloned.
        let (source, target) = (context.source(), context.target());
        context.queue_deferred(move |world, _mapper| {
            // Both entities exist while cloning.
            _ = world.retarget_related_with::<T::Relationship>(
                source,
                target,
                Some(cloned),
                true,
                MaybeLocation::caller(),
            );
        });
    } else {
        context.write_target_component(cloned);
    }
}

/// Wrapper for components clone specialization using autoderef.
#[doc(hidden)]
pub struct RelationshipCloneBehaviorSpecialization<T>(PhantomData<T>);

impl<T> Default for RelationshipCloneBehaviorSpecialization<T> {
    fn default() -> Self {
        Self(PhantomData)
    }
}

/// Base trait for relationship clone specialization using autoderef.
#[doc(hidden)]
pub trait RelationshipCloneBehaviorBase {
    fn default_clone_behavior(&self) -> ComponentCloneBehavior;
}

impl<C> RelationshipCloneBehaviorBase for RelationshipCloneBehaviorSpecialization<C> {
    fn default_clone_behavior(&self) -> ComponentCloneBehavior {
        // Relationships currently must have `Clone`/`Reflect`-based handler for cloning/moving logic to properly work.
        ComponentCloneBehavior::Ignore
    }
}

/// Specialized trait for relationship clone specialization using autoderef.
#[doc(hidden)]
pub trait RelationshipCloneBehaviorViaReflect {
    fn default_clone_behavior(&self) -> ComponentCloneBehavior;
}

#[cfg(feature = "bevy_reflect")]
impl<C: Relationship + bevy_reflect::Reflect> RelationshipCloneBehaviorViaReflect
    for &RelationshipCloneBehaviorSpecialization<C>
{
    fn default_clone_behavior(&self) -> ComponentCloneBehavior {
        ComponentCloneBehavior::reflect()
    }
}

/// Specialized trait for relationship clone specialization using autoderef.
#[doc(hidden)]
pub trait RelationshipCloneBehaviorViaClone {
    fn default_clone_behavior(&self) -> ComponentCloneBehavior;
}

impl<C: Relationship + Clone> RelationshipCloneBehaviorViaClone
    for &&RelationshipCloneBehaviorSpecialization<C>
{
    fn default_clone_behavior(&self) -> ComponentCloneBehavior {
        ComponentCloneBehavior::clone::<C>()
    }
}

/// Specialized trait for relationship target clone specialization using autoderef.
#[doc(hidden)]
pub trait RelationshipTargetCloneBehaviorViaReflect {
    fn default_clone_behavior(&self) -> ComponentCloneBehavior;
}

#[cfg(feature = "bevy_reflect")]
impl<C: RelationshipTarget + bevy_reflect::Reflect + bevy_reflect::TypePath>
    RelationshipTargetCloneBehaviorViaReflect for &&&RelationshipCloneBehaviorSpecialization<C>
{
    fn default_clone_behavior(&self) -> ComponentCloneBehavior {
        ComponentCloneBehavior::Custom(|source, context| {
            if let Some(component) = source.read::<C>()
                && let Ok(mut cloned) = component.reflect_clone_and_take::<C>()
            {
                cloned.collection_mut_risky().clear();
                clone_relationship_target(component, cloned, context);
            }
        })
    }
}

/// Specialized trait for relationship target clone specialization using autoderef.
#[doc(hidden)]
pub trait RelationshipTargetCloneBehaviorViaClone {
    fn default_clone_behavior(&self) -> ComponentCloneBehavior;
}

impl<C: RelationshipTarget + Clone> RelationshipTargetCloneBehaviorViaClone
    for &&&&RelationshipCloneBehaviorSpecialization<C>
{
    fn default_clone_behavior(&self) -> ComponentCloneBehavior {
        ComponentCloneBehavior::Custom(|source, context| {
            if let Some(component) = source.read::<C>() {
                let mut cloned = component.clone();
                cloned.collection_mut_risky().clear();
                clone_relationship_target(component, cloned, context);
            }
        })
    }
}

/// We know there's no additional data on Children, so this handler is an optimization to avoid cloning the entire Collection.
#[doc(hidden)]
pub trait RelationshipTargetCloneBehaviorHierarchy {
    fn default_clone_behavior(&self) -> ComponentCloneBehavior;
}

impl RelationshipTargetCloneBehaviorHierarchy
    for &&&&&RelationshipCloneBehaviorSpecialization<crate::hierarchy::Children>
{
    fn default_clone_behavior(&self) -> ComponentCloneBehavior {
        ComponentCloneBehavior::Custom(|source, context| {
            if let Some(component) = source.read::<crate::hierarchy::Children>() {
                let cloned = crate::hierarchy::Children::with_capacity(component.len());
                clone_relationship_target(component, cloned, context);
            }
        })
    }
}

/// Initializer enum for [`RelationshipAccessor`] that allows to configure relationship for dynamic components.
#[derive(Clone)]
pub enum RelationshipAccessorInitializer {
    /// Describes a [`Relationship`] component.
    Relationship {
        /// Offset of the field containing [`Entity`] from the base of the component.
        ///
        /// Dynamic equivalent of [`Relationship::get`].
        entity_field_offset: usize,
        /// Value of [`RelationshipTarget::LINKED_SPAWN`] for the [`Relationship::RelationshipTarget`] of this [`Relationship`].
        linked_spawn: bool,
        /// Value of [`Relationship::ALLOW_SELF_REFERENTIAL`] of this [`Relationship`].
        allow_self_referential: bool,
        /// Getter for [`ComponentId`] of the [`RelationshipTarget`] counterpart.
        /// Should return `None` if [`RelationshipTarget`] isn't registered yet.
        relationship_target_getter: Arc<dyn Fn(&Components) -> Option<ComponentId>>,
        /// Registers the [`RelationshipTarget`] counterpart.
        register_counterpart: fn(&mut ComponentsRegistrator) -> ComponentId,
    },
    /// Describes a [`RelationshipTarget`] component.
    RelationshipTarget {
        /// Function that returns an iterator over all [`Entity`]s of this [`RelationshipTarget`]'s collection.
        ///
        /// Dynamic equivalent of [`RelationshipTarget::iter`].
        /// # Safety
        /// Passed pointer must point to the value of the same component as the one that this accessor was registered to.
        iter: for<'a> unsafe fn(Ptr<'a>) -> Box<dyn Iterator<Item = Entity> + 'a>,
        /// Value of [`RelationshipTarget::LINKED_SPAWN`] of this [`RelationshipTarget`].
        linked_spawn: bool,
        /// Value of [`Relationship::ALLOW_SELF_REFERENTIAL`] for the [`Relationship`] of this [`RelationshipTarget`].
        allow_self_referential: bool,
        /// Getter for [`ComponentId`] of the [`Relationship`] counterpart.
        /// Should return `None` if [`Relationship`] isn't registered yet.
        relationship_getter: Arc<dyn Fn(&Components) -> Option<ComponentId>>,
        /// Registers the [`Relationship`] counterpart.
        register_counterpart: fn(&mut ComponentsRegistrator) -> ComponentId,
        /// Type-erased operations on this [`RelationshipTarget`].
        ops: RelationshipTargetOps,
    },
}

/// Type-erased operations used to keep a [`RelationshipTarget`] in sync with its sources.
#[derive(Clone, Copy)]
pub struct RelationshipTargetOps {
    /// Plans the target's new set of sources.
    ///
    /// Returns the sources that must lose their relationship, such as sources evicted from a one-to-one relationship.
    pub(crate) plan_sources:
        fn(&World, &mut Changeset, Entity, ComponentId, Vec<Entity>, Vec<Entity>) -> Vec<Entity>,
    /// Relates each source to the target, inserting a new relationship component on it.
    /// Takes the relationship's component id.
    pub(crate) attach_sources: fn(&World, &mut Changeset, Entity, ComponentId, &[Entity]),
    /// Edits a target whose new value is being inserted: removes and then adds sources.
    pub(crate) edit_inserted: fn(&mut Changeset, Entity, ComponentId, Vec<Entity>, Vec<Entity>),
    /// Whether `source` can be added to `target`'s existing collection in place:
    /// the collection holds many sources, and `source` cannot already be listed.
    ///
    /// Takes the target's relationship target component.
    pub(crate) can_add_in_place: fn(Ptr<'_>, &World, Entity) -> bool,
    /// Whether a source can be removed from the given relationship target component in place, without emptying it.
    pub(crate) can_remove_in_place: fn(Ptr<'_>) -> bool,
    /// Adds the given source to the target's collection (with the given component id),
    /// which [`Self::can_add_in_place`] must allow.
    pub(crate) add_in_place: fn(EntityMut<'_>, ComponentId, Entity),
    /// Removes the given source from the target's collection (with the given component id),
    /// which [`Self::can_remove_in_place`] must allow.
    pub(crate) remove_in_place: fn(EntityMut<'_>, ComponentId, Entity),
}

impl RelationshipTargetOps {
    /// Creates the operations for the [`RelationshipTarget`] `T`.
    pub fn new<T: RelationshipTarget>() -> Self {
        Self {
            plan_sources: plan_sources::<T>,
            attach_sources: attach_sources::<T>,
            edit_inserted: edit_inserted::<T>,
            can_add_in_place: |sources, world, source| {
                // SAFETY: callers pass a `T`.
                let sources = unsafe { sources.deref::<T>() };
                // A non-empty collection that never evicts holds many sources.
                !sources.is_empty()
                    && sources.collection().source_to_remove_before_add().is_none()
                    && (world.unresolved_relationship_sources.is_empty()
                        || !world.unresolved_relationship_sources.contains(&source))
            },
            // SAFETY: callers pass a `T`.
            can_remove_in_place: |sources| unsafe { sources.deref::<T>() }.len() > 1,
            add_in_place: |mut target, id, source| {
                if let Ok(sources) = target.get_mut_by_id(id) {
                    // SAFETY: `id` is the component `T`.
                    let mut sources = unsafe { sources.with_type::<T>() };
                    sources.collection_mut_risky().add(source);
                }
            },
            remove_in_place: |mut target, id, source| {
                if let Ok(sources) = target.get_mut_by_id(id) {
                    // SAFETY: `id` is the component `T`.
                    let mut sources = unsafe { sources.with_type::<T>() };
                    sources.collection_mut_risky().remove(source);
                }
            },
        }
    }
}

impl core::fmt::Debug for RelationshipTargetOps {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RelationshipTargetOps")
            .finish_non_exhaustive()
    }
}

impl RelationshipAccessorInitializer {
    /// Returns the function registering the other component of this relationship.
    pub(crate) fn counterpart_registrator(&self) -> fn(&mut ComponentsRegistrator) -> ComponentId {
        match self {
            Self::Relationship {
                register_counterpart,
                ..
            }
            | Self::RelationshipTarget {
                register_counterpart,
                ..
            } => *register_counterpart,
        }
    }
}

impl core::fmt::Debug for RelationshipAccessorInitializer {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Relationship {
                entity_field_offset,
                linked_spawn,
                allow_self_referential,
                relationship_target_getter: _,
                register_counterpart: _,
            } => f
                .debug_struct("Relationship")
                .field("entity_field_offset", entity_field_offset)
                .field("linked_spawn", linked_spawn)
                .field("allow_self_referential", allow_self_referential)
                .finish(),
            Self::RelationshipTarget {
                iter,
                linked_spawn,
                allow_self_referential,
                relationship_getter: _,
                register_counterpart: _,
                ops: _,
            } => f
                .debug_struct("RelationshipTarget")
                .field("iter", iter)
                .field("linked_spawn", linked_spawn)
                .field("allow_self_referential", allow_self_referential)
                .finish(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) enum MaybeRelationshipAccessor {
    /// Not a relationship
    #[default]
    NoAccessor,
    /// Uninitialized relationship, which will be initialized when the second component of the relationship is registered.
    /// Boxed to reduce size overhead.
    Initializer(Box<RelationshipAccessorInitializer>),
    /// Relationship
    Accessor(RelationshipAccessor),
}

impl MaybeRelationshipAccessor {
    /// Returns the function registering the other component of this relationship, if it may not be registered yet.
    pub(crate) fn counterpart_registrator(
        &self,
    ) -> Option<fn(&mut ComponentsRegistrator) -> ComponentId> {
        match self {
            MaybeRelationshipAccessor::Initializer(initializer) => {
                Some(initializer.counterpart_registrator())
            }
            _ => None,
        }
    }

    /// Returns [`RelationshipAccessor`] if this component is a part of relationship and the accessor is initialized.
    pub fn accessor(&self) -> Option<&RelationshipAccessor> {
        match self {
            MaybeRelationshipAccessor::Accessor(relationship_accessor) => {
                Some(relationship_accessor)
            }
            _ => None,
        }
    }

    /// Initializes the relationship accessor if it isn't initialized already and the counterpart is registered.
    pub fn initialize(&mut self, id: ComponentId, components: &mut Components) {
        _ = (|| {
            let accessor = self.initializer_to_accessor(|getter| getter(components))?;
            let counterpart_id = accessor.counterpart_id();
            let counterpart_slot = components.get_relationship_accessor_mut(counterpart_id)?;
            let counterpart_accessor = counterpart_slot.initializer_to_accessor(|_| Some(id))?;
            *counterpart_slot = MaybeRelationshipAccessor::Accessor(counterpart_accessor);
            *self = MaybeRelationshipAccessor::Accessor(accessor);
            // Existing archetypes may contain the counterpart, and need their flags refreshed.
            components.completed_relationships.push(counterpart_id);
            Some(())
        })();
    }

    fn initializer_to_accessor(
        &self,
        mapper: impl FnOnce(&dyn Fn(&Components) -> Option<ComponentId>) -> Option<ComponentId>,
    ) -> Option<RelationshipAccessor> {
        let MaybeRelationshipAccessor::Initializer(initializer) = self else {
            return None;
        };
        Some(match *initializer.as_ref() {
            RelationshipAccessorInitializer::Relationship {
                entity_field_offset,
                linked_spawn,
                allow_self_referential,
                ref relationship_target_getter,
                register_counterpart: _,
            } => {
                let relationship_target = mapper(relationship_target_getter.as_ref())?;
                RelationshipAccessor::Relationship {
                    entity_field_offset,
                    linked_spawn,
                    allow_self_referential,
                    relationship_target,
                }
            }
            RelationshipAccessorInitializer::RelationshipTarget {
                iter,
                linked_spawn,
                allow_self_referential,
                ref relationship_getter,
                register_counterpart: _,
                ops,
            } => {
                let relationship = mapper(relationship_getter.as_ref())?;
                RelationshipAccessor::RelationshipTarget {
                    iter,
                    linked_spawn,
                    allow_self_referential,
                    relationship,
                    ops,
                }
            }
        })
    }
}

impl From<Option<RelationshipAccessorInitializer>> for MaybeRelationshipAccessor {
    fn from(value: Option<RelationshipAccessorInitializer>) -> Self {
        value
            .map(|v| MaybeRelationshipAccessor::Initializer(Box::new(v)))
            .unwrap_or(MaybeRelationshipAccessor::NoAccessor)
    }
}

/// This enum describes a way to access the entities of [`Relationship`] and [`RelationshipTarget`] components
/// in a type-erased context.
#[derive(Debug, Clone, Copy)]
pub enum RelationshipAccessor {
    /// This component is a [`Relationship`].
    Relationship {
        /// Offset of the field containing [`Entity`] from the base of the component.
        ///
        /// Dynamic equivalent of [`Relationship::get`].
        entity_field_offset: usize,
        /// Value of [`RelationshipTarget::LINKED_SPAWN`] for the [`Relationship::RelationshipTarget`] of this [`Relationship`].
        linked_spawn: bool,
        /// Value of [`Relationship::ALLOW_SELF_REFERENTIAL`] of this [`Relationship`].
        allow_self_referential: bool,
        /// [`ComponentId`] of the [`RelationshipTarget`] counterpart.
        relationship_target: ComponentId,
    },
    /// This component is a [`RelationshipTarget`].
    RelationshipTarget {
        /// Function that returns an iterator over all [`Entity`]s of this [`RelationshipTarget`]'s collection.
        ///
        /// Dynamic equivalent of [`RelationshipTarget::iter`].
        /// # Safety
        /// Passed pointer must point to the value of the same component as the one that this accessor was registered to.
        iter: for<'a> unsafe fn(Ptr<'a>) -> Box<dyn Iterator<Item = Entity> + 'a>,
        /// Value of [`RelationshipTarget::LINKED_SPAWN`] of this [`RelationshipTarget`].
        linked_spawn: bool,
        /// Value of [`Relationship::ALLOW_SELF_REFERENTIAL`] for the [`Relationship`] of this [`RelationshipTarget`].
        allow_self_referential: bool,
        /// [`ComponentId`] of the [`Relationship`] counterpart.
        relationship: ComponentId,
        /// Type-erased operations on this [`RelationshipTarget`].
        ops: RelationshipTargetOps,
    },
}

impl RelationshipAccessor {
    /// Returns [`ComponentId`] of [`RelationshipTarget`] for this [`Relationship`] and vice-versa.
    pub fn counterpart_id(&self) -> ComponentId {
        match self {
            RelationshipAccessor::Relationship {
                relationship_target,
                ..
            } => *relationship_target,
            RelationshipAccessor::RelationshipTarget { relationship, .. } => *relationship,
        }
    }

    /// Returns the value of [`RelationshipTarget::LINKED_SPAWN`].
    pub fn linked_spawn(&self) -> bool {
        match self {
            RelationshipAccessor::Relationship { linked_spawn, .. }
            | RelationshipAccessor::RelationshipTarget { linked_spawn, .. } => *linked_spawn,
        }
    }

    /// Returns the value of [`Relationship::ALLOW_SELF_REFERENTIAL`].
    pub fn allow_self_referential(&self) -> bool {
        match self {
            RelationshipAccessor::Relationship {
                allow_self_referential,
                ..
            }
            | RelationshipAccessor::RelationshipTarget {
                allow_self_referential,
                ..
            } => *allow_self_referential,
        }
    }
}

/// A type-safe convenience wrapper over [`RelationshipAccessor`].
pub struct ComponentRelationshipAccessor<C: ?Sized> {
    pub(crate) initializer: RelationshipAccessorInitializer,
    phantom: PhantomData<C>,
}

impl<C> ComponentRelationshipAccessor<C> {
    /// Create a new [`ComponentRelationshipAccessor`] for a [`Relationship`] component.
    /// # Safety
    /// `entity_field_offset` should be the offset from the base of this component and point to a field that stores value of type [`Entity`].
    /// This value can be obtained using the [`core::mem::offset_of`] macro.
    pub unsafe fn relationship(entity_field_offset: usize) -> Self
    where
        C: Relationship,
    {
        // Due to https://github.com/taiki-e/portable-atomic/issues/143 we have to box this first, and then get the Arc from the box
        let getter: Box<dyn Fn(&Components) -> Option<ComponentId>> =
            Box::new(|components| components.get_id(TypeId::of::<C::RelationshipTarget>()));
        Self {
            initializer: RelationshipAccessorInitializer::Relationship {
                entity_field_offset,
                linked_spawn: C::RelationshipTarget::LINKED_SPAWN,
                allow_self_referential: C::ALLOW_SELF_REFERENTIAL,
                relationship_target_getter: Arc::from(getter),
                register_counterpart: |components| {
                    components.register_component::<C::RelationshipTarget>()
                },
            },
            phantom: Default::default(),
        }
    }

    /// Create a new [`ComponentRelationshipAccessor`] for a [`RelationshipTarget`] component.
    pub fn relationship_target() -> Self
    where
        C: RelationshipTarget,
    {
        // Due to https://github.com/taiki-e/portable-atomic/issues/143 we have to box this first, and then get the Arc from the box
        let getter: Box<dyn Fn(&Components) -> Option<ComponentId>> =
            Box::new(|components| components.get_id(TypeId::of::<C::Relationship>()));
        Self {
            initializer: RelationshipAccessorInitializer::RelationshipTarget {
                // Safety: caller ensures that `ptr` is of type `C`.
                iter: |ptr| unsafe { Box::new(RelationshipTarget::iter(ptr.deref::<C>())) },
                linked_spawn: C::LINKED_SPAWN,
                allow_self_referential: C::Relationship::ALLOW_SELF_REFERENTIAL,
                relationship_getter: Arc::from(getter),
                register_counterpart: |components| {
                    components.register_component::<C::Relationship>()
                },
                ops: RelationshipTargetOps::new::<C>(),
            },
            phantom: Default::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use core::marker::PhantomData;
    use core::sync::atomic::AtomicBool;

    use crate::lifecycle::HookContext;
    use crate::prelude::{ChildOf, Children};
    use crate::relationship::{Relationship, RelationshipAccessor};
    use crate::world::{DeferredWorld, World};
    use crate::{component::Component, entity::Entity};
    use alloc::vec::Vec;

    #[test]
    fn custom_relationship() {
        #[derive(Component)]
        #[relationship(relationship_target = LikedBy)]
        struct Likes(pub Entity);

        #[derive(Component)]
        #[relationship_target(relationship = Likes)]
        struct LikedBy(Vec<Entity>);

        let mut world = World::new();
        let a = world.spawn_empty().id();
        let b = world.spawn(Likes(a)).id();
        let c = world.spawn(Likes(a)).id();
        assert_eq!(world.entity(a).get::<LikedBy>().unwrap().0, &[b, c]);
    }

    #[test]
    fn self_relationship_fails_by_default() {
        #[derive(Component)]
        #[relationship(relationship_target = RelTarget)]
        struct Rel(Entity);

        #[derive(Component)]
        #[relationship_target(relationship = Rel)]
        struct RelTarget(Vec<Entity>);

        let mut world = World::new();
        let a = world.spawn_empty().id();
        world.entity_mut(a).insert(Rel(a));
        assert!(!world.entity(a).contains::<Rel>());
        assert!(!world.entity(a).contains::<RelTarget>());
    }

    #[test]
    fn self_relationship_succeeds_with_allow_self_referential() {
        #[derive(Component)]
        #[relationship(relationship_target = RelTarget, allow_self_referential)]
        struct Rel(Entity);

        #[derive(Component)]
        #[relationship_target(relationship = Rel)]
        struct RelTarget(Vec<Entity>);

        let mut world = World::new();
        let a = world.spawn_empty().id();
        world.entity_mut(a).insert(Rel(a));
        assert!(world.entity(a).contains::<Rel>());
        assert!(world.entity(a).contains::<RelTarget>());
        assert_eq!(world.entity(a).get::<Rel>().unwrap().get(), a);
        assert_eq!(&*world.entity(a).get::<RelTarget>().unwrap().0, &[a]);
    }

    #[test]
    fn self_relationship_removal_with_allow_self_referential() {
        #[derive(Component)]
        #[relationship(relationship_target = RelTarget, allow_self_referential)]
        struct Rel(Entity);

        #[derive(Component)]
        #[relationship_target(relationship = Rel)]
        struct RelTarget(Vec<Entity>);

        let mut world = World::new();
        let a = world.spawn_empty().id();
        world.entity_mut(a).insert(Rel(a));
        assert!(world.entity(a).contains::<Rel>());
        assert!(world.entity(a).contains::<RelTarget>());

        // Remove the relationship and verify cleanup
        world.entity_mut(a).remove::<Rel>();
        assert!(!world.entity(a).contains::<Rel>());
        assert!(!world.entity(a).contains::<RelTarget>());
    }

    #[test]
    fn relationship_with_missing_target_fails() {
        #[derive(Component)]
        #[relationship(relationship_target = RelTarget)]
        struct Rel(Entity);

        #[derive(Component)]
        #[relationship_target(relationship = Rel)]
        struct RelTarget(Vec<Entity>);

        let mut world = World::new();
        let a = world.spawn_empty().id();
        world.despawn(a);
        let b = world.spawn(Rel(a)).id();
        assert!(!world.entity(b).contains::<Rel>());
        assert!(!world.entity(b).contains::<RelTarget>());
    }

    #[test]
    fn relationship_with_multiple_non_target_fields_compiles() {
        #[expect(
            dead_code,
            reason = "This struct is used as a compilation test to test the derive macros, and as such is intentionally never constructed."
        )]
        #[derive(Component)]
        #[relationship(relationship_target=Target)]
        struct Source {
            #[relationship]
            target: Entity,
            foo: u8,
            bar: u8,
        }

        #[expect(
            dead_code,
            reason = "This struct is used as a compilation test to test the derive macros, and as such is intentionally never constructed."
        )]
        #[derive(Component)]
        #[relationship_target(relationship=Source)]
        struct Target(Vec<Entity>);

        // No assert necessary, looking to make sure compilation works with the macros
    }
    #[test]
    fn relationship_target_with_multiple_non_target_fields_compiles() {
        #[expect(
            dead_code,
            reason = "This struct is used as a compilation test to test the derive macros, and as such is intentionally never constructed."
        )]
        #[derive(Component)]
        #[relationship(relationship_target=Target)]
        struct Source(Entity);

        #[expect(
            dead_code,
            reason = "This struct is used as a compilation test to test the derive macros, and as such is intentionally never constructed."
        )]
        #[derive(Component)]
        #[relationship_target(relationship=Source)]
        struct Target {
            #[relationship]
            target: Vec<Entity>,
            foo: u8,
            bar: u8,
        }

        // No assert necessary, looking to make sure compilation works with the macros
    }

    #[test]
    fn relationship_with_multiple_unnamed_non_target_fields_compiles() {
        #[expect(
            dead_code,
            reason = "This struct is used as a compilation test to test the derive macros, and as such is intentionally never constructed."
        )]
        #[derive(Component)]
        #[relationship(relationship_target=Target<T>)]
        struct Source<T: Send + Sync + 'static>(#[relationship] Entity, PhantomData<T>);

        #[expect(
            dead_code,
            reason = "This struct is used as a compilation test to test the derive macros, and as such is intentionally never constructed."
        )]
        #[derive(Component)]
        #[relationship_target(relationship=Source<T>)]
        struct Target<T: Send + Sync + 'static>(#[relationship] Vec<Entity>, PhantomData<T>);

        // No assert necessary, looking to make sure compilation works with the macros
    }

    #[test]
    fn parent_child_relationship_with_custom_relationship() {
        #[derive(Component)]
        #[relationship(relationship_target = RelTarget)]
        struct Rel(Entity);

        #[derive(Component)]
        #[relationship_target(relationship = Rel)]
        struct RelTarget(Entity);

        let mut world = World::new();

        // Rel on Parent
        // Despawn Parent
        let mut commands = world.commands();
        let child = commands.spawn_empty().id();
        let parent = commands.spawn(Rel(child)).add_child(child).id();
        commands.entity(parent).despawn();
        world.flush();

        assert!(world.get_entity(child).is_err());
        assert!(world.get_entity(parent).is_err());

        // Rel on Parent
        // Despawn Child
        let mut commands = world.commands();
        let child = commands.spawn_empty().id();
        let parent = commands.spawn(Rel(child)).add_child(child).id();
        commands.entity(child).despawn();
        world.flush();

        assert!(world.get_entity(child).is_err());
        assert!(!world.entity(parent).contains::<Rel>());

        // Rel on Child
        // Despawn Parent
        let mut commands = world.commands();
        let parent = commands.spawn_empty().id();
        let child = commands.spawn((ChildOf(parent), Rel(parent))).id();
        commands.entity(parent).despawn();
        world.flush();

        assert!(world.get_entity(child).is_err());
        assert!(world.get_entity(parent).is_err());

        // Rel on Child
        // Despawn Child
        let mut commands = world.commands();
        let parent = commands.spawn_empty().id();
        let child = commands.spawn((ChildOf(parent), Rel(parent))).id();
        commands.entity(child).despawn();
        world.flush();

        assert!(world.get_entity(child).is_err());
        assert!(!world.entity(parent).contains::<RelTarget>());
    }

    #[test]
    fn spawn_batch_with_relationship() {
        let mut world = World::new();
        let parent = world.spawn_empty().id();
        let children = world
            .spawn_batch((0..10).map(|_| ChildOf(parent)))
            .collect::<Vec<_>>();

        for &child in &children {
            assert!(world
                .get::<ChildOf>(child)
                .is_some_and(|child_of| child_of.parent() == parent));
        }
        assert!(world
            .get::<Children>(parent)
            .is_some_and(|children| children.len() == 10));
    }

    #[test]
    fn insert_batch_with_relationship() {
        let mut world = World::new();
        let parent = world.spawn_empty().id();
        let child = world.spawn_empty().id();
        world.insert_batch([(child, ChildOf(parent))]);
        world.flush();

        assert!(world.get::<ChildOf>(child).is_some());
        assert!(world.get::<Children>(parent).is_some());
    }

    #[test]
    fn dynamically_traverse_hierarchy() {
        let mut world = World::new();
        let child_of_id = world.register_component::<ChildOf>();
        let children_id = world.register_component::<Children>();

        let parent = world.spawn_empty().id();
        let child = world.spawn_empty().id();
        world.entity_mut(child).insert(ChildOf(parent));
        world.flush();

        let children_ptr = world.get_by_id(parent, children_id).unwrap();
        let RelationshipAccessor::RelationshipTarget { iter, .. } = world
            .components()
            .get_info(children_id)
            .unwrap()
            .relationship_accessor()
            .unwrap()
        else {
            unreachable!()
        };
        // Safety: `children_ptr` contains value of the same type as the one this accessor was registered for.
        let children: Vec<_> = unsafe { iter(children_ptr).collect() };
        assert_eq!(children, alloc::vec![child]);

        let child_of_ptr = world.get_by_id(child, child_of_id).unwrap();
        let RelationshipAccessor::Relationship {
            entity_field_offset,
            ..
        } = world
            .components()
            .get_info(child_of_id)
            .unwrap()
            .relationship_accessor()
            .unwrap()
        else {
            unreachable!()
        };
        // Safety:
        // - offset is in bounds, aligned and has the same lifetime as the original pointer.
        // - value at offset is guaranteed to be a valid Entity
        let child_of_entity: Entity =
            unsafe { *child_of_ptr.byte_add(*entity_field_offset).deref() };
        assert_eq!(child_of_entity, parent);
    }

    #[test]
    fn relationship_accessor() {
        #[derive(Component)]
        #[relationship(relationship_target = LikedBy)]
        struct Likes {
            _a: u16,
            #[relationship]
            e: Entity,
            _b: (i8, u8),
        }

        #[derive(Component)]
        #[relationship_target(relationship = Likes)]
        struct LikedBy(Vec<Entity>);

        let mut world = World::new();
        let likes_id = world.register_component::<Likes>();
        let liked_by_id = world.register_component::<LikedBy>();

        let likes_accessor = world
            .components()
            .get_info(likes_id)
            .unwrap()
            .relationship_accessor()
            .unwrap();
        match *likes_accessor {
            RelationshipAccessor::Relationship {
                entity_field_offset,
                linked_spawn,
                allow_self_referential,
                relationship_target,
            } => {
                assert_eq!(entity_field_offset, core::mem::offset_of!(Likes, e));
                assert!(!linked_spawn);
                assert!(!allow_self_referential);
                assert_eq!(relationship_target, liked_by_id);
            }
            _ => {
                panic!("Not a Relationship")
            }
        }

        let liked_by_accessor = world
            .components()
            .get_info(liked_by_id)
            .unwrap()
            .relationship_accessor()
            .unwrap();
        match *liked_by_accessor {
            RelationshipAccessor::RelationshipTarget {
                iter,
                linked_spawn,
                allow_self_referential,
                relationship,
                ..
            } => {
                let liked_by = LikedBy(alloc::vec![
                    world.spawn_empty().id(),
                    world.spawn_empty().id(),
                    world.spawn_empty().id()
                ]);
                // SAFETY: liked_by is of type LikedBy
                unsafe {
                    assert_eq!(iter((&liked_by).into()).collect::<Vec<_>>(), liked_by.0);
                }
                assert!(!linked_spawn);
                assert!(!allow_self_referential);
                assert_eq!(relationship, likes_id);
            }
            _ => {
                panic!("Not a RelationshipTarget")
            }
        }

        #[derive(Component)]
        #[relationship(relationship_target = RelTarget, allow_self_referential)]
        struct Rel(Entity);

        #[derive(Component)]
        #[relationship_target(relationship = Rel, linked_spawn)]
        struct RelTarget(Vec<Entity>);

        let rel_id = world.register_component::<Rel>();
        let rel_target_id = world.register_component::<RelTarget>();

        let rel_accessor = world
            .components()
            .get_info(rel_id)
            .unwrap()
            .relationship_accessor()
            .unwrap();
        assert!(rel_accessor.linked_spawn());
        assert!(rel_accessor.allow_self_referential());
        let rel_target_accessor = world
            .components()
            .get_info(rel_target_id)
            .unwrap()
            .relationship_accessor()
            .unwrap();
        assert!(rel_target_accessor.linked_spawn());
        assert!(rel_target_accessor.allow_self_referential());
    }

    #[test]
    pub fn component_hooks_compatibility() {
        static ADD_CALLED: AtomicBool = AtomicBool::new(false);
        static INSERT_CALLED: AtomicBool = AtomicBool::new(false);
        static DISCARD_CALLED: AtomicBool = AtomicBool::new(false);
        static REMOVE_CALLED: AtomicBool = AtomicBool::new(false);
        static DESPAWN_CALLED: AtomicBool = AtomicBool::new(false);

        #[derive(Component)]
        #[relationship(relationship_target = RelTarget)]
        #[component(on_add, on_insert, on_discard, on_remove, on_despawn)]
        struct Rel(Entity);

        #[derive(Component)]
        #[relationship_target(relationship = Rel)]
        struct RelTarget(Entity);

        impl Rel {
            fn on_add(world: DeferredWorld, context: HookContext) {
                let &Rel(target) = world.get(context.entity).unwrap();
                assert_eq!(world.get::<RelTarget>(target).unwrap().0, context.entity);
                ADD_CALLED.store(true, core::sync::atomic::Ordering::Relaxed);
            }

            fn on_insert(world: DeferredWorld, context: HookContext) {
                let &Rel(target) = world.get(context.entity).unwrap();
                assert_eq!(world.get::<RelTarget>(target).unwrap().0, context.entity);
                INSERT_CALLED.store(true, core::sync::atomic::Ordering::Relaxed);
            }

            fn on_discard(world: DeferredWorld, context: HookContext) {
                let &Rel(target) = world.get(context.entity).unwrap();
                assert_eq!(world.get::<RelTarget>(target).unwrap().0, context.entity);
                DISCARD_CALLED.store(true, core::sync::atomic::Ordering::Relaxed);
            }

            fn on_remove(world: DeferredWorld, context: HookContext) {
                let &Rel(target) = world.get(context.entity).unwrap();
                assert_eq!(world.get::<RelTarget>(target).unwrap().0, context.entity);
                REMOVE_CALLED.store(true, core::sync::atomic::Ordering::Relaxed);
            }

            fn on_despawn(world: DeferredWorld, context: HookContext) {
                let &Rel(target) = world.get(context.entity).unwrap();
                assert_eq!(world.get::<RelTarget>(target).unwrap().0, context.entity);
                DESPAWN_CALLED.store(true, core::sync::atomic::Ordering::Relaxed);
            }
        }

        let mut world = World::new();
        let target = world.spawn_empty().id();
        let source = world.spawn(Rel(target)).id();
        assert!(world.entity(target).contains::<RelTarget>());
        assert!(ADD_CALLED.load(core::sync::atomic::Ordering::Relaxed));
        assert!(INSERT_CALLED.load(core::sync::atomic::Ordering::Relaxed));
        world.despawn(source);
        assert!(!world.entity(target).contains::<RelTarget>());
        assert!(DISCARD_CALLED.load(core::sync::atomic::Ordering::Relaxed));
        assert!(REMOVE_CALLED.load(core::sync::atomic::Ordering::Relaxed));
        assert!(DESPAWN_CALLED.load(core::sync::atomic::Ordering::Relaxed));
    }
}
