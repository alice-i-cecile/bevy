//! A map and a set that are reflected as `Kind::Map` and `Kind::Set`. `bevy_reflect2` has no
//! built-in implementations of either yet, so these are what exercises their serde support.

use arbitrary::Arbitrary;
use bevy_reflect2::{
    kind::{cast_map_access, cast_set_access, Kind, Map, MapAccess, RejectedEntry, Set, SetAccess},
    type_path::TypePath,
    type_registry::{GetTypeRegistration, TypeRegistration, TypeRegistry},
    type_vtable::{self, TypeVTable},
    Reflect, Type, TypeRef, Typed,
};
use serde::{
    de::{SeqAccess, Visitor},
    ser::{SerializeMap, SerializeSeq},
    Deserialize, Deserializer, Serialize, Serializer,
};
use std::{alloc::Layout, any::TypeId, fmt};

/// A key of a map, which is a unit variant so that it can be a JSON key.
#[derive(Reflect, Serialize, Deserialize, Arbitrary, Debug, PartialEq)]
pub enum Color {
    Red,
    Green,
    Blue,
}

/// Defines a map of `$key` to lists of strings, with unique keys.
macro_rules! key_map {
    ($name:ident, $key:ty) => {
        #[derive(Arbitrary, Debug, Default)]
        pub struct $name(pub Vec<($key, Vec<String>)>);

        impl $name {
            fn insert_entry(&mut self, key: $key, value: Vec<String>) -> Option<Vec<String>> {
                match self.0.iter_mut().find(|(k, _)| *k == key) {
                    Some((_, old)) => Some(std::mem::replace(old, value)),
                    None => {
                        self.0.push((key, value));
                        None
                    }
                }
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut map = serializer.serialize_map(Some(self.0.len()))?;
                for (key, value) in &self.0 {
                    map.serialize_entry(key, value)?;
                }
                map.end()
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct V;
                impl<'de> Visitor<'de> for V {
                    type Value = $name;
                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                        f.write_str("a map")
                    }
                    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<$name, A::Error> {
                        let mut out = $name::default();
                        while let Some((key, value)) = map.next_entry::<$key, Vec<String>>()? {
                            out.insert_entry(key, value);
                        }
                        Ok(out)
                    }
                }
                deserializer.deserialize_map(V)
            }
        }

        // SAFETY: `TYPE` describes this map of `$key` to `Vec<String>`
        unsafe impl Typed for $name {
            const TYPE: &'static Type = &unsafe {
                Type::new(
                    TypeId::of::<Self>(),
                    Kind::Map(Map::new(
                        TypeRef(Type::of::<$key>),
                        TypeRef(Type::of::<Vec<String>>),
                        cast_map_access::<Self>,
                    )),
                    Some(Layout::new::<Self>()),
                    TypeVTable {
                        set_default: Some(type_vtable::set_default::<Self>),
                        ..TypeVTable::new::<Self>()
                    },
                    TypePath::new_static(
                        concat!("fuzz::", stringify!($name)),
                        stringify!($name),
                        0..stringify!($name).len(),
                        Some(0..4),
                        Some(0..4),
                    ),
                )
            };
        }

        impl GetTypeRegistration for $name {
            fn get_type_registration() -> TypeRegistration {
                TypeRegistration::of::<Self>()
            }

            fn register_type_dependencies(registry: &mut TypeRegistry) {
                registry.register::<$key>();
                registry.register::<Vec<String>>();
            }
        }

        // SAFETY: every key is a `$key` and every value is a `Vec<String>`
        unsafe impl MapAccess for $name {
            fn len(&self) -> usize {
                self.0.len()
            }

            fn get(&self, key: &dyn Reflect) -> Option<&dyn Reflect> {
                let key = key.downcast_ref::<$key>()?;
                self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v as &dyn Reflect)
            }

            fn get_mut(&mut self, key: &dyn Reflect) -> Option<&mut dyn Reflect> {
                let key = key.downcast_ref::<$key>()?;
                self.0.iter_mut().find(|(k, _)| k == key).map(|(_, v)| v as &mut dyn Reflect)
            }

            fn iter(&self) -> Box<dyn Iterator<Item = (&dyn Reflect, &dyn Reflect)> + '_> {
                Box::new(self.0.iter().map(|(k, v)| (k as &dyn Reflect, v as &dyn Reflect)))
            }

            fn iter_mut(&mut self) -> Box<dyn Iterator<Item = (&dyn Reflect, &mut dyn Reflect)> + '_> {
                Box::new(self.0.iter_mut().map(|(k, v)| (&*k as &dyn Reflect, v as &mut dyn Reflect)))
            }

            fn insert(&mut self, key: Box<dyn Reflect>, value: Box<dyn Reflect>) -> Result<Option<Box<dyn Reflect>>, RejectedEntry> {
                if key.ty().type_id() != TypeId::of::<$key>() || value.ty().type_id() != TypeId::of::<Vec<String>>() {
                    return Err((key, value));
                }
                let key = key.take::<$key>().unwrap_or_else(|_| unreachable!("type was checked"));
                let value = value.take::<Vec<String>>().unwrap_or_else(|_| unreachable!("type was checked"));
                Ok(self.insert_entry(key, value).map(|old| Box::new(old) as Box<dyn Reflect>))
            }

            fn remove(&mut self, key: &dyn Reflect) -> Option<Box<dyn Reflect>> {
                let key = key.downcast_ref::<$key>()?;
                let index = self.0.iter().position(|(k, _)| k == key)?;
                Some(Box::new(self.0.remove(index).1))
            }

            fn clear(&mut self) {
                self.0.clear();
            }

            fn retain(&mut self, f: &mut dyn FnMut(&dyn Reflect, &mut dyn Reflect) -> bool) {
                self.0.retain_mut(|(k, v)| f(k, v));
            }
        }
    };
}

