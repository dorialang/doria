//! Names what a compiled function was made from.
//!
//! A [`Key`] covers everything that decides a function's machine code: its
//! own MIR, what a caller may know about each function it names, and the
//! tables of the program. It leaves out what an edit elsewhere changes
//! without changing the code:
//!
//! - a position counts from the start of its function, so lines added above
//!   the function do not matter;
//! - a [`mir::FunctionId`] stands for the function it numbers, so functions
//!   added before it do not matter;
//! - a [`mir::ErrorOriginId`] and the binding of a local are numbered through
//!   the whole program, and only which uses mean the same one matters.
//!
//! The MIR is read through its `serde` encoding, which holds every field. A
//! field added to it is part of the key without a change here.

use std::hash::Hasher as _;

use serde::ser::{self, Serialize};
use siphasher::sip128::{Hash128, Hasher128, SipHasher13};

use crate::collections::HashMap;
use crate::mir;
use crate::native_closure_abi::NativeCallableSignaturePlan;

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Default,
    serde::Serialize,
    serde::Deserialize,
)]
pub(crate) struct Key(pub(crate) [u64; 2]);

impl From<Hash128> for Key {
    fn from(hash: Hash128) -> Self {
        Self([hash.h1, hash.h2])
    }
}

/// What the numbers in a program stand for.
pub(crate) struct Program {
    /// By `FunctionId`, which function it is.
    identities: Vec<Key>,
    /// By `FunctionId`, what other functions may know about it.
    headers: Vec<Key>,
    tables: Key,
    /// The functions that the tables name.
    named_by_tables: Mentions,
}

/// The numbers a digest replaced, in the order it met them. Two programs with
/// the same key name the same items in the same order.
#[derive(Default)]
pub(crate) struct Mentions([Numbers; 3]);

#[derive(Clone, Copy)]
enum Kind {
    Function,
    Origin,
    Binding,
}

#[derive(Default)]
struct Numbers {
    in_order: Vec<u64>,
    places: HashMap<u64, u32>,
}

impl Numbers {
    fn place(&mut self, number: u64) -> u32 {
        *self.places.entry(number).or_insert_with(|| {
            self.in_order.push(number);
            (self.in_order.len() - 1) as u32
        })
    }
}

impl Mentions {
    fn place_of(&self, kind: Kind, number: usize) -> Option<u32> {
        self.0[kind as usize].places.get(&(number as u64)).copied()
    }

    fn at(&self, kind: Kind, place: u32) -> Option<usize> {
        let number = self.0[kind as usize].in_order.get(place as usize)?;
        Some(*number as usize)
    }

    pub(crate) fn place_of_function(&self, id: mir::FunctionId) -> Option<u32> {
        self.place_of(Kind::Function, id.0)
    }

    pub(crate) fn place_of_origin(&self, id: mir::ErrorOriginId) -> Option<u32> {
        self.place_of(Kind::Origin, id.0)
    }

    pub(crate) fn function_at(&self, place: u32) -> Option<mir::FunctionId> {
        self.at(Kind::Function, place).map(mir::FunctionId)
    }

    pub(crate) fn origin_at(&self, place: u32) -> Option<mir::ErrorOriginId> {
        self.at(Kind::Origin, place).map(mir::ErrorOriginId)
    }
}

impl Program {
    /// `context` is everything outside the program that decides its code: the
    /// compiler, the target and the options.
    pub(crate) fn new(program: &mir::Program, context: &[u8]) -> Self {
        let mut equals = HashMap::<&str, u32>::default();
        let identities = (program.functions.iter())
            .map(|function| {
                let ordinal = equals.entry(&function.name).or_default();
                *ordinal += 1;
                let mut hasher = SipHasher13::new();
                hasher.write(function.name.as_bytes());
                hasher.write_u32(*ordinal);
                hasher.finish128().into()
            })
            .collect::<Vec<Key>>();
        let headers = (program.functions.iter())
            .map(|function| {
                // What a caller names of its callee has no place of its own:
                // only the function being compiled refers to it.
                let mut mentions = Mentions::default();
                let mut digester = Digester::new(&identities, &mut mentions, None, None);
                digester.hasher.write_u64(identities[function.id.0].0[0]);
                digester.hasher.write_u64(identities[function.id.0].0[1]);
                digester.header(function);
                digester.finish()
            })
            .collect::<Vec<_>>();
        let mut named_by_tables = Mentions::default();
        let mut digester = Digester::new(&headers, &mut named_by_tables, None, None);
        digester.hasher.write(context);
        digester.tables(program);
        let tables = digester.finish();
        Self {
            identities,
            headers,
            tables,
            named_by_tables,
        }
    }

