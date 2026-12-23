//! Statements and typed MIR expressions written as PHP.

use super::body::Walk;
use super::{malformed, Emit};
use crate::codegen_php::emit_php_string_literal;
use crate::mir::{
    self, BoolBinaryOp, BoolExpression, ClassExpression, CompareOp, FloatBinaryOp, FloatExpression,
    FunctionId, IntegerBinaryOp, IntegerExpression, IntegerUnaryOp, InterfaceValue,
    NullableClassExpression, NullableScalarExpression, NullableStringExpression, Operand,
    ReturnType, Rvalue, ScalarType, ScalarValue, Statement, StringExpression, ValueExpression,
};
use crate::numeric::{FloatType, FloatValue, IntegerType, IntegerValue};
use crate::source::Span;

/// An integer as PHP spells it. PHP stores every Doria integer in its own
/// 64-bit integer; a UInt64 above PHP's maximum keeps its bits.
pub(super) fn integer_literal(value: IntegerValue) -> String {
    let carried = if value.ty.is_signed() {
        value.signed_value() as i64
    } else {
        value.bits as i64
    };
    if carried == i64::MIN {
        // PHP reads the magnitude of `-9223372036854775808` as a float.
        "(-9223372036854775807 - 1)".into()
    } else {
        carried.to_string()
    }
}

pub(super) fn float_literal(value: FloatValue) -> String {
    let number = match value.ty {
        FloatType::Float32 => f64::from(value.as_f32()),
        FloatType::Float64 => value.as_f64(),
    };
    if number.is_nan() {
        "NAN".into()
    } else if number.is_infinite() {
        if number > 0.0 { "INF" } else { "-INF" }.into()
    } else {
        let text = format!("{number:?}");
        if number == 0.0 && number.is_sign_negative() {
            "-0.0".into()
        } else {
            text
        }
    }
}

fn integer_operator(op: IntegerBinaryOp) -> &'static str {
    match op {
        IntegerBinaryOp::Add => "+",
        IntegerBinaryOp::Subtract => "-",
        IntegerBinaryOp::Multiply => "*",
        IntegerBinaryOp::Divide => "/",
        IntegerBinaryOp::Remainder => "%",
        IntegerBinaryOp::ShiftLeft => "<<",
        IntegerBinaryOp::ShiftRight => ">>",
        IntegerBinaryOp::BitwiseAnd => "&",
        IntegerBinaryOp::BitwiseXor => "^",
        IntegerBinaryOp::BitwiseOr => "|",
    }
}

/// The shared runtime's ordering helper for `op`, which orders strings by
/// their bytes and numbers and `bool` as PHP does; equality has none.
fn ordering_helper(op: CompareOp) -> Option<&'static str> {
    match op {
        CompareOp::Equal | CompareOp::NotEqual => None,
        CompareOp::Less => Some("__doria_less"),
        CompareOp::LessEqual => Some("__doria_less_equal"),
        CompareOp::Greater => Some("__doria_greater"),
        CompareOp::GreaterEqual => Some("__doria_greater_equal"),
    }
}

fn comparison(op: CompareOp) -> &'static str {
    match op {
        CompareOp::Equal => "===",
        CompareOp::NotEqual => "!==",
        CompareOp::Less => "<",
        CompareOp::LessEqual => "<=",
        CompareOp::Greater => ">",
        CompareOp::GreaterEqual => ">=",
    }
}

impl Walk<'_, '_> {
    /// Writes one statement, and the loans its writable arguments take.
    pub(super) fn statement(&mut self, statement: &Statement) -> Emit<()> {
        self.with_loans(|walk| walk.statement_body(statement))
    }

    fn statement_body(&mut self, statement: &Statement) -> Emit<()> {
        match statement {
            Statement::SetDiagnosticSite { span } => {
                if self.function.owns_diagnostic_frame() {
                    let site = self.context.site(*span);
                    self.set_site(site);
                }
            }
            Statement::ControlFlowPlan(_) | Statement::MatchResultPlan { .. } => {}
            statement if self.context.releases(self.function, statement) => {}
            Statement::AssignLocal { target, value } if self.fields.contains_key(target) => {
                self.assign_held(*target, value)?
            }
            Statement::AssignLocal { target, value } => {
                // A borrow local binds a PHP reference to the place it
                // borrows. Any other value it takes rebinds it to a slot of
                // its own.
                if self.reference_locals.contains(target) {
                    let place = match self.place(value)? {
                        Some(place) => place,
                        None => format!("__doria_value_slot({})", self.rvalue(value)?),
                    };
                    let target = self.local(*target)?;
                    self.line(&format!("{target} = &{place};"));
                    return Ok(());
                }
                let replaces = self.function.is_writable_borrowed_place(*target)
                    && self
                        .function
                        .locals
                        .get(target.0)
                        .is_some_and(|local| self.context.has_cleanup(&local.ty));
                let value = self.rvalue(value)?;
                let target = self.local(*target)?;
                if replaces {
                    // Replacing a borrowed place drops the value it held,
                    // as MIR's write through the borrow does.
                    let stored = self.temporary("stored");
                    let previous = self.temporary("previous");
                    self.line(&format!("${stored} = {value};"));
                    self.line(&format!("${previous} = {target};"));
                    self.line(&format!("{target} = ${stored};"));
                    self.line(&format!(
                        "if (${previous} !== ${stored}) {{ __doria_drop_value(${previous}); }}"
                    ));
                    return Ok(());
                }
                self.line(&format!("{target} = {value};"));
            }
            Statement::CallVoid { function, .. } if self.context.calls_nothing(*function) => {}
            Statement::CallVoid {
                function,
                args,
                span,
            }
            | Statement::CallBorrowed {
                function,
                args,
                span,
            } => {
                let call = self.discarded_call(*function, args, *span)?;
                self.line(&format!("{call};"));
            }
            Statement::AssignProperty {
                kind: mir::PropertyWriteKind::Initialize,
                property,
                ..
            } if self.context.declares_default(self.function, *property) => {
                // The property's declaration gives it this value.
            }
            Statement::AssignProperty {
                object,
                property,
                value,
                kind,
                ..
            } => {
                let place = self.property(*object, *property)?;
                let value = self.rvalue(value)?;
                let replaces = !matches!(kind, mir::PropertyWriteKind::Initialize)
                    && self.context.has_cleanup(&self.property_type(*property)?);
                if replaces {
                    // The property's previous value is dropped once the new
                    // value is stored, as MIR's replacing write does.
                    let stored = self.temporary("stored");
                    let previous = self.temporary("previous");
                    self.line(&format!("${stored} = {value};"));
                    self.line(&format!("${previous} = {place} ?? null;"));
                    self.line(&format!("{place} = ${stored};"));
                    self.line(&format!("__doria_drop_value(${previous});"));
                } else {
                    self.line(&format!("{place} = {value};"));
                }
            }
            Statement::TakeProperty {
                target,
                object,
                property,
            } => {
                let place = self.property(*object, *property)?;
                let target_name = self.local(*target)?;
                self.line(&format!("{target_name} = {place};"));
                // The property no longer holds the value, so the object's
                // cleanup does not drop it.
                let moved = self
                    .function
                    .locals
                    .get(target.0)
                    .is_some_and(|local| self.context.has_cleanup(&local.ty));
                if moved {
                    self.line(&format!("unset({place});"));
                }
            }
            Statement::EnsureErrorOrigin { error, origin } => {
                let Some(origin) = self.context.program.error_origins.get(origin.0) else {
                    return malformed("an Error origin is missing");
                };
                let site = self.context.site(origin.span);
                let error = self.local(*error)?;
                self.line(&format!(
                    "{error}->__doriaEnsureErrorOrigin({site}, {});",
                    emit_php_string_literal(&origin.callable)
                ));
            }
            Statement::ExtractErrorObject { target, error, .. } => {
                // An Error local holds the error object itself.
                let error = self.local(*error)?;
                let target = self.local(*target)?;
                self.line(&format!("{target} = {error};"));
            }
            Statement::EchoStringLiteral(text) => {
                self.line(&format!(
                    "__doria_write_stdout({}, 0, 0, {});",
                    emit_php_string_literal(text),
                    self.callable
                ));
            }
            Statement::EchoString(value) => {
                let value = self.string(value)?;
                self.line(&format!(
                    "__doria_write_stdout({value}, 0, 0, {});",
                    self.callable
                ));
            }
            Statement::WriteStderr(value) => {
                let value = self.string(value)?;
                self.line(&format!(
                    "__doria_write_stderr({value}, 0, 0, {});",
                    self.callable
                ));
            }
            Statement::DropClass {
                local,
                class,
                runs_destructor,
            } => {
                let local = self.local(*local)?;
                if *runs_destructor {
                    // The object's class, which can derive from `class`,
                    // runs its own cleanup.
                    self.line(&format!("__doria_drop_value({local});"));
                } else if self.context.owns_cleanup(*class) {
                    self.line(&format!("{local}->__doriaReleaseTaken();"));
                }
            }
            Statement::CleanupConstructorPhase { object, class } => {
                if self.function.params.first() != Some(object)
                    || self.function.receiver_mode.is_none()
                {
                    return malformed(
                        "constructor cleanup names an object other than the receiver",
                    );
                }
                for line in self.context.phase_cleanup(*class)? {
                    self.line(&line);
                }
            }
            Statement::AssignStatic { target, value } => {
                let place = self.context.static_property(*target)?;
                let value = self.rvalue(value)?;
                self.line(&format!("{place} = {value};"));
            }
            Statement::BindPayloadEnumFields {
                source,
                ty,
                case,
                mode,
                targets,
                ..
            } => self.bind_payload_fields(*source, *ty, *case, *mode, targets)?,
            Statement::CallNullSafe {
                object,
                function,
                args,
                span,
            } => {
                let call = self.null_safe_call(object, *function, args, *span)?;
                self.line(&format!("{call};"));
            }
            Statement::Printf(format) => {
                let arguments = self.format(format)?;
                self.line(&format!(
                    "__doria_printf(0, 0, {}, {});",
                    self.callable,
                    arguments.join(", ")
                ));
            }
            Statement::AssignLocalGroup { targets, value } => {
                // PHP assigns right to left from one evaluation of the value.
                let mut line = String::new();
                for target in targets {
                    line.push_str(&self.local(*target)?);
                    line.push_str(" = ");
                }
                line.push_str(&self.rvalue(value)?);
                line.push(';');
                self.line(&line);
            }
            Statement::CoreCollection { .. }
            | Statement::AdvanceCollectionIterator { .. }
            | Statement::CollectionAdd { .. }
            | Statement::CollectionSet { .. }
            | Statement::AssignCollectionIndex { .. }
            | Statement::CollectionClear { .. }
            | Statement::DropCollection { .. } => self.collection_statement(statement)?,
            Statement::CompletePendingRequest {
                request, outcome, ..
            } => {
                let line = self.complete_pending_request(*request, *outcome)?;
                self.line(&line);
            }
            Statement::AssignRegionIndex { .. } | Statement::CopyWithinByteRegion { .. } => {
                self.region_statement(statement)?
            }
            Statement::BindClosureEnvironment {
                environment,
                bindings,
            } => self.bind_closure_environment(*environment, bindings)?,
            Statement::DropFunction { local, .. } => {
                let local = self.local(*local)?;
                self.line(&format!("__doria_drop_value({local});"));
            }
            Statement::DropSharedReference { local, .. }
            | Statement::DropWeakReference { local, .. }
            | Statement::DropWritableSharedReference { local, .. }
            | Statement::DropWritableWeakReference { local, .. }
            | Statement::DropSharedReferenceAccess { local, .. } => self.drop_handle(*local)?,
            Statement::DropPayloadEnum { local, .. } => self.drop_payload_enum(*local)?,
            Statement::DropInlineValue { local, ty, .. } => self.drop_inline_value(*local, *ty)?,
            Statement::Pointer {
                target,
                operation,
                span,
            } => self.host_pointer(*target, operation, *span)?,
            Statement::ForeignField {
                aggregate,
                offset,
                access,
                span,
            } => self.foreign_field(aggregate, *offset, access, *span)?,
            // A foreign call runs only in unsafe code, which the native
            // companion library runs, and only companion entries exchange
            // slot records with the host.
            Statement::ForeignCall { .. }
            | Statement::HostRecord { .. }
            | Statement::RegionSlot { .. }
            | Statement::CallHost { .. } => {
                return malformed("code PHP runs calls C or exchanges slot records")
            }
            Statement::DropError { local } => {
                let local = self.local(*local)?;
                self.line(&format!("__doria_drop_value({local});"));
            }
            Statement::DropMixed { local } => {
                let local = self.local(*local)?;
                self.line(&format!("__doria_drop_value({local});"));
            }
            Statement::DropString { .. } | Statement::EndBorrow { .. } => {}
        }
        Ok(())
    }

