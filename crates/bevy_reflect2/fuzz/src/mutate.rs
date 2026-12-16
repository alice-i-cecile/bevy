//! Random mutations of serialized values.

use serde_json::Value;

pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() >> 11) as usize % n
        }
    }

    pub fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    pub fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next() as u8).collect()
    }
}

/// A JSON tree that can hold duplicate keys and keeps key order.
#[derive(Clone, Debug)]
pub enum J {
    Null,
    Bool(bool),
    Num(String),
    Str(String),
    Arr(Vec<J>),
    Obj(Vec<(String, J)>),
}

impl J {
    pub fn from_value(value: &Value) -> J {
        match value {
            Value::Null => J::Null,
            Value::Bool(b) => J::Bool(*b),
            Value::Number(n) => J::Num(n.to_string()),
            Value::String(s) => J::Str(s.clone()),
            Value::Array(a) => J::Arr(a.iter().map(J::from_value).collect()),
            Value::Object(o) => J::Obj(o.iter().map(|(k, v)| (k.clone(), J::from_value(v))).collect()),
        }
    }

    pub fn render(&self, out: &mut String) {
        match self {
            J::Null => out.push_str("null"),
            J::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            J::Num(n) => out.push_str(n),
            J::Str(s) => out.push_str(&serde_json::to_string(s).unwrap()),
            J::Arr(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.render(out);
                }
                out.push(']');
            }
            J::Obj(pairs) => {
                out.push('{');
                for (i, (k, v)) in pairs.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&serde_json::to_string(k).unwrap());
                    out.push(':');
                    v.render(out);
                }
                out.push('}');
            }
        }
    }

    fn count(&self) -> usize {
        1 + match self {
            J::Arr(items) => items.iter().map(J::count).sum(),
            J::Obj(pairs) => pairs.iter().map(|(_, v)| v.count()).sum(),
            _ => 0,
        }
    }

    /// The `n`th node in preorder.
    fn nth_mut(&mut self, mut n: usize) -> &mut J {
        if n == 0 {
            return self;
        }
        n -= 1;
        let children: Vec<&mut J> = match self {
            J::Arr(items) => items.iter_mut().collect(),
            J::Obj(pairs) => pairs.iter_mut().map(|(_, v)| v).collect(),
            _ => unreachable!("index is within the tree"),
        };
        for child in children {
            let count = child.count();
            if n < count {
                return child.nth_mut(n);
            }
            n -= count;
        }
        unreachable!("index is within the tree")
    }

    fn nth(&self, mut n: usize) -> &J {
        if n == 0 {
            return self;
        }
        n -= 1;
        let children: Vec<&J> = match self {
            J::Arr(items) => items.iter().collect(),
            J::Obj(pairs) => pairs.iter().map(|(_, v)| v).collect(),
            _ => unreachable!("index is within the tree"),
        };
        for child in children {
            let count = child.count();
            if n < count {
                return child.nth(n);
            }
            n -= count;
        }
        unreachable!("index is within the tree")
    }
}

pub fn random_j(rng: &mut Rng, depth: usize) -> J {
    match rng.below(if depth > 2 { 6 } else { 8 }) {
        0 => J::Null,
        1 => J::Bool(rng.chance(50)),
        2 => J::Num(rng.below(300).to_string()),
        3 => J::Num(
            ["-1", "256", "65536", "4294967296", "18446744073709551616", "1.5", "1e400", "-0"][rng.below(8)]
                .to_string(),
        ),
        4 => J::Str(["", "a", "None", "Some", "0", "Unit", "x\u{0}y", "é", "xx", "pp", "lie", "err"][rng.below(12)].to_string()),
        5 => J::Str("a".repeat(rng.below(40))),
        6 => J::Arr((0..rng.below(4)).map(|_| random_j(rng, depth + 1)).collect()),
        _ => J::Obj(
            (0..rng.below(4))
                .map(|_| (["a", "b", "0", "1", "x", "Some", "None", "Unit"][rng.below(8)].to_string(), random_j(rng, depth + 1)))
                .collect(),
        ),
    }
}

