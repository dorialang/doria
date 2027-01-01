//! Names what a result was made from.
//!
//! A [`Key`] is a digest of MIR. It leaves out what an edit elsewhere changes
//! without changing what the MIR means:
//!
//! - a position counts from the start of its function, so lines added above
//!   the function do not matter;
//! - a [`mir::FunctionId`] or the number of a table row stands for what it
//!   numbers, so declarations added before it do not matter;
//! - a [`mir::ErrorOriginId`] and the binding of a local are numbered through
//!   the whole program, and only which uses mean the same one matters.
//!
//! The MIR is read through its `serde` encoding, which holds every field. A
//! field added to it is part of the key without a change here.

use std::hash::{Hash, Hasher as _};

use serde::ser::{self, Serialize};
use siphasher::sip128::{Hash128, Hasher128, SipHasher13};

use crate::collections::HashMap;
use crate::mir;

use super::declarations::{Declaration, Table};
use super::identity::Identities;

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

impl Key {
    pub(crate) fn of(parts: impl IntoIterator<Item = Self>) -> Self {
        let mut hasher = SipHasher13::new();
        for part in parts {
            hasher.write_u64(part.0[0]);
            hasher.write_u64(part.0[1]);
        }
        hasher.finish128().into()
    }
}

/// What a value names, in the order in which it names it. Two values with the
/// same digest name the same items in the same order.
#[derive(Default)]
pub(crate) struct Mentions {
    pub(super) declarations: Ordered<Declaration>,
    functions: Ordered<mir::FunctionId>,
    origins: Ordered<u64>,
    bindings: Ordered<u64>,
    /// The sources of every position.
    sources: Vec<u32>,
}

pub(super) struct Ordered<T> {
    items: Vec<T>,
    places: HashMap<T, u32>,
}

impl<T> Default for Ordered<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            places: HashMap::default(),
        }
    }
}

impl<T: Copy + Eq + Hash> Ordered<T> {
    pub(super) fn add(&mut self, item: T) -> u32 {
        *self.places.entry(item).or_insert_with(|| {
            self.items.push(item);
            (self.items.len() - 1) as u32
        })
    }

    pub(super) fn items(&self) -> &[T] {
        &self.items
    }
}

impl Mentions {
    pub(super) fn sources(&self) -> &[u32] {
        &self.sources
    }

    pub(crate) fn place_of_function(&self, id: mir::FunctionId) -> Option<u32> {
        self.functions.places.get(&id).copied()
    }

    pub(crate) fn place_of_origin(&self, id: mir::ErrorOriginId) -> Option<u32> {
        self.origins.places.get(&(id.0 as u64)).copied()
    }

    pub(crate) fn function_at(&self, place: u32) -> Option<mir::FunctionId> {
        self.functions.items.get(place as usize).copied()
    }

    pub(crate) fn origin_at(&self, place: u32) -> Option<mir::ErrorOriginId> {
        let origin = self.origins.items.get(place as usize)?;
        Some(mir::ErrorOriginId(*origin as usize))
    }
}

/// What the next number a value encodes stands for.
#[derive(Clone, Copy)]
enum Meaning {
    Itself,
    /// A function, or a row of a table.
    Declaration(Table),
    Origin,
    Binding,
    /// A place in the source.
    Offset,
    Source,
}

/// Feeds the encoding of a value to a hash.
pub(crate) struct Digester<'a> {
    hasher: SipHasher13,
    /// What the rows are that a value names. While these are not known, the
    /// digest holds the order in which the value names rows.
    identities: Option<&'a Identities>,
    pub(super) mentions: Mentions,
    /// The source and offset that positions count from. Without one they are
    /// left out: no code depends on where a declaration it uses stands.
    base: Option<(u32, usize)>,
    in_span: bool,
    meaning: Meaning,
}

impl<'a> Digester<'a> {
    pub(super) fn new(identities: Option<&'a Identities>, base: Option<(u32, usize)>) -> Self {
        Self {
            hasher: SipHasher13::new(),
            identities,
            mentions: Mentions::default(),
            base,
            in_span: false,
            meaning: Meaning::Itself,
        }
    }

    pub(super) fn value(&mut self, value: &(impl Serialize + ?Sized)) {
        let Ok(()) = value.serialize(&mut *self);
    }

    pub(super) fn finish(self) -> (Key, Mentions) {
        (self.hasher.finish128().into(), self.mentions)
    }

    fn number(&mut self, value: u64) {
        match std::mem::replace(&mut self.meaning, Meaning::Itself) {
            Meaning::Itself => self.hasher.write_u64(value),
            Meaning::Declaration(table) => {
                let number = value as usize;
                let place = self.mentions.declarations.add(table.row(number));
                if let Table::Functions = table {
                    self.mentions.functions.add(mir::FunctionId(number));
                }
                match self.identities {
                    Some(identities) => self.key(identities.of(table, number)),
                    None => self.hasher.write_u32(place),
                }
            }
            Meaning::Origin => {
                let place = self.mentions.origins.add(value);
                self.hasher.write_u32(place);
            }
            Meaning::Binding => {
                let place = self.mentions.bindings.add(value);
                self.hasher.write_u32(place);
            }
            Meaning::Offset => {
                if let Some((_, start)) = self.base {
                    self.hasher.write_u64(value.wrapping_sub(start as u64));
                }
            }
            Meaning::Source => {
                let source = value as u32;
                if !self.mentions.sources.contains(&source) {
                    self.mentions.sources.push(source);
                }
                let (Some((source, _)), Some(identities)) = (self.base, self.identities) else {
                    return;
                };
                if value == u64::from(source) {
                    self.hasher.write_u8(0);
                } else {
                    self.key(identities.source(value));
                }
            }
        }
    }

    fn key(&mut self, key: Key) {
        for word in key.0 {
            self.hasher.write_u64(word);
        }
    }

    fn variant(&mut self, index: u32, name: &'static str) {
        self.hasher.write_u32(index);
        // Dropping a `mixed` value compares it with every enum that has a
        // payload.
        if name.contains("Mixed") {
            self.mentions.declarations.add(Table::Enums.whole());
        }
    }

    fn length(&mut self, length: usize) {
        self.hasher.write_u64(length as u64);
    }
}

/// Hashing cannot fail.
#[derive(Debug)]
pub(crate) enum Never {}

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
        variant: &'static str,
    ) -> Result<(), Never> {
        self.variant(index, variant);
        Ok(())
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        name: &'static str,
        value: &T,
    ) -> Result<(), Never> {
        self.meaning = match name {
            "ErrorOriginId" => Meaning::Origin,
            "BindingId" => Meaning::Binding,
            "SourceId" => Meaning::Source,
            _ => Table::numbered_by(name).map_or(Meaning::Itself, Meaning::Declaration),
        };
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<(), Never> {
        self.variant(index, variant);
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
        variant: &'static str,
        _: usize,
    ) -> Result<Self, Never> {
        self.variant(index, variant);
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
        variant: &'static str,
        _: usize,
    ) -> Result<Self, Never> {
        self.variant(index, variant);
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
