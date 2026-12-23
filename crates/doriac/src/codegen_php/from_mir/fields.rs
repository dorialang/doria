//! Byte regions and payload enum values held in their fields.
//!
//! MIR records which descriptor values never escape (`mir::escape`). PHP
//! output holds such a value in plain variables instead of one object: a
//! byte region's storage, start and length (`$viewBytes`, `$viewStart`,
//! `$viewLength`), and an enum value's case and the fields of its cases
//! (`$outcomeCase`, `$outcomeByteCount`). A field that is itself a
//! descriptor is held in its own fields (`$resultCompletionReadKey`). A
//! case's fields are null while the value holds another case, and every
//! field is null while a nullable value is absent.
//!
//! A function whose boundary passes a value in fields declares one
//! parameter per field, named after the Doria parameter and the field
//! (`function window(__DoriaBytes $regionBytes, int $regionStart, int
//! $regionLength)`). One that returns a value in fields returns its first
//! field and writes the others to trailing reference parameters
//! (`&$returnStart`).
//!
//! Each value converts: a descriptor class's `__doriaFromFields` builds
//! the object of a value held in fields where it meets code that holds an
//! object, and `__doriaIntoFields` reads an object's fields, which builds
//! nothing. So MIR's facts decide only where objects are built.
//!
//! PHP evaluates a value's field expressions in order, each once. The first
//! may run code, such as a call that writes the other fields to variables;
//! the rest read what it left.

use crate::collections::HashSet;

use super::body::Walk;
use super::values::Argument;
use super::{malformed, Context, Emit};
use crate::enums::EnumCaseId;
use crate::mir::{
    self, escape, FunctionId, LocalId, NullablePayloadEnumExpression, NullableRegionExpression,
    PayloadEnumExpression, PayloadEnumPlace, PayloadEnumType, PayloadEnumUseMode, RegionExpression,
    ReturnType, Rvalue, Type,
};
use crate::source::Span;

/// MIR's facts, when they describe `program`'s functions and locals.
pub(super) fn facts(program: &mir::Program) -> Option<&mir::escape::EscapeFacts> {
    let facts = &program.escape;
    (facts.functions.len() == program.functions.len()
        && facts
            .functions
            .iter()
            .zip(&program.functions)
            .all(|(facts, function)| facts.contained.len() == function.locals.len()))
    .then_some(facts)
}

/// One field of a descriptor held in its fields.
#[derive(Debug, Clone)]
pub(super) struct Field {
    /// The field's name after the value's: `Bytes`, `Case`, `ReadKey`.
    pub(super) suffix: String,
    /// What the field holds: `case` for an enum's case, `bytes`, `start`
    /// or `length` for a region's, and `Case.field` for a case's field,
    /// after the path of the fields it is nested in (`Read.outcome/case`).
    pub(super) path: String,
    pub(super) hint: Option<String>,
}

/// The fields a value of `ty` is held in, in order.
pub(super) fn fields(context: &Context<'_>, ty: Type) -> Emit<Vec<Field>> {
    let mut fields = Vec::new();
    push_fields(context, ty, "", "", false, &mut fields)?;
    // Distinct names, whatever the source calls its fields.
    let mut seen = HashSet::default();
    for (index, field) in fields.iter_mut().enumerate() {
        if !seen.insert(field.suffix.clone()) {
            field.suffix = format!("{}{index}", field.suffix);
            seen.insert(field.suffix.clone());
        }
    }
    Ok(fields)
}

/// The position of the field at `path` among `fields`.
pub(super) fn position(fields: &[Field], path: &str) -> Emit<usize> {
    match fields.iter().position(|field| field.path == path) {
        Some(position) => Ok(position),
        None => malformed(format!("a descriptor has no field {path}")),
    }
}

fn push_fields(
    context: &Context<'_>,
    ty: Type,
    prefix: &str,
    path: &str,
    absent: bool,
    fields: &mut Vec<Field>,
) -> Emit<()> {
    let mut push = |suffix: &str, part: &str, hint: &str, nullable: bool| {
        fields.push(Field {
            suffix: format!("{prefix}{suffix}"),
            path: format!("{path}{part}"),
            hint: Some(optional(hint, nullable)),
        });
    };
    match ty {
        Type::Region(region) | Type::NullableRegion(region) if region.array.is_none() => {
            let nullable = absent || matches!(ty, Type::NullableRegion(_));
            push("Bytes", "bytes", "__DoriaBytes", nullable);
            push("Start", "start", "int", nullable);
            push("Length", "length", "int", nullable);
        }
        Type::PayloadEnum(value) | Type::NullablePayloadEnum(value) => {
            let nullable = absent || matches!(ty, Type::NullablePayloadEnum(_));
            push("Case", "case", "int", nullable);
            let definition = enum_definition(context, value)?;
            for case in &definition.cases {
                for payload in &case.payload {
                    let suffix = format!("{prefix}{}", payload_suffix(definition, case, payload));
                    let field_path = format!("{path}{}.{}", case.name, payload.name);
                    if escape::is_descriptor(context.program, payload.ty) {
                        push_fields(
                            context,
                            payload.ty,
                            &suffix,
                            &format!("{field_path}/"),
                            true,
                            fields,
                        )?;
                    } else {
                        fields.push(Field {
                            suffix,
                            path: field_path,
                            hint: context
                                .names
                                .type_hint(&payload.ty)
                                .map(|hint| optional(&hint, true)),
                        });
                    }
                }
            }
        }
        _ => return malformed("a value of this type is not held in fields"),
    }
    Ok(())
}

