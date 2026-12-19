//! Enums with payloads written as PHP classes.
//!
//! A payload enum value is an object of a final class that keeps the case
//! tag and the case's fields. Values are immutable once built, so a copy or
//! a borrow shares the object. When dropping the value runs Doria code, the
//! class owns its fields: dropping the value drops them once, last first,
//! and a consuming match takes each owned field out of it first.

use super::body::Walk;
use super::{malformed, Context, Emit};
use crate::mir::{
    self, BoolExpression, CompareOp, MatchBindingMode, NullablePayloadEnumExpression,
    PayloadEnumExpression, PayloadEnumPlace, PayloadEnumUseMode,
};

/// The static method that builds `case`: a case with fields is named as the
/// source names it (PHP accepts `class` as a method name), and a case
/// without fields gets a name no Doria case can take.
pub(super) fn case_method(case: &mir::EnumCaseDefinition) -> String {
    if case.payload.is_empty() {
        format!("__doriaCase{}", case.name)
    } else {
        case.name.clone()
    }
}

/// Whether dropping a value of the enum runs Doria code.
fn owns_cleanup(context: &Context<'_>, definition: &mir::EnumDefinition) -> bool {
    definition
        .cases
        .iter()
        .flat_map(|case| &case.payload)
        .any(|field| context.has_cleanup(&field.ty))
}

pub(super) fn emit_declaration(
    context: &Context<'_>,
    definition: &mir::EnumDefinition,
    output: &mut String,
) -> Emit<()> {
    let symbol = context.names.enum_symbol(definition.id)?;
    let owned = owns_cleanup(context, definition);
    let markers = if owned {
        ", __DoriaOwnedObject, __DoriaManagedCopy"
    } else {
        ""
    };
    output.push_str(&format!(
        "final class {symbol} implements __DoriaValueEquatable{markers}
{{
    private function __construct(private int $__doriaTag, private array $__doriaPayload)
    {{
    }}

    public function __doriaCopy(): self
    {{
        $payload = [];
        foreach ($this->__doriaPayload as $index => $value) {{ $payload[$index] = __doria_copy_value($value); }}
        return new self($this->__doriaTag, $payload);
    }}

    public function __doriaMatchesCase(int $tag): bool
    {{
        return $this->__doriaTag === $tag;
    }}

    public function __doriaPayloadAt(int $index): mixed
    {{
        return $this->__doriaPayload[$index];
    }}

    public function __doriaTakePayload(int $index): mixed
    {{
        $value = $this->__doriaPayload[$index];
        $this->__doriaPayload[$index] = null;
        return $value;
    }}

    public function __doriaEquals(mixed $other): bool
    {{
        if (!$other instanceof self || $this->__doriaTag !== $other->__doriaTag) {{ return false; }}
        foreach ($this->__doriaPayload as $index => $value) {{
            if (!__doria_equal($value, $other->__doriaPayload[$index])) {{ return false; }}
        }}
        return true;
    }}
"
    ));
    for case in &definition.cases {
        let parameters = case
            .payload
            .iter()
            .map(|field| {
                let hint = context
                    .names
                    .type_hint(&field.ty)
                    .map(|hint| format!("{hint} "))
                    .unwrap_or_default();
                format!("{hint}${}", field.name)
            })
            .collect::<Vec<_>>();
        let fields = case
            .payload
            .iter()
            .map(|field| format!("${}", field.name))
            .collect::<Vec<_>>();
        output.push_str(&format!(
            "
    public static function {}({}): self
    {{
        return new self({}, [{}]);
    }}
",
            case_method(case),
            parameters.join(", "),
            case.tag,
            fields.join(", ")
        ));
    }
    output.push_str(&super::fields::enum_members(context, definition)?);
    if owned {
        output.push_str(
            "
    public function __doriaRelease(): void { $this->__destruct(); }

    public function __destruct()
    {
        if (!__doria_begin_destroy($this, self::class)) { return; }
        for ($index = count($this->__doriaPayload) - 1; $index >= 0; --$index) {
            __doria_drop_value($this->__doriaPayload[$index]);
        }
    }
",
        );
    }
    output.push_str("}\n\n");
    emit_native_results(definition, &symbol, output);
    Ok(())
}

/// The shared PHP runtime builds a stream transfer's outcome through one
/// function per case. The standard library's `ReadOutcome` and
/// `WriteOutcome` declare them here.
fn emit_native_results(definition: &mir::EnumDefinition, symbol: &str, output: &mut String) {
    let name = definition.name.clone();
    if definition.source_span.source != crate::compiler_known_stream::SOURCE_ID
        || !matches!(
            name.as_str(),
            "Doria\\Std\\Io\\ReadOutcome" | "Doria\\Std\\Io\\WriteOutcome"
        )
    {
        return;
    }
    for case in &definition.cases {
        let (parameter, argument) = if case.payload.is_empty() {
            ("", "")
        } else {
            ("int $count", "$count")
        };
        let function = super::super::streams::outcome_case_name(&name, &case.name);
        output.push_str(&format!(
            "function {function}({parameter}): {symbol}\n{{\n    return {symbol}::{}({argument});\n}}\n\nconst {} = {};\n\n",
            case_method(case),
            super::super::streams::outcome_tag_name(&function),
            case.tag
        ));
    }
}

/// The path of the first field a descriptor of `ty` is held in.
fn nested_first(ty: mir::Type) -> &'static str {
    match ty {
        mir::Type::Region(_) | mir::Type::NullableRegion(_) => "bytes",
        _ => "case",
    }
}

/// A constant payload enum value, built when the program starts.
pub(super) fn constant(context: &Context<'_>, value: &mir::PayloadEnumConstant) -> Emit<String> {
    let case = case_definition(context, value.ty, value.case)?;
    let fields = value
        .fields
        .iter()
        .map(|field| super::static_value(context, field))
        .collect::<Emit<Vec<_>>>()?;
    Ok(format!(
        "{}::{}({})",
        context.names.enum_symbol(value.ty.id)?,
        case_method(case),
        fields.join(", ")
    ))
}

fn case_definition<'a>(
    context: &Context<'a>,
    ty: mir::PayloadEnumType,
    case: crate::enums::EnumCaseId,
) -> Emit<&'a mir::EnumCaseDefinition> {
    context
        .program
        .enums
        .get(ty.id.0)
        .and_then(|definition| {
            definition
                .cases
                .iter()
                .find(|candidate| candidate.id == case)
        })
        .map_or_else(|| malformed("payload enum names a missing case"), Ok)
}

