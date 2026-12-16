//! A differential fuzzer for `bevy_reflect2::serde`.
//!
//! Random values are serialized with serde's derives and with reflection, which must agree. The
//! serialized forms are then mutated, and deserialized with both, which must agree too. Each
//! reflect deserialization is also checked for panics and leaks (with a counting allocator).
//!
//! Usage: `fuzz [--seed N] [--iters N] [--start N]`. Iteration `i` is deterministic, so a crash
//! can be replayed with `--start i --iters 1` (the current iteration is written to `$FUZZ_TRACE`).

mod corners;
mod faults;
mod faults_ser;
mod maps;
mod mutate;
mod types;
mod wide;

use arbitrary::{Arbitrary, Unstructured};
use bevy_reflect2::{
    Reflect, Typed,
    serde::{
        ReflectDeserializer, ReflectDeserializerProcessor, ReflectSerializer, ReflectSerializerProcessor,
        TypedReflectDeserializer, TypedReflectSerializer, erased_serde,
    },
    Type,
    type_registry::TypeRegistry,
};
use mutate::{J, Rng, mutate_bytes, mutate_json, mutate_text};
use serde::{Serialize, de::DeserializeOwned, de::DeserializeSeed};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::RefCell,
    collections::BTreeMap,
    any::TypeId,
    fmt::Debug,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::atomic::{AtomicIsize, Ordering},
};
use faults::{Faults, Fd, Mode};
use faults_ser::Fs;
use maps::{BoolMap, CharMap, Collections, Color, ColorMap, I128Map, OptionMap, PairMap, StrMap, U32Map, VecSet};
use corners::*;
use types::*;

struct Counting;

static LIVE: AtomicIsize = AtomicIsize::new(0);
static BYTES: AtomicIsize = AtomicIsize::new(0);
static PEAK: AtomicIsize = AtomicIsize::new(0);

fn add_bytes(size: usize) {
    let now = BYTES.fetch_add(size as isize, Ordering::Relaxed) + size as isize;
    PEAK.fetch_max(now, Ordering::Relaxed);
}

