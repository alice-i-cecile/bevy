//! Definitions for [`Component`] reflection.
//! This allows inserting, updating, removing and generally interacting with components
//! whose types are only known at runtime.
//!
//! This module exports two types: [`ReflectComponentFns`] and [`ReflectComponent`].
//!
//! # Architecture
//!
//! [`ReflectComponent`] wraps a [`ReflectComponentFns`]. In fact, each method on
//! [`ReflectComponent`] wraps a call to a function pointer field in `ReflectComponentFns`.
//!
//! ## Who creates `ReflectComponent`s?
//!
//! When a user adds the `#[reflect(Component)]` attribute to their `#[derive(Reflect)]`
//! type, it tells the derive macro for `Reflect` to add the following single line to its
//! [`get_type_registration`] method (see the relevant code[^1]).
//!
//! ```
//! # use bevy_reflect::{CreateTypeData, Reflect};
//! # use bevy_ecs::prelude::{ReflectComponent, Component};
//! # #[derive(Default, Reflect, Component)]
//! # struct A;
//! # impl A {
//! #   fn foo() {
//! # let mut registration = bevy_reflect::TypeRegistration::of::<A>();
//! registration.insert::<ReflectComponent>(CreateTypeData::<Self>::create_type_data(()));
//! #   }
//! # }
//! ```
//!
//! This line adds a `ReflectComponent` to the registration data for the type in question.
//! The user can access the `ReflectComponent` for type `T` through the type registry,
//! as per the `trait_reflection.rs` example.
//!
//! The `CreateTypeData::<Self>::create_type_data(())` in the previous line calls the
//! `CreateTypeData<C>` implementation of `ReflectComponent`.
//!
//! The `CreateTypeData<C>` impl creates a function per field of [`ReflectComponentFns`].
//! In those functions, we call generic methods on [`World`] and [`EntityWorldMut`].
//!
//! The result is a `ReflectComponent` completely independent of `C`, yet capable
//! of using generic ECS methods such as `entity.get::<C>()` to get `&dyn Reflect`
//! with underlying type `C`, without the `C` appearing in the type signature.
//!
//! ## A note on code generation
//!
//! A downside of this approach is that monomorphized code (ie: concrete code
//! for generics) is generated **unconditionally**, regardless of whether it ends
//! up used or not.
//!
//! Adding `N` fields on `ReflectComponentFns` will generate `N × M` additional
//! functions, where `M` is how many types derive `#[reflect(Component)]`.
//!
//! Those functions will increase the size of the final app binary.
//!
//! [^1]: `crates/bevy_reflect/bevy_reflect_derive/src/registration.rs`
//!
//! [`get_type_registration`]: bevy_reflect::GetTypeRegistration::get_type_registration

use super::from_reflect_with_fallback;
use crate::change_detection::DetectChangesMut;
use crate::{
    change_detection::Mut,
    component::{ComponentId, ComponentMutability},
    entity::{Entity, EntityMapper},
    prelude::Component,
    world::{
        unsafe_world_cell::UnsafeEntityCell, EntityMut, EntityWorldMut, FilteredEntityMut,
        FilteredEntityRef, World,
    },
};
use alloc::boxed::Box;
use bevy_reflect::{CreateTypeData, FromReflect, PartialReflect, Reflect, TypePath, TypeRegistry};
use bevy_utils::prelude::DebugName;
use log::warn;

/// A struct used to operate on reflected [`Component`] trait of a type.
///
/// A [`ReflectComponent`] for type `T` can be obtained via
/// [`bevy_reflect::TypeRegistration::data`].
#[derive(Clone)]
pub struct ReflectComponent(ReflectComponentFns);

