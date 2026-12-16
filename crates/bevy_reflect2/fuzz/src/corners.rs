//! Obscure corners of Rust: layouts, niches, uninhabited and empty types, odd generics.

use arbitrary::Arbitrary;
use bevy_reflect2::Reflect;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

macro_rules! zoo {
    ($($item:item)*) => {
        $(
            #[derive(Reflect, Serialize, Deserialize, Arbitrary, Debug)]
            $item
        )*
    };
}

/// Serializes arrays of any length as tuples (serde's own impls stop at 32).
pub mod big {
    use serde::{de::Error, de::SeqAccess, de::Visitor, ser::SerializeTuple, Deserialize, Deserializer, Serialize, Serializer};
    use std::{fmt, marker::PhantomData};

    pub fn serialize<S: Serializer, T: Serialize, const N: usize>(array: &[T; N], serializer: S) -> Result<S::Ok, S::Error> {
        let mut tuple = serializer.serialize_tuple(N)?;
        for item in array {
            tuple.serialize_element(item)?;
        }
        tuple.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>, T: Deserialize<'de>, const N: usize>(deserializer: D) -> Result<[T; N], D::Error> {
        struct V<T, const N: usize>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>, const N: usize> Visitor<'de> for V<T, N> {
            type Value = [T; N];
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "an array of {N} items")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<[T; N], A::Error> {
                let mut items = Vec::with_capacity(N.min(4096));
                while items.len() < N {
                    match seq.next_element()? {
                        Some(item) => items.push(item),
                        None => return Err(A::Error::invalid_length(items.len(), &self)),
                    }
                }
                items.try_into().map_err(|_| A::Error::custom("length"))
            }
        }
        deserializer.deserialize_tuple(N, V::<T, N>(PhantomData))
    }
}

zoo! {
    #[repr(align(64))]
    pub struct Aligned64 {
        pub a: String,
        pub b: u8,
    }
    #[repr(align(4096))]
    pub struct AlignedZst;
    #[repr(C)]
    pub struct PaddedC {
        pub a: u8,
        pub b: u64,
        pub c: u8,
        pub d: u32,
        pub e: String,
    }
    #[repr(u8)]
    pub enum ReprU8 {
        A = 5,
        B(String) = 200,
        C { x: u8 } = 7,
    }
    #[repr(i8)]
    pub enum ReprI8 {
        A = -3,
        B = 100,
        C = 0,
    }
    #[repr(C)]
    pub enum ReprC {
        A(u8),
        B(String, u64),
        C,
    }
    #[repr(u64)]
    pub enum ReprU64 {
        A(Vec<String>) = 0,
        B = u64::MAX,
    }
    pub enum Niche {
        A(Box<u8>),
        B,
    }
    pub enum BoolNiche {
        A(bool),
        B,
        C(bool, bool),
    }
    pub enum MultiData {
        A(u8, bool),
        B(u16),
        C(String),
        D,
        E { x: Option<Box<u8>>, y: char },
    }
    pub struct NestedPointers {
        pub a: Option<Box<String>>,
        pub b: Option<Option<bool>>,
        pub c: Option<char>,
        pub d: Option<Arc<u8>>,
        pub e: Option<Box<Option<Box<u8>>>>,
        pub f: Box<Box<Box<String>>>,
        pub g: Arc<Vec<Option<Arc<String>>>>,
        pub h: Vec<Box<Vec<Box<u8>>>>,
    }
    pub enum EmptyVariants {
        A {},
        B(),
        C,
        D { x: u8 },
    }
    pub struct EmptyStructs {
        pub a: EmptyBraces,
        pub b: EmptyTuple,
        pub s: String,
    }
    pub struct EmptyBraces {}
    pub struct EmptyTuple();
    pub struct Uninhabited {
        #[arbitrary(value = None)]
        pub none: Option<Void>,
        #[arbitrary(value = Vec::new())]
        pub v: Vec<Void>,
        #[arbitrary(value = [])]
        pub a: [Void; 0],
        pub s: String,
    }
    pub struct Ünï {
        pub ñ: String,
        pub 名前: u8,
        pub ß: Option<Ö>,
    }
    pub enum Ö {
        Ä,
        Ü(u8),
        Ñ { ø: String },
    }
    pub struct ConstGeneric<const N: usize> {
        #[serde(with = "big")]
        pub a: [String; N],
        pub n: u8,
    }
    pub struct BigArrays {
        #[serde(with = "big")]
        pub a: [String; 40],
        #[serde(with = "big")]
        pub b: [u8; 4096],
        #[serde(with = "big")]
        pub c: [(); 100],
        #[serde(with = "big")]
        pub d: [[u8; 8]; 70],
    }
    pub struct Generic3<T, U, V> {
        pub t: T,
        pub u: U,
        pub v: V,
    }
}

/// An uninhabited enum.
#[derive(Reflect, Serialize, Deserialize, Debug)]
pub enum Void {}

pub mod lookalike {
    use super::*;

    /// Looks like `core::option::Option`, but must be serialized as an ordinary enum.
    #[derive(Reflect, Serialize, Deserialize, Arbitrary, Debug)]
    pub enum Option<T> {
        None,
        Some(T),
    }
}

#[derive(Reflect, Serialize, Deserialize, Arbitrary, Debug)]
pub struct UsesLookalike {
    pub a: lookalike::Option<String>,
    pub b: lookalike::Option<lookalike::Option<u8>>,
    pub c: Option<lookalike::Option<String>>,
}

/// Has a field that can be serialized but not deserialized.
#[derive(Reflect, Serialize, Debug)]
pub struct StaticStr {
    pub s: &'static str,
    pub n: u8,
}
