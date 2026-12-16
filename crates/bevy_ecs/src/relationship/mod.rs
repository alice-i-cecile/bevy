//! This module provides functionality to link entities to each other using specialized components called "relationships". See the [`Relationship`] trait for more info.

mod operations;
mod related_methods;
mod relationship_query;
mod relationship_source_collection;

use alloc::boxed::Box;
use bevy_platform::sync::Arc;
use bevy_ptr::{OwningPtr, Ptr, PtrMut};
use core::{any::TypeId, marker::PhantomData};

pub(crate) use operations::RelatedEdit;
pub use operations::RelationshipError;
pub use related_methods::*;
pub use relationship_query::*;
pub use relationship_source_collection::*;

use crate::{
    change_detection::{DetectChangesMut, MaybeLocation},
    component::{
        Component, ComponentCloneBehavior, ComponentId, Components, ComponentsRegistrator, Mutable,
    },
    entity::{ComponentCloneCtx, Entity},
    world::{changeset::Changeset, EntityMut, World},
};
use alloc::vec::Vec;
use smallvec::SmallVec;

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

    /// The entities this relationship points to: an [`Entity`] for at most one target,
    /// or any other [`RelationshipSourceCollection`] for many.
    type Targets: RelationshipSourceCollection;

    /// Returns the entities this relationship points to.
    fn targets(&self) -> &Self::Targets;

    /// Returns the entities this relationship points to, for editing in place.
    ///
    /// # Warning
    ///
    /// This should generally not be called by user code: the [`RelationshipTarget`]s of the
    /// affected entities are not updated.
    fn targets_mut_risky(&mut self) -> &mut Self::Targets;

    /// Creates this [`Relationship`] pointing to `targets`.
    fn from_targets(targets: Self::Targets) -> Self;

    /// TODO(ALICE): DECIDE WHETHER TO KEEP. SINGLE-TARGET CONVENIENCE FROM MAIN: THE FIRST TARGET, OR `Entity::PLACEHOLDER` IF THERE IS NONE.
    #[inline]
    fn get(&self) -> Entity {
        self.targets().iter().next().unwrap_or(Entity::PLACEHOLDER)
    }

    /// Creates this [`Relationship`] pointing to `entity` alone.
    #[inline]
    fn from(entity: Entity) -> Self {
        let mut targets = Self::Targets::with_capacity(1);
        targets.add(entity);
        Self::from_targets(targets)
    }

    /// TODO(ALICE): DECIDE WHETHER TO KEEP. MAKES THIS RELATIONSHIP POINT TO `entity` ALONE, KEEPING ITS OTHER FIELDS.
    ///
    /// # Warning
    ///
    /// This should generally not be called by user code: the [`RelationshipTarget`] of the previous
    /// and new related entities are not updated.
    #[inline]
    fn set_risky(&mut self, entity: Entity) {
        let targets = self.targets_mut_risky();
        targets.clear();
        targets.add(entity);
    }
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
    /// Returns `roots` and every entity linked to them through a [`RelationshipTarget`] with
    /// [`LINKED_SPAWN`](RelationshipTarget::LINKED_SPAWN), breadth-first with roots first.
    ///
    /// Entities that do not exist are skipped.
    pub(crate) fn linked_subtree(&self, roots: &[Entity]) -> SmallVec<[Entity; 1]> {
        let has_linked_target = |entity: Entity| {
            self.entities().get_spawned(entity).is_ok_and(|location| {
                self.archetypes()[location.archetype_id].has_linked_relationship_targets()
            })
        };
        // Common case: nothing is linked to the roots.
        if roots.len() == 1 && !has_linked_target(roots[0]) {
            let mut subtree = SmallVec::new();
            if self.entities().get_spawned(roots[0]).is_ok() {
                subtree.push(roots[0]);
            }
            return subtree;
        }

        let mut visited = crate::entity::EntityHashSet::default();
        let mut subtree: SmallVec<[Entity; 1]> = SmallVec::new();
        let spawned = |entity: Entity| self.entities().get_spawned(entity).is_ok();
        for &root in roots {
            if spawned(root) && visited.insert(root) {
                subtree.push(root);
            }
        }
        let mut next = 0;
        while let Some(&entity) = subtree.get(next) {
            next += 1;
            self.for_each_linked(entity, |len, sources| {
                visited.reserve(len);
                subtree.reserve(len);
                sources(&mut |source| {
                    if spawned(source) && visited.insert(source) {
                        subtree.push(source);
                    }
                });
            });
        }
        subtree
    }

    /// Calls `f` for each [`RelationshipTarget`] of `entity` with [`LINKED_SPAWN`](RelationshipTarget::LINKED_SPAWN),
    /// with its number of sources and a function visiting each of them.
    ///
    /// `entity` must exist.
    pub(crate) fn for_each_linked(
        &self,
        entity: Entity,
        mut f: impl FnMut(usize, &mut dyn FnMut(&mut dyn FnMut(Entity))),
    ) {
        let location = self.entities().get_spawned(entity).unwrap();
        let archetype = &self.archetypes()[location.archetype_id];
        if !archetype.has_linked_relationship_targets() {
            return;
        }
        for &id in archetype.components() {
            let Some(&RelationshipAccessor::RelationshipTarget {
                ops,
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
            // SAFETY: `ptr` points to the component `id`, which `ops` were registered for.
            let len = unsafe { (ops.len)(ptr) };
            // SAFETY: as above.
            f(len, &mut |visit| unsafe { (ops.for_each)(ptr, visit) });
        }
    }
}

/// The sources listed by the relationship target at `ptr`, in order.
///
/// # Safety
/// `ptr` must point to the component `ops` was registered for.
pub(crate) unsafe fn collect_sources(ops: &RelationshipCollectionOps, ptr: Ptr<'_>) -> Vec<Entity> {
    // SAFETY: guaranteed by the caller.
    let mut sources = Vec::with_capacity(unsafe { (ops.len)(ptr) });
    // SAFETY: guaranteed by the caller.
    unsafe { (ops.for_each)(ptr, &mut |source| sources.push(source)) };
    sources
}

/// Plans the new sources of `target`'s relationship target `id`, after removing `removes` and then adding `adds` in order.
///
/// Pushes the sources that end up unrelated without being removed to `evicted`, such as sources evicted from a one-to-one relationship.
pub(crate) fn plan_sources(
    world: &World,
    changes: &mut Changeset,
    target: Entity,
    id: ComponentId,
    ops: RelationshipCollectionOps,
    removes: &[Entity],
    adds: &[Entity],
    evicted: &mut Vec<Entity>,
) {
    use crate::entity::EntityHashSet;

    let Ok(target_ref) = world.get_entity(target) else {
        return;
    };
    let current = target_ref.get_by_id(id).ok();

    // Common case: sources are only added to or removed from a collection that can hold all of them.
    // Every removed source is in the collection, and added sources are only added once, so the final size
    // is at least the size of the collection after removals. Several changes may remove the same source.
    if let Some(current) = current
        && !ops.single
    {
        // SAFETY: `current` is the component `id`, which `ops` was registered for.
        let len = unsafe { (ops.len)(current) };
        let removes_all = adds.is_empty() && removes.len() >= len && count_distinct(removes) == len;
        if removes_all {
            changes.remove_relationship(target, id);
        } else {
            changes.edit_target(target, id, ops, removes, adds);
        }
        return;
    }

    // A new collection: every added source is distinct, so only evictions need checking.
    if current.is_none() && removes.is_empty() && (!ops.single || adds.len() <= 1) {
        if adds.is_empty() {
            return;
        }
        (ops.from_entities)(adds, &mut |ptr| {
            // SAFETY: `ptr` is the component `id`, built by its own operations.
            unsafe { changes.insert_relationship(world, target, id, ptr) };
        });
        return;
    }

    // Otherwise, simulate the edit so that collections holding a single source evict exactly as they would if edited directly.
    // SAFETY: `current` is the component `id`, which `ops` was registered for.
    let existing = current.map_or_else(Vec::new, |ptr| unsafe { collect_sources(&ops, ptr) });
    let removed: EntityHashSet = removes.iter().copied().collect();
    let mut sources: Vec<Entity> = existing
        .as_slice()
        .iter()
        .copied()
        .filter(|e| !removed.contains(e))
        .collect();
    let mut present: EntityHashSet = sources.as_slice().iter().copied().collect();
    for &source in adds {
        if present.insert(source) {
            sources.push(source);
        }
    }
    if ops.single && sources.len() > 1 {
        sources.drain(..sources.len() - 1);
    }

    let first_evicted = evicted.len();
    for &source in existing.as_slice().iter().chain(adds) {
        if !sources.contains(&source)
            && !removed.contains(&source)
            && !evicted[first_evicted..].contains(&source)
        {
            evicted.push(source);
        }
    }

    if sources.is_empty() {
        if current.is_some() {
            changes.remove_relationship(target, id);
        }
    } else if current.is_some() {
        changes.edit(target, None, move |mut entity| {
            if let Ok(mut relationship_target) = entity.get_mut_by_id(id) {
                // SAFETY: `relationship_target` is the component `id`, which `ops` was registered for.
                unsafe {
                    (ops.clear)(relationship_target.as_mut());
                    for source in sources {
                        (ops.add)(relationship_target.as_mut(), source);
                    }
                }
            }
        });
    } else {
        (ops.from_entities)(&sources, &mut |ptr| {
            // SAFETY: `ptr` is the component `id`, built by its own operations.
            unsafe { changes.insert_relationship(world, target, id, ptr) };
        });
    }
}

/// Returns the number of distinct entities in `entities`.
///
/// Kept out of line: it is rarely needed, and inlining it slows down the common paths that call it.
#[inline(never)]
fn count_distinct(entities: &[Entity]) -> usize {
    // Entities often arrive strictly sorted, in either direction, so are already distinct.
    if entities.is_sorted_by(|a, b| a < b) || entities.is_sorted_by(|a, b| a > b) {
        return entities.len();
    }
    let mut distinct = entities.to_vec();
    distinct.sort_unstable();
    distinct.dedup();
    distinct.len()
}

/// Removes, then adds, sources to `target`'s relationship target `id` in place.
pub(crate) fn edit_in_place(
    mut target: EntityMut<'_>,
    id: ComponentId,
    ops: &RelationshipCollectionOps,
    removes: &[Entity],
    adds: &[Entity],
) {
    let Ok(mut relationship_target) = target.get_mut_by_id(id) else {
        return;
    };
    // SAFETY: `relationship_target` is the component `id`, which `ops` was registered for.
    unsafe {
        // Removing one by one can be linear in the collection's size each time: filter once instead.
        if removes.len() > 4 {
            let removed: crate::entity::EntityHashSet = removes.iter().copied().collect();
            let mut kept = collect_sources(ops, relationship_target.as_ref());
            kept.retain(|source| !removed.contains(source));
            (ops.clear)(relationship_target.as_mut());
            for source in kept {
                (ops.add)(relationship_target.as_mut(), source);
            }
        } else {
            for &source in removes {
                (ops.remove)(relationship_target.as_mut(), source);
            }
        }
        for &source in adds {
            (ops.add)(relationship_target.as_mut(), source);
        }
    }
}

/// Relates each source to `target` through the relationship `id`: sources that have it are pointed at `target`,
/// keeping their other data, and the others gain a new relationship to `target`.
pub(crate) fn attach_sources(
    world: &World,
    changes: &mut Changeset,
    target: Entity,
    id: ComponentId,
    sources: &[Entity],
) {
    for &source in sources {
        changes.add_edge(world, source, id, target);
    }
}

/// Edits a target whose new value is being inserted: removes and then adds sources that are not listed yet.
pub(crate) fn edit_inserted(
    changes: &mut Changeset,
    target: Entity,
    id: ComponentId,
    ops: RelationshipCollectionOps,
    removes: Vec<Entity>,
    adds: Vec<Entity>,
) {
    changes.edit(target, None, move |mut entity| {
        let Ok(mut relationship_target) = entity.get_mut_by_id(id) else {
            return;
        };
        // SAFETY: `relationship_target` is the component `id`, which `ops` was registered for.
        unsafe {
            for source in removes {
                (ops.remove)(relationship_target.as_mut(), source);
            }
            let present: crate::entity::EntityHashSet =
                collect_sources(&ops, relationship_target.as_ref())
                    .into_iter()
                    .collect();
            for source in adds {
                if !present.contains(&source) {
                    (ops.add)(relationship_target.as_mut(), source);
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
    cloned: T,
    context: &mut ComponentCloneCtx,
) {
    if context.linked_cloning() && T::LINKED_SPAWN {
        // The clone starts with no sources: each cloned source adds itself as it is cloned, in order.
        context.write_target_component(cloned);
        for entity in component.iter() {
            context.queue_entity_clone(entity);
        }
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
///
/// The engine keeps both sides of a relationship in sync using only these fields, so they must describe the component exactly.
///
/// # Safety
///
/// Passed to [`ComponentDescriptor::new_with_layout`](crate::component::ComponentDescriptor::new_with_layout), which requires:
/// - `entity_field_offset` points to an [`Entity`] field within the relationship's layout.
/// - `from` and [`RelationshipCollectionOps::from_entities`] pass the callback an [`OwningPtr`] to a value of the component's layout,
///   whose drop function can drop it. `from` stores the given entity at `entity_field_offset`.
/// - Every [`RelationshipCollectionOps`] function behaves as documented for a value of the target's layout,
///   and does not panic: a panic midway through an edit leaves the relationship out of sync.
///
/// Breaking these is not undefined behavior, but leaves the relationship out of sync:
/// - `from` and `from_entities` call the callback exactly once.
/// - `len` matches the number of sources `for_each` yields, and `single` matches how `add` behaves.
/// - If `register_counterpart` is `None`, both components are registered before either is added to an entity.
#[derive(Clone)]
pub enum RelationshipAccessorInitializer {
    /// Describes a [`Relationship`] component.
    Relationship {
        /// How the entities this relationship points to are stored.
        ///
        /// Dynamic equivalent of [`Relationship::targets`].
        targets: RelationshipTargetsAccess,
        /// Value of [`RelationshipTarget::LINKED_SPAWN`] for the [`Relationship::RelationshipTarget`] of this [`Relationship`].
        linked_spawn: bool,
        /// Value of [`Relationship::ALLOW_SELF_REFERENTIAL`] of this [`Relationship`].
        allow_self_referential: bool,
        /// Getter for [`ComponentId`] of the [`RelationshipTarget`] counterpart.
        /// Should return `None` if [`RelationshipTarget`] isn't registered yet.
        relationship_target_getter: Arc<dyn Fn(&Components) -> Option<ComponentId>>,
        /// Registers the [`RelationshipTarget`] counterpart, if it is not registered separately.
        register_counterpart: Option<fn(&mut ComponentsRegistrator) -> ComponentId>,
        /// Creates a value of this component pointing to the given entity, and passes it to the callback.
        ///
        /// Dynamic equivalent of [`Relationship::from`].
        from: fn(Entity, &mut dyn FnMut(OwningPtr<'_>)),
    },
    /// Describes a [`RelationshipTarget`] component.
    RelationshipTarget {
        /// Value of [`RelationshipTarget::LINKED_SPAWN`] of this [`RelationshipTarget`].
        linked_spawn: bool,
        /// Value of [`Relationship::ALLOW_SELF_REFERENTIAL`] for the [`Relationship`] of this [`RelationshipTarget`].
        allow_self_referential: bool,
        /// Getter for [`ComponentId`] of the [`Relationship`] counterpart.
        /// Should return `None` if [`Relationship`] isn't registered yet.
        relationship_getter: Arc<dyn Fn(&Components) -> Option<ComponentId>>,
        /// Registers the [`Relationship`] counterpart, if it is not registered separately.
        register_counterpart: Option<fn(&mut ComponentsRegistrator) -> ComponentId>,
        /// Type-erased operations on this [`RelationshipTarget`].
        ops: RelationshipCollectionOps,
    },
}

/// Returns true if `R` points to at most one entity: adding a target replaces the previous one.
pub(crate) fn points_to_one<R: Relationship>() -> bool {
    let mut targets = R::Targets::with_capacity(1);
    targets.add(Entity::from_raw_u32(0).unwrap());
    targets.source_to_remove_before_add().is_some()
}

/// Returns true if `R`'s targets can each list any number of sources: adding a source never evicts another.
pub(crate) fn holds_many<R: Relationship>() -> bool {
    let mut sources = <R::RelationshipTarget as RelationshipTarget>::Collection::with_capacity(1);
    sources.add(Entity::from_raw_u32(0).unwrap());
    sources.source_to_remove_before_add().is_none()
}

/// How a [`Relationship`] stores the entities it points to, for type-erased access.
#[derive(Clone, Copy, Debug)]
pub enum RelationshipTargetsAccess {
    /// At most one target, stored in an [`Entity`] field at `offset` from the base of the component.
    /// [`Entity::PLACEHOLDER`] means no target.
    Single {
        /// Offset of the [`Entity`] field, obtained with [`core::mem::offset_of`].
        offset: usize,
    },
    /// Any number of targets, accessed through typed operations.
    Many(RelationshipOps),
}

impl RelationshipTargetsAccess {
    /// Calls `f` with each entity the relationship at `ptr` points to.
    ///
    /// # Safety
    /// `ptr` must point to the component this access was registered for.
    #[inline]
    pub(crate) unsafe fn for_each(&self, ptr: Ptr<'_>, f: &mut dyn FnMut(Entity)) {
        match *self {
            Self::Single { offset } => {
                // SAFETY: `offset` points to the `Entity` field of the component, per the caller.
                let target = unsafe { *ptr.byte_add(offset).deref::<Entity>() };
                if target != Entity::PLACEHOLDER {
                    f(target);
                }
            }
            // SAFETY: Forwarded from the caller.
            Self::Many(ops) => unsafe { (ops.for_each_target)(ptr, f) },
        }
    }

    /// Returns the entities the relationship at `ptr` points to.
    ///
    /// # Safety
    /// `ptr` must point to the component this access was registered for.
    #[inline]
    pub(crate) unsafe fn collect(&self, ptr: Ptr<'_>) -> SmallVec<[Entity; 2]> {
        let mut targets = SmallVec::new();
        // SAFETY: Forwarded from the caller.
        unsafe { self.for_each(ptr, &mut |target| targets.push(target)) };
        targets
    }

    /// Returns true if the relationship points to at most one entity: adding one replaces it.
    #[inline]
    pub(crate) fn is_single(&self) -> bool {
        match self {
            Self::Single { .. } => true,
            Self::Many(ops) => ops.single,
        }
    }
}

/// Edits the targets of the relationship component `id` in place: removes, then adds, entities.
/// Reports the change as made at the given location.
pub(crate) type EditTargetsFn = fn(EntityMut<'_>, ComponentId, &[Entity], &[Entity], MaybeLocation);

/// Type-erased operations on a [`Relationship`] that may point to many entities.
#[derive(Clone, Copy)]
pub struct RelationshipOps {
    /// Calls the function with each entity the relationship points to.
    pub(crate) for_each_target: unsafe fn(Ptr<'_>, &mut dyn FnMut(Entity)),
    /// Edits the targets of the relationship in place.
    pub(crate) edit_in_place: EditTargetsFn,
    /// Removes repeated targets in place, keeping the first of each.
    pub(crate) dedup_in_place: fn(EntityMut<'_>, ComponentId, MaybeLocation),
    /// Whether the collection holds at most one target: adding one replaces it.
    pub(crate) single: bool,
}

impl RelationshipOps {
    /// Creates the operations for the [`Relationship`] `R`.
    pub fn new<R: Relationship>() -> Self {
        Self {
            // SAFETY: callers pass an `R`.
            for_each_target: |ptr, f| unsafe { ptr.deref::<R>() }.targets().iter().for_each(f),
            edit_in_place: edit_targets_in_place::<R>,
            dedup_in_place: dedup_targets_in_place::<R>,
            single: points_to_one::<R>(),
        }
    }
}

impl core::fmt::Debug for RelationshipOps {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RelationshipOps").finish_non_exhaustive()
    }
}

/// Removes repeated targets of `source`'s `R` (the component `id`) in place, keeping the first of each.
fn dedup_targets_in_place<R: Relationship>(
    mut source: EntityMut<'_>,
    id: ComponentId,
    caller: MaybeLocation,
) {
    // SAFETY: Relationships are immutable so that their targets only change through relationship operations;
    // this is one, and it is reported as replacing the relationship.
    let Ok(relationship) = (unsafe { source.get_mut_assume_mutable_by_id(id) }) else {
        return;
    };
    // SAFETY: `id` is the component `R`.
    let mut relationship = unsafe { relationship.with_type::<R>() };
    let targets = relationship.bypass_change_detection().targets_mut_risky();
    let mut unique: SmallVec<[Entity; 8]> = SmallVec::new();
    for target in targets.iter() {
        if !unique.contains(&target) {
            unique.push(target);
        }
    }
    targets.clear();
    targets.extend_from_iter(unique);
    relationship.set_changed();
    relationship.ticks.changed_by.assign(caller);
}

/// Removes, then adds, targets of `source`'s `R` (the component `id`) in place.
fn edit_targets_in_place<R: Relationship>(
    mut source: EntityMut<'_>,
    id: ComponentId,
    removes: &[Entity],
    adds: &[Entity],
    caller: MaybeLocation,
) {
    // SAFETY: Relationships are immutable so that their targets only change through relationship operations;
    // this is one, and it is reported as replacing the relationship.
    let Ok(relationship) = (unsafe { source.get_mut_assume_mutable_by_id(id) }) else {
        return;
    };
    // SAFETY: `id` is the component `R`.
    let mut relationship = unsafe { relationship.with_type::<R>() };
    let targets = relationship.bypass_change_detection().targets_mut_risky();
    for &target in removes {
        targets.remove(target);
    }
    for &target in adds {
        // Collections that allow duplicates must not list a target twice.
        if !targets.iter().any(|existing| existing == target) {
            targets.add(target);
        }
    }
    relationship.set_changed();
    relationship.ticks.changed_by.assign(caller);
}

/// Type-erased operations on the entities listed by a relationship component, used to keep both sides in sync.
///
/// [`ComponentRelationshipAccessor`] builds them for typed components.
/// Dynamic components provide their own: each function is called with a pointer to a value of the component
/// they are registered for, as part of a [`RelationshipAccessorInitializer`].
#[derive(Clone, Copy)]
pub struct RelationshipCollectionOps {
    /// Calls the function with each listed entity, in order.
    ///
    /// Dynamic equivalent of [`RelationshipTarget::iter`].
    pub for_each: unsafe fn(Ptr<'_>, &mut dyn FnMut(Entity)),
    /// Returns the number of listed entities.
    ///
    /// Dynamic equivalent of [`RelationshipTarget::len`].
    pub len: unsafe fn(Ptr<'_>) -> usize,
    /// Lists an entity that is not listed yet, after the others.
    ///
    /// Dynamic equivalent of [`RelationshipSourceCollection::add`].
    pub add: unsafe fn(PtrMut<'_>, Entity),
    /// Stops listing an entity. Does nothing if it is not listed.
    ///
    /// Dynamic equivalent of [`RelationshipSourceCollection::remove`].
    pub remove: unsafe fn(PtrMut<'_>, Entity),
    /// Stops listing every entity.
    ///
    /// Dynamic equivalent of [`RelationshipSourceCollection::clear`].
    pub clear: unsafe fn(PtrMut<'_>),
    /// Creates a value of the component listing the given distinct entities, in order, and passes it to the callback.
    ///
    /// Dynamic equivalent of [`RelationshipTarget::from_collection_risky`].
    pub from_entities: fn(&[Entity], &mut dyn FnMut(OwningPtr<'_>)),
    /// Whether the component lists at most one entity: listing another one replaces it.
    ///
    /// Otherwise, the component may list any number of entities: no other capacity is supported.
    pub single: bool,
}

impl RelationshipCollectionOps {
    /// Creates the operations for the sources listed by the [`RelationshipTarget`] `T`.
    pub fn for_target<T: RelationshipTarget>() -> Self {
        Self {
            // SAFETY: callers pass a pointer to the component these operations are registered for, a `T`.
            for_each: |ptr, f| unsafe { ptr.deref::<T>() }.iter().for_each(f),
            // SAFETY: as above.
            len: |ptr| unsafe { ptr.deref::<T>() }.len(),
            add: |ptr, source| {
                // SAFETY: as above.
                let target = unsafe { ptr.deref_mut::<T>() };
                target.collection_mut_risky().add(source);
            },
            remove: |ptr, source| {
                // SAFETY: as above.
                let target = unsafe { ptr.deref_mut::<T>() };
                target.collection_mut_risky().remove(source);
            },
            clear: |ptr| {
                // SAFETY: as above.
                let target = unsafe { ptr.deref_mut::<T>() };
                target.collection_mut_risky().clear();
            },
            from_entities: |sources, f| {
                let mut collection = T::Collection::with_capacity(sources.len());
                for &source in sources {
                    collection.add(source);
                }
                OwningPtr::make(T::from_collection_risky(collection), f);
            },
            single: {
                let mut probe = T::Collection::with_capacity(1);
                probe.add(Entity::from_raw_u32(0).unwrap());
                probe.source_to_remove_before_add().is_some()
            },
        }
    }
}

impl core::fmt::Debug for RelationshipCollectionOps {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RelationshipCollectionOps")
            .field("single", &self.single)
            .finish_non_exhaustive()
    }
}

impl RelationshipAccessorInitializer {
    /// Returns the function registering the other component of this relationship.
    pub(crate) fn counterpart_registrator(
        &self,
    ) -> Option<fn(&mut ComponentsRegistrator) -> ComponentId> {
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
                targets,
                linked_spawn,
                allow_self_referential,
                relationship_target_getter: _,
                register_counterpart: _,
                from: _,
            } => f
                .debug_struct("Relationship")
                .field("targets", targets)
                .field("linked_spawn", linked_spawn)
                .field("allow_self_referential", allow_self_referential)
                .finish(),
            Self::RelationshipTarget {
                linked_spawn,
                allow_self_referential,
                relationship_getter: _,
                register_counterpart: _,
                ops,
            } => f
                .debug_struct("RelationshipTarget")
                .field("ops", ops)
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
                initializer.counterpart_registrator()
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
                targets,
                linked_spawn,
                allow_self_referential,
                ref relationship_target_getter,
                register_counterpart: _,
                from,
            } => {
                let relationship_target = mapper(relationship_target_getter.as_ref())?;
                RelationshipAccessor::Relationship {
                    targets,
                    linked_spawn,
                    allow_self_referential,
                    relationship_target,
                    from,
                }
            }
            RelationshipAccessorInitializer::RelationshipTarget {
                linked_spawn,
                allow_self_referential,
                ref relationship_getter,
                register_counterpart: _,
                ops,
            } => {
                let relationship = mapper(relationship_getter.as_ref())?;
                RelationshipAccessor::RelationshipTarget {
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
        /// How the entities this relationship points to are stored.
        ///
        /// Dynamic equivalent of [`Relationship::targets`].
        targets: RelationshipTargetsAccess,
        /// Value of [`RelationshipTarget::LINKED_SPAWN`] for the [`Relationship::RelationshipTarget`] of this [`Relationship`].
        linked_spawn: bool,
        /// Value of [`Relationship::ALLOW_SELF_REFERENTIAL`] of this [`Relationship`].
        allow_self_referential: bool,
        /// [`ComponentId`] of the [`RelationshipTarget`] counterpart.
        relationship_target: ComponentId,
        /// Creates a value of this component pointing to the given entity, and passes it to the callback.
        ///
        /// Dynamic equivalent of [`Relationship::from`].
        from: fn(Entity, &mut dyn FnMut(OwningPtr<'_>)),
    },
    /// This component is a [`RelationshipTarget`].
    RelationshipTarget {
        /// Value of [`RelationshipTarget::LINKED_SPAWN`] of this [`RelationshipTarget`].
        linked_spawn: bool,
        /// Value of [`Relationship::ALLOW_SELF_REFERENTIAL`] for the [`Relationship`] of this [`RelationshipTarget`].
        allow_self_referential: bool,
        /// [`ComponentId`] of the [`Relationship`] counterpart.
        relationship: ComponentId,
        /// Type-erased operations on this [`RelationshipTarget`].
        ops: RelationshipCollectionOps,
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
        Self::relationship_with(RelationshipTargetsAccess::Single {
            offset: entity_field_offset,
        })
    }

    /// Create a new [`ComponentRelationshipAccessor`] for a [`Relationship`] component that may point to many entities.
    pub fn relationship_many() -> Self
    where
        C: Relationship,
    {
        Self::relationship_with(RelationshipTargetsAccess::Many(RelationshipOps::new::<C>()))
    }

    fn relationship_with(targets: RelationshipTargetsAccess) -> Self
    where
        C: Relationship,
    {
        // Due to https://github.com/taiki-e/portable-atomic/issues/143 we have to box this first, and then get the Arc from the box
        let getter: Box<dyn Fn(&Components) -> Option<ComponentId>> =
            Box::new(|components| components.get_id(TypeId::of::<C::RelationshipTarget>()));
        Self {
            initializer: RelationshipAccessorInitializer::Relationship {
                targets,
                linked_spawn: C::RelationshipTarget::LINKED_SPAWN,
                allow_self_referential: C::ALLOW_SELF_REFERENTIAL,
                relationship_target_getter: Arc::from(getter),
                register_counterpart: Some(|components| {
                    components.register_component::<C::RelationshipTarget>()
                }),
                from: |target, f| OwningPtr::make(C::from(target), f),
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
                linked_spawn: C::LINKED_SPAWN,
                allow_self_referential: C::Relationship::ALLOW_SELF_REFERENTIAL,
                relationship_getter: Arc::from(getter),
                register_counterpart: Some(|components| {
                    components.register_component::<C::Relationship>()
                }),
                ops: RelationshipCollectionOps::for_target::<C>(),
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
        let RelationshipAccessor::RelationshipTarget { ops, .. } = world
            .components()
            .get_info(children_id)
            .unwrap()
            .relationship_accessor()
            .unwrap()
        else {
            unreachable!()
        };
        // Safety: `children_ptr` contains value of the same type as the one this accessor was registered for.
        let children: Vec<_> = unsafe { super::collect_sources(ops, children_ptr) };
        assert_eq!(children, alloc::vec![child]);

        let child_of_ptr = world.get_by_id(child, child_of_id).unwrap();
        let RelationshipAccessor::Relationship {
            targets:
                crate::relationship::RelationshipTargetsAccess::Single {
                    offset: entity_field_offset,
                },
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
                targets: crate::relationship::RelationshipTargetsAccess::Single { offset },
                linked_spawn,
                allow_self_referential,
                relationship_target,
                ..
            } => {
                assert_eq!(offset, core::mem::offset_of!(Likes, e));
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
                ops,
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
                    assert_eq!(super::collect_sources(&ops, (&liked_by).into()), liked_by.0);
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