// SAFETY: forwards to `System`, only counting allocations
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(1, Ordering::Relaxed);
        add_bytes(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(1, Ordering::Relaxed);
        add_bytes(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(1, Ordering::Relaxed);
        BYTES.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let delta = new_size as isize - layout.size() as isize;
        let now = BYTES.fetch_add(delta, Ordering::Relaxed) + delta;
        PEAK.fetch_max(now, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

struct Processor;

impl ReflectDeserializerProcessor for Processor {
    fn handles(&self, ty: &'static Type, _: &TypeRegistry) -> bool {
        ty.type_id() == TypeId::of::<String>()
    }

    fn deserialize<'de>(
        &self,
        _: &'static Type,
        _: &TypeRegistry,
        deserializer: &mut dyn erased_serde::Deserializer<'de>,
    ) -> Result<Box<dyn Reflect>, erased_serde::Error> {
        let value: String = erased_serde::deserialize(deserializer)?;
        match value.as_str() {
            "lie" => Ok(Box::new(1u32)),
            "err" => Err(<erased_serde::Error as serde::de::Error>::custom("err")),
            _ => Ok(Box::new(value)),
        }
    }
}

thread_local! {
    static PANIC_MESSAGE: RefCell<String> = const { RefCell::new(String::new()) };
    static CATCH_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Runs `f`, returning the panic message if it panics.
fn catch<R>(f: impl FnOnce() -> R) -> Result<R, String> {
    CATCH_DEPTH.with(|d| d.set(d.get() + 1));
    let result = catch_unwind(AssertUnwindSafe(f));
    CATCH_DEPTH.with(|d| d.set(d.get() - 1));
    result.map_err(|_| PANIC_MESSAGE.with(|m| m.borrow().clone()))
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Fmt {
    Json,
    Ron,
    Postcard,
    JsonValue,
    MsgPack,
    MsgPackNamed,
    Cbor,
    Bincode,
}

const FORMATS: [Fmt; 8] = [
    Fmt::Json,
    Fmt::Ron,
    Fmt::Postcard,
    Fmt::JsonValue,
    Fmt::MsgPack,
    Fmt::MsgPackNamed,
    Fmt::Cbor,
    Fmt::Bincode,
];


fn bincode_options() -> impl bincode::Options {
    use bincode::Options;
    bincode::DefaultOptions::new().with_fixint_encoding().allow_trailing_bytes()
}

struct Finding {
    count: usize,
    ty: String,
    detail: String,
    input: Vec<u8>,
    fmt: Fmt,
}

struct Ctx {
    in_sparse: bool,
    registry: TypeRegistry,
    sparse: TypeRegistry,
    findings: BTreeMap<String, Finding>,
    checks: usize,
}

impl Ctx {
    fn report(&mut self, key: String, ty: &str, fmt: Fmt, input: &[u8], detail: String) {
        let key = if self.in_sparse { format!("{key} SPARSE") } else { key };
        let key = if ty.starts_with("Raw") || ty.starts_with("NewtypeIgnored") { format!("{key} [known: raw identifiers / ignored newtype field]") } else { key };
        let entry = self.findings.entry(key.clone());
        match entry {
            std::collections::btree_map::Entry::Vacant(entry) => {
                eprintln!("NEW {key}\n    {ty} {fmt:?} {}", show(fmt, input));
                entry.insert(Finding {
                    count: 1,
                    ty: ty.into(),
                    detail,
                    input: input.to_vec(),
                    fmt,
                });
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let finding = entry.get_mut();
                finding.count += 1;
                if input.len() < finding.input.len() {
                    finding.input = input.to_vec();
                    finding.ty = ty.into();
                    finding.detail = detail;
                    finding.fmt = fmt;
                }
            }
        }
    }
}

fn show(fmt: Fmt, input: &[u8]) -> String {
    match fmt {
        Fmt::Postcard => format!("{input:02x?}"),
        Fmt::Json | Fmt::Ron | Fmt::JsonValue => String::from_utf8_lossy(input).into_owned(),
        _ => format!("{input:02x?}"),
    }
}

fn error_class(message: &str) -> String {
    // Keep the shape of the message, not the details
    let message = message.split(" (at `").next().unwrap_or(message);
    let mut class = String::new();
    let mut in_quote = false;
    let mut in_string = false;
    for c in message.chars() {
        match c {
            '"' if !in_quote => {
                in_string = !in_string;
                class.push('"');
            }
            _ if in_string => {}
            '`' => {
                in_quote = !in_quote;
                class.push('`');
            }
            c if in_quote => {
                let _ = c;
            }
            c if c.is_ascii_digit() => {}
            c => class.push(c),
        }
    }
    class.chars().take(70).collect()
}

fn derive_ser<T: Serialize>(fmt: Fmt, value: &T) -> Result<Vec<u8>, String> {
    match fmt {
        Fmt::Json => serde_json::to_vec(value).map_err(|e| e.to_string()),
        Fmt::Ron => ron::to_string(value).map(String::into_bytes).map_err(|e| e.to_string()),
        Fmt::Postcard => postcard::to_allocvec(value).map_err(|e| e.to_string()),
        Fmt::JsonValue => serde_json::to_value(value).and_then(|v| serde_json::to_vec(&v)).map_err(|e| e.to_string()),
        Fmt::MsgPack => rmp_serde::to_vec(value).map_err(|e| e.to_string()),
        Fmt::MsgPackNamed => rmp_serde::to_vec_named(value).map_err(|e| e.to_string()),
        Fmt::Cbor => serde_cbor::to_vec(value).map_err(|e| e.to_string()),
        Fmt::Bincode => bincode::Options::serialize(bincode_options(), value).map_err(|e| e.to_string()),
    }
}

fn reflect_ser(fmt: Fmt, value: &dyn Reflect, registry: &TypeRegistry) -> Result<Vec<u8>, String> {
    reflect_ser_with(fmt, value, registry, None)
}

/// Fails for some strings, and replaces the others.
struct SerProcessor;

impl ReflectSerializerProcessor for SerProcessor {
    fn try_serialize<'a>(
        &self,
        value: &'a dyn Reflect,
        _: &TypeRegistry,
    ) -> Result<Option<Box<dyn bevy_reflect2::serde::erased_serde::Serialize + 'a>>, String> {
        let Some(string) = value.downcast_ref::<String>() else {
            return Ok(None);
        };
        match string.len() {
            len if len % 11 == 3 => Err("processor error".to_string()),
            len if len % 13 == 5 => panic!("processor panic"),
            _ => Ok(Some(Box::new(format!("P{string}")))),
        }
    }
}

fn reflect_ser_with(
    fmt: Fmt,
    value: &dyn Reflect,
    registry: &TypeRegistry,
    processor: Option<&dyn ReflectSerializerProcessor>,
) -> Result<Vec<u8>, String> {
    let serializer = match processor {
        Some(processor) => TypedReflectSerializer::with_processor(value, registry, processor),
        None => TypedReflectSerializer::new(value, registry),
    };
    match fmt {
        Fmt::Json => serde_json::to_vec(&serializer).map_err(|e| e.to_string()),
        Fmt::Ron => ron::to_string(&serializer).map(String::into_bytes).map_err(|e| e.to_string()),
        Fmt::Postcard => postcard::to_allocvec(&serializer).map_err(|e| e.to_string()),
        Fmt::JsonValue => serde_json::to_value(&serializer).and_then(|v| serde_json::to_vec(&v)).map_err(|e| e.to_string()),
        Fmt::MsgPack => rmp_serde::to_vec(&serializer).map_err(|e| e.to_string()),
        Fmt::MsgPackNamed => rmp_serde::to_vec_named(&serializer).map_err(|e| e.to_string()),
        Fmt::Cbor => serde_cbor::to_vec(&serializer).map_err(|e| e.to_string()),
        Fmt::Bincode => bincode::Options::serialize(bincode_options(), &serializer).map_err(|e| e.to_string()),
    }
}

fn derive_de<T: DeserializeOwned + Debug>(fmt: Fmt, input: &[u8]) -> Result<String, String> {
    match fmt {
        Fmt::Json => serde_json::from_slice::<T>(input).map(|v| format!("{v:?}")).map_err(|e| e.to_string()),
        Fmt::Ron => ron::de::from_bytes::<T>(input).map(|v| format!("{v:?}")).map_err(|e| e.to_string()),
        Fmt::Postcard => postcard::from_bytes::<T>(input).map(|v| format!("{v:?}")).map_err(|e| e.to_string()),
        Fmt::JsonValue => serde_json::from_slice::<serde_json::Value>(input)
            .and_then(serde_json::from_value::<T>)
            .map(|v| format!("{v:?}"))
            .map_err(|e| e.to_string()),
        Fmt::MsgPack | Fmt::MsgPackNamed => rmp_serde::from_slice::<T>(input).map(|v| format!("{v:?}")).map_err(|e| e.to_string()),
        Fmt::Cbor => serde_cbor::from_slice::<T>(input).map(|v| format!("{v:?}")).map_err(|e| e.to_string()),
        Fmt::Bincode => bincode::Options::deserialize::<T>(bincode_options(), input).map(|v| format!("{v:?}")).map_err(|e| e.to_string()),
    }
}

fn reflect_de<T: Reflect + Typed + Debug>(
    fmt: Fmt,
    input: &[u8],
    registry: &TypeRegistry,
    processed: bool,
) -> Result<String, String> {
    let seed = if processed {
        TypedReflectDeserializer::with_processor(T::TYPE, registry, &Processor)
    } else {
        TypedReflectDeserializer::of::<T>(registry)
    };
    let boxed = match fmt {
        Fmt::Json => {
            let mut de = serde_json::Deserializer::from_slice(input);
            seed.deserialize(&mut de)
                .map_err(|e| e.to_string())
                .and_then(|v| de.end().map(|()| v).map_err(|e| e.to_string()))
        }
        Fmt::Ron => match ron::Deserializer::from_bytes(input) {
            Ok(mut de) => seed
                .deserialize(&mut de)
                .map_err(|e| e.to_string())
                .and_then(|v| de.end().map(|()| v).map_err(|e| e.to_string())),
            Err(e) => Err(e.to_string()),
        },
        Fmt::Postcard => {
            let mut de = postcard::Deserializer::from_bytes(input);
            seed.deserialize(&mut de).map_err(|e| e.to_string())
        }
        Fmt::JsonValue => serde_json::from_slice::<serde_json::Value>(input)
            .map_err(|e| e.to_string())
            .and_then(|value| seed.deserialize(value).map_err(|e| e.to_string())),
        Fmt::MsgPack | Fmt::MsgPackNamed => {
            let mut de = rmp_serde::Deserializer::new(input);
            seed.deserialize(&mut de).map_err(|e| e.to_string())
        }
        Fmt::Cbor => {
            let mut de = serde_cbor::Deserializer::from_slice(input);
            seed.deserialize(&mut de)
                .map_err(|e| e.to_string())
                .and_then(|v| de.end().map(|()| v).map_err(|e| e.to_string()))
        }
        Fmt::Bincode => bincode::Options::deserialize_seed(bincode_options(), seed, input).map_err(|e| e.to_string()),
    }?;
    match boxed.take::<T>() {
        Ok(value) => Ok(format!("{value:?}")),
        Err(other) => Err(format!("WRONG TYPE {}", other.ty().type_path().full())),
    }
}

/// Runs `f`, and returns its result, how many more bytes it allocated at its peak, and how long it took.
fn with_stats<R>(f: impl FnOnce() -> R) -> (R, isize, std::time::Duration) {
    let start_bytes = BYTES.load(Ordering::Relaxed);
    PEAK.store(start_bytes, Ordering::Relaxed);
    let start = std::time::Instant::now();
    let result = f();
    let elapsed = start.elapsed();
    (result, PEAK.load(Ordering::Relaxed) - start_bytes, elapsed)
}

/// Runs `reflect_de`, and returns its result and how many allocations it leaked.
fn measure<T: Reflect + Typed + Debug>(
    ctx: &Ctx,
    fmt: Fmt,
    input: &[u8],
    processed: bool,
) -> (Result<Result<String, String>, String>, isize) {
    let before = LIVE.load(Ordering::Relaxed);
    let result = catch(|| reflect_de::<T>(fmt, input, &ctx.registry, processed));
    let after = LIVE.load(Ordering::Relaxed);
    // The result string is the only expected allocation that outlives the call
    let kept = match &result {
        Ok(Ok(s) | Err(s)) | Err(s) => isize::from(s.capacity() > 0),
    };
    (result, after - before - kept)
}

/// Deserializes `input` with serde's derive and with reflection, and compares them.
/// `adds` is whether the input has extra elements or keys.
fn check_de<T>(ctx: &mut Ctx, name: &str, fmt: Fmt, input: &[u8], adds: bool, processed: bool)
where
    T: Reflect + Typed + DeserializeOwned + Debug,
{
    ctx.checks += 1;
    let (derive, derive_peak, derive_time) = with_stats(|| catch(|| derive_de::<T>(fmt, input)));
    let ((reflect, mut delta), reflect_peak, reflect_time) = with_stats(|| measure::<T>(ctx, fmt, input, processed));
    if !processed && reflect_peak > 3 * derive_peak + (256 << 10) {
        let key = format!("{name}: MEMORY AMPLIFICATION {fmt:?}");
        ctx.report(key, name, fmt, input, format!("reflect peaked at {reflect_peak} bytes, derive at {derive_peak}"));
    }
    if !processed && reflect_time > 20 * derive_time + std::time::Duration::from_millis(5) {
        let key = format!("{name}: SLOW {fmt:?}");
        ctx.report(key, name, fmt, input, format!("reflect took {reflect_time:?}, derive {derive_time:?}"));
    }
    if delta > 0 {
        // Lazily created caches are only allocated once, so check that it leaks again
        delta = measure::<T>(ctx, fmt, input, processed).1;
    }
    let panicked = reflect.is_err();
    if delta > 0 {
        let origin = match &reflect {
            Ok(Err(message)) if message.contains("(at `") => "reflect error",
            Ok(Err(_)) => "format error",
            Ok(Ok(_)) => "ok",
            Err(_) => "panic",
        };
        let key = format!(
            "{name}: LEAK ({origin}{}{}){}",
            if adds { ", input adds elements" } else { "" },
            if processed { ", processor" } else { "" },
            if fmt == Fmt::Postcard { " POSTCARD" } else { "" },
        );
        ctx.report(key, name, fmt, input, format!("leaked {delta} allocations; result {reflect:?}"));
    }
    let reflect = match reflect {
        Ok(result) => result,
        Err(message) => {
            // Panics are expected if serde's derive panics too
            if derive.is_ok() {
                let key = format!("{name}: reflect panics: {}", message.chars().take(80).collect::<String>());
                ctx.report(key, name, fmt, input, message);
            }
            return;
        }
    };
    let _ = panicked;
    let Ok(derive) = derive else {
        return;
    };

    match (&derive, &reflect) {
        (Ok(d), Ok(r)) if d != r => {
            let key = format!("{name}: VALUE MISMATCH {fmt:?}");
            ctx.report(key, name, fmt, input, format!("derive {d}\nreflect {r}"));
        }
        (Ok(_), Err(message)) => {
            let class = if message.contains("ReflectDeserialize") {
                "[known: type data not registered]".to_string()
            } else if processed && (message.contains("err") || message.contains("wrong type")) {
                "[known: processor]".to_string()
            } else if message.contains("missing field") {
                "[known: missing field]".to_string()
            } else if message.contains("unknown field") || message.contains("invalid utf8") {
                "[known: unknown field]".to_string()
            } else {
                error_class(message)
            };
            let key = format!("{name}: reflect rejects what derive accepts {fmt:?} {class}");
            ctx.report(key, name, fmt, input, format!("reflect: {message}\nderive: {derive:?}"));
        }
        (Err(message), Ok(value)) => {
            let key = format!("{name}: reflect accepts what derive rejects {fmt:?} ({})", error_class(message));
            ctx.report(key, name, fmt, input, format!("derive: {message}\nreflect: {value}"));
        }
        _ => {}
    }
}

/// Deserializes with `faults` injected into the underlying deserializer.
fn reflect_de_faulty<T: Reflect + Typed + Debug>(
    fmt: Fmt,
    input: &[u8],
    registry: &TypeRegistry,
    faults: &Faults,
) -> Result<String, String> {
    let seed = TypedReflectDeserializer::of::<T>(registry);
    let boxed = match fmt {
        Fmt::Json => seed
            .deserialize(Fd { inner: &mut serde_json::Deserializer::from_slice(input), f: faults })
            .map_err(|e| e.to_string()),
        Fmt::Postcard => seed
            .deserialize(Fd { inner: &mut postcard::Deserializer::from_bytes(input), f: faults })
            .map_err(|e| e.to_string()),
        _ => unreachable!("faults are only injected into JSON and postcard"),
    }?;
    match boxed.take::<T>() {
        Ok(value) => Ok(format!("{value:?}")),
        Err(_) => Err("WRONG TYPE".to_string()),
    }
}

/// Injects an error or panic into operations of the deserializer, which must be handled without
/// leaking or panicking.
fn check_faults<T>(ctx: &mut Ctx, rng: &mut Rng, name: &str, fmt: Fmt, input: &[u8])
where
    T: Reflect + Typed + Debug,
{
    let counting = Faults::new(usize::MAX, Mode::ErrBefore);
    let baseline = catch(|| reflect_de_faulty::<T>(fmt, input, &ctx.registry, &counting));
    let total = counting.count.get();
    if !matches!(baseline, Ok(Ok(_))) || total == 0 {
        return;
    }
    for _ in 0..24 {
        let target = rng.below(total);
        let mode = [Mode::ErrBefore, Mode::ErrAfter, Mode::PanicBefore, Mode::PanicAfter][rng.below(4)];
        ctx.checks += 1;
        let run = |ctx: &Ctx| {
            let faults = Faults::new(target, mode);
            let before = LIVE.load(Ordering::Relaxed);
            let result = catch(|| reflect_de_faulty::<T>(fmt, input, &ctx.registry, &faults));
            let kept = match &result {
                Ok(Ok(s) | Err(s)) | Err(s) => isize::from(s.capacity() > 0),
            };
            let delta = LIVE.load(Ordering::Relaxed) - before - kept;
            (result, delta, faults.fired.get())
        };
        let (mut result, mut delta, fired) = run(ctx);
        if delta > 0 {
            // Lazily created caches are only allocated once
            (result, delta, _) = run(ctx);
        }
        let Some(op) = fired else { continue };
        let tag = format!("{mode:?} at {op}{}", if fmt == Fmt::Postcard { " POSTCARD" } else { "" });
        if delta > 0 {
            ctx.report(format!("{name}: FAULT LEAK {tag}"), name, fmt, input, format!("leaked {delta}; target {target} of {total}; {result:?}"));
        }
        match result {
            Ok(Ok(value)) => {
                let key = format!("{name}: FAULT SWALLOWED {tag}");
                ctx.report(key, name, fmt, input, format!("target {target} of {total}; got {value}"));
            }
            Err(message) if !message.contains("injected") => {
                let key = format!("{name}: FAULT UNEXPECTED PANIC {tag}: {}", message.chars().take(80).collect::<String>());
                ctx.report(key, name, fmt, input, format!("target {target} of {total}; {message}"));
            }
            _ => {}
        }
    }
}

/// A writer that fails after `limit` bytes.
struct FailingWriter {
    limit: usize,
    written: usize,
}

impl std::fmt::Write for FailingWriter {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        if self.written + s.len() > self.limit {
            return Err(std::fmt::Error);
        }
        self.written += s.len();
        Ok(())
    }
}

impl std::io::Write for FailingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.written + buf.len() > self.limit {
            return Err(std::io::Error::other("injected"));
        }
        self.written += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Serializing into a writer that fails must report the error, without panicking or leaking.
fn check_write_failures(ctx: &mut Ctx, rng: &mut Rng, name: &str, value: &dyn Reflect, lens: &[(Fmt, usize)]) {
    for &(fmt, len) in lens {
        if len == 0 || !matches!(fmt, Fmt::Json | Fmt::Ron | Fmt::MsgPack | Fmt::MsgPackNamed | Fmt::Cbor | Fmt::Bincode) {
            continue;
        }
        let limit = rng.below(len);
        let serializer = TypedReflectSerializer::new(value, &ctx.registry);
        ctx.checks += 1;
        let run = |serializer: &TypedReflectSerializer<'_>| {
            let writer = FailingWriter { limit, written: 0 };
            let before = LIVE.load(Ordering::Relaxed);
            let result = catch(|| match fmt {
                Fmt::Json => serde_json::to_writer(writer, serializer).map_err(|e| e.to_string()),
                Fmt::Ron => ron::ser::to_writer(writer, serializer).map_err(|e| e.to_string()),
                Fmt::MsgPack => rmp_serde::encode::write(&mut { writer }, serializer).map_err(|e| e.to_string()),
                Fmt::MsgPackNamed => rmp_serde::encode::write_named(&mut { writer }, serializer).map_err(|e| e.to_string()),
                Fmt::Cbor => serde_cbor::to_writer(writer, serializer).map_err(|e| e.to_string()),
                Fmt::Bincode => bincode::Options::serialize_into(bincode_options(), writer, serializer).map_err(|e| e.to_string()),
                _ => unreachable!(),
            });
            let kept = match &result {
                Ok(Err(s)) | Err(s) => isize::from(s.capacity() > 0),
                Ok(Ok(())) => 0,
            };
            (result, LIVE.load(Ordering::Relaxed) - before - kept)
        };
        let (mut result, mut delta) = run(&serializer);
        if delta > 0 {
            (result, delta) = run(&serializer);
        }
        if delta > 0 {
            ctx.report(format!("{name}: SERIALIZER LEAK on write error {fmt:?}"), name, fmt, b"", format!("leaked {delta}"));
        }
        match result {
            Ok(Ok(())) => ctx.report(format!("{name}: write error swallowed {fmt:?}"), name, fmt, b"", format!("limit {limit} of {len}")),
            Err(message) => ctx.report(format!("{name}: serializer panics on write error {fmt:?}: {}", message.chars().take(80).collect::<String>()), name, fmt, b"", message),
            Ok(Err(_)) => {}
        }
    }
}

