//! A writer for the one tiny dex file the agent needs, so that building the driver needs
//! `cargo` only — no JDK, no `android.jar`, no `d8`.
//!
//! Why a dex at all: `UiAutomation` is a Java API, and the supported way to get a fully
//! prepared Android runtime from a shell process is `app_process` (the same entry the
//! `uiautomator` command and scrcpy use). `app_process` only starts Java classes, so we hand
//! it this class:
//!
//! ```java
//! package tapify;
//! public final class Boot {
//!     public static void main(String[] args) { System.load(args[0]); run(args); }
//!     static native void run(String[] args);   // everything else is Rust
//! }
//! ```
//!
//! The writer is deliberately small: no fields, no try/catch, no annotations, no debug info.
//! It still follows the dex rules the runtime verifies — sorted pools, aligned sections, a
//! map list, the Adler-32 checksum and the SHA-1 signature.
//! Format reference: <https://source.android.com/docs/core/runtime/dex-format>.

mod sha1;

use std::collections::BTreeMap;

const NO_INDEX: u32 = 0xffff_ffff;

pub const ACC_PUBLIC: u32 = 0x0001;
pub const ACC_STATIC: u32 = 0x0008;
pub const ACC_FINAL: u32 = 0x0010;
pub const ACC_NATIVE: u32 = 0x0100;

/// The class `app_process` starts, as a dotted name.
pub const BOOT_CLASS: &str = "tapify.Boot";

/// The boot class described above, as dex bytes.
pub fn boot_dex() -> Vec<u8> {
    boot_class().to_dex()
}

fn boot_class() -> Class {
    let run = MethodRef::new("Ltapify/Boot;", "run", "V", &["[Ljava/lang/String;"]);
    let load = MethodRef::new("Ljava/lang/System;", "load", "V", &["Ljava/lang/String;"]);
    let main = MethodRef::new("Ltapify/Boot;", "main", "V", &["[Ljava/lang/String;"]);

    Class {
        descriptor: "Ltapify/Boot;".into(),
        superclass: "Ljava/lang/Object;".into(),
        access: ACC_PUBLIC | ACC_FINAL,
        methods: vec![
            Method {
                method: main,
                access: ACC_PUBLIC | ACC_STATIC,
                // registers: v0 = scratch, v1 = p0 (args)
                code: Some(Code {
                    registers: 2,
                    ins: 1,
                    outs: 1,
                    insns: vec![
                        Insn::Const4 { dst: 0, value: 0 },
                        Insn::AgetObject { dst: 0, array: 1, index: 0 },
                        Insn::InvokeStatic { method: load, args: vec![0] },
                        Insn::InvokeStatic { method: run.clone(), args: vec![1] },
                        Insn::ReturnVoid,
                    ],
                }),
            },
            Method { method: run, access: ACC_STATIC | ACC_NATIVE, code: None },
        ],
    }
}

/// A method someone calls or defines: owner, name and signature as type descriptors.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct MethodRef {
    pub class: String,
    pub name: String,
    pub ret: String,
    pub params: Vec<String>,
}

impl MethodRef {
    pub fn new(class: &str, name: &str, ret: &str, params: &[&str]) -> Self {
        Self {
            class: class.into(),
            name: name.into(),
            ret: ret.into(),
            params: params.iter().map(|p| p.to_string()).collect(),
        }
    }