/// The raw function pointers needed to make up a [`ReflectComponent`].
///
/// This is used when creating custom implementations of [`ReflectComponent`] with
/// [`ReflectComponent::new()`].
///
/// > **Note:**
/// > Creating custom implementations of [`ReflectComponent`] is an advanced feature that most users
/// > will not need.
/// > Usually a [`ReflectComponent`] is created for a type by deriving [`Reflect`]
/// > and adding the `#[reflect(Component)]` attribute.
/// > After adding the component to the [`TypeRegistry`],
/// > its [`ReflectComponent`] can then be retrieved when needed.
///
/// Creating a custom [`ReflectComponent`] may be useful if you need to create new component types
/// at runtime, for example, for scripting implementations.
///
/// By creating a custom [`ReflectComponent`] and inserting it into a type's
/// [`TypeRegistration`][bevy_reflect::TypeRegistration],
/// you can modify the way that reflected components of that type will be inserted into the Bevy
/// world.
#[derive(Clone)]
pub struct ReflectComponentFns {
    /// Function pointer implementing [`ReflectComponent::insert()`].
    pub insert: fn(&mut EntityWorldMut, &dyn PartialReflect, &TypeRegistry),
    /// Function pointer implementing [`ReflectComponent::apply()`].
    pub apply: fn(EntityMut, &dyn PartialReflect),
    /// Function pointer implementing [`ReflectComponent::modify()`].
    pub modify: fn(
        &mut EntityWorldMut,
        &mut dyn FnMut(&mut dyn Reflect) -> bool,
    ) -> Result<ReflectModify, ReflectModifyError>,
    /// Function pointer implementing [`ReflectComponent::apply_or_insert_mapped()`].
    pub apply_or_insert_mapped:
        fn(&mut EntityWorldMut, &dyn PartialReflect, &TypeRegistry, &mut dyn EntityMapper),
    /// Function pointer implementing [`ReflectComponent::remove()`].
    pub remove: fn(&mut EntityWorldMut),
    /// Function pointer implementing [`ReflectComponent::take()`].
    pub take: fn(&mut EntityWorldMut) -> Option<Box<dyn Reflect>>,
    /// Function pointer implementing [`ReflectComponent::contains()`].
    pub contains: fn(FilteredEntityRef) -> bool,
    /// Function pointer implementing [`ReflectComponent::reflect()`].
    pub reflect: for<'w> fn(FilteredEntityRef<'w, '_>) -> Option<&'w dyn Reflect>,
    /// Function pointer implementing [`ReflectComponent::reflect_mut()`].
    pub reflect_mut: for<'w> fn(FilteredEntityMut<'w, '_>) -> Option<Mut<'w, dyn Reflect>>,
    /// Function pointer implementing [`ReflectComponent::map_entities()`].
    pub map_entities: fn(&mut dyn Reflect, &mut dyn EntityMapper),
    /// Function pointer implementing [`ReflectComponent::reflect_unchecked_mut()`].
    ///
    /// # Safety
    /// The function may only be called with an [`UnsafeEntityCell`] that can be used to mutably access the relevant component on the given entity.
    pub reflect_unchecked_mut: unsafe fn(UnsafeEntityCell<'_>) -> Option<Mut<'_, dyn Reflect>>,
    /// Function pointer implementing [`ReflectComponent::copy()`].
    pub copy: fn(&World, &mut World, Entity, Entity, &TypeRegistry),
    /// Function pointer implementing [`ReflectComponent::register_component()`].
    pub register_component: fn(&mut World) -> ComponentId,
}

impl ReflectComponentFns {
    /// Get the default set of [`ReflectComponentFns`] for a specific component type using its
    /// [`CreateTypeData`] implementation.
    ///
    /// This is useful if you want to start with the default implementation before overriding some
    /// of the functions to create a custom implementation.
    pub fn new<T: Component + Reflect + FromReflect + TypePath>() -> Self {
        <ReflectComponent as CreateTypeData<T>>::create_type_data(()).0
    }
}

impl ReflectComponent {
    /// Insert a reflected [`Component`] into the entity like [`insert()`](EntityWorldMut::insert).
    pub fn insert(
        &self,
        entity: &mut EntityWorldMut,
        component: &dyn PartialReflect,
        registry: &TypeRegistry,
    ) {
        (self.0.insert)(entity, component, registry);
    }

