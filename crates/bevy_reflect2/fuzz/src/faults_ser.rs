//! A `Serializer` wrapper that injects an error or a panic into the Nth operation, before or after
//! the wrapped operation runs (see `faults.rs`).

use crate::faults::Faults;
use serde::ser::{
    self, Serialize, SerializeMap, SerializeSeq, SerializeStruct, SerializeStructVariant,
    SerializeTuple, SerializeTupleStruct, SerializeTupleVariant, Serializer,
};

pub struct Fs<'f, S> {
    pub inner: S,
    pub f: &'f Faults,
}

struct FValue<'f, 'v, T: ?Sized> {
    value: &'v T,
    f: &'f Faults,
}

impl<T: Serialize + ?Sized> Serialize for FValue<'_, '_, T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.value.serialize(Fs { inner: serializer, f: self.f })
    }
}

macro_rules! scalar {
    ($($method:ident($ty:ty)),* $(,)?) => {
        $(
            fn $method(self, v: $ty) -> Result<Self::Ok, Self::Error> {
                let f = self.f;
                f.op_ser(stringify!($method), || self.inner.$method(v))
            }
        )*
    };
}

impl<'f, S: Serializer> Serializer for Fs<'f, S> {
    type Ok = S::Ok;
    type Error = S::Error;
    type SerializeSeq = FCompound<'f, S::SerializeSeq>;
    type SerializeTuple = FCompound<'f, S::SerializeTuple>;
    type SerializeTupleStruct = FCompound<'f, S::SerializeTupleStruct>;
    type SerializeTupleVariant = FCompound<'f, S::SerializeTupleVariant>;
    type SerializeMap = FCompound<'f, S::SerializeMap>;
    type SerializeStruct = FCompound<'f, S::SerializeStruct>;
    type SerializeStructVariant = FCompound<'f, S::SerializeStructVariant>;

    scalar!(
        serialize_bool(bool), serialize_i8(i8), serialize_i16(i16), serialize_i32(i32),
        serialize_i64(i64), serialize_i128(i128), serialize_u8(u8), serialize_u16(u16),
        serialize_u32(u32), serialize_u64(u64), serialize_u128(u128), serialize_f32(f32),
        serialize_f64(f64), serialize_char(char), serialize_str(&str), serialize_bytes(&[u8]),
    );

    fn serialize_none(self) -> Result<S::Ok, S::Error> {
        let f = self.f;
        f.op_ser("serialize_none", || self.inner.serialize_none())
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<S::Ok, S::Error> {
        let f = self.f;
        f.op_ser("serialize_some", || self.inner.serialize_some(&FValue { value, f }))
    }

    fn serialize_unit(self) -> Result<S::Ok, S::Error> {
        let f = self.f;
        f.op_ser("serialize_unit", || self.inner.serialize_unit())
    }

    fn serialize_unit_struct(self, name: &'static str) -> Result<S::Ok, S::Error> {
        let f = self.f;
        f.op_ser("serialize_unit_struct", || self.inner.serialize_unit_struct(name))
    }

    fn serialize_unit_variant(self, name: &'static str, index: u32, variant: &'static str) -> Result<S::Ok, S::Error> {
        let f = self.f;
        f.op_ser("serialize_unit_variant", || self.inner.serialize_unit_variant(name, index, variant))
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(self, name: &'static str, value: &T) -> Result<S::Ok, S::Error> {
        let f = self.f;
        f.op_ser("serialize_newtype_struct", || self.inner.serialize_newtype_struct(name, &FValue { value, f }))
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(self, name: &'static str, index: u32, variant: &'static str, value: &T) -> Result<S::Ok, S::Error> {
        let f = self.f;
        f.op_ser("serialize_newtype_variant", || self.inner.serialize_newtype_variant(name, index, variant, &FValue { value, f }))
    }

    fn serialize_seq(self, len: Option<usize>) -> Result<Self::SerializeSeq, S::Error> {
        let f = self.f;
        f.op_ser("serialize_seq", || self.inner.serialize_seq(len).map(|inner| FCompound { inner, f }))
    }

    fn serialize_tuple(self, len: usize) -> Result<Self::SerializeTuple, S::Error> {
        let f = self.f;
        f.op_ser("serialize_tuple", || self.inner.serialize_tuple(len).map(|inner| FCompound { inner, f }))
    }

    fn serialize_tuple_struct(self, name: &'static str, len: usize) -> Result<Self::SerializeTupleStruct, S::Error> {
        let f = self.f;
        f.op_ser("serialize_tuple_struct", || self.inner.serialize_tuple_struct(name, len).map(|inner| FCompound { inner, f }))
    }

    fn serialize_tuple_variant(self, name: &'static str, index: u32, variant: &'static str, len: usize) -> Result<Self::SerializeTupleVariant, S::Error> {
        let f = self.f;
        f.op_ser("serialize_tuple_variant", || self.inner.serialize_tuple_variant(name, index, variant, len).map(|inner| FCompound { inner, f }))
    }

    fn serialize_map(self, len: Option<usize>) -> Result<Self::SerializeMap, S::Error> {
        let f = self.f;
        f.op_ser("serialize_map", || self.inner.serialize_map(len).map(|inner| FCompound { inner, f }))
    }

    fn serialize_struct(self, name: &'static str, len: usize) -> Result<Self::SerializeStruct, S::Error> {
        let f = self.f;
        f.op_ser("serialize_struct", || self.inner.serialize_struct(name, len).map(|inner| FCompound { inner, f }))
    }

    fn serialize_struct_variant(self, name: &'static str, index: u32, variant: &'static str, len: usize) -> Result<Self::SerializeStructVariant, S::Error> {
        let f = self.f;
        f.op_ser("serialize_struct_variant", || self.inner.serialize_struct_variant(name, index, variant, len).map(|inner| FCompound { inner, f }))
    }

    fn is_human_readable(&self) -> bool {
        self.inner.is_human_readable()
    }
}

pub struct FCompound<'f, C> {
    inner: C,
    f: &'f Faults,
}

impl<C: SerializeSeq> SerializeSeq for FCompound<'_, C> {
    type Ok = C::Ok;
    type Error = C::Error;

    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), C::Error> {
        let f = self.f;
        f.op_ser("seq element", || self.inner.serialize_element(&FValue { value, f }))
    }