impl Walk<'_, '_> {
    pub(super) fn payload_enum(&mut self, value: &PayloadEnumExpression) -> Emit<String> {
        match value {
            PayloadEnumExpression::Construct {
                ty, case, fields, ..
            } => {
                let method = case_method(case_definition(self.context, *ty, *case)?);
                let fields = fields
                    .iter()
                    .map(|field| self.rvalue(field))
                    .collect::<Emit<Vec<_>>>()?;
                Ok(format!(
                    "{}::{method}({})",
                    self.context.names.enum_symbol(ty.id)?,
                    fields.join(", ")
                ))
            }
            PayloadEnumExpression::Use { ty, place, mode } => {
                let value = self.payload_place(place, *mode)?;
                self.payload_copy(ty, *mode, value, false)
            }
            PayloadEnumExpression::Call {
                function,
                args,
                span,
                ..
            } => self.call(*function, args, *span),
            PayloadEnumExpression::Coalesce { left, right, .. } => {
                let left = self.nullable_payload_enum(left)?;
                let right = self.payload_enum(right)?;
                Ok(format!("({left} ?? {right})"))
            }
        }
    }

    pub(super) fn nullable_payload_enum(
        &mut self,
        value: &NullablePayloadEnumExpression,
    ) -> Emit<String> {
        match value {
            NullablePayloadEnumExpression::Null(_) => Ok("null".into()),
            NullablePayloadEnumExpression::Value(value) => self.payload_enum(value),
            NullablePayloadEnumExpression::Use { ty, place, mode } => {
                let value = self.payload_place(place, *mode)?;
                self.payload_copy(ty, *mode, value, true)
            }
            NullablePayloadEnumExpression::Call {
                function,
                args,
                span,
                ..
            } => self.call(*function, args, *span),
            NullablePayloadEnumExpression::CollectionGet {
                index_span,
                collection,
                key,
                access,
                ..
            } => self.optional_element(*collection, key, *access, *index_span),
            NullablePayloadEnumExpression::Coalesce { left, right, .. } => {
                let left = self.nullable_payload_enum(left)?;
                let right = self.nullable_payload_enum(right)?;
                Ok(format!("({left} ?? {right})"))
            }
        }
    }