/// A case field's name: its own, or after its case's name when another
/// case has a field of that name.
fn payload_suffix(
    definition: &mir::EnumDefinition,
    case: &mir::EnumCaseDefinition,
    payload: &mir::EnumPayloadDefinition,
) -> String {
    let shared = definition
        .cases
        .iter()
        .flat_map(|case| &case.payload)
        .filter(|other| other.name == payload.name)
        .count()
        > 1;
    let field = capitalized(&payload.name);
    if shared || field == "Case" {
        format!("{}{field}", capitalized(&case.name))
    } else {
        field
    }
}

fn capitalized(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '_'
            }
        })
        .collect();
    let mut characters = name.chars();
    match characters.next() {
        Some(first) => first.to_ascii_uppercase().to_string() + characters.as_str(),
        None => String::new(),
    }
}

/// A field's name as a variable of its own: `Case` is `case`.
pub(super) fn lowered(suffix: &str) -> String {
    let mut characters = suffix.chars();
    match characters.next() {
        Some(first) => first.to_ascii_lowercase().to_string() + characters.as_str(),
        None => String::new(),
    }
}

/// `hint`, accepting null when `nullable`.
pub(super) fn optional(hint: &str, nullable: bool) -> String {
    if !nullable
        || hint == "mixed"
        || hint.starts_with('?')
        || hint.split('|').any(|part| part == "null")
    {
        hint.to_string()
    } else if hint.contains('|') {
        format!("{hint}|null")
    } else {
        format!("?{hint}")
    }
}

fn enum_definition<'a>(
    context: &Context<'a>,
    value: PayloadEnumType,
) -> Emit<&'a mir::EnumDefinition> {
    match context.program.enums.get(value.id.0) {
        Some(definition) if definition.id == value.id => Ok(definition),
        _ => malformed(format!("MIR names missing enum#{}", value.id.0)),
    }
}

fn case_tag(definition: &mir::EnumDefinition, case: EnumCaseId) -> Emit<u32> {
    match definition
        .cases
        .iter()
        .find(|candidate| candidate.id == case)
    {
        Some(case) => Ok(case.tag),
        None => malformed("payload enum names a missing case"),
    }
}

/// The object of a value of `ty` held in `fields`.
pub(super) fn boxed(context: &Context<'_>, ty: Type, fields: &[String]) -> Emit<String> {
    match ty {
        Type::Region(region) | Type::NullableRegion(region) if region.array.is_none() => {
            Ok(format!(
                "__DoriaByteRegion::__doriaFromFields({}, {})",
                fields.join(", "),
                region.is_writable()
            ))
        }
        Type::PayloadEnum(value) | Type::NullablePayloadEnum(value) => Ok(format!(
            "{}::__doriaFromFields({})",
            context.names.enum_symbol(value.id)?,
            fields.join(", ")
        )),
        _ => malformed("a value of this type is not held in fields"),
    }
}

/// The first field of `object`, an object of `ty`; reading it writes the
/// other fields to `outputs`.
pub(super) fn unboxed(
    context: &Context<'_>,
    ty: Type,
    object: &str,
    outputs: &[String],
) -> Emit<String> {
    let class = match ty {
        Type::Region(region) | Type::NullableRegion(region) if region.array.is_none() => {
            "__DoriaByteRegion".to_string()
        }
        Type::PayloadEnum(value) | Type::NullablePayloadEnum(value) => {
            context.names.enum_symbol(value.id)?
        }
        _ => return malformed("a value of this type is not held in fields"),
    };
    let arguments: Vec<&str> = std::iter::once(object)
        .chain(outputs.iter().map(String::as_str))
        .collect();
    Ok(format!(
        "{class}::__doriaIntoFields({})",
        arguments.join(", ")
    ))
}

