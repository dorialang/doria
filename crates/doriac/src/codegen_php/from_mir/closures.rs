//! Function values in PHP output from MIR.
//!
//! Every MIR closure descriptor becomes a PHP carrier class that implements
//! `__DoriaFunctionValue` and is called through `__invoke`, and, when the
//! closure captures, an environment class whose properties hold the
//! captures. A writable borrow holds a PHP reference to the captured
//! variable, so the closure and its creator write the same place. The
//! closure's body is a PHP function that takes the environment first; it
//! is a static method of the class whose code created the closure, so it
//! reads that class's private members as the source does.

use crate::collections::HashMap;

use super::{malformed, Context, Emit};
use crate::class_layout::ClassId;
use crate::mir::{self, ClosureDescriptorId, ClosureEnvironmentStorage, ClosureOwner};

/// The class whose code creates each closure, if any: the class of the
/// method or property initializer the closure, or the closure enclosing it,
/// belongs to.
pub(super) fn owner_classes(
    program: &mir::Program,
) -> Emit<HashMap<ClosureDescriptorId, Option<ClassId>>> {
    let mut classes = HashMap::default();
    for descriptor in &program.closure_descriptors {
        let mut owner = descriptor.source_instance;
        let mut depth = 0;
        let class = loop {
            if depth > program.closure_descriptors.len() {
                return malformed("closure owners form a cycle");
            }
            depth += 1;
            let ClosureOwner::Callable(function) = owner else {
                let ClosureOwner::PropertyInitializer(property) = owner else {
                    unreachable!("a closure owner is a callable or a property initializer");
                };
                break Some(property.class);
            };
            let Some(function) = program.functions.get(function.0) else {
                return malformed("closure owner names a missing function");
            };
            if let Some(method) = &function.method {
                break Some(method.class);
            }
            let Some(enclosing) = function
                .closure
                .as_ref()
                .and_then(|closure| program.closure_descriptors.get(closure.descriptor.0))
            else {
                break None;
            };
            owner = enclosing.source_instance;
        };
        classes.insert(descriptor.id, class);
    }
    Ok(classes)
}

/// How the closure's body binds an environment field for one invocation.
pub(super) fn field_binding(
    context: &Context<'_>,
    closure: &mir::ClosureFunction,
    field: mir::ClosureEnvironmentFieldId,
) -> Emit<ClosureEnvironmentStorage> {
    let descriptor = context.closure_descriptor(closure.descriptor)?;
    let field = environment_field(context, closure.environment_layout, field)?;
    Ok(field.storage.invocation_binding(descriptor.invocation_mode))
}

pub(super) fn environment_field<'a>(
    context: &Context<'a>,
    layout: Option<mir::ClosureEnvironmentLayoutId>,
    field: mir::ClosureEnvironmentFieldId,
) -> Emit<&'a mir::ClosureEnvironmentField> {
    layout
        .and_then(|layout| context.program.closure_environment_layouts.get(layout.0))
        .and_then(|layout| layout.fields.get(field.0))
        .filter(|definition| definition.id == field)
        .map_or_else(
            || malformed("closure names a missing environment field"),
            Ok,
        )
}

/// The PHP property that holds an environment field.
pub(super) fn field_name(field: &mir::ClosureEnvironmentField) -> String {
    format!("capture{}", field.logical_index)
}

/// Writes the environment and carrier classes of every closure.
pub(super) fn emit_types(context: &Context<'_>, output: &mut String) -> Emit<()> {
    for descriptor in &context.program.closure_descriptors {
        if let Some(layout) = descriptor.environment_layout {
            let Some(layout) = context.program.closure_environment_layouts.get(layout.0) else {
                return malformed("closure names a missing environment layout");
            };
            emit_environment(context, descriptor, layout, output);
        }
        emit_carrier(context, descriptor, output)?;
    }
    Ok(())
}

fn emit_environment(
    context: &Context<'_>,
    descriptor: &mir::ClosureDescriptor,
    layout: &mir::ClosureEnvironmentLayout,
    output: &mut String,
) {
    let name = context.names.closure_environment(descriptor.id);
    output.push_str(&format!("final class {name}\n{{\n"));
    for field in &layout.fields {
        output.push_str(&format!("    public mixed ${};\n", field_name(field)));
    }
    let parameters = layout
        .fields
        .iter()
        .map(|field| {
            let reference = if field.storage == ClosureEnvironmentStorage::WritableBorrow {
                "&"
            } else {
                ""
            };
            format!("mixed {reference}${}", field_name(field))
        })
        .collect::<Vec<_>>();
    output.push_str(&format!(
        "\n    public function __construct({})\n    {{\n",
        parameters.join(", ")
    ));
    for field in &layout.fields {
        let name = field_name(field);
        let reference = if field.storage == ClosureEnvironmentStorage::WritableBorrow {
            "&"
        } else {
            ""
        };
        output.push_str(&format!("        $this->{name} = {reference}${name};\n"));
    }
    output.push_str("    }\n\n    public function __doriaDrop(): void\n    {\n");
    // The environment owns only the values it took; it releases them in
    // the order MIR gives.
    for index in &layout.logical_release_order {
        let Some(field) = layout
            .fields
            .iter()
            .find(|field| field.logical_index == *index)
        else {
            continue;
        };
        if field.storage == ClosureEnvironmentStorage::Owned && context.has_cleanup(&field.ty) {
            output.push_str(&format!(
                "        __doria_drop_value($this->{});\n",
                field_name(field)
            ));
        }
    }
    output.push_str("    }\n}\n\n");
}

