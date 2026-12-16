//! Keeps the other side of a relationship in sync when one entity's relationships change.
//!
//! An operation on one entity first works out, without changing anything, how its relationship changes affect
//! other entities: [`TargetChanges`]. It then triggers [`Discard`] and [`Remove`] for its own components and for
//! every other entity's, writes every change, and finally triggers [`Add`] and [`Insert`] in the same order.
//! Every lifecycle observer of the operation therefore sees both sides of each relationship in sync.
//!
//! [`Discard`]: crate::lifecycle::Discard
//! [`Remove`]: crate::lifecycle::Remove
//! [`Add`]: crate::lifecycle::Add
//! [`Insert`]: crate::lifecycle::Insert

use alloc::format;
use bevy_ptr::{MovingPtr, OwningPtr, Ptr, PtrMut};
use core::ptr::NonNull;
use log::warn;
use smallvec::SmallVec;

use crate::{
    archetype::ArchetypeId,
    bundle::{BundleId, BundleInserter, BundleRemover, DynamicBundle, InsertMode},
    change_detection::MaybeLocation,
    component::{ComponentId, StorageType},
    entity::Entity,
    relationship::{RelationshipAccessor, RelationshipCollectionOps, RelationshipHookMode},
    world::{DynamicInsertBundle, World},
};