    fn proto(&self) -> Proto {
        Proto { ret: self.ret.clone(), params: self.params.clone() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Proto {
    ret: String,
    params: Vec<String>,
}

impl Proto {
    /// `V(Ljava/lang/String;)` → `"VL"`: one letter per type, every reference type is `L`.
    fn shorty(&self) -> String {
        std::iter::once(&self.ret)
            .chain(&self.params)
            .map(|t| match t.as_bytes()[0] {
                b'[' | b'L' => 'L',
                c => c as char,
            })
            .collect()
    }
}

/// The few Dalvik instructions the boot class uses.
#[derive(Clone, Debug)]
pub enum Insn {
    /// `const/4 vA, #B` — a 4-bit literal.
    Const4 { dst: u8, value: i8 },
    /// `aget-object vAA, vBB, vCC`
    AgetObject { dst: u8, array: u8, index: u8 },
    /// `invoke-static {vC, vD, ...}, method` — up to five registers, each below 16.
    InvokeStatic { method: MethodRef, args: Vec<u8> },
    /// `return-void`
    ReturnVoid,
}

pub struct Code {
    pub registers: u16,
    pub ins: u16,
    pub outs: u16,
    pub insns: Vec<Insn>,
}

pub struct Method {
    pub method: MethodRef,
    pub access: u32,
    /// `None` for native and abstract methods.
    pub code: Option<Code>,
}

pub struct Class {
    pub descriptor: String,
    pub superclass: String,
    pub access: u32,
    pub methods: Vec<Method>,
}

/// Sorted constant pools. The dex format requires every pool in a fixed order, and
/// instructions refer to entries by their position in that order.
struct Pools {
    strings: Vec<String>,
    types: Vec<String>,
    protos: Vec<Proto>,
    methods: Vec<MethodRef>,
}

impl Pools {
    fn collect(class: &Class) -> Self {
        let mut methods: Vec<MethodRef> = Vec::new();
        for m in &class.methods {
            methods.push(m.method.clone());
            for insn in m.code.iter().flat_map(|c| &c.insns) {
                if let Insn::InvokeStatic { method, .. } = insn {
                    methods.push(method.clone());
                }
            }
        }
        methods.sort();
        methods.dedup();

        let mut types = vec![class.descriptor.clone(), class.superclass.clone()];
        let mut protos = Vec::new();
        for m in &methods {
            types.push(m.class.clone());
            types.push(m.ret.clone());
            types.extend(m.params.iter().cloned());
            protos.push(m.proto());
        }
        types.sort();
        types.dedup();
        protos.sort();
        protos.dedup();

        let mut strings: Vec<String> = types.clone();
        strings.extend(protos.iter().map(Proto::shorty));
        strings.extend(methods.iter().map(|m| m.name.clone()));
        // String order is by UTF-16 code units, not by UTF-8 bytes.
        strings.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        strings.dedup();

        let mut pools = Self { strings, types, protos, methods };
        // Types sort by their string index, protos by (return, params) type indices,
        // methods by (class, name, proto). Sorting by the index keys makes that explicit.
        let types = std::mem::take(&mut pools.types);
        pools.types = sorted_by_key(types, |t| pools.string(t));
        let protos = std::mem::take(&mut pools.protos);
        pools.protos = sorted_by_key(protos, |p| {
            (pools.type_(&p.ret), p.params.iter().map(|t| pools.type_(t)).collect::<Vec<_>>())
        });
        let methods = std::mem::take(&mut pools.methods);
        pools.methods = sorted_by_key(methods, |m| {
            (pools.type_(&m.class), pools.string(&m.name), pools.proto(&m.proto()))
        });
        pools
    }

    fn string(&self, s: &str) -> u32 {
        position(&self.strings, |x| x == s)
    }
    fn type_(&self, t: &str) -> u32 {
        position(&self.types, |x| x == t)
    }
    fn proto(&self, p: &Proto) -> u32 {
        position(&self.protos, |x| x == p)
    }
    fn method(&self, m: &MethodRef) -> u32 {
        position(&self.methods, |x| x == m)
    }
}

fn sorted_by_key<T, K: Ord>(mut v: Vec<T>, key: impl Fn(&T) -> K) -> Vec<T> {
    v.sort_by_key(|x| key(x));
    v
}

fn position<T>(v: &[T], eq: impl Fn(&T) -> bool) -> u32 {
    v.iter().position(eq).expect("every reference is collected into the pools") as u32
}

impl Insn {
    fn encode(&self, pools: &Pools, out: &mut Vec<u16>) {
        match self {
            // format 11n: B|A|op
            Insn::Const4 { dst, value } => {
                assert!(*dst < 16 && (-8..8).contains(value));
                out.push(0x12 | (*dst as u16) << 8 | ((*value as u16) & 0xf) << 12);
            }
            // format 23x: AA|op CC|BB
            Insn::AgetObject { dst, array, index } => {
                out.push(0x46 | (*dst as u16) << 8);
                out.push(*array as u16 | (*index as u16) << 8);
            }
            // format 35c: A|G|op BBBB F|E|D|C — A is the count, G the fifth register
            Insn::InvokeStatic { method, args } => {
                assert!(args.len() <= 5 && args.iter().all(|r| *r < 16));
                let reg = |i: usize| args.get(i).copied().unwrap_or(0) as u16;
                out.push(0x71 | reg(4) << 8 | (args.len() as u16) << 12);
                out.push(u16::try_from(pools.method(method)).expect("method index fits 16 bits"));
                out.push(reg(0) | reg(1) << 4 | reg(2) << 8 | reg(3) << 12);
            }
            // format 10x
            Insn::ReturnVoid => out.push(0x000e),
        }
    }
}

// Map item type codes.
const TYPE_HEADER_ITEM: u16 = 0x0000;
const TYPE_STRING_ID_ITEM: u16 = 0x0001;
const TYPE_TYPE_ID_ITEM: u16 = 0x0002;
const TYPE_PROTO_ID_ITEM: u16 = 0x0003;
const TYPE_METHOD_ID_ITEM: u16 = 0x0005;
const TYPE_CLASS_DEF_ITEM: u16 = 0x0006;
const TYPE_MAP_LIST: u16 = 0x1000;
const TYPE_TYPE_LIST: u16 = 0x1001;
const TYPE_CLASS_DATA_ITEM: u16 = 0x2000;
const TYPE_CODE_ITEM: u16 = 0x2001;
const TYPE_STRING_DATA_ITEM: u16 = 0x2002;

const HEADER_SIZE: u32 = 0x70;

impl Class {
    pub fn to_dex(&self) -> Vec<u8> {
        let pools = Pools::collect(self);
        let (ns, nt, np, nm) = (
            pools.strings.len() as u32,
            pools.types.len() as u32,
            pools.protos.len() as u32,
            pools.methods.len() as u32,
        );
        let string_ids_off = HEADER_SIZE;
        let type_ids_off = string_ids_off + 4 * ns;
        let proto_ids_off = type_ids_off + 4 * nt;
        let method_ids_off = proto_ids_off + 12 * np;
        let class_defs_off = method_ids_off + 8 * nm;
        let data_off = class_defs_off + 32;

        // ── data section, written first so the id sections can point into it ──
        let mut w = Writer { buf: vec![0; data_off as usize], cursor: None };
        let mut map: Vec<(u16, u32, u32)> = vec![
            (TYPE_HEADER_ITEM, 1, 0),
            (TYPE_STRING_ID_ITEM, ns, string_ids_off),
            (TYPE_TYPE_ID_ITEM, nt, type_ids_off),
            (TYPE_PROTO_ID_ITEM, np, proto_ids_off),
            (TYPE_METHOD_ID_ITEM, nm, method_ids_off),
            (TYPE_CLASS_DEF_ITEM, 1, class_defs_off),
        ];

        // code items, in the order the class data lists their methods
        let mut defined: Vec<&Method> = self.methods.iter().collect();
        defined.sort_by_key(|m| pools.method(&m.method));
        let mut code_offs = BTreeMap::new();
        let with_code: Vec<_> = defined.iter().filter(|m| m.code.is_some()).collect();
        if !with_code.is_empty() {
            w.align(4);
            map.push((TYPE_CODE_ITEM, with_code.len() as u32, w.pos()));
            for m in with_code {
                w.align(4);
                code_offs.insert(pools.method(&m.method), w.pos());
                let code = m.code.as_ref().unwrap();
                let mut insns = Vec::new();
                for insn in &code.insns {
                    insn.encode(&pools, &mut insns);
                }
                w.u16(code.registers);
                w.u16(code.ins);
                w.u16(code.outs);
                w.u16(0); // tries_size
                w.u32(0); // debug_info_off
                w.u32(insns.len() as u32);
                insns.iter().for_each(|u| w.u16(*u));
            }
        }

        // parameter type lists, one per distinct non-empty list
        let mut type_list_offs: BTreeMap<Vec<String>, u32> = BTreeMap::new();
        let lists: Vec<_> = pools.protos.iter().map(|p| &p.params).filter(|p| !p.is_empty()).collect();
        let mut lists_written = 0;
        if !lists.is_empty() {
            w.align(4);
            let start = w.pos();
            for params in lists {
                if type_list_offs.contains_key(params) {
                    continue;
                }
                w.align(4);
                type_list_offs.insert(params.clone(), w.pos());
                w.u32(params.len() as u32);
                params.iter().for_each(|t| w.u16(pools.type_(t) as u16));
                lists_written += 1;
            }
            map.push((TYPE_TYPE_LIST, lists_written, start));
        }

        // string data: ULEB128 UTF-16 length, MUTF-8 bytes, NUL
        let mut string_data_offs = Vec::new();
        map.push((TYPE_STRING_DATA_ITEM, ns, w.pos()));
        for s in &pools.strings {
            string_data_offs.push(w.pos());
            w.uleb(s.encode_utf16().count() as u32);
            w.bytes(&mutf8(s));
            w.bytes(&[0]);
        }

        // class data: direct methods are static, private or constructors; the rest virtual
        let class_data_off = w.pos();
        map.push((TYPE_CLASS_DATA_ITEM, 1, class_data_off));
        let is_direct = |m: &&&Method| m.access & ACC_STATIC != 0 || m.method.name == "<init>";
        let direct: Vec<_> = defined.iter().filter(is_direct).collect();
        let virtual_: Vec<_> = defined.iter().filter(|m| !is_direct(m)).collect();
        w.uleb(0); // static fields
        w.uleb(0); // instance fields
        w.uleb(direct.len() as u32);
        w.uleb(virtual_.len() as u32);
        for group in [direct, virtual_] {
            let mut prev = 0;
            for m in group {
                let idx = pools.method(&m.method);
                w.uleb(idx - prev);
                prev = idx;
                w.uleb(m.access);
                w.uleb(code_offs.get(&idx).copied().unwrap_or(0));
            }
        }

        w.align(4);
        let map_off = w.pos();
        map.push((TYPE_MAP_LIST, 1, map_off));
        map.sort_by_key(|(_, _, off)| *off);
        w.u32(map.len() as u32);
        for (ty, size, off) in &map {
            w.u16(*ty);
            w.u16(0);
            w.u32(*size);
            w.u32(*off);
        }
        let file_size = w.pos();

        // ── id sections ──
        w.at(string_ids_off);
        string_data_offs.iter().for_each(|o| w.u32(*o));
        w.at(type_ids_off);
        pools.types.iter().for_each(|t| w.u32(pools.string(t)));
        w.at(proto_ids_off);
        for p in &pools.protos {
            w.u32(pools.string(&p.shorty()));
            w.u32(pools.type_(&p.ret));
            w.u32(type_list_offs.get(&p.params).copied().unwrap_or(0));
        }
        w.at(method_ids_off);
        for m in &pools.methods {
            w.u16(pools.type_(&m.class) as u16);
            w.u16(pools.proto(&m.proto()) as u16);
            w.u32(pools.string(&m.name));
        }
        w.at(class_defs_off);
        w.u32(pools.type_(&self.descriptor));
        w.u32(self.access);
        w.u32(pools.type_(&self.superclass));
        w.u32(0); // interfaces_off
        w.u32(NO_INDEX); // source_file_idx
        w.u32(0); // annotations_off
        w.u32(class_data_off);
        w.u32(0); // static_values_off

        // ── header ──
        w.at(0);
        w.bytes(b"dex\n035\0");
        w.u32(0); // checksum, below
        w.bytes(&[0; 20]); // signature, below
        for v in [
            file_size,
            HEADER_SIZE,
            0x1234_5678, // endian tag
            0,
            0, // link
            map_off,
            ns,
            string_ids_off,
            nt,
            type_ids_off,
            np,
            proto_ids_off,
            0,
            0, // fields
            nm,
            method_ids_off,
            1,
            class_defs_off,
            file_size - data_off,
            data_off,
        ] {
            w.u32(v);
        }

        let mut dex = w.buf;
        let signature = sha1::digest(&dex[32..]);
        dex[12..32].copy_from_slice(&signature);
        let checksum = adler32(&dex[12..]);
        dex[8..12].copy_from_slice(&checksum.to_le_bytes());
        dex
    }
}

/// Little-endian writer that can jump back to fill in earlier sections.
struct Writer {
    buf: Vec<u8>,
    /// Where `bytes` writes once we jump back; `None` means append.
    cursor: Option<usize>,
}

impl Writer {
    fn pos(&self) -> u32 {
        self.buf.len() as u32
    }
    /// Overwrite from `off` on. Used once the data section is done, to fill the zeros
    /// reserved for the header and the id sections.
    fn at(&mut self, off: u32) {
        self.cursor = Some(off as usize);
    }
    fn align(&mut self, n: usize) {
        while self.buf.len() % n != 0 {
            self.buf.push(0);
        }
    }
    fn bytes(&mut self, b: &[u8]) {
        match self.cursor.as_mut() {
            Some(c) => {
                self.buf[*c..*c + b.len()].copy_from_slice(b);
                *c += b.len();
            }
            None => self.buf.extend_from_slice(b),
        }
    }
    fn u16(&mut self, v: u16) {
        self.bytes(&v.to_le_bytes())
    }
    fn u32(&mut self, v: u32) {
        self.bytes(&v.to_le_bytes())
    }
    fn uleb(&mut self, mut v: u32) {
        loop {
            let byte = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                self.bytes(&[byte]);
                return;
            }
            self.bytes(&[byte | 0x80]);
        }
    }
}

/// Modified UTF-8 as dex uses it: NUL as two bytes, characters outside the BMP as
/// surrogate pairs. Every name here is ASCII, but the writer should not silently break.
fn mutf8(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for unit in s.encode_utf16() {
        let u = unit as u32;
        match u {
            0x01..=0x7f => out.push(u as u8),
            0x00 | 0x80..=0x7ff => {
                out.push(0xc0 | (u >> 6) as u8);
                out.push(0x80 | (u & 0x3f) as u8);
            }
            _ => {
                out.push(0xe0 | (u >> 12) as u8);
                out.push(0x80 | ((u >> 6) & 0x3f) as u8);
                out.push(0x80 | (u & 0x3f) as u8);
            }
        }
    }
    out
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in data {
        a = (a + byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    b << 16 | a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_fields_are_consistent() {
        let dex = boot_dex();
        let u32_at = |o: usize| u32::from_le_bytes(dex[o..o + 4].try_into().unwrap());
        assert_eq!(&dex[0..8], b"dex\n035\0");
        assert_eq!(u32_at(32) as usize, dex.len());
        assert_eq!(u32_at(8), adler32(&dex[12..]));
        assert_eq!(&dex[12..32], &sha1::digest(&dex[32..]));
        assert_eq!(dex.len() % 4, 0);
    }

    #[test]
    fn pools_follow_dex_order() {
        let pools = Pools::collect(&boot_class());
        assert_eq!(
            pools.strings,
            [
                "Ljava/lang/Object;",
                "Ljava/lang/String;",
                "Ljava/lang/System;",
                "Ltapify/Boot;",
                "V",
                "VL",
                "[Ljava/lang/String;",
                "load",
                "main",
                "run"
            ]
        );
        let names: Vec<_> = pools.methods.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["load", "main", "run"]);
    }

    /// Runs the SDK's `dexdump`, whose loader applies the same structural checks as the
    /// runtime. Only when ANDROID_HOME has build-tools; the build itself never needs them.
    #[test]
    fn dexdump_accepts_it() {
        let Some(dexdump) = find_dexdump() else {
            eprintln!("dexdump not found; skipped");
            return;
        };
        let path = std::env::temp_dir().join(format!("tapify-boot-{}.dex", std::process::id()));
        std::fs::write(&path, boot_dex()).unwrap();
        let out = std::process::Command::new(dexdump).arg("-d").arg(&path).output().unwrap();
        std::fs::remove_file(&path).ok();
        let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{text}");
        assert!(!text.contains("Failure"), "{text}");
        assert!(text.contains("invoke-static {v0}, Ljava/lang/System;.load:(Ljava/lang/String;)V"), "{text}");
        assert!(text.contains("invoke-static {v1}, Ltapify/Boot;.run:([Ljava/lang/String;)V"), "{text}");
    }

    fn find_dexdump() -> Option<std::path::PathBuf> {
        let home = std::env::var_os("ANDROID_HOME")?;
        let dir = std::path::Path::new(&home).join("build-tools");
        let mut versions: Vec<_> = std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).collect();
        versions.sort();
        versions.into_iter().rev().map(|v| v.join("dexdump")).find(|p| p.exists())
    }
}