fn emit_carrier(
    context: &Context<'_>,
    descriptor: &mir::ClosureDescriptor,
    output: &mut String,
) -> Emit<()> {
    let Some(function_type) = context
        .program
        .function_types
        .get(descriptor.function_type.0)
    else {
        return malformed("closure names a missing function type");
    };
    let carrier = context.names.closure_carrier(descriptor.id);
    let environment = descriptor
        .environment_layout
        .map(|_| context.names.closure_environment(descriptor.id));
    output.push_str(&format!(
        "final class {carrier} implements __DoriaFunctionValue\n{{\n    private bool $__doriaLive = true;\n\n"
    ));
    match &environment {
        Some(environment) => output.push_str(&format!(
            "    public function __construct(private ?{environment} $__doriaEnvironment)\n    {{\n    }}\n\n"
        )),
        None => output.push_str("    public function __construct()\n    {\n    }\n\n"),
    }
    let boundary = context
        .function_type_boundary(descriptor.function_type)
        .cloned()
        .unwrap_or_default();
    let in_fields = match function_type.return_type {
        mir::ReturnType::Value(ty) if boundary.returns => Some(ty),
        _ => None,
    };
    let forwarded: Vec<super::fields::Forwarded> = function_type
        .parameters
        .iter()
        .enumerate()
        .map(|(index, parameter)| super::fields::Forwarded {
            index,
            ty: parameter.ty,
            reference: parameter.mode == mir::FunctionParameterMode::Writable,
            fields: boundary.parameter(index),
        })
        .collect();
    // A function type whose closures take or give values in fields has an
    // entry for compiled calls in fields, and `__invoke` converts objects
    // for the runtime's calls.
    let fields_abi = in_fields.is_some() || forwarded.iter().any(|parameter| parameter.fields);
    let (parameters, forwarded_arguments) =
        super::fields::forwarded(context, &forwarded, in_fields)?;
    let returns = match (function_type.return_type, in_fields) {
        (_, Some(ty)) => super::fields::returned_hint(context, ty)?,
        (mir::ReturnType::Void, _) => ": void".to_string(),
        (mir::ReturnType::Value(ty), _) => context
            .names
            .type_hint(&ty)
            .map(|hint| format!(": {hint}"))
            .unwrap_or_default(),
    };
    // A returned writable borrow of a collection is a PHP reference.
    let reference =
        if Context::returns_place(function_type.return_borrow, function_type.return_type) {
            if in_fields.is_some() {
                return malformed("a closure returns a place in fields");
            }
            "&"
        } else {
            ""
        };
    let method = if fields_abi {
        super::fields::INVOKE_FIELDS
    } else {
        "__invoke"
    };
    output.push_str(&format!(
        "    public function {reference}{method}({}){returns}\n    {{\n",
        parameters.join(", ")
    ));
    output.push_str("        if (!$this->__doriaLive) { throw new LogicException(\"compiler invariant violated: consumed Doria closure was invoked\"); }\n");
    let once = descriptor.invocation_mode == mir::FunctionInvocationMode::Once;
    if once {
        output.push_str("        $this->__doriaLive = false;\n");
    }
    let entry = context.closure_entry_callee(descriptor.id)?;
    let value = matches!(function_type.return_type, mir::ReturnType::Value(_));
    let mut arguments = vec![if environment.is_some() {
        if once {
            "$environment".to_string()
        } else {
            "$this->__doriaEnvironment".to_string()
        }
    } else {
        "null".to_string()
    }];
    arguments.extend(forwarded_arguments);
    let call = format!("{entry}({})", arguments.join(", "));
    if once && environment.is_some() {
        // A consuming call owns the environment: the body takes what it
        // consumes, and the rest is released after the call, a checked
        // error included.
        output.push_str("        $environment = $this->__doriaEnvironment;\n");
        output.push_str("        $this->__doriaEnvironment = null;\n");
        output.push_str("        try {\n");
        if value {
            output.push_str(&format!("            $result = {reference}{call};\n"));
        } else {
            output.push_str(&format!("            {call};\n"));
        }
        output.push_str("        } catch (__DoriaCheckedError $error) {\n            $environment->__doriaDrop();\n            __doria_rethrow_checked_error($error);\n        }\n");
        output.push_str("        $environment->__doriaDrop();\n");
        if value {
            output.push_str("        return $result;\n");
        }
    } else if value {
        output.push_str(&format!("        return {call};\n"));
    } else {
        output.push_str(&format!("        {call};\n"));
    }
    if fields_abi {
        output.push_str("    }\n\n");
        output.push_str(&super::fields::object_invoke(
            context,
            &forwarded,
            function_type.return_type,
            in_fields,
        )?);
    }
    output.push_str("    }\n\n    public function __doriaDrop(): void\n    {\n        if (!$this->__doriaLive) { return; }\n        $this->__doriaLive = false;\n");
    if environment.is_some() {
        output.push_str("        if ($this->__doriaEnvironment !== null) { $this->__doriaEnvironment->__doriaDrop(); $this->__doriaEnvironment = null; }\n");
    }
    output.push_str("    }\n}\n\n");
    Ok(())
}