    /// Uses reflection to set the value of this [`Component`] type in the entity to the given value.
    ///
    /// # Panics
    ///
    /// Panics if there is no [`Component`] of the given type.
    ///
    /// Will also panic if [`Component`] is immutable.
    ///
    /// [`Relationship`](crate::relationship::Relationship) and [`RelationshipTarget`](crate::relationship::RelationshipTarget)
    /// components are never modified in place: this logs a warning and does nothing. Insert a new value instead.
    pub fn apply<'a>(&self, entity: impl Into<EntityMut<'a>>, component: &dyn PartialReflect) {
        (self.0.apply)(entity.into(), component);
    }

    /// Modifies the value of this [`Component`] type on the entity through reflection.
    ///
    /// `f` edits the value and returns whether it changed it.
    ///
    /// Mutable components are edited in place, and only marked as changed if `f` returns `true`:
    /// edits made before returning `false` are kept without being detected as changes.
    /// Immutable components and components that are part of a relationship
    /// (such as [`ChildOf`](crate::hierarchy::ChildOf) and [`Children`](crate::hierarchy::Children))
    /// are cloned, edited, then inserted if `f` returns `true`, so their hooks run and relationships stay in sync.
    /// Cloning uses [`PartialReflect::reflect_clone`](bevy_reflect::PartialReflect::reflect_clone), so their reflected clone must be exact.
    ///
    /// # Errors
    ///
    /// Returns [`ReflectModifyError`] without calling `f` if the entity does not have this component,
    /// or if the component must be cloned but cannot be.
    pub fn modify(
        &self,
        entity: &mut EntityWorldMut,
        f: impl FnOnce(&mut dyn Reflect) -> bool,
    ) -> Result<ReflectModify, ReflectModifyError> {
        let mut f = Some(f);
        (self.0.modify)(entity, &mut |value| {
            // Called at most once.
            (f.take().unwrap())(value)
        })
    }

    /// Uses reflection to set the value of this [`Component`] type in the entity to the given value or insert a new one if it does not exist.
    ///
    /// # Panics
    ///
    /// Panics if [`Component`] is immutable.
    pub fn apply_or_insert_mapped(
        &self,
        entity: &mut EntityWorldMut,
        component: &dyn PartialReflect,
        registry: &TypeRegistry,
        map: &mut dyn EntityMapper,
    ) {
        (self.0.apply_or_insert_mapped)(entity, component, registry, map);
    }

    /// Removes this [`Component`] type from the entity. Does nothing if it doesn't exist.
    pub fn remove(&self, entity: &mut EntityWorldMut) {
        (self.0.remove)(entity);
    }

    /// Removes this [`Component`] from the entity and returns its previous value.
    pub fn take(&self, entity: &mut EntityWorldMut) -> Option<Box<dyn Reflect>> {
        (self.0.take)(entity)
    }

    /// Returns whether entity contains this [`Component`]
    pub fn contains<'w, 's>(&self, entity: impl Into<FilteredEntityRef<'w, 's>>) -> bool {
        (self.0.contains)(entity.into())
    }