/// An edit of a target's collection of sources, made in place.
struct Edit {
    target: Entity,
    /// The relationship target component.
    id: ComponentId,
    /// Adds or removes the source: [`RelationshipCollectionOps::add`] or [`RelationshipCollectionOps::remove`].
    edit: unsafe fn(PtrMut<'_>, Entity),
}

/// A target gaining its relationship target component, listing the source.
struct Create {
    target: Entity,
    id: ComponentId,
    /// [`RelationshipCollectionOps::from_entities`].
    from_entities: fn(&[Entity], &mut dyn FnMut(OwningPtr<'_>)),
}

/// A target created by [`TargetChanges::write`], with what is needed to trigger its insertion afterwards.
pub(crate) struct Created {
    target: Entity,
    old_archetype: ArchetypeId,
    bundle: BundleId,
}

/// How a change to the relationships of one entity, the source, affects other entities.
pub(crate) struct TargetChanges {
    source: Entity,
    edits: SmallVec<[Edit; 2]>,
    creates: SmallVec<[Create; 1]>,
    /// Components other entities lose: targets losing their last source, and sources evicted from a target that holds one.
    removes: SmallVec<[(Entity, ComponentId); 1]>,
}

impl TargetChanges {
    /// No changes, for `source`.
    pub(crate) fn new(source: Entity) -> Self {
        Self {
            source,
            edits: SmallVec::new(),
            creates: SmallVec::new(),
            removes: SmallVec::new(),
        }
    }

    /// Returns true if the changes only edit existing collections in place, without any structural change or trigger.
    pub(crate) fn is_in_place(&self) -> bool {
        self.creates.is_empty() && self.removes.is_empty()
    }

    /// Records the source's relationship `id` changing from `previous` to `target`, either of which may be absent.
    ///
    /// `target` must be valid: see [`invalid_target`].
    #[inline]
    pub(crate) fn relate(
        &mut self,
        world: &World,
        id: ComponentId,
        previous: Option<Entity>,
        target: Option<Entity>,
    ) {
        if previous == target {
            return;
        }
        let Some(&RelationshipAccessor::Relationship {
            relationship_target,
            ..
        }) = world
            .components()
            .get_info(id)
            .and_then(|info| info.relationship_accessor())
        else {
            return;
        };
        let ops = target_ops(world, relationship_target);
        let source = self.source;
        if let Some(previous) = previous
            && let Ok(previous) = world.get_entity(previous)
            && let Some(listed) = previous.get_by_id(relationship_target).ok()
        {
            // SAFETY: `listed` is the component `relationship_target`, which `ops` were registered for.
            if unsafe { (ops.len)(listed) } <= 1 {
                // The target ends up empty, unless it lists another source.
                let mut empty = true;
                // SAFETY: As above.
                unsafe { (ops.for_each)(listed, &mut |listed| empty &= listed == source) };
                if empty {
                    self.removes.push((previous.id(), relationship_target));
                }
            } else {
                self.edits.push(Edit {
                    target: previous.id(),
                    id: relationship_target,
                    edit: ops.remove,
                });
            }
        }
        let Some(target) = target else {
            return;
        };
        match world
            .get_entity(target)
            .ok()
            .and_then(|target| target.get_by_id(relationship_target).ok())
        {
            Some(listed) => {
                if ops.single {
                    // SAFETY: `listed` is the component `relationship_target`, which `ops` were registered for.
                    unsafe {
                        (ops.for_each)(listed, &mut |evicted| {
                            if evicted != source {
                                self.removes.push((evicted, id));
                            }
                        });
                    }
                }
                self.edits.push(Edit {
                    target,
                    id: relationship_target,
                    edit: ops.add,
                });
            }
            None => self.creates.push(Create {
                target,
                id: relationship_target,
                from_entities: ops.from_entities,
            }),
        }
    }

    /// Makes the in-place edits, without triggering anything.
    ///
    /// Only the source's relationship components may have changed since these changes were worked out.
    pub(crate) fn edit_in_place(&self, world: &mut World) {
        for edit in &self.edits {
            let Ok(mut target) = world.get_entity_mut(edit.target) else {
                continue;
            };
            let Ok(mut listed) = target.get_mut_by_id(edit.id) else {
                continue;
            };
            // SAFETY: `listed` is the component `edit.id`, which `edit.edit` was registered for.
            unsafe { (edit.edit)(listed.as_mut(), self.source) };
        }
    }

    /// Triggers [`Discard`](crate::lifecycle::Discard) and [`Remove`](crate::lifecycle::Remove) for the components other entities lose.
    pub(crate) fn trigger_before(&self, world: &mut World, caller: MaybeLocation) {
        for &(entity, id) in &self.removes {
            if let Some(remover) = remover(world, entity, id) {
                remover.trigger_before_remove(entity, caller);
            }
        }
    }

    /// Makes every change, without triggering anything.
    ///
    /// Returns the targets that gained their relationship target component, for [`Self::trigger_after`].
    pub(crate) fn write(&self, world: &mut World, caller: MaybeLocation) -> SmallVec<[Created; 1]> {
        self.edit_in_place(world);
        for &(entity, id) in &self.removes {
            let Ok(location) = world.entities().get_spawned(entity) else {
                continue;
            };
            if let Some(mut remover) = remover(world, entity, id) {
                // SAFETY: `location` is the entity's current location, in the remover's archetype.
                unsafe { remover.write(entity, location, BundleRemover::empty_pre_remove) };
            }
        }
        let mut created = SmallVec::new();
        for create in &self.creates {
            let Ok(location) = world.entities().get_spawned(create.target) else {
                continue;
            };
            let bundle = world.bundles.init_component_info(
                &mut world.storages,
                &world.components,
                create.id,
            );
            // SAFETY: `bundle` was just initialized.
            let storage_type = unsafe { world.bundles.get_storage_unchecked(bundle) };
            let change_tick = world.change_tick();
            // SAFETY: `bundle` was just initialized, and `location` is the target's current location.
            let mut inserter = unsafe {
                BundleInserter::new_with_id(world, location.archetype_id, bundle, change_tick)
            };
            (create.from_entities)(&[self.source], &mut |ptr| {
                let bundle = DynamicInsertBundle::new(core::iter::once((storage_type, ptr)));
                bevy_ptr::move_as_ptr!(bundle);
                // SAFETY:
                // - `location` is the target's location, in the inserter's archetype.
                // - `ptr` owns a value of the bundle's only component, stored as `storage_type`.
                unsafe {
                    inserter.write(create.target, location, bundle, InsertMode::Replace, caller)
                };
            });
            created.push(Created {
                target: create.target,
                old_archetype: location.archetype_id,
                bundle,
            });
        }
        created
    }

    /// Triggers [`Add`](crate::lifecycle::Add) and [`Insert`](crate::lifecycle::Insert) for the relationship
    /// target components [`Self::write`] created.
    pub(crate) fn trigger_after(world: &mut World, created: &[Created], caller: MaybeLocation) {
        for created in created {
            let change_tick = world.change_tick();
            // SAFETY: `bundle` and `old_archetype` were used for the insertion, so are valid.
            let inserter = unsafe {
                BundleInserter::new_with_id(
                    world,
                    created.old_archetype,
                    created.bundle,
                    change_tick,
                )
            };
            inserter.trigger_after_insert(
                created.target,
                InsertMode::Replace,
                caller,
                RelationshipHookMode::Skip,
            );
        }
    }
}

/// Values of the explicit components of a bundle, in order, each with its storage type.
pub(crate) type BundleValues = SmallVec<[(StorageType, NonNull<u8>); 8]>;

/// Moves the explicit components of `bundle` into `world`'s scratch space, in order.
///
/// The values stay valid until the scratch space is reset with [`reset_bundle_values`].
///
/// # Safety
/// - `bundle_id` must be the bundle of `T`, registered in `world`.
/// - `bundle` must not be used afterwards, other than to apply its effect.
pub(crate) unsafe fn take_bundle_values<T: DynamicBundle>(
    world: &mut World,
    bundle_id: BundleId,
    bundle: MovingPtr<'_, T>,
) -> BundleValues {
    let World {
        bundles,
        components,
        bundle_values: scratch,
        ..
    } = world;
    // SAFETY: The caller ensures `bundle_id` is registered.
    let ids = unsafe { bundles.get_unchecked(bundle_id) }.explicit_components();
    let scratch = scratch.get();
    let mut values = BundleValues::with_capacity(ids.len());
    let mut ids = ids.iter();
    // SAFETY:
    // - Values are yielded in the order of the bundle's explicit components.
    // - Each is moved into the scratch space, which takes ownership of it.
    unsafe {
        T::get_components(bundle, &mut |storage_type, value| {
            let id = *ids.next().unwrap();
            let layout = components.get_info_unchecked(id).layout();
            let moved = scratch.alloc_layout(layout);
            core::ptr::copy_nonoverlapping(value.as_ptr(), moved.as_ptr(), layout.size());
            values.push((storage_type, moved));
        });
    }
    values
}

/// Frees `world`'s scratch space for bundle values, whose values must all have been moved out or dropped.
pub(crate) fn reset_bundle_values(world: &mut World) {
    world.bundle_values.get().reset();
}

/// Works out how inserting `values`, the explicit components of the bundle `bundle_id`, on `source` changes other entities.
///
/// Relationships pointing to an entity that does not exist, or to `source` when not allowed, are dropped from `values`
/// with a warning. Returns the bundle of the remaining values, and the changes. If `keep_existing` is true,
/// relationships `source` already has are not replaced.
///
/// # Safety
/// - `bundle_id` must be registered.
/// - Each value must point to a value of its component, which `values` owns.
pub(crate) unsafe fn relate_inserted(
    world: &mut World,
    source: Entity,
    bundle_id: BundleId,
    values: &mut BundleValues,
    keep_existing: bool,
    caller: MaybeLocation,
) -> (BundleId, TargetChanges) {
    let mut changes = TargetChanges::new(source);
    let mut invalid = SmallVec::<[usize; 1]>::new();
    // SAFETY: The caller ensures `bundle_id` is registered.
    let bundle_info = unsafe { world.bundles.get_unchecked(bundle_id) };
    let ids = bundle_info.explicit_components();
    for &index in &bundle_info.relationships {
        let id = ids[index];
        // SAFETY: The caller ensures the value points to a value of the component `id`.
        let Some(target) = (unsafe { target_of(world, id, Ptr::new(values[index].1)) }) else {
            continue;
        };
        let previous = world.get_by_id(source, id);
        if keep_existing && previous.is_some() {
            continue;
        }
        if invalid_target(world, source, id, target, caller) {
            invalid.push(index);
            continue;
        }
        // SAFETY: `previous` is the component `id`.
        let previous = previous.and_then(|value| unsafe { target_of(world, id, value) });
        changes.relate(world, id, previous, Some(target));
    }
    if invalid.is_empty() {
        return (bundle_id, changes);
    }
    let remaining: SmallVec<[ComponentId; 8]> = ids
        .iter()
        .enumerate()
        .filter(|(index, _)| !invalid.contains(index))
        .map(|(_, &id)| id)
        .collect();
    for &index in invalid.iter().rev() {
        let (_, value) = values.remove(index);
        if let Some(drop) = world.components().get_info(ids[index]).unwrap().drop() {
            // SAFETY: `values` owned this value of the component `ids[index]`, which is never used again.
            unsafe { drop(OwningPtr::new(value)) };
        }
    }
    let bundle_id =
        world
            .bundles
            .init_dynamic_info(&mut world.storages, &world.components, &remaining);
    (bundle_id, changes)
}

/// A remover of `entity`'s component `id`, which does not run relationship hooks.
fn remover(world: &mut World, entity: Entity, id: ComponentId) -> Option<BundleRemover<'_>> {
    let location = world.entities().get_spawned(entity).ok()?;
    let bundle = world
        .bundles
        .init_component_info(&mut world.storages, &world.components, id);
    let change_tick = world.change_tick();
    // SAFETY: `bundle` was just initialized, and `location` is the entity's current location.
    let mut remover = unsafe {
        BundleRemover::new_with_id(world, location.archetype_id, bundle, change_tick, false)
    }?;
    remover.relationship_hook_mode = RelationshipHookMode::Skip;
    Some(remover)
}

/// The operations of the relationship target component `id`.
fn target_ops(world: &World, id: ComponentId) -> &RelationshipCollectionOps {
    match world
        .components()
        .get_info(id)
        .and_then(|info| info.relationship_accessor())
    {
        Some(RelationshipAccessor::RelationshipTarget { ops, .. }) => ops,
        _ => unreachable!("relationship accessors are registered in pairs"),
    }
}

/// The target a value of the relationship component `id` points at, if `id` is a relationship.
///
/// # Safety
/// `value` must point to a value of the component `id`.
pub(crate) unsafe fn target_of(world: &World, id: ComponentId, value: Ptr<'_>) -> Option<Entity> {
    match world
        .components()
        .get_info(id)
        .and_then(|info| info.relationship_accessor())
    {
        Some(&RelationshipAccessor::Relationship {
            entity_field_offset,
            ..
        }) => {
            // SAFETY: `value` is the component `id`, whose `Entity` field is at `entity_field_offset`.
            Some(unsafe { *value.byte_add(entity_field_offset).deref::<Entity>() })
        }
        _ => None,
    }
}

/// Returns true, warning, if `source` cannot point its relationship `id` at `target`:
/// `target` does not exist, or is `source` and the relationship does not allow that.
pub(crate) fn invalid_target(
    world: &World,
    source: Entity,
    id: ComponentId,
    target: Entity,
    caller: MaybeLocation,
) -> bool {
    let allow_self_referential = world
        .components()
        .get_info(id)
        .and_then(|info| info.relationship_accessor())
        .is_some_and(RelationshipAccessor::allow_self_referential);
    // A spawning source does not exist yet, but may point at itself.
    let exists = target == source || world.entities().get_spawned(target).is_ok();
    if exists && (allow_self_referential || target != source) {
        return false;
    }
    let location = caller
        .map(|location| format!("{location}: "))
        .unwrap_or_default();
    let name = world.components().get_name(id).unwrap();
    if exists {
        warn!("{location}The {name}({target}) relationship on entity {source} points to itself. It has not been inserted.\nIf this is intended behavior self-referential relations can be enabled with the allow_self_referential attribute: #[relationship(allow_self_referential)]");
    } else {
        warn!("{location}The {name}({target}) relationship on entity {source} relates to an entity that does not exist. It has not been inserted.");
    }
    true
}