/// Applies 1-3 structural mutations. Returns whether any of them added elements or keys.
pub fn mutate_json(tree: &mut J, rng: &mut Rng) -> bool {
    let mut adds = false;
    for _ in 0..1 + rng.below(3) {
        let index = rng.below(tree.count());
        match rng.below(10) {
            0 => *tree.nth_mut(index) = random_j(rng, 0),
            1 => {
                let other = rng.below(tree.count());
                let copy = tree.nth(other).clone();
                *tree.nth_mut(index) = copy;
            }
            2 => match tree.nth_mut(index) {
                J::Arr(items) if !items.is_empty() => {
                    let i = rng.below(items.len());
                    items.remove(i);
                }
                J::Obj(pairs) if !pairs.is_empty() => {
                    let i = rng.below(pairs.len());
                    pairs.remove(i);
                }
                _ => {}
            },
            3 => {
                if let J::Obj(pairs) = tree.nth_mut(index) {
                    if !pairs.is_empty() {
                        let i = rng.below(pairs.len());
                        let pair = pairs[i].clone();
                        pairs.insert(rng.below(pairs.len() + 1), pair);
                    }
                }
            }
            4 => match tree.nth_mut(index) {
                J::Obj(pairs) => {
                    for i in (1..pairs.len()).rev() {
                        pairs.swap(i, rng.below(i + 1));
                    }
                }
                J::Arr(items) => {
                    for i in (1..items.len()).rev() {
                        items.swap(i, rng.below(i + 1));
                    }
                }
                _ => {}
            },
            5 => match tree.nth_mut(index) {
                J::Arr(items) => {
                    items.push(random_j(rng, 1));
                    adds = true;
                }
                J::Obj(pairs) => {
                    pairs.push(("zz".to_string(), random_j(rng, 1)));
                    adds = true;
                }
                _ => {}
            },
            6 => {
                if let J::Arr(items) = tree.nth_mut(index) {
                    items.pop();
                }
            }
            7 => {
                let node = tree.nth_mut(index);
                let old = std::mem::replace(node, J::Null);
                *node = J::Arr(vec![old]);
            }
            8 => {
                let node = tree.nth_mut(index);
                match node {
                    J::Obj(pairs) => *node = J::Arr(pairs.drain(..).map(|(_, v)| v).collect()),
                    J::Arr(items) => {
                        *node = J::Obj(items.drain(..).enumerate().map(|(i, v)| (i.to_string(), v)).collect())
                    }
                    _ => {}
                }
            }
            _ => {
                if let J::Str(s) = tree.nth_mut(index) {
                    s.push('"');
                } else if let J::Arr(items) = tree.nth_mut(index) {
                    if let Some(first) = items.first().cloned() {
                        items.insert(0, first);
                        adds = true;
                    }
                }
            }
        }
    }
    adds
}

/// Mutates serialized text (JSON or RON) character by character.
pub fn mutate_text(text: &str, rng: &mut Rng) -> String {
    let mut chars: Vec<char> = text.chars().collect();
    for _ in 0..1 + rng.below(2) {
        if chars.is_empty() {
            break;
        }
        let i = rng.below(chars.len());
        match rng.below(6) {
            0 => chars.truncate(i),
            1 => {
                let end = (i + 1 + rng.below(8)).min(chars.len());
                chars.drain(i..end);
            }
            2 => {
                let end = (i + 1 + rng.below(12)).min(chars.len());
                let span: Vec<char> = chars[i..end].to_vec();
                for (k, c) in span.into_iter().enumerate() {
                    chars.insert(end + k, c);
                }
            }
            3 => chars.insert(i, "(),:[]{}\"0aN-_ ".chars().nth(rng.below(15)).unwrap()),
            4 => chars[i] = "(),:[]{}\"0aN-_ ".chars().nth(rng.below(15)).unwrap(),
            _ => {
                let j = rng.below(chars.len());
                chars.swap(i, j);
            }
        }
    }
    chars.into_iter().collect()
}

pub fn mutate_bytes(bytes: &[u8], rng: &mut Rng) -> Vec<u8> {
    let mut bytes = bytes.to_vec();
    for _ in 0..1 + rng.below(2) {
        if bytes.is_empty() {
            break;
        }
        let i = rng.below(bytes.len());
        match rng.below(6) {
            0 => bytes.truncate(i),
            1 => {
                let end = (i + 1 + rng.below(6)).min(bytes.len());
                bytes.drain(i..end);
            }
            2 => bytes[i] ^= 1 << rng.below(8),
            3 => bytes[i] = [0, 1, 2, 3, 0x7f, 0x80, 0xff][rng.below(7)],
            4 => {
                let len = 1 + rng.below(4);
                let extra = rng.bytes(len);
                bytes.splice(i..i, extra);
            }
            _ => {
                let j = rng.below(bytes.len());
                bytes.swap(i, j);
            }
        }
    }
    bytes
}
