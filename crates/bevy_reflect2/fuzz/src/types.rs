//! Types that derive both `Reflect` and serde's traits, so the two can be compared.

use arbitrary::Arbitrary;
use bevy_reflect2::{Reflect, serde::{ReflectDeserialize, ReflectSerialize}};
use serde::{Deserialize, Serialize};
use std::{marker::PhantomData, sync::Arc};

macro_rules! zoo {
    ($($item:item)*) => {
        $(
            #[derive(Reflect, Serialize, Deserialize, Arbitrary, Debug)]
            $item
        )*
    };
}

zoo! {
    pub struct Unit;
    pub struct Newtype(pub String);
    pub struct Pair(pub u8, pub Option<String>);
    pub struct Named {
        pub a: String,
        pub b: Option<Vec<u16>>,
        pub c: [String; 2],
        pub d: (u8, String),
        pub e: char,
        pub f: bool,
    }
    pub enum Shape {
        Unit,
        Newtype(String),
        Tuple(u8, Vec<String>),
        Struct { x: Option<String>, y: Vec<Option<String>> },
        Triple(String, String, String),
    }
    pub struct Nums {
        pub a: u8,
        pub b: i8,
        pub c: u128,
        pub d: i128,
        pub e: usize,
        pub f: isize,
        pub g: f32,
        pub h: f64,
    }
    pub struct Zst {
        pub u: (),
        pub a: [String; 0],
        pub n: Unit,
        pub s: String,
    }
    pub struct WithIgnored {
        pub a: String,
        #[reflect(ignore, default)]
        #[serde(skip)]
        pub skipped: String,
        pub b: Vec<String>,
    }
    pub enum WithIgnoredVariant {
        Named {
            a: String,
            #[reflect(ignore, default)]
            #[serde(skip)]
            skipped: String,
            b: String,
        },
        Tuple(
            String,
            #[reflect(ignore, default)]
            #[serde(skip)]
            String,
            String,
        ),
    }
    pub struct Tree {
        pub value: String,
        pub children: Vec<Tree>,
    }
    pub struct Boxed {
        pub inner: Option<Box<Boxed>>,
        pub s: String,
    }
    pub struct Nested {
        pub grid: Vec<Vec<Option<String>>>,
        pub options: Option<Option<Option<String>>>,
        pub shapes: Vec<Shape>,
        pub tuple: (String, Option<String>, Vec<u8>),
    }
    pub enum EnumOfStructs {
        A(Named),
        B { pair: Pair, shape: Shape },
        C(Box<EnumOfStructs>),
    }
}

zoo! {
    pub struct Raw {
        pub r#type: u32,
    }
    #[expect(non_camel_case_types, reason = "Raw identifiers are usually keywords")]
    pub enum RawVariant {
        r#match,
        other(u8),
    }
    pub struct NewtypeIgnored(
        #[reflect(ignore, default)]
        #[serde(skip)]
        pub u8,
        pub String,
    );
    pub enum NewtypeIgnoredVariant {
        Tuple(
            #[reflect(ignore, default)]
            #[serde(skip)]
            u8,
            String,
        ),
    }
    pub struct Shared {
        pub a: Arc<String>,
        pub b: Option<Arc<Vec<String>>>,
        pub c: Arc<Arc<u8>>,
    }
    pub struct Phantom {
        pub p: PhantomData<String>,
        pub s: String,
    }
    pub struct BigTuple {
        pub t: (u8, String, u8, String, u8, String, u8, String, u8, String, u8, String),
    }
    pub struct Zsts {
        pub v: Vec<()>,
        pub u: Vec<Unit>,
        pub a: [(); 3],
        pub o: Option<()>,
        pub t: ((), Unit),
        pub s: String,
    }
    pub struct Generic<T> {
        pub t: T,
        pub v: Vec<T>,
    }
    pub struct Holder {
        pub items: Vec<Checked>,
        pub pair: (Checked, String),
        pub arr: [Checked; 2],
        pub opt: Option<Checked>,
        pub e: HolderEnum,
    }
    pub enum HolderEnum {
        A(Checked, String),
        B { c: Checked, s: String },
    }
}

/// Uses its own serde implementations (through `ReflectSerialize` / `ReflectDeserialize`), which
/// fail for strings starting with `x` and panic for strings starting with `pp` when deserializing,
/// and fail for `ee` and panic for `qq` when serializing.
#[derive(Reflect, Arbitrary, Debug)]
#[reflect(Serialize, Deserialize)]
pub struct Checked(pub String);

impl Serialize for Checked {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.0.starts_with("qq") {
            panic!("qq");
        }
        if self.0.starts_with("ee") {
            return Err(serde::ser::Error::custom("ee"));
        }
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Checked {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        if value.starts_with("pp") {
            panic!("pp");
        }
        if value.starts_with('x') {
            return Err(serde::de::Error::custom("x"));
        }
        Ok(Checked(value))
    }
}

pub use crate::wide::Wide;