    pub(crate) fn named_by_tables(&self) -> &Mentions {
        &self.named_by_tables
    }

    /// The key of `function` as `facts` let it be compiled, and what its code
    /// can refer to besides what the tables name.
    pub(crate) fn key(&self, function: &mir::Function, facts: &impl Serialize) -> (Key, Mentions) {
        let mut mentions = Mentions::default();
        mentions.0[Kind::Function as usize].place(function.id.0 as u64);
        let base = Some((function.source_span.source.0, function.source_span.start));
        let mut digester = Digester::new(
            &self.headers,
            &mut mentions,
            Some(&self.named_by_tables),
            base,
        );
        for word in self
            .tables
            .0
            .into_iter()
            .chain(self.identities[function.id.0].0)
        {
            digester.hasher.write_u64(word);
        }
        digester.value(function);
        digester.value(facts);
        let key = digester.finish();
        (key, mentions)
    }

    /// The key of what is made from the tables alone, for the `number`th item
    /// of a `kind`.
    pub(crate) fn key_of_table_item(&self, kind: u8, number: usize) -> Key {
        let mut hasher = SipHasher13::new();
        for word in self.tables.0 {
            hasher.write_u64(word);
        }
        hasher.write_u8(kind);
        hasher.write_u64(number as u64);
        hasher.finish128().into()
    }
}

/// What the next number a value encodes stands for.
#[derive(Clone, Copy)]
enum Meaning {
    Itself,
    /// An item of the program.
    Item(Kind),
    /// A place in the source.
    Offset,
    Source,
}

/// Feeds the encoding of a value to a hash.
struct Digester<'a> {
    hasher: SipHasher13,
    /// By `FunctionId`, what stands for the function.
    functions: &'a [Key],
    mentions: &'a mut Mentions,
    /// What the tables name, when a function is read after them.
    tables: Option<&'a Mentions>,
    /// The source and offset that positions count from. Without one they are
    /// left out: the code of a function never depends on where a declaration
    /// of the tables stands.
    base: Option<(u32, usize)>,
    in_span: bool,
    meaning: Meaning,
}

impl<'a> Digester<'a> {
    fn new(
        functions: &'a [Key],
        mentions: &'a mut Mentions,
        tables: Option<&'a Mentions>,
        base: Option<(u32, usize)>,
    ) -> Self {
        Self {
            hasher: SipHasher13::new(),
            functions,
            mentions,
            tables,
            base,
            in_span: false,
            meaning: Meaning::Itself,
        }
    }

    fn value(&mut self, value: &(impl Serialize + ?Sized)) {
        let Ok(()) = value.serialize(&mut *self);
    }

    fn finish(self) -> Key {
        self.hasher.finish128().into()
    }

    /// What a caller may know about `function`. Its body is not part of it,
    /// so an edit inside a function leaves its callers' code valid.
    fn header(&mut self, function: &mir::Function) {
        let mir::Function {
            id: _,
            name,
            source_span: _,
            diagnostic_frame,
            method,
            type_arguments,
            virtual_slot,
            receiver_mode,
            closure,
            params,
            parameter_modes,
            return_type,
            return_borrow,
            required_checked_effects,
            ambient_checked_effects,
            test_assertion_checked_effects,
            checked_effects,
            locals,
            blocks: _,
            entry_block: _,
            unsafe_regions: _,
            structure: _,
        } = function;
        self.value(name);
        self.value(diagnostic_frame);
        self.value(method);
        self.value(type_arguments);
        self.value(virtual_slot);
        self.value(receiver_mode);
        self.value(closure);
        self.value(params);
        self.value(parameter_modes);
        self.value(return_type);
        self.value(return_borrow);
        self.value(required_checked_effects);
        self.value(ambient_checked_effects);
        self.value(test_assertion_checked_effects);
        self.value(checked_effects);
        for parameter in params {
            self.value(&locals[parameter.0]);
        }
        let NativeCallableSignaturePlan {
            hidden_inputs,
            checked,
        } = NativeCallableSignaturePlan::direct(function);
        self.value(&format!("{hidden_inputs:?}"));
        self.value(&checked);
    }