key_map!(StrMap, String);
key_map!(U32Map, u32);
key_map!(I128Map, i128);
key_map!(CharMap, char);
key_map!(BoolMap, bool);
key_map!(ColorMap, Color);
key_map!(PairMap, (u8, String));
key_map!(OptionMap, Option<u8>);

/// A set of lists of strings.
#[derive(Arbitrary, Debug, Default)]
pub struct VecSet(pub Vec<Vec<String>>);

impl Serialize for VecSet {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for item in &self.0 {
            seq.serialize_element(item)?;
        }
        seq.end()
    }
}

impl<'de> Deserialize<'de> for VecSet {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = VecSet;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a sequence")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<VecSet, A::Error> {
                let mut out = VecSet::default();
                while let Some(item) = seq.next_element::<Vec<String>>()? {
                    if !out.0.contains(&item) {
                        out.0.push(item);
                    }
                }
                Ok(out)
            }
        }
        deserializer.deserialize_seq(V)
    }
}

// SAFETY: `TYPE` describes `VecSet`, a set of `Vec<String>`
unsafe impl Typed for VecSet {
    const TYPE: &'static Type = &unsafe {
        Type::new(
            TypeId::of::<Self>(),
            Kind::Set(Set::new(TypeRef(Type::of::<Vec<String>>), cast_set_access::<Self>)),
            Some(Layout::new::<Self>()),
            TypeVTable {
                set_default: Some(type_vtable::set_default::<Self>),
                ..TypeVTable::new::<Self>()
            },
            TypePath::new_static("fuzz::VecSet", "VecSet", 0..6, Some(0..4), Some(0..4)),
        )
    };
}

impl GetTypeRegistration for VecSet {
    fn get_type_registration() -> TypeRegistration {
        TypeRegistration::of::<Self>()
    }

    fn register_type_dependencies(registry: &mut TypeRegistry) {
        registry.register::<Vec<String>>();
    }
}

// SAFETY: every value is a `Vec<String>`
unsafe impl SetAccess for VecSet {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn get(&self, value: &dyn Reflect) -> Option<&dyn Reflect> {
        let value = value.downcast_ref::<Vec<String>>()?;
        self.0.iter().find(|v| *v == value).map(|v| v as &dyn Reflect)
    }

    fn iter(&self) -> Box<dyn Iterator<Item = &dyn Reflect> + '_> {
        Box::new(self.0.iter().map(|v| v as &dyn Reflect))
    }

    fn insert(&mut self, value: Box<dyn Reflect>) -> Result<bool, Box<dyn Reflect>> {
        if value.ty().type_id() != TypeId::of::<Vec<String>>() {
            return Err(value);
        }
        let value = value.take::<Vec<String>>().unwrap_or_else(|_| unreachable!("type was checked"));
        if self.0.contains(&value) {
            return Ok(false);
        }
        self.0.push(value);
        Ok(true)
    }

    fn remove(&mut self, value: &dyn Reflect) -> bool {
        let Some(value) = value.downcast_ref::<Vec<String>>() else {
            return false;
        };
        let before = self.0.len();
        self.0.retain(|v| v != value);
        self.0.len() != before
    }

    fn clear(&mut self) {
        self.0.clear();
    }

    fn retain(&mut self, f: &mut dyn FnMut(&dyn Reflect) -> bool) {
        self.0.retain(|v| f(v));
    }
}

/// Holds a map and a set among other fields.
#[derive(Reflect, Serialize, Deserialize, Arbitrary, Debug)]
pub struct Collections {
    pub map: StrMap,
    pub set: VecSet,
    pub s: String,
    pub maps: Vec<StrMap>,
    pub opt: Option<VecSet>,
}
