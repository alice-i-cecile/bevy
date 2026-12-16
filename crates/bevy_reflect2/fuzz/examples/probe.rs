//! Leak probes for specific inputs.
#[path = "../src/types.rs"]
#[allow(dead_code)]
mod types;
#[path = "../src/wide.rs"]
#[allow(dead_code)]
mod wide;

use bevy_reflect2::{Typed, serde::TypedReflectDeserializer, type_registry::TypeRegistry};
use serde::de::DeserializeSeed;
use std::{
    alloc::{GlobalAlloc, Layout, System},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::atomic::{AtomicIsize, Ordering},
};
use types::*;

struct Counting;
static LIVE: AtomicIsize = AtomicIsize::new(0);
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        LIVE.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(1, Ordering::Relaxed);
        unsafe { System.dealloc(p, l) }
    }
}
#[global_allocator]
static A: Counting = Counting;

fn probe<T: Typed + bevy_reflect2::Reflect>(registry: &TypeRegistry, name: &str, json: &str) {
    std::panic::set_hook(Box::new(|_| {}));
    for round in 0..2 {
        let before = LIVE.load(Ordering::Relaxed);
        let result = catch_unwind(AssertUnwindSafe(|| {
            let mut de = serde_json::Deserializer::from_str(json);
            TypedReflectDeserializer::of::<T>(registry).deserialize(&mut de).map(|_| ()).map_err(|e| e.to_string())
        }));
        let kind = match &result { Ok(Ok(())) => "ok", Ok(Err(_)) => "err", Err(_) => "panic" };
        drop(result);
        let after = LIVE.load(Ordering::Relaxed);
        println!("{name:28} {json:24} round {round}: {kind:5} leaked {}", after - before);
    }
}

fn main() {
    let mut registry = TypeRegistry::new();
    registry.register::<Checked>();
    registry.register::<Vec<Checked>>();
    registry.register::<[Checked; 2]>();
    registry.register::<(Checked, String)>();
    registry.register::<Option<Checked>>();
    registry.register::<Holder>();
    registry.register::<HolderEnum>();
    probe::<Checked>(&registry, "Checked", r#""pp""#);
    probe::<Vec<Checked>>(&registry, "Vec<Checked>", r#"["pp"]"#);
    probe::<Vec<Checked>>(&registry, "Vec<Checked>", r#"["a","pp"]"#);
    probe::<[Checked; 2]>(&registry, "[Checked;2]", r#"["a","pp"]"#);
    probe::<(Checked, String)>(&registry, "(Checked,String)", r#"["pp",""]"#);
    probe::<Option<Checked>>(&registry, "Option<Checked>", r#""pp""#);
    probe::<HolderEnum>(&registry, "HolderEnum::A", r#"{"A":["pp",""]}"#);
    probe::<Holder>(&registry, "Holder", r#"[["pp"]]"#);
    registry.register::<Wide>();
    let tys = ["\"\"", "null", "0", "[]"];
    let object = |n: usize| {
        let fields: Vec<String> = (0..n).map(|i| format!("\"f{i}\":{}", tys[i % 4])).collect();
        format!("{{{}}}", fields.join(","))
    };
    probe::<Wide>(&registry, "Wide (66 fields, map)", &object(66));
    // Errors instead of panics
    probe::<Vec<Checked>>(&registry, "Vec<Checked>", r#"["a","xx"]"#);
    probe::<[Checked; 2]>(&registry, "[Checked;2]", r#"["a","xx"]"#);
}