    fn property_type(&self, property: crate::class_layout::PropertyId) -> Emit<mir::Type> {
        match self
            .context
            .class(property.class)?
            .properties
            .get(property.index)
        {
            Some(definition) => Ok(definition.ty),
            None => malformed("MIR names a missing property"),
        }
    }

    pub(super) fn property(
        &self,
        object: mir::LocalId,
        property: crate::class_layout::PropertyId,
    ) -> Emit<String> {
        let object_name = self.local(object)?;
        let class = self.context.class(property.class)?;
        let Some(definition) = class.properties.get(property.index) else {
            return malformed("MIR names a missing property");
        };
        Ok(format!("{object_name}->{}", definition.name))
    }

    /// A property read as an operand. A read that transfers the value moves
    /// it out of the property when dropping it runs Doria code, so the
    /// object's own cleanup then finds nothing there.
    fn property_take(
        &self,
        object: mir::LocalId,
        property: crate::class_layout::PropertyId,
        transfer: bool,
    ) -> Emit<String> {
        if !transfer || self.context.destructor_free_program() {
            return self.property(object, property);
        }
        let object_name = self.local(object)?;
        let class = self.context.class(property.class)?;
        let Some(definition) = class.properties.get(property.index) else {
            return malformed("MIR names a missing property");
        };
        Ok(format!(
            "__doria_take_property({object_name}, {})",
            emit_php_string_literal(&definition.name)
        ))
    }

    pub(super) fn rvalue(&mut self, value: &Rvalue) -> Emit<String> {
        match value {
            Rvalue::Value(value) => self.value(value),
            Rvalue::String(value) => self.string(value),
            Rvalue::NullableScalar(value) => self.nullable_scalar(value),
            Rvalue::NullableString(value) => self.nullable_string(value),
            Rvalue::Class(value) => self.class_value(value),
            Rvalue::NullableClass(value) => self.nullable_class(value),
            Rvalue::Interface(value) => self.interface(&value.value),
            Rvalue::NullableInterface(value) => self.nullable_interface(&value.value),
            Rvalue::Mixed(value) => self.mixed(value),
            Rvalue::NullableMixed(value) => self.nullable_mixed(value),
            Rvalue::Region(value) => self.byte_region(value),
            Rvalue::NullableRegion(value) => self.nullable_region(value),
            Rvalue::Collection(value) => self.collection(value),
            Rvalue::NullableCollection(value) => self.nullable_collection(value),
            Rvalue::PayloadEnum(value) => self.payload_enum(value),
            Rvalue::NullablePayloadEnum(value) => self.nullable_payload_enum(value),
            Rvalue::Function(value) => self.function_value(value),
            Rvalue::NullableFunction(value) => self.nullable_function(value),
            Rvalue::ForeignAggregate(value) => self.foreign_aggregate(value),
            Rvalue::NullableForeignAggregate(value) => self.nullable_foreign_aggregate(value),
            Rvalue::SharedReference(value) => self.shared_reference(value),
            Rvalue::WeakReference(value) => self.weak_reference(value),
            Rvalue::NullableSharedReference(value) => self.nullable_shared_reference(value),
            Rvalue::NullableWeakReference(value) => self.nullable_weak_reference(value),
            Rvalue::WritableSharedReference(value) => self.writable_shared_reference(value),
            Rvalue::WritableWeakReference(value) => self.writable_weak_reference(value),
            Rvalue::NullableWritableSharedReference(value) => {
                self.nullable_writable_shared_reference(value)
            }
            Rvalue::NullableWritableWeakReference(value) => {
                self.nullable_writable_weak_reference(value)
            }
            Rvalue::SharedReferenceAccess(value) => self.shared_access(value),
            Rvalue::NullableSharedReferenceAccess(value) => self.nullable_shared_access(value),
        }
    }

    pub(super) fn value(&mut self, value: &ValueExpression) -> Emit<String> {
        match value {
            ValueExpression::Integer(value) => self.integer(value),
            ValueExpression::Float(value) => self.float(value),
            ValueExpression::Bool(value) => self.bool(value),
            ValueExpression::Enum(value) => self.enumeration(value),
            ValueExpression::Inline(value) => self.inline_value(value),
        }
    }