    /// Gets the value of this [`Component`] type from the entity as a reflected reference.
    pub fn reflect<'w, 's>(
        &self,
        entity: impl Into<FilteredEntityRef<'w, 's>>,
    ) -> Option<&'w dyn Reflect> {
        (self.0.reflect)(entity.into())
    }

    /// Gets the value of this [`Component`] type from the entity as a mutable reflected reference.
    ///
    /// # Panics
    ///
    /// Panics if [`Component`] is immutable.
    ///
    /// [`Relationship`](crate::relationship::Relationship) and [`RelationshipTarget`](crate::relationship::RelationshipTarget)
    /// components are never modified in place: this logs a warning and returns `None`. Insert a new value instead.
    pub fn reflect_mut<'w, 's>(
        &self,
        entity: impl Into<FilteredEntityMut<'w, 's>>,
    ) -> Option<Mut<'w, dyn Reflect>> {
        (self.0.reflect_mut)(entity.into())
    }

    /// # Safety
    /// This method does not prevent you from having two mutable pointers to the same data,
    /// violating Rust's aliasing rules. To avoid this:
    /// * Only call this method with a [`UnsafeEntityCell`] that may be used to mutably access the component on the entity `entity`
    /// * Don't call this method more than once in the same scope for a given [`Component`].
    ///
    /// # Panics
    ///
    /// Panics if [`Component`] is immutable.
    ///
    /// [`Relationship`](crate::relationship::Relationship) and [`RelationshipTarget`](crate::relationship::RelationshipTarget)
    /// components are never modified in place: this logs a warning and returns `None`. Insert a new value instead.
    pub unsafe fn reflect_unchecked_mut<'a>(
        &self,
        entity: UnsafeEntityCell<'a>,
    ) -> Option<Mut<'a, dyn Reflect>> {
        // SAFETY: safety requirements deferred to caller
        unsafe { (self.0.reflect_unchecked_mut)(entity) }
    }

    /// Gets the value of this [`Component`] type from entity from `source_world` and [applies](Self::apply()) it to the value of this [`Component`] type in entity in `destination_world`.
    ///
    /// # Panics
    ///
    /// Panics if there is no [`Component`] of the given type or either entity does not exist.
    pub fn copy(
        &self,
        source_world: &World,
        destination_world: &mut World,
        source_entity: Entity,
        destination_entity: Entity,
        registry: &TypeRegistry,
    ) {
        (self.0.copy)(
            source_world,
            destination_world,
            source_entity,
            destination_entity,
            registry,
        );
    }

    /// Register the type of this [`Component`] in [`World`], returning its [`ComponentId`].
    pub fn register_component(&self, world: &mut World) -> ComponentId {
        (self.0.register_component)(world)
    }

    /// Create a custom implementation of [`ReflectComponent`].
    ///
    /// This is an advanced feature,
    /// useful for scripting implementations,
    /// that should not be used by most users
    /// unless you know what you are doing.
    ///
    /// Usually you should derive [`Reflect`] and add the `#[reflect(Component)]` component
    /// to generate a [`ReflectComponent`] implementation automatically.
    ///
    /// See [`ReflectComponentFns`] for more information.
    pub fn new(fns: ReflectComponentFns) -> Self {
        Self(fns)
    }

    /// The underlying function pointers implementing methods on `ReflectComponent`.
    ///
    /// This is useful when you want to keep track locally of an individual
    /// function pointer.
    ///
    /// Calling [`TypeRegistry::get`] followed by
    /// [`TypeRegistration::data::<ReflectComponent>`] can be costly if done several
    /// times per frame. Consider cloning [`ReflectComponent`] and keeping it
    /// between frames, cloning a `ReflectComponent` is very cheap.
    ///
    /// If you only need a subset of the methods on `ReflectComponent`,
    /// use `fn_pointers` to get the underlying [`ReflectComponentFns`]
    /// and copy the subset of function pointers you care about.
    ///
    /// [`TypeRegistration::data::<ReflectComponent>`]: bevy_reflect::TypeRegistration::data
    /// [`TypeRegistry::get`]: bevy_reflect::TypeRegistry::get
    pub fn fn_pointers(&self) -> &ReflectComponentFns {
        &self.0
    }

    /// Calls a dynamic version of [`Component::map_entities`].
    pub fn map_entities(&self, component: &mut dyn Reflect, func: &mut dyn EntityMapper) {
        (self.0.map_entities)(component, func);
    }
}

/// The outcome of [`ReflectComponent::modify`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReflectModify {
    /// The edit made no change.
    Unchanged,
    /// The edit was applied.
    Changed,
    /// The edit was applied, then adjusted or rejected to keep relationships consistent:
    /// the component's value differs from the edited one.
    Adjusted,
}

/// An error returned by [`ReflectComponent::modify`].
#[derive(Debug, thiserror::Error)]
pub enum ReflectModifyError {
    /// The entity does not have the component.
    #[error("the entity does not have the component")]
    Missing,
    /// The component must be cloned to be modified, but cannot be.
    #[error("the component cannot be cloned to be modified: {0}")]
    NotCloneable(bevy_reflect::ReflectCloneError),
}