    /// The parts of the program that every function may read.
    fn tables(&mut self, program: &mir::Program) {
        let mir::Program {
            // The data that shows source to a reader is written on every
            // build, and so is the process entry that names the program.
            sources: _,
            source: _,
            packages: _,
            selected_target: _,
            compilation_context: _,
            namespace: _,
            global_symbols: _,
            readable: _,
            holds_native_storage: _,
            operates_standard_device: _,
            // The MIR of a function already says what never escapes from it.
            escape: _,
            functions: _,
            selected_entry: _,
            entry: _,
            // Only the C entries read it, which every build compiles.
            companion: _,
            // A function names its origins itself.
            error_origins: _,
            classes,
            enums,
            collection_types,
            interface_types,
            interface_vtables,
            statics,
            constants,
            error_descriptors,
            function_types,
            closure_descriptors,
            closure_environment_layouts,
            foreign_aggregates,
            pointer_types,
            c_entries,
        } = program;
        self.value(classes);
        self.value(enums);
        self.value(collection_types);
        self.value(interface_types);
        self.value(interface_vtables);
        self.value(statics);
        self.value(constants);
        self.value(error_descriptors);
        self.value(function_types);
        self.value(closure_descriptors);
        self.value(closure_environment_layouts);
        self.value(foreign_aggregates);
        self.value(pointer_types);
        self.value(c_entries);
    }

    fn number(&mut self, value: u64) {
        match std::mem::replace(&mut self.meaning, Meaning::Itself) {
            Meaning::Itself => self.hasher.write_u64(value),
            Meaning::Item(kind) => {
                let place = self.mentions.0[kind as usize].place(value);
                self.hasher.write_u32(place);
                let in_tables =
                    (self.tables).and_then(|names| names.place_of(kind, value as usize));
                self.hasher.write_u32(in_tables.unwrap_or(u32::MAX));
                if let Kind::Function = kind {
                    for word in self.functions[value as usize].0 {
                        self.hasher.write_u64(word);
                    }
                }
            }
            Meaning::Offset => {
                if let Some((_, start)) = self.base {
                    self.hasher.write_u64(value.wrapping_sub(start as u64));
                }
            }
            Meaning::Source => {
                if let Some((source, _)) = self.base {
                    let elsewhere = (value != u64::from(source)).then_some(value);
                    self.hasher
                        .write_u64(elsewhere.map_or(0, |source| source + 1));
                }
            }
        }
    }

    fn length(&mut self, length: usize) {
        self.hasher.write_u64(length as u64);
    }
}

/// Hashing cannot fail.
#[derive(Debug)]
enum Never {}

impl std::fmt::Display for Never {
    fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {}
    }
}

impl std::error::Error for Never {}

impl ser::Error for Never {
    fn custom<T: std::fmt::Display>(message: T) -> Self {
        unreachable!("a program holds a value that has no encoding: {message}")
    }
}

macro_rules! encode_fixed {
    ($($method:ident($ty:ty) $write:ident;)*) => {$(
        fn $method(self, value: $ty) -> Result<(), Never> {
            self.hasher.$write(value);
            Ok(())
        }
    )*};
}