    pub(super) fn operand(&mut self, operand: &Operand) -> Emit<String> {
        match operand {
            Operand::Scalar(value) => self.scalar(*value),
            Operand::Constant { constant, .. } => self.context.constant(*constant),
            Operand::Local(local) | Operand::NullablePayload(local) => self.local(*local),
            Operand::Property { object, property } => self.property(*object, *property),
            Operand::Static(id) => self.context.static_property(*id),
            Operand::RegionLength(region) => self.region_length(*region),
            Operand::RegionIndex {
                region,
                index,
                index_span,
            } => self.region_index(*region, index, *index_span),
            Operand::CollectionLength(collection) => self.collection_length(*collection),
            Operand::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove,
            } => self.element(*collection, index, *positional, *remove, *index_span),
            Operand::CollectionKeyAt {
                collection, offset, ..
            } => self.key_at(*collection, offset),
            Operand::CollectionIteratorPosition { receiver, .. } => {
                Ok(format!("{}->position", self.local(*receiver)?))
            }
            Operand::MixedPayload { mixed, .. } => self.mixed_payload(*mixed, false),
            Operand::StringIntrinsic(call) => self.string_intrinsic(call),
        }
    }

    fn scalar(&self, value: ScalarValue) -> Emit<String> {
        match value {
            ScalarValue::Integer(value) => Ok(integer_literal(value)),
            ScalarValue::Float(value) => Ok(float_literal(value)),
            ScalarValue::Bool(value) => Ok(if value { "true" } else { "false" }.into()),
            ScalarValue::Enum(value) => self.context.names.enum_case(value),
            ScalarValue::Inline(value) => super::inline::constant(self.context, value),
        }
    }

    fn enumeration(&mut self, value: &mir::EnumExpression) -> Emit<String> {
        match value {
            mir::EnumExpression::Use { operand, .. } => self.operand(operand),
            mir::EnumExpression::Case(value) => self.context.names.enum_case(*value),
            mir::EnumExpression::Call {
                function,
                args,
                span,
                ..
            } => self.call(*function, args, *span),
            mir::EnumExpression::Coalesce { left, right, .. } => {
                let left = self.nullable_scalar(left)?;
                let right = self.enumeration(right)?;
                Ok(format!("({left} ?? {right})"))
            }
        }
    }

    pub(super) fn integer(&mut self, value: &IntegerExpression) -> Emit<String> {
        match value {
            IntegerExpression::Use { operand, .. } => self.operand(operand),
            IntegerExpression::Unary {
                ty,
                op,
                operand,
                span,
            } => {
                let operand = self.integer(operand)?;
                let op = match op {
                    IntegerUnaryOp::Negate => "neg",
                    IntegerUnaryOp::BitwiseNot => "~",
                };
                Ok(format!(
                    "__doria_integer_operation(\"{op}\", {operand}, 0, {}, {}, {}, {}, {})",
                    ty.bit_width(),
                    ty.is_signed(),
                    self.location(*span, span.start),
                    self.location(*span, span.end),
                    self.callable
                ))
            }
            IntegerExpression::Binary {
                ty,
                op,
                left,
                right,
                span,
                right_span,
            } => {
                let left = self.integer(left)?;
                let right = self.integer(right)?;
                Ok(format!(
                    "__doria_integer_operation(\"{}\", {left}, {right}, {}, {}, {}, {}, {}, {}, {})",
                    integer_operator(*op),
                    ty.bit_width(),
                    ty.is_signed(),
                    self.location(*span, span.start),
                    self.location(*span, span.end),
                    self.callable,
                    self.location(*right_span, right_span.start),
                    self.location(*right_span, right_span.end),
                ))
            }
            IntegerExpression::Convert {
                ty,
                value,
                span,
                value_span,
                boundary,
            } => {
                let source = value.ty();
                let value = self.integer(value)?;
                // A PHP integer already holds every value of a narrower type
                // the target contains, so a widening keeps the value.
                let widens = if source.is_signed() == ty.is_signed() {
                    ty.bit_width() >= source.bit_width()
                } else {
                    !source.is_signed() && ty.bit_width() > source.bit_width()
                };
                if widens {
                    return Ok(value);
                }
                // A conversion to a C boundary type that does not fit this
                // target panics with P1701 (Decision 0148 section 5).
                let code = if boundary.is_some() {
                    format!(
                        ", {}",
                        emit_php_string_literal(crate::foreign::BOUNDARY_CONVERSION_PANIC_CODE)
                    )
                } else {
                    String::new()
                };
                Ok(format!(
                    "__doria_integer_convert({value}, {}, {}, {}, {}, {}, {}, {}, {}, {}{code})",
                    source.bit_width(),
                    source.is_signed(),
                    ty.bit_width(),
                    ty.is_signed(),
                    self.location(*span, span.start),
                    self.location(*span, span.end),
                    self.location(*value_span, value_span.start),
                    self.location(*value_span, value_span.end),
                    self.callable
                ))
            }
            IntegerExpression::FloatToInt {
                value,
                span,
                value_span,
            } => {
                let value = self.float(value)?;
                Ok(format!(
                    "__doria_float_to_int({value}, {}, {}, {}, {}, {})",
                    self.location(*span, span.start),
                    self.location(*span, span.end),
                    self.location(*value_span, value_span.start),
                    self.location(*value_span, value_span.end),
                    self.callable
                ))
            }
            IntegerExpression::Call {
                function,
                args,
                span,
                ..
            } => self.call(*function, args, *span),
            IntegerExpression::Coalesce { left, right, .. } => {
                let left = self.nullable_scalar(left)?;
                let right = self.integer(right)?;
                Ok(format!("({left} ?? {right})"))
            }
            IntegerExpression::EnumBacking { value, .. } => {
                let value = self.enumeration(value)?;
                Ok(format!("{value}->value"))
            }
            IntegerExpression::InlineWord(value) => self.inline_word(value),
            // A capturing foreign call runs only in unsafe code, which the
            // companion runs; the shared runtime it links stores the code.
            IntegerExpression::LastSystemCode => {
                Ok(if self.context.program.companion.regions.is_empty() {
                    "0".into()
                } else {
                    "__DoriaNativeIo::get()->dr_v1_last_system_code()".into()
                })
            }
            IntegerExpression::CopyRegion {
                destination,
                source,
                span,
            } => {
                if self.prefers_fields(destination) || self.prefers_fields(source) {
                    return self.copy_region_fields(destination, source);
                }
                self.copy_region(destination, source, *span)
            }
            IntegerExpression::Terminal { call, .. } => self.terminal(*call),
        }
    }

    /// One call into the terminal layer, which PHP output reaches through
    /// the same native runtime as every other target.
    fn terminal(&mut self, call: mir::TerminalCall) -> Emit<String> {
        match call {
            mir::TerminalCall::Operate {
                operation,
                first,
                second,
                text,
            } => {
                let text = self.local(text)?;
                Ok(format!(
                    "__doria_terminal_runtime()->dr_v1_host_terminal_operate({}, {}, {}, {text}, strlen({text}))",
                    self.local(operation)?,
                    self.local(first)?,
                    self.local(second)?,
                ))
            }
            mir::TerminalCall::AwaitEvent {
                generation,
                wait,
                cancellation,
            } => {
                let Some(mir::Type::PayloadEnum(ty)) =
                    self.function.locals.get(wait.0).map(|local| local.ty)
                else {
                    return malformed("a terminal wait is not an enum value");
                };
                let Some(definition) = self.context.program.enums.get(ty.id.0) else {
                    return malformed(format!("MIR names missing enum#{}", ty.id.0));
                };
                let case = |name: &str| -> Emit<usize> {
                    match definition.cases.iter().position(|case| case.name == name) {
                        Some(index) => Ok(index),
                        None => malformed(format!("a terminal wait has no case {name}")),
                    }
                };
                let (immediate, after, until) = (case("Immediate")?, case("For")?, case("Until")?);
                let wait = self.local(wait)?;
                // The runtime's wait kinds: 0 immediate, 1 indefinite, 2 a
                // duration, 3 a deadline.
                Ok(format!(
                    "__doria_terminal_await_event({}, match (true) {{ {wait}->__doriaMatchesCase({immediate}) => 0, {wait}->__doriaMatchesCase({after}) => 2, {wait}->__doriaMatchesCase({until}) => 3, default => 1 }}, {wait}->__doriaMatchesCase({after}) || {wait}->__doriaMatchesCase({until}) ? {wait}->__doriaPayloadAt(0) : null, {})",
                    self.local(generation)?,
                    self.local(cancellation)?,
                ))
            }
        }
    }

    fn float(&mut self, value: &FloatExpression) -> Emit<String> {
        match value {
            FloatExpression::Use { operand, .. } => self.operand(operand),
            FloatExpression::Negate { operand, .. } => {
                let operand = self.float(operand)?;
                Ok(format!("(-{operand})"))
            }
            FloatExpression::Binary {
                ty,
                op,
                left,
                right,
            } => {
                let left = self.float(left)?;
                let right = self.float(right)?;
                let op = match op {
                    FloatBinaryOp::Add => "+",
                    FloatBinaryOp::Subtract => "-",
                    FloatBinaryOp::Multiply => "*",
                    FloatBinaryOp::Divide => "/",
                };
                Ok(match ty {
                    // PHP's float is binary64: its operators and `fdiv` are
                    // the IEEE operations.
                    FloatType::Float64 if op == "/" => format!("fdiv({left}, {right})"),
                    FloatType::Float64 => format!("({left} {op} {right})"),
                    FloatType::Float32 => {
                        format!("__doria_float32_operation(\"{op}\", {left}, {right})")
                    }
                })
            }
            FloatExpression::IntToFloat { value } => {
                // MIR validation admits only the canonical `int`.
                if value.ty() != IntegerType::Int64 {
                    return malformed("Int::toFloat converts a value other than `int`");
                }
                let value = self.integer(value)?;
                Ok(format!("(float) {value}"))
            }
            FloatExpression::Call {
                function,
                args,
                span,
                ..
            } => self.call(*function, args, *span),
            FloatExpression::Coalesce { left, right, .. } => {
                let left = self.nullable_scalar(left)?;
                let right = self.float(right)?;
                Ok(format!("({left} ?? {right})"))
            }
        }
    }

    pub(super) fn bool(&mut self, value: &BoolExpression) -> Emit<String> {
        match value {
            BoolExpression::Use { operand } => self.operand(operand),
            BoolExpression::Compare { op, left, right } => {
                let ty = left.ty();
                let left = self.value(left)?;
                let right = self.value(right)?;
                let ordering = !matches!(op, CompareOp::Equal | CompareOp::NotEqual);
                match ty {
                    ScalarType::Integer(IntegerType::UInt64) if ordering => Ok(format!(
                        "(({left}) ^ PHP_INT_MIN) {} (({right}) ^ PHP_INT_MIN)",
                        comparison(*op)
                    )),
                    // PHP orders `false` before `true`, as Doria does.
                    ScalarType::Integer(_) | ScalarType::Float(_) | ScalarType::Bool => {
                        Ok(match ordering_helper(*op) {
                            Some(helper) => format!("{helper}({left}, {right})"),
                            None => format!("{left} {} {right}", comparison(*op)),
                        })
                    }
                    ScalarType::Enum(_) if !ordering => {
                        Ok(format!("{left} {} {right}", comparison(*op)))
                    }
                    ScalarType::Inline(crate::inline_value::InlineValueType::Pointer)
                        if !ordering =>
                    {
                        Ok(format!("{left} {} {right}", comparison(*op)))
                    }
                    ScalarType::Inline(_) if !ordering => {
                        let negate = if *op == CompareOp::NotEqual { "!" } else { "" };
                        Ok(format!("{negate}__doria_equal({left}, {right})"))
                    }
                    // MIR validation admits only equality of these.
                    ScalarType::Enum(_) | ScalarType::Inline(_) => {
                        malformed("an enum case or inline value is ordered")
                    }
                }
            }
            BoolExpression::StringCompare { op, left, right } => {
                let left = self.string(left)?;
                let right = self.string(right)?;
                Ok(match ordering_helper(*op) {
                    Some(helper) => format!("{helper}({left}, {right})"),
                    None => format!("{left} {} {right}", comparison(*op)),
                })
            }
            BoolExpression::NullableStringCompare { op, left, right } => {
                if !matches!(op, CompareOp::Equal | CompareOp::NotEqual) {
                    return malformed("nullable strings compare only for equality");
                }
                let left = self.nullable_string(left)?;
                let right = self.nullable_string(right)?;
                Ok(format!("{left} {} {right}", comparison(*op)))
            }
            BoolExpression::ClassIdentityCompare {
                op, left, right, ..
            } => {
                let left = self.local(*left)?;
                let right = self.local(*right)?;
                Ok(format!("{left} {} {right}", comparison(*op)))
            }
            BoolExpression::NullableScalarIsPresent(value) => {
                let value = self.nullable_scalar(value)?;
                Ok(format!("{value} !== null"))
            }
            BoolExpression::NullableClassIsPresent(value) => {
                let value = self.nullable_class(value)?;
                Ok(format!("{value} !== null"))
            }
            BoolExpression::ClassIs { value, target } => {
                let value = self.nullable_class(value)?;
                let class = self.context.names.class_symbol(*target)?;
                Ok(format!("{value} instanceof {class}"))
            }
            BoolExpression::NominalIs { local, target } => {
                let symbol = match target {
                    mir::Type::Class(id) | mir::Type::NullableClass(id) => {
                        self.context.names.class_symbol(*id)?
                    }
                    mir::Type::Interface(id) | mir::Type::NullableInterface(id) => {
                        self.context.names.interface_specialization_symbol(*id)?
                    }
                    // MIR validation admits class and interface targets only.
                    _ => return malformed("a type test names a target that is not nominal"),
                };
                let mixed = matches!(
                    self.function.locals.get(local.0).map(|local| local.ty),
                    Some(mir::Type::Mixed | mir::Type::NullableMixed)
                );
                let local = self.local(*local)?;
                Ok(if mixed {
                    // A mixed value answers for the object it holds.
                    format!("__doria_mixed_holds({local}, {symbol}::class)")
                } else {
                    format!("{local} instanceof {symbol}")
                })
            }
            BoolExpression::Not(value) => {
                let value = self.bool(value)?;
                Ok(format!("!({value})"))
            }
            BoolExpression::Binary { op, left, right } => {
                let left = self.bool(left)?;
                let right = self.bool(right)?;
                Ok(match op {
                    BoolBinaryOp::And => format!("(({left}) && ({right}))"),
                    BoolBinaryOp::Or => format!("(({left}) || ({right}))"),
                    // Two `bool` values differ exactly when one is true.
                    BoolBinaryOp::Xor => format!("(({left}) !== ({right}))"),
                })
            }
            BoolExpression::Call {
                function,
                args,
                span,
                ..
            } => self.call(*function, args, *span),
            BoolExpression::Coalesce { left, right } => {
                let left = self.nullable_scalar(left)?;
                let right = self.bool(right)?;
                Ok(format!("({left} ?? {right})"))
            }
            BoolExpression::NullableErrorIsPresent(value) => {
                let value = self.nullable_interface(&value.value)?;
                Ok(format!("({value} !== null)"))
            }
            BoolExpression::CancellationRequested { source } => {
                let source = self.local(*source)?;
                Ok(format!("{source}->__doriaCancellationRequested()"))
            }
            BoolExpression::CollectionHas {
                collection,
                value,
                op,
            } => self.collection_has(*collection, value, *op),
            BoolExpression::CollectionIsEmpty { collection } => {
                Ok(format!("{} === 0", self.collection_length(*collection)?))
            }
            BoolExpression::NullableCollectionIsPresent(value) => {
                let value = self.nullable_collection(value)?;
                Ok(format!("({value} !== null)"))
            }
            BoolExpression::CollectionEqual { left, right } => {
                let left = self.local(*left)?;
                let right = self.local(*right)?;
                Ok(format!("__doria_equal({left}, {right})"))
            }
            BoolExpression::NullableByteRegionIsPresent(value) => {
                if self.nullable_region_prefers(value) {
                    // A value is absent when its first field is null.
                    let fields = self.nullable_region_fields(value, None)?;
                    let fields = self.stable(fields);
                    return Ok(format!("{} !== null", fields[0]));
                }
                let value = self.nullable_region(value)?;
                Ok(format!("{value} !== null"))
            }
            BoolExpression::NullableSharedReferenceIsPresent(value) => {
                let value = self.nullable_shared_reference(value)?;
                Ok(format!("{value} !== null"))
            }
            BoolExpression::NullableWeakReferenceIsPresent(value) => {
                let value = self.nullable_weak_reference(value)?;
                Ok(format!("{value} !== null"))
            }
            BoolExpression::NullableWritableSharedReferenceIsPresent(value) => {
                let value = self.nullable_writable_shared_reference(value)?;
                Ok(format!("{value} !== null"))
            }
            BoolExpression::NullableWritableWeakReferenceIsPresent(value) => {
                let value = self.nullable_writable_weak_reference(value)?;
                Ok(format!("{value} !== null"))
            }
            BoolExpression::NullableSharedReferenceAccessIsPresent(value) => {
                let value = self.nullable_shared_access(value)?;
                Ok(format!("{value} !== null"))
            }
            BoolExpression::NullableMixedIsPresent(_) | BoolExpression::MixedIs { .. } => {
                self.mixed_bool(value)
            }
            BoolExpression::PayloadEnumCompare { .. }
            | BoolExpression::PayloadEnumIsCase { .. }
            | BoolExpression::NullablePayloadEnumCompare { .. }
            | BoolExpression::NullablePayloadEnumIsPresent(_) => self.payload_enum_bool(value),
            BoolExpression::NullableForeignAggregateIsPresent(value) => {
                let value = self.nullable_foreign_aggregate(value)?;
                Ok(format!("{value} !== null"))
            }
            BoolExpression::NullableFunctionIsPresent(value) => {
                let value = self.nullable_function(value)?;
                Ok(format!("({value} !== null)"))
            }
        }
    }

    pub(super) fn string(&mut self, value: &StringExpression) -> Emit<String> {
        match value {
            StringExpression::Literal(text) => Ok(emit_php_string_literal(text)),
            StringExpression::Constant { constant, .. } => self.context.constant(*constant),
            StringExpression::Local(local)
            | StringExpression::NullableLocalAssumeNonNull(local) => self.local(*local),
            StringExpression::Property { object, property } => self.property(*object, *property),
            StringExpression::ErrorMessage(error) => {
                let error = self.interface(error)?;
                Ok(format!("{error}->message"))
            }
            StringExpression::Concat(parts) => {
                let parts = parts
                    .iter()
                    .map(|part| self.string(part))
                    .collect::<Emit<Vec<_>>>()?;
                Ok(format!("({})", parts.join(" . ")))
            }
            StringExpression::Display(value) => self.display(value),
            StringExpression::Call {
                function,
                args,
                span,
                ..
            } => self.call(*function, args, *span),
            StringExpression::Coalesce { left, right } => {
                let left = self.nullable_string(left)?;
                let right = self.string(right)?;
                Ok(format!("({left} ?? {right})"))
            }
            StringExpression::EnumBacking { value, .. } => {
                let value = self.enumeration(value)?;
                Ok(format!("{value}->value"))
            }
            StringExpression::Static(id) => self.context.static_property(*id),
            StringExpression::Format(format) => {
                let arguments = self.format(format)?;
                Ok(format!("__doria_sprintf({})", arguments.join(", ")))
            }
            StringExpression::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove,
            } => self.element(*collection, index, *positional, *remove, *index_span),
            StringExpression::CollectionKeyAt {
                collection, offset, ..
            } => self.key_at(*collection, offset),
            StringExpression::MixedPayload(mixed) => self.mixed_payload(*mixed, false),
            StringExpression::Intrinsic(call) => self.string_intrinsic(call),
        }
    }

    /// A compiler-known string operation. The Unicode operations run over
    /// the tables generated from the native runtime's Unicode data
    /// (`codegen_php::unicode`); the hash a Hashable contract reads is
    /// FNV-1a over the UTF-8 bytes, as native output computes it, and
    /// `String::fromBytes` validates through the byte runtime.
    pub(super) fn string_intrinsic(&mut self, call: &mir::StringIntrinsicCall) -> Emit<String> {
        use mir::StringIntrinsicKind as Kind;
        if let Some(text) = self.unicode_operation(call)? {
            self.context.uses_unicode.set(true);
            return Ok(text);
        }
        if call.kind == Kind::AssertionDifference {
            self.context.uses_unicode.set(true);
        }
        match (call.kind, call.args.as_slice()) {
            (mir::StringIntrinsicKind::Hash, [text]) => {
                Ok(format!("__doria_string_hash({})", self.rvalue(text)?))
            }
            // The bytes as text when they are valid UTF-8, else null.
            (mir::StringIntrinsicKind::FromBytes, [bytes]) => {
                Ok(format!("{}->__doriaUtf8String()", self.rvalue(bytes)?))
            }
            (mir::StringIntrinsicKind::TextAt, [bytes, start, length]) => Ok(format!(
                "{}->__doriaUtf8String({}, {})",
                self.rvalue(bytes)?,
                self.rvalue(start)?,
                self.rvalue(length)?
            )),
            (mir::StringIntrinsicKind::LineEnd, [bytes, start, end]) => Ok(format!(
                "{}->__doriaLineEnd({}, {})",
                self.rvalue(bytes)?,
                self.rvalue(start)?,
                self.rvalue(end)?
            )),
            // A test assertion's failure text (`from_mir::assertions`).
            (kind, args) => {
                let function = match kind {
                    mir::StringIntrinsicKind::AssertionQuote => "__doria_assertion_quote",
                    mir::StringIntrinsicKind::AssertionDifference => "__doria_assertion_difference",
                    mir::StringIntrinsicKind::AssertionBytesDifference => {
                        "__doria_assertion_bytes_difference"
                    }
                    mir::StringIntrinsicKind::AssertionCountDifference => {
                        "__doria_assertion_count_difference"
                    }
                    mir::StringIntrinsicKind::AssertionErrorPresentation => {
                        "__doria_assertion_error_presentation"
                    }
                    mir::StringIntrinsicKind::AssertionCollectionPresentation => {
                        "__doria_assertion_collection_presentation"
                    }
                    _ => return malformed("a string intrinsic has another number of arguments"),
                };
                let mut written = args
                    .iter()
                    .map(|arg| self.rvalue(arg))
                    .collect::<Emit<Vec<_>>>()?;
                // PHP presents a collection from its value and Doria type
                // (the other arguments describe it to the native
                // runtime). A dictionary keyed by enum cases keys its PHP
                // array by case name; the presentation reads each case
                // back.
                if kind == mir::StringIntrinsicKind::AssertionCollectionPresentation {
                    written.truncate(2);
                    if let Some(mir::Type::Collection(id) | mir::Type::NullableCollection(id)) =
                        args.first().map(Rvalue::ty)
                    {
                        let collection = self.context.collection_type(id)?;
                        if let Some(enumeration) = self.key_enum(collection)? {
                            written.push(format!("{enumeration}::class"));
                        }
                    }
                }
                Ok(format!("{function}({})", written.join(", ")))
            }
        }
    }

    /// A Unicode `String` operation as PHP, `None` for the other string
    /// intrinsics.
    fn unicode_operation(&mut self, call: &mir::StringIntrinsicCall) -> Emit<Option<String>> {
        use mir::StringIntrinsicKind as Kind;
        let unicode = |method: &str, arguments: &[&dyn std::fmt::Display]| {
            let arguments = arguments
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>();
            format!("__DoriaUnicode::{method}({})", arguments.join(", "))
        };
        if matches!(
            call.kind,
            Kind::Hash
                | Kind::FromBytes
                | Kind::TextAt
                | Kind::LineEnd
                | Kind::AssertionQuote
                | Kind::AssertionDifference
                | Kind::AssertionBytesDifference
                | Kind::AssertionCountDifference
                | Kind::AssertionErrorPresentation
                | Kind::AssertionCollectionPresentation
        ) {
            return Ok(None);
        }
        let args = call
            .args
            .iter()
            .map(|arg| self.rvalue(arg))
            .collect::<Emit<Vec<_>>>()?;
        let span = call.span;
        let operation = format!(
            "{}, {}",
            self.location(span, span.start),
            self.location(span, span.end)
        );
        // A panic points at the argument it is about, as native output's
        // does, or at the operation when MIR records no argument span.
        let argument = |walk: &Self, index: usize| -> Emit<String> {
            let argument = call.argument_spans.get(index).copied().unwrap_or(span);
            Ok(format!(
                "{}, {}",
                walk.location(argument, argument.start),
                walk.location(argument, argument.end)
            ))
        };
        let text = match (call.kind, args.as_slice()) {
            (Kind::GraphemeLength, [text]) => unicode("count", &[text]),
            (Kind::DisplayWidth, [text]) => unicode("displayWidth", &[text]),
            (Kind::GraphemeBoundaryAfter, [text, offset]) => {
                unicode("boundaryAfter", &[text, offset])
            }
            (Kind::TextBetween, [text, start, end]) => unicode("between", &[text, start, end]),
            (Kind::ByteLength, [text]) => format!("strlen({text})"),
            (Kind::IsEmpty, [text]) => format!("({text} === \"\")"),
            (Kind::ToBytes, [text]) => format!(
                "__DoriaBytes::__doriaFromText({text}, {operation}, {})",
                self.callable
            ),
            (Kind::Trim | Kind::TrimStart | Kind::TrimEnd, [text]) => {
                let mode = match call.kind {
                    Kind::Trim => "0",
                    Kind::TrimStart => "1",
                    _ => "2",
                };
                unicode("trim", &[text, &mode])
            }
            (Kind::Lower | Kind::Upper, [text]) => {
                let mapping = if call.kind == Kind::Lower { "0" } else { "1" };
                unicode("mapCase", &[text, &mapping])
            }
            (Kind::LowerFirst | Kind::UpperFirst, [text]) => {
                let mapping = if call.kind == Kind::LowerFirst {
                    "0"
                } else {
                    "1"
                };
                unicode("mapFirstCase", &[text, &mapping])
            }
            (Kind::Contains, [text, needle]) => unicode("contains", &[text, needle]),
            (Kind::StartsWith, [text, needle]) => unicode("startsWith", &[text, needle]),
            (Kind::EndsWith, [text, needle]) => unicode("endsWith", &[text, needle]),
            (Kind::ContainsIgnoreCase, [text, needle]) => {
                format!("({} !== [])", unicode("foldedMatches", &[text, needle]))
            }
            (Kind::StartsWithIgnoreCase, [text, needle]) => {
                unicode("startsWithIgnoringCase", &[text, needle])
            }
            (Kind::EndsWithIgnoreCase, [text, needle]) => {
                unicode("endsWithIgnoringCase", &[text, needle])
            }
            (Kind::EqualsIgnoreCase, [left, right]) => {
                unicode("equalsIgnoringCase", &[left, right])
            }
            (Kind::IndexOf | Kind::LastIndexOf, [text, needle]) => {
                let last = if call.kind == Kind::LastIndexOf {
                    "true"
                } else {
                    "false"
                };
                unicode("indexOf", &[text, needle, &last])
            }
            (Kind::IndexOfIgnoreCase | Kind::LastIndexOfIgnoreCase, [text, needle]) => {
                let last = if call.kind == Kind::LastIndexOfIgnoreCase {
                    "true"
                } else {
                    "false"
                };
                unicode("indexOfIgnoringCase", &[text, needle, &last])
            }
            (Kind::CountOccurrences, [text, needle]) => {
                unicode("countOccurrences", &[text, needle])
            }
            (Kind::Replace, [text, search, replacement]) => {
                unicode("replace", &[text, search, replacement])
            }
            (Kind::Split, [text, separator]) => unicode("split", &[text, separator]),
            (Kind::Join, [separator, values]) => format!("implode({separator}, {values})"),
            (Kind::Slice, [text, start, length]) => format!(
                "__doria_string_slice({text}, {start}, {length}, {operation}, {}, {})",
                argument(self, 2)?,
                self.callable
            ),
            (Kind::Repeat, [text, count]) => format!(
                "__doria_string_repeat({text}, {count}, {operation}, {}, {})",
                argument(self, 1)?,
                self.callable
            ),
            (Kind::PadStart | Kind::PadEnd, [text, length, padding]) => format!(
                "__doria_string_pad({text}, {length}, {padding}, {}, {operation}, {}, {}, {})",
                call.kind == Kind::PadStart,
                argument(self, 1)?,
                argument(self, 2)?,
                self.callable
            ),
            _ => return malformed("a string operation has another number of arguments"),
        };
        Ok(Some(text))
    }

    /// A format string and its arguments as PHP's sprintf reads them. A
    /// `%f` argument is complete text the runtime rounds and pads, and a
    /// displayed value is its Doria display text.
    pub(super) fn format(&mut self, format: &mir::FormatExpression) -> Emit<Vec<String>> {
        use crate::format_string::{FormatConversion, FormatPiece};
        let mut text = String::new();
        let mut arguments = Vec::new();
        for piece in &format.pieces {
            let (index, spec) = match piece {
                FormatPiece::Literal(value) => {
                    text.push_str(&value.replace('%', "%%"));
                    continue;
                }
                FormatPiece::Argument { index, spec } => (*index as usize, spec),
            };
            let Some(argument) = format.arguments.get(index) else {
                return malformed("a format names a missing argument");
            };
            let unsigned = matches!(
                argument,
                mir::FormatArgument::Value(value)
                    if value.ty() == ScalarType::Integer(IntegerType::UInt64)
            );
            if spec.conversion == FormatConversion::Float {
                let mir::FormatArgument::Value(value) = argument else {
                    return malformed("`%f` formats a value that is not a number");
                };
                let value = self.value(value)?;
                arguments.push(crate::codegen_php::float_text::fixed(&value, spec));
                text.push_str("%s");
                continue;
            }
            arguments.push(match (argument, spec.conversion) {
                (mir::FormatArgument::Value(value), FormatConversion::Display) => {
                    self.display(value)?
                }
                (mir::FormatArgument::Value(value), _) => self.value(value)?,
                (
                    mir::FormatArgument::String(value) | mir::FormatArgument::ClassDisplay(value),
                    _,
                ) => self.string(value)?,
            });
            text.push('%');
            if spec.left_align {
                text.push('-');
            }
            if spec.zero_pad {
                text.push('0');
            }
            if let Some(width) = spec.width {
                text.push_str(&width.to_string());
            }
            if let Some(precision) = spec.precision {
                text.push('.');
                text.push_str(&precision.to_string());
            }
            text.push(match spec.conversion {
                FormatConversion::Display => 's',
                FormatConversion::Decimal if unsigned => 'u',
                FormatConversion::Decimal => 'd',
                FormatConversion::HexLower => 'x',
                FormatConversion::HexUpper => 'X',
                FormatConversion::Octal => 'o',
                FormatConversion::Binary => 'b',
                FormatConversion::Float => unreachable!("`%f` is written above"),
            });
        }
        arguments.insert(0, emit_php_string_literal(&text));
        Ok(arguments)
    }

    fn display(&mut self, value: &ValueExpression) -> Emit<String> {
        let ty = value.ty();
        let text = self.value(value)?;
        Ok(match ty {
            ScalarType::Integer(IntegerType::UInt64) => format!("sprintf(\"%u\", {text})"),
            ScalarType::Integer(_) | ScalarType::Bool => format!("__doria_display({text})"),
            ScalarType::Float(FloatType::Float64) => format!("__doria_float_text({text}, 64)"),
            ScalarType::Float(FloatType::Float32) => format!("__doria_float_text({text}, 32)"),
            // MIR validation admits no display of these.
            ScalarType::Enum(_) | ScalarType::Inline(_) => {
                return malformed("an enum case or inline value is displayed");
            }
        })
    }

    pub(super) fn nullable_scalar(&mut self, value: &NullableScalarExpression) -> Emit<String> {
        match value {
            NullableScalarExpression::Null(_) => Ok("null".into()),
            NullableScalarExpression::InlineClaim { ty, value, mode } => {
                self.inline_claim(*ty, value, *mode)
            }
            NullableScalarExpression::Value(value) => self.value(value),
            NullableScalarExpression::Local { local, .. } => self.local(*local),
            NullableScalarExpression::Property {
                object, property, ..
            } => self.property(*object, *property),
            NullableScalarExpression::Call {
                function,
                args,
                span,
                ..
            } => self.call(*function, args, *span),
            NullableScalarExpression::Static { id, .. } => self.context.static_property(*id),
            NullableScalarExpression::Coalesce { left, right, .. } => {
                let left = self.nullable_scalar(left)?;
                let right = self.nullable_scalar(right)?;
                Ok(format!("({left} ?? {right})"))
            }
            NullableScalarExpression::NullSafeProperty {
                object, property, ..
            } => self.null_safe_property(object, *property),
            NullableScalarExpression::NullSafeCall {
                object,
                function,
                args,
                span,
                ..
            } => self.null_safe_call(object, *function, args, *span),
            NullableScalarExpression::EnumBacking { value, .. } => {
                let value = self.nullable_scalar(value)?;
                Ok(format!("{value}?->value"))
            }
            NullableScalarExpression::DictionaryGet {
                index_span,
                collection,
                key,
                access,
                ..
            } => self.optional_element(*collection, key, *access, *index_span),
            NullableScalarExpression::CollectionIndexOf { collection, value } => {
                self.collection_index_of(*collection, value)
            }
            NullableScalarExpression::Parse { ty, value } => {
                let value = self.string(value)?;
                match ty {
                    ScalarType::Integer(IntegerType::Int64) => {
                        Ok(format!("__doria_parse_int({value})"))
                    }
                    ScalarType::Float(FloatType::Float64) => {
                        Ok(format!("__doria_parse_float({value})"))
                    }
                    _ => malformed("only int and float parse"),
                }
            }
            NullableScalarExpression::TryConvert { ty, value, .. } => {
                let source = value.ty();
                let value = self.integer(value)?;
                Ok(format!(
                    "__doria_integer_try_convert({value}, {}, {}, {}, {})",
                    source.bit_width(),
                    source.is_signed(),
                    ty.bit_width(),
                    ty.is_signed(),
                ))
            }
            NullableScalarExpression::TransferGroupKey { group, key } => Ok(format!(
                "{}->__doriaHostedGroup()->observed({})",
                self.local(*group)?,
                super::runtime::transfer_kind(*key)?
            )),
            NullableScalarExpression::StringIntrinsic(call) => self.string_intrinsic(call),
        }
    }

    fn nullable_string(&mut self, value: &NullableStringExpression) -> Emit<String> {
        match value {
            NullableStringExpression::Null => Ok("null".into()),
            NullableStringExpression::String(value) => self.string(value),
            NullableStringExpression::Local(local) => self.local(*local),
            NullableStringExpression::Property { object, property } => {
                self.property(*object, *property)
            }
            NullableStringExpression::Call {
                function,
                args,
                span,
                ..
            } => self.call(*function, args, *span),
            NullableStringExpression::Static(id) => self.context.static_property(*id),
            NullableStringExpression::Coalesce { left, right } => {
                let left = self.nullable_string(left)?;
                let right = self.nullable_string(right)?;
                Ok(format!("({left} ?? {right})"))
            }
            NullableStringExpression::NullSafeProperty { object, property } => {
                self.null_safe_property(object, *property)
            }
            NullableStringExpression::NullSafeCall {
                object,
                function,
                args,
                span,
            } => self.null_safe_call(object, *function, args, *span),
            NullableStringExpression::EnumBacking { value, .. } => {
                let value = self.nullable_scalar(value)?;
                Ok(format!("{value}?->value"))
            }
            NullableStringExpression::DictionaryGet {
                index_span,
                collection,
                key,
                access,
            } => self.optional_element(*collection, key, *access, *index_span),
            NullableStringExpression::ReadLine {
                prompt,
                prompt_span,
            } => {
                let prompt = self.string(prompt)?;
                Ok(format!(
                    "__doria_read_line({prompt}, start: {}, end: {}, callable: {})",
                    self.location(*prompt_span, prompt_span.start),
                    self.location(*prompt_span, prompt_span.end),
                    self.callable
                ))
            }
            NullableStringExpression::Intrinsic(call) => self.string_intrinsic(call),
        }
    }

    /// A local read as an operand. A read that transfers the value moves it
    /// out of the local, as MIR's transfer does, when dropping the value
    /// runs Doria code: the local's own drop then finds nothing.
    pub(super) fn operand_local(&self, local: mir::LocalId, transfer: bool) -> Emit<String> {
        // A value held in its fields becomes an object where code holds one.
        if let Some(object) = self.boxed_local(local)? {
            return Ok(object);
        }
        let name = self.local(local)?;
        let Some(definition) = self.function.locals.get(local.0) else {
            return malformed(format!("MIR names missing local{}", local.0));
        };
        Ok(if transfer && self.context.has_cleanup(&definition.ty) {
            format!("__doria_take({name})")
        } else {
            name
        })
    }

    pub(super) fn class_value(&mut self, value: &ClassExpression) -> Emit<String> {
        match value {
            ClassExpression::Local {
                local, transfer, ..
            }
            | ClassExpression::NullableLocalAssumeNonNull {
                local, transfer, ..
            }
            | ClassExpression::InterfacePayload {
                local, transfer, ..
            } => self.operand_local(*local, *transfer),
            ClassExpression::InterfaceReceiver {
                receiver, transfer, ..
            } => self.operand_local(*receiver, *transfer),
            ClassExpression::Upcast { value, .. } => self.class_value(value),
            ClassExpression::Property {
                object, property, ..
            } => self.property(*object, *property),
            ClassExpression::Call {
                function,
                args,
                span,
                ..
            } => self.call(*function, args, *span),
            ClassExpression::New {
                concrete_class,
                properties,
                constructor,
                args,
                span,
                ..
            } => self.construct(*concrete_class, properties, *constructor, args, *span),
            ClassExpression::Coalesce { left, right, .. } => {
                let left = self.nullable_class(left)?;
                let right = self.class_value(right)?;
                Ok(format!("({left} ?? {right})"))
            }
            ClassExpression::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                transfer,
                ..
            } => self.element(*collection, index, *positional, *transfer, *index_span),
            ClassExpression::MixedPayload {
                mixed, transfer, ..
            } => self.mixed_payload(*mixed, *transfer),
            ClassExpression::SharedPayload { reference, .. } => {
                let handle = self.shared_reference(reference)?;
                Ok(self.shared_payload(&handle, false))
            }
            ClassExpression::SharedAccessPayload { access, .. } => {
                let handle = self.local(*access)?;
                Ok(self.shared_payload(&handle, false))
            }
            ClassExpression::FileReadinessSource { file, .. } => Ok(format!(
                "{}->__doriaOwner()->readinessSource",
                self.local(*file)?
            )),
            ClassExpression::StandardReadinessSource { class, stream, .. } => Ok(format!(
                "__DoriaNativeStandardIo::get()->source({}, {}::class)",
                stream.runtime_tag(),
                self.context.names.class_symbol(*class)?
            )),
        }
    }

    fn nullable_class(&mut self, value: &NullableClassExpression) -> Emit<String> {
        match value {
            NullableClassExpression::Null(_) => Ok("null".into()),
            NullableClassExpression::Class(value) => self.class_value(value),
            NullableClassExpression::Upcast { value, .. } => self.nullable_class(value),
            NullableClassExpression::Local {
                local, transfer, ..
            } => self.operand_local(*local, *transfer),
            NullableClassExpression::Property {
                object, property, ..
            } => self.property(*object, *property),
            NullableClassExpression::Call {
                function,
                args,
                span,
                ..
            } => self.call(*function, args, *span),
            NullableClassExpression::Coalesce { left, right, .. } => {
                let left = self.nullable_class(left)?;
                let right = self.nullable_class(right)?;
                Ok(format!("({left} ?? {right})"))
            }
            NullableClassExpression::NullSafeProperty {
                object, property, ..
            } => self.null_safe_property(object, *property),
            NullableClassExpression::NullSafeCall {
                object,
                function,
                args,
                span,
                ..
            } => self.null_safe_call(object, *function, args, *span),
            NullableClassExpression::DictionaryGet {
                index_span,
                collection,
                key,
                access,
                ..
            } => self.optional_element(*collection, key, *access, *index_span),
            NullableClassExpression::SharedPayload { reference, .. } => {
                let handle = self.nullable_shared_reference(reference)?;
                Ok(self.shared_payload(&handle, true))
            }
        }
    }

    fn nullable_interface(&mut self, value: &mir::NullableInterfaceValue) -> Emit<String> {
        match value {
            mir::NullableInterfaceValue::Null => Ok("null".into()),
            mir::NullableInterfaceValue::Present(value) => self.interface(value),
            mir::NullableInterfaceValue::Upcast { source, .. } => {
                self.nullable_interface(&source.value)
            }
            mir::NullableInterfaceValue::Local { local, transfer } => {
                self.operand_local(*local, *transfer)
            }
            mir::NullableInterfaceValue::Property {
                object,
                property,
                transfer,
            } => self.property_take(*object, *property, *transfer),
            mir::NullableInterfaceValue::Call {
                function,
                args,
                span,
                ..
            } => self.call(*function, args, *span),
            mir::NullableInterfaceValue::DictionaryGet {
                index_span,
                collection,
                key,
                access,
            } => self.optional_element(*collection, key, *access, *index_span),
            mir::NullableInterfaceValue::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove,
            } => self.element(*collection, index, *positional, *remove, *index_span),
            mir::NullableInterfaceValue::SharedPayload { local } => {
                let handle = self.local(*local)?;
                Ok(self.shared_payload(&handle, true))
            }
        }
    }

    pub(super) fn interface(&mut self, value: &InterfaceValue) -> Emit<String> {
        match value {
            InterfaceValue::NarrowedLocal {
                local, transfer, ..
            } if matches!(
                self.function.locals.get(local.0).map(|local| local.ty),
                Some(mir::Type::Mixed | mir::Type::NullableMixed)
            ) =>
            {
                // A mixed value narrowed to an interface is the object it
                // holds.
                self.mixed_payload(*local, *transfer)
            }
            InterfaceValue::Local { local, transfer }
            | InterfaceValue::NarrowedLocal {
                local, transfer, ..
            }
            | InterfaceValue::NullableLocalAssumeNonNull { local, transfer } => {
                self.operand_local(*local, *transfer)
            }
            InterfaceValue::Upcast { source, .. } => self.interface(&source.value),
            InterfaceValue::FromClass { object, .. } => self.class_value(object),
            InterfaceValue::FromNullableClass { object, .. } => self.nullable_class(object),
            InterfaceValue::Property {
                object,
                property,
                transfer,
            } => self.property_take(*object, *property, *transfer),
            InterfaceValue::Call {
                function,
                args,
                span,
                ..
            } => self.call(*function, args, *span),
            InterfaceValue::FromValue { value, vtable } => self.value_interface(value, *vtable),
            InterfaceValue::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove,
            } => self.element(*collection, index, *positional, *remove, *index_span),
            InterfaceValue::NewCollectionIterator { source, vtable } => {
                self.new_cursor(*source, *vtable)
            }
            InterfaceValue::SharedPayload { local } => {
                let handle = self.local(*local)?;
                Ok(self.shared_payload(&handle, false))
            }
        }
    }

    fn arguments(
        &mut self,
        function: &mir::Function,
        args: &[Rvalue],
        skip: usize,
        offset: usize,
    ) -> Emit<Vec<Argument>> {
        // `args[position]` passes parameter `position + offset`: a
        // construction's arguments follow the constructor's receiver. A
        // reference binds this call's result, never its arguments'.
        let binds_reference = std::mem::take(&mut self.binds_reference);
        let written = self.argument_list(function, args, skip, offset);
        self.binds_reference = binds_reference;
        written
    }

    fn argument_list(
        &mut self,
        function: &mir::Function,
        args: &[Rvalue],
        skip: usize,
        offset: usize,
    ) -> Emit<Vec<Argument>> {
        let mut written = Vec::with_capacity(args.len());
        for (position, arg) in args.iter().enumerate().skip(skip) {
            let index = position + offset;
            let by_reference = function.parameter_modes.get(index)
                == Some(&mir::FunctionParameterMode::Writable)
                && function
                    .params
                    .get(index)
                    .is_some_and(|local| function.is_writable_borrowed_place(*local));
            if self.context.passes_fields(function.id, index) {
                written.extend(self.field_arguments(arg, by_reference)?);
                continue;
            }
            written.push(if by_reference {
                self.lent_place(arg)?
            } else {
                Argument::value(self.rvalue(arg)?)
            });
        }
        Ok(written)
    }

    /// The place a writable argument lends, as a PHP reference: the local,
    /// property, static or collection element the argument reads. A value
    /// that names no place lends a fresh slot holding it, as native code
    /// lends a stack slot.
    pub(super) fn lent_place(&mut self, argument: &Rvalue) -> Emit<Argument> {
        if let Some(text) = self.place(argument)? {
            return Ok(Argument {
                text,
                by_reference: true,
                slot: false,
            });
        }
        let text = self.rvalue(argument)?;
        let slot = !is_reference_place(&text);
        Ok(Argument {
            text,
            by_reference: true,
            slot,
        })
    }

    /// A call, its result's fields after the first written to `outputs`
    /// when it returns its result in fields; and whether the call is
    /// null-safe, skipped with its arguments when its receiver is absent.
    /// A method call names its receiver, the first argument, and dispatches
    /// through PHP unless MIR calls one implementation directly.
    pub(super) fn call_parts(
        &mut self,
        function: FunctionId,
        args: &[Rvalue],
        span: Span,
        outputs: &[String],
    ) -> Emit<(String, bool)> {
        let target = self.context.call_target(function);
        let callee = self.context.function(target)?;
        let dispatched = self.context.function(function)?.virtual_slot.is_some();
        let with_outputs = |mut arguments: Vec<Argument>| {
            arguments.extend(outputs.iter().cloned().map(Argument::place));
            arguments
        };
        let Some(method) = &callee.method else {
            if let Some(closure) = &callee.closure {
                // A direct call of a closure's body passes its environment
                // first, as the carrier does.
                let arguments = with_outputs(self.arguments(callee, args, 0, 0)?);
                let name = self.context.closure_entry_callee(closure.descriptor)?;
                return Ok((self.sited(Callee::Named(name), arguments, span), false));
            }
            let arguments = with_outputs(self.arguments(callee, args, 0, 0)?);
            let name = self.context.names.function_symbol(callee)?;
            return Ok((self.sited(Callee::Named(name), arguments, span), false));
        };
        let name = self.context.names.method_symbol(callee)?;
        let class = self.context.names.class_symbol(method.class)?;
        if callee.receiver_mode.is_none() {
            let arguments = with_outputs(self.arguments(callee, args, 0, 0)?);
            return Ok((
                self.sited(Callee::Named(format!("{class}::{name}")), arguments, span),
                false,
            ));
        }
        let Some(receiver) = args.first() else {
            return malformed("a method call has no receiver");
        };
        // The present arm of a null-safe construct calls the method on its
        // operand: PHP's `?->` makes the test and the call one expression.
        // A result in fields is read from its variables, which a skipped
        // call leaves alone, so that call tests its receiver first.
        let null_safe = matches!(
            receiver,
            Rvalue::Class(mir::ClassExpression::NullableLocalAssumeNonNull { local, .. })
                if Some(*local) == self.null_safe_operand
        ) && !self.context.returns_fields(target);
        let receiver = self.rvalue(receiver)?;
        let arguments = with_outputs(self.arguments(callee, args, 1, 0)?);
        if !dispatched && self.context.program.readable.parent_calls.contains(&span) {
            // The source names the parent's implementation; PHP calls it on
            // this object the same way.
            return Ok((
                self.sited(Callee::Named(format!("parent::{name}")), arguments, span),
                false,
            ));
        }
        if !dispatched && receiver == "$this" {
            // One implementation, called on this object without dispatch: a
            // parent constructor, an overridden parent method or an exact
            // call. PHP calls it by naming its class.
            return Ok((
                self.sited(Callee::Named(format!("{class}::{name}")), arguments, span),
                false,
            ));
        }
        if !dispatched && method.name == "__construct" {
            // MIR validation calls a constructor only on the object its
            // child's constructor is building.
            return malformed("a constructor runs on an object other than the receiver");
        }
        if dispatched && self.context.names.adapted(callee.id) {
            // The family's method returns the adapted result.
            let call = self.sited(
                Callee::Method {
                    receiver,
                    name: self.context.names.dispatch_symbol(callee)?,
                    null_safe: false,
                },
                arguments,
                span,
            );
            return Ok((self.adapted_result(callee, call)?, false));
        }
        let call = self.sited(
            Callee::Method {
                receiver,
                name,
                null_safe,
            },
            arguments,
            span,
        );
        if null_safe {
            self.null_safe_operand = None;
            self.null_safe_call = Some(call.clone());
        }
        Ok((call, null_safe))
    }

    /// A method call on an object that may be absent: PHP's `?->` skips
    /// the call and its arguments and yields null, as MIR's null-safe call
    /// does. `args` follow the receiver.
    pub(super) fn null_safe_call(
        &mut self,
        object: &NullableClassExpression,
        function: FunctionId,
        args: &[Rvalue],
        span: Span,
    ) -> Emit<String> {
        let target = self.context.call_target(function);
        let callee = self.context.function(target)?;
        if callee.method.is_none() || callee.receiver_mode.is_none() {
            return malformed("a null-safe call names no method");
        }
        let receiver = self.nullable_class(object)?;
        let dispatched = self.context.function(function)?.virtual_slot.is_some()
            && self.context.names.adapted(callee.id);
        let name = if dispatched {
            self.context.names.dispatch_symbol(callee)?
        } else {
            self.context.names.method_symbol(callee)?
        };
        let mut arguments = self.arguments(callee, args, 0, 1)?;
        if self.context.returns_fields(callee.id) {
            // Only a statement discards such a call's result.
            let ReturnType::Value(ty) = callee.return_type else {
                return malformed("a call that returns nothing gives a value");
            };
            let outputs = self.outputs(ty, None)?;
            arguments.extend(outputs.into_iter().map(Argument::place));
        }
        let call = self.sited(
            Callee::Method {
                receiver,
                name,
                null_safe: true,
            },
            arguments,
            span,
        );
        if dispatched {
            // PHP skips the whole chain when the object is absent.
            return self.adapted_result(callee, call);
        }
        Ok(call)
    }

    /// A function value.
    pub(super) fn function_value(&mut self, value: &mir::FunctionExpression) -> Emit<String> {
        match value {
            mir::FunctionExpression::Create {
                descriptor,
                captures,
                ..
            } => self.create_closure(*descriptor, captures),
            mir::FunctionExpression::Local {
                local, transfer, ..
            } => self.operand_local(*local, *transfer),
            mir::FunctionExpression::Property {
                object, property, ..
            } => self.property(*object, *property),
            mir::FunctionExpression::Call {
                function,
                args,
                span,
                ..
            } => self.call(*function, args, *span),
            mir::FunctionExpression::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove,
                ..
            } => self.element(*collection, index, *positional, *remove, *index_span),
            mir::FunctionExpression::MixedPayload {
                mixed, transfer, ..
            } => self.mixed_payload(*mixed, *transfer),
            mir::FunctionExpression::AssumePresent { value, .. } => self.nullable_function(value),
        }
    }

    /// A function value that may be absent, null when it is.
    pub(super) fn nullable_function(
        &mut self,
        value: &mir::NullableFunctionExpression,
    ) -> Emit<String> {
        match value {
            mir::NullableFunctionExpression::Null { .. } => Ok("null".into()),
            mir::NullableFunctionExpression::Present(value) => self.function_value(value),
            mir::NullableFunctionExpression::Local {
                local, transfer, ..
            } => self.operand_local(*local, *transfer),
            mir::NullableFunctionExpression::Property {
                object, property, ..
            } => self.property(*object, *property),
            mir::NullableFunctionExpression::Call {
                function,
                args,
                span,
                ..
            } => self.call(*function, args, *span),
            mir::NullableFunctionExpression::DictionaryGet {
                index_span,
                collection,
                key,
                access,
                ..
            } => self.optional_element(*collection, key, *access, *index_span),
            mir::NullableFunctionExpression::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove,
                ..
            } => self.element(*collection, index, *positional, *remove, *index_span),
        }
    }

    /// A new function value: the closure's carrier holding its captures.
    fn create_closure(
        &mut self,
        descriptor: mir::ClosureDescriptorId,
        captures: &[mir::ClosureCaptureOperand],
    ) -> Emit<String> {
        let carrier = self.context.names.closure_carrier(descriptor);
        let layout = self
            .context
            .closure_descriptor(descriptor)?
            .environment_layout;
        if layout.is_none() {
            return Ok(format!("new {carrier}()"));
        }
        let mut values = Vec::with_capacity(captures.len());
        for (index, capture) in captures.iter().enumerate() {
            let field = super::closures::environment_field(
                self.context,
                layout,
                mir::ClosureEnvironmentFieldId(index),
            )?;
            let value = match capture {
                mir::ClosureCaptureOperand::BorrowLocal { local, .. } => self.local(*local)?,
                mir::ClosureCaptureOperand::CopyValue(value)
                | mir::ClosureCaptureOperand::MoveValue(value) => self.rvalue(value)?,
            };
            if field.storage == mir::ClosureEnvironmentStorage::WritableBorrow
                && !is_variable(&value)
            {
                return malformed("a writable closure capture is not a place");
            }
            values.push(value);
        }
        Ok(format!(
            "new {carrier}(new {}({}))",
            self.context.names.closure_environment(descriptor),
            values.join(", ")
        ))
    }

    /// Binds a closure body's captures for one invocation: a borrow reads
    /// or aliases the environment's field, and a consuming call takes the
    /// values the environment owns.
    fn bind_closure_environment(
        &mut self,
        environment: mir::LocalId,
        bindings: &[(mir::ClosureEnvironmentFieldId, mir::LocalId)],
    ) -> Emit<()> {
        let Some(closure) = &self.function.closure else {
            return malformed("a closure environment is bound outside a closure");
        };
        let environment = self.local(environment)?;
        for (field, local) in bindings {
            let binding = super::closures::field_binding(self.context, closure, *field)?;
            let definition = super::closures::environment_field(
                self.context,
                closure.environment_layout,
                *field,
            )?;
            let place = format!("{environment}->{}", super::closures::field_name(definition));
            let local = self.local(*local)?;
            match binding {
                mir::ClosureEnvironmentStorage::WritableBorrow => {
                    self.line(&format!("{local} = &{place};"));
                }
                mir::ClosureEnvironmentStorage::ReadonlyBorrow => {
                    self.line(&format!("{local} = {place};"));
                }
                mir::ClosureEnvironmentStorage::Owned => {
                    self.line(&format!("{local} = {place};"));
                    self.line(&format!("{place} = null;"));
                }
            }
        }
        Ok(())
    }

    /// A property of an object that may be absent, null when it is.
    fn null_safe_property(
        &mut self,
        object: &NullableClassExpression,
        property: crate::class_layout::PropertyId,
    ) -> Emit<String> {
        let receiver = self.nullable_class(object)?;
        let class = self.context.class(property.class)?;
        let Some(definition) = class.properties.get(property.index) else {
            return malformed("MIR names a missing property");
        };
        Ok(format!("{receiver}?->{}", definition.name))
    }

    /// A call through a function value or an interface, as code that holds
    /// an object reads it: a result returned in fields becomes an object.
    pub(super) fn indirect_call(
        &mut self,
        callee: &mir::IndirectCallee,
        args: &[Rvalue],
        span: Span,
    ) -> Emit<String> {
        match self.indirect_returns(callee)? {
            Some(ty) => {
                let fields = self.indirect_call_fields(callee, args, span, None)?;
                super::fields::boxed(self.context, ty, &fields)
            }
            None => self.indirect_call_parts(callee, args, span, &[]),
        }
    }

    /// The fields of an indirect call's result.
    pub(super) fn indirect_call_fields(
        &mut self,
        callee: &mir::IndirectCallee,
        args: &[Rvalue],
        span: Span,
        into: Option<&[String]>,
    ) -> Emit<Vec<String>> {
        let ty = self.indirect_result_type(callee)?;
        if self.indirect_returns(callee)?.is_some() {
            let outputs = self.outputs(ty, into)?;
            let call = self.indirect_call_parts(callee, args, span, &outputs)?;
            return Ok(std::iter::once(call).chain(outputs).collect());
        }
        let object = self.indirect_call_parts(callee, args, span, &[])?;
        self.unbox(ty, &object, into)
    }

    /// An indirect call whose result nothing reads.
    pub(super) fn discarded_indirect_call(
        &mut self,
        callee: &mir::IndirectCallee,
        args: &[Rvalue],
        span: Span,
    ) -> Emit<String> {
        match self.indirect_returns(callee)? {
            Some(ty) => {
                let outputs = self.outputs(ty, None)?;
                self.indirect_call_parts(callee, args, span, &outputs)
            }
            None => self.indirect_call_parts(callee, args, span, &[]),
        }
    }

    fn indirect_call_parts(
        &mut self,
        callee: &mir::IndirectCallee,
        args: &[Rvalue],
        span: Span,
        outputs: &[String],
    ) -> Emit<String> {
        // A reference binds this call's result, never its operands'.
        let binds_reference = std::mem::take(&mut self.binds_reference);
        let parts = self.indirect_parts(callee, args);
        self.binds_reference = binds_reference;
        let (callee, mut arguments) = parts?;
        arguments.extend(outputs.iter().cloned().map(Argument::place));
        Ok(self.sited(callee, arguments, span))
    }

    /// The boundary an indirect call crosses: its function type's, or its
    /// interface method's.
    fn indirect_boundary(
        &self,
        callee: &mir::IndirectCallee,
    ) -> Option<&'_ crate::mir::escape::Boundary> {
        match callee {
            mir::IndirectCallee::Closure(value) => {
                self.context.function_type_boundary(value.function_type())
            }
            mir::IndirectCallee::InterfaceMethod {
                interface, slot, ..
            } => self.context.interface_boundary(*interface, *slot),
        }
    }

    /// The function type an indirect call's callee has.
    fn indirect_signature(&self, callee: &mir::IndirectCallee) -> Emit<&mir::FunctionType> {
        let function_type = match callee {
            mir::IndirectCallee::Closure(value) => value.function_type(),
            mir::IndirectCallee::InterfaceMethod {
                interface, slot, ..
            } => match self
                .context
                .program
                .interface_types
                .get(interface.0)
                .and_then(|interface| interface.methods.get(*slot))
            {
                Some(method) => method.signature,
                None => return malformed("an interface call names a missing method"),
            },
        };
        match self.context.program.function_types.get(function_type.0) {
            Some(definition) => Ok(definition),
            None => malformed("an indirect call names a missing function type"),
        }
    }

    fn indirect_result_type(&self, callee: &mir::IndirectCallee) -> Emit<mir::Type> {
        match self.indirect_signature(callee)?.return_type {
            ReturnType::Value(ty) => Ok(ty),
            ReturnType::Void => malformed("a call that returns nothing gives a value"),
        }
    }

    /// The result type of an indirect call that returns its result in
    /// fields.
    fn indirect_returns(&self, callee: &mir::IndirectCallee) -> Emit<Option<mir::Type>> {
        if !self
            .indirect_boundary(callee)
            .is_some_and(|boundary| boundary.returns)
        {
            return Ok(None);
        }
        self.indirect_result_type(callee).map(Some)
    }

    fn indirect_parts(
        &mut self,
        callee: &mir::IndirectCallee,
        args: &[Rvalue],
    ) -> Emit<(Callee, Vec<Argument>)> {
        let boundary = self.indirect_boundary(callee).cloned().unwrap_or_default();
        match callee {
            mir::IndirectCallee::InterfaceMethod {
                receiver,
                interface,
                slot,
            } => {
                let name = self.context.names.interface_method(*interface, *slot)?;
                let signature = self.indirect_signature(callee)?.clone();
                // The first argument passes the receiver: a consuming
                // method takes it out of its local.
                let receiver = match args.first() {
                    Some(first) => self.rvalue(first)?,
                    None => self.local(*receiver)?,
                };
                let mut arguments = Vec::new();
                for (position, arg) in args.iter().enumerate().skip(1) {
                    if boundary.parameter(position) {
                        // The signature's first parameter is the receiver.
                        let writable =
                            signature.parameters.get(position).is_some_and(|parameter| {
                                parameter.mode == mir::FunctionParameterMode::Writable
                            });
                        arguments.extend(self.field_arguments(arg, writable)?);
                        continue;
                    }
                    arguments.push(Argument::value(self.rvalue(arg)?));
                }
                Ok((
                    Callee::Method {
                        receiver,
                        name,
                        null_safe: false,
                    },
                    arguments,
                ))
            }
            mir::IndirectCallee::Closure(value) => {
                let Some(function_type) = self
                    .context
                    .program
                    .function_types
                    .get(value.function_type().0)
                else {
                    return malformed("closure call names a missing function type");
                };
                let mut target = self.function_value(value)?;
                if !is_variable(&target) {
                    target = format!("({target})");
                }
                let mut arguments = Vec::with_capacity(args.len());
                for (index, arg) in args.iter().enumerate() {
                    let by_reference =
                        function_type
                            .parameters
                            .get(index)
                            .is_some_and(|parameter| {
                                parameter.mode == mir::FunctionParameterMode::Writable
                            });
                    if boundary.parameter(index) {
                        arguments.extend(self.field_arguments(arg, by_reference)?);
                        continue;
                    }
                    arguments.push(if by_reference {
                        self.lent_place(arg)?
                    } else {
                        Argument::value(self.rvalue(arg)?)
                    });
                }
                let fields_abi =
                    boundary.returns || boundary.parameters.iter().any(|fields| *fields);
                if fields_abi {
                    return Ok((
                        Callee::Method {
                            receiver: target,
                            name: super::fields::INVOKE_FIELDS.to_string(),
                            null_safe: false,
                        },
                        arguments,
                    ));
                }
                Ok((Callee::Value(target), arguments))
            }
        }
    }

    /// Writes a call that records `span` as its caller's site. The first
    /// call of a line records it before the line runs; a later call whose
    /// site differs records it after its arguments are evaluated, by
    /// passing its last evaluated operand through `__doria_call_site`.
    fn sited(&mut self, callee: Callee, mut arguments: Vec<Argument>, span: Span) -> String {
        let site = self.call_site(span);
        let inline = match site {
            None => None,
            Some(site) if self.line_site.is_none() => {
                self.pending_site = Some(site);
                None
            }
            Some(site) if self.line_site == Some(site) => None,
            Some(site) => Some(site),
        };
        if site.is_some() {
            self.line_site = site;
        }
        let Some(site) = inline else {
            return callee.write(&arguments);
        };
        // Arguments passed by reference are places: evaluating them runs
        // nothing, so the site recorded before them is still the call's.
        if let Some(argument) = arguments
            .iter_mut()
            .rev()
            .find(|argument| !argument.by_reference || argument.slot)
        {
            argument.text = format!("__doria_call_site({site}, {})", argument.text);
            return callee.write(&arguments);
        }
        if self.binds_reference {
            // A reference binds the call itself: the site is recorded on a
            // line of its own, which is still before the call runs, since
            // its arguments are places.
            self.line(&format!("__doria_set_site({site});"));
            self.line_site = Some(site);
            return callee.write(&arguments);
        }
        match callee {
            Callee::Method {
                receiver,
                name,
                null_safe,
            } => Callee::Method {
                receiver: format!("__doria_call_site({site}, {receiver})"),
                name,
                null_safe,
            }
            .write(&arguments),
            Callee::Value(value) => {
                Callee::Value(format!("(__doria_call_site({site}, {value}))")).write(&arguments)
            }
            Callee::Named(_) | Callee::New(_) => format!(
                "(__doria_call_site({site}, null) ?? {})",
                callee.write(&arguments)
            ),
        }
    }

    /// A construction: PHP runs the class's constructor, which fills the
    /// properties as MIR's constructor does.
    pub(super) fn construct(
        &mut self,
        class: crate::class_layout::ClassId,
        properties: &[mir::PropertyValue],
        constructor: Option<FunctionId>,
        args: &[Rvalue],
        span: Span,
    ) -> Emit<String> {
        let symbol = self.context.names.class_symbol(class)?;
        if properties
            .iter()
            .any(|value| !matches!(value.source, mir::PropertyValueSource::ConstructorBody))
        {
            return self.construct_with_values(&symbol, properties, constructor, args, span);
        }
        let Some(constructor) = constructor else {
            if !args.is_empty() {
                return malformed("a construction without a constructor has arguments");
            }
            return Ok(format!("new {symbol}()"));
        };
        let constructor = self.context.function(constructor)?;
        let arguments = self.arguments(constructor, args, 0, 1)?;
        Ok(self.sited(Callee::New(symbol), arguments, span))
    }

    /// A construction that supplies property values before its constructor
    /// runs, in MIR's order: the values the construction evaluates, then the
    /// arguments, each argument a property takes stored as it is passed.
    fn construct_with_values(
        &mut self,
        symbol: &str,
        properties: &[mir::PropertyValue],
        constructor: Option<FunctionId>,
        args: &[Rvalue],
        span: Span,
    ) -> Emit<String> {
        self.context.supplies_property_values.set(true);
        let object = format!("${}", self.temporary("constructed"));
        let mut values = Vec::new();
        let mut forwarded = Vec::new();
        for value in properties {
            let name = emit_php_string_literal(&self.property_name(value.property)?);
            match &value.source {
                mir::PropertyValueSource::Expression(rvalue) => {
                    values.push(format!("{name} => {}", self.rvalue(rvalue)?));
                }
                mir::PropertyValueSource::ConstructorArgument(index) => {
                    forwarded.push((*index, name));
                }
                mir::PropertyValueSource::ConstructorBody => {}
            }
        }
        let prepared = format!(
            "({object} = __doria_prepare({symbol}::class, [{}]))",
            values.join(", ")
        );
        let Some(constructor) = constructor.filter(|id| !self.context.calls_nothing(*id)) else {
            if !args.is_empty() || !forwarded.is_empty() {
                return malformed("a construction without a constructor has arguments");
            }
            return Ok(prepared);
        };
        let function = self.context.function(constructor)?;
        let mut arguments = self.arguments(function, args, 0, 1)?;
        for (index, name) in forwarded {
            let Some(argument) = arguments.get_mut(index) else {
                return malformed("a property takes a missing constructor argument");
            };
            if argument.by_reference {
                return malformed("a property takes an argument passed by reference");
            }
            argument.text = format!("__doria_forward({object}, {name}, {})", argument.text);
        }
        let call = self.sited(
            Callee::Method {
                receiver: prepared,
                name: "__construct".into(),
                null_safe: false,
            },
            arguments,
            span,
        );
        // The call runs first and assigns the object the result names.
        Ok(format!("__doria_constructed({call}, {object})"))
    }

    fn property_name(&self, property: crate::class_layout::PropertyId) -> Emit<String> {
        let class = self.context.class(property.class)?;
        match class.properties.get(property.index) {
            Some(definition) => Ok(definition.name.clone()),
            None => malformed("MIR names a missing property"),
        }
    }

    /// A checked I/O operation as a PHP expression: a call of the shared
    /// runtime's helper, which throws the checked Error and reports `span`.
    pub(super) fn io(&mut self, operation: &mir::CheckedIoOperation, span: Span) -> Emit<String> {
        let byte_operation = match operation {
            mir::CheckedIoOperation::ReadFile { path, bytes: true } => {
                Some((2, self.string(path)?, "null".to_string()))
            }
            mir::CheckedIoOperation::ReadStdinBytes => Some((3, "null".into(), "null".into())),
            mir::CheckedIoOperation::WriteFile {
                path,
                contents: mir::IoContents::Bytes(bytes),
                append,
            } => Some((
                if *append { 5 } else { 4 },
                self.string(path)?,
                self.local(*bytes)?,
            )),
            mir::CheckedIoOperation::WriteStream {
                contents: mir::IoContents::Bytes(bytes),
                stderr,
            } => Some((
                if *stderr { 7 } else { 6 },
                "null".into(),
                self.local(*bytes)?,
            )),
            _ => None,
        };
        if let Some((code, path, contents)) = byte_operation {
            self.context.uses_native_standard_io();
            // The shared runtime's byte operations: 2 reads a file, 3 reads
            // standard input, 4 writes and 5 appends to a file, 6 and 7
            // write standard output and standard error.
            return Ok(format!(
                "__DoriaNativeStandardIo::get()->intrinsic({code}, {path}, {contents}, {}, {}, {})",
                self.location(span, span.start),
                self.location(span, span.end),
                self.callable
            ));
        }
        let (helper, arguments) = match operation {
            mir::CheckedIoOperation::WriteStream {
                contents: mir::IoContents::Format(format),
                stderr: false,
            } => {
                let arguments = self.format(format)?;
                return Ok(format!(
                    "__doria_printf({}, {}, {}, {})",
                    self.location(span, span.start),
                    self.location(span, span.end),
                    self.callable,
                    arguments.join(", ")
                ));
            }
            mir::CheckedIoOperation::WriteStream { contents, stderr } => {
                let contents = self.io_contents(contents)?;
                let stream = if *stderr { "stderr" } else { "stdout" };
                (format!("__doria_write_{stream}"), vec![contents])
            }
            mir::CheckedIoOperation::ReadLine { prompt } => {
                ("__doria_read_line".into(), vec![self.string(prompt)?])
            }
            mir::CheckedIoOperation::ReadFile { path, bytes: false } => {
                ("__doria_read_file".into(), vec![self.string(path)?])
            }
            mir::CheckedIoOperation::WriteFile {
                path,
                contents,
                append,
            } => {
                let path = self.string(path)?;
                let contents = self.io_contents(contents)?;
                let helper = if *append {
                    "__doria_append_file"
                } else {
                    "__doria_write_file"
                };
                (helper.into(), vec![path, contents])
            }
            _ => return self.runtime_io(operation),
        };
        // A library call names the source location it reports failures at.
        Ok(format!(
            "{helper}({}, start: {}, end: {}, callable: {})",
            arguments.join(", "),
            self.location(span, span.start),
            self.location(span, span.end),
            self.callable
        ))
    }

    fn io_contents(&mut self, contents: &mir::IoContents) -> Emit<String> {
        match contents {
            mir::IoContents::String(contents) => self.string(contents),
            mir::IoContents::Format(format) => {
                let arguments = self.format(format)?;
                Ok(format!("__doria_sprintf({})", arguments.join(", ")))
            }
            mir::IoContents::Bytes(_) => {
                unreachable!("byte contents are written as byte operations")
            }
        }
    }
}

