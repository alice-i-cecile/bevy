//! A `Deserializer` wrapper that injects an error or a panic into the Nth operation, before or after
//! the wrapped operation runs. Every deserializer method, visitor method and access method counts as
//! one operation, so running with every `target` exercises every failure path of a deserialization.

use serde::de::{
    self, DeserializeSeed, Deserializer, EnumAccess, MapAccess, SeqAccess, VariantAccess, Visitor,
};
use std::cell::Cell;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    ErrBefore,
    ErrAfter,
    PanicBefore,
    PanicAfter,
}

pub struct Faults {
    pub count: Cell<usize>,
    pub target: Cell<usize>,
    pub mode: Cell<Mode>,
    /// The operation the fault was injected into.
    pub fired: Cell<Option<&'static str>>,
}

impl Faults {
    pub fn new(target: usize, mode: Mode) -> Self {
        Self { count: Cell::new(0), target: Cell::new(target), mode: Cell::new(mode), fired: Cell::new(None) }
    }

    pub fn op_ser<R, E: serde::ser::Error>(&self, kind: &'static str, f: impl FnOnce() -> Result<R, E>) -> Result<R, E> {
        let n = self.count.get();
        self.count.set(n + 1);
        let hit = n == self.target.get();
        if hit {
            self.fired.set(Some(kind));
            match self.mode.get() {
                Mode::ErrBefore => return Err(E::custom("injected")),
                Mode::PanicBefore => panic!("injected"),
                _ => {}
            }
        }
        let result = f()?;
        if hit {
            match self.mode.get() {
                Mode::ErrAfter => return Err(E::custom("injected")),
                Mode::PanicAfter => panic!("injected"),
                _ => {}
            }
        }
        Ok(result)
    }

    fn op<R, E: de::Error>(&self, kind: &'static str, f: impl FnOnce() -> Result<R, E>) -> Result<R, E> {
        let n = self.count.get();
        self.count.set(n + 1);
        let hit = n == self.target.get();
        if hit {
            self.fired.set(Some(kind));
            match self.mode.get() {
                Mode::ErrBefore => return Err(E::custom("injected")),
                Mode::PanicBefore => panic!("injected"),
                _ => {}
            }
        }
        let result = f()?;
        if hit {
            match self.mode.get() {
                // The result is dropped, like a format that fails after producing a value
                Mode::ErrAfter => return Err(E::custom("injected")),
                Mode::PanicAfter => panic!("injected"),
                _ => {}
            }
        }
        Ok(result)
    }
}

pub struct Fd<'f, D> {
    pub inner: D,
    pub f: &'f Faults,
}

macro_rules! forward {
    ($($method:ident),* $(,)?) => {
        $(
            fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
                let f = self.f;
                f.op(stringify!($method), || self.inner.$method(FVisitor { inner: visitor, f }))
            }
        )*
    };
}

impl<'de, D: Deserializer<'de>> Deserializer<'de> for Fd<'_, D> {
    type Error = D::Error;

    forward!(
        deserialize_any, deserialize_bool, deserialize_i8, deserialize_i16, deserialize_i32,
        deserialize_i64, deserialize_i128, deserialize_u8, deserialize_u16, deserialize_u32,
        deserialize_u64, deserialize_u128, deserialize_f32, deserialize_f64, deserialize_char,
        deserialize_str, deserialize_string, deserialize_bytes, deserialize_byte_buf,
        deserialize_option, deserialize_unit, deserialize_seq, deserialize_map,
        deserialize_identifier, deserialize_ignored_any,
    );

    fn deserialize_unit_struct<V: Visitor<'de>>(self, name: &'static str, visitor: V) -> Result<V::Value, Self::Error> {
        let f = self.f;
        f.op("deserialize_unit_struct", || self.inner.deserialize_unit_struct(name, FVisitor { inner: visitor, f }))
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(self, name: &'static str, visitor: V) -> Result<V::Value, Self::Error> {
        let f = self.f;
        f.op("deserialize_newtype_struct", || self.inner.deserialize_newtype_struct(name, FVisitor { inner: visitor, f }))
    }

    fn deserialize_tuple<V: Visitor<'de>>(self, len: usize, visitor: V) -> Result<V::Value, Self::Error> {
        let f = self.f;
        f.op("deserialize_tuple", || self.inner.deserialize_tuple(len, FVisitor { inner: visitor, f }))
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(self, name: &'static str, len: usize, visitor: V) -> Result<V::Value, Self::Error> {
        let f = self.f;
        f.op("deserialize_tuple_struct", || self.inner.deserialize_tuple_struct(name, len, FVisitor { inner: visitor, f }))
    }

    fn deserialize_struct<V: Visitor<'de>>(self, name: &'static str, fields: &'static [&'static str], visitor: V) -> Result<V::Value, Self::Error> {
        let f = self.f;
        f.op("deserialize_struct", || self.inner.deserialize_struct(name, fields, FVisitor { inner: visitor, f }))
    }

    fn deserialize_enum<V: Visitor<'de>>(self, name: &'static str, variants: &'static [&'static str], visitor: V) -> Result<V::Value, Self::Error> {
        let f = self.f;
        f.op("deserialize_enum", || self.inner.deserialize_enum(name, variants, FVisitor { inner: visitor, f }))
    }

    fn is_human_readable(&self) -> bool {
        self.inner.is_human_readable()
    }
}