/// The static methods of a descriptor enum's class that convert its
/// values between objects and fields and compare values held in fields.
pub(super) fn enum_members(
    context: &Context<'_>,
    definition: &mir::EnumDefinition,
) -> Emit<String> {
    let Some(ty) = definition.payload_type() else {
        return Ok(String::new());
    };
    let ty = Type::PayloadEnum(ty);
    if !escape::is_descriptor(context.program, ty) {
        return Ok(String::new());
    }
    let fields = fields(context, ty)?;
    let names: Vec<String> = fields.iter().map(|field| lowered(&field.suffix)).collect();
    let variables =
        |names: &[String]| -> Vec<String> { names.iter().map(|name| format!("${name}")).collect() };
    let mut arms = vec!["null => null".to_string()];
    let mut reads = Vec::new();
    let mut index = 1;
    for case in &definition.cases {
        let mut values = Vec::new();
        let mut lines = Vec::new();
        for (position, payload) in case.payload.iter().enumerate() {
            let payload_value = format!("$__doriaPayload[{position}]");
            if escape::is_descriptor(context.program, payload.ty) {
                let count = self::fields(context, payload.ty)?.len();
                let nested = variables(&names[index..index + count]);
                values.push(boxed(context, payload.ty, &nested)?);
                lines.push(format!(
                    "{} = {};",
                    nested[0],
                    unboxed(context, payload.ty, &payload_value, &nested[1..])?
                ));
                index += count;
            } else {
                values.push(format!("${}", names[index]));
                lines.push(format!("${} = {payload_value};", names[index]));
                index += 1;
            }
        }
        arms.push(format!(
            "{} => new self({}, [{}])",
            case.tag,
            case.tag,
            values.join(", ")
        ));
        if !lines.is_empty() {
            reads.push((case.tag, lines));
        }
    }
    let parameters = names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            if index == 0 {
                format!("?int ${name}")
            } else {
                format!("mixed ${name}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let outputs = names[1..]
        .iter()
        .map(|name| format!(", mixed &${name} = null"))
        .collect::<String>();
    let cleared = if names.len() > 1 {
        format!("        {} = null;\n", variables(&names[1..]).join(" = "))
    } else {
        String::new()
    };
    let mut switch = String::new();
    if !reads.is_empty() {
        switch.push_str("        switch ($__doriaValue->__doriaTag) {\n");
        for (tag, lines) in reads {
            switch.push_str(&format!("            case {tag}:\n"));
            for line in lines {
                switch.push_str(&format!("                {line}\n"));
            }
            switch.push_str("                break;\n");
        }
        switch.push_str("        }\n");
    }
    let compared = fields
        .iter()
        .enumerate()
        .map(|(index, field)| {
            let left = format!("$left{}", field.suffix);
            let right = format!("$right{}", field.suffix);
            let exact = index == 0
                || field.hint.as_deref().is_some_and(|hint| {
                    matches!(
                        hint.trim_start_matches('?'),
                        "int" | "bool" | "string" | "__DoriaBytes"
                    )
                });
            if exact {
                format!("{left} === {right}")
            } else {
                format!("__doria_equal({left}, {right})")
            }
        })
        .collect::<Vec<_>>()
        .join("\n            && ");
    let sides = |side: &str| {
        fields
            .iter()
            .enumerate()
            .map(|(index, field)| {
                let hint = if index == 0 { "?int" } else { "mixed" };
                format!("{hint} ${side}{}", field.suffix)
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    Ok(format!(
        "
    public static function __doriaFromFields({parameters}): ?self
    {{
        return match (${case}) {{
            {arms},
        }};
    }}

    public static function __doriaIntoFields(?self $__doriaValue{outputs}): ?int
    {{
{cleared}        if ($__doriaValue === null) {{ return null; }}
        $__doriaPayload = $__doriaValue->__doriaPayload;
{switch}        return $__doriaValue->__doriaTag;
    }}

    public static function __doriaEqualFields({left}, {right}): bool
    {{
        return {compared};
    }}
",
        case = names[0],
        arms = arms.join(",\n            "),
        left = sides("left"),
        right = sides("right"),
    ))
}

/// Whether PHP text reads only variables and constants, so reading it
/// again later gives the same value and runs nothing.
pub(super) fn is_pure(text: &str) -> bool {
    if text.contains("->") || text.contains("::") || text.contains('"') || text.contains('\'') {
        return false;
    }
    let characters: Vec<char> = text.chars().collect();
    for (index, character) in characters.iter().enumerate() {
        let previous = index.checked_sub(1).map(|index| characters[index]);
        let next = characters.get(index + 1).copied();
        match character {
            // A call.
            '(' if previous
                .is_some_and(|previous| previous.is_ascii_alphanumeric() || previous == '_') =>
            {
                return false
            }
            // An assignment.
            '=' if !matches!(previous, Some('=' | '!' | '<' | '>'))
                && !matches!(next, Some('=' | '>')) =>
            {
                return false
            }
            '+' | '-' if next == Some(*character) => return false,
            _ => {}
        }
    }
    !text.contains("new ")
}

/// Whether PHP text reads the variable `variable`.
pub(super) fn mentions(text: &str, variable: &str) -> bool {
    text.match_indices(variable).any(|(index, _)| {
        !text[index + variable.len()..]
            .chars()
            .next()
            .is_some_and(|next| next.is_ascii_alphanumeric() || next == '_')
    })
}

impl Walk<'_, '_> {
    /// The variables of a local held in its fields.
    pub(super) fn field_variables(&self, local: LocalId) -> Option<Vec<String>> {
        self.fields
            .get(&local)
            .map(|names| names.iter().map(|name| format!("${name}")).collect())
    }

    pub(super) fn local_type(&self, local: LocalId) -> Emit<Type> {
        match self.function.locals.get(local.0) {
            Some(definition) => Ok(definition.ty),
            None => malformed(format!("MIR names missing local{}", local.0)),
        }
    }

    /// The variables a value of `ty` writes its fields after the first to:
    /// those of `into`, or new ones.
    pub(super) fn outputs(&mut self, ty: Type, into: Option<&[String]>) -> Emit<Vec<String>> {
        if let Some(into) = into {
            return Ok(into[1..].to_vec());
        }
        let fields = fields(self.context, ty)?;
        Ok(fields[1..]
            .iter()
            .map(|field| format!("${}", self.temporary(&lowered(&field.suffix))))
            .collect())
    }

    /// The fields of `object`, an object of `ty`.
    pub(super) fn unbox(
        &mut self,
        ty: Type,
        object: &str,
        into: Option<&[String]>,
    ) -> Emit<Vec<String>> {
        let outputs = self.outputs(ty, into)?;
        let first = unboxed(self.context, ty, object, &outputs)?;
        Ok(std::iter::once(first).chain(outputs).collect())
    }

    /// The object of a local held in its fields, for code that holds an
    /// object.
    pub(super) fn boxed_local(&self, local: LocalId) -> Emit<Option<String>> {
        match self.field_variables(local) {
            Some(fields) => Ok(Some(boxed(self.context, self.local_type(local)?, &fields)?)),
            None => Ok(None),
        }
    }

    /// `value`'s fields. A call or an object writes the fields after the
    /// first to the variables of `into` when given.
    pub(super) fn rvalue_fields(
        &mut self,
        value: &Rvalue,
        into: Option<&[String]>,
    ) -> Emit<Vec<String>> {
        match value {
            Rvalue::Region(value) => self.region_fields(value, into),
            Rvalue::NullableRegion(value) => self.nullable_region_fields(value, into),
            Rvalue::PayloadEnum(value) => self.payload_fields(value, into),
            Rvalue::NullablePayloadEnum(value) => self.nullable_payload_fields(value, into),
            other => {
                let object = self.rvalue(other)?;
                self.unbox(other.ty(), &object, into)
            }
        }
    }

    /// A local's fields: its own variables, or an object's fields.
    pub(super) fn local_fields(
        &mut self,
        local: LocalId,
        into: Option<&[String]>,
    ) -> Emit<Vec<String>> {
        if let Some(fields) = self.field_variables(local) {
            return Ok(fields);
        }
        let ty = self.local_type(local)?;
        let object = self.local(local)?;
        self.unbox(ty, &object, into)
    }

    /// An operand read once where it is evaluated and once more later: the
    /// text to evaluate, and the text that reads it again.
    fn settled(&mut self, text: String, purpose: &str) -> (String, String) {
        if is_pure(&text) {
            return (text.clone(), text);
        }
        let name = format!("${}", self.temporary(purpose));
        (format!("{name} = {text}"), name)
    }

    pub(super) fn region_fields(
        &mut self,
        value: &RegionExpression,
        into: Option<&[String]>,
    ) -> Emit<Vec<String>> {
        match value {
            RegionExpression::Region {
                source,
                offset,
                length,
                span,
                ..
            } => {
                let site = self.region_site(*span);
                match source.ty() {
                    Type::Region(_) | Type::NullableRegion(_) => {
                        // A region of a region: the same storage, further in.
                        let source = self.rvalue_fields(source, None)?;
                        let source = self.stable(source);
                        let offset = self.rvalue(offset)?;
                        let (offset, offset_again) = self.settled(offset, "offset");
                        let length = self.rvalue(length)?;
                        let (length, length_again) = self.settled(length, "length");
                        Ok(vec![
                            format!(
                                "__DoriaByteRegion::__doriaWithin({}, {}, {offset}, {length}, {site})",
                                source[0], source[2]
                            ),
                            format!("({} + {offset_again})", source[1]),
                            length_again,
                        ])
                    }
                    ty => {
                        let method = if matches!(ty, Type::String | Type::NullableString) {
                            "__doriaOfText"
                        } else {
                            "__doriaOfBytes"
                        };
                        let source = self.rvalue(source)?;
                        let offset = self.rvalue(offset)?;
                        let (offset, offset_again) = self.settled(offset, "offset");
                        let length = self.rvalue(length)?;
                        let (length, length_again) = self.settled(length, "length");
                        Ok(vec![
                            format!(
                                "__DoriaByteRegion::{method}({source}, {offset}, {length}, {site})"
                            ),
                            offset_again,
                            length_again,
                        ])
                    }
                }
            }
            RegionExpression::Local { local, .. } => self.local_fields(*local, into),
            RegionExpression::Call {
                function,
                args,
                span,
                ..
            } => self.call_fields(*function, args, *span, into),
            RegionExpression::AssumePresent { value, .. } => {
                self.nullable_region_fields(value, into)
            }
            RegionExpression::Coalesce { left, right, .. } => {
                let left = self.nullable_region_fields(left, None)?;
                let left = self.stable(left);
                let right = self.region_fields(right, None)?;
                let right = self.stable(right);
                Ok(self.coalesced(left, right))
            }
            RegionExpression::Property { .. }
            | RegionExpression::CollectionIndex { .. }
            | RegionExpression::Foreign { .. } => {
                let object = self.byte_region(value)?;
                self.unbox(Type::Region(value.kind()), &object, into)
            }
        }
    }

    pub(super) fn nullable_region_fields(
        &mut self,
        value: &NullableRegionExpression,
        into: Option<&[String]>,
    ) -> Emit<Vec<String>> {
        match value {
            NullableRegionExpression::Null { .. } => Ok(vec!["null".to_string(); 3]),
            NullableRegionExpression::Present(value) => self.region_fields(value, into),
            NullableRegionExpression::Local { local, .. } => self.local_fields(*local, into),
            NullableRegionExpression::Call {
                function,
                args,
                span,
                ..
            } => self.call_fields(*function, args, *span, into),
            NullableRegionExpression::Property { .. }
            | NullableRegionExpression::CollectionIndex { .. }
            | NullableRegionExpression::CollectionGet { .. } => {
                let object = self.nullable_region(value)?;
                self.unbox(Type::NullableRegion(value.kind()), &object, into)
            }
        }
    }

    pub(super) fn payload_fields(
        &mut self,
        value: &PayloadEnumExpression,
        into: Option<&[String]>,
    ) -> Emit<Vec<String>> {
        match value {
            PayloadEnumExpression::Construct {
                ty, case, fields, ..
            } => self.constructed(*ty, *case, fields),
            PayloadEnumExpression::Use { ty, place, mode } => {
                self.place_fields(Type::PayloadEnum(*ty), place, *mode, into)
            }
            PayloadEnumExpression::Call {
                function,
                args,
                span,
                ..
            } => self.call_fields(*function, args, *span, into),
            PayloadEnumExpression::Coalesce { left, right, .. } => {
                let left = self.nullable_payload_fields(left, None)?;
                let left = self.stable(left);
                let right = self.payload_fields(right, None)?;
                let right = self.stable(right);
                Ok(self.coalesced(left, right))
            }
        }
    }

    pub(super) fn nullable_payload_fields(
        &mut self,
        value: &NullablePayloadEnumExpression,
        into: Option<&[String]>,
    ) -> Emit<Vec<String>> {
        match value {
            NullablePayloadEnumExpression::Null(ty) => {
                let count = fields(self.context, Type::NullablePayloadEnum(*ty))?.len();
                Ok(vec!["null".to_string(); count])
            }
            NullablePayloadEnumExpression::Value(value) => self.payload_fields(value, into),
            NullablePayloadEnumExpression::Use { ty, place, mode } => {
                self.place_fields(Type::NullablePayloadEnum(*ty), place, *mode, into)
            }
            NullablePayloadEnumExpression::Call {
                function,
                args,
                span,
                ..
            } => self.call_fields(*function, args, *span, into),
            NullablePayloadEnumExpression::CollectionGet { .. } => {
                let object = self.nullable_payload_enum(value)?;
                self.unbox(Type::NullablePayloadEnum(value.ty()), &object, into)
            }
            NullablePayloadEnumExpression::Coalesce { left, right, .. } => {
                let left = self.nullable_payload_fields(left, None)?;
                let left = self.stable(left);
                let right = self.nullable_payload_fields(right, None)?;
                let right = self.stable(right);
                Ok(self.coalesced(left, right))
            }
        }
    }

    fn place_fields(
        &mut self,
        ty: Type,
        place: &PayloadEnumPlace,
        mode: PayloadEnumUseMode,
        into: Option<&[String]>,
    ) -> Emit<Vec<String>> {
        match place {
            PayloadEnumPlace::Local(local)
            | PayloadEnumPlace::NullableLocalAssumeNonNull(local) => {
                self.local_fields(*local, into)
            }
            _ => {
                let object = self.payload_place(place, mode)?;
                self.unbox(ty, &object, into)
            }
        }
    }

    /// A new value of case `case`: its tag, its fields from `values` and
    /// null for every other case's.
    fn constructed(
        &mut self,
        ty: PayloadEnumType,
        case: EnumCaseId,
        values: &[Rvalue],
    ) -> Emit<Vec<String>> {
        let definition = enum_definition(self.context, ty)?;
        let mut constructed = vec![case_tag(definition, case)?.to_string()];
        for candidate in &definition.cases {
            for (position, payload) in candidate.payload.iter().enumerate() {
                let descriptor = escape::is_descriptor(self.context.program, payload.ty);
                if candidate.id != case {
                    let count = if descriptor {
                        fields(self.context, payload.ty)?.len()
                    } else {
                        1
                    };
                    constructed.extend(std::iter::repeat_n("null".to_string(), count));
                    continue;
                }
                let Some(value) = values.get(position) else {
                    return malformed("a payload enum construction misses a field");
                };
                if descriptor {
                    constructed.extend(self.rvalue_fields(value, None)?);
                } else {
                    constructed.push(self.rvalue(value)?);
                }
            }
        }
        Ok(constructed)
    }

    /// `fields` with every field after the first reading only variables,
    /// so it may be read later or not at all: a field that runs code is
    /// evaluated with the first, into a variable of its own.
    pub(super) fn stable(&mut self, fields: Vec<String>) -> Vec<String> {
        if fields.iter().skip(1).all(|field| is_pure(field)) {
            return fields;
        }
        let mut evaluated = vec![fields[0].clone()];
        let mut stable = vec![String::new()];
        for field in &fields[1..] {
            if is_pure(field) {
                stable.push(field.clone());
            } else {
                let name = format!("${}", self.temporary("field"));
                evaluated.push(format!("{name} = {field}"));
                stable.push(name);
            }
        }
        stable[0] = format!("__doria_first({})", evaluated.join(", "));
        stable
    }

    /// `left ?? right`, both stable.
    fn coalesced(&mut self, left: Vec<String>, right: Vec<String>) -> Vec<String> {
        let present = format!("${}", self.temporary("present"));
        let mut fields = vec![format!("(({present} = {}) ?? {})", left[0], right[0])];
        for (left, right) in left.iter().zip(&right).skip(1) {
            fields.push(format!("({present} !== null ? {left} : {right})"));
        }
        fields
    }

    /// The lines that assign `fields` to the variables `targets`, in
    /// order. A field that reads a variable an earlier line writes reads
    /// it before any is written.
    pub(super) fn assignments(&mut self, targets: &[String], fields: Vec<String>) -> Vec<String> {
        let clobbers = fields.iter().enumerate().any(|(index, field)| {
            targets[..index]
                .iter()
                .enumerate()
                .any(|(written, target)| fields[written] != *target && mentions(field, target))
        });
        if clobbers {
            let temporaries: Vec<String> = fields
                .iter()
                .map(|_| format!("${}", self.temporary("field")))
                .collect();
            let mut lines: Vec<String> = temporaries
                .iter()
                .zip(&fields)
                .map(|(temporary, field)| format!("{temporary} = {field};"))
                .collect();
            lines.extend(
                targets
                    .iter()
                    .zip(&temporaries)
                    .map(|(target, temporary)| format!("{target} = {temporary};")),
            );
            return lines;
        }
        targets
            .iter()
            .zip(fields)
            .filter(|(target, field)| *target != field)
            .map(|(target, field)| format!("{target} = {field};"))
            .collect()
    }

    /// Assigns `value` to `target`, a local held in its fields.
    pub(super) fn assign_held(&mut self, target: LocalId, value: &Rvalue) -> Emit<()> {
        let Some(targets) = self.field_variables(target) else {
            return malformed("an assignment in fields names a local held as an object");
        };
        if self.reference_locals.contains(&target) {
            // A borrow held in fields binds a reference to each field of
            // the held local it borrows, so a write through it reaches
            // that local.
            let Some(super::places::Place::Local(source)) = super::places::place_of(value) else {
                return malformed("a borrow held in fields binds no local");
            };
            let Some(sources) = self.field_variables(source) else {
                return malformed("a borrow held in fields binds a local held as an object");
            };
            if sources.len() != targets.len() {
                return malformed("a borrow held in fields binds a local of other fields");
            }
            for (target, source) in targets.iter().zip(&sources) {
                self.line(&format!("{target} = &{source};"));
            }
            return Ok(());
        }
        let fields = self.rvalue_fields(value, Some(&targets))?;
        for line in self.assignments(&targets, fields) {
            self.line(&line);
        }
        Ok(())
    }

    /// The result of a call that returns its fields, `call` having written
    /// them after the first to `outputs`. A null-safe call writes nothing
    /// when it skips the call, so its fields read null then.
    fn call_result(&mut self, call: String, outputs: Vec<String>, null_safe: bool) -> Vec<String> {
        if !null_safe {
            return std::iter::once(call).chain(outputs).collect();
        }
        let first = format!("${}", self.temporary("result"));
        std::iter::once(format!("({first} = {call})"))
            .chain(
                outputs
                    .into_iter()
                    .map(|output| format!("({first} === null ? null : {output})")),
            )
            .collect()
    }

    fn return_type(&self, function: FunctionId) -> Emit<Type> {
        match self.context.function(function)?.return_type {
            ReturnType::Value(ty) => Ok(ty),
            ReturnType::Void => malformed("a call that returns nothing gives a value"),
        }
    }

    /// The fields of a call's result.
    pub(super) fn call_fields(
        &mut self,
        function: FunctionId,
        args: &[Rvalue],
        span: Span,
        into: Option<&[String]>,
    ) -> Emit<Vec<String>> {
        let target = self.context.call_target(function);
        let ty = self.return_type(target)?;
        if self.context.returns_fields(target) {
            let outputs = self.outputs(ty, into)?;
            let (call, null_safe) = self.call_parts(function, args, span, &outputs)?;
            return Ok(self.call_result(call, outputs, null_safe));
        }
        let object = self.call(function, args, span)?;
        self.unbox(ty, &object, into)
    }

    /// A call as an object-holding expression reads it: a result returned
    /// in fields becomes an object.
    pub(super) fn call(
        &mut self,
        function: FunctionId,
        args: &[Rvalue],
        span: Span,
    ) -> Emit<String> {
        let target = self.context.call_target(function);
        if self.context.returns_fields(target) {
            let ty = self.return_type(target)?;
            let outputs = self.outputs(ty, None)?;
            let (call, null_safe) = self.call_parts(function, args, span, &outputs)?;
            let fields = self.call_result(call, outputs, null_safe);
            return boxed(self.context, ty, &fields);
        }
        Ok(self.call_parts(function, args, span, &[])?.0)
    }

    /// A call whose result nothing reads.
    pub(super) fn discarded_call(
        &mut self,
        function: FunctionId,
        args: &[Rvalue],
        span: Span,
    ) -> Emit<String> {
        let target = self.context.call_target(function);
        if self.context.returns_fields(target) {
            let ty = self.return_type(target)?;
            let outputs = self.outputs(ty, None)?;
            return Ok(self.call_parts(function, args, span, &outputs)?.0);
        }
        Ok(self.call_parts(function, args, span, &[])?.0)
    }

    /// The arguments that pass `arg` to a parameter in fields. A writable
    /// parameter lends the variables of a local; one held as an object
    /// lends its fields for the statement and takes back what the callee
    /// leaves.
    pub(super) fn field_arguments(&mut self, arg: &Rvalue, writable: bool) -> Emit<Vec<Argument>> {
        if !writable {
            return Ok(self
                .rvalue_fields(arg, None)?
                .into_iter()
                .map(Argument::value)
                .collect());
        }
        let local = match arg {
            Rvalue::Region(RegionExpression::Local { local, .. })
            | Rvalue::NullableRegion(NullableRegionExpression::Local { local, .. })
            | Rvalue::PayloadEnum(PayloadEnumExpression::Use {
                place: PayloadEnumPlace::Local(local),
                ..
            })
            | Rvalue::NullablePayloadEnum(NullablePayloadEnumExpression::Use {
                place: PayloadEnumPlace::Local(local),
                ..
            }) => *local,
            _ => return malformed("a writable argument in fields lends no local"),
        };
        if let Some(fields) = self.field_variables(local) {
            return Ok(fields.into_iter().map(Argument::place).collect());
        }
        let ty = self.local_type(local)?;
        let object = self.local(local)?;
        let lent: Vec<String> = fields(self.context, ty)?
            .iter()
            .map(|field| format!("${}", self.temporary(&lowered(&field.suffix))))
            .collect();
        let setup = format!(
            "{} = {};",
            lent[0],
            unboxed(self.context, ty, &object, &lent[1..])?
        );
        let writeback = format!("{object} = {};", boxed(self.context, ty, &lent)?);
        self.loans.push(super::body::Loan {
            setup: vec![setup],
            writeback,
        });
        Ok(lent.into_iter().map(Argument::place).collect())
    }

    /// Whether code that may hold `value` either way reads it best in its
    /// fields: it is held in fields, or forming it in fields builds nothing.
    pub(super) fn prefers_fields(&self, value: &Rvalue) -> bool {
        match value {
            Rvalue::Region(value) => self.region_prefers(value),
            Rvalue::NullableRegion(value) => self.nullable_region_prefers(value),
            Rvalue::PayloadEnum(value) => self.payload_prefers(value),
            Rvalue::NullablePayloadEnum(value) => self.nullable_payload_prefers(value),
            _ => false,
        }
    }

    pub(super) fn region_prefers(&self, value: &RegionExpression) -> bool {
        match value {
            RegionExpression::Region { kind, .. } => kind.array.is_none(),
            RegionExpression::Local { local, .. } => self.fields.contains_key(local),
            RegionExpression::Call { function, .. } => self
                .context
                .returns_fields(self.context.call_target(*function)),
            RegionExpression::AssumePresent { value, .. } => self.nullable_region_prefers(value),
            RegionExpression::Coalesce { left, right, .. } => {
                self.nullable_region_prefers(left) || self.region_prefers(right)
            }
            RegionExpression::Property { .. }
            | RegionExpression::CollectionIndex { .. }
            | RegionExpression::Foreign { .. } => false,
        }
    }

    pub(super) fn nullable_region_prefers(&self, value: &NullableRegionExpression) -> bool {
        match value {
            NullableRegionExpression::Null { kind, .. } => kind.array.is_none(),
            NullableRegionExpression::Present(value) => self.region_prefers(value),
            NullableRegionExpression::Local { local, .. } => self.fields.contains_key(local),
            NullableRegionExpression::Call { function, .. } => self
                .context
                .returns_fields(self.context.call_target(*function)),
            NullableRegionExpression::Property { .. }
            | NullableRegionExpression::CollectionIndex { .. }
            | NullableRegionExpression::CollectionGet { .. } => false,
        }
    }

    pub(super) fn payload_prefers(&self, value: &PayloadEnumExpression) -> bool {
        match value {
            PayloadEnumExpression::Construct { ty, .. } => {
                escape::is_descriptor(self.context.program, Type::PayloadEnum(*ty))
            }
            PayloadEnumExpression::Use { place, .. } => self.place_prefers(place),
            PayloadEnumExpression::Call { function, .. } => self
                .context
                .returns_fields(self.context.call_target(*function)),
            PayloadEnumExpression::Coalesce { left, right, .. } => {
                self.nullable_payload_prefers(left) || self.payload_prefers(right)
            }
        }
    }

    pub(super) fn nullable_payload_prefers(&self, value: &NullablePayloadEnumExpression) -> bool {
        match value {
            NullablePayloadEnumExpression::Null(ty) => {
                escape::is_descriptor(self.context.program, Type::NullablePayloadEnum(*ty))
            }
            NullablePayloadEnumExpression::Value(value) => self.payload_prefers(value),
            NullablePayloadEnumExpression::Use { place, .. } => self.place_prefers(place),
            NullablePayloadEnumExpression::Call { function, .. } => self
                .context
                .returns_fields(self.context.call_target(*function)),
            NullablePayloadEnumExpression::CollectionGet { .. } => false,
            NullablePayloadEnumExpression::Coalesce { left, right, .. } => {
                self.nullable_payload_prefers(left) || self.nullable_payload_prefers(right)
            }
        }
    }

    fn place_prefers(&self, place: &PayloadEnumPlace) -> bool {
        matches!(
            place,
            PayloadEnumPlace::Local(local) | PayloadEnumPlace::NullableLocalAssumeNonNull(local)
                if self.fields.contains_key(local)
        )
    }

    /// The return of a function that returns its result in fields: the
    /// fields after the first go to its reference parameters.
    pub(super) fn return_fields(&mut self, value: &Rvalue) -> Emit<()> {
        let fields = self.rvalue_fields(value, None)?;
        let first = if is_pure(&fields[0]) {
            fields[0].clone()
        } else {
            let name = format!("${}", self.temporary("returned"));
            self.line(&format!("{name} = {};", fields[0]));
            name
        };
        let outputs: Vec<String> = self
            .return_outputs
            .iter()
            .map(|name| format!("${name}"))
            .collect();
        if outputs.len() + 1 != fields.len() {
            return malformed("a result in fields does not match its function's");
        }
        for (output, field) in outputs.iter().zip(&fields[1..]) {
            self.line(&format!("{output} = {field};"));
        }
        self.line(&format!("return {first};"));
        Ok(())
    }
}

/// One parameter a forwarding method passes on: its position, its type,
/// whether PHP passes it by reference and whether it is passed in fields.
pub(super) struct Forwarded {
    pub(super) index: usize,
    pub(super) ty: Type,
    pub(super) reference: bool,
    pub(super) fields: bool,
}

/// The PHP parameters of a method that passes its parameters on, named
/// `$argument{index}` and `$argument{index}{Field}`, and the arguments
/// that pass them. A result in fields adds the reference parameters its
/// fields after the first go to, `&$return{Field}`.
pub(super) fn forwarded(
    context: &Context<'_>,
    parameters: &[Forwarded],
    returns: Option<Type>,
) -> Emit<(Vec<String>, Vec<String>)> {
    let mut declared = Vec::new();
    let mut arguments = Vec::new();
    for parameter in parameters {
        let reference = if parameter.reference { "&" } else { "" };
        let base = format!("$argument{}", parameter.index);
        if parameter.fields {
            for field in fields(context, parameter.ty)? {
                let hint = field
                    .hint
                    .map(|hint| format!("{hint} "))
                    .unwrap_or_default();
                declared.push(format!("{hint}{reference}{base}{}", field.suffix));
                arguments.push(format!("{base}{}", field.suffix));
            }
            continue;
        }
        let hint = context
            .names
            .type_hint(&parameter.ty)
            .map(|hint| format!("{hint} "))
            .unwrap_or_default();
        declared.push(format!("{hint}{reference}{base}"));
        arguments.push(base);
    }
    if let Some(ty) = returns {
        for field in &fields(context, ty)?[1..] {
            declared.push(format!("&$return{} = null", field.suffix));
            arguments.push(format!("$return{}", field.suffix));
        }
    }
    Ok((declared, arguments))
}

/// The return type declaration of a callable that returns `ty` in fields:
/// its first field's.
pub(super) fn returned_hint(context: &Context<'_>, ty: Type) -> Emit<String> {
    Ok(fields(context, ty)?[0]
        .hint
        .as_ref()
        .map(|hint| format!(": {hint}"))
        .unwrap_or_default())
}

/// The method compiled code calls on a function value whose function type
/// passes values in fields.
pub(super) const INVOKE_FIELDS: &str = "__doriaInvokeFields";

/// A closure carrier's `__invoke` for calls that pass and receive objects,
/// such as the runtime's: it reads the fields of each object argument,
/// calls `INVOKE_FIELDS`, and builds the object of a result in fields. A
/// writable argument takes back the value the closure leaves.
pub(super) fn object_invoke(
    context: &Context<'_>,
    parameters: &[Forwarded],
    return_type: ReturnType,
    in_fields: Option<Type>,
) -> Emit<String> {
    let mut declared = Vec::new();
    let mut setup = Vec::new();
    let mut arguments = Vec::new();
    let mut writeback = Vec::new();
    for parameter in parameters {
        let reference = if parameter.reference { "&" } else { "" };
        let base = format!("$argument{}", parameter.index);
        let hint = context
            .names
            .type_hint(&parameter.ty)
            .map(|hint| format!("{hint} "))
            .unwrap_or_default();
        declared.push(format!("{hint}{reference}{base}"));
        if !parameter.fields {
            arguments.push(base);
            continue;
        }
        let variables: Vec<String> = fields(context, parameter.ty)?
            .iter()
            .map(|field| format!("{base}{}", field.suffix))
            .collect();
        setup.push(format!(
            "        {} = {};\n",
            variables[0],
            unboxed(context, parameter.ty, &base, &variables[1..])?
        ));
        if parameter.reference {
            writeback.push(format!(
                "            {base} = {};\n",
                boxed(context, parameter.ty, &variables)?
            ));
        }
        arguments.extend(variables);
    }
    let mut results = Vec::new();
    if let Some(ty) = in_fields {
        results = fields(context, ty)?
            .iter()
            .map(|field| format!("$result{}", field.suffix))
            .collect();
        arguments.extend(results[1..].iter().cloned());
    }
    let hint = match return_type {
        ReturnType::Void => ": void".to_string(),
        ReturnType::Value(ty) => context
            .names
            .type_hint(&ty)
            .map(|hint| format!(": {hint}"))
            .unwrap_or_default(),
    };
    let call = format!("$this->{INVOKE_FIELDS}({})", arguments.join(", "));
    let call = match (return_type, in_fields) {
        (ReturnType::Void, _) => format!("{call};"),
        (_, Some(_)) => format!("{} = {call};", results[0]),
        (ReturnType::Value(_), None) => format!("$result = {call};"),
    };
    let mut body = setup.concat();
    if writeback.is_empty() {
        body.push_str(&format!("        {call}\n"));
    } else {
        body.push_str(&format!(
            "        try {{\n            {call}\n        }} finally {{\n{}        }}\n",
            writeback.concat()
        ));
    }
    match (return_type, in_fields) {
        (ReturnType::Void, _) => {}
        (_, Some(ty)) => body.push_str(&format!(
            "        return {};\n",
            boxed(context, ty, &results)?
        )),
        (ReturnType::Value(_), None) => body.push_str("        return $result;\n"),
    }
    Ok(format!(
        "    public function __invoke({}){hint}\n    {{\n{body}",
        declared.join(", ")
    ))
}