/// One argument as PHP passes it.
pub(super) struct Argument {
    pub(super) text: String,
    by_reference: bool,
    /// A writable argument that names no place: PHP passes a fresh slot
    /// holding `text`, which evaluates as a value argument does.
    pub(super) slot: bool,
}

impl Argument {
    pub(super) fn value(text: String) -> Self {
        Self {
            text,
            by_reference: false,
            slot: false,
        }
    }

    /// A variable passed to a reference parameter.
    pub(super) fn place(text: String) -> Self {
        Self {
            text,
            by_reference: true,
            slot: false,
        }
    }

    fn written(&self) -> String {
        if self.slot {
            format!("__doria_value_slot({})", self.text)
        } else {
            self.text.clone()
        }
    }
}

/// What a call names before its arguments.
enum Callee {
    /// A function or static method.
    Named(String),
    /// A method of the object `receiver` evaluates to. A null-safe call
    /// runs nothing, its arguments included, when the receiver is null.
    Method {
        receiver: String,
        name: String,
        null_safe: bool,
    },
    /// A construction of the class.
    New(String),
    /// A function value, called through its carrier's `__invoke`.
    Value(String),
}

impl Callee {
    fn write(&self, arguments: &[Argument]) -> String {
        let arguments = arguments
            .iter()
            .map(Argument::written)
            .collect::<Vec<_>>()
            .join(", ");
        match self {
            Self::Named(name) => format!("{name}({arguments})"),
            Self::Method {
                receiver,
                name,
                null_safe,
            } => {
                let arrow = if *null_safe { "?->" } else { "->" };
                format!("{receiver}{arrow}{name}({arguments})")
            }
            Self::New(class) => format!("new {class}({arguments})"),
            Self::Value(value) => format!("{value}({arguments})"),
        }
    }
}

/// Whether PHP text is a plain variable, which PHP can pass by reference.
/// Whether `text` is a PHP place a reference can bind: a variable or a
/// chain of property reads from one.
fn is_reference_place(text: &str) -> bool {
    let mut parts = text.split("->");
    parts.next().is_some_and(is_variable)
        && parts.all(|name| {
            !name.is_empty()
                && name
                    .chars()
                    .all(|character| character == '_' || character.is_ascii_alphanumeric())
        })
}

fn is_variable(text: &str) -> bool {
    text.strip_prefix('$').is_some_and(|name| {
        !name.is_empty()
            && name
                .chars()
                .all(|character| character == '_' || character.is_ascii_alphanumeric())
    })
}