/// Runs a reflect serialization, and returns its result and how many allocations it leaked.
fn measure_ser(
    ctx: &Ctx,
    fmt: Fmt,
    value: &dyn Reflect,
    processed: bool,
) -> (Result<Result<Vec<u8>, String>, String>, isize) {
    let run = || {
        let before = LIVE.load(Ordering::Relaxed);
        let result = catch(|| {
            reflect_ser_with(fmt, value, &ctx.registry, processed.then_some(&SerProcessor as &dyn ReflectSerializerProcessor))
        });
        let kept = match &result {
            Ok(Ok(v)) => isize::from(v.capacity() > 0),
            Ok(Err(s)) | Err(s) => isize::from(s.capacity() > 0),
        };
        (result, LIVE.load(Ordering::Relaxed) - before - kept)
    };
    let (result, delta) = run();
    // Lazily created caches are only allocated once
    if delta > 0 { run() } else { (result, delta) }
}

/// Serializes with `faults` injected into the underlying serializer.
fn ser_faulty(
    fmt: Fmt,
    value: &dyn Reflect,
    registry: &TypeRegistry,
    processed: bool,
    faults: &Faults,
) -> Result<(), String> {
    let serializer = if processed {
        TypedReflectSerializer::with_processor(value, registry, &SerProcessor)
    } else {
        TypedReflectSerializer::new(value, registry)
    };
    match fmt {
        Fmt::Json => {
            let mut out = Vec::new();
            serializer
                .serialize(Fs { inner: &mut serde_json::Serializer::new(&mut out), f: faults })
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
        _ => {
            let mut s = postcard::Serializer { output: postcard::ser_flavors::AllocVec::new() };
            serializer.serialize(Fs { inner: &mut s, f: faults }).map(|_| ()).map_err(|e| e.to_string())
        }
    }
}

/// Injects errors and panics into the operations of the serializer, which must be handled without
/// leaking, swallowing the error, or panicking by itself.
fn check_ser_faults(ctx: &mut Ctx, rng: &mut Rng, name: &str, value: &dyn Reflect) {
    for fmt in [Fmt::Json, Fmt::Postcard] {
        for processed in [false, true] {
            let counting = Faults::new(usize::MAX, Mode::ErrBefore);
            let baseline = catch(|| ser_faulty(fmt, value, &ctx.registry, processed, &counting));
            let total = counting.count.get();
            if !matches!(baseline, Ok(Ok(()))) || total == 0 {
                continue;
            }
            for _ in 0..16 {
                let target = rng.below(total);
                let mode = [Mode::ErrBefore, Mode::ErrAfter, Mode::PanicBefore, Mode::PanicAfter][rng.below(4)];
                ctx.checks += 1;
                let run = |ctx: &Ctx| {
                    let faults = Faults::new(target, mode);
                    let before = LIVE.load(Ordering::Relaxed);
                    let result = catch(|| ser_faulty(fmt, value, &ctx.registry, processed, &faults));
                    let kept = match &result {
                        Ok(Err(s)) | Err(s) => isize::from(s.capacity() > 0),
                        Ok(Ok(())) => 0,
                    };
                    (result, LIVE.load(Ordering::Relaxed) - before - kept, faults.fired.get())
                };
                let (mut result, mut delta, fired) = run(ctx);
                if delta > 0 {
                    (result, delta, _) = run(ctx);
                }
                let Some(op) = fired else { continue };
                let tag = format!("{mode:?} at {op} {fmt:?}{}", if processed { " processor" } else { "" });
                if delta > 0 {
                    ctx.report(format!("{name}: SERIALIZER FAULT LEAK {tag}"), name, fmt, b"", format!("leaked {delta}; target {target} of {total}"));
                }
                match result {
                    Ok(Ok(())) => ctx.report(format!("{name}: SERIALIZER FAULT SWALLOWED {tag}"), name, fmt, b"", format!("target {target} of {total}")),
                    Err(message) if !message.contains("injected") && !message.contains("processor panic") && !message.contains("qq") => {
                        ctx.report(format!("{name}: SERIALIZER FAULT UNEXPECTED PANIC {tag}"), name, fmt, b"", message);
                    }
                    _ => {}
                }
            }
        }
    }
}

fn fuzz_type<T>(ctx: &mut Ctx, rng: &mut Rng, name: &str)
where
    T: Reflect + Typed + Serialize + DeserializeOwned + Debug + for<'a> Arbitrary<'a>,
{
    let len = 8 + rng.below(600);
    let bytes = rng.bytes(len);
    let Ok(value) = T::arbitrary(&mut Unstructured::new(&bytes)) else {
        return;
    };

    // Serialization must match serde's derives
    let mut base = Vec::new();
    for fmt in FORMATS {
        let derive = match catch(|| derive_ser(fmt, &value)) {
            Ok(derive) => derive,
            Err(_) => {
                // Serde's derive panics too (a custom `Serialize`), so reflection must unwind cleanly
                let (_, delta) = measure_ser(ctx, fmt, &value, false);
                if delta > 0 {
                    ctx.report(format!("{name}: SERIALIZER LEAK (panic) {fmt:?}"), name, fmt, b"", format!("leaked {delta}"));
                }
                continue;
            }
        };
        let (reflect, delta) = measure_ser(ctx, fmt, &value, false);
        if delta > 0 {
            ctx.report(format!("{name}: SERIALIZER LEAK {fmt:?}"), name, fmt, b"", format!("leaked {delta}; {:?}", reflect.as_ref().map(|r| r.as_ref().map(Vec::len))));
        }
        match (&derive, reflect) {
            (_, Err(message)) => {
                let key = format!("{name}: SERIALIZER PANICS {fmt:?}: {}", message.chars().take(80).collect::<String>());
                ctx.report(key, name, fmt, b"", message);
            }
            (Ok(d), Ok(Ok(r))) => {
                if *d != r {
                    let key = format!("{name}: SERIALIZED MISMATCH {fmt:?}");
                    let detail = match fmt {
                        _ => format!("derive {}\nreflect {}", show(fmt, d), show(fmt, &r)),
                    };
                    ctx.report(key, name, fmt, d, detail);
                }
                base.push((fmt, d.clone()));
            }
            (Ok(d), Ok(Err(message))) => {
                let key = format!("{name}: reflect fails to serialize {fmt:?}: {}", error_class(&message));
                ctx.report(key, name, fmt, d, message);
            }
            (Err(_), Ok(Ok(_))) => {
                let key = format!("{name}: reflect serializes what derive can't {fmt:?}");
                ctx.report(key, name, fmt, b"", String::new());
            }
            (Err(_), Ok(Err(_))) => {}
        }
    }

    let lens: Vec<(Fmt, usize)> = base.iter().map(|(fmt, bytes)| (*fmt, bytes.len())).collect();
    check_write_failures(ctx, rng, name, &value, &lens);
    check_ser_faults(ctx, rng, name, &value);
    // A processor that replaces and fails values
    for fmt in [Fmt::Json, Fmt::Postcard] {
        let (result, delta) = measure_ser(ctx, fmt, &value, true);
        if delta > 0 {
            ctx.report(format!("{name}: SERIALIZER LEAK with processor {fmt:?}"), name, fmt, b"", format!("leaked {delta}"));
        }
        if let Err(message) = result {
            if !message.contains("processor panic") && !message.contains("qq") {
                ctx.report(format!("{name}: SERIALIZER UNEXPECTED PANIC with processor {fmt:?}"), name, fmt, b"", message);
            }
        }
    }

    // The untyped path must round-trip too
    if let Ok(Ok(json)) = catch(|| serde_json::to_string(&ReflectSerializer::new(&value, &ctx.registry))) {
        let result = catch(|| {
            let mut de = serde_json::Deserializer::from_str(&json);
            ReflectDeserializer::new(&ctx.registry)
                .deserialize(&mut de)
                .map(|v| v.take::<T>().map(|v| format!("{v:?}")).map_err(|_| "wrong type".to_string()))
        });
        let expected = catch(|| {
            derive_ser(Fmt::Json, &value)
                .ok()
                .and_then(|json| derive_de::<T>(Fmt::Json, &json).ok())
        })
        .ok()
        .flatten();
        match (result, expected) {
            (Ok(Ok(Ok(got))), Some(expected)) if got != expected => {
                let key = format!("{name}: untyped round trip mismatch");
                ctx.report(key, name, Fmt::Json, json.as_bytes(), format!("expected {expected}\ngot {got}"));
            }
            (Ok(Ok(Err(message))), Some(_)) => {
                let key = format!("{name}: untyped round trip {message}");
                ctx.report(key, name, Fmt::Json, json.as_bytes(), message);
            }
            (Ok(Err(error)), Some(_)) => {
                let key = format!("{name}: untyped round trip error: {}", error_class(&error.to_string()));
                ctx.report(key, name, Fmt::Json, json.as_bytes(), error.to_string());
            }
            (Err(message), _) => {
                let key = format!("{name}: untyped path panics: {}", message.chars().take(80).collect::<String>());
                ctx.report(key, name, Fmt::Json, json.as_bytes(), message);
            }
            _ => {}
        }
    }

    check_inputs::<T>(ctx, rng, name, &base, false);
    if !matches!(name, "Holder" | "Checked") {
        // Types that are missing from the registry must fail cleanly
        std::mem::swap(&mut ctx.registry, &mut ctx.sparse);
        ctx.in_sparse = true;
        check_inputs::<T>(ctx, rng, name, &base, true);
        ctx.in_sparse = false;
        std::mem::swap(&mut ctx.registry, &mut ctx.sparse);
    }
}

fn check_inputs<T>(ctx: &mut Ctx, rng: &mut Rng, name: &str, base: &[(Fmt, Vec<u8>)], sparse: bool)
where
    T: Reflect + Typed + Serialize + DeserializeOwned + Debug,
{
    for (fmt, bytes) in base {
        check_de::<T>(ctx, name, *fmt, bytes, false, false);
        if matches!(fmt, Fmt::Json | Fmt::Postcard) && !(sparse || name == "Zsts" && *fmt == Fmt::Postcard) {
            check_faults::<T>(ctx, rng, name, *fmt, bytes);
        }
        match fmt {
            Fmt::Json | Fmt::JsonValue => {
                let value: serde_json::Value = serde_json::from_slice(bytes).unwrap_or(serde_json::Value::Null);
                for _ in 0..6 {
                    let mut tree = J::from_value(&value);
                    let adds = mutate_json(&mut tree, rng);
                    let mut text = String::new();
                    tree.render(&mut text);
                    check_de::<T>(ctx, name, *fmt, text.as_bytes(), adds, false);
                    // Mutated inputs that are still valid (ex: reordered keys) use other paths
                    if !sparse && *fmt == Fmt::Json {
                        check_faults::<T>(ctx, rng, name, *fmt, text.as_bytes());
                    }
                    if !sparse {
                        check_de::<T>(ctx, name, *fmt, text.as_bytes(), adds, true);
                    }
                }
                let text = String::from_utf8_lossy(bytes).into_owned();
                for _ in 0..3 {
                    check_de::<T>(ctx, name, *fmt, mutate_text(&text, rng).as_bytes(), false, false);
                }
            }
            Fmt::Ron => {
                let text = String::from_utf8_lossy(bytes).into_owned();
                for _ in 0..5 {
                    check_de::<T>(ctx, name, *fmt, mutate_text(&text, rng).as_bytes(), false, false);
                }
            }
            // A mutated length makes `Vec<()>` loop for billions of items, in serde's derive too
            _ if name == "Zsts" => {}
            _ => {
                for _ in 0..6 {
                    check_de::<T>(ctx, name, *fmt, &mutate_bytes(bytes, rng), false, false);
                }
            }
        }
    }
}

macro_rules! types {
    ($ctx:expr, $rng:expr, $($ty:ty),* $(,)?) => {
        $(
            fuzz_type::<$ty>($ctx, $rng, stringify!($ty));
        )*
    };
}

/// A registry that is missing some of the primitives.
fn sparse_registry(rng: &mut Rng) -> TypeRegistry {
    use bevy_reflect2::type_registry::GetTypeRegistration;
    let mut registry = TypeRegistry::empty();
    macro_rules! maybe {
        ($($ty:ty),*) => {
            $(
                if rng.chance(70) {
                    registry.add_registration(<$ty>::get_type_registration());
                }
            )*
        };
    }
    maybe!((), bool, char, u8, u16, u32, u64, u128, usize, i8, i16, i32, i64, i128, isize, f32, f64, String);
    registry
}

/// Serializes, deserializes and serializes again, to check that the result is stable.
fn dyn_round_trip(registry: &TypeRegistry, ty: &'static Type, untyped: bool, input: &str) -> Result<String, String> {
    let deserialize = |input: &str| -> Result<Box<dyn Reflect>, String> {
        let mut de = serde_json::Deserializer::from_str(input);
        let value = if untyped {
            ReflectDeserializer::new(registry).deserialize(&mut de)
        } else {
            TypedReflectDeserializer::new(ty, registry).deserialize(&mut de)
        }
        .map_err(|e| e.to_string())?;
        de.end().map_err(|e| e.to_string())?;
        Ok(value)
    };
    let serialize = |value: &dyn Reflect| -> Result<String, String> {
        if untyped {
            serde_json::to_string(&ReflectSerializer::new(value, registry))
        } else {
            serde_json::to_string(&TypedReflectSerializer::new(value, registry))
        }
        .map_err(|e| e.to_string())
    };
    let first = serialize(&*deserialize(input)?)?;
    let second = serialize(&*deserialize(&first)?)?;
    if first != second {
        return Err(format!("UNSTABLE {first} != {second}"));
    }
    Ok(first)
}

/// Fuzzes the deserialization of values whose types are in the input, by their type paths.
fn fuzz_dynamic(ctx: &mut Ctx, rng: &mut Rng) {
    let len = 8 + rng.below(600);
    let bytes = rng.bytes(len);
    let mut u = Unstructured::new(&bytes);
    let value: Option<Box<dyn Reflect>> = match rng.below(5) {
        0 => Named::arbitrary(&mut u).ok().map(|v| Box::new(v) as _),
        1 => Shape::arbitrary(&mut u).ok().map(|v| Box::new(v) as _),
        2 => Nested::arbitrary(&mut u).ok().map(|v| Box::new(v) as _),
        3 => Tree::arbitrary(&mut u).ok().map(|v| Box::new(v) as _),
        _ => Pair::arbitrary(&mut u).ok().map(|v| Box::new(v) as _),
    };
    let Some(value) = value else { return };
    let name = "untyped";
    let (ty, untyped) = (Named::TYPE, true);
    let json = catch(|| serde_json::to_string(&ReflectSerializer::new(&*value, &ctx.registry)).map_err(|e| e.to_string())).unwrap_or_else(Err);
    {
        let json = match json {
            Ok(json) => json,
            Err(message) => {
                ctx.report(format!("{name}: serialization fails: {}", error_class(&message)), name, Fmt::Json, b"", message);
                return;
            }
        };
        let tree: serde_json::Value = serde_json::from_str(&json).unwrap();
        let mut inputs: Vec<(String, bool)> = vec![(json.clone(), false)];
        for _ in 0..10 {
            let mut tree = J::from_value(&tree);
            let adds = mutate_json(&mut tree, rng);
            let mut text = String::new();
            tree.render(&mut text);
            inputs.push((text, adds));
        }
        for _ in 0..3 {
            inputs.push((mutate_text(&json, rng), false));
        }
        for (input, adds) in inputs {
            ctx.checks += 1;
            let before = LIVE.load(Ordering::Relaxed);
            let result = catch(|| dyn_round_trip(&ctx.registry, ty, untyped, &input));
            let kept = match &result {
                Ok(Ok(s) | Err(s)) | Err(s) => isize::from(s.capacity() > 0),
            };
            let mut delta = LIVE.load(Ordering::Relaxed) - before - kept;
            if delta > 0 {
                let before = LIVE.load(Ordering::Relaxed);
                let again = catch(|| dyn_round_trip(&ctx.registry, ty, untyped, &input));
                let kept = match &again {
                    Ok(Ok(s) | Err(s)) | Err(s) => isize::from(s.capacity() > 0),
                };
                delta = LIVE.load(Ordering::Relaxed) - before - kept;
            }
            let ok = matches!(result, Ok(Ok(_)));
            if delta > 0 {
                let origin = match &result {
                    Ok(Ok(_)) => "ok",
                    Ok(Err(m)) if m.contains("(at `") => "reflect error",
                    Ok(Err(_)) => "format error",
                    Err(_) => "panic",
                };
                let key = format!("{name}: LEAK ({origin}{})", if adds { ", input adds elements" } else { "" });
                ctx.report(key, name, Fmt::Json, input.as_bytes(), format!("leaked {delta}; {result:?}"));
            }
            match result {
                Err(message) => {
                    let key = format!("{name}: PANIC {}", message.chars().take(100).collect::<String>());
                    ctx.report(key, name, Fmt::Json, input.as_bytes(), message);
                }
                Ok(Err(message)) if message.starts_with("UNSTABLE") => {
                    ctx.report(format!("{name}: UNSTABLE ROUND TRIP"), name, Fmt::Json, input.as_bytes(), message);
                }
                Ok(Err(message)) if !ok && !input.is_empty() => {
                    // Errors are expected for mutated input, but valid input must round-trip
                    if input == json {
                        ctx.report(format!("{name}: valid input rejected: {}", error_class(&message)), name, Fmt::Json, input.as_bytes(), message);
                    }
                }
                _ => {}
            }
        }
    }
}

/// Deserializes a random value of `T` and compares with serde's derive.
fn concurrent_case<T>(registry: &TypeRegistry, rng: &mut Rng) -> Result<(), String>
where
    T: Reflect + Typed + Serialize + DeserializeOwned + Debug + for<'a> Arbitrary<'a>,
{
    let len = 8 + rng.below(300);
    let bytes = rng.bytes(len);
    let Ok(value) = T::arbitrary(&mut Unstructured::new(&bytes)) else { return Ok(()) };
    let json = serde_json::to_vec(&value).map_err(|e| e.to_string())?;
    let expected = derive_de::<T>(Fmt::Json, &json);
    let got = reflect_de::<T>(Fmt::Json, &json, registry, false);
    let postcard = postcard::to_allocvec(&value).map_err(|e| e.to_string())?;
    let expected_pc = derive_de::<T>(Fmt::Postcard, &postcard);
    let got_pc = reflect_de::<T>(Fmt::Postcard, &postcard, registry, false);
    if expected != got || expected_pc != got_pc {
        return Err(format!("{}: derive {expected:?} reflect {got:?}", std::any::type_name::<T>()));
    }
    Ok(())
}

/// Many threads deserializing types for the first time, which race to fill the lazily created
/// caches (field names, type paths).
fn run_concurrent(registry: &TypeRegistry, threads: u64, seed: u64) -> bool {
    let failures = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for t in 0..threads {
            let failures = &failures;
            scope.spawn(move || {
                let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (t + 1).wrapping_mul(0xD6E8_FEB8_6659_FD93) | 1);
                for _ in 0..4 {
                    rng.next();
                }
                let mut check = |result: Result<(), String>| {
                    if let Err(message) = result {
                        eprintln!("CONCURRENT MISMATCH: {message}");
                        failures.fetch_add(1, Ordering::Relaxed);
                    }
                };
                for _ in 0..30 {
                    check(concurrent_case::<Named>(registry, &mut rng));
                    check(concurrent_case::<Shape>(registry, &mut rng));
                    check(concurrent_case::<Nested>(registry, &mut rng));
                    check(concurrent_case::<Tree>(registry, &mut rng));
                    check(concurrent_case::<Boxed>(registry, &mut rng));
                    check(concurrent_case::<Wide>(registry, &mut rng));
                    check(concurrent_case::<EnumOfStructs>(registry, &mut rng));
                    check(concurrent_case::<Generic<String>>(registry, &mut rng));
                    check(concurrent_case::<Generic<Option<String>>>(registry, &mut rng));
                    check(concurrent_case::<WithIgnoredVariant>(registry, &mut rng));
                    check(concurrent_case::<Collections>(registry, &mut rng));
                }
            });
        }
    });
    failures.load(Ordering::Relaxed) == 0
}