/// Returns true, logging a warning, if `C` is part of a relationship.
///
/// Relationships are kept in sync when they are inserted, so reflection never mutates them in place.
fn refuse_relationship_mutation<C: Component>(method: &str) -> bool {
    if C::relationship_accessor().is_none() {
        return false;
    }
    warn!(
        "Cannot call `ReflectComponent::{method}` on component {}: relationship components cannot be modified in place. Insert a new value instead.",
        DebugName::type_name::<C>().shortname(),
    );
    true
}

impl<C: Component + Reflect + TypePath> CreateTypeData<C> for ReflectComponent {
    fn create_type_data(_input: ()) -> Self {
        // TODO: Currently we panic if a component is immutable and you use
        // reflection to mutate it. Perhaps the mutation methods should be fallible?
        ReflectComponent(ReflectComponentFns {
            insert: |entity, reflected_component, registry| {
                let component = entity.world_scope(|world| {
                    from_reflect_with_fallback::<C>(reflected_component, world, registry)
                });
                entity.insert(component);
            },
            apply: |mut entity, reflected_component| {
                if refuse_relationship_mutation::<C>("apply") {
                    return;
                }
                if !C::Mutability::MUTABLE {
                    let name = DebugName::type_name::<C>();
                    let name = name.shortname();
                    panic!("Cannot call `ReflectComponent::apply` on component {name}. It is immutable, and cannot modified through reflection");
                }

                // SAFETY: guard ensures `C` is a mutable component
                let mut component = unsafe { entity.get_mut_assume_mutable::<C>() }.unwrap();
                component.apply(reflected_component);
            },
            modify: |entity, f| {
                let edits_in_place = C::Mutability::MUTABLE && C::relationship_accessor().is_none();
                if edits_in_place {
                    // SAFETY: guard ensures `C` is a mutable component
                    let Some(mut component) = (unsafe { entity.get_mut_assume_mutable::<C>() })
                    else {
                        return Err(ReflectModifyError::Missing);
                    };
                    if !f(component.bypass_change_detection()) {
                        return Ok(ReflectModify::Unchanged);
                    }
                    component.set_changed();
                    return Ok(ReflectModify::Changed);
                }

                let Some(current) = entity.get::<C>() else {
                    return Err(ReflectModifyError::Missing);
                };
                let mut component = current
                    .reflect_clone_and_take::<C>()
                    .map_err(ReflectModifyError::NotCloneable)?;
                if !f(&mut component) {
                    return Ok(ReflectModify::Unchanged);
                }
                let expected = component.reflect_clone().ok();
                entity.insert(component);
                // Inserting keeps relationships consistent, which may adjust or reject the value.
                let applied = match (expected, entity.get::<C>()) {
                    (Some(expected), Some(current)) => current
                        .reflect_partial_eq(expected.as_partial_reflect())
                        .unwrap_or(true),
                    (_, current) => current.is_some(),
                };
                Ok(if applied {
                    ReflectModify::Changed
                } else {
                    ReflectModify::Adjusted
                })
            },
            apply_or_insert_mapped: |entity, reflected_component, registry, mut mapper| {
                // Relationships are kept in sync on insertion, so they are never modified in place.
                let is_relationship = entity
                    .world()
                    .component_id::<C>()
                    .and_then(|id| entity.world().components().get_info(id))
                    .is_some_and(|info| info.relationship_accessor().is_some());
                if C::Mutability::MUTABLE && !is_relationship {
                    // SAFETY: guard ensures `C` is a mutable component
                    if let Some(mut component) = unsafe { entity.get_mut_assume_mutable::<C>() } {
                        component.apply(reflected_component.as_partial_reflect());
                        C::map_entities(&mut component, &mut mapper);
                    } else {
                        let mut component = entity.world_scope(|world| {
                            from_reflect_with_fallback::<C>(reflected_component, world, registry)
                        });
                        C::map_entities(&mut component, &mut mapper);
                        entity.insert(component);
                    }
                } else {
                    let mut component = entity.world_scope(|world| {
                        from_reflect_with_fallback::<C>(reflected_component, world, registry)
                    });
                    C::map_entities(&mut component, &mut mapper);
                    entity.insert(component);
                }
            },
            remove: |entity| {
                entity.remove::<C>();
            },
            take: |entity| {
                entity
                    .take::<C>()
                    .map(|component| Box::new(component).into_reflect())
            },
            contains: |entity| entity.contains::<C>(),
            copy: |source_world, destination_world, source_entity, destination_entity, registry| {
                let source_component = source_world.get::<C>(source_entity).unwrap();
                let destination_component =
                    from_reflect_with_fallback::<C>(source_component, destination_world, registry);
                destination_world
                    .entity_mut(destination_entity)
                    .insert(destination_component);
            },
            reflect: |entity| entity.get::<C>().map(|c| c as &dyn Reflect),
            reflect_mut: |entity| {
                if refuse_relationship_mutation::<C>("reflect_mut") {
                    return None;
                }
                if !C::Mutability::MUTABLE {
                    let name = DebugName::type_name::<C>();
                    let name = name.shortname();
                    panic!("Cannot call `ReflectComponent::reflect_mut` on component {name}. It is immutable, and cannot modified through reflection");
                }

                // SAFETY: guard ensures `C` is a mutable component
                unsafe {
                    entity
                        .into_mut_assume_mutable::<C>()
                        .map(|c| c.map_unchanged(|value| value as &mut dyn Reflect))
                }
            },
            reflect_unchecked_mut: |entity| {
                if refuse_relationship_mutation::<C>("reflect_unchecked_mut") {
                    return None;
                }
                if !C::Mutability::MUTABLE {
                    let name = DebugName::type_name::<C>();
                    let name = name.shortname();
                    panic!("Cannot call `ReflectComponent::reflect_unchecked_mut` on component {name}. It is immutable, and cannot modified through reflection");
                }

                // SAFETY: reflect_unchecked_mut is an unsafe function pointer used by
                // `reflect_unchecked_mut` which must be called with an UnsafeEntityCell with access to the component `C` on the `entity`
                // guard ensures `C` is a mutable component
                let c = unsafe { entity.get_mut_assume_mutable::<C>() };
                c.map(|c| c.map_unchanged(|value| value as &mut dyn Reflect))
            },
            register_component: |world: &mut World| -> ComponentId {
                world.register_component::<C>()
            },
            map_entities: |reflect: &mut dyn Reflect, mut mapper: &mut dyn EntityMapper| {
                let component = reflect.downcast_mut::<C>().unwrap();
                Component::map_entities(component, &mut mapper);
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use bevy_reflect::{CreateTypeData, PartialReflect};

    use super::{ReflectComponent, ReflectModify, ReflectModifyError};
    use crate::{prelude::*, reflect::AppTypeRegistry, relationship::RelationshipTarget};

    #[test]
    fn relationships_are_never_modified_in_place() {
        let mut world = World::new();
        let parent = world.spawn_empty().id();
        let a = world.spawn(ChildOf(parent)).id();
        let b = world.spawn_empty().id();
        let reflect_children = <ReflectComponent as CreateTypeData<Children>>::create_type_data(());
        let reflect_child_of = <ReflectComponent as CreateTypeData<ChildOf>>::create_type_data(());

        assert!(reflect_children
            .reflect_mut(world.entity_mut(parent))
            .is_none());
        assert!(reflect_child_of.reflect_mut(world.entity_mut(a)).is_none());

        let replacement = Children::from_collection_risky(alloc::vec![b]);
        reflect_children.apply(world.entity_mut(parent), replacement.as_partial_reflect());

        assert_eq!(&**world.entity(parent).get::<Children>().unwrap(), &[a]);
        assert!(!world.entity(b).contains::<ChildOf>());

        // Inserting through reflection keeps both sides in sync.
        let registry = AppTypeRegistry::default();
        registry.write().register::<Children>();
        reflect_children.insert(
            &mut world.entity_mut(parent),
            replacement.as_partial_reflect(),
            &registry.read(),
        );
        assert_eq!(&**world.entity(parent).get::<Children>().unwrap(), &[b]);
        assert!(!world.entity(a).contains::<ChildOf>());
        assert_eq!(world.entity(b).get::<ChildOf>().unwrap().parent(), parent);
    }

    #[test]
    fn modify_keeps_relationships_in_sync() {
        use bevy_reflect::GetPath;

        let mut world = World::new();
        let parent = world.spawn_empty().id();
        let other = world.spawn_empty().id();
        let child = world.spawn(ChildOf(parent)).id();
        let reflect_child_of = <ReflectComponent as CreateTypeData<ChildOf>>::create_type_data(());
        let reparent = |to: Entity| {
            move |child_of: &mut dyn bevy_reflect::Reflect| {
                *child_of.path_mut::<Entity>(".0").unwrap() = to;
                true
            }
        };

        let modified = reflect_child_of.modify(&mut world.entity_mut(child), reparent(other));
        assert_eq!(modified.unwrap(), ReflectModify::Changed);
        assert_eq!(
            world.entity(child).get::<ChildOf>().unwrap().parent(),
            other
        );
        assert!(!world.entity(parent).contains::<Children>());
        assert_eq!(&**world.entity(other).get::<Children>().unwrap(), &[child]);

        // A child cannot be its own parent: the edit is rejected, and reported as such.
        let modified = reflect_child_of.modify(&mut world.entity_mut(child), reparent(child));
        assert_eq!(modified.unwrap(), ReflectModify::Adjusted);
        assert_eq!(
            world.entity(child).get::<ChildOf>().unwrap().parent(),
            other
        );

        // Missing components are reported, and declining a change writes nothing.
        assert!(matches!(
            reflect_child_of.modify(&mut world.entity_mut(parent), |_| true),
            Err(ReflectModifyError::Missing)
        ));
        let tick = world.change_tick();
        world.increment_change_tick();
        let modified = reflect_child_of.modify(&mut world.entity_mut(child), |_| false);
        assert_eq!(modified.unwrap(), ReflectModify::Unchanged);
        assert!(!world
            .entity(child)
            .get_ref::<ChildOf>()
            .unwrap()
            .last_changed()
            .is_newer_than(tick, world.change_tick()));
    }

    #[test]
    fn modify_edits_mutable_components_in_place_and_reinserts_immutable_ones() {
        use bevy_reflect::{GetPath, Reflect};

        #[derive(Component, Reflect)]
        struct Mutable(u8);

        #[derive(Component, Reflect, Clone)]
        #[reflect(Clone)]
        #[component(immutable)]
        struct Immutable(u8);

        #[derive(Component, Reflect)]
        #[component(immutable)]
        struct Opaque {
            value: u8,
            #[reflect(ignore)]
            secret: u8,
        }

        let mut world = World::new();
        let e = world
            .spawn((
                Mutable(1),
                Immutable(1),
                Opaque {
                    value: 1,
                    secret: 42,
                },
            ))
            .id();
        let reflect_mutable = <ReflectComponent as CreateTypeData<Mutable>>::create_type_data(());
        let reflect_immutable =
            <ReflectComponent as CreateTypeData<Immutable>>::create_type_data(());
        let reflect_opaque = <ReflectComponent as CreateTypeData<Opaque>>::create_type_data(());
        let inserted = alloc::sync::Arc::new(core::sync::atomic::AtomicUsize::new(0));
        let i = inserted.clone();
        world.add_observer(move |_: On<Insert<Immutable>>| {
            i.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        });

        for reflect in [&reflect_mutable, &reflect_immutable] {
            let modified = reflect.modify(&mut world.entity_mut(e), |value| {
                *value.path_mut::<u8>(".0").unwrap() = 2;
                true
            });
            assert_eq!(modified.unwrap(), ReflectModify::Changed);
        }
        assert_eq!(world.entity(e).get::<Mutable>().unwrap().0, 2);
        assert_eq!(world.entity(e).get::<Immutable>().unwrap().0, 2);
        assert_eq!(inserted.load(core::sync::atomic::Ordering::Relaxed), 1);

        // Components that cannot be cloned exactly are not rebuilt, which would lose ignored fields.
        let modified = reflect_opaque.modify(&mut world.entity_mut(e), |_| true);
        assert!(matches!(modified, Err(ReflectModifyError::NotCloneable(_))));
        assert_eq!(world.entity(e).get::<Opaque>().unwrap().secret, 42);
    }
}