    /// A read of a payload enum place. A move out of a local leaves it
    /// empty when the value has cleanup; every other use shares the object.
    /// `value` read with the claim `mode` takes: a copy of a value whose
    /// fields own cleanup is a new value holding copies of the fields.
    fn payload_copy(
        &self,
        ty: &mir::PayloadEnumType,
        mode: PayloadEnumUseMode,
        value: String,
        nullable: bool,
    ) -> Emit<String> {
        if mode != PayloadEnumUseMode::Copy {
            return Ok(value);
        }
        let Some(definition) = self.context.program.enums.get(ty.id.0) else {
            return malformed(format!("MIR names missing enum#{}", ty.id.0));
        };
        if !owns_cleanup(self.context, definition) {
            return Ok(value);
        }
        let access = if nullable { "?->" } else { "->" };
        Ok(format!("{value}{access}__doriaCopy()"))
    }

    pub(super) fn payload_place(
        &mut self,
        place: &PayloadEnumPlace,
        mode: PayloadEnumUseMode,
    ) -> Emit<String> {
        let transfer = matches!(
            mode,
            PayloadEnumUseMode::Move | PayloadEnumUseMode::TransferOwnedCopy
        );
        match place {
            PayloadEnumPlace::Local(local)
            | PayloadEnumPlace::NullableLocalAssumeNonNull(local) => {
                self.operand_local(*local, transfer)
            }
            PayloadEnumPlace::Static(id) => self.context.static_property(*id),
            PayloadEnumPlace::Property { object, property } => self.property(*object, *property),
            PayloadEnumPlace::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove,
            } => self.element(*collection, index, *positional, *remove, *index_span),
            PayloadEnumPlace::MixedPayload { mixed } => self.mixed_payload(*mixed, transfer),
        }
    }

    pub(super) fn payload_enum_bool(&mut self, value: &BoolExpression) -> Emit<String> {
        let equality = |op: CompareOp, left: String, right: String| match op {
            CompareOp::Equal => Ok(format!("__doria_equal({left}, {right})")),
            CompareOp::NotEqual => Ok(format!("!__doria_equal({left}, {right})")),
            _ => malformed("payload enums compare only for equality"),
        };
        match value {
            BoolExpression::PayloadEnumCompare { op, left, right }
                if self.payload_prefers(left) || self.payload_prefers(right) =>
            {
                let mut fields = self.payload_fields(left, None)?;
                fields.extend(self.payload_fields(right, None)?);
                self.compared_fields(*op, left.ty(), fields)
            }
            BoolExpression::NullablePayloadEnumCompare { op, left, right }
                if self.nullable_payload_prefers(left) || self.nullable_payload_prefers(right) =>
            {
                let mut fields = self.nullable_payload_fields(left, None)?;
                fields.extend(self.nullable_payload_fields(right, None)?);
                self.compared_fields(*op, left.ty(), fields)
            }
            BoolExpression::PayloadEnumCompare { op, left, right } => {
                let left = self.payload_enum(left)?;
                let right = self.payload_enum(right)?;
                equality(*op, left, right)
            }
            BoolExpression::NullablePayloadEnumCompare { op, left, right } => {
                let left = self.nullable_payload_enum(left)?;
                let right = self.nullable_payload_enum(right)?;
                equality(*op, left, right)
            }
            BoolExpression::PayloadEnumIsCase {
                local,
                ty,
                case,
                nullable,
            } => {
                let tag = case_definition(self.context, *ty, *case)?.tag;
                if let Some(fields) = self.field_variables(*local) {
                    // An absent value's case is null.
                    return Ok(format!("{} === {tag}", fields[0]));
                }
                let local = self.local(*local)?;
                Ok(if *nullable {
                    format!("({local}?->__doriaMatchesCase({tag}) ?? false)")
                } else {
                    format!("{local}->__doriaMatchesCase({tag})")
                })
            }
            BoolExpression::NullablePayloadEnumIsPresent(value)
                if self.nullable_payload_prefers(value) =>
            {
                let fields = self.nullable_payload_fields(value, None)?;
                let fields = self.stable(fields);
                Ok(format!("({} !== null)", fields[0]))
            }
            BoolExpression::NullablePayloadEnumIsPresent(value) => {
                Ok(format!("({} !== null)", self.nullable_payload_enum(value)?))
            }
            _ => malformed("payload enum test of another kind"),
        }
    }

    /// Two values compared in their fields.
    fn compared_fields(
        &mut self,
        op: CompareOp,
        ty: mir::PayloadEnumType,
        fields: Vec<String>,
    ) -> Emit<String> {
        let call = format!(
            "{}::__doriaEqualFields({})",
            self.context.names.enum_symbol(ty.id)?,
            fields.join(", ")
        );
        match op {
            CompareOp::Equal => Ok(call),
            CompareOp::NotEqual => Ok(format!("!{call}")),
            _ => malformed("payload enums compare only for equality"),
        }
    }

    /// Binds the fields of the case `source` holds. A consuming arm takes
    /// each field whose drop runs Doria code out of the value, so the
    /// value's own drop leaves it to the binding. A borrowing arm binds a
    /// copy of each Copy field whose drop runs Doria code, which the arm
    /// drops; PHP objects are shared, so the copy is a fresh one.
    pub(super) fn bind_payload_fields(
        &mut self,
        source: mir::LocalId,
        ty: mir::PayloadEnumType,
        case: crate::enums::EnumCaseId,
        mode: MatchBindingMode,
        targets: &[mir::LocalId],
    ) -> Emit<()> {
        let case = case_definition(self.context, ty, case)?;
        if case.payload.len() != targets.len() {
            return malformed("payload binding does not match its case");
        }
        if let Some(fields) = self.field_variables(source) {
            return self.bind_held_fields(ty, case, &fields, targets);
        }
        let source = self.local(source)?;
        for (index, (target, field)) in targets.iter().zip(&case.payload).enumerate() {
            let read = if matches!(mode, MatchBindingMode::ConsumedArm)
                && self.context.has_cleanup(&field.ty)
            {
                "__doriaTakePayload"
            } else {
                "__doriaPayloadAt"
            };
            let value = format!("{source}->{read}({index})");
            if self.fields.contains_key(target) {
                // A field held in its own fields reads the object's.
                let targets = self.field_variables(*target).unwrap_or_default();
                let fields = self.unbox(field.ty, &value, Some(&targets))?;
                for line in self.assignments(&targets, fields) {
                    self.line(&line);
                }
                continue;
            }
            let target = self.local(*target)?;
            let value = if matches!(mode, MatchBindingMode::BorrowedArm)
                && self.context.has_cleanup(&field.ty)
                && !field.ty.has_move_ownership()
            {
                format!("__doria_copy_value({value})")
            } else {
                value
            };
            self.line(&format!("{target} = {value};"));
        }
        Ok(())
    }

    /// Binds the fields of the case a value held in its fields holds: each
    /// target reads its field's variables.
    fn bind_held_fields(
        &mut self,
        ty: mir::PayloadEnumType,
        case: &mir::EnumCaseDefinition,
        source: &[String],
        targets: &[mir::LocalId],
    ) -> Emit<()> {
        let layout = super::fields::fields(self.context, mir::Type::PayloadEnum(ty))?;
        for (target, field) in targets.iter().zip(&case.payload) {
            let path = format!("{}.{}", case.name, field.name);
            let descriptor = crate::mir::escape::is_descriptor(self.context.program, field.ty);
            let first = super::fields::position(
                &layout,
                &if descriptor {
                    format!("{path}/{}", nested_first(field.ty))
                } else {
                    path
                },
            )?;
            if !descriptor {
                let target = self.local(*target)?;
                self.line(&format!("{target} = {};", source[first]));
                continue;
            }
            let count = super::fields::fields(self.context, field.ty)?.len();
            let nested = source[first..first + count].to_vec();
            match self.field_variables(*target) {
                Some(targets) => {
                    for line in self.assignments(&targets, nested) {
                        self.line(&line);
                    }
                }
                None => {
                    let object = super::fields::boxed(self.context, field.ty, &nested)?;
                    let target = self.local(*target)?;
                    self.line(&format!("{target} = {object};"));
                }
            }
        }
        Ok(())
    }

    pub(super) fn drop_payload_enum(&mut self, local: mir::LocalId) -> Emit<()> {
        let Some(definition) = self.function.locals.get(local.0) else {
            return malformed(format!("MIR names missing local{}", local.0));
        };
        if self.context.has_cleanup(&definition.ty) {
            let local = self.local(local)?;
            self.line(&format!("__doria_drop_value({local});"));
        }
        Ok(())
    }
}