impl ser::Serializer for &mut Digester<'_> {
    type Ok = ();
    type Error = Never;
    type SerializeSeq = Self;
    type SerializeTuple = Self;
    type SerializeTupleStruct = Self;
    type SerializeTupleVariant = Self;
    type SerializeMap = Self;
    type SerializeStruct = Self;
    type SerializeStructVariant = Self;

    encode_fixed! {
        serialize_i8(i8) write_i8;
        serialize_i16(i16) write_i16;
        serialize_i32(i32) write_i32;
        serialize_i64(i64) write_i64;
        serialize_i128(i128) write_i128;
        serialize_u8(u8) write_u8;
        serialize_u16(u16) write_u16;
        serialize_u128(u128) write_u128;
    }

    fn is_human_readable(&self) -> bool {
        false
    }

    fn serialize_u32(self, value: u32) -> Result<(), Never> {
        self.number(value.into());
        Ok(())
    }

    fn serialize_u64(self, value: u64) -> Result<(), Never> {
        self.number(value);
        Ok(())
    }

    fn serialize_bool(self, value: bool) -> Result<(), Never> {
        self.serialize_u8(value.into())
    }

    fn serialize_f32(self, value: f32) -> Result<(), Never> {
        self.serialize_u32(value.to_bits())
    }

    fn serialize_f64(self, value: f64) -> Result<(), Never> {
        self.serialize_u64(value.to_bits())
    }

    fn serialize_char(self, value: char) -> Result<(), Never> {
        self.serialize_u32(value.into())
    }

    fn serialize_str(self, value: &str) -> Result<(), Never> {
        self.serialize_bytes(value.as_bytes())
    }

    fn serialize_bytes(self, value: &[u8]) -> Result<(), Never> {
        self.length(value.len());
        self.hasher.write(value);
        Ok(())
    }

    fn serialize_none(self) -> Result<(), Never> {
        self.serialize_u8(0)
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<(), Never> {
        self.hasher.write_u8(1);
        value.serialize(self)
    }

    fn serialize_unit(self) -> Result<(), Never> {
        Ok(())
    }

    fn serialize_unit_struct(self, _: &'static str) -> Result<(), Never> {
        Ok(())
    }

    fn serialize_unit_variant(
        self,
        _: &'static str,
        index: u32,
        _: &'static str,
    ) -> Result<(), Never> {
        self.hasher.write_u32(index);
        Ok(())
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        name: &'static str,
        value: &T,
    ) -> Result<(), Never> {
        self.meaning = match name {
            "FunctionId" => Meaning::Item(Kind::Function),
            "ErrorOriginId" => Meaning::Item(Kind::Origin),
            "BindingId" => Meaning::Item(Kind::Binding),
            "SourceId" => Meaning::Source,
            _ => Meaning::Itself,
        };
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        index: u32,
        _: &'static str,
        value: &T,
    ) -> Result<(), Never> {
        self.hasher.write_u32(index);
        value.serialize(self)
    }

    fn serialize_seq(self, length: Option<usize>) -> Result<Self, Never> {
        self.length(length.expect("a sequence knows its length"));
        Ok(self)
    }

    fn serialize_tuple(self, _: usize) -> Result<Self, Never> {
        Ok(self)
    }

    fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<Self, Never> {
        Ok(self)
    }

    fn serialize_tuple_variant(
        self,
        _: &'static str,
        index: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self, Never> {
        self.hasher.write_u32(index);
        Ok(self)
    }

    fn serialize_map(self, length: Option<usize>) -> Result<Self, Never> {
        self.length(length.expect("a map knows its length"));
        Ok(self)
    }

    fn serialize_struct(self, name: &'static str, _: usize) -> Result<Self, Never> {
        // A closure of the source is named by its position.
        self.in_span = matches!(name, "Span" | "ClosureId");
        Ok(self)
    }

    fn serialize_struct_variant(
        self,
        _: &'static str,
        index: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self, Never> {
        self.hasher.write_u32(index);
        Ok(self)
    }
}

macro_rules! encode_elements {
    ($($trait:ident $method:ident;)*) => {$(
        impl ser::$trait for &mut Digester<'_> {
            type Ok = ();
            type Error = Never;

            fn $method<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Never> {
                value.serialize(&mut **self)
            }

            fn end(self) -> Result<(), Never> {
                Ok(())
            }
        }
    )*};
}

encode_elements! {
    SerializeSeq serialize_element;
    SerializeTuple serialize_element;
    SerializeTupleStruct serialize_field;
    SerializeTupleVariant serialize_field;
}

impl ser::SerializeMap for &mut Digester<'_> {
    type Ok = ();
    type Error = Never;

    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), Never> {
        key.serialize(&mut **self)
    }

    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Never> {
        value.serialize(&mut **self)
    }

    fn end(self) -> Result<(), Never> {
        Ok(())
    }
}

impl ser::SerializeStruct for &mut Digester<'_> {
    type Ok = ();
    type Error = Never;

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        name: &'static str,
        value: &T,
    ) -> Result<(), Never> {
        if self.in_span {
            if self.base.is_none() {
                return Ok(());
            }
            if matches!(name, "start" | "end") {
                self.meaning = Meaning::Offset;
            }
        }
        value.serialize(&mut **self)
    }

    fn end(self) -> Result<(), Never> {
        self.in_span = false;
        Ok(())
    }
}

impl ser::SerializeStructVariant for &mut Digester<'_> {
    type Ok = ();
    type Error = Never;

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        _: &'static str,
        value: &T,
    ) -> Result<(), Never> {
        value.serialize(&mut **self)
    }

    fn end(self) -> Result<(), Never> {
        Ok(())
    }
}