    fn end(self) -> Result<C::Ok, C::Error> {
        let f = self.f;
        f.op_ser("seq end", || self.inner.end())
    }
}

impl<C: SerializeTuple> SerializeTuple for FCompound<'_, C> {
    type Ok = C::Ok;
    type Error = C::Error;

    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), C::Error> {
        let f = self.f;
        f.op_ser("tuple element", || self.inner.serialize_element(&FValue { value, f }))
    }

    fn end(self) -> Result<C::Ok, C::Error> {
        let f = self.f;
        f.op_ser("tuple end", || self.inner.end())
    }
}

impl<C: SerializeTupleStruct> SerializeTupleStruct for FCompound<'_, C> {
    type Ok = C::Ok;
    type Error = C::Error;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), C::Error> {
        let f = self.f;
        f.op_ser("tuple struct field", || self.inner.serialize_field(&FValue { value, f }))
    }

    fn end(self) -> Result<C::Ok, C::Error> {
        let f = self.f;
        f.op_ser("tuple struct end", || self.inner.end())
    }
}

impl<C: SerializeTupleVariant> SerializeTupleVariant for FCompound<'_, C> {
    type Ok = C::Ok;
    type Error = C::Error;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), C::Error> {
        let f = self.f;
        f.op_ser("tuple variant field", || self.inner.serialize_field(&FValue { value, f }))
    }

    fn end(self) -> Result<C::Ok, C::Error> {
        let f = self.f;
        f.op_ser("tuple variant end", || self.inner.end())
    }
}

impl<C: SerializeMap> SerializeMap for FCompound<'_, C> {
    type Ok = C::Ok;
    type Error = C::Error;

    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), C::Error> {
        let f = self.f;
        f.op_ser("map key", || self.inner.serialize_key(&FValue { value: key, f }))
    }

    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), C::Error> {
        let f = self.f;
        f.op_ser("map value", || self.inner.serialize_value(&FValue { value, f }))
    }

    fn end(self) -> Result<C::Ok, C::Error> {
        let f = self.f;
        f.op_ser("map end", || self.inner.end())
    }
}

impl<C: SerializeStruct> SerializeStruct for FCompound<'_, C> {
    type Ok = C::Ok;
    type Error = C::Error;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, key: &'static str, value: &T) -> Result<(), C::Error> {
        let f = self.f;
        f.op_ser("struct field", || self.inner.serialize_field(key, &FValue { value, f }))
    }

    fn end(self) -> Result<C::Ok, C::Error> {
        let f = self.f;
        f.op_ser("struct end", || self.inner.end())
    }
}

impl<C: SerializeStructVariant> SerializeStructVariant for FCompound<'_, C> {
    type Ok = C::Ok;
    type Error = C::Error;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, key: &'static str, value: &T) -> Result<(), C::Error> {
        let f = self.f;
        f.op_ser("struct variant field", || self.inner.serialize_field(key, &FValue { value, f }))
    }

    fn end(self) -> Result<C::Ok, C::Error> {
        let f = self.f;
        f.op_ser("struct variant end", || self.inner.end())
    }
}

pub fn custom<E: ser::Error>(message: &str) -> E {
    E::custom(message)
}