/// Deserializes `depth` nested `Boxed` values from postcard in a thread with a 1 MiB stack, and
/// exits with a signal if the stack overflows.
fn depth_child(which: &str, depth: usize) {
    let mut input = vec![1u8; depth];
    input.extend(std::iter::repeat_n(0u8, depth + 2));
    let which = which.to_string();
    std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(move || {
            if which == "derive" {
                std::mem::forget(postcard::from_bytes::<Boxed>(&input));
            } else {
                let mut registry = TypeRegistry::new();
                registry.register::<Boxed>();
                let mut de = postcard::Deserializer::from_bytes(&input);
                std::mem::forget(TypedReflectDeserializer::of::<Boxed>(&registry).deserialize(&mut de));
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

/// Finds the deepest input of `Boxed` that each implementation can deserialize.
fn depth_probe() {
    let exe = std::env::current_exe().unwrap();
    for which in ["derive", "reflect"] {
        let ok = |depth: usize| {
            std::process::Command::new(&exe)
                .args(["--depth-child", which, &depth.to_string()])
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success()
        };
        let (mut low, mut high) = (1usize, 1 << 20);
        while low < high {
            let mid = (low + high).div_ceil(2);
            if ok(mid) {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        println!("{which}: deepest postcard `Boxed` with a 1 MiB stack: {low}");
    }
}

/// Cases without a serde derive to compare with: types that can't be built or deserialized.
fn check_special(ctx: &mut Ctx) {
    use std::convert::Infallible;
    ctx.registry.register::<Option<Infallible>>();
    ctx.registry.register::<Vec<Infallible>>();
    ctx.registry.register::<[Infallible; 0]>();
    ctx.registry.register::<Void>();
    ctx.registry.register::<Option<Void>>();
    ctx.registry.register::<Vec<Void>>();
    ctx.registry.register::<StaticStr>();

    // (type, json, whether it should deserialize)
    let cases: Vec<(&'static bevy_reflect2::Type, &str, bool)> = vec![
        (<Option<Infallible>>::TYPE, "null", true),
        (<Option<Infallible>>::TYPE, "1", false),
        (<Option<Infallible>>::TYPE, "[]", false),
        (<Vec<Infallible>>::TYPE, "[]", true),
        (<Vec<Infallible>>::TYPE, "[null]", false),
        (<Vec<Infallible>>::TYPE, "[1,2]", false),
        (<[Infallible; 0]>::TYPE, "[]", true),
        (Void::TYPE, "\"A\"", false),
        (Void::TYPE, "{\"A\":1}", false),
        (Void::TYPE, "null", false),
        (<Option<Void>>::TYPE, "null", true),
        (<Option<Void>>::TYPE, "1", false),
        (<Vec<Void>>::TYPE, "[]", true),
        (<Vec<Void>>::TYPE, "[1]", false),
        (<Vec<Void>>::TYPE, "[null]", false),
        (StaticStr::TYPE, "{\"s\":\"x\",\"n\":1}", false),
        (StaticStr::TYPE, "[\"x\",1]", false),
    ];
    for (ty, json, should_succeed) in cases {
        ctx.checks += 1;
        let name = ty.type_path().short().to_string();
        let run = |ctx: &Ctx| {
            let before = LIVE.load(Ordering::Relaxed);
            let result = catch(|| {
                let mut de = serde_json::Deserializer::from_str(json);
                TypedReflectDeserializer::new(ty, &ctx.registry)
                    .deserialize(&mut de)
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            });
            let kept = match &result {
                Ok(Err(s)) | Err(s) => isize::from(s.capacity() > 0),
                Ok(Ok(())) => 0,
            };
            (result, LIVE.load(Ordering::Relaxed) - before - kept)
        };
        let (mut result, mut delta) = run(ctx);
        if delta > 0 {
            (result, delta) = run(ctx);
        }
        if delta > 0 {
            ctx.report(format!("{name}: SPECIAL LEAK on {json}"), &name, Fmt::Json, json.as_bytes(), format!("leaked {delta}"));
        }
        match result {
            Err(message) => ctx.report(format!("{name}: SPECIAL PANIC on {json}"), &name, Fmt::Json, json.as_bytes(), message),
            Ok(Ok(())) if !should_succeed => ctx.report(format!("{name}: SPECIAL accepts {json}"), &name, Fmt::Json, json.as_bytes(), String::new()),
            Ok(Err(message)) if should_succeed => ctx.report(format!("{name}: SPECIAL rejects {json}"), &name, Fmt::Json, json.as_bytes(), message),
            _ => {}
        }
    }

    // Serializing the values that exist
    let none: Option<Infallible> = None;
    let nothing: Vec<Infallible> = Vec::new();
    let nothing_void: Vec<Void> = Vec::new();
    let none_void: Option<Void> = None;
    let leaked: &'static str = Box::leak(String::from("static").into_boxed_str());
    let static_str = StaticStr { s: leaked, n: 3 };
    let values: Vec<(&dyn Reflect, &str)> = vec![
        (&none, "null"),
        (&nothing, "[]"),
        (&nothing_void, "[]"),
        (&none_void, "null"),
        (&static_str, "{\"s\":\"static\",\"n\":3}"),
    ];
    for (value, expected) in values {
        ctx.checks += 1;
        let name = value.ty().type_path().short().to_string();
        match catch(|| serde_json::to_string(&TypedReflectSerializer::new(value, &ctx.registry))) {
            Ok(Ok(json)) if json == expected => {}
            other => ctx.report(format!("{name}: SPECIAL serialization"), &name, Fmt::Json, b"", format!("{other:?}")),
        }
    }
}

fn main() {
    std::panic::set_hook(Box::new(|info| {
        if CATCH_DEPTH.with(|d| d.get()) == 0 {
            eprintln!("HARNESS PANIC: {info}\n{}", std::backtrace::Backtrace::force_capture());
        }
        PANIC_MESSAGE.with(|m| *m.borrow_mut() = info.to_string().replace('\n', " | "));
    }));
    let mut args = std::env::args().skip(1);
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.first().map(String::as_str) == Some("--depth-probe") {
        return depth_probe();
    }
    if raw.first().map(String::as_str) == Some("--depth-child") {
        return depth_child(&raw[1], raw[2].parse().unwrap());
    }
    let (mut seed, mut iters, mut start, mut concurrent) = (1u64, 1000u64, 0u64, 0u64);
    while let Some(arg) = args.next() {
        let value = args.next().and_then(|v| v.parse().ok()).expect("a number");
        match arg.as_str() {
            "--seed" => seed = value,
            "--iters" => iters = value,
            "--start" => start = value,
            "--concurrent" => concurrent = value,
            _ => panic!("unknown argument {arg}"),
        }
    }

    let mut registry = TypeRegistry::new();
    macro_rules! register {
        ($($ty:ty),*) => { $(registry.register::<$ty>();)* };
    }
    register!(
        Unit, Newtype, Pair, Named, Shape, Nums, Zst, WithIgnored, WithIgnoredVariant, Tree, Boxed,
        Nested, EnumOfStructs, Wide, Shared, Phantom, BigTuple, Zsts, Generic<String>,
        Generic<Option<String>>, Holder, Checked, Raw, RawVariant, NewtypeIgnored, NewtypeIgnoredVariant, StrMap, VecSet,
        Collections, U32Map, I128Map, CharMap, BoolMap, ColorMap, PairMap, OptionMap, Color, Aligned64, AlignedZst, PaddedC, ReprU8, ReprI8, ReprC, ReprU64, Niche, BoolNiche, MultiData,
        NestedPointers, EmptyVariants, EmptyStructs, Uninhabited, Ünï, Ö, ConstGeneric<0>,
        ConstGeneric<3>, ConstGeneric<32>, BigArrays, UsesLookalike, lookalike::Option<String>,
        Generic3<String, Option<(u8, [String; 2])>, Vec<Option<Box<Shape>>>>, crate::wide::WideEnum
    );
    if concurrent > 0 {
        std::process::exit(if run_concurrent(&registry, concurrent, seed) { 0 } else { 1 });
    }
    let mut ctx = Ctx { in_sparse: false, registry, sparse: TypeRegistry::empty(), findings: BTreeMap::new(), checks: 0 };
    check_special(&mut ctx);
    let trace = std::env::var("FUZZ_TRACE").ok();

    for i in start..start + iters {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ i.wrapping_mul(0xD6E8_FEB8_6659_FD93) | 1);
        for _ in 0..4 {
            rng.next();
        }
        ctx.sparse = sparse_registry(&mut rng);
        if let Some(trace) = &trace {
            let _ = std::fs::write(trace, format!("--seed {seed} --start {i} --iters 1"));
        }
        types!(
            &mut ctx, &mut rng, Unit, Newtype, Pair, Named, Shape, Nums, Zst, WithIgnored,
            WithIgnoredVariant, Tree, Boxed, Nested, EnumOfStructs, Wide, Shared, Phantom, BigTuple,
            Zsts, Generic<String>, Generic<Option<String>>, Holder, Raw, RawVariant, NewtypeIgnored,
            NewtypeIgnoredVariant, StrMap, VecSet, Collections, U32Map, I128Map, CharMap, BoolMap, ColorMap, PairMap, OptionMap,
            Aligned64, AlignedZst, PaddedC, ReprU8, ReprI8, ReprC, ReprU64, Niche, BoolNiche, MultiData,
        NestedPointers, EmptyVariants, EmptyStructs, Uninhabited, Ünï, Ö, ConstGeneric<0>,
        ConstGeneric<3>, ConstGeneric<32>, BigArrays, UsesLookalike, lookalike::Option<String>,
        Generic3<String, Option<(u8, [String; 2])>, Vec<Option<Box<Shape>>>>, crate::wide::WideEnum
        );
        fuzz_dynamic(&mut ctx, &mut rng);
    }

    println!("\n{} checks, {} distinct findings\n", ctx.checks, ctx.findings.len());
    for (key, finding) in &ctx.findings {
        println!("== {key}  (x{})", finding.count);
        println!("   {} {:?}: {}", finding.ty, finding.fmt, show(finding.fmt, &finding.input));
        println!("   {}\n", finding.detail.replace('\n', "\n   "));
    }
}