struct FVisitor<'f, V> {
    inner: V,
    f: &'f Faults,
}

macro_rules! visit {
    ($($method:ident($ty:ty)),* $(,)?) => {
        $(
            fn $method<E: de::Error>(self, v: $ty) -> Result<V::Value, E> {
                let f = self.f;
                f.op(stringify!($method), || self.inner.$method(v))
            }
        )*
    };
}

impl<'de, V: Visitor<'de>> Visitor<'de> for FVisitor<'_, V> {
    type Value = V::Value;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.inner.expecting(formatter)
    }

    visit!(
        visit_bool(bool), visit_i8(i8), visit_i16(i16), visit_i32(i32), visit_i64(i64),
        visit_i128(i128), visit_u8(u8), visit_u16(u16), visit_u32(u32), visit_u64(u64),
        visit_u128(u128), visit_f32(f32), visit_f64(f64), visit_char(char), visit_str(&str),
        visit_borrowed_str(&'de str), visit_string(String), visit_bytes(&[u8]),
        visit_borrowed_bytes(&'de [u8]), visit_byte_buf(Vec<u8>),
    );

    fn visit_none<E: de::Error>(self) -> Result<V::Value, E> {
        let f = self.f;
        f.op("visit_none", || self.inner.visit_none())
    }

    fn visit_unit<E: de::Error>(self) -> Result<V::Value, E> {
        let f = self.f;
        f.op("visit_unit", || self.inner.visit_unit())
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<V::Value, D::Error> {
        let f = self.f;
        f.op("visit_some", || self.inner.visit_some(Fd { inner: deserializer, f }))
    }

    fn visit_newtype_struct<D: Deserializer<'de>>(self, deserializer: D) -> Result<V::Value, D::Error> {
        let f = self.f;
        f.op("visit_newtype_struct", || self.inner.visit_newtype_struct(Fd { inner: deserializer, f }))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<V::Value, A::Error> {
        let f = self.f;
        f.op("visit_seq", || self.inner.visit_seq(FSeq { inner: seq, f }))
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<V::Value, A::Error> {
        let f = self.f;
        f.op("visit_map", || self.inner.visit_map(FMap { inner: map, f }))
    }

    fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<V::Value, A::Error> {
        let f = self.f;
        f.op("visit_enum", || self.inner.visit_enum(FEnum { inner: data, f }))
    }
}

struct FSeed<'f, T> {
    seed: T,
    f: &'f Faults,
}

impl<'de, T: DeserializeSeed<'de>> DeserializeSeed<'de> for FSeed<'_, T> {
    type Value = T::Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<T::Value, D::Error> {
        let f = self.f;
        self.seed.deserialize(Fd { inner: deserializer, f })
    }
}

struct FSeq<'f, A> {
    inner: A,
    f: &'f Faults,
}

impl<'de, A: SeqAccess<'de>> SeqAccess<'de> for FSeq<'_, A> {
    type Error = A::Error;

    fn next_element_seed<T: DeserializeSeed<'de>>(&mut self, seed: T) -> Result<Option<T::Value>, A::Error> {
        let f = self.f;
        f.op("next_element", || self.inner.next_element_seed(FSeed { seed, f }))
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

struct FMap<'f, A> {
    inner: A,
    f: &'f Faults,
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for FMap<'_, A> {
    type Error = A::Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(&mut self, seed: K) -> Result<Option<K::Value>, A::Error> {
        let f = self.f;
        f.op("next_key", || self.inner.next_key_seed(FSeed { seed, f }))
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, A::Error> {
        let f = self.f;
        f.op("next_value", || self.inner.next_value_seed(FSeed { seed, f }))
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

struct FEnum<'f, A> {
    inner: A,
    f: &'f Faults,
}

impl<'de, 'f, A: EnumAccess<'de>> EnumAccess<'de> for FEnum<'f, A> {
    type Error = A::Error;
    type Variant = FVariant<'f, A::Variant>;

    fn variant_seed<V: DeserializeSeed<'de>>(self, seed: V) -> Result<(V::Value, Self::Variant), A::Error> {
        let f = self.f;
        f.op("variant", || {
            self.inner
                .variant_seed(FSeed { seed, f })
                .map(|(value, inner)| (value, FVariant { inner, f }))
        })
    }
}

struct FVariant<'f, A> {
    inner: A,
    f: &'f Faults,
}

impl<'de, A: VariantAccess<'de>> VariantAccess<'de> for FVariant<'_, A> {
    type Error = A::Error;

    fn unit_variant(self) -> Result<(), A::Error> {
        let f = self.f;
        f.op("unit_variant", || self.inner.unit_variant())
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, A::Error> {
        let f = self.f;
        f.op("newtype_variant", || self.inner.newtype_variant_seed(FSeed { seed, f }))
    }

    fn tuple_variant<V: Visitor<'de>>(self, len: usize, visitor: V) -> Result<V::Value, A::Error> {
        let f = self.f;
        f.op("tuple_variant", || self.inner.tuple_variant(len, FVisitor { inner: visitor, f }))
    }

    fn struct_variant<V: Visitor<'de>>(self, fields: &'static [&'static str], visitor: V) -> Result<V::Value, A::Error> {
        let f = self.f;
        f.op("struct_variant", || self.inner.struct_variant(fields, FVisitor { inner: visitor, f }))
    }
}
